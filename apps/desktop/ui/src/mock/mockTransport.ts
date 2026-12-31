import type { DesktopTransport, ThemePreference } from "../api/types";
import type {
  AppError,
  MemoryDetailView,
  MemoryListItemView,
  PendingReviewItemView,
  PresenceStatusView,
  RemoteProfileView,
} from "../bindings";
import {
  MOCK_BUILD_SENTINEL,
  createMockAccessPolicy,
  createMockConnectionStatus,
  createMockDaemonStatus,
  createMockDetails,
  createMockEventWindows,
  createMockMemories,
  createMockNarrowFitUpdateItem,
  createMockPendingItems,
} from "./mockData";
import {
  createMockMaintenanceOverview,
  createMockPurgePlan,
  createMockPurgeResult,
  createMockScanResult,
  createMockUndoSessionPlan,
} from "./mockMaintenance";
import {
  createMockSessionBundles,
  findMockLongEventWindow,
  runMockSearch,
  sliceMockRawEvent,
} from "./mockSessions";
import {
  buildMockReflectConsentPreview,
  createMockReflectEngines,
  createMockReflectStatus,
} from "./mockReflect";
import {
  buildMockConsentPreview,
  createMockDownloadStatus,
  createMockEmbeddingCatalog,
  createMockEmbeddingProjects,
  createMockEmbeddingStatus,
  createMockSettingsAccessPolicy,
  createMockSources,
} from "./mockSettings";

function readSearchParams(): URLSearchParams {
  if (typeof window === "undefined") {
    return new URLSearchParams();
  }
  return new URLSearchParams(window.location.search);
}

function makeMockError(kind: AppError["kind"], message: string, code?: string): AppError {
  return { kind, message, code: code ?? null };
}

