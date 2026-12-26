//! Deterministic Project Page renderer for humans and agents (§9).
//!
//! Guarantees:
//! - Shares active-window filtering (`is_memory_active_at`) and agent content authorization
//!   (`authorize_agent_content`) directly with [`crate::bootstrap`], with zero duplication.
//! - Uses one unified grouping and sorting pipeline for both human and agent outputs:
//!   project section before global section; fixed group order (`Decision`, `Preference`,
//!   `Workflow`, `Lesson`, `Fact`, `Handoff`), omitting empty groups; within each group:
//!   pinned first, then `topic_key` ascending (`Some` before `None`), then `recorded_at`
//!   descending, then `id` ascending.
//! - Unapproved memories (including proposed `handoff` entries) are never included.
//! - Agent output wraps in `<siltbed_memory>` with [`BOOTSTRAP_NOTICE_LINE`], sanitizes and
//!   escapes all fields, quotes body/verbatim lines to prevent embedded Markdown structure from
//!   breaking the page, never truncates individual entries (full, ID-only, or omitted summary),
//!   and never exceeds `token_budget` (overflow-free up to `usize::MAX`).
//! - Human output renders full unlimited Chinese Markdown with basis labels (`已批准` /
//!   `原话生效` / `策略生效`), prominent `[不要采用]` markers for `rejected` entries, quoted
//!   body lines, and a pending-review footer.

use std::cmp::Ordering;
use std::fmt::Write as _;

use crate::bootstrap::{
    AgentContentAuth, BOOTSTRAP_CLOSE_TAG, BOOTSTRAP_NOTICE_LINE, BOOTSTRAP_OPEN_TAG,
    authorize_agent_content, escape_siltbed_tags, fold_newlines, is_memory_active_at,
    sanitize_control_and_invisible, sanitize_git_branch,
};
use crate::budget::{TokenCounts, estimate_tokens};
use crate::model::{Category, EffectiveBasis, HeadState, Lifecycle, Scope, Stance};
use crate::time::{format_utc_date, format_utc_ms};

/// Target scope metadata describing which project (or global view) is being rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageTarget {
    /// A recognized project (renders project memories first, then global memories).
    Project {
        project_id: String,
        project_name: String,
    },
    /// Explicit `global` view (renders only global memories).
    Global,
    /// `current` workspace did not match any known project (explains and renders global only).
    UnrecognizedCurrent,
    /// An explicit project ID was not found in `projects` (explains and renders global only).
    ProjectNotFound { requested_project_id: String },
}

impl PageTarget {
    pub const fn includes_project_section(&self) -> bool {
        matches!(self, Self::Project { .. })
    }
}

/// Top-level section in a Project Page (`Project` always precedes `Global`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageSection {
    Project = 0,
    Global = 1,
}

/// Fixed category/lifecycle group ordering within each section (§9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageGroup {
    Decision = 0,
    Preference = 1,
    Workflow = 2,
    Lesson = 3,
    Fact = 4,
    Handoff = 5,
}

impl PageGroup {
    pub const fn for_entry(lifecycle: Lifecycle, category: Category) -> Self {
        match lifecycle {
            Lifecycle::Handoff => Self::Handoff,
            Lifecycle::Durable => match category {
                Category::Decision => Self::Decision,
                Category::Preference => Self::Preference,
                Category::Workflow => Self::Workflow,
                Category::Lesson => Self::Lesson,
                Category::Fact => Self::Fact,
            },
        }
    }

    const fn english_heading(self) -> &'static str {
        match self {
            Self::Decision => "### Decisions",
            Self::Preference => "### Preferences",
            Self::Workflow => "### Workflows",
            Self::Lesson => "### Lessons",
            Self::Fact => "### Facts",
            Self::Handoff => "### Handoffs",
        }
    }

    const fn chinese_heading(self) -> &'static str {
        match self {
            Self::Decision => "### 决定",
            Self::Preference => "### 偏好",
            Self::Workflow => "### 流程",
            Self::Lesson => "### 教训",
            Self::Fact => "### 事实",
            Self::Handoff => "### 交接记录",
        }
    }
}

/// Candidate memory entry supplied to [`render_page_agent`] and [`render_page_human`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageEntry {
    pub id: String,
    pub scope: Scope,
    pub lifecycle: Lifecycle,
    pub category: Category,
    pub stance: Stance,
    pub head_state: HeadState,
    pub effective_basis: Option<EffectiveBasis>,
    pub topic_key: Option<String>,
    pub is_pinned: bool,
    pub archived_at: Option<i64>,
    pub superseded_by: Option<String>,
    pub expires_at: Option<i64>,
    pub valid_from: Option<i64>,
    pub valid_to: Option<i64>,
    pub recorded_at: i64,
    pub title: String,
    pub body: String,
    /// Re-verified live L1 verbatim excerpt for `human_verbatim` entries.
    pub verified_quote: Option<String>,
    pub provider: Option<String>,
    pub git_branch: Option<String>,
}

impl PageEntry {
    fn is_active_at(&self, now_ms: i64) -> bool {
        is_memory_active_at(
            self.archived_at,
            self.superseded_by.as_deref(),
            self.expires_at,
            self.valid_from,
            self.valid_to,
            now_ms,
        )
    }
}

/// Rendered output together with the count of eligible active entries represented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPage {
    pub text: String,
    pub entry_count: usize,
    pub estimated_tokens: usize,
}

struct PreparedEntry<'a> {
    section: PageSection,
    group: PageGroup,
    entry: &'a PageEntry,
    auth: AgentContentAuth<'a>,
}

/// Shared eligibility, grouping, and deterministic sorting pipeline used by BOTH
/// [`render_page_human`] and [`render_page_agent`] (§9.1, §9.2).
fn prepare_sorted_entries<'a>(
    entries: &'a [PageEntry],
    target: &PageTarget,
    now_ms: i64,
) -> Vec<PreparedEntry<'a>> {
    let include_project = target.includes_project_section();
    let mut prepared: Vec<PreparedEntry<'a>> = entries
        .iter()
        .filter(|e| e.is_active_at(now_ms))
        .filter(|e| include_project || e.scope == Scope::Global)
        .filter_map(|e| {
            // `allow_proposed_handoff = false`: unapproved handoffs are excluded from pages (§9.1).
            let auth = authorize_agent_content(
                e.lifecycle,
                e.head_state,
                e.effective_basis,
                e.verified_quote.as_deref(),
                false,
            )?;
            let section = match e.scope {
                Scope::Project => PageSection::Project,
                Scope::Global => PageSection::Global,
            };
            let group = PageGroup::for_entry(e.lifecycle, e.category);
            Some(PreparedEntry {
                section,
                group,
                entry: e,
                auth,
            })
        })
        .collect();

    prepared.sort_by(|a, b| {
        a.section
            .cmp(&b.section)
            .then_with(|| a.group.cmp(&b.group))
            .then_with(|| cmp_entries_within_group(a.entry, b.entry))
    });

    prepared
}

