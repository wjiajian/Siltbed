//! Strictly $O(N)$ linear PEM private key scanner (§3.5).

use crate::redact::RedactKind;
use crate::redact::primitives::ByteMatch;

/// Maximum label byte length between `-----BEGIN ` and `-----` per §3.5.
pub(crate) const MAX_PEM_LABEL_BYTES: usize = 64;

/// Scan for PEM private key blocks in a single linear pass:
/// - Inspects at most 64 bytes of label after `-----BEGIN ` without crossing newlines.
/// - Malformed candidates advance only past `-----BEGIN ` so subsequent valid blocks are found.
/// - Unclosed valid private key blocks redact through the end of the text.
pub(crate) fn scan_pem_private_keys(text: &str, out: &mut Vec<ByteMatch>) {
    const BEGIN_PREFIX: &str = "-----BEGIN ";

    let mut cursor: usize = 0;
    while let Some(tail) = text.get(cursor..) {
        let Some(rel_begin) = tail.find(BEGIN_PREFIX) else {
            break;
        };
        let begin_start = cursor + rel_begin;
        let label_start = begin_start + BEGIN_PREFIX.len();

        let window_end = text.floor_char_boundary(
            label_start
                .saturating_add(MAX_PEM_LABEL_BYTES + 5)
                .min(text.len()),
        );
        let header_window = text.get(label_start..window_end).unwrap_or("");
        let line_end = header_window
            .find(['\n', '\r'])
            .unwrap_or(header_window.len());
        let candidate = header_window.get(..line_end).unwrap_or("");

        let Some(dashes_rel) = candidate.find("-----") else {
            cursor = label_start;
            continue;
        };
        let label = candidate.get(..dashes_rel).unwrap_or("");
        if !is_pem_private_key_label(label) {
            cursor = label_start;
            continue;
        }

        let after_header = label_start + dashes_rel + 5;
        let end_marker = format!("-----END {label}-----");
        if let Some(rest) = text.get(after_header..)
            && let Some(rel_end) = rest.find(&end_marker)
        {
            let block_end = after_header + rel_end + end_marker.len();
            out.push(ByteMatch {
                start: begin_start,
                end: block_end,
                kind: RedactKind::PemPrivateKey,
            });
            cursor = block_end;
        } else {
            out.push(ByteMatch {
                start: begin_start,
                end: text.len(),
                kind: RedactKind::PemPrivateKey,
            });
            break;
        }
    }
}

fn is_pem_private_key_label(label: &str) -> bool {
    if label.is_empty() || label.len() > MAX_PEM_LABEL_BYTES {
        return false;
    }
    let valid_chars = label
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ' || b == b'-');
    valid_chars && (label.ends_with("PRIVATE KEY") || label.ends_with("PRIVATE KEY BLOCK"))
}