function createMockTransport(): DesktopTransport {
  const params = readSearchParams();
  const scenario = params.get("scenario") ?? "review-update";
  const themeParam = params.get("theme");

  // Retain reference to sentinel strictly inside mock bundle so check.sh can verify absence in prod.
  void MOCK_BUILD_SENTINEL;

  let theme: ThemePreference =
    themeParam === "light" || themeParam === "dark" || themeParam === "system"
      ? themeParam
      : "system";

  let verified = params.get("verified") === "1";
  let expiresAt: number | null = verified ? Date.now() + 300_000 : null;

  // Scenario "reconnect-recovery": starts connected so content renders, then briefly drops
  // daemon connection to display the "正在重新连接" banner, and recovers on retry/poll.
  let reconnectPhase: "initial" | "disconnected" | "recovered" = "initial";
  let reconnectScheduled = false;
  let mockLatestSeq = 1204;

  let pendingItems: PendingReviewItemView[] =
    scenario === "review-empty"
      ? []
      : scenario === "review-narrow-fit"
        ? [createMockNarrowFitUpdateItem(), ...createMockPendingItems()]
        : createMockPendingItems();

  let memories: MemoryListItemView[] =
    scenario === "memories-empty" ? [] : createMockMemories();

  const details: Map<string, MemoryDetailView> = createMockDetails();
  const eventWindows = createMockEventWindows();
  const sessionBundles = createMockSessionBundles(pendingItems);
  let accessPolicy = scenario.startsWith("settings")
    ? createMockSettingsAccessPolicy(scenario)
    : createMockAccessPolicy(scenario);

  // D3 mock state (all fabricated, never stores API keys).
  let mockSources = createMockSources(scenario);
  let mockCatalog = createMockEmbeddingCatalog(scenario);
  let mockEmbeddingStatus = createMockEmbeddingStatus(scenario);
  let mockDownloadStatus = createMockDownloadStatus(scenario);
  const mockEmbeddingProjects = createMockEmbeddingProjects();
  let mockMaintenanceOverview = createMockMaintenanceOverview(scenario);
  let mockCleanupPending =
    scenario === "d4-result-incomplete" ||
    scenario === "d4-result-many-items" ||
    scenario === "d4-result-cleanup-retried" ||
    scenario === "d4-settings-maintenance-error";
  let mockReflectStatus = createMockReflectStatus(scenario);
  let mockReflectEngines = createMockReflectEngines(scenario);
  let mockReflectTestRunning: string | null = null;

  function syncSessionMemoryState(
    memoryId: string,
    update: (m: (typeof sessionBundles)[number]["memories"][number]) => void,
  ): void {
    for (const bundle of sessionBundles) {
      for (const sm of bundle.memories) {
        if (sm.memory.memory_id === memoryId) {
          update(sm);
        }
      }
      bundle.session.pending_count = bundle.memories.filter((m) => m.pending !== null).length;
    }
  }

  function currentPresence(): PresenceStatusView {
    if (!verified || expiresAt === null || expiresAt <= Date.now()) {
      verified = false;
      expiresAt = null;
      return { verified: false, expires_at: null, remaining_ms: 0 };
    }
    return {
      verified: true,
      expires_at: expiresAt,
      remaining_ms: Math.max(0, expiresAt - Date.now()),
    };
  }

  function ensureReadable(): void {
    if (accessPolicy.require_terminal && !currentPresence().verified) {
      throw makeMockError("presence_required", "需要先通过身份验证才能查看内容。");
    }
  }

  function ensureVerifiedForMutation(): void {
    if (!currentPresence().verified) {
      verified = true;
      expiresAt = Date.now() + 300_000;
    } else {
      expiresAt = Date.now() + 300_000;
    }
  }

  function synthesizeDetailFromList(item: MemoryListItemView): MemoryDetailView {
    return {
      memory_id: item.memory_id,
      scope: item.scope,
      project_id: item.project_id,
      lifecycle: item.lifecycle,
      topic_key: item.topic_key,
      head_version_id: item.version_id,
      head_state: item.head_state,
      effective_version_id: item.effective_basis ? item.version_id : null,
      effective_basis: item.effective_basis,
      has_pending_update: item.has_pending_update,
      superseded_by: item.superseded_by,
      pinned_at: item.pinned ? item.recorded_at : null,
      archived_at: item.archived_at,
      unverified: false,
      pending_archive_proposal: null,
      pending_supersede: null,
      version: {
        version_id: item.version_id,
        category: item.category,
        stance: item.stance,
        author_kind: "agent",
        recorded_at: item.recorded_at,
        valid_from: item.valid_from,
        valid_to: item.valid_to,
        expires_at: item.expires_at,
        content_hash: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        title: item.title,
        body: item.body_excerpt,
        reason: "样例记忆",
        provider: item.provider,
        native_session_id: null,
        session_id: null,
        refs: [],
        evidence: [],
        hidden_chars: item.hidden_chars,
      },
      versions: [
        {
          version_id: item.version_id,
          author_kind: "agent",
          provider: item.provider,
          native_session_id: null,
          session_id: null,
          recorded_at: item.recorded_at,
          category: item.category,
          stance: item.stance,
          valid_from: item.valid_from,
          valid_to: item.valid_to,
          expires_at: item.expires_at,
        },
      ],
      versions_total: 1,
      actions: item.approved_at
        ? [
            {
              action: "approve",
              actor: "human",
              version_id: item.version_id,
              reason: null,
              recorded_at: item.approved_at,
              hidden_chars: false,
            },
          ]
        : [],
      actions_total: item.approved_at ? 1 : 0,
      anchor: null,
      hidden_chars: item.hidden_chars,
    };
  }

  return {
    async connectionStatus() {
      if (scenario === "reconnect-recovery") {
        if (reconnectPhase === "initial") {
          if (!reconnectScheduled && typeof window !== "undefined") {
            reconnectScheduled = true;
            window.setTimeout(() => {
              if (reconnectPhase === "initial") {
                reconnectPhase = "disconnected";
                window.dispatchEvent(new Event("focus"));
              }
            }, 180);
          }
          return createMockConnectionStatus("review-update");
        }
        if (reconnectPhase === "disconnected") {
          // Stay disconnected on the first probe triggered by the simulated drop,
          // then recover on the user's manual "立即重试" or next poll.
          reconnectPhase = "recovered";
          return createMockConnectionStatus("conn-unavailable");
        }
        mockLatestSeq += 1;
        return createMockConnectionStatus("review-update");
      }
      return createMockConnectionStatus(scenario);
    },

    async presenceStatus() {
      return currentPresence();
    },

    async endVerification() {
      verified = false;
      expiresAt = null;
    },

    async verifyPresence() {
      verified = true;
      expiresAt = Date.now() + 300_000;
      return currentPresence();
    },

    async accessPolicy() {
      if (scenario === "settings-access-error") {
        throw makeMockError("daemon_error", "读取访问策略失败。", "daemon_error");
      }
      return accessPolicy;
    },

    async daemonStatus() {
      if (scenario === "settings-status-error") {
        throw makeMockError("daemon_error", "读取后台服务状态失败。", "daemon_error");
      }
      if (scenario === "reconnect-recovery" && reconnectPhase === "disconnected") {
        throw makeMockError("daemon_unavailable", "后台守护进程暂时断开连接。");
      }
      const st = createMockDaemonStatus(pendingItems.length, scenario);
      return { ...st, latest_seq: mockLatestSeq, purge_cleanup_pending: mockCleanupPending };
    },

    async listPendingReviews(input) {
      ensureReadable();
      const filtered = pendingItems.filter((item) => {
        if (input.scope && item.scope !== input.scope) return false;
        if (input.project_id && item.project_id !== input.project_id) return false;
        if (input.provider && item.head_provider !== input.provider) return false;
        if (input.background_only && !(item.background ?? false)) return false;
        if (input.memory_id && item.memory_id !== input.memory_id) return false;
        return true;
      });
      return {
        items: filtered,
        total: filtered.length,
        next_cursor: null,
      };
    },

    async listMemories(input) {
      ensureReadable();
      if (scenario === "route-not-found") {
        throw makeMockError("route_not_found", "当前守护进程缺少该功能接口。", "not_found");
      }
      const filtered = memories.filter((m) => {
        if (input.state === "effective" && (m.archived_at !== null || m.superseded_by !== null)) {
          return false;
        }
        if (input.state === "archived" && m.archived_at === null) return false;
        if (input.state === "superseded" && m.superseded_by === null) return false;
        if (input.state === "proposed" && m.head_state !== "proposed") return false;
        if (input.state === "dismissed" && m.head_state !== "dismissed") return false;

        if (input.project.kind === "global" && m.scope !== "global") return false;
        if (input.project.kind === "project" && m.project_id !== input.project.project_id) {
          return false;
        }
        return true;
      });
      return {
        items: filtered,
        total: filtered.length,
        next_cursor: null,
      };
    },

    async memoryDetail(input) {
      ensureReadable();
      const existing = details.get(input.memory_id);
      if (existing) {
        return { outcome: "found", detail: existing };
      }
      const fromList = memories.find((m) => m.memory_id === input.memory_id);
      if (fromList) {
        return { outcome: "found", detail: synthesizeDetailFromList(fromList) };
      }
      return { outcome: "not_found" };
    },

    async eventContext(input) {
      ensureReadable();
      const dynamicWin = findMockLongEventWindow(
        sessionBundles,
        input.event_id,
        input.text_from,
      );
      if (dynamicWin && input.text_from > 0) {
        return { outcome: "found", detail: dynamicWin };
      }
      const win = eventWindows.get(input.event_id);
      if (win) {
        return { outcome: "found", detail: win };
      }
      if (dynamicWin) {
        return { outcome: "found", detail: dynamicWin };
      }
      return { outcome: "event_not_found" };
    },

    async listSessions(input) {
      ensureReadable();
      if (scenario === "conv-route-not-found" || scenario === "route-not-found") {
        throw makeMockError("route_not_found", "当前守护进程缺少对话列表接口。", "not_found");
      }

      if (input.session_ids && input.session_ids.length > 0) {
        const byId = new Map(sessionBundles.map((b) => [b.session.session_id, b.session]));
        const items = input.session_ids
          .map((id) => byId.get(id))
          .filter((x): x is NonNullable<typeof x> => x !== undefined);
        return { items, total: items.length, next_cursor: null };
      }

      const matchesFilter = (s: (typeof sessionBundles)[number]["session"]) => {
        if (input.provider && s.provider !== input.provider) return false;
        if (input.project?.kind === "global" && s.project_id !== null) return false;
        if (input.project?.kind === "project" && s.project_id !== input.project.project_id) {
          return false;
        }
        const sortTime = s.last_event_at ?? s.started_at ?? 0;
        if (input.after !== null && sortTime < input.after) return false;
        if (input.before !== null && sortTime > input.before) return false;
        return true;
      };

      const matching = sessionBundles.map((b) => b.session).filter(matchesFilter);
      const matchingIds = new Set(matching.map((s) => s.session_id));

      let filtered: typeof matching;
      if (input.parent?.kind === "children_of") {
        const parentSessionId = input.parent.session_id;
        filtered = matching.filter((s) => s.parent_session_id === parentSessionId);
      } else {
        // top_level: no parent OR parent not in current filtered set (§13.2)
        filtered = matching.filter(
          (s) => s.parent_session_id === null || !matchingIds.has(s.parent_session_id),
        );
      }

      filtered.sort((a, b) => {
        const ta = a.last_event_at ?? a.started_at ?? 0;
        const tb = b.last_event_at ?? b.started_at ?? 0;
        if (ta !== tb) return tb - ta;
        return a.session_id.localeCompare(b.session_id);
      });

      const limit = Math.max(1, Math.min(200, input.limit ?? 100));
      let startIdx = 0;
      if (input.cursor) {
        const idx = filtered.findIndex((s) => s.session_id === input.cursor!.session_id);
        startIdx = idx >= 0 ? idx + 1 : filtered.length;
      }
      const pageItems = filtered.slice(startIdx, startIdx + limit).map((s) => ({
        ...s,
        child_count: matching.filter((c) => c.parent_session_id === s.session_id).length,
      }));
      const last = pageItems[pageItems.length - 1];
      const nextCursor =
        startIdx + limit < filtered.length && last
          ? {
              sort_time: last.last_event_at ?? last.started_at ?? 0,
              session_id: last.session_id,
            }
          : null;

      return { items: pageItems, total: filtered.length, next_cursor: nextCursor };
    },

    async sessionEvents(input) {
      ensureReadable();
      if (scenario === "conv-route-not-found" || scenario === "route-not-found") {
        throw makeMockError("route_not_found", "当前守护进程缺少对话消息接口。", "not_found");
      }
      const bundle = sessionBundles.find((b) => b.session.session_id === input.session_id);
      if (!bundle) {
        return { outcome: "session_not_found" };
      }

      const allRaw = bundle.events;
      const humanRaw = allRaw.filter((e) => e.author_kind === "human" && e.role === "user");
      const pool = input.only_human ? humanRaw : allRaw;
      const limit = Math.max(1, Math.min(100, input.limit ?? 50));

      let startIdx = 0;
      let endIdx = pool.length;

      if (input.position.kind === "start") {
        startIdx = 0;
        endIdx = Math.min(pool.length, limit);
      } else if (input.position.kind === "end") {
        endIdx = pool.length;
        startIdx = Math.max(0, endIdx - limit);
      } else if (input.position.kind === "around") {
        const aroundEventId = input.position.event_id;
        const targetRaw = allRaw.find((e) => e.event_id === aroundEventId);
        if (!targetRaw) {
          return { outcome: "event_not_in_session" };
        }
        let centerIdx = pool.findIndex((e) => e.event_id === targetRaw.event_id);
        if (centerIdx < 0 && pool.length > 0) {
          // Non-human event under `only_human`: nearest human event (§13.2).
          let best = 0;
          let bestDist = Infinity;
          for (let i = 0; i < pool.length; i++) {
            const d = Math.abs(pool[i]!.ordinal - targetRaw.ordinal);
            if (d < bestDist) {
              bestDist = d;
              best = i;
            }
          }
          centerIdx = best;
        }
        const half = Math.floor(limit / 2);
        startIdx = Math.max(0, centerIdx - half);
        endIdx = Math.min(pool.length, startIdx + limit);
        startIdx = Math.max(0, endIdx - limit);
      } else if (input.position.kind === "before") {
        const cur = input.position.cursor;
        endIdx = pool.findIndex(
          (e) =>
            e.ordinal > cur.ordinal ||
            (e.ordinal === cur.ordinal && e.event_id >= cur.event_id),
        );
        if (endIdx < 0) endIdx = pool.length;
        startIdx = Math.max(0, endIdx - limit);
      } else if (input.position.kind === "after") {
        const cur = input.position.cursor;
        startIdx = pool.findIndex(
          (e) =>
            e.ordinal > cur.ordinal ||
            (e.ordinal === cur.ordinal && e.event_id > cur.event_id),
        );
        if (startIdx < 0) startIdx = pool.length;
        endIdx = Math.min(pool.length, startIdx + limit);
      }

      const items = pool.slice(startIdx, endIdx).map((e) => sliceMockRawEvent(e, 0));
      return {
        outcome: "found",
        detail: {
          items,
          total: allRaw.length,
          human_total: humanRaw.length,
          has_before: startIdx > 0,
          has_after: endIdx < pool.length,
          hidden_chars: items.some((it) => it.hidden_chars),
        },
      };
    },

    async sessionMemories(input) {
      ensureReadable();
      if (scenario === "conv-route-not-found" || scenario === "route-not-found") {
        throw makeMockError("route_not_found", "当前守护进程缺少会话记忆接口。", "not_found");
      }
      const bundle = sessionBundles.find((b) => b.session.session_id === input.session_id);
      if (!bundle) {
        return { outcome: "session_not_found" };
      }
      const pendingTotal = bundle.memories.filter((m) => m.pending !== null).length;
      return {
        outcome: "found",
        detail: {
          items: bundle.memories.map((m) => ({ ...m })),
          total: bundle.memories.length,
          pending_total: pendingTotal,
          next_cursor: null,
        },
      };
    },

    async search(input) {
      ensureReadable();
      if (scenario === "search-route-not-found") {
        throw makeMockError("route_not_found", "当前守护进程缺少搜索接口。", "not_found");
      }
      return runMockSearch(input, sessionBundles, scenario);
    },

    async approve(input) {
      ensureVerifiedForMutation();
      const idx = pendingItems.findIndex((x) => x.memory_id === input.memory_id);
      const item =
        idx >= 0
          ? pendingItems[idx]!
          : (sessionBundles
              .flatMap((b) => b.memories)
              .find((sm) => sm.memory.memory_id === input.memory_id && sm.pending !== null)
              ?.pending ?? null);
      if (!item) return { outcome: "not_found" };
      pendingItems = pendingItems.filter((x) => x.memory_id !== input.memory_id);
      syncSessionMemoryState(input.memory_id, (sm) => {
        sm.pending = null;
        sm.is_effective = true;
        sm.head_state = "active";
        sm.memory = {
          ...sm.memory,
          head_state: "active",
          effective_basis: "human_approved",
          approved_at: Date.now(),
        };
      });
      return {
        outcome: "approved",
        detail: {
          memory_id: item.memory_id,
          version_id: input.version_id,
          superseded_memory_id:
            input.supersede_decision?.kind === "apply"
              ? item.pending_supersede?.memory_id ?? null
              : null,
          supersede_declined: input.supersede_decision?.kind === "decline",
        },
      };
    },

    async batchApprove(input) {
      ensureVerifiedForMutation();
      const results = input.items.map((entry) => {
        pendingItems = pendingItems.filter((x) => x.memory_id !== entry.memory_id);
        return {
          memory_id: entry.memory_id,
          result: { status: "approved" as const, version_id: entry.version_id },
        };
      });
      return { results, stopped_on_unknown: false };
    },

    async editAndApprove(input) {
      ensureVerifiedForMutation();
      pendingItems = pendingItems.filter((x) => x.memory_id !== input.memory_id);
      const mem = memories.find((m) => m.memory_id === input.memory_id);
      if (mem) {
        mem.title = input.title;
        mem.body_excerpt = input.body;
        mem.category = input.category;
        mem.stance = input.stance;
      }
      const det = details.get(input.memory_id);
      if (det) {
        det.version.title = input.title;
        det.version.body = input.body;
        det.version.category = input.category;
        det.version.stance = input.stance;
      }
      syncSessionMemoryState(input.memory_id, (sm) => {
        sm.pending = null;
        sm.is_effective = true;
        sm.head_state = "active";
        sm.body = input.body;
        sm.effective_body = null;
        sm.memory = {
          ...sm.memory,
          title: input.title,
          body_excerpt: input.body.slice(0, 200),
          category: input.category,
          stance: input.stance,
          head_state: "active",
          effective_basis: "human_approved",
          approved_at: Date.now(),
        };
      });
      return {
        outcome: "edited",
        detail: {
          state: {
            memory_id: input.memory_id,
            version_id: `${input.expected_version}-edited`,
            is_head: true,
            head_state: "active",
            is_effective: true,
            effective_version_id: `${input.expected_version}-edited`,
            effective_basis: "human_approved",
          },
          supersede_applied: input.supersede_decision?.kind === "apply",
        },
      };
    },

    async dismiss(input) {
      ensureVerifiedForMutation();
      pendingItems = pendingItems.filter((x) => x.memory_id !== input.memory_id);
      syncSessionMemoryState(input.memory_id, (sm) => {
        sm.pending = null;
        sm.head_state = "dismissed";
        sm.memory = { ...sm.memory, head_state: "dismissed" };
      });
      return {
        outcome: "dismissed",
        detail: {
          memory_id: input.memory_id,
          version_id: input.version_id,
          superseded_memories: [],
        },
      };
    },

    async dismissSession(input) {
      ensureVerifiedForMutation();
      const matched = pendingItems.filter(
        (x) =>
          x.head_provider === input.provider &&
          x.head_native_session_id === input.native_session_id,
      );
      const ids = matched.map((x) => x.memory_id);
      pendingItems = pendingItems.filter((x) => !ids.includes(x.memory_id));
      return {
        outcome: "completed",
        detail: {
          dismissed_count: ids.length,
          memory_ids: ids,
          superseded_memories: [],
        },
      };
    },

    async archive(input) {
      ensureVerifiedForMutation();
      pendingItems = pendingItems.filter((x) => x.memory_id !== input.memory_id);
      memories = memories.map((m) =>
        m.memory_id === input.memory_id ? { ...m, archived_at: Date.now() } : m,
      );
      const det = details.get(input.memory_id);
      if (det) det.archived_at = Date.now();
      return {
        outcome: "archived",
        detail: { memory_id: input.memory_id, superseded_memories: [] },
      };
    },

    async dismissArchive(input) {
      ensureVerifiedForMutation();
      const target = pendingItems.find((x) => x.memory_id === input.memory_id);
      if (target && target.needs_approval) {
        // Simultaneous update + archive proposal: keep the pending update in queue (B4).
        pendingItems = pendingItems.map((x) =>
          x.memory_id === input.memory_id ? { ...x, pending_archive_proposal: null } : x,
        );
      } else {
        pendingItems = pendingItems.filter((x) => x.memory_id !== input.memory_id);
      }
      return { outcome: "dismissed", detail: { memory_id: input.memory_id } };
    },

    async revoke(input) {
      ensureVerifiedForMutation();
      pendingItems = pendingItems.filter((x) => x.memory_id !== input.memory_id);
      memories = memories.filter((m) => m.memory_id !== input.memory_id);
      return {
        outcome: "revoked",
        detail: {
          memory_id: input.memory_id,
          revoked_version_id: "ver-revoked",
          new_head_state: "dismissed",
          superseded_memories: [],
        },
      };
    },

    async restore(input) {
      ensureVerifiedForMutation();
      memories = memories.map((m) =>
        m.memory_id === input.memory_id ? { ...m, archived_at: null, superseded_by: null } : m,
      );
      const det = details.get(input.memory_id);
      if (det) {
        det.archived_at = null;
        det.superseded_by = null;
      }
      return { outcome: "restored", detail: { memory_id: input.memory_id } };
    },

    async pin(input) {
      ensureVerifiedForMutation();
      memories = memories.map((m) =>
        m.memory_id === input.memory_id ? { ...m, pinned: true } : m,
      );
      const det = details.get(input.memory_id);
      if (det) det.pinned_at = Date.now();
      return { outcome: "pinned", detail: { memory_id: input.memory_id } };
    },

    async unpin(input) {
      ensureVerifiedForMutation();
      memories = memories.map((m) =>
        m.memory_id === input.memory_id ? { ...m, pinned: false } : m,
      );
      const det = details.get(input.memory_id);
      if (det) det.pinned_at = null;
      return { outcome: "unpinned", detail: { memory_id: input.memory_id } };
    },

    async sources() {
      if (scenario === "settings-sources-outdated") {
        throw makeMockError("route_not_found", "当前守护进程缺少来源管理接口。", "not_found");
      }
      if (scenario === "settings-sources-error") {
        throw makeMockError("daemon_error", "读取对话来源失败。", "daemon_error");
      }
      return { sources: mockSources.sources.map((s) => ({ ...s })) };
    },

    async embeddingStatus() {
      if (scenario === "settings-search-outdated") {
        throw makeMockError("route_not_found", "当前守护进程缺少向量状态接口。", "not_found");
      }
      return { ...mockEmbeddingStatus };
    },

    async embeddingCatalog() {
      if (scenario === "settings-search-outdated") {
        throw makeMockError(
          "route_not_found",
          "当前安装的 silt 版本较旧，不支持该功能。",
          "silt_outdated",
        );
      }
      if (
        scenario === "settings-search-error" ||
        scenario === "settings-search-list-error-with-consent"
      ) {
        throw makeMockError("daemon_error", "读取向量配置失败。", "silt_read_failed");
      }
      return {
        config: { ...mockCatalog.config },
        models: mockCatalog.models.map((m) => ({ ...m })),
        remotes: mockCatalog.remotes.map((r) => ({ ...r })),
        invalid_profiles: mockCatalog.invalid_profiles.map((i) => ({ ...i })),
        consent: mockCatalog.consent ? { ...mockCatalog.consent } : null,
        consent_revision: mockCatalog.consent_revision,
      };
    },

    async embeddingConsentSummary() {
      if (scenario === "settings-search-list-error-with-consent") {
        return {
          consent: mockCatalog.consent
            ? { ...mockCatalog.consent, matched_profile: null }
            : {
                spec_id: "spec-online-v1",
                endpoint: "https://api.example.com/v1",
                model: "example-embedding-v2",
                allowed_project_count: 2,
                include_events: false,
                revision: 3,
                granted_at: Date.now() - 86_400_000,
                matched_profile: null,
              },
          consent_revision: mockCatalog.consent_revision,
        };
      }
      return {
        consent: mockCatalog.consent ? { ...mockCatalog.consent, matched_profile: null } : null,
        consent_revision: mockCatalog.consent_revision,
      };
    },

    async downloadStatus() {
      if (mockDownloadStatus.state === "downloading") {
        const nextDone = Math.min(
          mockDownloadStatus.total_bytes,
          mockDownloadStatus.downloaded_bytes + 12 * 1024 * 1024,
        );
        mockDownloadStatus = { ...mockDownloadStatus, downloaded_bytes: nextDone };
      }
      return { ...mockDownloadStatus };
    },

    async embeddingProjects() {
      ensureReadable();
      return {
        projects: mockEmbeddingProjects.projects.map((p) => ({
          ...p,
          merged: p.merged.map((m) => ({ ...m })),
        })),
      };
    },

    async embeddingConsentPreview(input) {
      ensureReadable();
      const remote = mockCatalog.remotes.find((r) => r.profile === input.profile);
      if (!remote) {
        throw makeMockError("daemon_error", "设置在别处发生了变化。", "settings_changed");
      }
      return buildMockConsentPreview(
        remote,
        mockEmbeddingProjects,
        input.project_ids,
        input.include_events,
      );
    },

    async setAccessPolicy(input) {
      if (input.agent_mode === null && input.require_terminal === null) {
        throw makeMockError("invalid_request", "至少指定一项访问设置。", "invalid_arguments");
      }
      const nextMode = input.agent_mode ?? accessPolicy.agent_mode;
      const nextReqTerm = input.require_terminal ?? accessPolicy.require_terminal;
      const rank = { human_only: 0, write_only: 1, full: 2 } as const;
      const relaxing =
        rank[nextMode] > rank[accessPolicy.agent_mode] ||
        (accessPolicy.require_terminal && !nextReqTerm);
      if (
        relaxing &&
        (input.expected.agent_mode !== accessPolicy.agent_mode ||
          input.expected.require_terminal !== accessPolicy.require_terminal)
      ) {
        throw makeMockError("daemon_error", "设置在别处发生了变化。", "settings_changed");
      }
      accessPolicy = {
        agent_mode: nextMode,
        require_terminal: nextReqTerm,
        updated_at: Date.now(),
      };
      return { ...accessPolicy };
    },

    async setSourceEnabled(input) {
      const idx = mockSources.sources.findIndex((s) => s.provider === input.provider);
      if (idx < 0) {
        throw makeMockError("invalid_request", "未知的对话来源。");
      }
      const cur = mockSources.sources[idx]!;
      if (input.enabled) {
        ensureVerifiedForMutation();
      }
      const updated = { ...cur, enabled: input.enabled, updated_at: Date.now() };
      mockSources = {
        sources: mockSources.sources.map((s, i) => (i === idx ? updated : s)),
      };
      return { ...updated };
    },

    async pickAndSetSourceDir(input) {
      ensureVerifiedForMutation();
      const idx = mockSources.sources.findIndex((s) => s.provider === input.provider);
      if (idx < 0) {
        throw makeMockError("invalid_request", "未知的对话来源。");
      }
      const cur = mockSources.sources[idx]!;
      const updated = {
        ...cur,
        root_dir: `/Volumes/Work/${cur.provider}`,
        is_default_dir: false,
        dir_exists: true,
        updated_at: Date.now(),
      };
      mockSources = {
        sources: mockSources.sources.map((s, i) => (i === idx ? updated : s)),
      };
      return { outcome: "updated", source: { ...updated } };
    },

    async resetSourceDir(input) {
      ensureVerifiedForMutation();
      const idx = mockSources.sources.findIndex((s) => s.provider === input.provider);
      if (idx < 0) {
        throw makeMockError("invalid_request", "未知的对话来源。");
      }
      const cur = mockSources.sources[idx]!;
      const updated = {
        ...cur,
        root_dir: `/Users/example/.${cur.provider}`,
        is_default_dir: true,
        dir_exists: true,
        updated_at: Date.now(),
      };
      mockSources = {
        sources: mockSources.sources.map((s, i) => (i === idx ? updated : s)),
      };
      return { ...updated };
    },

    async startModelDownload(input) {
      ensureVerifiedForMutation();
      const target = mockCatalog.models.find((m) => m.name === input.model);
      if (!target) {
        throw makeMockError("invalid_request", "未知的内置模型名称。", "unknown_model");
      }
      mockDownloadStatus = {
        state: "downloading",
        model: target.name,
        downloaded_bytes: target.downloaded_bytes,
        total_bytes: target.total_bytes,
      };
      return { ...mockDownloadStatus };
    },

    async pauseModelDownload() {
      if (mockDownloadStatus.state === "downloading") {
        const pausedModel = mockDownloadStatus.model;
        const done = mockDownloadStatus.downloaded_bytes;
        mockCatalog = {
          ...mockCatalog,
          models: mockCatalog.models.map((m) =>
            m.name === pausedModel
              ? { ...m, downloaded_bytes: done, state: done > 0 ? "incomplete" : "missing" }
              : m,
          ),
        };
      }
      mockDownloadStatus = { state: "idle" };
      return { ...mockDownloadStatus };
    },

    async useBuiltinModel(input) {
      ensureVerifiedForMutation();
      const target = mockCatalog.models.find((m) => m.name === input.model);
      if (!target) {
        throw makeMockError("invalid_request", "未知的内置模型名称。", "unknown_model");
      }
      if (target.state !== "ready") {
        throw makeMockError("invalid_request", "模型尚未下载完成。", "model_missing");
      }
      if (target.in_use) {
        return { daemon: "unchanged" };
      }
      mockCatalog = {
        ...mockCatalog,
        config: {
          state: "builtin",
          reason: null,
          reason_message: null,
          active_profile: target.name,
          active_model: target.name,
        },
        models: mockCatalog.models.map((m) => ({ ...m, in_use: m.name === target.name })),
        remotes: mockCatalog.remotes.map((r) => ({ ...r, in_use: false })),
      };
      mockEmbeddingStatus = {
        ...mockEmbeddingStatus,
        state: { state: "idle" },
        model: target.name,
        dimensions: target.dimensions,
        remote: null,
      };
      return { daemon: "reloaded" };
    },

    async disableEmbedding() {
      if (mockCatalog.config.state === "off" || mockCatalog.config.state === "absent") {
        return { daemon: "unchanged" };
      }
      mockCatalog = {
        ...mockCatalog,
        config: {
          state: "off",
          reason: null,
          reason_message: null,
          active_profile: null,
          active_model: null,
        },
        models: mockCatalog.models.map((m) => ({ ...m, in_use: false })),
        remotes: mockCatalog.remotes.map((r) => ({ ...r, in_use: false })),
      };
      mockEmbeddingStatus = {
        ...mockEmbeddingStatus,
        state: { state: "off" },
        model: null,
        dimensions: null,
        remote: null,
      };
      return { daemon: "reloaded" };
    },

    async saveRemoteProvider(input) {
      // Never store or log `input.api_key` in mock state (§18.3).
      let host: string;
      try {
        host = new URL(input.base_url).hostname;
      } catch {
        throw makeMockError("invalid_request", "接口地址格式无效。", "invalid_base_url");
      }
      const profileName = input.profile ?? `online${mockCatalog.remotes.length === 0 ? "" : `-${mockCatalog.remotes.length + 1}`}`;
      const existing = mockCatalog.remotes.find((r) => r.profile === profileName);
      const saved: RemoteProfileView = {
        profile: profileName,
        base_url: input.base_url,
        host,
        model: input.model,
        dimensions: input.dimensions,
        min_similarity: input.min_similarity,
        spec_id: `spec-${profileName}-${Date.now()}`,
        key: input.api_key ? "ready" : existing ? existing.key : "none",
        in_use: false,
        consented: false,
      };
      mockCatalog = {
        ...mockCatalog,
        remotes: existing
          ? mockCatalog.remotes.map((r) => (r.profile === profileName ? saved : r))
          : [...mockCatalog.remotes, saved],
      };
      return { ...saved };
    },

    async grantRemoteConsent(input) {
      const target = mockCatalog.remotes.find((r) => r.profile === input.profile);
      if (!target) {
        throw makeMockError("daemon_error", "设置在别处发生了变化。", "settings_changed");
      }
      if (input.typed_host.trim() !== target.host) {
        throw makeMockError("invalid_request", "输入的主机名与目标主机不完全一致。", "host_mismatch");
      }
      const nextRev = mockCatalog.consent_revision + 1;
      const summary = {
        spec_id: target.spec_id,
        endpoint: target.base_url,
        model: target.model,
        allowed_project_count: input.project_ids.length,
        include_events: input.include_events,
        revision: nextRev,
        granted_at: Date.now(),
        matched_profile: target.profile,
      };
      mockCatalog = {
        ...mockCatalog,
        consent: summary,
        consent_revision: nextRev,
        remotes: mockCatalog.remotes.map((r) => ({
          ...r,
          consented: r.spec_id === target.spec_id,
        })),
      };
      return summary;
    },

    async useRemoteProvider(input) {
      const target = mockCatalog.remotes.find((r) => r.profile === input.profile);
      if (!target || !target.consented) {
        throw makeMockError("invalid_request", "尚未同意向该在线供应商外发内容。", "consent_required");
      }
      if (input.expected_consent_revision !== mockCatalog.consent_revision) {
        throw makeMockError("daemon_error", "设置在别处发生了变化。", "settings_changed");
      }
      if (target.in_use && mockEmbeddingStatus.remote?.spec_id === target.spec_id) {
        return { daemon: "unchanged" };
      }
      mockCatalog = {
        ...mockCatalog,
        config: {
          state: "remote",
          reason: null,
          reason_message: null,
          active_profile: target.profile,
          active_model: target.model,
        },
        models: mockCatalog.models.map((m) => ({ ...m, in_use: false })),
        remotes: mockCatalog.remotes.map((r) => ({ ...r, in_use: r.profile === target.profile })),
      };
      mockEmbeddingStatus = {
        ...mockEmbeddingStatus,
        state: { state: "computing" },
        model: target.model,
        dimensions: target.dimensions,
        remote: {
          spec_id: target.spec_id,
          host: target.host,
          consented: true,
          allowed_projects: mockCatalog.consent?.allowed_project_count ?? 1,
          include_events: mockCatalog.consent?.include_events ?? false,
          withheld_unapproved: 2,
          withheld_secret: 1,
          requests_sent: 0,
          chars_sent: 0,
        },
      };
      return { daemon: "reloaded" };
    },

    async revokeRemoteConsent() {
      const nextRev = mockCatalog.consent_revision + 1;
      const wasRemote = mockCatalog.config.state === "remote";
      mockCatalog = {
        ...mockCatalog,
        consent: null,
        consent_revision: nextRev,
        config: wasRemote
          ? {
              state: "off",
              reason: null,
              reason_message: null,
              active_profile: null,
              active_model: null,
            }
          : mockCatalog.config,
        remotes: mockCatalog.remotes.map((r) => ({
          ...r,
          consented: false,
          in_use: false,
        })),
      };
      if (wasRemote) {
        mockEmbeddingStatus = {
          ...mockEmbeddingStatus,
          state: { state: "off" },
          model: null,
          dimensions: null,
          remote: null,
        };
      }
      return {
        revoked: true,
        revision: nextRev,
        turned_off: wasRemote,
        daemon: wasRemote ? "reloaded" : null,
        off_error: null,
      };
    },

    async maintenanceOverview() {
      if (scenario === "d4-settings-maintenance-outdated") {
        throw makeMockError("route_not_found", "当前守护进程缺少维护概况接口。", "not_found");
      }
      if (scenario === "d4-backup-unknown-loading") {
        return await new Promise<never>(() => {});
      }
      if (scenario === "d4-backup-unknown-failed") {
        throw makeMockError("daemon_error", "无法读取备份目录（权限不足）", "permission_denied");
      }
      return {
        ...mockMaintenanceOverview,
        backups: mockMaintenanceOverview.backups
          ? mockMaintenanceOverview.backups.map((b) => ({ ...b }))
          : null,
        quarantine: mockMaintenanceOverview.quarantine
          ? [...mockMaintenanceOverview.quarantine]
          : null,
      };
    },

    async maintenanceActivity() {
      return { purge: false, backup: false, scan: false };
    },

    async purgePlan(input) {
      ensureReadable();
      return createMockPurgePlan(input, scenario);
    },

    async purge(input) {
      ensureReadable();
      if (input.confirm_word.trim() !== "delete") {
        throw makeMockError(
          "invalid_request",
          "确认词不匹配，请输入完整的 delete。",
          "confirm_word_mismatch",
        );
      }
      if (scenario === "d4-result-unknown") {
        throw makeMockError(
          "outcome_unknown",
          "改动请求已发出，但未收到完整回复，操作结果未知。",
        );
      }
      return createMockPurgeResult(scenario);
    },

    async undoSessionPlan(input) {
      ensureReadable();
      return createMockUndoSessionPlan(input.provider, input.native_session_id);
    },

    async undoSession(input) {
      ensureVerifiedForMutation();
      return {
        outcome: "undone",
        detail: {
          provider: input.provider,
          native_session_id: input.native_session_id,
          revoked_count: 1,
          archived_count: 1,
          dismissed_count: 1,
          compensated_count: 1,
          restored_count: 1,
          needs_approval_count: 1,
          results: [],
          skipped_count: 3,
        },
      };
    },

    async createBackup() {
      ensureVerifiedForMutation();
      if (scenario === "d4-settings-maintenance-error") {
        return { outcome: "source_corrupt" };
      }
      const created = {
        file_name: "siltbed-20261229-180000.db",
        timestamp_ms: Date.now(),
        size_bytes: 21_760_000,
      };
      if (mockMaintenanceOverview.backups !== null) {
        mockMaintenanceOverview = {
          ...mockMaintenanceOverview,
          backups: [created, ...mockMaintenanceOverview.backups],
          backups_total: (mockMaintenanceOverview.backups_total ?? 0) + 1,
        };
      }
      return { outcome: "created", detail: created };
    },

    async triggerScan() {
      if (scenario === "d4-result-cleanup-retried") {
        mockCleanupPending = false;
        mockMaintenanceOverview = {
          ...mockMaintenanceOverview,
          cleanup_pending_since: null,
          quarantine: ["quarantine-20261220-legacy"],
        };
      }
      return createMockScanResult(scenario);
    },

    async batchDismiss(input) {
      ensureVerifiedForMutation();
      const dismissedSet = new Set(input.items.map((it) => it.memory_id));
      pendingItems = pendingItems.filter((it) => !dismissedSet.has(it.memory_id));
      return {
        results: input.items.map((item) => ({
          memory_id: item.memory_id,
          result: { status: "dismissed", version_id: item.version_id },
        })),
        stopped_on_unknown: false,
      };
    },

    async reflectStatus() {
      if (scenario === "reflect-outdated") {
        throw makeMockError(
          "route_not_found",
          "当前守护进程缺少后台整理接口，请运行 silt setup 更新。",
          "not_found",
        );
      }
      return {
        ...mockReflectStatus,
        consent: mockReflectStatus.consent
          ? {
              ...mockReflectStatus.consent,
              sources: mockReflectStatus.consent.sources.map((s) => ({ ...s })),
              allowed_project_ids: [...mockReflectStatus.consent.allowed_project_ids],
            }
          : null,
        sources: mockReflectStatus.sources.map((s) => ({ ...s })),
      };
    },

    async reflectEngines() {
      if (scenario === "reflect-outdated") {
        throw makeMockError(
          "route_not_found",
          "当前安装的 silt 版本较旧，不支持后台整理。",
          "silt_outdated",
        );
      }
      return {
        config: {
          ...mockReflectEngines.config,
          sources: { ...mockReflectEngines.config.sources },
        },
        agents: mockReflectEngines.agents.map((a) => ({
          ...a,
          configured: a.configured ? { ...a.configured } : null,
        })),
        apis: mockReflectEngines.apis.map((a) => ({ ...a })),
        invalid_engines: mockReflectEngines.invalid_engines.map((i) => ({ ...i })),
      };
    },

    async reflectTestStatus() {
      if (mockReflectTestRunning) {
        return { state: "running", engine_name: mockReflectTestRunning };
      }
      return { state: "idle" };
    },

    async reflectConsentPreview(input) {
      ensureReadable();
      return buildMockReflectConsentPreview(
        mockReflectEngines,
        mockEmbeddingProjects,
        input.project_ids,
        input.include_backlog,
        mockReflectStatus.consent_revision,
        input.sources,
      );
    },

    async assignReflectSource(input) {
      ensureVerifiedForMutation();
      mockReflectEngines = {
        ...mockReflectEngines,
        config: {
          ...mockReflectEngines.config,
          state: "enabled",
          sources: {
            ...mockReflectEngines.config.sources,
            [input.source]: input.engine_name,
          },
        },
      };
      if (mockReflectStatus.consent) {
        mockReflectStatus = {
          ...mockReflectStatus,
          state: { state: "consent_mismatch" },
        };
      } else {
        const anyAssigned = Object.values(mockReflectEngines.config.sources).some(
          (v) => v !== null,
        );
        mockReflectStatus = {
          ...mockReflectStatus,
          state: anyAssigned ? { state: "awaiting_consent" } : { state: "off" },
        };
      }
      return { daemon: "reloaded" };
    },

    async setReflectAgent(input) {
      ensureVerifiedForMutation();
      const existing = mockReflectEngines.agents.find((a) => a.kind === input.kind);
      const program =
        existing?.configured?.program ??
        existing?.detected ??
        `/opt/homebrew/bin/${input.kind === "claude-code" ? "claude" : "codex"}`;
      const updatedAgent = {
        name: existing?.configured?.name ?? input.kind,
        program,
        model: input.model,
        engine_id: `eid-${input.kind}-${input.model ?? "default"}-${Date.now()}`,
        executable: true,
      };
      mockReflectEngines = {
        ...mockReflectEngines,
        agents: mockReflectEngines.agents.map((a) =>
          a.kind === input.kind ? { ...a, configured: updatedAgent } : a,
        ),
      };
      return {
        agent: updatedAgent,
        daemon: "reloaded",
      };
    },

    async saveReflectApi(input) {
      ensureVerifiedForMutation();
      // Never store or log `input.api_key` in mock state (§11.5, §18.3).
      let parsed: URL;
      try {
        parsed = new URL(input.base_url);
      } catch {
        throw makeMockError("invalid_request", "接口地址格式无效。", "invalid_base_url");
      }
      const loopback =
        parsed.hostname === "localhost" ||
        parsed.hostname === "127.0.0.1" ||
        parsed.hostname === "::1" ||
        parsed.hostname === "[::1]";
      if (parsed.protocol !== "https:" && !loopback) {
        throw makeMockError("invalid_request", "非本机回环地址必须使用 https://。", "insecure_base_url");
      }
      const apiName =
        input.name ??
        (mockReflectEngines.apis.length === 0
          ? "api"
          : `api-${mockReflectEngines.apis.length + 1}`);
      const prev = mockReflectEngines.apis.find((a) => a.name === apiName);
      const saved = {
        name: apiName,
        base_url: input.base_url,
        host: parsed.hostname,
        loopback,
        model: input.model,
        json_schema: input.json_schema,
        key: input.api_key ? ("ready" as const) : prev ? prev.key : ("none" as const),
        engine_id: `eid-${apiName}-${Date.now()}`,
      };
      mockReflectEngines = {
        ...mockReflectEngines,
        apis: prev
          ? mockReflectEngines.apis.map((a) => (a.name === apiName ? saved : a))
          : [...mockReflectEngines.apis, saved],
      };
      return {
        api: saved,
        daemon: "reloaded",
      };
    },

    async testReflectEngine(input) {
      ensureVerifiedForMutation();
      mockReflectTestRunning = input.engine_name;
      try {
        return {
          engine_name: input.engine_name,
          engine_id: input.expected_engine_id,
          elapsed_ms: 840,
          proposals: 1,
          dropped: 0,
        };
      } finally {
        mockReflectTestRunning = null;
      }
    },

    async cancelReflectTest() {
      mockReflectTestRunning = null;
      return { state: "idle" };
    },

    async grantReflectConsent(input) {
      ensureVerifiedForMutation();
      const nextRev = mockReflectStatus.consent_revision + 1;
      const preview = buildMockReflectConsentPreview(
        mockReflectEngines,
        mockEmbeddingProjects,
        input.project_ids,
        input.include_backlog,
        nextRev,
        input.sources.map((s) => s.provider),
      );
      const consent = {
        revision: nextRev,
        granted_at: Date.now(),
        include_backlog: input.include_backlog,
        sources: preview.sources,
        allowed_project_ids: [...input.project_ids],
        allowed_project_count: preview.projects.length,
      };
      mockReflectStatus = {
        ...mockReflectStatus,
        state: { state: "idle" },
        consent,
        consent_revision: nextRev,
        sources: preview.sources.map((s) => ({
          provider: s.provider,
          engine_name: mockReflectEngines.config.sources[s.provider] ?? s.destination,
          engine_id: s.engine_id,
          engine_kind: s.engine_kind,
          destination: s.destination,
          model: s.model,
          additional_party: preview.additional_party_sources.includes(s.provider),
          consented: true,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        })),
      };
      return consent;
    },

    async revokeReflectConsent() {
      const nextRev = mockReflectStatus.consent_revision + 1;
      mockReflectStatus = {
        ...mockReflectStatus,
        state:
          mockReflectStatus.sources.length > 0 ? { state: "awaiting_consent" } : { state: "off" },
        consent: null,
        consent_revision: nextRev,
        sources: mockReflectStatus.sources.map((s) => ({
          ...s,
          consented: false,
          consent_mismatch: false,
        })),
      };
      return { revision: nextRev };
    },

    async runReflectNow() {
      ensureVerifiedForMutation();
      const accepted = mockReflectStatus.consent !== null;
      if (accepted) {
        mockReflectStatus = {
          ...mockReflectStatus,
          state: { state: "running" },
        };
      }
      return {
        accepted,
        status: {
          ...mockReflectStatus,
          consent: mockReflectStatus.consent ? { ...mockReflectStatus.consent } : null,
          sources: mockReflectStatus.sources.map((s) => ({ ...s })),
        },
      };
    },

    async getThemePreference() {
      return theme;
    },

    async setThemePreference(next) {
      theme = next;
      return theme;
    },
  };
}

export const desktopTransport: DesktopTransport = createMockTransport();