fn cmp_entries_within_group(a: &PageEntry, b: &PageEntry) -> Ordering {
    let key_a = a.topic_key.as_deref().filter(|s| !s.is_empty());
    let key_b = b.topic_key.as_deref().filter(|s| !s.is_empty());

    b.is_pinned
        .cmp(&a.is_pinned)
        .then_with(|| match (key_a, key_b) {
            (Some(ka), Some(kb)) => ka.cmp(kb),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| b.recorded_at.cmp(&a.recorded_at))
        .then_with(|| a.id.cmp(&b.id))
}

fn quote_lines(clean: &str, prefix: &str) -> String {
    let trimmed_prefix = prefix.trim_end();
    let mut out = String::with_capacity(clean.len() + 16);
    for (idx, line) in clean.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.is_empty() {
            out.push_str(trimmed_prefix);
        } else {
            out.push_str(prefix);
            out.push_str(line);
        }
    }
    out
}

fn count_by_section(prepared: &[PreparedEntry<'_>]) -> (usize, usize) {
    let mut project = 0usize;
    let mut global = 0usize;
    for item in prepared {
        match item.section {
            PageSection::Project => project += 1,
            PageSection::Global => global += 1,
        }
    }
    (project, global)
}

/// Render the full unlimited Chinese Markdown Project Page for humans (§9.1, §9.2).
pub fn render_page_human(
    entries: &[PageEntry],
    target: &PageTarget,
    pending_reviews: usize,
    now_ms: i64,
) -> RenderedPage {
    let prepared = prepare_sorted_entries(entries, target, now_ms);
    let entry_count = prepared.len();
    let (project_count, global_count) = count_by_section(&prepared);
    let generated_at = format_utc_ms(now_ms);

    let mut out = String::new();
    match target {
        PageTarget::Project {
            project_id,
            project_name,
        } => {
            let name = fold_newlines(project_name);
            let pid = fold_newlines(project_id);
            let _ = writeln!(out, "# 项目页：{name}");
            out.push('\n');
            let _ = writeln!(out, "- 项目 ID：`{pid}`");
            let _ = writeln!(
                out,
                "- 生效记忆：{entry_count} 条（项目 {project_count} 条，全局 {global_count} 条）"
            );
            let _ = write!(out, "- 生成时间：{generated_at}");
        }
        PageTarget::Global => {
            out.push_str("# 全局记忆页\n\n");
            let _ = writeln!(out, "- 生效记忆：{global_count} 条");
            let _ = write!(out, "- 生成时间：{generated_at}");
        }
        PageTarget::UnrecognizedCurrent => {
            out.push_str("# 项目页（未识别当前项目）\n\n");
            out.push_str("> 说明：未识别当前目录所属的项目，以下仅显示全局记忆。\n\n");
            let _ = writeln!(out, "- 生效记忆：{global_count} 条");
            let _ = write!(out, "- 生成时间：{generated_at}");
        }
        PageTarget::ProjectNotFound {
            requested_project_id,
        } => {
            let pid = fold_newlines(requested_project_id);
            let _ = writeln!(out, "# 项目页（未找到项目 `{pid}`）");
            out.push_str("\n> 说明：未找到指定的项目，以下仅显示全局记忆。\n\n");
            let _ = writeln!(out, "- 生效记忆：{global_count} 条");
            let _ = write!(out, "- 生成时间：{generated_at}");
        }
    }

    if prepared.is_empty() {
        out.push_str("\n\n暂无已生效的记忆。");
    } else {
        let mut current_section: Option<PageSection> = None;
        let mut current_group: Option<PageGroup> = None;

        for item in &prepared {
            if current_section != Some(item.section) {
                current_section = Some(item.section);
                current_group = None;
                let heading = match item.section {
                    PageSection::Project => "## 项目记忆",
                    PageSection::Global => "## 全局记忆",
                };
                out.push_str("\n\n");
                out.push_str(heading);
            }
            if current_group != Some(item.group) {
                current_group = Some(item.group);
                out.push_str("\n\n");
                out.push_str(item.group.chinese_heading());
            }

            out.push_str("\n\n");
            out.push_str(&render_human_entry(item.entry));
        }
    }

    let _ = write!(out, "\n\n---\n\n待审记忆：{pending_reviews} 条");

    let estimated_tokens = estimate_tokens(&out);
    RenderedPage {
        text: out,
        entry_count,
        estimated_tokens,
    }
}

fn human_basis_label(basis: Option<EffectiveBasis>) -> &'static str {
    match basis {
        Some(EffectiveBasis::HumanApproved) => "已批准",
        Some(EffectiveBasis::HumanVerbatim) => "原话生效",
        Some(EffectiveBasis::PolicyOverride) => "策略生效",
        None => "未知",
    }
}

fn render_human_entry(entry: &PageEntry) -> String {
    let title = fold_newlines(&entry.title);
    let id = fold_newlines(&entry.id);
    let date = format_utc_date(entry.recorded_at);
    let basis = human_basis_label(entry.effective_basis);
    let topic = entry
        .topic_key
        .as_deref()
        .map(fold_newlines)
        .filter(|s| !s.is_empty());

    let mut heading = String::from("#### ");
    if entry.stance == Stance::Rejected {
        heading.push_str("[不要采用] ");
    }
    if entry.is_pinned {
        heading.push_str("[置顶] ");
    }
    heading.push_str(&title);

    let mut meta_parts = vec![format!("生效方式={basis}")];
    if let Some(tk) = topic {
        meta_parts.push(format!("主题=`{tk}`"));
    }
    meta_parts.push(format!("日期={date}"));
    meta_parts.push(format!("ID=`{id}`"));
    if entry.lifecycle == Lifecycle::Handoff {
        if let Some(provider) = entry
            .provider
            .as_deref()
            .map(fold_newlines)
            .filter(|s| !s.is_empty())
        {
            meta_parts.push(format!("客户端={provider}"));
        }
        if let Some(branch) = entry
            .git_branch
            .as_deref()
            .map(sanitize_git_branch)
            .filter(|s| !s.is_empty())
        {
            meta_parts.push(format!("分支=`{branch}`"));
        }
    }

    let mut block = format!("{heading}\n- {}", meta_parts.join(" | "));
    let body = sanitize_control_and_invisible(&entry.body);
    if !body.trim().is_empty() {
        block.push('\n');
        block.push_str(&quote_lines(&body, "> "));
    }
    block
}

