//! Siltbed Tauri 2 desktop shell (§3.2, §6.1, §12.1).

pub mod commands;
pub mod picker;
pub mod presence;
pub mod theme;

use std::sync::Arc;
use std::time::Duration;

use siltbed_app::{AppConfig, DirectoryPicker, PresenceCheck, SiltbedApp};
use tauri::webview::{NewWindowResponse, WebviewWindowBuilder};
use tauri::{Manager as _, RunEvent, WebviewUrl, WindowEvent};
use url::Url;

use crate::commands::DesktopState;
use crate::picker::PlatformDirectoryPicker;
use crate::presence::PlatformPresenceCheck;
use crate::theme::load_theme;

/// Maximum time the desktop shell waits for a graceful download subprocess shutdown on window
/// close / app exit before falling back to immediate abort (§17.4).
const DOWNLOAD_EXIT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// Window geometry defaults (§6.1).
pub const DEFAULT_WINDOW_WIDTH: f64 = 1440.0;
pub const DEFAULT_WINDOW_HEIGHT: f64 = 900.0;
pub const MIN_WINDOW_WIDTH: f64 = 960.0;
pub const MIN_WINDOW_HEIGHT: f64 = 640.0;

/// Strict navigation allow-list for the single bundled webview (§3.2, §12.1).
///
/// Rejects every external origin, `file://`, `javascript:`, `data:`, `mailto:`, etc.
/// On macOS release builds only `tauri://localhost` (no port) is allowed; in debug builds
/// `http://127.0.0.1:1420` (exact port) is additionally allowed for `tauri dev`.
pub fn is_allowed_navigation(url: &Url, dev_mode: bool) -> bool {
    let scheme = url.scheme();
    let host = url.host_str();

    #[cfg(target_os = "macos")]
    let is_bundled_tauri = scheme == "tauri" && host == Some("localhost") && url.port().is_none();

    #[cfg(not(target_os = "macos"))]
    let is_bundled_tauri = (scheme == "tauri" && host == Some("localhost") && url.port().is_none())
        || ((scheme == "http" || scheme == "https")
            && host == Some("tauri.localhost")
            && url.port().is_none());

    if is_bundled_tauri {
        return true;
    }
    if dev_mode && scheme == "http" && host == Some("127.0.0.1") && url.port() == Some(1420) {
        return true;
    }
    false
}

/// Build the static tracing filter for the desktop shell (§3.2, §12.1).
///
/// Deliberately ignores `RUST_LOG` so third-party dependencies (e.g., `hyper`, `siltbed_rpc`,
/// `tauri`) can never be elevated via environment variables to dump request/response bodies.
pub fn build_log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::new("off,siltbed_desktop_lib=info,siltbed_desktop=info")
}

