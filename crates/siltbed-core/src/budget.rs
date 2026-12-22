//! CJK-aware token estimation and progressive decaying budget packing for `bootstrap`.

/// Default token budget for `bootstrap` / `SessionStart` injection.
pub const DEFAULT_BOOTSTRAP_TOKEN_BUDGET: usize = 800;

/// Default hard upper bound for `recall` / `open` tool responses.
pub const DEFAULT_TOOL_RESPONSE_TOKEN_BUDGET: usize = 4_000;

/// Estimate token count for mixed CJK + ASCII/code text.
///
/// Baseline heuristic (calibrated during Phase 0/1A):
/// - CJK ideographs / punctuation: `1.5` tokens per char (`3 / 2`, rounded up).
/// - Other Unicode scalar values (ASCII / Latin / code): `1` token per `4` chars (rounded up).
pub fn estimate_tokens(text: &str) -> usize {
    let mut cjk_chars: usize = 0;
    let mut other_chars: usize = 0;

    for ch in text.chars() {
        if is_cjk(ch) {
            cjk_chars += 1;
        } else {
            other_chars += 1;
        }
    }

    let cjk_tokens = (cjk_chars * 3).div_ceil(2);
    let other_tokens = other_chars.div_ceil(4);
    cjk_tokens + other_tokens
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x303F // CJK symbols and punctuation
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF // Fullwidth forms
    )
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
pub fn pack_progressive(items: &[PackableItem], token_budget: usize) -> Vec<PackedItem> {
    let mut out = Vec::with_capacity(items.len());
    let mut used: usize = 0;

    for (idx, item) in items.iter().enumerate() {
        let remaining = token_budget.saturating_sub(used);
        if remaining == 0 {
            break;
        }

        let full_text = format!("- [{}] {}: {}", item.id, item.title, item.body);
        let full_tokens = estimate_tokens(&full_text);

        // Decaying per-item allowance: top 2 items may use up to 40% of budget,
        // subsequent items step down so no single entry monopolizes the context window.
        let slot_cap = if idx < 2 {
            (token_budget * 2 / 5).max(1)
        } else {
            (token_budget / 6).max(1)
        };

        if full_tokens <= remaining && full_tokens <= slot_cap {
            used += full_tokens;
            out.push(PackedItem {
                id: item.id.clone(),
                form: PackedForm::Full,
                rendered: full_text,
                estimated_tokens: full_tokens,
            });
            continue;
        }

        let summary_budget = remaining.min(slot_cap);
        let prefix = format!("- [{}] {}: ", item.id, item.title);
        let prefix_tokens = estimate_tokens(&prefix);
        if summary_budget > prefix_tokens + 8 {
            let truncated =
                truncate_to_token_budget(&item.body, summary_budget - prefix_tokens - 1);
            let rendered = format!("{prefix}{truncated}…");
            let tok = estimate_tokens(&rendered);
            if tok <= remaining {
                used += tok;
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
        let toc_tokens = estimate_tokens(&toc_line);
        if toc_tokens <= remaining {
            used += toc_tokens;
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

fn truncate_to_token_budget(text: &str, max_tokens: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        if estimate_tokens(&out) > max_tokens {
            out.pop();
            break;
        }
    }
    out.trim_end().to_string()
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
        assert_eq!(packed[0].form, PackedForm::Full);
        assert!(matches!(
            packed[1].form,
            PackedForm::Summary | PackedForm::TitleToc
        ));
    }
}