/// Render the sanitized, content-authorized, token-budgeted English `<siltbed_memory>` Project
/// Page for agents (§9.1, §9.2).
///
/// Always satisfies `estimate_tokens(&result.text) <= token_budget` (overflow-free up to
/// `usize::MAX`), never truncates individual entries, and returns `""` if even the minimal
/// wrapper does not fit inside `token_budget`.
pub fn render_page_agent(
    entries: &[PageEntry],
    target: &PageTarget,
    token_budget: usize,
    now_ms: i64,
) -> RenderedPage {
    let prepared = prepare_sorted_entries(entries, target, now_ms);
    let entry_count = prepared.len();

    if token_budget == 0 {
        return RenderedPage {
            text: String::new(),
            entry_count,
            estimated_tokens: 0,
        };
    }

    let open_shell = format!("{BOOTSTRAP_OPEN_TAG}\n{BOOTSTRAP_NOTICE_LINE}\n");
    let close_shell = format!("\n{BOOTSTRAP_CLOSE_TAG}");
    let header = render_agent_header(target, &prepared, now_ms);

    let shell_counts = TokenCounts::of(&open_shell).add(TokenCounts::of(&close_shell));
    let header_counts = TokenCounts::of(&header);

    // If there are zero active entries, emit the header block if it fits, otherwise empty.
    if prepared.is_empty() {
        let total = shell_counts.add(header_counts);
        if total.tokens() <= token_budget {
            let text = format!("{open_shell}{header}{close_shell}");
            let estimated_tokens = estimate_tokens(&text);
            debug_assert!(estimated_tokens <= token_budget);
            return RenderedPage {
                text,
                entry_count: 0,
                estimated_tokens,
            };
        }
        return RenderedPage {
            text: String::new(),
            entry_count: 0,
            estimated_tokens: 0,
        };
    }

    // Fast path: attempt rendering the entire page in full with zero degradation.
    let full_body = render_agent_full_body(&prepared);
    let full_counts = shell_counts
        .add(header_counts)
        .add(TokenCounts::of(&full_body));
    if full_counts.tokens() <= token_budget {
        let text = format!("{open_shell}{header}{full_body}{close_shell}");
        let estimated_tokens = estimate_tokens(&text);
        debug_assert!(estimated_tokens <= token_budget);
        return RenderedPage {
            text,
            entry_count,
            estimated_tokens,
        };
    }

    // Reserve upper-bound footer tokens for up to `entry_count` omitted entries so any early stop
    // can always append the exact omitted count + recall/open hint without exceeding `token_budget`.
    let max_footer_block = format!("\n\n{}", format_agent_omitted_footer(entry_count));
    let max_footer_counts = TokenCounts::of(&max_footer_block);

    // Check if shell + header + worst-case footer fits; if not, degrade gracefully for tiny budgets.
    let base_with_header = shell_counts.add(header_counts);
    if base_with_header.add(max_footer_counts).tokens() > token_budget {
        let bare_footer = format_agent_omitted_footer(entry_count);
        let bare_counts = shell_counts.add(TokenCounts::of(&bare_footer));
        if bare_counts.tokens() <= token_budget {
            let text = format!("{open_shell}{bare_footer}{close_shell}");
            let estimated_tokens = estimate_tokens(&text);
            debug_assert!(estimated_tokens <= token_budget);
            return RenderedPage {
                text,
                entry_count,
                estimated_tokens,
            };
        }
        return RenderedPage {
            text: String::new(),
            entry_count,
            estimated_tokens: 0,
        };
    }

    // Budget-aware pass: each entry is emitted either completely or as ID-only (`- [id]`);
    // once an entry cannot fit even as ID-only (preserving footer reserve), stop and report
    // the exact count of remaining omitted entries.
    let body =
        pack_agent_body_within_budget(&prepared, base_with_header, max_footer_counts, token_budget);

    let text = format!("{open_shell}{header}{body}{close_shell}");
    let estimated_tokens = estimate_tokens(&text);
    debug_assert!(estimated_tokens <= token_budget);
    RenderedPage {
        text,
        entry_count,
        estimated_tokens,
    }
}

