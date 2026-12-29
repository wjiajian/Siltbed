import type { DiffBlock, DiffLine } from "./diff";

export interface SideBySideRow {
  left: DiffLine | null;
  right: DiffLine | null;
}

export type SideBySideBlock =
  | { kind: "rows"; id: string; rows: SideBySideRow[] }
  | { kind: "fold"; id: string; lines: DiffLine[] };

function emitGapRows(
  rem: readonly DiffLine[],
  remStart: number,
  remEnd: number,
  add: readonly DiffLine[],
  addStart: number,
  addEnd: number,
  out: SideBySideRow[],
): void {
  const count = Math.max(remEnd - remStart, addEnd - addStart);
  for (let k = 0; k < count; k++) {
    out.push({
      left: remStart + k < remEnd ? rem[remStart + k]! : null,
      right: addStart + k < addEnd ? add[addStart + k]! : null,
    });
  }
}

/**
 * Pure row aligner for side-by-side diff display (§15.3).
 *
 * Uses explicit `pairId` annotations produced by `computeLineDiff` (never re-guesses pairing
 * from text):
 * - `same` lines occupy both left and right on the same row.
 * - Word-paired `removed` and `added` lines (sharing `pairId`) sit on the same row.
 * - Unpaired `removed` and `added` lines between pairs are placed side-by-side in order,
 *   leaving the shorter side `null`.
 */
export function alignDiffLinesToSideBySideRows(lines: readonly DiffLine[]): SideBySideRow[] {
  const rows: SideBySideRow[] = [];
  let i = 0;

  while (i < lines.length) {
    const cur = lines[i]!;
    if (cur.kind === "same") {
      rows.push({ left: cur, right: cur });
      i += 1;
      continue;
    }

    if (cur.kind === "added") {
      rows.push({ left: null, right: cur });
      i += 1;
      continue;
    }

    // Collect contiguous `removed` block followed immediately by contiguous `added` block.
    const remStart = i;
    while (i < lines.length && lines[i]!.kind === "removed") {
      i += 1;
    }
    const rem = lines.slice(remStart, i);

    const addStart = i;
    while (i < lines.length && lines[i]!.kind === "added") {
      i += 1;
    }
    const add = lines.slice(addStart, i);

    if (add.length === 0) {
      for (const r of rem) {
        rows.push({ left: r, right: null });
      }
      continue;
    }

    const addIndexByPairId = new Map<number, number>();
    for (let j = 0; j < add.length; j++) {
      const pid = add[j]!.pairId;
      if (pid !== undefined && !addIndexByPairId.has(pid)) {
        addIndexByPairId.set(pid, j);
      }
    }

    const anchors: Array<[number, number]> = [];
    let lastAddIdx = -1;
    for (let rIdx = 0; rIdx < rem.length; rIdx++) {
      const pid = rem[rIdx]!.pairId;
      if (pid === undefined) continue;
      const aIdx = addIndexByPairId.get(pid);
      if (aIdx !== undefined && aIdx > lastAddIdx) {
        anchors.push([rIdx, aIdx]);
        lastAddIdx = aIdx;
      }
    }

    let rCursor = 0;
    let aCursor = 0;
    for (const [rAnchor, aAnchor] of anchors) {
      emitGapRows(rem, rCursor, rAnchor, add, aCursor, aAnchor, rows);
      rows.push({ left: rem[rAnchor]!, right: add[aAnchor]! });
      rCursor = rAnchor + 1;
      aCursor = aAnchor + 1;
    }
    emitGapRows(rem, rCursor, rem.length, add, aCursor, add.length, rows);
  }

  return rows;
}

export function buildSideBySideBlocks(blocks: readonly DiffBlock[]): SideBySideBlock[] {
  return blocks.map((block) =>
    block.kind === "fold"
      ? { kind: "fold", id: block.id, lines: block.lines }
      : { kind: "rows", id: block.id, rows: alignDiffLinesToSideBySideRows(block.lines) },
  );
}

/**
 * Unfolds every side-by-side block and concatenates left (`oldText`) and right (`newText`)
 * columns verbatim to verify lossless alignment invariants (§15.3).
 */
export function reconstructFromSideBySideBlocks(blocks: readonly SideBySideBlock[]): {
  oldText: string;
  newText: string;
} {
  const oldParts: string[] = [];
  const newParts: string[] = [];

  for (const block of blocks) {
    if (block.kind === "fold") {
      for (const line of block.lines) {
        oldParts.push(line.raw);
        newParts.push(line.raw);
      }
      continue;
    }
    for (const row of block.rows) {
      if (row.left !== null) {
        oldParts.push(row.left.raw);
      }
      if (row.right !== null) {
        newParts.push(row.right.raw);
      }
    }
  }

  return {
    oldText: oldParts.join(""),
    newText: newParts.join(""),
  };
}
