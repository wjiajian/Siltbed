import type {
  EventWindowView,
  PendingReviewItemView,
  SearchHitView,
  SearchInput,
  SearchResultView,
  SearchSemanticModeView,
  SessionEventItemView,
  SessionListItemView,
  SessionMemoryItemView,
} from "../bindings";
import { countUnicodeChars } from "../utils/highlight";

function todayAt(hour: number, minute: number): number {
  const d = new Date();
  d.setHours(hour, minute, 0, 0);
  return d.getTime();
}

function daysAgoAt(days: number, hour: number, minute: number): number {
  const d = new Date();
  d.setDate(d.getDate() - days);
  d.setHours(hour, minute, 0, 0);
  return d.getTime();
}

export interface MockRawEvent {
  event_id: string;
  ordinal: number;
  role: SessionEventItemView["role"];
  author_kind: SessionEventItemView["author_kind"];
  occurred_at: number | null;
  /** Raw text BEFORE invisible-character stripping (so `next_text_from` reflects raw chars). */
  rawText: string;
  inherited: boolean;
}

export interface MockSessionBundle {
  session: SessionListItemView;
  events: MockRawEvent[];
  memories: SessionMemoryItemView[];
}

const SLICE_RAW_CHARS = 4000;

/**
 * Simulates `siltbed-app`'s raw-char slicing + display sanitization so mock long messages exercise
 * the exact `next_text_from` contract (invisible chars stripped -> displayed text shorter than raw).
 */
export function sliceMockRawEvent(ev: MockRawEvent, textFrom: number): SessionEventItemView {
  const rawChars = Array.from(ev.rawText);
  const totalChars = rawChars.length;
  const start = Math.max(0, Math.min(totalChars, textFrom));
  const end = Math.min(totalChars, start + SLICE_RAW_CHARS);
  const rawSlice = rawChars.slice(start, end).join("");
  const cleaned = rawSlice.replace(/\u200B|\uFEFF/g, "");
  const hiddenChars = cleaned.length !== rawSlice.length;
  const nextTextFrom = end < totalChars && rawSlice.length > 0 ? end : null;

  return {
    event_id: ev.event_id,
    ordinal: ev.ordinal,
    role: ev.role,
    author_kind: ev.author_kind,
    occurred_at: ev.occurred_at,
    text: cleaned,
    text_from: start,
    total_chars: totalChars,
    next_text_from: nextTextFrom,
    inherited: ev.inherited,
    hidden_chars: hiddenChars,
  };
}

function build110kLogMessage(): { rawText: string; quote: string; quoteCharStart: number } {
  const unit = "2026-12-27 09:10:00 [INFO] 分片校验通过，耗时 12ms，校验和 ok。\n";
  // Inject occasional zero-width spaces so raw char length > displayed length!
  const prefixBlock = (unit + "\u200B").repeat(1200); // ~51,600 raw chars
  const quote = "单批导出超过两万行时自动切分文件，每份不超过 20000 行。";
  const middle = `\n=== 关键结论 ===\n${quote}\n=== 继续日志 ===\n`;
  const suffixBlock = unit.repeat(1450); // ~60,900 raw chars
  const rawText = `${prefixBlock}${middle}${suffixBlock}`; // > 110,000 raw chars!
  const quoteCharStart = Array.from(prefixBlock).length + Array.from("\n=== 关键结论 ===\n").length;
  return { rawText, quote, quoteCharStart };
}

