//! Strictly $O(N)$ linear URL embedded-credential scanner (§3.5, M1-87, M1-105, M1-114, M1-169, M1-183, M1-187).

use crate::redact::RedactKind;
use crate::redact::primitives::{
    ByteMatch, SecretValueMode, ensure_progress, is_any_quote_char, is_exact_known_placeholder,
    is_exempt_placeholder_value, meets_secret_threshold,
};

/// Scan for `scheme://[user]:password@` and high-entropy `scheme://user@`:
/// - Uncapped RFC 3986 scheme length (`first` ASCII alpha, followed by `[A-Za-z0-9+.-]`, M1-169).
/// - When one `://` does not form a credential, resumes right after that `://` so later
///   embedded URLs (`x://h/p?next=https://u:pass@h`) are still scanned (M1-183), using a
///   monotonic `@`/delimiter cache to stay strictly $O(N)$ on repeated `x://h/...@`.
/// - Stops ONLY on whitespace, quotes, `<`, `>` (passwords may contain `/`, `?`, `#`, `;`, `://`).
/// - Unescaped `@` in passwords extends to the last `@` before the next `/`, `?`, `#` or URL delim.
/// - Bracketed IPv6 host literals (`[::1]:8080/@org`) are excluded, while non-IPv6 bracketed
///   usernames (`[sam]:pass@h`, `[:pass@h`) remain redacted (M1-187).
pub(crate) fn scan_url_credentials(text: &str, out: &mut Vec<ByteMatch>) {
    let bytes = text.as_bytes();
    let mut cursor: usize = 0;
    // Monotonic cache of the next `@` (with its extended `last_at`) or URL delimiter.
    let mut cached_stop: usize = 0;
    let mut cached_at: Option<(usize, usize)> = None;

    while let Some(tail) = text.get(cursor..) {
        let Some(rel_sep) = tail.find("://") else {
            break;
        };
        let sep_pos = cursor + rel_sep;
        let after_slashes = sep_pos + 3;

        if !has_valid_url_scheme_before(bytes, sep_pos) {
            cursor = ensure_progress(text, cursor, after_slashes);
            continue;
        }

        // Reuse the cached next `@` / URL delimiter whenever `after_slashes` lies before
        // the previously scanned stop point (strictly $O(N)$ even on 1 MiB `x://h/...`).
        let (scan_stop, found_at) = if after_slashes <= cached_stop && cached_stop > 0 {
            match cached_at {
                Some((first_at, last_at)) if after_slashes <= first_at => {
                    (cached_stop, Some(last_at))
                }
                None => (cached_stop, None),
                _ => {
                    let (stop, at_pair) = scan_to_next_at_or_delim(text, after_slashes);
                    (cached_stop, cached_at) = (stop, at_pair);
                    (stop, at_pair.map(|(_, last)| last))
                }
            }
        } else {
            let (stop, at_pair) = scan_to_next_at_or_delim(text, after_slashes);
            (cached_stop, cached_at) = (stop, at_pair);
            (stop, at_pair.map(|(_, last)| last))
        };

        if let Some(at_pos) = found_at {
            if let Some(userinfo) = text.get(after_slashes..at_pos)
                && is_url_userinfo_secret(userinfo)
            {
                out.push(ByteMatch {
                    start: after_slashes,
                    end: at_pos,
                    kind: RedactKind::UrlCredentials,
                });
                cursor = ensure_progress(text, cursor, at_pos + 1);
            } else {
                // M1-183: This `://` did not form a credential; resume immediately after `://`
                // so later `://` URLs before `at_pos` are still inspected.
                cursor = ensure_progress(text, cursor, after_slashes);
            }
        } else {
            // No `@` exists anywhere before `scan_stop`, so no `://` before `scan_stop` can match.
            cursor = ensure_progress(text, cursor, scan_stop.max(after_slashes));
        }
    }
}

