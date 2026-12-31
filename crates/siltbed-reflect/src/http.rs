//! OpenAI-compatible `/chat/completions` reflection engine built on `siltbed-embed`'s shared
//! hardened HTTP JSON client (`docs/REFLECT_PLAN.md` §2.2, §10.4).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use siltbed_embed::{HttpJsonEndpoint, post_json_cancellable};

use crate::config::OpenAiCompatibleReflectConfig;
use crate::engine::ReflectCallControl;
use crate::error::ReflectError;
use crate::process::{MAX_OUTPUT_BYTES, MAX_RUN_DURATION};

#[derive(Serialize)]
struct ChatCompletionsRequest<'a> {
    model: &'a str,
    messages: [ChatMessage<'a>; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat<'a>>,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct ResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    json_schema: JsonSchemaSpec<'a>,
}

#[derive(Serialize)]
struct JsonSchemaSpec<'a> {
    name: &'static str,
    strict: bool,
    schema: &'a serde_json::Value,
}

#[derive(Deserialize)]
struct ChatCompletionsResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
}

#[derive(Deserialize)]
struct ChatChoiceMessage {
    content: Option<String>,
}

/// Maximum time an abandoned HTTP worker thread can outlive cancellation: bounded strictly
/// by `ureq`'s `timeout_global`, which is capped at [`MAX_RUN_DURATION`] (180 seconds).
pub const ABANDONED_HTTP_THREAD_MAX_LIFETIME: std::time::Duration = MAX_RUN_DURATION;

const HTTP_CANCEL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);
const HTTP_CANCEL_JOIN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

struct CancelOnEarlyExit<'a> {
    cancel: &'a AtomicBool,
    worker_joined: bool,
}

