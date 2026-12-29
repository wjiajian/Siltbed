import { toReadError } from "../utils/error";
import type { DesktopTransport } from "./types";

export interface PresenceGuardedTransportHandle {
  transport: DesktopTransport;
  setOnPresenceRequired(handler: (() => void) | null): void;
}

/**
 * Single central boundary for `presence_required` across EVERY transport method (Blocking #4a).
 * Wraps a `DesktopTransport` so any rejected call whose error normalizes to `presence_required`
 * immediately invokes the registered handler BEFORE any caller's stale-request guard or inner
 * `catch` block can discard or swallow it.
 */
export function createPresenceGuardedTransport(
  transport: DesktopTransport,
): PresenceGuardedTransportHandle {
  let onPresenceRequired: (() => void) | null = null;

  const guard = <Args extends unknown[], R>(
    fn: (...args: Args) => Promise<R>,
  ): ((...args: Args) => Promise<R>) => {
    return async (...args: Args): Promise<R> => {
      try {
        return await fn(...args);
      } catch (rawErr) {
        if (toReadError(rawErr).kind === "presence_required") {
          onPresenceRequired?.();
        }
        throw rawErr;
      }
    };
  };

  return {
    setOnPresenceRequired(handler) {
      onPresenceRequired = handler;
    },
    transport: {
      connectionStatus: guard((...args) => transport.connectionStatus(...args)),
      presenceStatus: guard((...args) => transport.presenceStatus(...args)),
      endVerification: guard((...args) => transport.endVerification(...args)),
      verifyPresence: guard((...args) => transport.verifyPresence(...args)),
      accessPolicy: guard((...args) => transport.accessPolicy(...args)),
      daemonStatus: guard((...args) => transport.daemonStatus(...args)),
      listPendingReviews: guard((...args) => transport.listPendingReviews(...args)),
      listMemories: guard((...args) => transport.listMemories(...args)),
      memoryDetail: guard((...args) => transport.memoryDetail(...args)),
      eventContext: guard((...args) => transport.eventContext(...args)),
      listSessions: guard((...args) => transport.listSessions(...args)),
      sessionEvents: guard((...args) => transport.sessionEvents(...args)),
      sessionMemories: guard((...args) => transport.sessionMemories(...args)),
      search: guard((...args) => transport.search(...args)),
      approve: guard((...args) => transport.approve(...args)),
      batchApprove: guard((...args) => transport.batchApprove(...args)),
      editAndApprove: guard((...args) => transport.editAndApprove(...args)),
      dismiss: guard((...args) => transport.dismiss(...args)),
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
      embeddingProjects: guard((...args) => transport.embeddingProjects(...args)),
      embeddingConsentPreview: guard((...args) => transport.embeddingConsentPreview(...args)),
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
      getThemePreference: guard((...args) => transport.getThemePreference(...args)),
      setThemePreference: guard((...args) => transport.setThemePreference(...args)),
    },
  };
}
