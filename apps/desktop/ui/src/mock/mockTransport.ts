import type { DesktopTransport, ThemePreference } from "../api/types";
import type {
  AppError,
  MemoryDetailView,
  MemoryListItemView,
  PendingReviewItemView,
  PresenceStatusView,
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
  createMockSessionBundles,
  findMockLongEventWindow,
  runMockSearch,
  sliceMockRawEvent,
} from "./mockSessions";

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
  const accessPolicy = createMockAccessPolicy(scenario);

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
      return accessPolicy;
    },

    async daemonStatus() {
      if (scenario === "reconnect-recovery" && reconnectPhase === "disconnected") {
        throw makeMockError("daemon_unavailable", "后台守护进程暂时断开连接。");
      }
      const st = createMockDaemonStatus(pendingItems.length, scenario);
      return { ...st, latest_seq: mockLatestSeq };
    },

    async listPendingReviews(input) {
      ensureReadable();
      const filtered = pendingItems.filter((item) => {
        if (input.scope && item.scope !== input.scope) return false;
        if (input.project_id && item.project_id !== input.project_id) return false;
        if (input.provider && item.head_provider !== input.provider) return false;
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