impl Drop for CancelOnEarlyExit<'_> {
    fn drop(&mut self) {
        if !self.worker_joined {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) fn complete_openai_compatible(
    cfg: &OpenAiCompatibleReflectConfig,
    secrets_dir: &Path,
    prompt: &str,
    schema: &serde_json::Value,
    deadline: Instant,
    control: &ReflectCallControl,
) -> Result<String, ReflectError> {
    complete_openai_compatible_inner(cfg, secrets_dir, prompt, schema, deadline, control, || {})
}

#[allow(clippy::too_many_lines)]
fn complete_openai_compatible_inner(
    cfg: &OpenAiCompatibleReflectConfig,
    secrets_dir: &Path,
    prompt: &str,
    schema: &serde_json::Value,
    deadline: Instant,
    control: &ReflectCallControl,
    on_worker_start: impl FnOnce() + Send + 'static,
) -> Result<String, ReflectError> {
    // Move this guard into the `reflect-http` worker thread so "stopped sending" is signalled
    // on early return, spawn failure, panic, or strictly AFTER `post_json_cancellable` closes the
    // connection and exits (never prematurely when the outer thread times out its join grace).
    let mut worker_stop_guard = control.stopped_sending_guard();
    let cancel = &control.cancel;
    if cancel.load(Ordering::SeqCst) {
        return Err(ReflectError::Cancelled);
    }

    let effective_deadline = deadline.min(Instant::now() + MAX_RUN_DURATION);
    if Instant::now() >= effective_deadline {
        return Err(ReflectError::Timeout);
    }

    let url = format!("{}/chat/completions", cfg.base_url);
    let payload = ChatCompletionsRequest {
        model: &cfg.model,
        messages: [ChatMessage {
            role: "user",
            content: prompt,
        }],
        response_format: cfg.json_schema.then_some(ResponseFormat {
            kind: "json_schema",
            json_schema: JsonSchemaSpec {
                name: "reflect_proposals",
                strict: true,
                schema,
            },
        }),
    };
    let body_bytes = serde_json::to_vec(&payload).map_err(|_| ReflectError::BadResponse)?;

    // Run blocking HTTP I/O on a dedicated abandonable thread sharing the exact same `cancel`
    // flag so cancellation before connect or before writing aborts inside the HTTP thread itself
    // with zero requests sent (§10.8), and in-flight reads return promptly without waiting up to 180s.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let url_owned = url;
    let is_loopback_http = cfg.is_loopback_http;
    let api_key_name = cfg.api_key_name.clone();
    let secrets_dir_owned = secrets_dir.to_path_buf();
    let worker_cancel = Arc::clone(cancel);
    let handle = std::thread::Builder::new()
        .name("reflect-http".into())
        .spawn(move || {
            let _ensure_stop_on_panic = &worker_stop_guard;
            on_worker_start();
            if worker_cancel.load(Ordering::SeqCst) {
                worker_stop_guard.mark_stopped();
                let _ = tx.send(Err(siltbed_embed::HttpClientError::Cancelled));
                return;
            }
            let endpoint = HttpJsonEndpoint {
                url: &url_owned,
                is_loopback_http,
                api_key_name: api_key_name.as_deref(),
                secrets_dir: &secrets_dir_owned,
            };
            let res = post_json_cancellable(
                &endpoint,
                &body_bytes,
                MAX_OUTPUT_BYTES,
                effective_deadline,
                worker_cancel,
                || {},
            );
            worker_stop_guard.mark_stopped();
            let _ = tx.send(res);
        })
        .map_err(|_| ReflectError::ConnectionFailed)?;

    let mut early_exit = CancelOnEarlyExit {
        cancel,
        worker_joined: false,
    };

    let resp_bytes = loop {
        if cancel.load(Ordering::SeqCst) {
            // Wait briefly for the worker thread to wake from its <=100ms read slice, close the
            // socket, and exit cleanly so cancelled HTTP calls never accumulate threads/sockets.
            if rx.recv_timeout(HTTP_CANCEL_JOIN_GRACE).is_ok() {
                let _ = handle.join();
                early_exit.worker_joined = true;
            }
            return Err(ReflectError::Cancelled);
        }
        let Some(remaining) = effective_deadline.checked_duration_since(Instant::now()) else {
            cancel.store(true, Ordering::SeqCst);
            return Err(ReflectError::Timeout);
        };
        let wait = remaining.min(HTTP_CANCEL_POLL_INTERVAL);
        match rx.recv_timeout(wait) {
            Ok(Ok(bytes)) => {
                let _ = handle.join();
                early_exit.worker_joined = true;
                break bytes;
            }
            Ok(Err(err)) => {
                let _ = handle.join();
                early_exit.worker_joined = true;
                return Err(err.into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                early_exit.worker_joined = true;
                return Err(ReflectError::ConnectionFailed);
            }
        }
    };
    drop(early_exit);

    if cancel.load(Ordering::SeqCst) {
        return Err(ReflectError::Cancelled);
    }

    let parsed: ChatCompletionsResponse =
        serde_json::from_slice(&resp_bytes).map_err(|_| ReflectError::BadResponse)?;
    let content = parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .filter(|s| !s.trim().is_empty())
        .ok_or(ReflectError::BadResponse)?;
    Ok(content)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use siltbed_embed::secrets;

    use super::*;
    use crate::config::ReflectEngineConfig;
    use crate::engine::{ConfiguredReflectEngine, ReflectEngine, ReflectRuntimePaths};
    use crate::prompt::reflect_output_schema;

    struct OneShotServer {
        base_url: String,
        connections: Arc<AtomicUsize>,
        captured: Arc<Mutex<Vec<String>>>,
        handle: thread::JoinHandle<()>,
    }

    fn spawn_one_shot_server(response_bytes: Vec<u8>) -> OneShotServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let conn_c = Arc::clone(&connections);
        let cap_c = Arc::clone(&captured);

        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                conn_c.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = None;
                let mut chunked = false;
                let mut header_end = None;
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => panic!("test HTTP server read failed: {e}"),
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none()
                                && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos + 4);
                                let hdr_text = String::from_utf8_lossy(&req_buf[..pos]);
                                for line in hdr_text.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse::<usize>().ok();
                                        } else if k.eq_ignore_ascii_case("transfer-encoding")
                                            && v.to_ascii_lowercase().contains("chunked")
                                        {
                                            chunked = true;
                                        }
                                    }
                                }
                            }
                            if let Some(hend) = header_end {
                                if let Some(cl) = content_len {
                                    if req_buf.len() >= hend + cl {
                                        break;
                                    }
                                } else if chunked {
                                    if req_buf[hend..].windows(5).any(|w| w == b"0\r\n\r\n") {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
                let hend = header_end.expect("test HTTP server did not receive full headers");
                if let Some(cl) = content_len {
                    assert_eq!(
                        req_buf.len() - hend,
                        cl,
                        "test HTTP server read truncated body"
                    );
                }
                cap_c
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req_buf).into_owned());
                let _ = stream.write_all(&response_bytes);
                let _ = stream.flush();
            }
        });

        OneShotServer {
            base_url: format!("http://{addr}/v1"),
            connections,
            captured,
            handle,
        }
    }

    fn make_engine(
        base_url: String,
        api_key_name: Option<&str>,
        json_schema: bool,
        root: &Path,
    ) -> ConfiguredReflectEngine {
        ConfiguredReflectEngine::new(
            ReflectEngineConfig::OpenAiCompatible(OpenAiCompatibleReflectConfig {
                engine_name: "api".into(),
                base_url,
                host: "127.0.0.1".into(),
                is_loopback_http: true,
                model: "demo-chat".into(),
                api_key_name: api_key_name.map(str::to_owned),
                json_schema,
            }),
            ReflectRuntimePaths {
                run_reflect_dir: root.join("run/reflect"),
                secrets_dir: root.join("secrets"),
                vendor_homes: crate::probe::ReflectVendorHomes::default(),
            },
        )
    }

    #[test]
    fn openai_compatible_sends_exact_chat_completions_payload_headers_and_optional_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let demo_key = ["sk-", "demo-reflect-", "1234567890abcdef"].concat();
        secrets::write_secret(&tmp.path().join("secrets"), "api-k", &demo_key).unwrap();

        let resp_body = r#"{"choices":[{"message":{"content":"{\"items\":[]}"}}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );

        let srv1 = spawn_one_shot_server(resp.as_bytes().to_vec());
        let eng1 = make_engine(srv1.base_url.clone(), Some("api-k"), true, tmp.path());
        let out1 = eng1
            .complete(
                "HELLO_REFLECT_PROMPT",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        srv1.handle.join().unwrap();
        assert_eq!(out1, r#"{"items":[]}"#);
        assert_eq!(srv1.connections.load(Ordering::SeqCst), 1);

        let raw1 = &srv1.captured.lock().unwrap()[0];
        assert!(raw1.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert!(
            raw1.to_ascii_lowercase()
                .contains("user-agent: siltbed\r\n")
        );
        assert!(raw1.contains(&format!("Bearer {demo_key}")));
        let body_part1 = raw1.split_once("\r\n\r\n").unwrap().1;
        let json1: serde_json::Value = serde_json::from_str(body_part1).unwrap();
        assert_eq!(json1["model"], "demo-chat");
        assert_eq!(json1["messages"][0]["role"], "user");
        assert_eq!(json1["messages"][0]["content"], "HELLO_REFLECT_PROMPT");
        assert_eq!(json1["response_format"]["type"], "json_schema");
        assert_eq!(json1["response_format"]["json_schema"]["strict"], true);
        assert!(json1.get("tools").is_none());

        let srv2 = spawn_one_shot_server(resp.into_bytes());
        let eng2 = make_engine(srv2.base_url.clone(), None, false, tmp.path());
        let out2 = eng2
            .complete(
                "NO_SCHEMA_PROMPT",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        srv2.handle.join().unwrap();
        assert_eq!(out2, r#"{"items":[]}"#);

        let raw2 = &srv2.captured.lock().unwrap()[0];
        assert!(!raw2.to_ascii_lowercase().contains("authorization:"));
        let body_part2 = raw2.split_once("\r\n\r\n").unwrap().1;
        let json2: serde_json::Value = serde_json::from_str(body_part2).unwrap();
        assert!(json2.get("response_format").is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn openai_compatible_shares_redirect_error_codes_secret_check_and_never_leaks_body() {
        let tmp = tempfile::tempdir().unwrap();

        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let eng = make_engine(
                format!("http://{addr}/v1"),
                Some("missing-key"),
                false,
                tmp.path(),
            );
            assert_eq!(
                eng.complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5)
                ),
                Err(ReflectError::ApiKeyMissing)
            );
            assert!(listener.accept().is_err());
        }

        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let eng = make_engine(format!("http://{addr}/v1"), None, false, tmp.path());
            let cancel = Arc::new(AtomicBool::new(true));
            assert_eq!(
                eng.complete_with_cancel(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                    &cancel
                ),
                Err(ReflectError::Cancelled)
            );
            assert!(listener.accept().is_err());
        }

        {
            let resp = b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let srv = spawn_one_shot_server(resp.to_vec());
            let eng = make_engine(srv.base_url.clone(), None, false, tmp.path());
            let err = eng
                .complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "http_redirect");
        }

        {
            let resp = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 45\r\nContent-Length: 14\r\nConnection: close\r\n\r\nLEAK_TOKEN_999";
            let srv = spawn_one_shot_server(resp.to_vec());
            let eng = make_engine(srv.base_url.clone(), None, false, tmp.path());
            let err = eng
                .complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "http_rate_limited");
            assert_eq!(err.retry_after(), Some(Duration::from_secs(45)));
            assert!(!err.to_string().contains("LEAK_TOKEN_999"));
            assert!(!format!("{err:?}").contains("LEAK_TOKEN_999"));
        }

        {
            let resp = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 14\r\nConnection: close\r\n\r\nLEAK_TOKEN_401";
            let srv = spawn_one_shot_server(resp.to_vec());
            let eng = make_engine(srv.base_url.clone(), None, false, tmp.path());
            let err = eng
                .complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "http_unauthorized");
            assert!(!err.to_string().contains("LEAK_TOKEN_401"));
        }

        {
            let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"choices\":[]}";
            let srv = spawn_one_shot_server(resp.to_vec());
            let eng = make_engine(srv.base_url.clone(), None, false, tmp.path());
            let err = eng
                .complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "bad_response");
        }

        {
            let huge = MAX_OUTPUT_BYTES + 1024;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {huge}\r\nConnection: close\r\n\r\n"
            );
            let srv = spawn_one_shot_server(resp.into_bytes());
            let eng = make_engine(srv.base_url.clone(), None, false, tmp.path());
            let err = eng
                .complete(
                    "hi",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap_err();
            srv.handle.join().unwrap();
            assert_eq!(err.code(), "bad_response");
        }
    }

    #[test]
    fn openai_compatible_in_flight_cancel_abandons_blocked_read_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (connected_tx, connected_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let srv = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = connected_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        let eng = make_engine(format!("http://{addr}/v1"), None, false, tmp.path());
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            connected_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            cancel_bg.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let res = eng.complete_with_cancel(
            "hi",
            &reflect_output_schema(),
            Instant::now() + Duration::from_secs(30),
            &cancel,
        );
        let elapsed = started.elapsed();
        trigger.join().unwrap();
        let _ = release_tx.send(());
        srv.join().unwrap();

        assert_eq!(res, Err(ReflectError::Cancelled));
        assert!(
            elapsed < Duration::from_secs(2),
            "HTTP cancel took {elapsed:?}, expected prompt abandonment"
        );
    }

    #[test]
    fn openai_compatible_worker_thread_checks_shared_cancel_before_connecting() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let cfg = OpenAiCompatibleReflectConfig {
            engine_name: "test-http".into(),
            base_url: format!("http://{addr}/v1"),
            host: "127.0.0.1".into(),
            is_loopback_http: true,
            model: "test-model".into(),
            api_key_name: None,
            json_schema: false,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let cancel_bg = Arc::clone(&cancel);
        let cancel_driver = thread::spawn(move || {
            entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            // Flip cancel AFTER the HTTP worker thread was spawned, BEFORE it connects!
            cancel_bg.store(true, Ordering::SeqCst);
            let _ = release_tx.send(());
        });

        let control = ReflectCallControl::new(Arc::clone(&cancel));
        let res = complete_openai_compatible_inner(
            &cfg,
            tmp.path(),
            "secret_conversation_must_never_connect",
            &reflect_output_schema(),
            Instant::now() + Duration::from_secs(5),
            &control,
            move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(3));
            },
        );
        cancel_driver.join().unwrap();
        assert_eq!(res, Err(ReflectError::Cancelled));

        // Give worker thread a moment to finish exiting, then verify ZERO TCP connections happened!
        thread::sleep(Duration::from_millis(80));
        assert!(
            listener.accept().is_err(),
            "cancelled HTTP worker thread must NOT connect after cancel flag flips"
        );
    }

    #[test]
    fn openai_compatible_cancel_ends_worker_thread_and_connection_within_1s() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let eng = make_engine(
            format!("http://{}/v1", listener.local_addr().unwrap()),
            None,
            false,
            tmp.path(),
        );
        let mut held = Vec::new();
        let mut flags = Vec::new();
        for _ in 0..6 {
            let cancel = Arc::new(AtomicBool::new(false));
            let c = Arc::clone(&cancel);
            let engine = eng.clone();
            let t = thread::spawn(move || {
                engine.complete_with_cancel(
                    "sample",
                    &reflect_output_schema(),
                    Instant::now() + Duration::from_secs(10),
                    &c,
                )
            });
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut b = [0u8; 4096];
            assert!(s.read(&mut b).unwrap() > 0);
            thread::sleep(Duration::from_millis(20));

            let t0 = Instant::now();
            cancel.store(true, Ordering::SeqCst);
            assert_eq!(t.join().unwrap(), Err(ReflectError::Cancelled));
            assert!(
                t0.elapsed() < Duration::from_secs(1),
                "cancel must complete within 1s"
            );
            held.push(s);
            flags.push(cancel);
        }

        // Wait up to 1s (while server STILL holds all 6 sockets open!) and assert ZERO worker
        // threads remain alive and EVERY client socket sent FIN (EOF on server side).
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if flags.iter().all(|f| Arc::strong_count(f) == 1) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let lingering = flags.iter().filter(|f| Arc::strong_count(f) > 1).count();
        assert_eq!(
            lingering, 0,
            "cancelled HTTP worker threads must exit within 1s even while server holds sockets open"
        );
        for mut s in held {
            s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let mut drain = Vec::new();
            s.read_to_end(&mut drain)
                .expect("client TCP connection must close (EOF) promptly on cancel");
        }
    }

    #[test]
    fn openai_compatible_signals_stopped_sending_after_socket_close_and_on_early_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let eng = make_engine(
            format!("http://{}/v1", listener.local_addr().unwrap()),
            None,
            false,
            tmp.path(),
        );

        // 1. Pre-cancelled call signals stopped_sending immediately without connecting.
        let early_stopped = Arc::new(AtomicBool::new(false));
        let early_stopped_cb = Arc::clone(&early_stopped);
        let early_ctrl = ReflectCallControl::new(Arc::new(AtomicBool::new(true)))
            .with_on_stopped_sending(move || {
                early_stopped_cb.store(true, Ordering::SeqCst);
            });
        assert_eq!(
            eng.complete_with_control(
                "hi",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(5),
                &early_ctrl,
            ),
            Err(ReflectError::Cancelled)
        );
        assert!(early_stopped.load(Ordering::SeqCst));

        // 2. In-flight cancelled call signals stopped_sending only after closing the TCP socket.
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_cb = Arc::clone(&stopped);
        let cancel = Arc::new(AtomicBool::new(false));
        let ctrl =
            ReflectCallControl::new(Arc::clone(&cancel)).with_on_stopped_sending(move || {
                stopped_cb.store(true, Ordering::SeqCst);
            });
        let engine_bg = eng.clone();
        let t = thread::spawn(move || {
            engine_bg.complete_with_control(
                "sample",
                &reflect_output_schema(),
                Instant::now() + Duration::from_secs(10),
                &ctrl,
            )
        });
        let (mut srv_stream, _) = listener.accept().unwrap();
        srv_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 4096];
        assert!(srv_stream.read(&mut buf).unwrap() > 0);
        assert!(
            !stopped.load(Ordering::SeqCst),
            "stopped_sending must not fire while HTTP connection is still active"
        );

        cancel.store(true, Ordering::SeqCst);
        assert_eq!(t.join().unwrap(), Err(ReflectError::Cancelled));
        assert!(
            stopped.load(Ordering::SeqCst),
            "stopped_sending must fire once cancelled HTTP call finishes closing socket"
        );
        let mut drain = Vec::new();
        srv_stream
            .read_to_end(&mut drain)
            .expect("socket must already be closed once stopped_sending fires");
    }

    #[test]
    fn openai_compatible_outer_timeout_cancels_worker_and_delays_stopped_sending() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let cfg = OpenAiCompatibleReflectConfig {
            engine_name: "test-timeout".into(),
            base_url: format!("http://{addr}/v1"),
            host: "127.0.0.1".into(),
            is_loopback_http: true,
            model: "test-model".into(),
            api_key_name: None,
            json_schema: false,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_cb = Arc::clone(&stopped);
        let control =
            ReflectCallControl::new(Arc::clone(&cancel)).with_on_stopped_sending(move || {
                stopped_cb.store(true, Ordering::SeqCst);
            });

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let release = Arc::new(AtomicBool::new(false));
        let release_worker = Arc::clone(&release);

        let res = complete_openai_compatible_inner(
            &cfg,
            tmp.path(),
            "secret_conversation_must_never_connect_after_timeout",
            &reflect_output_schema(),
            Instant::now() + Duration::from_millis(150),
            &control,
            move || {
                let _ = entered_tx.send(());
                let limit = Instant::now() + Duration::from_secs(5);
                while !release_worker.load(Ordering::SeqCst) && Instant::now() < limit {
                    thread::sleep(Duration::from_millis(5));
                }
            },
        );

        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(res, Err(ReflectError::Timeout));
        assert!(
            cancel.load(Ordering::SeqCst),
            "outer timeout must immediately set cancel flag for the background HTTP thread"
        );
        assert!(
            !stopped.load(Ordering::SeqCst),
            "stopped_sending must remain false until the background HTTP thread actually exits"
        );

        release.store(true, Ordering::SeqCst);
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !stopped.load(Ordering::SeqCst) && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            stopped.load(Ordering::SeqCst),
            "stopped_sending must fire once background HTTP thread exits"
        );
        assert!(
            listener.accept().is_err(),
            "timed-out HTTP worker thread must never open a TCP connection after outer timeout"
        );
    }
}