function build300EventsBundle(): MockSessionBundle {
  const sessionId = "silt-ses-300";
  const events: MockRawEvent[] = [];
  const memories: SessionMemoryItemView[] = [];
  const baseTime = daysAgoAt(2, 10, 0);

  for (let i = 0; i < 300; i++) {
    const t = baseTime + i * 20_000;
    let role: MockRawEvent["role"] = i % 2 === 0 ? "user" : "assistant";
    let author_kind: MockRawEvent["author_kind"] = i % 2 === 0 ? "human" : "agent";
    let rawText =
      i % 2 === 0
        ? `第 ${i + 1} 条用户说明：核对报表导出任务 #${i + 1} 的字段顺序与编码格式。`
        : `第 ${i + 1} 条助手回复：已确认任务 #${i + 1} 使用无 BOM UTF-8，并补充单元测试验证边界情况。`;

    // Insert periodic harness runs to test collapsed rows inside long sessions.
    if (i % 35 === 10 || i % 35 === 11) {
      role = "system";
      author_kind = "harness";
      rawText = `[程序上下文注入 #${i + 1}] 当前工作区分支 main，测试集全部通过。`;
    }

    events.push({
      event_id: `evt-300-${i}`,
      ordinal: i,
      role,
      author_kind,
      occurred_at: t,
      rawText,
      inherited: false,
    });
  }

  // Add periodic cards across the 300-message session, including tall cards (collapsible > 6 lines)
  // and multi-card anchors so browser scroll-stability tests can exercise card expansion, prepend,
  // and `only_human` switching!
  const anchorOrdinals = [40, 80, 120, 160, 200, 240, 270, 286];
  for (let k = 0; k < anchorOrdinals.length; k++) {
    const ord = anchorOrdinals[k]!;
    const ev = events[ord]!;
    const memId = `mem-300-${k}`;
    const verId = `ver-300-${k}`;
    const isPending = k >= anchorOrdinals.length - 2;
    const isTall = k % 2 === 0;
    const body = isTall
      ? [
          `第 ${k + 1} 条长规则说明：导出校验流程必须逐项执行以下约定。`,
          "1. 所有分片统一采用无 BOM UTF-8 编码。",
          "2. 金额字段以分为单位存储，避免浮点误差。",
          "3. 跨月区间由汇总引擎自动拼接，禁止手工改文件。",
          "4. 单批超过两万行时自动分卷并附校验清单。",
          "5. 夜间任务失败后最多重试三次，第三次失败立刻通知值班同学。",
          "6. 所有导出回执保留十四天以备审计复查。",
          "7. 任何改动必须附带回归测试记录。",
        ].join("\n")
      : `核对报表导出任务 #${ord + 1} 的字段顺序与编码格式，确保导出结果稳定一致。`;

    const pendingItem: PendingReviewItemView | null = isPending
      ? {
          memory_id: memId,
          scope: "project",
          project_id: "proj-morning-report",
          lifecycle: "durable",
          topic_key: `long-ses-rule-${k}`,
          head_version_id: verId,
          head_state: "proposed",
          head_category: "workflow",
          head_stance: "affirmed",
          head_title: `长对话规则 ${k + 1}`,
          head_body: body,
          head_reason: "从 300 条长对话整理出的规则",
          head_content_hash: `${(k + 1).toString(16).padStart(2, "0")}`.repeat(32),
          head_recorded_at: ev.occurred_at! + 10_000,
          head_valid_from: null,
          head_valid_to: null,
          head_expires_at: null,
          head_supersedes_memory_id: null,
          head_provider: "claude_code",
          head_native_session_id: "ses-mock-300",
          effective_version_id: null,
          effective_basis: null,
          effective_detail: null,
          pinned_at: null,
          needs_approval: true,
          pending_archive_proposal: null,
          pending_supersede: null,
          head_evidence: [
            {
              ord: 0,
              quote: `核对报表导出任务 #${ord + 1} 的字段顺序与编码格式。`,
              event_id: ev.event_id,
              source_state: "matched",
              span: { char_start: 10, char_end: 36 },
              denial_reasons: [
                { code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" },
              ],
              gate_version: 1,
              checked_at: ev.occurred_at! + 10_000,
              hidden_chars: false,
            },
          ],
          effective_evidence_stale: false,
          hidden_chars: false,
        }
      : null;

    memories.push({
      memory: {
        memory_id: memId,
        version_id: verId,
        scope: "project",
        project_id: "proj-morning-report",
        lifecycle: "durable",
        topic_key: `long-ses-rule-${k}`,
        category: "workflow",
        stance: "affirmed",
        title: `长对话规则 ${k + 1}`,
        body_excerpt: body.slice(0, 120),
        body_chars: countUnicodeChars(body),
        head_state: isPending ? "proposed" : "active",
        effective_basis: isPending ? null : "human_approved",
        has_pending_update: false,
        pinned: false,
        archived_at: null,
        superseded_by: null,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        active_now: true,
        recorded_at: ev.occurred_at! + 10_000,
        approved_at: isPending ? null : ev.occurred_at! + 15_000,
        provider: "claude_code",
        hidden_chars: false,
      },
      body,
      is_head: true,
      is_effective: !isPending,
      head_state: isPending ? "proposed" : "active",
      submitted_here: true,
      submitted_provider: "claude_code",
      submitted_native_session_id: "ses-mock-300",
      effective_body: null,
      evidence: [
        {
          evidence: {
            ord: 0,
            quote: `核对报表导出任务 #${ord + 1} 的字段顺序与编码格式。`,
            event_id: ev.event_id,
            source_state: "matched",
            span: { char_start: 10, char_end: 36 },
            denial_reasons: isPending
              ? [{ code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" }]
              : [],
            gate_version: 1,
            checked_at: ev.occurred_at! + 10_000,
            hidden_chars: false,
          },
          in_session: true,
          ordinal: ev.ordinal,
        },
      ],
      placement: { event_id: ev.event_id, ordinal: ev.ordinal },
      pending: pendingItem,
      hidden_chars: false,
    });
  }

  return {
    session: {
      session_id: sessionId,
      provider: "claude_code",
      native_session_id: "ses-mock-300",
      title: "三百条消息长对话",
      title_source: "native",
      project_id: "proj-morning-report",
      started_at: baseTime,
      last_event_at: baseTime + 299 * 20_000,
      event_count: 300,
      human_count: events.filter((e) => e.author_kind === "human" && e.role === "user").length,
      child_count: 0,
      parent_session_id: null,
      memory_count: memories.length,
      pending_count: memories.filter((m) => m.pending !== null).length,
      text_purged: false,
      hidden_chars: false,
    },
    events,
    memories,
  };
}

export function createMockSessionBundles(
  pendingItems: readonly PendingReviewItemView[],
): MockSessionBundle[] {
  const pendingUtf8 = pendingItems.find((p) => p.memory_id === "mem-pending-utf8") ?? null;
  const pendingUpdate = pendingItems.find((p) => p.memory_id === "mem-pending-update") ?? null;
  const pendingUnmatched =
    pendingItems.find((p) => p.memory_id === "mem-pending-unmatched") ?? null;
  const pendingArchive = pendingItems.find((p) => p.memory_id === "mem-pending-archive") ?? null;

  // 1. Main showcase session matching design `n-conv.png`, with children + grandchild,
  //    all 4 speaker types, multiple card statuses, update diff card, and pending dock!
  const sesMainEvents: MockRawEvent[] = [
    {
      event_id: "evt-mock-utf8",
      ordinal: 0,
      role: "user",
      author_kind: "human",
      occurred_at: todayAt(9, 2),
      rawText: "给报表页加一个导出按钮，导出的文件统一用 UTF-8。",
      inherited: false,
    },
    {
      event_id: "evt-main-h1",
      ordinal: 1,
      role: "system",
      author_kind: "harness",
      occurred_at: todayAt(9, 2) + 5_000,
      rawText: "[环境注入] 仓库路径 /workspace/morning-report",
      inherited: false,
    },
    {
      event_id: "evt-main-h2",
      ordinal: 2,
      role: "system",
      author_kind: "harness",
      occurred_at: todayAt(9, 2) + 6_000,
      rawText: "[环境注入] 已加载项目记忆 5 条",
      inherited: false,
    },
    {
      event_id: "evt-main-h3",
      ordinal: 3,
      role: "system",
      author_kind: "compaction",
      occurred_at: todayAt(9, 3),
      rawText: "[会话压缩摘要] 已核对报表导出接口定义。",
      inherited: false,
    },
    {
      event_id: "evt-mock-utf8-a1",
      ordinal: 4,
      role: "assistant",
      author_kind: "agent",
      occurred_at: todayAt(9, 4),
      rawText:
        "已经加好了。导出走后台任务，大表不会卡住页面。\n\n- 编码固定为 **UTF-8**，带表头\n- 执行脚本：`./scripts/export-report.sh --encoding=utf-8`",
      inherited: false,
    },
    {
      event_id: "evt-main-u2",
      ordinal: 5,
      role: "user",
      author_kind: "human",
      occurred_at: todayAt(9, 8),
      rawText: "导出到一半断网了会怎样？",
      inherited: false,
    },
    {
      event_id: "evt-mock-retry-b1",
      ordinal: 6,
      role: "assistant",
      author_kind: "agent",
      occurred_at: todayAt(9, 9),
      rawText: "会自动重试，最多五次。这是 12 月 5 日定下的，记忆里有。",
      inherited: false,
    },
    {
      event_id: "evt-mock-retry",
      ordinal: 7,
      role: "user",
      author_kind: "human",
      occurred_at: todayAt(9, 11),
      rawText: "失败了要重试，最多三次就停。",
      inherited: false,
    },
    {
      event_id: "evt-mock-retry-a1",
      ordinal: 8,
      role: "assistant",
      author_kind: "agent",
      occurred_at: todayAt(9, 12),
      rawText: "改成三次了，第三次失败后停下并报错。这条会改动你批准过的记忆，所以我只提交，等你批准。",
      inherited: false,
    },
    {
      event_id: "evt-main-other-agent",
      ordinal: 9,
      role: "user",
      author_kind: "agent",
      occurred_at: todayAt(9, 25),
      rawText: "子代理回传：导出文件已在三种表格软件里完成兼容性验证，表头显示正常。",
      inherited: false,
    },
    {
      event_id: "evt-main-unknown",
      ordinal: 10,
      role: "user",
      author_kind: "unknown",
      occurred_at: todayAt(9, 28),
      rawText: "（外部脚本回传字段）export_check_status=ok",
      inherited: false,
    },
    {
      event_id: "evt-main-date",
      ordinal: 11,
      role: "user",
      author_kind: "human",
      occurred_at: todayAt(9, 31),
      rawText: "导出的文件名里要带日期。",
      inherited: false,
    },
    {
      event_id: "evt-main-date-a",
      ordinal: 12,
      role: "assistant",
      author_kind: "agent",
      occurred_at: todayAt(9, 33),
      rawText: "好，文件名现在是「报表-2026-12-27」这种写法。",
      inherited: false,
    },
  ];

  const sesMainMemories: SessionMemoryItemView[] = [
    {
      memory: {
        memory_id: "mem-pending-utf8",
        version_id: "ver-utf8-1",
        scope: "project",
        project_id: "proj-morning-report",
        lifecycle: "durable",
        topic_key: "export-encoding",
        category: "preference",
        stance: "affirmed",
        title: "导出文件统一用 UTF-8",
        body_excerpt: "所有导出的文件，编码固定为 UTF-8，带表头。",
        body_chars: 23,
        head_state: "proposed",
        effective_basis: null,
        has_pending_update: false,
        pinned: false,
        archived_at: null,
        superseded_by: null,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        active_now: true,
        recorded_at: todayAt(9, 4),
        approved_at: null,
        provider: "claude_code",
        hidden_chars: false,
      },
      body: "所有导出的文件，编码固定为 UTF-8，带表头。",
      is_head: true,
      is_effective: false,
      head_state: "proposed",
      submitted_here: true,
      submitted_provider: "claude_code",
      submitted_native_session_id: "ses-mock-1",
      effective_body: null,
      evidence: [
        {
          evidence: {
            ord: 0,
            quote: "给报表页加一个导出按钮，导出的文件统一用 UTF-8。",
            event_id: "evt-mock-utf8",
            source_state: "matched",
            span: { char_start: 0, char_end: 25 },
            denial_reasons: [
              { code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" },
            ],
            gate_version: 1,
            checked_at: todayAt(9, 4),
            hidden_chars: false,
          },
          in_session: true,
          ordinal: 0,
        },
      ],
      placement: { event_id: "evt-mock-utf8", ordinal: 0 },
      pending: pendingUtf8,
      hidden_chars: false,
    },
    {
      memory: {
        memory_id: "mem-pending-update",
        version_id: "ver-upd-2",
        scope: "project",
        project_id: "proj-morning-report",
        lifecycle: "durable",
        topic_key: "retry-limit",
        category: "decision",
        stance: "affirmed",
        title: "重试最多三次",
        body_excerpt: "任务失败后重试，最多三次，之后停下并报错。",
        body_chars: 20,
        head_state: "proposed",
        effective_basis: "human_approved",
        has_pending_update: true,
        pinned: false,
        archived_at: null,
        superseded_by: null,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        active_now: true,
        recorded_at: todayAt(9, 12),
        approved_at: null,
        provider: "claude_code",
        hidden_chars: false,
      },
      body: "任务失败后重试，最多三次，之后停下并报错。",
      is_head: true,
      is_effective: false,
      head_state: "proposed",
      submitted_here: true,
      submitted_provider: "claude_code",
      submitted_native_session_id: "ses-mock-1",
      effective_body: {
        version_id: "ver-upd-1",
        body: "任务失败后重试，最多五次，之后停下并报错。",
        hidden_chars: false,
      },
      evidence: [
        {
          evidence: {
            ord: 0,
            quote: "失败了要重试，最多三次就停。",
            event_id: "evt-mock-retry",
            source_state: "matched",
            span: { char_start: 0, char_end: 14 },
            denial_reasons: [
              {
                code: "existing_effective_protected",
                label: "这条记忆已有生效版本，不能自动覆盖",
              },
            ],
            gate_version: 1,
            checked_at: todayAt(9, 12),
            hidden_chars: false,
          },
          in_session: true,
          ordinal: 7,
        },
      ],
      placement: { event_id: "evt-mock-retry", ordinal: 7 },
      pending: pendingUpdate,
      hidden_chars: false,
    },
    {
      memory: {
        memory_id: "mem-eff-export-date",
        version_id: "ver-date-1",
        scope: "project",
        project_id: "proj-morning-report",
        lifecycle: "durable",
        topic_key: "export-filename-date",
        category: "preference",
        stance: "affirmed",
        title: "导出的文件名带日期",
        body_excerpt: "导出的文件名里要带日期。",
        body_chars: 12,
        head_state: "active",
        effective_basis: "human_verbatim",
        has_pending_update: false,
        pinned: false,
        archived_at: null,
        superseded_by: null,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        active_now: true,
        recorded_at: todayAt(9, 33),
        approved_at: null,
        provider: "claude_code",
        hidden_chars: false,
      },
      body: "导出的文件名里要带日期。",
      is_head: true,
      is_effective: true,
      head_state: "active",
      submitted_here: true,
      submitted_provider: "claude_code",
      submitted_native_session_id: "ses-mock-1",
      effective_body: null,
      evidence: [
        {
          evidence: {
            ord: 0,
            quote: "导出的文件名里要带日期。",
            event_id: "evt-main-date",
            source_state: "matched",
            span: { char_start: 0, char_end: 12 },
            denial_reasons: [],
            gate_version: 1,
            checked_at: todayAt(9, 33),
            hidden_chars: false,
          },
          in_session: true,
          ordinal: 11,
        },
      ],
      placement: { event_id: "evt-main-date", ordinal: 11 },
      pending: null,
      hidden_chars: false,
    },
  ];

  // Child sessions + grandchild for hierarchy tree testing
  const child1: MockSessionBundle = {
    session: {
      session_id: "silt-ses-1-c1",
      provider: "codex",
      native_session_id: "ses-mock-1-c1",
      title: "检查导出格式",
      title_source: "native",
      project_id: "proj-morning-report",
      started_at: todayAt(9, 6),
      last_event_at: todayAt(9, 11),
      event_count: 2,
      human_count: 1,
      child_count: 1,
      parent_session_id: "silt-ses-1",
      memory_count: 0,
      pending_count: 0,
      text_purged: false,
      hidden_chars: false,
    },
    events: [
      {
        event_id: "evt-c1-1",
        ordinal: 0,
        role: "user",
        author_kind: "human",
        occurred_at: todayAt(9, 6),
        rawText: "检查导出的文件在常见表格软件里能不能正常打开。",
        inherited: false,
      },
      {
        event_id: "evt-c1-2",
        ordinal: 1,
        role: "assistant",
        author_kind: "agent",
        occurred_at: todayAt(9, 10),
        rawText: "三种软件都能打开，中文正常，表头在第一行。",
        inherited: false,
      },
    ],
    memories: [],
  };

  const grandchild1: MockSessionBundle = {
    session: {
      session_id: "silt-ses-1-c1-g1",
      provider: "antigravity",
      native_session_id: "ses-mock-1-c1-g1",
      title: "核对 Excel BOM 兼容性",
      title_source: "native",
      project_id: "proj-morning-report",
      started_at: todayAt(9, 8),
      last_event_at: todayAt(9, 9),
      event_count: 2,
      human_count: 1,
      child_count: 0,
      parent_session_id: "silt-ses-1-c1",
      memory_count: 0,
      pending_count: 0,
      text_purged: false,
      hidden_chars: false,
    },
    events: [
      {
        event_id: "evt-g1-1",
        ordinal: 0,
        role: "user",
        author_kind: "human",
        occurred_at: todayAt(9, 8),
        rawText: "确认旧版表格软件读取无 BOM 的 UTF-8 不会乱码。",
        inherited: false,
      },
      {
        event_id: "evt-g1-2",
        ordinal: 1,
        role: "assistant",
        author_kind: "agent",
        occurred_at: todayAt(9, 9),
        rawText: "已实测，表头与中文字段均正常显示。",
        inherited: false,
      },
    ],
    memories: [],
  };

  const child2: MockSessionBundle = {
    session: {
      session_id: "silt-ses-1-c2",
      provider: "antigravity",
      native_session_id: "ses-mock-1-c2",
      title: "写重试测试",
      title_source: "native",
      project_id: "proj-morning-report",
      started_at: todayAt(9, 14),
      last_event_at: todayAt(9, 22),
      event_count: 2,
      human_count: 1,
      child_count: 0,
      parent_session_id: "silt-ses-1",
      memory_count: 0,
      pending_count: 0,
      text_purged: false,
      hidden_chars: false,
    },
    events: [
      {
        event_id: "evt-c2-1",
        ordinal: 0,
        role: "user",
        author_kind: "human",
        occurred_at: todayAt(9, 14),
        rawText: "给重试写测试。",
        inherited: false,
      },
      {
        event_id: "evt-c2-2",
        ordinal: 1,
        role: "assistant",
        author_kind: "agent",
        occurred_at: todayAt(9, 20),
        rawText: "写了四个测试：第一次就成功、第二次成功、第三次成功、三次都失败。全部通过。",
        inherited: false,
      },
    ],
    memories: [],
  };

  // 2. All 6 evidence states showcase session (`silt-ses-ev6`)
  const ev6Events: MockRawEvent[] = [
    {
      event_id: "evt-ev6-0",
      ordinal: 0,
      role: "user",
      author_kind: "human",
      occurred_at: daysAgoAt(1, 16, 10),
      rawText: "上线前把所有静态资源压缩一遍，并保留构建清单。",
      inherited: false,
    },
    {
      event_id: "evt-ev6-1",
      ordinal: 1,
      role: "assistant",
      author_kind: "agent",
      occurred_at: daysAgoAt(1, 16, 12),
      rawText: "已加上静态资源压缩步骤和清单输出。",
      inherited: false,
    },
    {
      event_id: "evt-ev6-2",
      ordinal: 2,
      role: "user",
      author_kind: "human",
      occurred_at: daysAgoAt(1, 16, 20),
      rawText: "图片现在会自动复制了，打包说明改一下。",
      inherited: false,
    },
    {
      event_id: "evt-ev6-3",
      ordinal: 3,
      role: "assistant",
      author_kind: "agent",
      occurred_at: daysAgoAt(1, 16, 22),
      rawText: "说明改好了。原来「手工复制图片」那条已经过时，我提议归档。",
      inherited: false,
    },
    {
      event_id: "evt-ev6-4",
      ordinal: 4,
      role: "user",
      author_kind: "human",
      occurred_at: daysAgoAt(1, 16, 30),
      rawText: "上线前把图片压一压。",
      inherited: false,
    },
    {
      event_id: "evt-ev6-5",
      ordinal: 5,
      role: "assistant",
      author_kind: "agent",
      occurred_at: daysAgoAt(1, 16, 33),
      rawText: "已把图片都压到 300 KB 以内，并整理了全部核对项。",
      inherited: false,
    },
    {
      event_id: "evt-ev6-6",
      ordinal: 6,
      role: "user",
      author_kind: "human",
      occurred_at: daysAgoAt(1, 16, 40),
      rawText: "保持简单就好。保持简单就好。",
      inherited: false,
    },
    {
      event_id: "evt-ev6-7",
      ordinal: 7,
      role: "assistant",
      author_kind: "agent",
      occurred_at: daysAgoAt(1, 16, 45),
      rawText: "收到，已整理完本轮打包与压缩的全部记录。",
      inherited: false,
    },
  ];

  const makeEv6Card = (
    id: string,
    title: string,
    body: string,
    sourceState: "matched" | "unmatched" | "ambiguous" | "pending" | "stale" | "purged",
    quote: string,
    opts: {
      inSession: boolean;
      eventId: string | null;
      ordinal: number | null;
      placementIdx: number;
      recordedAt: number;
      pending?: PendingReviewItemView | null;
      archived?: boolean;
      dismissed?: boolean;
      basis?: "human_approved" | "human_verbatim" | null;
    },
  ): SessionMemoryItemView => ({
    memory: {
      memory_id: id,
      version_id: `ver-${id}`,
      scope: "project",
      project_id: "proj-mini-site",
      lifecycle: "durable",
      topic_key: id,
      category: "workflow",
      stance: "affirmed",
      title,
      body_excerpt: body,
      body_chars: countUnicodeChars(body),
      head_state: opts.pending ? "proposed" : opts.dismissed ? "dismissed" : "active",
      effective_basis: opts.basis ?? null,
      has_pending_update: false,
      pinned: false,
      archived_at: opts.archived ? opts.recordedAt + 5_000 : null,
      superseded_by: null,
      valid_from: null,
      valid_to: null,
      expires_at: null,
      active_now: true,
      recorded_at: opts.recordedAt,
      approved_at: opts.basis === "human_approved" ? opts.recordedAt + 2_000 : null,
      provider: "antigravity",
      hidden_chars: false,
    },
    body,
    is_head: true,
    is_effective: opts.basis !== null && opts.basis !== undefined && !opts.archived,
    head_state: opts.pending ? "proposed" : opts.dismissed ? "dismissed" : "active",
    submitted_here: true,
    submitted_provider: "antigravity",
    submitted_native_session_id: "ses-mock-3",
    effective_body: null,
    evidence: [
      {
        evidence: {
          ord: 0,
          quote,
          event_id: opts.eventId,
          source_state: sourceState,
          span: sourceState === "matched" ? { char_start: 0, char_end: quote.length } : null,
          denial_reasons: [],
          gate_version: 1,
          checked_at: opts.recordedAt,
          hidden_chars: false,
        },
        in_session: opts.inSession,
        ordinal: opts.ordinal,
      },
    ],
    placement: {
      event_id: ev6Events[opts.placementIdx]!.event_id,
      ordinal: ev6Events[opts.placementIdx]!.ordinal,
    },
    pending: opts.pending ?? null,
    hidden_chars: false,
  });

  const sesEv6Memories: SessionMemoryItemView[] = [
    // 1. matched + in_session (ONLY ONE with solid border, connector line, message frame!)
    makeEv6Card(
      "mem-ev6-matched",
      "上线前压缩静态资源并保留清单",
      "上线前把所有静态资源压缩一遍，并保留构建清单。",
      "matched",
      "上线前把所有静态资源压缩一遍，并保留构建清单。",
      {
        inSession: true,
        eventId: "evt-ev6-0",
        ordinal: 0,
        placementIdx: 0,
        recordedAt: daysAgoAt(1, 16, 12),
        basis: "human_verbatim",
      },
    ),
    // 2. archive proposal (matched in DIFFERENT session -> dashed, no connector!)
    makeEv6Card(
      "mem-pending-archive",
      "手工复制图片",
      "打包完成后，手工把图片复制到输出目录。",
      "matched",
      "打包完记得把图片复制过去。",
      {
        inSession: false,
        eventId: "evt-mock-arch",
        ordinal: null,
        placementIdx: 2,
        recordedAt: daysAgoAt(1, 16, 22),
        pending: pendingArchive,
        basis: "human_approved",
      },
    ),
    // 3. unmatched -> dashed, no connector, no message frame
    makeEv6Card(
      "mem-pending-unmatched",
      "图片压到 300 KB 以内再上线",
      "上线前把所有图片压到 300 KB 以内。",
      "unmatched",
      "图片都压到 300 KB 以内再上线。",
      {
        inSession: false,
        eventId: null,
        ordinal: null,
        placementIdx: 5,
        recordedAt: daysAgoAt(1, 16, 33),
        pending: pendingUnmatched,
      },
    ),
    // 4. ambiguous -> dashed
    makeEv6Card(
      "mem-ev6-ambiguous",
      "打包脚本保持简洁",
      "打包脚本保持简单，不引入多余插件。",
      "ambiguous",
      "保持简单就好。",
      {
        inSession: false,
        eventId: null,
        ordinal: null,
        placementIdx: 6,
        recordedAt: daysAgoAt(1, 16, 41),
        dismissed: true,
      },
    ),
    // 5. pending -> dashed
    makeEv6Card(
      "mem-ev6-pending",
      "发布前检查构建产物大小",
      "每次发布前核对输出目录体积不超过阈值。",
      "pending",
      "发布前看一眼产物大小。",
      {
        inSession: false,
        eventId: null,
        ordinal: null,
        placementIdx: 7,
        recordedAt: daysAgoAt(1, 16, 46),
        basis: "human_approved",
      },
    ),
    // 6. stale -> dashed
    makeEv6Card(
      "mem-ev6-stale",
      "旧版构建缓存目录清理",
      "每次升级打包工具后清空旧缓存目录。",
      "stale",
      "升级后把旧缓存目录清掉。",
      {
        inSession: false,
        eventId: null,
        ordinal: null,
        placementIdx: 7,
        recordedAt: daysAgoAt(1, 16, 47),
        archived: true,
      },
    ),
    // 7. purged -> dashed
    makeEv6Card(
      "mem-ev6-purged",
      "历史部署路径记录",
      "早期测试站点曾使用独立静态目录。",
      "purged",
      "先放到测试静态目录。",
      {
        inSession: false,
        eventId: null,
        ordinal: null,
        placementIdx: 7,
        recordedAt: daysAgoAt(1, 16, 48),
        basis: "human_approved",
      },
    ),
  ];

  // 3. Long 110k-char message session (`silt-ses-longmsg`)
  const longBuilt = build110kLogMessage();
  const sesLongMsg: MockSessionBundle = {
    session: {
      session_id: "silt-ses-longmsg",
      provider: "codex",
      native_session_id: "ses-mock-longmsg",
      title: "超长日志排查（11 万字）",
      title_source: "native",
      project_id: "proj-morning-report",
      started_at: todayAt(8, 10),
      last_event_at: todayAt(8, 25),
      event_count: 3,
      human_count: 2,
      child_count: 0,
      parent_session_id: null,
      memory_count: 1,
      pending_count: 0,
      text_purged: false,
      hidden_chars: true,
    },
    events: [
      {
        event_id: "evt-longmsg-0",
        ordinal: 0,
        role: "user",
        author_kind: "human",
        occurred_at: todayAt(8, 10),
        rawText: "我把昨晚完整导出日志贴进来，帮你查切分阈值。",
        inherited: false,
      },
      {
        event_id: "evt-longmsg-1",
        ordinal: 1,
        role: "user",
        author_kind: "human",
        occurred_at: todayAt(8, 12),
        rawText: longBuilt.rawText,
        inherited: false,
      },
      {
        event_id: "evt-longmsg-2",
        ordinal: 2,
        role: "assistant",
        author_kind: "agent",
        occurred_at: todayAt(8, 25),
        rawText: "已看完完整日志并记录规则：单批超过两万行时自动切分文件。",
        inherited: false,
      },
    ],
    memories: [
      {
        memory: {
          memory_id: "mem-longmsg-split",
          version_id: "ver-longmsg-1",
          scope: "project",
          project_id: "proj-morning-report",
          lifecycle: "durable",
          topic_key: "export-split-threshold",
          category: "decision",
          stance: "affirmed",
          title: "导出超过两万行自动分卷",
          body_excerpt: longBuilt.quote,
          body_chars: countUnicodeChars(longBuilt.quote),
          head_state: "active",
          effective_basis: "human_verbatim",
          has_pending_update: false,
          pinned: false,
          archived_at: null,
          superseded_by: null,
          valid_from: null,
          valid_to: null,
          expires_at: null,
          active_now: true,
          recorded_at: todayAt(8, 25),
          approved_at: null,
          provider: "codex",
          hidden_chars: false,
        },
        body: longBuilt.quote,
        is_head: true,
        is_effective: true,
        head_state: "active",
        submitted_here: true,
        submitted_provider: "codex",
        submitted_native_session_id: "ses-mock-longmsg",
        effective_body: null,
        evidence: [
          {
            evidence: {
              ord: 0,
              quote: longBuilt.quote,
              event_id: "evt-longmsg-1",
              source_state: "matched",
              span: {
                char_start: longBuilt.quoteCharStart,
                char_end: longBuilt.quoteCharStart + countUnicodeChars(longBuilt.quote),
              },
              denial_reasons: [],
              gate_version: 1,
              checked_at: todayAt(8, 25),
              hidden_chars: false,
            },
            in_session: true,
            ordinal: 1,
          },
        ],
        placement: { event_id: "evt-longmsg-1", ordinal: 1 },
        pending: null,
        hidden_chars: false,
      },
    ],
  };

  // 4. Empty session (`silt-ses-empty`)
  const sesEmpty: MockSessionBundle = {
    session: {
      session_id: "silt-ses-empty",
      provider: "antigravity",
      native_session_id: "ses-mock-empty",
      title: null,
      title_source: "none",
      project_id: "proj-mini-site",
      started_at: daysAgoAt(3, 14, 0),
      last_event_at: null,
      event_count: 0,
      human_count: 0,
      child_count: 0,
      parent_session_id: null,
      memory_count: 0,
      pending_count: 0,
      text_purged: false,
      hidden_chars: false,
    },
    events: [],
    memories: [],
  };

  // 5. ~300-message long session
  const ses300 = build300EventsBundle();

  // 6. 60-message session with a SHORT pending card anchored on message 0 (Blocking #1a real-browser check)
  const topShortEvents: MockRawEvent[] = Array.from({ length: 60 }, (_, idx) => {
    const isHuman = idx % 2 === 0;
    return {
      event_id: `evt-top-short-${idx}`,
      ordinal: idx,
      role: isHuman ? "user" : "assistant",
      author_kind: isHuman ? "human" : "agent",
      occurred_at: daysAgoAt(4, 14, 0) + idx * 12_000,
      rawText:
        idx === 0
          ? "这条规则很简单：所有定时任务一律用 UTC 时间记录日志。"
          : isHuman
            ? `第 ${idx} 轮补充确认：请保持当前日志字段格式与分片策略不变，并输出检查摘要。`
            : `第 ${idx} 轮处理完成：已按约定核对配置项、脚本路径与输出结果，暂未发现异常。`,
      inherited: false,
    };
  });
  const topShortPending: PendingReviewItemView = {
    memory_id: "mem-top-short",
    scope: "project",
    project_id: "proj-morning-report",
    lifecycle: "durable",
    topic_key: "cron-utc-logs",
    head_version_id: "ver-top-short-1",
    head_state: "proposed",
    head_category: "preference",
    head_stance: "affirmed",
    head_title: "定时任务日志统一用 UTC",
    head_body: "所有定时任务日志统一记录 UTC 时间。",
    head_reason: "便于跨时区排查定时任务记录",
    head_content_hash: "c".repeat(64),
    head_recorded_at: daysAgoAt(4, 14, 1),
    head_valid_from: null,
    head_valid_to: null,
    head_expires_at: null,
    head_supersedes_memory_id: null,
    head_provider: "claude_code",
    head_native_session_id: "ses-mock-top-short",
    effective_version_id: null,
    effective_basis: null,
    effective_detail: null,
    pinned_at: null,
    needs_approval: true,
    pending_archive_proposal: null,
    pending_supersede: null,
    head_evidence: [
      {
        ord: 0,
        quote: "所有定时任务一律用 UTC 时间记录日志。",
        event_id: "evt-top-short-0",
        source_state: "matched",
        span: { char_start: 8, char_end: 27 },
        denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" }],
        gate_version: 1,
        checked_at: daysAgoAt(4, 14, 1),
        hidden_chars: false,
      },
    ],
    effective_evidence_stale: false,
    hidden_chars: false,
  };
  const sesTopShort: MockSessionBundle = {
    session: {
      session_id: "silt-ses-top-short",
      provider: "claude_code",
      native_session_id: "ses-mock-top-short",
      title: "长对话首条短待审（60 条）",
      title_source: "native",
      project_id: "proj-morning-report",
      started_at: daysAgoAt(4, 14, 0),
      last_event_at: daysAgoAt(4, 14, 0) + 59 * 12_000,
      event_count: topShortEvents.length,
      human_count: topShortEvents.filter((e) => e.author_kind === "human" && e.role === "user")
        .length,
      child_count: 0,
      parent_session_id: null,
      memory_count: 1,
      pending_count: 1,
      text_purged: false,
      hidden_chars: false,
    },
    events: topShortEvents,
    memories: [
      {
        memory: {
          memory_id: "mem-top-short",
          version_id: "ver-top-short-1",
          scope: "project",
          project_id: "proj-morning-report",
          lifecycle: "durable",
          topic_key: "cron-utc-logs",
          category: "preference",
          stance: "affirmed",
          title: "定时任务日志统一用 UTC",
          body_excerpt: "所有定时任务日志统一记录 UTC 时间。",
          body_chars: 19,
          head_state: "proposed",
          effective_basis: null,
          has_pending_update: false,
          pinned: false,
          archived_at: null,
          superseded_by: null,
          valid_from: null,
          valid_to: null,
          expires_at: null,
          active_now: true,
          recorded_at: daysAgoAt(4, 14, 1),
          approved_at: null,
          provider: "claude_code",
          hidden_chars: false,
        },
        body: "所有定时任务日志统一记录 UTC 时间。",
        is_head: true,
        is_effective: false,
        head_state: "proposed",
        submitted_here: true,
        submitted_provider: "claude_code",
        submitted_native_session_id: "ses-mock-top-short",
        effective_body: null,
        evidence: [
          {
            evidence: topShortPending.head_evidence[0]!,
            in_session: true,
            ordinal: 0,
          },
        ],
        placement: { event_id: "evt-top-short-0", ordinal: 0 },
        pending: topShortPending,
        hidden_chars: false,
      },
    ],
  };

  // 7. 120-message session with a SHORT pending card anchored on message 0 (Round 4 Blocking #1 prepend check)
  const prependShortEvents: MockRawEvent[] = Array.from({ length: 120 }, (_, idx) => {
    const isHuman = idx % 2 === 0;
    return {
      event_id: `evt-prepend-short-${idx}`,
      ordinal: idx,
      role: isHuman ? "user" : "assistant",
      author_kind: isHuman ? "human" : "agent",
      occurred_at: daysAgoAt(5, 11, 0) + idx * 12_000,
      rawText:
        idx === 0
          ? "这条约定很短：所有回归脚本必须输出精确耗时与错误码。"
          : isHuman
            ? `第 ${idx} 轮排查说明：请保持分片索引顺序和日志摘要字段不变，继续核对下一步。`
            : `第 ${idx} 轮处理回复：已完成本轮脚本校验与路径检查，未发现异常。`,
      inherited: false,
    };
  });
  const prependShortPending: PendingReviewItemView = {
    memory_id: "mem-prepend-short",
    scope: "project",
    project_id: "proj-morning-report",
    lifecycle: "durable",
    topic_key: "script-timing-exit-code",
    head_version_id: "ver-prepend-short-1",
    head_state: "proposed",
    head_category: "preference",
    head_stance: "affirmed",
    head_title: "回归脚本输出耗时与错误码",
    head_body: "所有回归脚本必须输出精确耗时与错误码。",
    head_reason: "方便定位慢任务与失败步骤",
    head_content_hash: "d".repeat(64),
    head_recorded_at: daysAgoAt(5, 11, 1),
    head_valid_from: null,
    head_valid_to: null,
    head_expires_at: null,
    head_supersedes_memory_id: null,
    head_provider: "claude_code",
    head_native_session_id: "ses-mock-prepend-short",
    effective_version_id: null,
    effective_basis: null,
    effective_detail: null,
    pinned_at: null,
    needs_approval: true,
    pending_archive_proposal: null,
    pending_supersede: null,
    head_evidence: [
      {
        ord: 0,
        quote: "所有回归脚本必须输出精确耗时与错误码。",
        event_id: "evt-prepend-short-0",
        source_state: "matched",
        span: { char_start: 7, char_end: 26 },
        denial_reasons: [{ code: "body_does_not_match_quote", label: "正文和你的原话不完全一样" }],
        gate_version: 1,
        checked_at: daysAgoAt(5, 11, 1),
        hidden_chars: false,
      },
    ],
    effective_evidence_stale: false,
    hidden_chars: false,
  };
  const sesPrependShort: MockSessionBundle = {
    session: {
      session_id: "silt-ses-prepend-short",
      provider: "claude_code",
      native_session_id: "ses-mock-prepend-short",
      title: "翻页补齐首条短待审（120 条）",
      title_source: "native",
      project_id: "proj-morning-report",
      started_at: daysAgoAt(5, 11, 0),
      last_event_at: daysAgoAt(5, 11, 0) + 119 * 12_000,
      event_count: prependShortEvents.length,
      human_count: prependShortEvents.filter((e) => e.author_kind === "human" && e.role === "user")
        .length,
      child_count: 0,
      parent_session_id: null,
      memory_count: 1,
      pending_count: 1,
      text_purged: false,
      hidden_chars: false,
    },
    events: prependShortEvents,
    memories: [
      {
        memory: {
          memory_id: "mem-prepend-short",
          version_id: "ver-prepend-short-1",
          scope: "project",
          project_id: "proj-morning-report",
          lifecycle: "durable",
          topic_key: "script-timing-exit-code",
          category: "preference",
          stance: "affirmed",
          title: "回归脚本输出耗时与错误码",
          body_excerpt: "所有回归脚本必须输出精确耗时与错误码。",
          body_chars: 19,
          head_state: "proposed",
          effective_basis: null,
          has_pending_update: false,
          pinned: false,
          archived_at: null,
          superseded_by: null,
          valid_from: null,
          valid_to: null,
          expires_at: null,
          active_now: true,
          recorded_at: daysAgoAt(5, 11, 1),
          approved_at: null,
          provider: "claude_code",
          hidden_chars: false,
        },
        body: "所有回归脚本必须输出精确耗时与错误码。",
        is_head: true,
        is_effective: false,
        head_state: "proposed",
        submitted_here: true,
        submitted_provider: "claude_code",
        submitted_native_session_id: "ses-mock-prepend-short",
        effective_body: null,
        evidence: [
          {
            evidence: prependShortPending.head_evidence[0]!,
            in_session: true,
            ordinal: 0,
          },
        ],
        placement: { event_id: "evt-prepend-short-0", ordinal: 0 },
        pending: prependShortPending,
        hidden_chars: false,
      },
    ],
  };

  return [
    {
      session: {
        session_id: "silt-ses-1",
        provider: "claude_code",
        native_session_id: "ses-mock-1",
        title: "给报表加导出按钮",
        title_source: "native",
        project_id: "proj-morning-report",
        started_at: todayAt(9, 2),
        last_event_at: todayAt(9, 40),
        event_count: sesMainEvents.length,
        human_count: sesMainEvents.filter(
          (e) => e.author_kind === "human" && e.role === "user",
        ).length,
        child_count: 2,
        parent_session_id: null,
        memory_count: sesMainMemories.length,
        pending_count: sesMainMemories.filter((m) => m.pending !== null).length,
        text_purged: false,
        hidden_chars: false,
      },
      events: sesMainEvents,
      memories: sesMainMemories,
    },
    child1,
    grandchild1,
    child2,
    sesLongMsg,
    {
      session: {
        session_id: "silt-ses-ev6",
        provider: "antigravity",
        native_session_id: "ses-mock-3",
        title: "整理打包步骤（六种依据状态）",
        title_source: "native",
        project_id: "proj-mini-site",
        started_at: daysAgoAt(1, 16, 10),
        last_event_at: daysAgoAt(1, 16, 52),
        event_count: ev6Events.length,
        human_count: ev6Events.filter(
          (e) => e.author_kind === "human" && e.role === "user",
        ).length,
        child_count: 0,
        parent_session_id: null,
        memory_count: sesEv6Memories.length,
        pending_count: sesEv6Memories.filter((m) => m.pending !== null).length,
        text_purged: false,
        hidden_chars: false,
      },
      events: ev6Events,
      memories: sesEv6Memories,
    },
    ses300,
    sesEmpty,
    sesTopShort,
    sesPrependShort,
  ];
}

/**
 * Helper to build an EventWindowView slice for a long mock event on `eventContext` calls.
 */
export function findMockLongEventWindow(
  bundles: readonly MockSessionBundle[],
  eventId: string,
  textFrom: number,
): EventWindowView | null {
  for (const b of bundles) {
    const idx = b.events.findIndex((e) => e.event_id === eventId);
    if (idx < 0) continue;
    const target = sliceMockRawEvent(b.events[idx]!, textFrom);
    return {
      session_id: b.session.session_id,
      provider: b.session.provider,
      native_session_id: b.session.native_session_id,
      project_id: b.session.project_id,
      before: [],
      event: target,
      after: [],
      hidden_chars: target.hidden_chars,
    };
  }
  return null;
}

/**
 * Computes accurate Unicode scalar (`char`) highlight spans for mock search snippets, matching
 * `siltbed-app::compute_sanitized_highlights`.
 */
function computeMockHighlights(
  snippet: string,
  terms: readonly string[],
): Array<{ char_start: number; char_end: number }> {
  const snippetChars = Array.from(snippet.toLowerCase());
  const spans: Array<{ char_start: number; char_end: number }> = [];
  for (const term of terms) {
    const tChars = Array.from(term.toLowerCase());
    if (tChars.length === 0) continue;
    for (let i = 0; i <= snippetChars.length - tChars.length; i++) {
      let ok = true;
      for (let j = 0; j < tChars.length; j++) {
        if (snippetChars[i + j] !== tChars[j]) {
          ok = false;
          break;
        }
      }
      if (ok) {
        spans.push({ char_start: i, char_end: i + tChars.length });
      }
    }
  }
  return spans;
}

function mockSearchFingerprint(input: SearchInput): string {
  return JSON.stringify({
    q: input.query.trim(),
    layer: input.layer,
    project: input.project,
    after: input.after,
    before: input.before,
    humanOnly: input.include_human_only_states,
  });
}

function encodeMockSearchCursor(offset: number, fingerprint: string): string {
  return `mc1:${offset}:${fingerprint}`;
}

function decodeMockSearchCursor(
  cursor: string,
  expectedFingerprint: string,
): number {
  const match = /^mc1:(\d+):([\s\S]+)$/.exec(cursor);
  if (!match) {
    throw {
      kind: "invalid_request",
      code: "invalid_cursor",
      message: "invalid_cursor: 搜索游标无效，请重新搜索。",
    };
  }
  const offset = Number.parseInt(match[1]!, 10);
  const fp = match[2]!;
  if (fp !== expectedFingerprint) {
    throw {
      kind: "invalid_request",
      code: "cursor_query_mismatch",
      message: "cursor_query_mismatch: 搜索条件已改变，请重新搜索。",
    };
  }
  return offset;
}

export function runMockSearch(
  input: SearchInput,
  bundles: readonly MockSessionBundle[],
  scenario: string,
): SearchResultView {
  const fingerprint = mockSearchFingerprint(input);
  const offset = input.cursor ? decodeMockSearchCursor(input.cursor, fingerprint) : 0;

  const semanticMode: SearchSemanticModeView =
    scenario === "search-keyword-only"
      ? "keyword_fallback"
      : scenario === "search-disabled"
        ? "disabled"
        : "merged";
  const indexLagging = scenario === "search-keyword-only";

  const terms = input.query
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean);

  if (terms.length === 0 || scenario === "search-empty") {
    return {
      hits: [],
      match_quality: "none",
      next_cursor: null,
      semantic_mode: semanticMode,
      index_lagging: indexLagging,
      index_lag: indexLagging ? 4 : 0,
    };
  }

  const hits: SearchHitView[] = [];
  const seenMem = new Set<string>();

  // 1. Memories across bundles (+ an emoji-bearing showcase memory)
  if (input.layer === "all" || input.layer === "memories") {
    for (const b of bundles) {
      for (const sm of b.memories) {
        if (seenMem.has(sm.memory.memory_id)) continue;
        seenMem.add(sm.memory.memory_id);

        const isHumanOnly =
          sm.memory.archived_at !== null ||
          (sm.head_state === "dismissed" && !sm.is_effective);
        if (isHumanOnly && !input.include_human_only_states) continue;
        if (input.project.kind === "global" && sm.memory.scope !== "global") continue;
        if (
          input.project.kind === "project" &&
          sm.memory.project_id !== input.project.project_id
        ) {
          continue;
        }
        if (input.after !== null && sm.memory.recorded_at < input.after) continue;
        if (input.before !== null && sm.memory.recorded_at > input.before) continue;

        const haystack = `${sm.memory.title} ${sm.body}`.toLowerCase();
        if (!terms.some((t) => haystack.includes(t))) continue;

        const condensed = sm.body.replace(/\s+/g, " ").trim();
        const snippet = condensed.length > 140 ? `${condensed.slice(0, 140)}…` : condensed;

        hits.push({
          kind: "memory",
          detail: {
            memory_id: sm.memory.memory_id,
            version_id: sm.memory.version_id,
            scope: sm.memory.scope,
            project_id: sm.memory.project_id,
            title: sm.memory.title,
            category: sm.memory.category,
            stance: sm.memory.stance,
            lifecycle: sm.memory.lifecycle,
            head_state: sm.head_state,
            effective_basis: sm.memory.effective_basis,
            pinned: sm.memory.pinned,
            archived: sm.memory.archived_at !== null,
            superseded_by: sm.memory.superseded_by,
            recorded_at: sm.memory.recorded_at,
            snippet,
            highlights: computeMockHighlights(snippet, terms),
            destination:
              sm.memory.archived_at === null &&
              sm.memory.superseded_by === null &&
              sm.head_state === "proposed"
                ? "pending_reviews"
                : "memories",
            hidden_chars: sm.hidden_chars,
          },
        });
      }
    }

    // Extra emoji showcase hit so screenshots & search tests verify Unicode scalar highlight math!
    const emojiSnippet = "🚀 发布前先导出 UTF-8 编码报表，再核对 ✅ 校验和。";
    if (
      (input.project.kind === "all" ||
        (input.project.kind === "project" &&
          input.project.project_id === "proj-morning-report")) &&
      terms.some((t) => emojiSnippet.toLowerCase().includes(t))
    ) {
      hits.push({
        kind: "memory",
        detail: {
          memory_id: "mem-eff-monthly",
          version_id: "ver-month-1",
          scope: "project",
          project_id: "proj-morning-report",
          title: "数据表按月分文件",
          category: "decision",
          stance: "affirmed",
          lifecycle: "durable",
          head_state: "active",
          effective_basis: "human_approved",
          pinned: true,
          archived: false,
          superseded_by: null,
          recorded_at: daysAgoAt(5, 10, 0),
          snippet: emojiSnippet,
          highlights: computeMockHighlights(emojiSnippet, terms),
          destination: "memories",
          hidden_chars: false,
        },
      });
    }
  }

  // 2. Conversation event hits
  if (input.layer === "all" || input.layer === "conversations") {
    for (const b of bundles) {
      if (input.project.kind === "global" && b.session.project_id !== null) continue;
      if (
        input.project.kind === "project" &&
        b.session.project_id !== input.project.project_id
      ) {
        continue;
      }
      for (const ev of b.events) {
        if (ev.author_kind === "harness" || ev.author_kind === "compaction") continue;
        const ts = ev.occurred_at ?? b.session.started_at ?? todayAt(9, 0);
        if (input.after !== null && ts < input.after) continue;
        if (input.before !== null && ts > input.before) continue;

        const cleanText = ev.rawText.replace(/\u200B|\uFEFF/g, "");
        const snippet = cleanText.length > 200 ? cleanText.slice(0, 200) : cleanText;
        if (!terms.some((t) => snippet.toLowerCase().includes(t))) continue;

        hits.push({
          kind: "event",
          detail: {
            event_id: ev.event_id,
            sessions: [
              {
                session_id: b.session.session_id,
                provider: b.session.provider,
                native_session_id: b.session.native_session_id,
                project_id: b.session.project_id,
                ordinal: ev.ordinal,
                session_title: b.session.title,
                session_title_source: b.session.title_source,
                hidden_chars: b.session.hidden_chars,
              },
            ],
            role: ev.role,
            author_kind: ev.author_kind,
            occurred_at: ev.occurred_at,
            recorded_at: ts,
            snippet,
            highlights: computeMockHighlights(snippet, terms),
            hidden_chars: false,
          },
        });
        if (hits.length >= 25) break;
      }
      if (hits.length >= 25) break;
    }
  }

  // Sort mixed hits by recency so memories + conversation hits interleave naturally.
  hits.sort((a, b) => {
    const ta = a.kind === "memory" ? a.detail.recorded_at : a.detail.occurred_at ?? a.detail.recorded_at;
    const tb = b.kind === "memory" ? b.detail.recorded_at : b.detail.occurred_at ?? b.detail.recorded_at;
    return tb - ta;
  });

  const pageSize = 20;
  const pageHits = hits.slice(offset, offset + pageSize);
  const nextCursor =
    offset + pageSize < hits.length
      ? encodeMockSearchCursor(offset + pageSize, fingerprint)
      : null;

  return {
    hits: pageHits,
    match_quality: pageHits.length > 0 ? "strong" : "none",
    next_cursor: nextCursor,
    semantic_mode: semanticMode,
    index_lagging: indexLagging,
    index_lag: indexLagging ? 4 : 0,
  };
}
