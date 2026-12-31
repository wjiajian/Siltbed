import { toReadError } from "../utils/error";
import type { DesktopTransport } from "./types";

export interface PresenceGuardedTransportHandle {
  transport: DesktopTransport;
  setOnPresenceRequired(handler: (() => void) | null): void;
  setContentVersionGetter(getter: (() => number) | null): void;
}

const NEVER_SETTLE = new Promise<never>(() => {});

/**
 * Single central boundary for `presence_required` across EVERY transport method (Blocking #4a),
 * plus unified post-purge `contentVersion` invalidation for content reads (§20.3).
 *
 * - Any rejected call whose error normalizes to `presence_required` immediately invokes the
 *   registered handler BEFORE any caller's stale-request guard or inner `catch` block can discard
 *   or swallow it.
 * - Any content read started before `contentVersion` incremented (i.e. before a purge settled)
 *   never delivers its late response/error to the superseded page instance.
 */
export function createPresenceGuardedTransport(
  transport: DesktopTransport,
): PresenceGuardedTransportHandle {
  let onPresenceRequired: (() => void) | null = null;
  let getContentVersion: (() => number) | null = null;

  const guard = <Args extends unknown[], R>(
    fn: (...args: Args) => Promise<R>,
    opts: { contentRead?: boolean } = {},
  ): ((...args: Args) => Promise<R>) => {
    return async (...args: Args): Promise<R> => {
      const versionAtStart = opts.contentRead ? (getContentVersion?.() ?? 0) : 0;
      try {
        const res = await fn(...args);
        if (opts.contentRead && getContentVersion && getContentVersion() !== versionAtStart) {
          return await NEVER_SETTLE;
        }
        return res;
      } catch (rawErr) {
        if (toReadError(rawErr).kind === "presence_required") {
          onPresenceRequired?.();
        }
        if (opts.contentRead && getContentVersion && getContentVersion() !== versionAtStart) {
          return await NEVER_SETTLE;
        }
        throw rawErr;
      }
    };
  };

  return {
    setOnPresenceRequired(handler) {
      onPresenceRequired = handler;
    },
    setContentVersionGetter(getter) {
      getContentVersion = getter;
    },
    transport: {
      connectionStatus: guard((...args) => transport.connectionStatus(...args)),
      presenceStatus: guard((...args) => transport.presenceStatus(...args)),
      endVerification: guard((...args) => transport.endVerification(...args)),
      verifyPresence: guard((...args) => transport.verifyPresence(...args)),
      accessPolicy: guard((...args) => transport.accessPolicy(...args)),
      daemonStatus: guard((...args) => transport.daemonStatus(...args)),
      listPendingReviews: guard((...args) => transport.listPendingReviews(...args), {
        contentRead: true,
      }),
      listMemories: guard((...args) => transport.listMemories(...args), { contentRead: true }),
      memoryDetail: guard((...args) => transport.memoryDetail(...args), { contentRead: true }),
      eventContext: guard((...args) => transport.eventContext(...args), { contentRead: true }),
      listSessions: guard((...args) => transport.listSessions(...args), { contentRead: true }),
      sessionEvents: guard((...args) => transport.sessionEvents(...args), { contentRead: true }),
      sessionMemories: guard((...args) => transport.sessionMemories(...args), {
        contentRead: true,
      }),
      search: guard((...args) => transport.search(...args), { contentRead: true }),
      approve: guard((...args) => transport.approve(...args)),
      batchApprove: guard((...args) => transport.batchApprove(...args)),
      editAndApprove: guard((...args) => transport.editAndApprove(...args)),
      dismiss: guard((...args) => transport.dismiss(...args)),
      batchDismiss: guard((...args) => transport.batchDismiss(...args)),
      dismissSession: guard((...args) => transport.dismissSession(...args)),
      archive: guard((...args) => transport.archive(...args)),
      dismissArchive: guard((...args) => transport.dismissArchive(...args)),
      revoke: guard((...args) => transport.revoke(...args)),
      restore: guard((...args) => transport.restore(...args)),
      pin: guard((...args) => transport.pin(...args)),
      unpin: guard((...args) => transport.unpin(...args)),
      sources: guard((...args) => transport.sources(...args)),
      embeddingStatus: guard((...args) => transport.embeddingStatus(...args)),
      embeddingCatalog: guard((...args) => transport.embeddingCatalog(...args)),
      embeddingConsentSummary: guard((...args) => transport.embeddingConsentSummary(...args)),
      downloadStatus: guard((...args) => transport.downloadStatus(...args)),
      embeddingProjects: guard((...args) => transport.embeddingProjects(...args), {
        contentRead: true,
      }),
      embeddingConsentPreview: guard((...args) => transport.embeddingConsentPreview(...args), {
        contentRead: true,
      }),
      setAccessPolicy: guard((...args) => transport.setAccessPolicy(...args)),
      setSourceEnabled: guard((...args) => transport.setSourceEnabled(...args)),
      pickAndSetSourceDir: guard((...args) => transport.pickAndSetSourceDir(...args)),
      resetSourceDir: guard((...args) => transport.resetSourceDir(...args)),
      startModelDownload: guard((...args) => transport.startModelDownload(...args)),
      pauseModelDownload: guard((...args) => transport.pauseModelDownload(...args)),
      useBuiltinModel: guard((...args) => transport.useBuiltinModel(...args)),
      disableEmbedding: guard((...args) => transport.disableEmbedding(...args)),
      saveRemoteProvider: guard((...args) => transport.saveRemoteProvider(...args)),
      grantRemoteConsent: guard((...args) => transport.grantRemoteConsent(...args)),
      useRemoteProvider: guard((...args) => transport.useRemoteProvider(...args)),
      revokeRemoteConsent: guard((...args) => transport.revokeRemoteConsent(...args)),
      maintenanceOverview: guard((...args) => transport.maintenanceOverview(...args)),
      maintenanceActivity: guard((...args) => transport.maintenanceActivity(...args)),
      purgePlan: guard((...args) => transport.purgePlan(...args), { contentRead: true }),
      purge: guard((...args) => transport.purge(...args)),
      undoSessionPlan: guard((...args) => transport.undoSessionPlan(...args), {
        contentRead: true,
      }),
      undoSession: guard((...args) => transport.undoSession(...args)),
      createBackup: guard((...args) => transport.createBackup(...args)),
      triggerScan: guard((...args) => transport.triggerScan(...args)),
      reflectStatus: guard((...args) => transport.reflectStatus(...args)),
      reflectEngines: guard((...args) => transport.reflectEngines(...args)),
      reflectTestStatus: guard((...args) => transport.reflectTestStatus(...args)),
      reflectConsentPreview: guard((...args) => transport.reflectConsentPreview(...args), {
        contentRead: true,
      }),
      assignReflectSource: guard((...args) => transport.assignReflectSource(...args)),
      setReflectAgent: guard((...args) => transport.setReflectAgent(...args)),
      saveReflectApi: guard((...args) => transport.saveReflectApi(...args)),
      testReflectEngine: guard((...args) => transport.testReflectEngine(...args)),
      cancelReflectTest: guard((...args) => transport.cancelReflectTest(...args)),
      grantReflectConsent: guard((...args) => transport.grantReflectConsent(...args)),
      revokeReflectConsent: guard((...args) => transport.revokeReflectConsent(...args)),
      runReflectNow: guard((...args) => transport.runReflectNow(...args)),
      getThemePreference: guard((...args) => transport.getThemePreference(...args)),
      setThemePreference: guard((...args) => transport.setThemePreference(...args)),
    },
  };
}