fn scan_to_next_at_or_delim(text: &str, start: usize) -> (usize, Option<(usize, usize)>) {
    let mut scan = start;
    let mut first_at: Option<usize> = None;
    if let Some(rest) = text.get(start..) {
        for (rel, ch) in rest.char_indices() {
            let abs = start + rel;
            if ch == '@' {
                first_at = Some(abs);
                scan = abs;
                break;
            }
            if ch.is_whitespace() || is_any_quote_char(ch) || matches!(ch, '<' | '>') {
                scan = abs;
                break;
            }
            scan = abs + ch.len_utf8();
        }
    }
    let at_pair = first_at.map(|first| {
        let mut last = first;
        if let Some(after_first) = text.get(first + 1..) {
            for (rel, ch) in after_first.char_indices() {
                if ch == '@' {
                    last = first + 1 + rel;
                } else if ch.is_whitespace()
                    || is_any_quote_char(ch)
                    || matches!(ch, '/' | '?' | '#' | '<' | '>')
                {
                    break;
                }
            }
        }
        (first, last)
    });
    (scan, at_pair)
}

fn is_url_userinfo_secret(userinfo: &str) -> bool {
    if userinfo.is_empty() || is_exact_known_placeholder(userinfo) {
        return false;
    }
    // M1-105 & M1-187: Only genuine bracketed IPv6 host literals (`[::1]:8080/...`) are
    // excluded, never arbitrary `[sam]:pass@h` or `[:pass@h` usernames.
    if is_ipv6_host_prefix(userinfo) {
        return false;
    }
    if let Some(colon_rel) = userinfo.find(':') {
        // Authority ended before `:` (e.g. `example.com/a:b/@x`).
        if userinfo
            .get(..colon_rel)
            .is_some_and(|before| before.contains(['/', '?', '#']))
        {
            return false;
        }
        let Some(after_colon) = userinfo.get(colon_rel + 1..) else {
            return false;
        };
        if after_colon.is_empty() {
            return false;
        }
        // `host:port/...` where everything between `:` and the first `/` is digits.
        if let Some(slash_rel) = after_colon.find('/') {
            let port_part = after_colon.get(..slash_rel).unwrap_or("");
            if !port_part.is_empty() && port_part.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        return true;
    }

    // User-only URL (`scheme://user@host`): cannot cross `/`, `?`, `#`, must meet §3.5 threshold.
    if userinfo.contains(['/', '?', '#']) || is_exempt_placeholder_value(userinfo) {
        return false;
    }
    meets_secret_threshold(userinfo, SecretValueMode::Base)
}

/// Returns `true` iff `userinfo` begins with a valid RFC 3986/6874 bracketed IPv6 host
/// literal (`[hex/:/./optional %zone]`) followed by `/`, `?`, `#`, EOL, or `:digits(/|?|#|$)`.
fn is_ipv6_host_prefix(userinfo: &str) -> bool {
    let Some(rest) = userinfo.strip_prefix('[') else {
        return false;
    };
    // Bounded look-ahead keeps repeated unclosed `x://[h/` linear (M1-190); the longest IPv6
    // literal is 45 bytes, leaving ample room for a zone id.
    let Some(close_rel) = rest.bytes().take(128).position(|b| b == b']') else {
        return false;
    };
    let inside = rest.get(..close_rel).unwrap_or("");
    let (addr, zone_ok) = match inside.split_once('%') {
        Some((a, z)) => (
            a,
            !z.is_empty()
                && z.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'%' | b'.' | b'-' | b'_' | b'~')
                }),
        ),
        None => (inside, true),
    };
    if !zone_ok
        || !addr.contains(':')
        || !addr
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
    {
        return false;
    }
    let after = rest.get(close_rel + 1..).unwrap_or("");
    if after.is_empty() || after.starts_with(['/', '?', '#']) {
        return true;
    }
    if let Some(port_and_rest) = after.strip_prefix(':') {
        let port_end = port_and_rest
            .find(['/', '?', '#'])
            .unwrap_or(port_and_rest.len());
        let port = port_and_rest.get(..port_end).unwrap_or("");
        return !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Validate RFC 3986 scheme before `://` with NO length cap (§3.5, M1-169).
fn has_valid_url_scheme_before(bytes: &[u8], sep_pos: usize) -> bool {
    if sep_pos == 0 {
        return false;
    }
    let mut start = sep_pos;
    while start > 0 {
        let Some(&b) = bytes.get(start - 1) else {
            break;
        };
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-') {
            start -= 1;
        } else {
            break;
        }
    }
    if start == sep_pos {
        return false;
    }
    let Some(&first) = bytes.get(start) else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    if start > 0
        && let Some(&prev) = bytes.get(start - 1)
        && (prev.is_ascii_alphanumeric() || prev == b'_')
    {
        return false;
    }
    true
}
