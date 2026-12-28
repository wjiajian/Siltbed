import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { useEvidenceContexts } from "../hooks/useEvidenceContexts";
import { usePendingList } from "../hooks/usePendingList";
import { useSupersedeTarget } from "../hooks/useSupersedeTarget";
import { toMutationError, toReadError } from "../utils/error";
import {
  expectedStateFromMemoryDetail,
  expectedStateFromPending,
  expectedStatesEqual,
  isEffectiveActiveNow,
  memoryDetailSnapshotsEqual,
  pendingSnapshotsEqual,
} from "../utils/expectedState";
import {
  describeBatchItemStatus,
  handleApproveOutcome,
  handleEditAndApproveOutcome,
} from "../utils/outcomes";
import {
  pruneBatchSelection,
  resolveDisplayedVersion,
  synthesizePendingItemFromHeadDetail,
  type BatchSnapshot,
} from "../utils/pendingView";
import {
  createFakeTransport,
  makeEventWindow,
  makeMemoryDetail,
  makePendingItem,
} from "./testHelpers";

describe("expectedState, outcomes, error, and pendingView utilities", () => {
  it("compares full expected_state including pinned, archive proposal, supersede target versions, and evidence", () => {
    const a = makePendingItem({
      pinned_at: null,
      pending_archive_proposal: {
        review_id: "rev-1",
        version_id: "ver-1",
        reason: "old",
        recorded_at: 1000,
        hidden_chars: false,
      },
      pending_supersede: {
        memory_id: "t-1",
        head_version_id: "tv-1",
        effective_version_id: null,
        effective_basis: null,
        is_pinned: false,
        superseded_by: null,
      },
    });
    const bSame = structuredClone(a);
    expect(pendingSnapshotsEqual(a, bSame)).toBe(true);
    expect(expectedStatesEqual(expectedStateFromPending(a), expectedStateFromPending(bSame))).toBe(
      true,
    );

    // Changing pinned_at, archive_proposal_review_id, supersede target head_version_id, or evidence must fail equality!
    expect(pendingSnapshotsEqual(a, { ...bSame, pinned_at: 2000 })).toBe(false);
    expect(
      pendingSnapshotsEqual(a, {
        ...bSame,
        pending_archive_proposal: { ...bSame.pending_archive_proposal!, review_id: "rev-2" },
      }),
    ).toBe(false);
    expect(
      pendingSnapshotsEqual(a, {
        ...bSame,
        pending_supersede: { ...bSame.pending_supersede!, head_version_id: "tv-2" },
      }),
    ).toBe(false);
    expect(
      pendingSnapshotsEqual(a, {
        ...bSame,
        head_evidence: [{ ...bSame.head_evidence[0]!, source_state: "stale" }],
      }),
    ).toBe(false);

    const detA = makeMemoryDetail();
    const detB = structuredClone(detA);
    expect(memoryDetailSnapshotsEqual(detA, detB)).toBe(true);
    expect(memoryDetailSnapshotsEqual(detA, { ...detB, pinned_at: 123 })).toBe(false);
    expect(
      memoryDetailSnapshotsEqual(detA, {
        ...detB,
        pending_archive_proposal: {
          review_id: "r-new",
          version_id: "ver-eff-1",
          reason: null,
          recorded_at: 99,
          hidden_chars: false,
        },
      }),
    ).toBe(false);
    expect(
      memoryDetailSnapshotsEqual(detA, {
        ...detB,
        version: {
          ...detB.version,
          evidence: [{ ...detB.version.evidence[0]!, source_state: "stale" }],
        },
      }),
    ).toBe(false);
    expect(expectedStateFromMemoryDetail(detA).pinned).toBe(false);
  });

  it("evaluates isEffectiveActiveNow and suppresses '从下次对话起生效' when outside validity window", () => {
    const now = 1_000_000;
    expect(isEffectiveActiveNow(null, null, null, now)).toBe(true);
    expect(isEffectiveActiveNow(now + 1000, null, null, now)).toBe(false);
    expect(isEffectiveActiveNow(null, now, null, now)).toBe(false);
    expect(isEffectiveActiveNow(null, null, now - 1, now)).toBe(false);
    expect(isEffectiveActiveNow(now - 500, now + 500, now + 1000, now)).toBe(true);

    const approved = {
      outcome: "approved" as const,
      detail: {
        memory_id: "m1",
        version_id: "v1",
        superseded_memory_id: null,
        supersede_declined: false,
      },
    };
    expect(handleApproveOutcome(approved, "未来规则", { activeNow: false }).message).not.toContain(
      "从下次对话起生效",
    );
    expect(handleApproveOutcome(approved, "未来规则", { activeNow: false }).message).toContain(
      "当前不在有效期内",
    );
    expect(handleApproveOutcome(approved, "立即规则", { activeNow: true }).message).toContain(
      "从下次对话起生效",
    );

    const edited = {
      outcome: "edited" as const,
      detail: {
        state: {
          memory_id: "m1",
          version_id: "v2",
          is_head: true,
          head_state: "active" as const,
          is_effective: true,
          effective_version_id: "v2",
          effective_basis: "human_approved" as const,
        },
        supersede_applied: false,
      },
    };
    expect(
      handleEditAndApproveOutcome(edited, "已过期规则", { activeNow: false }).message,
    ).not.toContain("立即生效");
    expect(
      describeBatchItemStatus({ status: "approved", version_id: "v1" }).detail,
    ).not.toContain("下次对话");
  });

  it("separates toReadError (daemon_unavailable) from toMutationError (outcome_unknown)", () => {
    expect(toReadError(new Error("socket dropped")).kind).toBe("daemon_unavailable");
    expect(toMutationError(new Error("socket dropped")).kind).toBe("outcome_unknown");
    expect(
      toMutationError({ kind: "presence_cancelled", message: "cancelled", code: null }).kind,
    ).toBe("presence_cancelled");
  });

  it("prunes batch selection when version, hash, or expected_state changes, and clears stale supersede on synthesize", () => {
    const item = makePendingItem({ memory_id: "m1", head_version_id: "v1", head_title: "条目一" });
    const snap: BatchSnapshot = {
      memory_id: "m1",
      version_id: "v1",
      content_hash: item.head_content_hash,
      expected_state: expectedStateFromPending(item),
      title: "条目一",
    };
    const seen = new Set(["m1:v1"]);
    const selected = new Map([["m1", snap]]);

    // Unchanged -> retained.
    expect(pruneBatchSelection(selected, [item], seen).next.size).toBe(1);

    // State changed (e.g. pinned) with same version & hash -> pruned!
    const pinnedItem = { ...item, pinned_at: 9999 };
    const res = pruneBatchSelection(selected, [pinnedItem], seen);
    expect(res.next.size).toBe(0);
    expect(res.removedTitles).toEqual(["条目一"]);

    // Synthesizing from new head detail without pending_supersede drops stale target.
    const prevWithSup = makePendingItem({
      head_supersedes_memory_id: "T",
      pending_supersede: {
        memory_id: "T",
        head_version_id: "tv1",
        effective_version_id: null,
        effective_basis: null,
        is_pinned: false,
        superseded_by: null,
      },
    });
    const newHead = makeMemoryDetail({
      memory_id: prevWithSup.memory_id,
      head_version_id: "v2",
      head_state: "proposed",
      effective_version_id: null,
      pending_supersede: null,
      version: { ...makeMemoryDetail().version, version_id: "v2", title: "新提议" },
    });
    const rebuilt = synthesizePendingItemFromHeadDetail(prevWithSup, newHead);
    expect(rebuilt.pending_supersede).toBeNull();
    expect(rebuilt.head_supersedes_memory_id).toBeNull();
    expect(rebuilt.head_version_id).toBe("v2");
  });
});

