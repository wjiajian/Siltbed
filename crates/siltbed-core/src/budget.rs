//! CJK/non-Latin-aware token estimation and progressive decaying budget packing.

use crate::lexical::is_cjk;

/// Default token budget for `bootstrap` / `SessionStart` injection.
pub const DEFAULT_BOOTSTRAP_TOKEN_BUDGET: usize = 800;

/// Default token budget for `page` (Agent project overview).
pub const DEFAULT_PAGE_TOKEN_BUDGET: usize = 4_000;

/// Hard upper bound for `page` token budget over RPC.
pub const MAX_PAGE_TOKEN_BUDGET: usize = 12_000;

/// Default hard upper bound for `recall` / `open` tool responses.
pub const DEFAULT_TOOL_RESPONSE_TOKEN_BUDGET: usize = 4_000;

/// Conservative classification for token estimation (§3.2, M1-26).
///
/// Separate from `lexical::is_cjk` (which only classifies CJK script characters for
/// tokenization): here CJK script, CJK punctuation, fullwidth symbols, Emoji, and
/// other non-Latin Unicode characters are conservatively counted at `1.5` tokens/char
/// so the estimator errs on the side of overestimation rather than exceeding budgets.
fn is_high_cost_token_char(ch: char) -> bool {
    if ch.is_ascii() {
        return false;
    }
    if is_cjk(ch) {
        return true;
    }
    // Latin-1 Supplement letters, Latin Extended-A/B, Latin Extended Additional,
    // and common ASCII-adjacent Latin typography stay at 0.25 tok/char;
    // everything else (CJK punctuation, fullwidth forms, Emoji, non-Latin scripts) is 1.5 tok/char.
    !matches!(
        ch as u32,
        0x00A0..=0x024F       // Latin-1 Supplement + Latin Extended-A/B
        | 0x1E00..=0x1EFF     // Latin Extended Additional
    )
}

/// Overflow-free `floor(value * num / den)` for `num <= den` and `den > 0`.
pub(crate) const fn mul_div_floor(value: usize, num: usize, den: usize) -> usize {
    (value / den) * num + ((value % den) * num) / den
}

/// Running `(high_cost_chars, other_chars)` counters for exact linear-time token budgeting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TokenCounts {
    pub(crate) high_cost: usize,
    pub(crate) other: usize,
}

impl TokenCounts {
    pub(crate) fn of(text: &str) -> Self {
        let mut counts = Self::default();
        counts.add_str(text);
        counts
    }

    pub(crate) fn add_char(&mut self, ch: char) {
        if is_high_cost_token_char(ch) {
            self.high_cost = self.high_cost.saturating_add(1);
        } else {
            self.other = self.other.saturating_add(1);
        }
    }

    pub(crate) fn add_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.add_char(ch);
        }
    }

    pub(crate) const fn add(self, rhs: Self) -> Self {
        Self {
            high_cost: self.high_cost.saturating_add(rhs.high_cost),
            other: self.other.saturating_add(rhs.other),
        }
    }

    pub(crate) const fn tokens(self) -> usize {
        // High-cost chars: ceil(high_cost * 3 / 2) = high_cost + ceil(high_cost / 2), overflow-free.
        let high_tokens = self.high_cost.saturating_add(self.high_cost.div_ceil(2));
        let other_tokens = self.other.div_ceil(4);
        high_tokens.saturating_add(other_tokens)
    }
}

/// Estimate token count for mixed CJK/non-Latin + ASCII/Latin text.
///
/// Baseline heuristic (calibrated during Phase 0/1A):
/// - CJK ideographs, CJK punctuation, fullwidth symbols, Emoji & non-Latin: `1.5` tokens/char.
/// - ASCII / Latin characters: `1` token per `4` chars (rounded up).
pub fn estimate_tokens(text: &str) -> usize {
    TokenCounts::of(text).tokens()
}

