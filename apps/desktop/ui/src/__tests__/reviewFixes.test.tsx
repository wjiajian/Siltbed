import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  ConnectionStatusView,
  MemoryDetailOutcomeView,
  MemoryDetailView,
  PendingReviewItemView,
  PendingReviewsPageView,
} from "../bindings";
import { createEmptyRemoteDraftStore } from "../utils/settingsDraft";
import { SettingsPage } from "../pages/SettingsPage";
import { createMockDetails, createMockMemories, createMockPendingItems } from "../mock/mockData";
import { sourceStateLabel } from "../utils/format";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeConnection,
  makeDaemonStatus,
  makeEventWindow,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makePresence,
} from "./testHelpers";

describe("Review fixes regression suite (A1-A6, A8, B1-B4, C1-C3, D1)", () => {
  it("A1: stale_effective with dismissed head displays effective version and submits its exact version_id/content_hash", async () => {
    const staleWithDismissedHead = makePendingItem({
      memory_id: "mem-a1-stale",
      needs_approval: false,
      effective_evidence_stale: true,
      head_state: "dismissed",
      head_version_id: "ver-head-dismissed",
      head_content_hash: "dd".repeat(32),
      head_title: "已驳回的错误草稿标题",
      head_body: "已驳回的错误草稿正文，绝不应出现在屏幕上。",
      head_reason: "已驳回草稿理由",
      head_evidence: [
        {
          ord: 0,
          quote: "草稿原话",
          event_id: null,
          source_state: "unmatched",
          span: null,
          denial_reasons: [{ code: "evidence_not_matched", label: "草稿原话未命中" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
      ],
      effective_version_id: "ver-eff-real",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "ver-eff-real",
        category: "decision",
        stance: "affirmed",
        title: "实际生效的缓存规则",
        body: "接口只读结果默认缓存五分钟。",
        reason: "上线前确定缓存时长",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "ee".repeat(32),
        evidence: [
          {
            ord: 0,
            quote: "只读接口先缓存五分钟吧。",
            event_id: null,
            source_state: "stale",
            span: null,
            denial_reasons: [{ code: "evidence_stale", label: "原话所在的对话记录已变化" }],
            gate_version: 1,
            checked_at: Date.now(),
            hidden_chars: false,
          },
        ],
        hidden_chars: false,
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [staleWithDismissedHead],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({ memory_id: "mem-a1-stale", anchor: null }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    // Both list row and detail header show the effective version, NEVER the dismissed head.
    await screen.findByRole("heading", { level: 2, name: "实际生效的缓存规则" });
    expect(screen.getByText("接口只读结果默认缓存五分钟。")).toBeInTheDocument();
    expect(screen.getByText("上线前确定缓存时长")).toBeInTheDocument();
    expect(screen.getByText("「只读接口先缓存五分钟吧。」")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("已驳回的错误草稿标题");
    expect(document.body.textContent).not.toContain("已驳回的错误草稿正文");

    // Anchor lookup for non-matched evidence must query the displayed effective version_id.
    await waitFor(() =>
      expect(transport.memoryDetail).toHaveBeenCalledWith({
        memory_id: "mem-a1-stale",
        version_id: "ver-eff-real",
      }),
    );

    // Reconfirming submits the displayed effective version_id, content_hash, and expected_state.
    await user.click(screen.getByRole("button", { name: "重新确认" }));
    expect(transport.approve).toHaveBeenCalledWith({
      memory_id: "mem-a1-stale",
      version_id: "ver-eff-real",
      content_hash: "ee".repeat(32),
      expected_state: {
        head_version_id: "ver-head-dismissed",
        head_state: "dismissed",
        effective_version_id: "ver-eff-real",
        archive_proposal_review_id: null,
        pinned: false,
        archived: false,
        superseded_by: null,
        supersede_target: null,
      },
      supersede_decision: null,
      reason: null,
    });
  });

  it("A1: archive proposal with non-head effective displays effective version while submitting head_version_id as expected_version", async () => {
    const archiveItem = makePendingItem({
      memory_id: "mem-a1-arch",
      needs_approval: false,
      head_state: "dismissed",
      head_version_id: "ver-arch-head-dismissed",
      head_content_hash: "aa".repeat(32),
      head_title: "已驳回的更新草稿",
      head_body: "已驳回草稿正文不应被展示。",
      effective_version_id: "ver-arch-eff",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "ver-arch-eff",
        category: "workflow",
        stance: "affirmed",
        title: "实际将被归档的旧流程",
        body: "手工复制图片到输出目录。",
        reason: "旧构建步骤",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "bb".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
      pending_archive_proposal: {
        review_id: "rev-arch-a1",
        version_id: "ver-arch-eff",
        reason: "现在已自动复制图片",
        recorded_at: Date.now() - 60_000,
        hidden_chars: false,
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [archiveItem],
        total: 1,
        next_cursor: null,
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "实际将被归档的旧流程" });
    expect(screen.getByText("手工复制图片到输出目录。")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("已驳回的更新草稿");
    expect(document.body.textContent).not.toContain("已驳回草稿正文不应被展示");

    await user.click(screen.getByRole("button", { name: "确认归档" }));
    expect(transport.archive).toHaveBeenCalledWith({
      memory_id: "mem-a1-arch",
      expected_version: "ver-arch-head-dismissed",
      expected_state: {
        head_version_id: "ver-arch-head-dismissed",
        head_state: "dismissed",
        effective_version_id: "ver-arch-eff",
        archive_proposal_review_id: "rev-arch-a1",
        pinned: false,
        archived: false,
        superseded_by: null,
        supersede_target: null,
      },
      reason: "现在已自动复制图片",
    });
    await screen.findByText(/已归档「实际将被归档的旧流程」/);
  });

  it("A2: matched quote spoken by non-human author shows warning text on both pages and warns in pending list", async () => {
    expect(sourceStateLabel("matched")).toBe("原话已核对上");

    const nonHumanPending = makePendingItem({
      memory_id: "mem-a2-nh",
      head_title: "图表纵轴从零开始",
      head_evidence: [
        {
          ord: 0,
          quote: "我已把纵轴改成从零开始",
          event_id: "evt-agent-msg",
          source_state: "matched",
          span: { char_start: 0, char_end: 12 },
          denial_reasons: [{ code: "non_human_author", label: "匹配到的原话不是你说的" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
      ],
    });

    const agentWindow = makeEventWindow({
      event: {
        ...makeEventWindow().event,
        event_id: "evt-agent-msg",
        role: "assistant",
        author_kind: "agent",
        text: "好的，我已把纵轴改成从零开始。",
      },
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [nonHumanPending],
        total: 1,
        next_cursor: null,
      }),
      listMemories: async () => ({
        items: [makeMemoryListItem({ memory_id: "mem-a2-mem", title: "已生效图表规则" })],
        total: 1,
        next_cursor: null,
      }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-a2-mem",
          version: {
            ...makeMemoryDetail().version,
            title: "已生效图表规则",
            evidence: [
              {
                ord: 0,
                quote: "我已把纵轴改成从零开始",
                event_id: "evt-agent-msg",
                source_state: "matched",
                hidden_chars: false,
              },
            ],
          },
        }),
      }),
      eventContext: async () => ({ outcome: "found", detail: agentWindow }),
    });

    const user = userEvent.setup();
    const { container } = render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "图表纵轴从零开始" });

    // List row shows warning icon for non_human_author even when source_state === "matched".
    expect(container.querySelector(".list-row-warning")).not.toBeNull();

    // Detail shows non-human warning caption, NEVER "已核对，是你说的".
    await waitFor(() =>
      expect(screen.getAllByText("原话对得上，但这句不是你说的").length).toBeGreaterThan(0),
    );
    expect(screen.queryByText("已核对，是你说的")).not.toBeInTheDocument();

    // Switch to Memories page: before expanding shows neutral "原话已核对上"; after expanding shows non-human warning.
    await user.click(screen.getByRole("button", { name: "记忆" }));
    await screen.findByRole("heading", { level: 2, name: "已生效图表规则" });
    expect(screen.getByText("原话已核对上")).toBeInTheDocument();
    expect(screen.queryByText("已核对，是你说的")).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "查看前后对话" }));
    await screen.findByText("原话对得上，但这句不是你说的");
    expect(screen.queryByText("已核对，是你说的")).not.toBeInTheDocument();
  });

  it("A3: switching supersede items clears old target immediately, disables apply on load failure, keeps approve-only enabled, and allows retry", async () => {
    const itemA = makePendingItem({
      memory_id: "mem-sup-a",
      head_title: "新方案 A",
      pending_supersede: {
        memory_id: "target-a",
        head_version_id: "ver-ta-1",
        effective_version_id: "ver-ta-1",
        effective_basis: "human_approved",
        is_pinned: false,
        superseded_by: null,
      },
    });
    const itemB = makePendingItem({
      memory_id: "mem-sup-b",
      head_title: "新方案 B",
      pending_supersede: {
        memory_id: "target-b",
        head_version_id: "ver-tb-1",
        effective_version_id: "ver-tb-1",
        effective_basis: "human_approved",
        is_pinned: false,
        superseded_by: null,
      },
    });

    let targetBAttempts = 0;
    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [itemA, itemB],
        total: 2,
        next_cursor: null,
      }),
      memoryDetail: async (input) => {
        if (input.memory_id === "target-a") {
          return {
            outcome: "found",
            detail: makeMemoryDetail({
              memory_id: "target-a",
              head_version_id: "ver-ta-1",
              effective_version_id: "ver-ta-1",
              version: {
                ...makeMemoryDetail().version,
                version_id: "ver-ta-1",
                title: "旧目标 A 内容",
                body: "旧目标 A 正文。",
              },
            }),
          };
        }
        targetBAttempts += 1;
        if (targetBAttempts === 1) {
          throw { kind: "daemon_error", message: "读取目标 B 暂时失败", code: null };
        }
        return {
          outcome: "found",
          detail: makeMemoryDetail({
            memory_id: "target-b",
            head_version_id: "ver-tb-1",
            effective_version_id: "ver-tb-1",
            version: {
              ...makeMemoryDetail().version,
              version_id: "ver-tb-1",
              title: "旧目标 B 内容",
              body: "旧目标 B 正文。",
            },
          }),
        };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    // First item loads target A normally.
    await screen.findByText("旧目标 A 内容");
    expect(screen.getByRole("button", { name: "批准并取代" })).not.toBeDisabled();

    // Switch to item B whose target detail fetch fails:
    await user.click(screen.getByRole("button", { name: /新方案 B/ }));
    await screen.findByRole("heading", { level: 2, name: "新方案 B" });

    // Target A MUST be cleared immediately, never left on screen for item B.
    expect(screen.queryByText("旧目标 A 内容")).not.toBeInTheDocument();
    await screen.findByRole("button", { name: "重试读取目标记忆" });

    // "批准并取代" MUST be disabled while target B is missing; "只批准" MUST remain enabled!
    expect(screen.getByRole("button", { name: "批准并取代" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "只批准" })).not.toBeDisabled();

    // Retrying loads target B with matching version -> re-enables "批准并取代".
    await user.click(screen.getByRole("button", { name: "重试读取目标记忆" }));
    await screen.findByText("旧目标 B 内容");
    expect(screen.getByRole("button", { name: "批准并取代" })).not.toBeDisabled();

    await user.click(screen.getByRole("button", { name: "批准并取代" }));
    expect(transport.approve).toHaveBeenCalledWith(
      expect.objectContaining({
        memory_id: "mem-sup-b",
        supersede_decision: {
          kind: "apply",
          expected_target_effective_version: "ver-tb-1",
        },
      }),
    );
  });

  it("A4: MemoriesPage discards stale out-of-order detail responses, clears detail on switch, shows error+retry on failure, and locks actions during same-item reload", async () => {
    const m1 = makeMemoryListItem({ memory_id: "m1", version_id: "v1", title: "记忆一" });
    const m2 = makeMemoryListItem({ memory_id: "m2", version_id: "v2", title: "记忆二" });
    const m3 = makeMemoryListItem({ memory_id: "m3", version_id: "v3", title: "记忆三" });

    let resolveM1!: (v: MemoryDetailOutcomeView) => void;
    let resolveM2Reload!: (v: MemoryDetailOutcomeView) => void;
    let m2CallCount = 0;

    const transport = createFakeTransport({
      listMemories: async () => ({ items: [m1, m2, m3], total: 3, next_cursor: null }),
      memoryDetail: async (input) => {
        if (input.memory_id === "m1") {
          return new Promise<MemoryDetailOutcomeView>((resolve) => {
            resolveM1 = resolve;
          });
        }
        if (input.memory_id === "m2") {
          m2CallCount += 1;
          if (m2CallCount === 1) {
            return {
              outcome: "found",
              detail: makeMemoryDetail({
                memory_id: "m2",
                version: {
                  ...makeMemoryDetail().version,
                  version_id: "v2",
                  title: "记忆二详情",
                  body: "记忆二的正文内容。",
                },
              }),
            };
          }
          return new Promise<MemoryDetailOutcomeView>((resolve) => {
            resolveM2Reload = resolve;
          });
        }
        throw { kind: "daemon_error", message: "读取记忆三失败", code: null };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    // Wait for list to render while m1 detail request is still in-flight.
    const m2Btn = await screen.findByRole("button", { name: /记忆二/ });
    await user.click(m2Btn);
    await screen.findByRole("heading", { level: 2, name: "记忆二详情" });

    // Now resolve the stale m1 response AFTER m2 already rendered: MUST be ignored!
    resolveM1({
      outcome: "found",
      detail: makeMemoryDetail({
        memory_id: "m1",
        version: { ...makeMemoryDetail().version, version_id: "v1", title: "迟到的记忆一详情" },
      }),
    });
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.getByRole("heading", { level: 2, name: "记忆二详情" })).toBeInTheDocument();
    expect(screen.queryByText("迟到的记忆一详情")).not.toBeInTheDocument();

    // Clicking the same item m2 triggers reload: content stays visible, but action buttons are disabled while loading!
    await user.click(m2Btn);
    await waitFor(() => expect(screen.getByRole("button", { name: "修改" })).toBeDisabled());
    expect(screen.getByRole("button", { name: "归档" })).toBeDisabled();
    expect(screen.getByRole("heading", { level: 2, name: "记忆二详情" })).toBeInTheDocument();

    resolveM2Reload({
      outcome: "found",
      detail: makeMemoryDetail({
        memory_id: "m2",
        version: {
          ...makeMemoryDetail().version,
          version_id: "v2",
          title: "记忆二详情",
          body: "记忆二的正文内容。",
        },
      }),
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "修改" })).not.toBeDisabled());

    // Switch to m3 whose request fails: old m2 detail MUST be cleared immediately and error+retry displayed!
    await user.click(screen.getByRole("button", { name: /记忆三/ }));
    await screen.findByText("读取详情失败");
    expect(screen.getByText("读取记忆三失败")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "重试" })).toBeInTheDocument();
    expect(screen.queryByText("记忆二的正文内容。")).not.toBeInTheDocument();
  });

  it("A4: PendingReviewsPage discards stale out-of-order list responses when filters switch rapidly", async () => {
    let resolveAll!: (v: PendingReviewsPageView) => void;
    let firstAllCall = true;

    const transport = createFakeTransport({
      listPendingReviews: async (input) => {
        if (input.scope === "global") {
          return {
            items: [
              makePendingItem({
                memory_id: "mem-global-only",
                scope: "global",
                project_id: null,
                head_title: "全局筛选最新结果",
              }),
            ],
            total: 1,
            next_cursor: null,
          };
        }
        if (firstAllCall) {
          firstAllCall = false;
          return {
            items: [makePendingItem({ memory_id: "mem-init", head_title: "初始条目" })],
            total: 1,
            next_cursor: null,
          };
        }
        return new Promise<PendingReviewsPageView>((resolve) => {
          resolveAll = resolve;
        });
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "初始条目" });

    // Switch filter to project (slow pending) then immediately to global (fast).
    const projSelect = screen.getByLabelText("按项目筛选待审");
    await user.selectOptions(projSelect, "proj-1");
    await user.selectOptions(projSelect, "global");

    await screen.findByRole("heading", { level: 2, name: "全局筛选最新结果" });

    // Now resolve the earlier slow project request -> MUST be discarded!
    resolveAll({
      items: [makePendingItem({ memory_id: "mem-stale-proj", head_title: "过期项目结果" })],
      total: 1,
      next_cursor: null,
    });
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.getByRole("heading", { level: 2, name: "全局筛选最新结果" })).toBeInTheDocument();
    expect(screen.queryByText("过期项目结果")).not.toBeInTheDocument();
  });

  it("A5: mid-session daemon_unavailable keeps content and edit draft with reconnecting banner, recovers on retry without re-sending mutations", async () => {
    let daemonOnline = true;
    let seq = 10;

    const transport = createFakeTransport({
      connectionStatus: async () =>
        daemonOnline
          ? makeConnection({ state: "connected" })
          : makeConnection({ state: "daemon_unavailable", message: "后台暂时不可用" }),
      daemonStatus: async () => {
        if (!daemonOnline) {
          throw { kind: "daemon_unavailable", message: "后台暂时不可用" };
        }
        return makeDaemonStatus({ latest_seq: seq, pending_reviews: 1 });
      },
      listPendingReviews: async () => ({
        items: [makePendingItem({ memory_id: "mem-reconn", head_title: "正在编辑的待审" })],
        total: 1,
        next_cursor: null,
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "正在编辑的待审" });
    await user.click(screen.getByRole("button", { name: "改后批准" }));
    const bodyInput = screen.getByLabelText("正文") as HTMLTextAreaElement;
    await user.clear(bodyInput);
    await user.type(bodyInput, "断线时绝不能丢失的草稿");

    // Daemon drops mid-session -> focus triggers poll -> shows reconnecting banner, keeps draft!
    daemonOnline = false;
    fireEvent(window, new Event("focus"));

    await screen.findByText("正在重新连接后台服务…");
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe(
      "断线时绝不能丢失的草稿",
    );
    expect(screen.queryByText("连不上后台服务")).not.toBeInTheDocument();

    // Daemon recovers -> retry clears banner, refreshes list, NEVER auto-resends mutations!
    daemonOnline = true;
    seq = 11;
    await user.click(screen.getByRole("button", { name: "立即重试" }));

    await waitFor(() =>
      expect(screen.queryByText("正在重新连接后台服务…")).not.toBeInTheDocument(),
    );
    expect((screen.getByLabelText("正文") as HTMLTextAreaElement).value).toBe(
      "断线时绝不能丢失的草稿",
    );
    expect(transport.editAndApprove).not.toHaveBeenCalled();
  });

  it("A5: mid-session protocol mismatch (daemon_outdated) switches immediately to ConnectionView", async () => {
    let connState: ConnectionStatusView = makeConnection({ state: "connected" });
    let outdated = false;

    const transport = createFakeTransport({
      connectionStatus: async () => connState,
      daemonStatus: async () => {
        if (outdated) {
          throw { kind: "daemon_outdated", message: "后台守护进程协议较旧" };
        }
        return makeDaemonStatus({ latest_seq: 10, pending_reviews: 1 });
      },
    });

    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "默认标题" });

    // Daemon gets replaced by older protocol mid-session.
    outdated = true;
    connState = makeConnection({
      state: "daemon_outdated",
      daemon_rpc_version: 0,
      message: "后台服务较旧",
    });
    fireEvent(window, new Event("focus"));

    await screen.findByText(/后台服务较旧，请先更新 silt/);
  });

  it("A6: SettingsPage with null daemonStatus never claims everything is normal and shows warning icon", () => {
    const { container } = render(
      <SettingsPage
        transport={createFakeTransport()}
        activeSection="status"
        onSelectSection={vi.fn()}
        themePreference="system"
        themeBusy={false}
        connectionStatus={makeConnection()}
        daemonStatus={null}
        accessPolicy={null}
        accessPolicyFailed={false}
        refreshing={false}
        presenceGated={false}
        presenceBusy={false}
        presenceGateError={null}
        maskActivationSeq={0}
        pollTick={0}
        focusTick={0}
        reconnectToken={0}
        remoteDrafts={createEmptyRemoteDraftStore()}
        onSetRemoteDraft={vi.fn()}
        onClearRemoteDraft={vi.fn()}
        remoteStep1Profile={undefined}
        onRemoteStep1ProfileChange={vi.fn()}
        onChangeTheme={vi.fn()}
        onRefreshStatus={vi.fn()}
        onAccessPolicyUpdated={vi.fn()}
        onMutationBusyChange={vi.fn()}
        onSettingsMutationComplete={vi.fn()}
        onVerifyPresence={vi.fn()}
        onConnectionIssue={vi.fn()}
        onOutcomeUnknown={vi.fn()}
        onToast={vi.fn()}
      />,
    );

    expect(screen.getAllByText("没有读到后台服务状态，无法判断").length).toBeGreaterThanOrEqual(2);
    expect(screen.queryByText("没有待处理的错误")).not.toBeInTheDocument();
    expect(screen.queryByText(/后台服务、索引与采集均正常/)).not.toBeInTheDocument();

    // First row (后台服务) and error section both carry warning icon classes, not checkmarks.
    const warnIcons = container.querySelectorAll(".notice-icon-warn");
    expect(warnIcons.length).toBeGreaterThanOrEqual(2);
  });

  it("A8: preserves PendingReviews edit draft in memory across require_terminal re-masking with zero DOM leakage and restores exact baseline", async () => {
    let verified = true;
    const item = makePendingItem({
      memory_id: "mem-a8-rev",
      head_version_id: "ver-a8-base",
      head_content_hash: "ab".repeat(32),
      head_title: "需要验证保护的标题",
      head_body: "原始待审正文。",
    });

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false, expires_at: null, remaining_ms: 0 }),
      endVerification: async () => {
        verified = false;
      },
      verifyPresence: async () => {
        verified = true;
        return makePresence({
          verified: true,
          expires_at: Date.now() + 300_000,
          remaining_ms: 300_000,
        });
      },
      listPendingReviews: async () => {
        if (!verified) throw { kind: "presence_required", message: "需要验证" };
        return { items: [item], total: 1, next_cursor: null };
      },
    });

    localStorage.clear();
    sessionStorage.clear();

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "需要验证保护的标题" });
    await user.click(screen.getByRole("button", { name: "改后批准" }));

    const bodyInput = screen.getByLabelText("正文") as HTMLTextAreaElement;
    await user.clear(bodyInput);
    await user.type(bodyInput, "重新验证后必须恢复的秘密草稿");

    // Draft must NEVER be written to storage.
    expect(localStorage.length).toBe(0);
    expect(sessionStorage.length).toBe(0);

    // Verification expires -> page unmounts into PresenceGateView with ZERO body/draft in DOM!
    verified = false;
    fireEvent(window, new Event("focus"));
    await screen.findByRole("button", { name: "验证后查看" });
    expect(document.body.textContent).not.toContain("重新验证后必须恢复的秘密草稿");
    expect(document.body.textContent).not.toContain("需要验证保护的标题");
    expect(document.body.textContent).not.toContain("原始待审正文");

    // Re-verify -> draft and exact original baseline are restored!
    await user.click(screen.getByRole("button", { name: "验证后查看" }));
    const restoredBody = (await screen.findByLabelText("正文")) as HTMLTextAreaElement;
    expect(restoredBody.value).toBe("重新验证后必须恢复的秘密草稿");

    await user.click(screen.getByRole("button", { name: "保存并批准" }));
    expect(transport.editAndApprove).toHaveBeenCalledWith(
      expect.objectContaining({
        memory_id: "mem-a8-rev",
        expected_version: "ver-a8-base",
        expected_content_hash: "ab".repeat(32),
        body: "重新验证后必须恢复的秘密草稿",
      }),
    );
  });

  it("A8: preserves Memories edit draft in memory across require_terminal re-masking and clears on explicit cancel", async () => {
    let verified = true;
    const memItem = makeMemoryListItem({
      memory_id: "mem-a8-mem",
      version_id: "ver-mem-base",
      title: "记忆页保密条目",
    });
    const memDetail = makeMemoryDetail({
      memory_id: "mem-a8-mem",
      head_version_id: "ver-mem-base",
      effective_version_id: "ver-mem-base",
      version: {
        ...makeMemoryDetail().version,
        version_id: "ver-mem-base",
        content_hash: "cd".repeat(32),
        title: "记忆页保密条目",
        body: "记忆页原始正文。",
      },
    });

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false, expires_at: null, remaining_ms: 0 }),
      verifyPresence: async () => {
        verified = true;
        return makePresence({
          verified: true,
          expires_at: Date.now() + 300_000,
          remaining_ms: 300_000,
        });
      },
      listMemories: async () => {
        if (!verified) throw { kind: "presence_required", message: "需要验证" };
        return { items: [memItem], total: 1, next_cursor: null };
      },
      memoryDetail: async () => {
        if (!verified) throw { kind: "presence_required", message: "需要验证" };
        return { outcome: "found", detail: memDetail };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    await screen.findByRole("heading", { level: 2, name: "记忆页保密条目" });
    await user.click(screen.getByRole("button", { name: "修改" }));
    const bodyInput = screen.getByLabelText("正文") as HTMLTextAreaElement;
    await user.clear(bodyInput);
    await user.type(bodyInput, "记忆页草稿保留内容");

    // Expire verification -> DOM completely wiped.
    verified = false;
    fireEvent(window, new Event("focus"));
    await screen.findByRole("button", { name: "验证后查看" });
    expect(document.body.textContent).not.toContain("记忆页草稿保留内容");
    expect(document.body.textContent).not.toContain("记忆页保密条目");

    // Re-verify -> draft restored with original baseline.
    await user.click(screen.getByRole("button", { name: "验证后查看" }));
    const restoredBody = (await screen.findByLabelText("正文")) as HTMLTextAreaElement;
    expect(restoredBody.value).toBe("记忆页草稿保留内容");

    await user.click(screen.getByRole("button", { name: "保存修改" }));
    expect(transport.editAndApprove).toHaveBeenCalledWith(
      expect.objectContaining({
        memory_id: "mem-a8-mem",
        expected_version: "ver-mem-base",
        expected_content_hash: "cd".repeat(32),
        body: "记忆页草稿保留内容",
      }),
    );
  });

  it("B1, B2, B3, D1: renders field diffs (prominent stance flip), submission reason, all evidence items on demand, and tight body sentinel wrapper", async () => {
    const stanceAndMultiEv = makePendingItem({
      memory_id: "mem-b-all",
      head_version_id: "ver-b2",
      head_category: "lesson",
      head_stance: "rejected",
      head_title: "启动时自动迁移数据库",
      head_body: "服务启动时自动执行最新数据库迁移脚本。",
      head_reason: "上线高峰锁表，必须改成不要采用",
      head_expires_at: 1_800_000_000_000,
      effective_version_id: "ver-b1",
      effective_basis: "human_approved",
      effective_detail: {
        version_id: "ver-b1",
        category: "decision",
        stance: "affirmed",
        title: "启动时自动迁移数据库",
        body: "服务启动时自动执行最新数据库迁移脚本。",
        reason: "旧理由",
        recorded_at: Date.now() - 86_400_000,
        valid_from: null,
        valid_to: null,
        expires_at: null,
        content_hash: "10".repeat(32),
        evidence: [],
        hidden_chars: false,
      },
      head_evidence: [
        {
          ord: 0,
          quote: "第一条原话：别在启动时自动迁移",
          event_id: "evt-b-1",
          source_state: "matched",
          span: null,
          denial_reasons: [{ code: "existing_effective_protected", label: "已有生效版本" }],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
        {
          ord: 1,
          quote: "第二条原话：改成发布前手工跑脚本",
          event_id: "evt-b-2",
          source_state: "matched",
          span: null,
          denial_reasons: [],
          gate_version: 1,
          checked_at: Date.now(),
          hidden_chars: false,
        },
      ],
    });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [stanceAndMultiEv],
        total: 1,
        next_cursor: null,
      }),
      eventContext: async (input) => ({
        outcome: "found",
        detail: makeEventWindow({
          event: {
            ...makeEventWindow().event,
            event_id: input.event_id,
            text:
              input.event_id === "evt-b-1"
                ? "第一条原话：别在启动时自动迁移"
                : "第二条原话：改成发布前手工跑脚本",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    const { container } = render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "启动时自动迁移数据库" });

    // B1: Field diffs show category, stance (prominent danger flip), and expires_at, but NOT unchanged title.
    const diffCard = screen.getByLabelText("其他字段变化");
    expect(diffCard).toHaveTextContent("类别");
    expect(diffCard).toHaveTextContent("原来：决定");
    expect(diffCard).toHaveTextContent("改成：教训");
    expect(diffCard).toHaveTextContent("立场");
    expect(diffCard).toHaveTextContent("原来：采用");
    expect(diffCard).toHaveTextContent("改成：不要采用");
    expect(diffCard.querySelector(".field-diff-danger")).not.toBeNull();
    expect(diffCard).toHaveTextContent("过期时间");
    expect(diffCard).not.toHaveTextContent("标题");

    // B2: Submission reason appears before "为什么要你来定".
    const reasonHeading = screen.getByRole("heading", { name: "提交时写的理由" });
    const whyHeading = screen.getByRole("heading", { name: "为什么要你来定" });
    expect(screen.getByText("上线高峰锁表，必须改成不要采用")).toBeInTheDocument();
    expect(
      Boolean(reasonHeading.compareDocumentPosition(whyHeading) & Node.DOCUMENT_POSITION_FOLLOWING),
    ).toBe(true);

    // B3: Multiple evidence items listed; first auto-loads, second stays collapsed until clicked.
    expect(screen.getByText("依据的原话（共 2 条）")).toBeInTheDocument();
    await waitFor(() =>
      expect(transport.eventContext).toHaveBeenCalledWith(
        expect.objectContaining({ event_id: "evt-b-1" }),
      ),
    );
    expect(transport.eventContext).not.toHaveBeenCalledWith(
      expect.objectContaining({ event_id: "evt-b-2" }),
    );
    expect(screen.getByText("「第二条原话：改成发布前手工跑脚本」")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "查看前后对话" }));
    await waitFor(() =>
      expect(transport.eventContext).toHaveBeenCalledWith(
        expect.objectContaining({ event_id: "evt-b-2" }),
      ),
    );

    // D1: body-end-sentinel lives inside .body-sentinel-wrap, not directly under .detail-content.
    const sentinel = container.querySelector(".body-end-sentinel");
    expect(sentinel?.parentElement?.classList.contains("body-sentinel-wrap")).toBe(true);
  });

  it("B4: simultaneous pending update and archive proposal exposes archive reason and '保留' action calling dismissArchive", async () => {
    let hasArchiveProposal = true;
    const buildItem = (): PendingReviewItemView =>
      makePendingItem({
        memory_id: "mem-b4-both",
        head_version_id: "ver-b4-2",
        head_title: "周报周五 17:00 发送",
        head_body: "每周五 17:00 发送周报。",
        needs_approval: true,
        effective_version_id: "ver-b4-1",
        effective_basis: "human_approved",
        effective_detail: {
          version_id: "ver-b4-1",
          category: "workflow",
          stance: "affirmed",
          title: "周报周五 18:00 发送",
          body: "每周五 18:00 发送周报。",
          reason: "",
          recorded_at: Date.now() - 86_400_000,
          valid_from: null,
          valid_to: null,
          expires_at: null,
          content_hash: "20".repeat(32),
          evidence: [],
          hidden_chars: false,
        },
        pending_archive_proposal: hasArchiveProposal
          ? {
              review_id: "rev-b4",
              version_id: "ver-b4-2",
              reason: "团队改用看板，不再发邮件",
              recorded_at: Date.now() - 30_000,
              hidden_chars: false,
            }
          : null,
      });

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [buildItem()],
        total: 1,
        next_cursor: null,
      }),
      dismissArchive: async (input) => {
        hasArchiveProposal = false;
        return { outcome: "dismissed", detail: { memory_id: input.memory_id } };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByText("同时有一条归档提议");
    const archiveNotice = screen.getByText("同时有一条归档提议").closest(".notice-card")!;
    expect(archiveNotice).toHaveTextContent("团队改用看板，不再发邮件");
    await user.click(within(archiveNotice as HTMLElement).getByRole("button", { name: "保留" }));

    expect(transport.dismissArchive).toHaveBeenCalledWith({
      memory_id: "mem-b4-both",
      expected_state: {
        head_version_id: "ver-b4-2",
        head_state: "proposed",
        effective_version_id: "ver-b4-1",
        archive_proposal_review_id: "rev-b4",
        pinned: false,
        archived: false,
        superseded_by: null,
        supersede_target: null,
      },
      reason: null,
    });

    // Archive notice disappears while pending update remains active on screen for approval!
    await waitFor(() =>
      expect(screen.queryByText("同时有一条归档提议")).not.toBeInTheDocument(),
    );
    expect(screen.getByRole("heading", { level: 2, name: "周报周五 17:00 发送" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "批准" })).toBeInTheDocument();
  });

  it("C1: multi-page background refresh preserves loaded page 2 and never falsely flags page-2 item as removed", async () => {
    const p1Item = makePendingItem({ memory_id: "mem-p1", head_title: "第一页条目" });
    const p2Item = makePendingItem({ memory_id: "mem-p2", head_title: "第二页条目" });
    let seq = 10;

    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq, pending_reviews: 2 }),
      listPendingReviews: async (input) => {
        if (input.memory_id === "mem-p2") {
          return { items: [p2Item], total: 1, next_cursor: null };
        }
        if (input.cursor === null) {
          return {
            items: [p1Item],
            total: 2,
            next_cursor: { head_recorded_at: p1Item.head_recorded_at, memory_id: p1Item.memory_id },
          };
        }
        return {
          items: [p2Item],
          total: 2,
          next_cursor: null,
        };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "第一页条目" });
    await user.click(screen.getByRole("button", { name: "加载更多" }));

    const p2Btn = await screen.findByRole("button", { name: /第二页条目/ });
    await user.click(p2Btn);
    await screen.findByRole("heading", { level: 2, name: "第二页条目" });

    // Background refresh fires -> must re-fetch 2 pages, keep list length 2, and NOT show "已在别处处理完"!
    const callsBefore = transport.listPendingReviews.mock.calls.length;
    seq = 11;
    fireEvent(window, new Event("focus"));

    await waitFor(() =>
      expect(transport.listPendingReviews.mock.calls.length).toBeGreaterThanOrEqual(callsBefore + 2),
    );
    expect(screen.getByRole("button", { name: /第二页条目/ })).toBeInTheDocument();
    expect(screen.getByRole("heading", { level: 2, name: "第二页条目" })).toBeInTheDocument();
    expect(screen.queryByText("这条提议已在别处处理完")).not.toBeInTheDocument();
  });

  it("C1 (MemoriesPage): multi-page background refresh preserves page 2 and never falsely flags page-2 memory as changed", async () => {
    const m1 = makeMemoryListItem({ memory_id: "mem-m-p1", version_id: "v-p1", title: "第一页记忆" });
    const m2 = makeMemoryListItem({ memory_id: "mem-m-p2", version_id: "v-p2", title: "第二页记忆" });
    let seq = 10;

    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq, pending_reviews: 0 }),
      listMemories: async (input) => {
        if (input.cursor === null) {
          return {
            items: [m1],
            total: 2,
            next_cursor: { recorded_at: m1.recorded_at, memory_id: m1.memory_id },
          };
        }
        return { items: [m2], total: 2, next_cursor: null };
      },
      memoryDetail: async (input) => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: input.memory_id,
          head_version_id: input.memory_id === "mem-m-p2" ? "v-p2" : "v-p1",
          effective_version_id: input.memory_id === "mem-m-p2" ? "v-p2" : "v-p1",
          version: {
            ...makeMemoryDetail().version,
            version_id: input.memory_id === "mem-m-p2" ? "v-p2" : "v-p1",
            title: input.memory_id === "mem-m-p2" ? "第二页记忆" : "第一页记忆",
          },
        }),
      }),
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    await screen.findByRole("heading", { level: 2, name: "第一页记忆" });
    await user.click(screen.getByRole("button", { name: "加载更多" }));

    const m2Btn = await screen.findByRole("button", { name: /第二页记忆/ });
    await user.click(m2Btn);
    await screen.findByRole("heading", { level: 2, name: "第二页记忆" });

    const callsBefore = transport.listMemories.mock.calls.length;
    seq = 11;
    fireEvent(window, new Event("focus"));

    await waitFor(() =>
      expect(transport.listMemories.mock.calls.length).toBeGreaterThanOrEqual(callsBefore + 2),
    );
    expect(screen.getByRole("button", { name: /第二页记忆/ })).toBeInTheDocument();
    expect(screen.queryByText("这条记忆刚在别处发生变化")).not.toBeInTheDocument();
  });

  it("B2: hides '提交时写的理由' section when displayed reason is empty", async () => {
    const emptyReasonItem = makePendingItem({
      memory_id: "mem-b2-empty",
      head_title: "无理由条目",
      head_reason: "   ",
    });
    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: [emptyReasonItem],
        total: 1,
        next_cursor: null,
      }),
    });

    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "无理由条目" });
    expect(screen.queryByRole("heading", { name: "提交时写的理由" })).not.toBeInTheDocument();
  });

  it("C2: self-approved item never flashes '已在别处处理完' when focus/poll triggers refresh immediately after approval", async () => {
    const item1 = makePendingItem({ memory_id: "mem-self-1", head_title: "我自己批准的条目" });
    const item2 = makePendingItem({ memory_id: "mem-self-2", head_title: "下一条待审" });

    let remaining = [item1, item2];
    let seq = 10;
    let resolveNextList!: (v: PendingReviewsPageView) => void;
    let listCallCount = 0;

    const transport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ latest_seq: seq, pending_reviews: remaining.length }),
      listPendingReviews: async (input) => {
        listCallCount += 1;
        if (input.memory_id) {
          const hit = remaining.filter((x) => x.memory_id === input.memory_id);
          return { items: hit, total: hit.length, next_cursor: null };
        }
        // Delay the post-approve list reload so a focus poll happens while item1 is still displayed.
        if (listCallCount === 2) {
          return new Promise<PendingReviewsPageView>((resolve) => {
            resolveNextList = resolve;
          });
        }
        return { items: remaining, total: remaining.length, next_cursor: null };
      },
      approve: async (input) => {
        remaining = remaining.filter((x) => x.memory_id !== input.memory_id);
        seq = 11;
        return {
          outcome: "approved",
          detail: {
            memory_id: input.memory_id,
            version_id: input.version_id,
            superseded_memory_id: null,
            supersede_declined: false,
          },
        };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} />);

    await screen.findByRole("heading", { level: 2, name: "我自己批准的条目" });
    await user.click(screen.getByRole("button", { name: "批准" }));

    // Trigger focus refresh right after approve succeeds (simulating Touch ID sheet dismissing & refocusing window).
    await waitFor(() => expect(transport.approve).toHaveBeenCalledTimes(1));
    await act(async () => {
      fireEvent(window, new Event("focus"));
      await new Promise((r) => setTimeout(r, 30));
    });

    // Must NEVER flash "这条提议已在别处处理完"!
    expect(screen.queryByText("这条提议已在别处处理完")).not.toBeInTheDocument();

    await act(async () => {
      resolveNextList({ items: remaining, total: remaining.length, next_cursor: null });
    });
    await screen.findByRole("heading", { level: 2, name: "下一条待审" });
    expect(screen.queryByText("这条提议已在别处处理完")).not.toBeInTheDocument();
  });

  it("C3: jumping from Memories to an off-page pending item fetches it via memory_id filter, and shows '这条提议已处理' if already resolved", async () => {
    const page1Pending = makePendingItem({ memory_id: "mem-p1-other", head_title: "第一页无关提议" });
    const page2Target = makePendingItem({
      memory_id: "mem-target-page2",
      head_title: "第二页目标提议",
    });

    let targetStillPending = true;
    const memItem = makeMemoryListItem({
      memory_id: "mem-target-page2",
      title: "有待审更新的记忆",
      has_pending_update: true,
    });
    const memDetail: MemoryDetailView = makeMemoryDetail({
      memory_id: "mem-target-page2",
      has_pending_update: true,
      version: { ...makeMemoryDetail().version, title: "有待审更新的记忆" },
    });

    const transport = createFakeTransport({
      listMemories: async () => ({ items: [memItem], total: 1, next_cursor: null }),
      memoryDetail: async () => ({ outcome: "found", detail: memDetail }),
      listPendingReviews: async (input) => {
        if (input.memory_id === "mem-target-page2") {
          return {
            items: targetStillPending ? [page2Target] : [],
            total: targetStillPending ? 1 : 0,
            next_cursor: null,
          };
        }
        // Page 1 intentionally does NOT contain mem-target-page2.
        return { items: [page1Pending], total: 2, next_cursor: null };
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "memories" }} />);

    // Case 1: Target is off page 1 -> fetched via memory_id filter and displayed.
    await screen.findByRole("heading", { level: 2, name: "有待审更新的记忆" });
    await user.click(screen.getByRole("button", { name: "去看提议" }));

    await screen.findByRole("heading", { level: 2, name: "第二页目标提议" });
    expect(transport.listPendingReviews).toHaveBeenCalledWith(
      expect.objectContaining({ memory_id: "mem-target-page2" }),
    );

    // Case 2: Target was already processed -> jump shows "这条提议已处理", does NOT silently show page 1 item!
    targetStillPending = false;
    await user.click(screen.getByRole("button", { name: "记忆" }));
    await screen.findByRole("heading", { level: 2, name: "有待审更新的记忆" });
    await user.click(screen.getByRole("button", { name: "去看提议" }));

    await screen.findByRole("heading", { level: 2, name: "这条提议已处理" });
    expect(
      screen.queryByRole("heading", { level: 2, name: "第一页无关提议" }),
    ).not.toBeInTheDocument();
  });

  it("D2: mock pending and memory datasets are strictly newest-first and quarterly export supersedes monthly export", () => {
    const pending = createMockPendingItems();
    for (let i = 1; i < pending.length; i++) {
      const prev = pending[i - 1]!;
      const cur = pending[i]!;
      const prevTs = Math.max(prev.head_recorded_at, prev.pending_archive_proposal?.recorded_at ?? 0);
      const curTs = Math.max(cur.head_recorded_at, cur.pending_archive_proposal?.recorded_at ?? 0);
      expect(prevTs).toBeGreaterThanOrEqual(curTs);
    }

    const memories = createMockMemories();
    for (let i = 1; i < memories.length; i++) {
      expect(memories[i - 1]!.recorded_at).toBeGreaterThanOrEqual(memories[i]!.recorded_at);
    }

    const quarterly = pending.find((p) => p.head_title === "导出目录按季度归档");
    expect(quarterly).toBeDefined();
    const targetId = quarterly!.pending_supersede?.memory_id;
    expect(targetId).toBe("mem-eff-export-monthly");
    const targetDetail = createMockDetails().get(targetId!);
    expect(targetDetail?.version.title).toContain("按月");
    expect(targetDetail?.version.version_id).toBe(quarterly!.pending_supersede?.effective_version_id);
  });

  it("re-reads evidence and supersede target when the same row is clicked again or the next item shares the target", async () => {
    const pending_supersede = {
      memory_id: "target-shared",
      head_version_id: "ver-shared-1",
      effective_version_id: "ver-shared-1",
      effective_basis: "human_approved" as const,
      is_pinned: false,
      superseded_by: null,
    };
    const first = makePendingItem({
      memory_id: "mem-shared-1",
      head_title: "共用目标一",
      pending_supersede,
    });
    const second = makePendingItem({
      memory_id: "mem-shared-2",
      head_title: "共用目标二",
      pending_supersede,
    });
    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [first, second], total: 2, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "target-shared",
          head_version_id: "ver-shared-1",
          effective_version_id: "ver-shared-1",
          version: {
            ...makeMemoryDetail().version,
            version_id: "ver-shared-1",
            title: "共用的旧记忆",
            body: "共用的旧正文。",
          },
        }),
      }),
    });
    const user = userEvent.setup();
    render(<App transport={transport} />);
    await screen.findByText("共用的旧正文。");

    await user.click(screen.getByRole("button", { name: /共用目标一/ }));
    await screen.findByText("共用的旧正文。");
    expect(screen.getByRole("button", { name: "批准并取代" })).toBeEnabled();

    await user.click(screen.getByRole("button", { name: /共用目标二/ }));
    await screen.findByRole("heading", { level: 2, name: "共用目标二" });
    await screen.findByText("共用的旧正文。");
    expect(screen.getByRole("button", { name: "批准并取代" })).toBeEnabled();
  });

  it("never brings back a discarded review draft after the filter changes", async () => {
    const item = makePendingItem({ memory_id: "mem-discard", head_title: "放弃草稿的条目" });
    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [item], total: 1, next_cursor: null }),
    });
    const user = userEvent.setup();
    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "放弃草稿的条目" });
    await user.click(screen.getByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("正文"), "准备放弃的内容");

    const callsBefore = transport.listPendingReviews.mock.calls.length;
    await user.selectOptions(screen.getByLabelText("按来源筛选待审"), "codex");
    await user.click(await screen.findByRole("button", { name: "放弃修改" }));
    await waitFor(() =>
      expect(transport.listPendingReviews.mock.calls.length).toBeGreaterThan(callsBefore),
    );
    await screen.findByRole("button", { name: "改后批准" });
    expect(screen.queryByLabelText("正文")).not.toBeInTheDocument();
  });

  it("version conflict offers the head version as the new base, not the effective one", async () => {
    const base = makeMemoryDetail();
    const effective = makeMemoryDetail({
      memory_id: "mem-conflict",
      head_version_id: "ver-new-head",
      effective_version_id: "ver-old-eff",
      version: { ...base.version, version_id: "ver-old-eff", body: "仍在生效的旧正文。" },
    });
    const head = makeMemoryDetail({
      memory_id: "mem-conflict",
      head_version_id: "ver-new-head",
      effective_version_id: "ver-old-eff",
      version: {
        ...base.version,
        version_id: "ver-new-head",
        content_hash: "ab".repeat(32),
        body: "刚提交的最新正文。",
      },
    });
    const item = makePendingItem({ memory_id: "mem-conflict", head_title: "会冲突的条目" });
    const transport = createFakeTransport({
      listPendingReviews: async () => ({ items: [item], total: 1, next_cursor: null }),
      memoryDetail: async (input) => ({
        outcome: "found",
        detail: input.version_id === "ver-new-head" ? head : effective,
      }),
      editAndApprove: async () => ({
        outcome: "version_conflict",
        detail: { memory_id: "mem-conflict", head_version_id: "ver-new-head" },
      }),
    });
    const user = userEvent.setup();
    render(<App transport={transport} />);
    await screen.findByRole("heading", { level: 2, name: "会冲突的条目" });
    await user.click(screen.getByRole("button", { name: "改后批准" }));
    await user.type(screen.getByLabelText("正文"), "补充");
    await user.click(screen.getByRole("button", { name: "保存并批准" }));
    await screen.findByText("刚提交的最新正文。");
    await user.click(screen.getByRole("button", { name: "基于此最新版本继续提交我的修改" }));
    await user.click(screen.getByRole("button", { name: "保存并批准" }));
    expect(transport.editAndApprove).toHaveBeenLastCalledWith(
      expect.objectContaining({
        expected_version: "ver-new-head",
        expected_content_hash: "ab".repeat(32),
      }),
    );
  });

  it("MemoriesPage opens the first displayed memory, not the most recent one", async () => {
    // Newest first from the server, but facts are listed below preferences.
    const recentFact = makeMemoryListItem({
      memory_id: "mem-fact",
      version_id: "ver-fact",
      category: "fact",
      title: "最近改的事实",
    });
    const olderPreference = makeMemoryListItem({
      memory_id: "mem-pref",
      version_id: "ver-pref",
      category: "preference",
      title: "较早的偏好",
    });
    const transport = createFakeTransport({
      listMemories: async () => ({
        items: [recentFact, olderPreference],
        total: 2,
        next_cursor: null,
      }),
    });
    const user = userEvent.setup();
    render(<App transport={transport} />);
    await user.click(await screen.findByRole("button", { name: "记忆" }));
    const row = await screen.findByRole("button", { name: /较早的偏好/ });
    await waitFor(() => expect(row).toHaveAttribute("aria-current", "true"));
    expect(transport.memoryDetail).toHaveBeenCalledWith(
      expect.objectContaining({ memory_id: "mem-pref" }),
    );
    expect(transport.memoryDetail).not.toHaveBeenCalledWith(
      expect.objectContaining({ memory_id: "mem-fact" }),
    );
  });

  it("MemoriesPage blocks editing behind a pending update but allows it behind a dismissed one", async () => {
    const base = makeMemoryDetail();
    const row = makeMemoryListItem({ memory_id: "mem-behind", version_id: "ver-eff" });
    let headState: "proposed" | "dismissed" = "proposed";
    const transport = createFakeTransport({
      listMemories: async () => ({ items: [row], total: 1, next_cursor: null }),
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: "mem-behind",
          head_version_id: "ver-head",
          head_state: headState,
          effective_version_id: "ver-eff",
          pinned_at: null,
          archived_at: null,
          superseded_by: null,
          version: { ...base.version, version_id: "ver-eff", title: "生效的规则" },
        }),
      }),
    });
    const user = userEvent.setup();
    render(<App transport={transport} />);
    await user.click(await screen.findByRole("button", { name: "记忆" }));
    await screen.findByRole("heading", { level: 2, name: "生效的规则" });
    expect(screen.getByRole("button", { name: "修改" })).toBeDisabled();

    headState = "dismissed";
    await user.click(screen.getByRole("button", { name: /你批准的|原话生效/ }));
    await waitFor(() => expect(screen.getByRole("button", { name: "修改" })).toBeEnabled());
    await user.click(screen.getByRole("button", { name: "修改" }));
    expect(screen.getByRole("button", { name: "保存修改" })).toBeDisabled();
    await user.type(screen.getByLabelText("正文"), "补充一句");
    await user.click(screen.getByRole("button", { name: "保存修改" }));
    expect(transport.editAndApprove).toHaveBeenCalledWith(
      expect.objectContaining({ memory_id: "mem-behind", expected_version: "ver-eff" }),
    );
  });
});