/// Launch the Siltbed desktop application.
#[allow(clippy::too_many_lines)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(build_log_filter())
        .try_init();

    let app_config = AppConfig::from_env().expect("failed to resolve Siltbed paths");
    let presence = Arc::new(PlatformPresenceCheck::new());
    let picker = Arc::new(PlatformDirectoryPicker::new());
    let presence_trait: Arc<dyn PresenceCheck> = Arc::clone(&presence) as Arc<dyn PresenceCheck>;
    let picker_trait: Arc<dyn DirectoryPicker> = Arc::clone(&picker) as Arc<dyn DirectoryPicker>;
    let siltbed_app = Arc::new(SiltbedApp::new(app_config, presence_trait, picker_trait));

    let app_for_setup = Arc::clone(&siltbed_app);
    let presence_for_setup = Arc::clone(&presence);
    let picker_for_setup = Arc::clone(&picker);
    let app_for_run = Arc::clone(&siltbed_app);
    let presence_for_run = Arc::clone(&presence);

    let app = tauri::Builder::default()
        .setup(move |app| {
            picker_for_setup.set_app_handle(app.handle().clone());
            let config_dir = app.path().app_config_dir()?;
            let saved_theme = load_theme(&config_dir);

            app.manage(DesktopState {
                app: Arc::clone(&app_for_setup),
                presence: Arc::clone(&presence_for_setup),
                config_dir,
            });

            let dev_mode = cfg!(debug_assertions);
            let mut builder =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("Siltbed")
                    .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
                    .min_inner_size(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
                    .incognito(true)
                    .theme(saved_theme.to_tauri_theme())
                    .on_navigation(move |url| is_allowed_navigation(url, dev_mode))
                    .on_new_window(|_url, _features| NewWindowResponse::Deny);

            #[cfg(target_os = "macos")]
            {
                builder = builder
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }

            let window = builder.build()?;
            let app_handle = app.handle().clone();
            let app_on_close = Arc::clone(&app_for_setup);
            let presence_on_close = Arc::clone(&presence_for_setup);

            window.on_window_event(move |event| {
                if matches!(
                    event,
                    WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
                ) {
                    // Invalidate any pending LAContext immediately so macOS dismisses the prompt,
                    // stop and reap any active model download or reflect test subprocess within a
                    // hard 3s budget (§17.4, §11.2), then exit cleanly without touching memoryd.
                    app_on_close.end_verification();
                    presence_on_close.invalidate_all();
                    tauri::async_runtime::block_on(
                        app_on_close
                            .shutdown_subprocesses_with_timeout(DOWNLOAD_EXIT_SHUTDOWN_TIMEOUT),
                    );
                    app_handle.exit(0);
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::connection_status,
            commands::presence_status,
            commands::end_verification,
            commands::verify_presence,
            commands::access_policy,
            commands::daemon_status,
            commands::list_pending_reviews,
            commands::list_memories,
            commands::memory_detail,
            commands::event_context,
            commands::list_sessions,
            commands::session_events,
            commands::session_memories,
            commands::search,
            commands::approve,
            commands::batch_approve,
            commands::edit_and_approve,
            commands::dismiss,
            commands::batch_dismiss,
            commands::dismiss_session,
            commands::archive,
            commands::dismiss_archive,
            commands::revoke,
            commands::restore,
            commands::pin,
            commands::unpin,
            commands::sources,
            commands::embedding_status,
            commands::embedding_catalog,
            commands::embedding_consent_summary,
            commands::download_status,
            commands::embedding_projects,
            commands::embedding_consent_preview,
            commands::set_access_policy,
            commands::set_source_enabled,
            commands::pick_and_set_source_dir,
            commands::reset_source_dir,
            commands::start_model_download,
            commands::pause_model_download,
            commands::use_builtin_model,
            commands::disable_embedding,
            commands::save_remote_provider,
            commands::grant_remote_consent,
            commands::use_remote_provider,
            commands::revoke_remote_consent,
            commands::maintenance_overview,
            commands::maintenance_activity,
            commands::purge_plan,
            commands::purge,
            commands::undo_session_plan,
            commands::undo_session,
            commands::create_backup,
            commands::trigger_scan,
            commands::reflect_status,
            commands::reflect_engines,
            commands::reflect_test_status,
            commands::reflect_consent_preview,
            commands::assign_reflect_source,
            commands::set_reflect_agent,
            commands::save_reflect_api,
            commands::test_reflect_engine,
            commands::cancel_reflect_test,
            commands::grant_reflect_consent,
            commands::revoke_reflect_consent,
            commands::run_reflect_now,
            commands::get_theme_preference,
            commands::set_theme_preference,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Siltbed desktop");

    app.run(move |_app_handle, event| {
        if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
            app_for_run.end_verification();
            presence_for_run.invalidate_all();
            tauri::async_runtime::block_on(
                app_for_run.shutdown_subprocesses_with_timeout(DOWNLOAD_EXIT_SHUTDOWN_TIMEOUT),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use super::*;

    const EXPECTED_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src ipc: http://ipc.localhost";

    fn extract_generate_handler_commands(lib_rs: &str) -> BTreeSet<String> {
        let start = lib_rs
            .find("tauri::generate_handler![")
            .expect("generate_handler! must exist in src/lib.rs");
        let rest = &lib_rs[start + "tauri::generate_handler![".len()..];
        let end = rest.find("])").expect("closing ]) for generate_handler!");
        let body = &rest[..end];
        let mut cmds = BTreeSet::new();
        for token in body.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            let name = trimmed
                .rsplit("::")
                .next()
                .expect("command name")
                .trim()
                .to_string();
            assert!(
                cmds.insert(name.clone()),
                "duplicate command `{name}` in generate_handler!"
            );
        }
        cmds
    }

    fn extract_app_manifest_commands(build_rs: &str) -> BTreeSet<String> {
        let start = build_rs
            .find(".commands(&[")
            .expect("AppManifest::commands must exist in build.rs");
        let rest = &build_rs[start + ".commands(&[".len()..];
        let end = rest.find("])").expect("closing ]) for commands(&[...])");
        let body = &rest[..end];
        let mut cmds = BTreeSet::new();
        for token in body.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            let unquoted = trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or_else(|| panic!("expected string literal in build.rs, got `{trimmed}`"));
            assert!(
                cmds.insert(unquoted.to_string()),
                "duplicate command `{unquoted}` in AppManifest::commands"
            );
        }
        cmds
    }

    #[test]
    fn commands_match_across_handler_app_manifest_and_capability() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib_rs = fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("read src/lib.rs");
        let build_rs = fs::read_to_string(manifest_dir.join("build.rs")).expect("read build.rs");
        let cap_raw = fs::read_to_string(manifest_dir.join("capabilities/main.json"))
            .expect("read capabilities/main.json");
        let cap: serde_json::Value =
            serde_json::from_str(&cap_raw).expect("parse capabilities/main.json");

        let handler_cmds = extract_generate_handler_commands(&lib_rs);
        let manifest_cmds = extract_app_manifest_commands(&build_rs);

        assert!(
            !handler_cmds.is_empty(),
            "generate_handler! must register commands"
        );
        assert_eq!(
            handler_cmds, manifest_cmds,
            "commands in generate_handler! and AppManifest::commands must match exactly"
        );

        let windows: Vec<&str> = cap["windows"]
            .as_array()
            .expect("windows array")
            .iter()
            .map(|v| v.as_str().expect("window label string"))
            .collect();
        assert_eq!(windows, vec!["main"], "capability must bind only to `main`");

        let permissions = cap["permissions"].as_array().expect("permissions array");
        let mut cap_cmds = BTreeSet::new();
        let mut saw_drag = false;

        for perm in permissions {
            let perm_str = perm
                .as_str()
                .expect("every capability permission must be an explicit string identifier");
            if perm_str == "core:window:allow-start-dragging" {
                assert!(!saw_drag, "duplicate drag permission");
                saw_drag = true;
                continue;
            }
            let kebab = perm_str
                .strip_prefix("allow-")
                .unwrap_or_else(|| {
                    panic!(
                        "unexpected permission `{perm_str}` in capabilities/main.json (only `core:window:allow-start-dragging` and `allow-<cmd>` are permitted)"
                    )
                });
            let snake = kebab.replace('-', "_");
            assert!(
                cap_cmds.insert(snake.clone()),
                "duplicate capability permission for `{snake}`"
            );
        }

        assert!(
            saw_drag,
            "capabilities/main.json must allow `core:window:allow-start-dragging`"
        );
        assert_eq!(
            cap_cmds, handler_cmds,
            "commands in capabilities/main.json must match generate_handler! and AppManifest::commands exactly"
        );
    }

    #[test]
    fn lifecycle_hooks_shutdown_subprocesses_on_close_and_exit() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib_rs = fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("read src/lib.rs");
        let prod_code = lib_rs
            .split("#[cfg(test)]")
            .next()
            .expect("lib.rs has non-test code");
        assert!(
            prod_code.contains("WindowEvent::CloseRequested")
                && prod_code.contains("WindowEvent::Destroyed")
                && prod_code.contains("RunEvent::ExitRequested")
                && prod_code.contains("RunEvent::Exit"),
            "desktop shell must hook window close and app exit events"
        );
        let shutdown_calls = prod_code
            .matches("shutdown_subprocesses_with_timeout")
            .count();
        assert!(
            shutdown_calls >= 2,
            "both window close and app exit hooks must call shutdown_subprocesses_with_timeout, found {shutdown_calls}"
        );
    }

    #[test]
    fn tauri_config_enforces_security_and_macos_constraints() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let conf_raw =
            fs::read_to_string(manifest_dir.join("tauri.conf.json")).expect("read tauri.conf.json");
        let conf: serde_json::Value =
            serde_json::from_str(&conf_raw).expect("parse tauri.conf.json");

        assert_eq!(conf["identifier"], "dev.siltbed.desktop");
        assert_eq!(conf["productName"], "Siltbed");
        assert_eq!(conf["app"]["withGlobalTauri"], false);
        assert_eq!(conf["app"]["windows"], serde_json::json!([]));
        assert_eq!(conf["app"]["security"]["csp"], EXPECTED_CSP);
        assert!(
            !conf["app"]["security"]["csp"]
                .as_str()
                .unwrap()
                .contains("unsafe-inline"),
            "CSP must never allow unsafe-inline"
        );
        assert_eq!(conf["app"]["security"]["freezePrototype"], true);
        assert_eq!(conf["bundle"]["targets"], serde_json::json!(["app"]));
        assert_eq!(conf["bundle"]["macOS"]["minimumSystemVersion"], "13.0");
        assert_eq!(conf["bundle"]["macOS"]["signingIdentity"], "-");

        let cargo_toml =
            fs::read_to_string(manifest_dir.join("Cargo.toml")).expect("read Cargo.toml");
        for forbidden in [
            "devtools",
            "tauri-plugin-shell",
            "tauri-plugin-fs",
            "tauri-plugin-http",
            "tauri-plugin-opener",
            "tauri-plugin-dialog",
        ] {
            assert!(
                !cargo_toml.contains(forbidden),
                "Cargo.toml must not enable `{forbidden}`"
            );
        }
    }

    #[test]
    fn navigation_policy_blocks_external_and_dangerous_urls() {
        let tauri_url = Url::parse("tauri://localhost/index.html").unwrap();
        assert!(is_allowed_navigation(&tauri_url, false));
        assert!(is_allowed_navigation(&tauri_url, true));

        let non_macos_bundled = [
            "http://tauri.localhost/index.html",
            "https://tauri.localhost/",
        ];
        for raw in non_macos_bundled {
            let url = Url::parse(raw).unwrap();
            #[cfg(target_os = "macos")]
            {
                assert!(
                    !is_allowed_navigation(&url, false),
                    "macOS release must reject {raw}"
                );
                assert!(
                    !is_allowed_navigation(&url, true),
                    "macOS dev must reject {raw}"
                );
            }
            #[cfg(not(target_os = "macos"))]
            {
                assert!(is_allowed_navigation(&url, false), "should allow {raw}");
                assert!(is_allowed_navigation(&url, true), "should allow {raw}");
            }
        }

        let dev_url = Url::parse("http://127.0.0.1:1420/").unwrap();
        assert!(!is_allowed_navigation(&dev_url, false));
        assert!(is_allowed_navigation(&dev_url, true));

        let blocked = [
            "https://example.com/",
            "http://example.com/",
            "http://127.0.0.1/",
            "http://127.0.0.1:1421/",
            "https://127.0.0.1:1420/",
            "http://127.0.0.1:8080/",
            "http://localhost:1420/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "mailto:user@example.com",
            "tauri://localhost:1420/index.html",
            "tauri://evil.example/index.html",
        ];
        for raw in blocked {
            let url = Url::parse(raw).unwrap();
            assert!(!is_allowed_navigation(&url, false), "must block {raw}");
            assert!(!is_allowed_navigation(&url, true), "must block {raw}");
        }
    }

    #[test]
    fn command_logs_only_emit_spec_fields() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let commands_rs =
            fs::read_to_string(manifest_dir.join("src/commands.rs")).expect("read src/commands.rs");
        for forbidden in [
            "state =",
            "verified =",
            "title =",
            "body =",
            "reason =",
            "query =",
        ] {
            assert!(
                !commands_rs.contains(forbidden),
                "src/commands.rs log statements must not include `{forbidden}` (§12.1)"
            );
        }
    }

    #[test]
    fn log_filter_is_fixed_to_shell_info_and_ignores_rust_log() {
        use tracing::Level;
        use tracing_subscriber::layer::SubscriberExt as _;

        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib_rs = fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("read src/lib.rs");
        let prod_code = lib_rs
            .split("#[cfg(test)]")
            .next()
            .expect("lib.rs has non-test code");
        assert!(
            !prod_code.contains("try_from_default_env") && !prod_code.contains("from_default_env"),
            "production shell logging must never read RUST_LOG"
        );

        let filter = build_log_filter();
        let rendered = filter.to_string();
        assert!(
            rendered.contains("off"),
            "default log directive must be off: {rendered}"
        );
        assert!(
            rendered.contains("siltbed_desktop_lib=info"),
            "shell library must log at info: {rendered}"
        );
        assert!(
            rendered.contains("siltbed_desktop=info"),
            "shell binary must log at info: {rendered}"
        );

        // Verify with a real tracing subscriber that only our crate at >= INFO passes, while
        // DEBUG and dependency targets (hyper, siltbed_rpc, etc.) are filtered out.
        let subscriber = tracing_subscriber::registry().with(build_log_filter());
        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(target: "siltbed_desktop_lib::commands", Level::INFO));
            assert!(tracing::enabled!(target: "siltbed_desktop_lib::commands", Level::WARN));
            assert!(!tracing::enabled!(target: "siltbed_desktop_lib::commands", Level::DEBUG));
            assert!(!tracing::enabled!(target: "hyper::proto", Level::TRACE));
            assert!(!tracing::enabled!(target: "hyper::proto", Level::INFO));
            assert!(!tracing::enabled!(target: "siltbed_rpc::client", Level::DEBUG));
            assert!(!tracing::enabled!(target: "siltbed_rpc::client", Level::INFO));
        });
    }
}