/// Truncate `text` in $O(N)$ linear time so that the combined token count of
/// `base + text_prefix + suffix` never exceeds `max_total_tokens`.
pub(crate) fn truncate_to_fit_total(
    base: TokenCounts,
    suffix: TokenCounts,
    text: &str,
    max_total_tokens: usize,
) -> Option<String> {
    let mut running = base.add(suffix);
    if running.tokens() > max_total_tokens {
        return None;
    }

    let mut out = String::new();
    for ch in text.chars() {
        let mut next = running;
        next.add_char(ch);
        if next.tokens() > max_total_tokens {
            break;
        }
        running = next;
        out.push(ch);
    }

    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Truncate `text` in $O(N)$ linear time so `estimate_tokens(out) <= max_tokens`.
pub fn truncate_to_token_budget(text: &str, max_tokens: usize) -> String {
    truncate_to_fit_total(
        TokenCounts::default(),
        TokenCounts::default(),
        text,
        max_tokens,
    )
    .unwrap_or_default()
}

/// Candidate item passed into the progressive decaying bootstrap packer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackableItem {
    pub id: String,
    pub title: String,
    pub body: String,
}

/// How an item was rendered inside the fixed token budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackedForm {
    Full,
    Summary,
    TitleToc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedItem {
    pub id: String,
    pub form: PackedForm,
    pub rendered: String,
    pub estimated_tokens: usize,
}

