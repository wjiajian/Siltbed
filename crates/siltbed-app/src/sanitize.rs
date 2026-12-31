//! Display text sanitization, prompt title sanitization, and Chinese denial-reason labels (§11.3).

use siltbed_core::bootstrap::sanitize_control_and_invisible;
use siltbed_core::model::is_invisible_format_char;
use siltbed_core::trust::PromotionDenialReason;

/// Maximum Unicode scalar values kept for a stored memory title inside a system presence prompt.
pub const MAX_PROMPT_TITLE_CHARS: usize = 40;

/// Result of passing database text through [`sanitize_control_and_invisible`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SanitizedText {
    pub(crate) text: String,
    /// `true` iff any invisible format character or non-newline/non-tab control character was
    /// present in the raw text (§11.3: newlines and tabs do NOT set this flag).
    pub(crate) hidden_chars: bool,
}

/// Sanitize database text for display in the desktop UI (§3.2, §11.3).
///
/// Runs [`sanitize_control_and_invisible`] unconditionally and sets `hidden_chars = true` only
/// when invisible format characters or control characters other than `\n`, `\r`, `\t` appeared.
pub(crate) fn sanitize_for_display(raw: &str) -> SanitizedText {
    let hidden_chars = contains_hidden_display_chars(raw);
    let text = sanitize_control_and_invisible(raw);
    SanitizedText { text, hidden_chars }
}

/// Returns `true` iff `raw` contains invisible format characters or control characters excluding
/// `\n`, `\r`, and `\t` (§11.3).
pub(crate) fn contains_hidden_display_chars(raw: &str) -> bool {
    raw.chars().any(|ch| {
        is_invisible_format_char(ch) || (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    })
}

/// Sanitize a stored memory title for inclusion in a Rust-generated system presence prompt:
/// strips invisible characters, folds newlines/control chars into spaces, trims, and limits to
/// at most [`MAX_PROMPT_TITLE_CHARS`] (40) characters (§11.3).
pub(crate) fn sanitize_prompt_title(raw: &str) -> String {
    let cleaned = sanitize_control_and_invisible(raw);
    let mut folded = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for ch in cleaned.chars() {
        if ch == '\n' || ch.is_whitespace() {
            if !prev_space && !folded.is_empty() {
                folded.push(' ');
                prev_space = true;
            }
        } else {
            prev_space = false;
            folded.push(ch);
        }
    }
    let trimmed = folded.trim();
    if trimmed.chars().count() <= MAX_PROMPT_TITLE_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_PROMPT_TITLE_CHARS - 1).collect();
    out.push('…');
    out
}

/// Sanitize untrusted single-line text (e.g. hostnames, source names, model names) for inclusion
/// in a Rust-generated presence prompt without eliding characters (§17.4).
pub(crate) fn sanitize_prompt_inline(raw: &str) -> String {
    let cleaned = sanitize_control_and_invisible(raw);
    let mut folded = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for ch in cleaned.chars() {
        if ch == '\n' || ch.is_whitespace() {
            if !prev_space && !folded.is_empty() {
                folded.push(' ');
                prev_space = true;
            }
        } else {
            prev_space = false;
            folded.push(ch);
        }
    }
    folded.trim().to_string()
}

/// Sanitize a filesystem path for a presence prompt, eliding the middle with `…` when longer than
/// `max_chars` so both the prefix and leaf directory remain visible (§17.4).
pub(crate) fn sanitize_prompt_middle_ellipsis(raw: &str, max_chars: usize) -> String {
    let clean = sanitize_prompt_inline(raw);
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return clean;
    }
    let keep = max_chars - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out = String::with_capacity(clean.len());
    for &ch in &chars[..head] {
        out.push(ch);
    }
    out.push('…');
    for &ch in &chars[chars.len() - tail..] {
        out.push(ch);
    }
    out
}

/// Human-readable byte size string for model verification prompts (e.g. `451.0 MiB`).
pub(crate) fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    #[allow(clippy::cast_precision_loss)]
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Factual Chinese description for every persisted [`PromotionDenialReason`] (§6.2, §11.3).
pub(crate) const fn denial_reason_label(reason: PromotionDenialReason) -> &'static str {
    match reason {
        PromotionDenialReason::GlobalScopeRequiresApproval => {
            "全局记忆不会自动生效，需要你亲自批准"
        }
        PromotionDenialReason::ExistingEffectiveProtected => "这条记忆已有生效版本，不能自动覆盖",
        PromotionDenialReason::MemoryPinned => "这条记忆已锁定，不能自动替换生效版本",
        PromotionDenialReason::VersionRevokedByHuman => "这个版本曾被你撤销生效，不能再次自动生效",
        PromotionDenialReason::PendingSupersedeRequiresApproval => {
            "这条记忆声明取代另一条记忆，需要你亲自确认"
        }
        PromotionDenialReason::RejectedStanceForbidden => "标记为「不要采用」的记忆不会自动生效",
        PromotionDenialReason::EvidenceNotMatched => "没有在对话记录里核对到对应的原话",
        PromotionDenialReason::NonHumanAuthor => "对应的消息不是你本人说的话",
        PromotionDenialReason::MissingQuote => "没有提供对应的原话",
        PromotionDenialReason::ContainsInvisibleChars => "正文或原话里含有不可见字符",
        PromotionDenialReason::QuoteTooShort => "引用的原话太短，不足以自动生效",
        PromotionDenialReason::BodyDoesNotMatchQuote => "正文和你的原话不完全一样",
        PromotionDenialReason::MissingEventText => "找不到对应消息的正文",
        PromotionDenialReason::QuoteNotFoundInEvent => "在对应消息里找不到这句话",
        PromotionDenialReason::TooManyQuoteOccurrences => {
            "这句话在消息里出现次数过多，无法自动核对"
        }
        PromotionDenialReason::QuoteOverlapsPastedSpan => "原话落在粘贴或引用的外部片段里",
        PromotionDenialReason::QuoteInsideQuotedContext => "原话位于引号、代码块或引用行内",
        PromotionDenialReason::QuoteNotFullSentence => "原话不是完整的一句话",
        PromotionDenialReason::QuestionSentenceForbidden => "原话是疑问句，不会自动生效",
        PromotionDenialReason::MissingPersistentIntent => "原话里没有明确的长期记住意图",
        PromotionDenialReason::BackgroundReflection => "这条记忆来自后台整理，需要你亲自批准",
    }
}
