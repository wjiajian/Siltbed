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
      getThemePreference: guard((...args) => transport.getThemePreference(...args)),
      setThemePreference: guard((...args) => transport.setThemePreference(...args)),
    },
  };
}