/// Deterministically pack priority-ordered items into `token_budget`.
///
/// Higher-priority items receive full text; as remaining budget tightens, items
/// degrade gracefully to a truncated summary and finally a one-line title TOC entry.
/// Accounts for newline separators between packed lines and handles extreme budgets
/// (up to `usize::MAX`) without overflow.
pub fn pack_progressive(items: &[PackableItem], token_budget: usize) -> Vec<PackedItem> {
    if token_budget == 0 {
        return Vec::new();
    }

    let mut out: Vec<PackedItem> = Vec::with_capacity(items.len());
    let mut total_counts = TokenCounts::default();
    let mut used_sum: usize = 0;

    for (idx, item) in items.iter().enumerate() {
        let sep_counts = if out.is_empty() {
            TokenCounts::default()
        } else {
            TokenCounts {
                high_cost: 0,
                other: 1, // '\n' separator
            }
        };
        let base_with_sep = total_counts.add(sep_counts);
        if base_with_sep.tokens() >= token_budget {
            break;
        }

        // Overflow-free decaying per-item allowance: top 2 items get up to 40%,
        // subsequent items step down to 1/6.
        let slot_cap = if idx < 2 {
            mul_div_floor(token_budget, 2, 5).max(1)
        } else {
            (token_budget / 6).max(1)
        };
        let remaining_sum = token_budget.saturating_sub(used_sum);
        if remaining_sum == 0 {
            break;
        }

        let full_text = format!("- [{}] {}: {}", item.id, item.title, item.body);
        let full_counts = TokenCounts::of(&full_text);
        let full_tokens = full_counts.tokens();
        let next_total = base_with_sep.add(full_counts);

        if full_tokens <= slot_cap
            && full_tokens <= remaining_sum
            && next_total.tokens() <= token_budget
        {
            total_counts = next_total;
            used_sum = used_sum.saturating_add(full_tokens);
            out.push(PackedItem {
                id: item.id.clone(),
                form: PackedForm::Full,
                rendered: full_text,
                estimated_tokens: full_tokens,
            });
            continue;
        }

        let prefix = format!("- [{}] {}: ", item.id, item.title);
        let prefix_counts = TokenCounts::of(&prefix);
        let ellipsis_counts = TokenCounts::of("…");
        let item_budget = remaining_sum.min(slot_cap);
        let total_cap = token_budget.min(total_counts.tokens().saturating_add(item_budget));

        if item_budget > prefix_counts.tokens().saturating_add(8)
            && let Some(truncated) = truncate_to_fit_total(
                base_with_sep.add(prefix_counts),
                ellipsis_counts,
                &item.body,
                total_cap,
            )
        {
            let rendered = format!("{prefix}{truncated}…");
            let r_counts = TokenCounts::of(&rendered);
            let tok = r_counts.tokens();
            let candidate_total = base_with_sep.add(r_counts);
            if tok <= remaining_sum && candidate_total.tokens() <= token_budget {
                total_counts = candidate_total;
                used_sum = used_sum.saturating_add(tok);
                out.push(PackedItem {
                    id: item.id.clone(),
                    form: PackedForm::Summary,
                    rendered,
                    estimated_tokens: tok,
                });
                continue;
            }
        }

        let toc_line = format!("- [{}] {}", item.id, item.title);
        let toc_counts = TokenCounts::of(&toc_line);
        let toc_tokens = toc_counts.tokens();
        let toc_total = base_with_sep.add(toc_counts);
        if toc_tokens <= remaining_sum && toc_total.tokens() <= token_budget {
            total_counts = toc_total;
            used_sum = used_sum.saturating_add(toc_tokens);
            out.push(PackedItem {
                id: item.id.clone(),
                form: PackedForm::TitleToc,
                rendered: toc_line,
                estimated_tokens: toc_tokens,
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_mixed_cjk_and_ascii() {
        assert_eq!(estimate_tokens(""), 0);
        // 4 ASCII chars => 1 token
        assert_eq!(estimate_tokens("rust"), 1);
        // 2 CJK chars => 3 tokens (1.5 tok/char)
        assert_eq!(estimate_tokens("记忆"), 3);
        // Mixed: 2 CJK (3) + 4 ASCII (1) = 4
        assert_eq!(estimate_tokens("记忆rust"), 4);
        // CJK Ext B, Kana, Hangul
        assert_eq!(estimate_tokens("\u{20000}あ"), 3);
        assert_eq!(estimate_tokens("한국"), 3);
    }

    #[test]
    fn m1_26_cjk_punctuation_fullwidth_and_emoji_estimated_conservatively() {
        // 4 CJK punctuation chars => 6 tokens (1.5 tok/char)
        assert_eq!(estimate_tokens("，。！？"), 6);
        // Fullwidth forms & Emoji => 1.5 tok/char
        assert_eq!(estimate_tokens("ＡＢ"), 3);
        assert_eq!(estimate_tokens("🚀🔥"), 3);
        // Lexical is_cjk still separates punctuation cleanly
        assert!(!crate::lexical::is_cjk('。'));
    }

    #[test]
    fn m1_21_pack_progressive_handles_usize_max_without_overflow() {
        let items = vec![PackableItem {
            id: "m1".into(),
            title: "Rule".into(),
            body: "Always run tests.".into(),
        }];
        for budget in [
            usize::MAX,
            usize::MAX - 1,
            usize::MAX / 2,
            usize::MAX / 2 + 1,
        ] {
            let packed = pack_progressive(&items, budget);
            assert_eq!(packed.len(), 1);
            assert_eq!(packed[0].form, PackedForm::Full);
        }
    }

    #[test]
    fn progressive_packer_degrades_gracefully_within_budget() {
        let items = vec![
            PackableItem {
                id: "m1".into(),
                title: "核心约束".into(),
                body: "短正文".into(),
            },
            PackableItem {
                id: "m2".into(),
                title: "超长架构笔记".into(),
                body: "很长的详细说明内容".repeat(40),
            },
            PackableItem {
                id: "m3".into(),
                title: "第三条规则".into(),
                body: "另一段说明".repeat(30),
            },
        ];

        let packed = pack_progressive(&items, 120);
        let total: usize = packed.iter().map(|p| p.estimated_tokens).sum();
        assert!(total <= 120);
        let joined = packed
            .iter()
            .map(|p| p.rendered.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(estimate_tokens(&joined) <= 120);
        assert_eq!(packed[0].form, PackedForm::Full);
        assert!(matches!(
            packed[1].form,
            PackedForm::Summary | PackedForm::TitleToc
        ));
    }

    #[test]
    fn truncate_handles_large_input_linearly_within_budget() {
        let big = "这是一段很长的中文测试文本abcdef".repeat(10_000);
        let truncated = truncate_to_token_budget(&big, 50);
        assert!(estimate_tokens(&truncated) <= 50);
        assert_ne!(truncated, "");
    }
}
