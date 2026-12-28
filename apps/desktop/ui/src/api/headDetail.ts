import type { MemoryDetailView } from "../bindings";
import type { DesktopTransport } from "./types";

/**
 * Read the newest version of a memory.
 *
 * Reading without a version returns the effective version, but the daemon only accepts edits based
 * on the head. When they differ, showing the effective version as "latest" would make every retry
 * conflict again.
 */
export async function fetchHeadDetail(
  transport: DesktopTransport,
  memoryId: string,
): Promise<MemoryDetailView | null> {
  const current = await transport.memoryDetail({ memory_id: memoryId, version_id: null });
  if (current.outcome !== "found") {
    return null;
  }
  const headId = current.detail.head_version_id;
  if (current.detail.version.version_id === headId) {
    return current.detail;
  }
  const head = await transport.memoryDetail({ memory_id: memoryId, version_id: headId });
  return head.outcome === "found" && head.detail.version.version_id === headId
    ? head.detail
    : null;
}