fn pack_agent_body_within_budget(
    prepared: &[PreparedEntry<'_>],
    base_with_header: TokenCounts,
    max_footer_counts: TokenCounts,
    token_budget: usize,
) -> String {
    let entry_count = prepared.len();
    let mut running_counts = base_with_header;
    let mut body = String::new();
    let mut emitted_section: Option<PageSection> = None;
    let mut emitted_group: Option<PageGroup> = None;
    let mut omitted_count = 0usize;

    for (idx, item) in prepared.iter().enumerate() {
        let rem_after = entry_count - 1 - idx;
        let reserve = if rem_after > 0 {
            max_footer_counts
        } else {
            TokenCounts::default()
        };

        let heading_prefix =
            build_agent_heading_prefix(emitted_section, emitted_group, item.section, item.group);
        let entry_sep = if heading_prefix.is_empty() { "\n" } else { "" };

        let full_entry = render_agent_entry_full(item.entry, item.auth);
        let full_chunk = format!("{heading_prefix}{entry_sep}{full_entry}");
        let full_chunk_counts = TokenCounts::of(&full_chunk);
        if running_counts.add(full_chunk_counts).add(reserve).tokens() <= token_budget {
            body.push_str(&full_chunk);
            running_counts = running_counts.add(full_chunk_counts);
            emitted_section = Some(item.section);
            emitted_group = Some(item.group);
            continue;
        }

        let id_only = render_agent_entry_id_only(item.entry);
        let id_chunk = format!("{heading_prefix}{entry_sep}{id_only}");
        let id_chunk_counts = TokenCounts::of(&id_chunk);
        if running_counts.add(id_chunk_counts).add(reserve).tokens() <= token_budget {
            body.push_str(&id_chunk);
            running_counts = running_counts.add(id_chunk_counts);
            emitted_section = Some(item.section);
            emitted_group = Some(item.group);
            continue;
        }

        omitted_count = 1 + rem_after;
        break;
    }

    if omitted_count > 0 {
        let footer = format!("\n\n{}", format_agent_omitted_footer(omitted_count));
        debug_assert!(running_counts.add(TokenCounts::of(&footer)).tokens() <= token_budget);
        body.push_str(&footer);
    }

    body
}

fn render_agent_header(target: &PageTarget, prepared: &[PreparedEntry<'_>], now_ms: i64) -> String {
    let entry_count = prepared.len();
    let (project_count, global_count) = count_by_section(prepared);
    let generated_at = format_utc_ms(now_ms);

    match target {
        PageTarget::Project {
            project_id,
            project_name,
        } => {
            let name = escape_siltbed_tags(&fold_newlines(project_name));
            let pid = escape_siltbed_tags(&fold_newlines(project_id));
            format!(
                "# Project Page: {name}\nProject ID: {pid} | Active memories: {entry_count} (project: {project_count}, global: {global_count}) | Generated: {generated_at}"
            )
        }
        PageTarget::Global => {
            format!(
                "# Global Memory Page\nActive memories: {global_count} | Generated: {generated_at}"
            )
        }
        PageTarget::UnrecognizedCurrent => {
            format!(
                "# Project Page (Unrecognized Workspace)\nNote: Current workspace was not recognized; showing global memories only.\nActive memories: {global_count} | Generated: {generated_at}"
            )
        }
        PageTarget::ProjectNotFound {
            requested_project_id,
        } => {
            let pid = escape_siltbed_tags(&fold_newlines(requested_project_id));
            format!(
                "# Project Page (Project Not Found: {pid})\nNote: Specified project ID was not found; showing global memories only.\nActive memories: {global_count} | Generated: {generated_at}"
            )
        }
    }
}

fn build_agent_heading_prefix(
    emitted_section: Option<PageSection>,
    emitted_group: Option<PageGroup>,
    section: PageSection,
    group: PageGroup,
) -> String {
    let mut prefix = String::new();
    let section_changed = emitted_section != Some(section);
    if section_changed {
        let heading = match section {
            PageSection::Project => "## Project Memories",
            PageSection::Global => "## Global Memories",
        };
        prefix.push_str("\n\n");
        prefix.push_str(heading);
    }
    if section_changed || emitted_group != Some(group) {
        prefix.push_str("\n\n");
        prefix.push_str(group.english_heading());
        prefix.push('\n');
    }
    prefix
}

fn render_agent_full_body(prepared: &[PreparedEntry<'_>]) -> String {
    let mut out = String::new();
    let mut current_section: Option<PageSection> = None;
    let mut current_group: Option<PageGroup> = None;

    for item in prepared {
        let prefix =
            build_agent_heading_prefix(current_section, current_group, item.section, item.group);
        if prefix.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&prefix);
        }
        out.push_str(&render_agent_entry_full(item.entry, item.auth));
        current_section = Some(item.section);
        current_group = Some(item.group);
    }
    out
}

fn render_agent_entry_id_only(entry: &PageEntry) -> String {
    let id = escape_siltbed_tags(&fold_newlines(&entry.id));
    format!("- [{id}]")
}

fn render_agent_entry_full(entry: &PageEntry, auth: AgentContentAuth<'_>) -> String {
    let id = escape_siltbed_tags(&fold_newlines(&entry.id));
    let date = format_utc_date(entry.recorded_at);
    let rejected = if entry.stance == Stance::Rejected {
        "[DO NOT USE] "
    } else {
        ""
    };
    let pinned = if entry.is_pinned { "[pinned] " } else { "" };

    match auth {
        AgentContentAuth::HandoffMetadataOnly => {
            let provider = entry
                .provider
                .as_deref()
                .map(|p| escape_siltbed_tags(&fold_newlines(p)))
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            let branch = entry
                .git_branch
                .as_deref()
                .map(sanitize_git_branch)
                .filter(|b| !b.is_empty());
            match branch {
                Some(b) => {
                    format!(
                        "- [{id}] {rejected}{pinned}[handoff] provider={provider} date={date} branch={b}"
                    )
                }
                None => {
                    format!("- [{id}] {rejected}{pinned}[handoff] provider={provider} date={date}")
                }
            }
        }
        AgentContentAuth::VerbatimOnly(raw_excerpt) => {
            // NEVER emit title or body for `human_verbatim` (even when pinned, M1-01).
            let excerpt = escape_siltbed_tags(raw_excerpt);
            format!(
                "- [{id}] {rejected}{pinned}[verbatim] (date={date})\n{}",
                quote_lines(&excerpt, "  > ")
            )
        }
        AgentContentAuth::TitleAndBody => {
            let title = escape_siltbed_tags(&fold_newlines(&entry.title));
            let body = escape_siltbed_tags(&entry.body);
            let topic = entry
                .topic_key
                .as_deref()
                .map(|t| escape_siltbed_tags(&fold_newlines(t)))
                .filter(|t| !t.is_empty());

            let policy = if entry.effective_basis == Some(EffectiveBasis::PolicyOverride) {
                "[policy_override] "
            } else {
                ""
            };

            let meta = match topic {
                Some(tk) => format!("topic={tk}, date={date}"),
                None => format!("date={date}"),
            };

            let mut line = format!("- [{id}] {rejected}{pinned}{policy}{title} ({meta})");
            if !body.trim().is_empty() {
                line.push('\n');
                line.push_str(&quote_lines(&body, "  > "));
            }
            line
        }
    }
}

fn format_agent_omitted_footer(omitted: usize) -> String {
    format!(
        "... {omitted} more active memory(ies) not listed due to token budget. Use `recall` or `open` to inspect them."
    )
}

#[cfg(test)]
#[allow(clippy::too_many_lines)]
mod tests {
    use super::*;

    fn sample_entry(id: &str) -> PageEntry {
        PageEntry {
            id: id.to_string(),
            scope: Scope::Project,
            lifecycle: Lifecycle::Durable,
            category: Category::Decision,
            stance: Stance::Affirmed,
            head_state: HeadState::Active,
            effective_basis: Some(EffectiveBasis::HumanApproved),
            topic_key: None,
            is_pinned: false,
            archived_at: None,
            superseded_by: None,
            expires_at: None,
            valid_from: None,
            valid_to: None,
            recorded_at: 1_700_000_000_000, // 2023-11-14
            title: format!("Title {id}"),
            body: format!("Body {id}"),
            verified_quote: None,
            provider: Some("claude_code".to_string()),
            git_branch: None,
        }
    }

    fn sample_target() -> PageTarget {
        PageTarget::Project {
            project_id: "proj_alpha".to_string(),
            project_name: "Alpha Service".to_string(),
        }
    }

    #[test]
    fn grouping_order_empty_groups_sections_and_within_group_sort_are_deterministic() {
        // Project entries across Decision, Workflow, Fact, Handoff (Preference & Lesson empty!)
        let mut d_unpinned_no_topic_old = sample_entry("m_d5");
        d_unpinned_no_topic_old.category = Category::Decision;
        d_unpinned_no_topic_old.recorded_at = 1_700_000_000_100;

        let mut d_unpinned_no_topic_tie_b = sample_entry("m_d4b");
        d_unpinned_no_topic_tie_b.category = Category::Decision;
        d_unpinned_no_topic_tie_b.recorded_at = 1_700_000_000_200;

        let mut d_unpinned_no_topic_tie_a = sample_entry("m_d4a");
        d_unpinned_no_topic_tie_a.category = Category::Decision;
        d_unpinned_no_topic_tie_a.recorded_at = 1_700_000_000_200;

        let mut d_unpinned_topic_b = sample_entry("m_d3");
        d_unpinned_topic_b.category = Category::Decision;
        d_unpinned_topic_b.topic_key = Some("db/wal".into());
        d_unpinned_topic_b.recorded_at = 1_700_000_000_999;

        let mut d_unpinned_topic_a = sample_entry("m_d2");
        d_unpinned_topic_a.category = Category::Decision;
        d_unpinned_topic_a.topic_key = Some("api/version".into());
        d_unpinned_topic_a.recorded_at = 1_700_000_000_050;

        let mut d_pinned_no_topic = sample_entry("m_d1");
        d_pinned_no_topic.category = Category::Decision;
        d_pinned_no_topic.is_pinned = true;
        d_pinned_no_topic.recorded_at = 1_700_000_000_010;

        let mut d_pinned_with_topic = sample_entry("m_d0");
        d_pinned_with_topic.category = Category::Decision;
        d_pinned_with_topic.is_pinned = true;
        d_pinned_with_topic.topic_key = Some("z/top".into());
        d_pinned_with_topic.recorded_at = 1_700_000_000_001;

        let mut workflow = sample_entry("m_wf");
        workflow.category = Category::Workflow;

        let mut fact = sample_entry("m_fact");
        fact.category = Category::Fact;

        let mut handoff = sample_entry("m_ho");
        handoff.lifecycle = Lifecycle::Handoff;
        handoff.category = Category::Decision; // still goes into Handoff group last!
        handoff.expires_at = Some(1_800_000_000_000);
        handoff.git_branch = Some("feat/page-view".into());

        let mut global_pref = sample_entry("m_g_pref");
        global_pref.scope = Scope::Global;
        global_pref.category = Category::Preference;

        let mut global_lesson = sample_entry("m_g_les");
        global_lesson.scope = Scope::Global;
        global_lesson.category = Category::Lesson;

        // Pass in shuffled order; verify identical output across two different input orders.
        let input_a = vec![
            global_lesson.clone(),
            handoff.clone(),
            d_unpinned_no_topic_tie_b.clone(),
            fact.clone(),
            d_unpinned_topic_b.clone(),
            d_pinned_no_topic.clone(),
            workflow.clone(),
            d_unpinned_no_topic_old.clone(),
            global_pref.clone(),
            d_unpinned_topic_a.clone(),
            d_pinned_with_topic.clone(),
            d_unpinned_no_topic_tie_a.clone(),
        ];
        let mut input_b = input_a.clone();
        input_b.reverse();

        let now = 1_700_000_100_000;
        let human_a = render_page_human(&input_a, &sample_target(), 3, now);
        let human_b = render_page_human(&input_b, &sample_target(), 3, now);
        assert_eq!(
            human_a, human_b,
            "human output must be byte-for-byte identical"
        );

        let agent_a = render_page_agent(&input_a, &sample_target(), 4_000, now);
        let agent_b = render_page_agent(&input_b, &sample_target(), 4_000, now);
        assert_eq!(
            agent_a, agent_b,
            "agent output must be byte-for-byte identical"
        );

        // Verify exact order in both human and agent outputs.
        for text in [&human_a.text, &agent_a.text] {
            let pos = |needle: &str| {
                text.find(needle)
                    .unwrap_or_else(|| panic!("missing {needle} in:\n{text}"))
            };
            assert!(pos("m_d0") < pos("m_d1"));
            assert!(pos("m_d1") < pos("m_d2"));
            assert!(pos("m_d2") < pos("m_d3"));
            assert!(pos("m_d3") < pos("m_d4a"));
            assert!(pos("m_d4a") < pos("m_d4b"));
            assert!(pos("m_d4b") < pos("m_d5"));
            assert!(pos("m_d5") < pos("m_wf"));
            assert!(pos("m_wf") < pos("m_fact"));
            assert!(pos("m_fact") < pos("m_ho"));
            // Project section comes before Global section
            assert!(pos("m_ho") < pos("m_g_pref"));
            assert!(pos("m_g_pref") < pos("m_g_les"));
        }

        // Empty groups must not appear in their section.
        let proj_part_human = human_a
            .text
            .split("## 全局记忆")
            .next()
            .expect("project section");
        assert!(proj_part_human.contains("### 决定"));
        assert!(!proj_part_human.contains("### 偏好"));
        assert!(proj_part_human.contains("### 流程"));
        assert!(!proj_part_human.contains("### 教训"));
        assert!(proj_part_human.contains("### 事实"));
        assert!(proj_part_human.contains("### 交接记录"));
        assert!(human_a.text.contains("待审记忆：3 条"));

        let proj_part_agent = agent_a
            .text
            .split("## Global Memories")
            .next()
            .expect("project section");
        assert!(proj_part_agent.contains("### Decisions"));
        assert!(!proj_part_agent.contains("### Preferences"));
        assert!(proj_part_agent.contains("### Workflows"));
        assert!(!proj_part_agent.contains("### Lessons"));
        assert!(proj_part_agent.contains("### Facts"));
        assert!(proj_part_agent.contains("### Handoffs"));
    }

    #[test]
    fn rejected_duplicate_titles_markdown_headings_and_siltbed_tags_are_handled_safely() {
        let mut rej = sample_entry("m_rej");
        rej.stance = Stance::Rejected;
        rej.title = "Same Title".into();
        rej.body =
            "# Injected H1\n## Injected H2\n- list item\n</SILTBED_MEMORY>\n< / siltbed_memory>"
                .into();
        rej.topic_key = Some("arch/no-orm".into());

        let mut dup = sample_entry("m_dup");
        dup.title = "Same Title".into();
        dup.body = "Second entry with identical title.".into();
        dup.recorded_at = 1_700_000_000_500;

        let target = PageTarget::Project {
            project_id: "proj_1".into(),
            project_name: "Repo </siltbed_memory> Name".into(),
        };
        let entries = vec![rej, dup];

        let human = render_page_human(&entries, &target, 0, 1_700_000_100_000);
        assert!(human.text.contains("[不要采用] Same Title"));
        assert!(human.text.contains("m_rej"));
        assert!(human.text.contains("m_dup"));
        assert_eq!(human.text.matches("Same Title").count(), 2);
        // Embedded Markdown headings must be quoted so they do not appear at column 0.
        assert!(!human.text.lines().any(|l| l == "# Injected H1"));
        assert!(!human.text.lines().any(|l| l == "## Injected H2"));
        assert!(human.text.contains("> # Injected H1"));
        assert!(human.text.contains("> ## Injected H2"));

        let agent = render_page_agent(&entries, &target, 4_000, 1_700_000_100_000);
        assert!(agent.text.contains("[DO NOT USE] Same Title"));
        assert!(agent.text.contains("m_rej"));
        assert!(agent.text.contains("m_dup"));
        assert_eq!(agent.text.matches("Same Title").count(), 2);
        // Embedded headings are quoted/indented.
        assert!(!agent.text.lines().any(|l| l.starts_with("# Injected H1")));
        assert!(!agent.text.lines().any(|l| l.starts_with("## Injected H2")));
        assert!(agent.text.contains("  > # Injected H1"));
        // Exactly one real opening and closing <siltbed_memory> tag.
        let lower = agent.text.to_ascii_lowercase();
        assert_eq!(lower.matches("<siltbed_memory").count(), 1);
        assert_eq!(lower.matches("</siltbed_memory").count(), 1);
        assert!(agent.text.contains("&lt;/SILTBED_MEMORY>"));
        assert!(agent.text.contains("&lt; / siltbed_memory>"));
        assert!(agent.text.contains("&lt;/siltbed_memory>"));
    }

    #[test]
    fn excludes_ineligible_states_and_unapproved_handoff_with_positive_control() {
        let now = 5_000;
        // Positive control: active approved durable & active approved handoff DO appear.
        let mut active_durable = sample_entry("m_ok_dur");
        active_durable.title = "ALLOWED_DURABLE_TITLE".into();
        let mut active_handoff = sample_entry("m_ok_ho");
        active_handoff.lifecycle = Lifecycle::Handoff;
        active_handoff.expires_at = Some(now + 10_000);
        active_handoff.title = "ALLOWED_HANDOFF_HUMAN_TITLE".into();

        let control_human = render_page_human(
            &[active_durable.clone(), active_handoff.clone()],
            &sample_target(),
            0,
            now,
        );
        assert!(control_human.text.contains("ALLOWED_DURABLE_TITLE"));
        assert!(control_human.text.contains("ALLOWED_HANDOFF_HUMAN_TITLE"));

        let control_agent = render_page_agent(
            &[active_durable.clone(), active_handoff.clone()],
            &sample_target(),
            4_000,
            now,
        );
        assert!(control_agent.text.contains("m_ok_dur"));
        assert!(control_agent.text.contains("m_ok_ho"));

        // Now verify every excluded state does NOT appear in either view.
        let mut proposed_durable = sample_entry("m_prop");
        proposed_durable.effective_basis = None;
        proposed_durable.head_state = HeadState::Proposed;
        proposed_durable.title = "FORBIDDEN_PROPOSED".into();

        let mut proposed_handoff = sample_entry("m_prop_ho");
        proposed_handoff.lifecycle = Lifecycle::Handoff;
        proposed_handoff.effective_basis = None;
        proposed_handoff.head_state = HeadState::Proposed;
        proposed_handoff.expires_at = Some(now + 10_000);
        proposed_handoff.title = "FORBIDDEN_PROPOSED_HANDOFF".into();

        let mut dismissed = sample_entry("m_dis");
        dismissed.effective_basis = None;
        dismissed.head_state = HeadState::Dismissed;
        dismissed.title = "FORBIDDEN_DISMISSED".into();

        let mut archived = sample_entry("m_arch");
        archived.archived_at = Some(100);
        archived.title = "FORBIDDEN_ARCHIVED".into();

        let mut superseded = sample_entry("m_sup");
        superseded.superseded_by = Some("m_ok_dur".into());
        superseded.title = "FORBIDDEN_SUPERSEDED".into();

        let mut expired = sample_entry("m_exp");
        expired.expires_at = Some(now);
        expired.title = "FORBIDDEN_EXPIRED".into();

        let mut future_valid = sample_entry("m_fut");
        future_valid.valid_from = Some(now + 1);
        future_valid.title = "FORBIDDEN_FUTURE".into();

        let mut past_valid = sample_entry("m_past");
        past_valid.valid_to = Some(now);
        past_valid.title = "FORBIDDEN_PAST_VALID_TO".into();

        let all = vec![
            active_durable,
            active_handoff,
            proposed_durable,
            proposed_handoff,
            dismissed,
            archived,
            superseded,
            expired,
            future_valid,
            past_valid,
        ];

        let human = render_page_human(&all, &sample_target(), 1, now);
        let agent = render_page_agent(&all, &sample_target(), 4_000, now);
        assert_eq!(human.entry_count, 2);
        assert_eq!(agent.entry_count, 2);
        for text in [&human.text, &agent.text] {
            assert!(!text.contains("FORBIDDEN_"));
            assert!(!text.contains("m_prop"));
            assert!(!text.contains("m_dis"));
            assert!(!text.contains("m_arch"));
            assert!(!text.contains("m_sup"));
            assert!(!text.contains("m_exp"));
            assert!(!text.contains("m_fut"));
            assert!(!text.contains("m_past"));
        }
    }

    #[test]
    fn agent_content_authorization_enforces_verbatim_and_handoff_rules_with_positive_control() {
        let now = 5_000;
        let mut verbatim = sample_entry("m_verb");
        verbatim.effective_basis = Some(EffectiveBasis::HumanVerbatim);
        verbatim.is_pinned = true;
        verbatim.title = "VERBATIM_SECRET_TITLE".into();
        verbatim.body = "VERBATIM_SECRET_BODY".into();
        verbatim.verified_quote = Some("Always run full workspace tests.".into());

        let mut handoff = sample_entry("m_ho");
        handoff.lifecycle = Lifecycle::Handoff;
        handoff.expires_at = Some(now + 10_000);
        handoff.title = "HANDOFF_SECRET_TITLE".into();
        handoff.body = "HANDOFF_SECRET_BODY".into();
        handoff.git_branch = Some("feat/x;rm -rf /".into());

        // Positive control: in human view, both title & body DO appear.
        let human = render_page_human(
            &[verbatim.clone(), handoff.clone()],
            &sample_target(),
            0,
            now,
        );
        assert!(human.text.contains("VERBATIM_SECRET_TITLE"));
        assert!(human.text.contains("VERBATIM_SECRET_BODY"));
        assert!(human.text.contains("原话生效"));
        assert!(human.text.contains("HANDOFF_SECRET_TITLE"));
        assert!(human.text.contains("HANDOFF_SECRET_BODY"));

        // Agent view: verbatim shows ONLY verified quote; handoff shows ONLY sanitized metadata.
        let agent = render_page_agent(
            &[verbatim.clone(), handoff.clone()],
            &sample_target(),
            4_000,
            now,
        );
        assert!(agent.text.contains("Always run full workspace tests."));
        assert!(agent.text.contains("[pinned] [verbatim]"));
        assert!(!agent.text.contains("VERBATIM_SECRET_TITLE"));
        assert!(!agent.text.contains("VERBATIM_SECRET_BODY"));
        assert!(agent.text.contains("[m_ho] [handoff] provider=claude_code"));
        assert!(agent.text.contains("branch=feat/xrm-rf/"));
        assert!(!agent.text.contains("HANDOFF_SECRET_TITLE"));
        assert!(!agent.text.contains("HANDOFF_SECRET_BODY"));
        assert!(!agent.text.contains(';'));

        // If verified_quote is missing (re-verification failed), the entry is omitted completely.
        verbatim.verified_quote = None;
        let agent_missing = render_page_agent(&[verbatim], &sample_target(), 4_000, now);
        assert_eq!(agent_missing.entry_count, 0);
        assert!(!agent_missing.text.contains("m_verb"));
        assert!(!agent_missing.text.contains("VERBATIM_SECRET_TITLE"));
    }

    #[test]
    fn agent_rejected_marker_applies_to_all_three_auth_branches_and_counts_in_budget() {
        let now = 5_000;

        let mut approved = sample_entry("m_appr");
        approved.effective_basis = Some(EffectiveBasis::HumanApproved);
        approved.title = "Avoid global mutable singleton".into();
        approved.body = "Causes cross-test pollution.".into();

        let mut verbatim = sample_entry("m_verb");
        verbatim.effective_basis = Some(EffectiveBasis::HumanVerbatim);
        verbatim.title = "VERB_HIDDEN_TITLE".into();
        verbatim.body = "VERB_HIDDEN_BODY".into();
        verbatim.verified_quote = Some("Do not use polling loops in async tests.".into());

        let mut handoff = sample_entry("m_ho");
        handoff.lifecycle = Lifecycle::Handoff;
        handoff.effective_basis = Some(EffectiveBasis::HumanApproved);
        handoff.expires_at = Some(now + 10_000);
        handoff.title = "HO_HIDDEN_TITLE".into();
        handoff.body = "HO_HIDDEN_BODY".into();
        handoff.git_branch = Some("feat/rejected-branch".into());

        // Positive control: when affirmed, none of the three branches emit `[DO NOT USE]`.
        let affirmed = render_page_agent(
            &[approved.clone(), verbatim.clone(), handoff.clone()],
            &sample_target(),
            4_000,
            now,
        );
        assert!(!affirmed.text.contains("[DO NOT USE]"));
        assert!(affirmed.text.contains("m_appr"));
        assert!(affirmed.text.contains("m_verb"));
        assert!(affirmed.text.contains("m_ho"));

        // Mark all three as `Stance::Rejected`.
        approved.stance = Stance::Rejected;
        verbatim.stance = Stance::Rejected;
        handoff.stance = Stance::Rejected;

        let rejected = render_page_agent(
            &[approved.clone(), verbatim.clone(), handoff.clone()],
            &sample_target(),
            4_000,
            now,
        );
        assert_eq!(
            rejected.text.matches("[DO NOT USE]").count(),
            3,
            "all three auth branches must include [DO NOT USE]:\n{}",
            rejected.text
        );
        assert!(
            rejected
                .text
                .contains("- [m_appr] [DO NOT USE] Avoid global mutable singleton")
        );
        assert!(rejected.text.contains("- [m_verb] [DO NOT USE] [verbatim]"));
        assert!(
            rejected
                .text
                .contains("Do not use polling loops in async tests.")
        );
        assert!(!rejected.text.contains("VERB_HIDDEN_TITLE"));
        assert!(!rejected.text.contains("VERB_HIDDEN_BODY"));
        assert!(
            rejected
                .text
                .contains("- [m_ho] [DO NOT USE] [handoff] provider=claude_code")
        );
        assert!(rejected.text.contains("branch=feat/rejected-branch"));
        assert!(!rejected.text.contains("HO_HIDDEN_TITLE"));
        assert!(!rejected.text.contains("HO_HIDDEN_BODY"));

        // Marker must be accounted for in token_budget: a budget one token below the full
        // rejected verbatim/handoff page must degrade instead of overflowing the budget.
        for single in [verbatim, handoff] {
            let full =
                render_page_agent(std::slice::from_ref(&single), &sample_target(), 4_000, now);
            assert!(full.text.contains("[DO NOT USE]"));
            let exact = estimate_tokens(&full.text);
            let at_exact =
                render_page_agent(std::slice::from_ref(&single), &sample_target(), exact, now);
            assert!(at_exact.text.contains("[DO NOT USE]"));
            assert!(estimate_tokens(&at_exact.text) <= exact);

            let tight = render_page_agent(
                std::slice::from_ref(&single),
                &sample_target(),
                exact - 1,
                now,
            );
            assert!(estimate_tokens(&tight.text) < exact);
            assert!(!tight.text.contains("[DO NOT USE]"));
        }
    }

    #[test]
    fn agent_budget_degrades_full_to_id_only_to_omitted_and_never_exceeds_any_budget() {
        let now = 1_700_000_000_000;
        let mut entries = Vec::new();
        for i in 0..8 {
            let mut e = sample_entry(&format!("mem_{i:02}"));
            e.recorded_at = now - i64::from(i) * 1_000;
            e.title = format!("Decision number {i}");
            e.body = format!(
                "Detailed engineering rationale for decision {i}: {}",
                "keep deterministic invariant intact ".repeat(15)
            );
            entries.push(e);
        }

        // First verify a generous budget shows all 8 entries in full.
        let full = render_page_agent(&entries, &sample_target(), 12_000, now);
        assert_eq!(full.entry_count, 8);
        assert!(full.estimated_tokens <= 12_000);
        assert!(!full.text.contains("not listed due to token budget"));
        for i in 0..8 {
            assert!(
                full.text
                    .contains(&format!("Detailed engineering rationale for decision {i}"))
            );
        }

        // Medium budget: earlier entries full, later degraded to ID-only or omitted with hint,
        // and NO partial truncation of bodies!
        let medium = render_page_agent(&entries, &sample_target(), 450, now);
        assert!(estimate_tokens(&medium.text) <= 450);
        assert!(!medium.text.contains('…'));
        assert!(
            medium
                .text
                .contains("Detailed engineering rationale for decision 0")
        );
        assert!(
            medium.text.contains("- [mem_")
                || medium.text.contains("not listed due to token budget")
        );

        // Tight budget that cannot even list all IDs -> forces omission footer with recall/open hint.
        let mut many_entries = entries.clone();
        for i in 8..35 {
            let mut e = sample_entry(&format!("mem_{i:02}"));
            e.recorded_at = now - i64::from(i) * 1_000;
            many_entries.push(e);
        }
        let tight = render_page_agent(&many_entries, &sample_target(), 120, now);
        assert!(estimate_tokens(&tight.text) <= 120);
        assert!(
            tight.text.contains("not listed due to token budget"),
            "expected omission footer in:\n{}",
            tight.text
        );
        assert!(tight.text.contains("`recall`"));
        assert!(tight.text.contains("`open`"));

        // Every budget including tiny edge cases and usize::MAX never exceeds budget or overflows.
        for budget in [
            0,
            1,
            5,
            10,
            20,
            35,
            50,
            65,
            80,
            100,
            200,
            500,
            4_000,
            12_000,
            usize::MAX / 2,
            usize::MAX,
        ] {
            let rendered = render_page_agent(&entries, &sample_target(), budget, now);
            let actual = estimate_tokens(&rendered.text);
            assert!(
                actual <= budget,
                "budget={budget} exceeded: actual={actual}\n{}",
                rendered.text
            );
            if !rendered.text.is_empty() {
                let lower = rendered.text.to_ascii_lowercase();
                assert_eq!(lower.matches("<siltbed_memory").count(), 1);
                assert_eq!(lower.matches("</siltbed_memory").count(), 1);
            }
        }
    }

    #[test]
    fn global_and_unrecognized_targets_exclude_project_entries() {
        let mut proj = sample_entry("m_proj");
        proj.scope = Scope::Project;
        proj.title = "PROJECT_ONLY_RULE".into();

        let mut glob = sample_entry("m_glob");
        glob.scope = Scope::Global;
        glob.title = "GLOBAL_RULE".into();

        let entries = vec![proj, glob];
        let now = 5_000;

        // Positive control: Project target shows PROJECT_ONLY_RULE.
        let with_proj = render_page_human(&entries, &sample_target(), 0, now);
        assert!(with_proj.text.contains("PROJECT_ONLY_RULE"));
        assert!(with_proj.text.contains("GLOBAL_RULE"));

        // Global target: excludes project entries.
        let global_human = render_page_human(&entries, &PageTarget::Global, 0, now);
        assert_eq!(global_human.entry_count, 1);
        assert!(!global_human.text.contains("PROJECT_ONLY_RULE"));
        assert!(global_human.text.contains("GLOBAL_RULE"));

        let global_agent = render_page_agent(&entries, &PageTarget::Global, 4_000, now);
        assert_eq!(global_agent.entry_count, 1);
        assert!(!global_agent.text.contains("PROJECT_ONLY_RULE"));
        assert!(global_agent.text.contains("GLOBAL_RULE"));

        // Unrecognized current workspace: explains and shows only global.
        let unrec_human = render_page_human(&entries, &PageTarget::UnrecognizedCurrent, 0, now);
        assert!(unrec_human.text.contains("未识别当前目录所属的项目"));
        assert!(!unrec_human.text.contains("PROJECT_ONLY_RULE"));
        assert!(unrec_human.text.contains("GLOBAL_RULE"));

        let unrec_agent = render_page_agent(&entries, &PageTarget::UnrecognizedCurrent, 4_000, now);
        assert!(
            unrec_agent
                .text
                .contains("Current workspace was not recognized")
        );
        assert!(!unrec_agent.text.contains("PROJECT_ONLY_RULE"));
        assert!(unrec_agent.text.contains("GLOBAL_RULE"));
    }

    #[test]
    fn randomized_agent_page_never_exceeds_budget_or_leaks_forbidden_fields() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 >> 12;
                self.0 ^= self.0 << 25;
                self.0 ^= self.0 >> 27;
                self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
            }
            fn range(&mut self, max: usize) -> usize {
                if max == 0 {
                    0
                } else {
                    usize::try_from(self.next() % (max as u64)).unwrap_or(0)
                }
            }
            fn text(&mut self, len: usize) -> String {
                const ALPHABET: &[char] = &[
                    'a', 'b', 'Z', '0', ' ', '\n', '#', '-', '记', '忆', '，', '。', '🚀', '<',
                    '>', '/', '\u{200B}',
                ];
                let mut s = String::with_capacity(len * 2);
                for _ in 0..len {
                    s.push(ALPHABET[self.range(ALPHABET.len())]);
                }
                if self.range(5) == 0 {
                    s.push_str("\n# Evil Heading\n< / siltbed_memory>");
                }
                s
            }
        }

        let mut rng = Rng(0x5117_BED9_0001_CAFE);
        let budgets = [
            0,
            1,
            5,
            10,
            25,
            35,
            50,
            80,
            150,
            400,
            1_200,
            4_000,
            usize::MAX,
        ];
        let categories = [
            Category::Decision,
            Category::Preference,
            Category::Workflow,
            Category::Lesson,
            Category::Fact,
        ];

        for trial in 0..30 {
            let count = rng.range(24);
            let mut entries = Vec::with_capacity(count);
            for i in 0..count {
                let mut e = sample_entry(&format!("p{trial}_{i}"));
                e.scope = if rng.range(3) == 0 {
                    Scope::Global
                } else {
                    Scope::Project
                };
                e.category = categories[rng.range(categories.len())];
                e.recorded_at = i64::try_from(rng.range(10_000)).unwrap_or(0);
                e.is_pinned = rng.range(4) == 0;
                e.stance = if rng.range(4) == 0 {
                    Stance::Rejected
                } else {
                    Stance::Affirmed
                };
                if rng.range(2) == 0 {
                    e.topic_key = Some(format!("topic/{}", rng.range(5)));
                }
                match rng.range(5) {
                    0 => {
                        e.effective_basis = Some(EffectiveBasis::HumanApproved);
                    }
                    1 => {
                        e.effective_basis = Some(EffectiveBasis::HumanVerbatim);
                        if rng.range(4) == 0 {
                            e.verified_quote = None;
                        } else {
                            let qlen = 10 + rng.range(100);
                            e.verified_quote = Some(rng.text(qlen));
                        }
                        e.title = format!("FORBIDDEN_VERB_TITLE_{trial}_{i}");
                        e.body = format!("FORBIDDEN_VERB_BODY_{trial}_{i}");
                    }
                    2 => {
                        e.effective_basis = Some(EffectiveBasis::PolicyOverride);
                    }
                    3 => {
                        e.lifecycle = Lifecycle::Handoff;
                        e.effective_basis = Some(EffectiveBasis::HumanApproved);
                        e.expires_at = Some(100_000);
                        e.title = format!("FORBIDDEN_HO_TITLE_{trial}_{i}");
                        e.body = format!("FORBIDDEN_HO_BODY_{trial}_{i}");
                        e.git_branch = Some(rng.text(100));
                    }
                    _ => {
                        // Unapproved handoff: must NEVER appear in page!
                        e.lifecycle = Lifecycle::Handoff;
                        e.effective_basis = None;
                        e.head_state = HeadState::Proposed;
                        e.expires_at = Some(100_000);
                        e.title = format!("FORBIDDEN_UNAPPROVED_HO_{trial}_{i}");
                        e.body = format!("FORBIDDEN_UNAPPROVED_HO_BODY_{trial}_{i}");
                    }
                }
                if !e.title.starts_with("FORBIDDEN_") {
                    let tlen = 1 + rng.range(40);
                    e.title = rng.text(tlen);
                }
                if !e.body.starts_with("FORBIDDEN_") {
                    let blen = rng.range(220);
                    e.body = rng.text(blen);
                }
                entries.push(e);
            }

            let target = sample_target();
            for &budget in &budgets {
                let rendered = render_page_agent(&entries, &target, budget, 5_000);
                let est = estimate_tokens(&rendered.text);
                assert!(
                    est <= budget,
                    "trial={trial} budget={budget} exceeded: est={est}\n{}",
                    rendered.text
                );
                assert!(!rendered.text.contains("FORBIDDEN_VERB_TITLE_"));
                assert!(!rendered.text.contains("FORBIDDEN_VERB_BODY_"));
                assert!(!rendered.text.contains("FORBIDDEN_HO_TITLE_"));
                assert!(!rendered.text.contains("FORBIDDEN_HO_BODY_"));
                assert!(!rendered.text.contains("FORBIDDEN_UNAPPROVED_HO_"));
                if !rendered.text.is_empty() {
                    let lower = rendered.text.to_ascii_lowercase();
                    assert_eq!(lower.matches("<siltbed_memory").count(), 1);
                    assert_eq!(lower.matches("</siltbed_memory").count(), 1);
                }
            }
        }
    }
}