describe("Extracted hooks unit tests (usePendingList, useEvidenceContexts, useSupersedeTarget)", () => {
  it("usePendingList recovers once on reconnectToken without looping infinitely on persistent failure", async () => {
    const tr = createFakeTransport();
    tr.listPendingReviews.mockRejectedValue({ kind: "daemon_unavailable", message: "down" });
    const submittingRef = { current: false };
    const onConnectionIssue = vi.fn();

    const { result, rerender } = renderHook(
      ({ reconnectToken }) =>
        usePendingList({
          transport: tr,
          projectFilter: "all",
          providerFilter: "all",
          refreshToken: 0,
          reconnectToken,
          submittingRef,
          hasDisplayedItem: () => false,
          onFetched: () => {},
          onPresenceRequired: () => {},
          onConnectionIssue,
          onToast: () => {},
        }),
      { initialProps: { reconnectToken: 0 } },
    );

    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.pageError?.kind).toBe("daemon_unavailable");
    expect(tr.listPendingReviews).toHaveBeenCalledTimes(1);

    // First reconnectToken retries once.
    rerender({ reconnectToken: 1 });
    await waitFor(() => expect(tr.listPendingReviews).toHaveBeenCalledTimes(2));

    // Second reconnectToken without a user refresh/success does not infinite-loop.
    rerender({ reconnectToken: 2 });
    await act(async () => {
      await Promise.resolve();
    });
    expect(tr.listPendingReviews).toHaveBeenCalledTimes(2);
  });

  it("useEvidenceContexts reports explicit message when version anchor cannot be located", async () => {
    const item = makePendingItem({
      head_evidence: [
        {
          ord: 0,
          quote: "找不到的原话",
          event_id: null,
          source_state: "unmatched",
          span: null,
          denial_reasons: [],
          gate_version: 1,
          checked_at: 1000,
          hidden_chars: false,
        },
      ],
    });
    const dv = resolveDisplayedVersion(item);
    const tr = createFakeTransport({
      memoryDetail: async () => ({
        outcome: "found",
        detail: makeMemoryDetail({ anchor: null }),
      }),
    });

    const { result } = renderHook(() =>
      useEvidenceContexts({
        transport: tr,
        displayedItem: item,
        displayedVersion: dv,
        selectionEpoch: 1,
        onPresenceRequired: () => {},
        onConnectionIssue: () => {},
        onMemoryChanged: () => {},
      }),
    );

    await waitFor(() => expect(result.current.evidenceContexts[0]?.loading).toBe(false));
    expect(result.current.evidenceContexts[0]?.window).toBeNull();
    expect(result.current.evidenceContexts[0]?.message).toContain("无法定位这一版提交前的对话");
  });

  it("useSupersedeTarget clears previous target immediately on switch and supports retry after error", async () => {
    let failFirst = true;
    const tr = createFakeTransport({
      memoryDetail: async ({ memory_id, version_id }) => {
        if (memory_id === "t2" && failFirst) {
          failFirst = false;
          throw { kind: "daemon_error", message: "boom", code: "internal" };
        }
        return {
          outcome: "found",
          detail: makeMemoryDetail({
            memory_id,
            head_version_id: version_id ?? "v1",
            effective_version_id: version_id ?? "v1",
            version: {
              ...makeMemoryDetail().version,
              version_id: version_id ?? "v1",
              title: `Title-${memory_id}`,
            },
          }),
        };
      },
    });

    const target1 = {
      memory_id: "t1",
      head_version_id: "tv1",
      effective_version_id: "tv1",
      effective_basis: "human_approved" as const,
      is_pinned: false,
      superseded_by: null,
    };
    const target2 = {
      memory_id: "t2",
      head_version_id: "tv2",
      effective_version_id: "tv2",
      effective_basis: "human_approved" as const,
      is_pinned: false,
      superseded_by: null,
    };

    const { result, rerender } = renderHook(
      ({ target, epoch }) =>
        useSupersedeTarget({
          transport: tr,
          target,
          selectionEpoch: epoch,
          onPresenceRequired: () => {},
          onConnectionIssue: () => {},
        }),
      { initialProps: { target: target1, epoch: 1 } },
    );

    await waitFor(() => expect(result.current.verifiedSupersedeDetail?.memory_id).toBe("t1"));

    // Switch to target2 (first fetch fails) -> previous t1 detail is immediately cleared.
    rerender({ target: target2, epoch: 2 });
    await waitFor(() => expect(result.current.supersedeState.status).toBe("error"));
    expect(result.current.verifiedSupersedeDetail).toBeNull();
    expect(result.current.supersedeApplyDisabledReason).toContain("未读到目标记忆内容");

    // Retry succeeds and loads t2.
    act(() => result.current.retrySupersedeTarget());
    await waitFor(() => expect(result.current.verifiedSupersedeDetail?.memory_id).toBe("t2"));
    expect(result.current.supersedeApplyDisabledReason).toBeNull();
  });

  it("useEvidenceContexts keeps matched event window when quote is present in first chunk", async () => {
    const item = makePendingItem();
    const dv = resolveDisplayedVersion(item);
    const tr = createFakeTransport({
      eventContext: async () => ({ outcome: "found", detail: makeEventWindow() }),
    });
    const { result } = renderHook(() =>
      useEvidenceContexts({
        transport: tr,
        displayedItem: item,
        displayedVersion: dv,
        selectionEpoch: 1,
        onPresenceRequired: () => {},
        onConnectionIssue: () => {},
        onMemoryChanged: () => {},
      }),
    );
    await waitFor(() => expect(result.current.evidenceContexts[0]?.loading).toBe(false));
    expect(result.current.evidenceContexts[0]?.window?.event.event_id).toBe("evt-1");
    expect(tr.eventContext).toHaveBeenCalledTimes(1);
  });
});
