import { diffArrays } from "diff";

/** Number of unchanged context lines kept before and after each change (§12.6). */
export const DIFF_CONTEXT_LINES = 3;

const MAX_LINE_EDIT_LENGTH = 1200;
const MAX_SUB_HUNK_EDIT_LENGTH = 250;
const MAX_PAIR_BLOCK_LINES = 64;
const MAX_PAIR_MATRIX_CELLS = 512;
const INLINE_CHAR_BUDGET = 16_000;
const MAX_SINGLE_PAIR_CHARS = 4_000;
const MAX_INLINE_EDIT_LENGTH = 500;
const MIN_PAIR_SIMILARITY = 0.4;

interface LineRecord {
  raw: string;
  text: string;
  eol: string;
}

export interface InlineDiffSegment {
  text: string;
  kind: "same" | "removed" | "added";
  /** True when `text` renders visible whitespace symbols (space/tab/newline). */
  whitespace?: boolean;
}

export interface DiffLine {
  kind: "same" | "removed" | "added";
  oldLineNo: number | null;
  newLineNo: number | null;
  /** Exact original line including trailing EOL, for lossless reconstruction. */
  raw: string;
  /** Line content without trailing EOL. */
  text: string;
  /** Exact trailing EOL ("\r\n", "\n", "\r", or ""). */
  eol: string;
  /** Word-level segments when paired with a similar line within budget. */
  segments?: InlineDiffSegment[];
  /** True when a paired change modifies only whitespace or line endings. */
  whitespaceOnly?: boolean;
  /** Explicit pairing identifier shared by word-paired removed/added lines (§15.3). */
  pairId?: number;
}

export type DiffBlock =
  | { kind: "lines"; id: string; lines: DiffLine[] }
  | { kind: "fold"; id: string; lines: DiffLine[] };

export interface LineDiffResult {
  hasChanges: boolean;
  removedCount: number;
  addedCount: number;
  blocks: DiffBlock[];
  /** True when inline word segmentation hit its budget and skipped some pairs. */
  inlineBudgetExceeded: boolean;
}

const WORD_SEGMENTER =
  typeof Intl !== "undefined" && typeof Intl.Segmenter === "function"
    ? new Intl.Segmenter("zh-CN", { granularity: "word" })
    : null;

const ONLY_WHITESPACE_RE = /^\s+$/u;

function splitLinesPreservingEol(input: string): LineRecord[] {
  if (input.length === 0) {
    return [];
  }
  const records: LineRecord[] = [];
  let start = 0;
  const len = input.length;

  for (let i = 0; i < len; i++) {
    const ch = input.charCodeAt(i);
    if (ch === 10 /* \n */) {
      records.push({
        raw: input.slice(start, i + 1),
        text: input.slice(start, i),
        eol: "\n",
      });
      start = i + 1;
    } else if (ch === 13 /* \r */) {
      if (i + 1 < len && input.charCodeAt(i + 1) === 10) {
        records.push({
          raw: input.slice(start, i + 2),
          text: input.slice(start, i),
          eol: "\r\n",
        });
        i += 1;
      } else {
        records.push({
          raw: input.slice(start, i + 1),
          text: input.slice(start, i),
          eol: "\r",
        });
      }
      start = i + 1;
    }
  }

  if (start < len) {
    const tail = input.slice(start);
    records.push({ raw: tail, text: tail, eol: "" });
  }

  return records;
}

function formatVisibleWhitespace(ws: string): string {
  let out = "";
  for (const ch of ws) {
    if (ch === " ") {
      out += "·";
    } else if (ch === "\t") {
      out += "⇥";
    } else {
      out += "␣";
    }
  }
  return out;
}

function formatVisibleEol(eol: string): string {
  if (eol === "\r\n") return "␍↵";
  if (eol === "\n") return "↵";
  if (eol === "\r") return "␍";
  return "";
}

function segmentWords(text: string): string[] {
  const tokens: string[] = [];
  if (WORD_SEGMENTER) {
    for (const seg of WORD_SEGMENTER.segment(text)) {
      if (ONLY_WHITESPACE_RE.test(seg.segment) && seg.segment.length > 1) {
        for (const ch of seg.segment) {
          tokens.push(ch);
        }
      } else {
        tokens.push(seg.segment);
      }
    }
    return tokens;
  }
  return Array.from(text);
}

/**
 * O(N log N) Patience LCS on lines that appear uniquely once in `oldSlice` and once in `newSlice`.
 */
function findUniqueLineAnchors(
  oldSlice: readonly LineRecord[],
  newSlice: readonly LineRecord[],
): Array<[number, number]> {
  const oldCounts = new Map<string, number>();
  const oldFirstIdx = new Map<string, number>();
  for (let i = 0; i < oldSlice.length; i++) {
    const key = oldSlice[i]!.raw;
    const prev = oldCounts.get(key) ?? 0;
    oldCounts.set(key, prev + 1);
    if (prev === 0) oldFirstIdx.set(key, i);
  }

  const newCounts = new Map<string, number>();
  const newFirstIdx = new Map<string, number>();
  for (let j = 0; j < newSlice.length; j++) {
    const key = newSlice[j]!.raw;
    const prev = newCounts.get(key) ?? 0;
    newCounts.set(key, prev + 1);
    if (prev === 0) newFirstIdx.set(key, j);
  }

  const pairs: Array<[number, number]> = [];
  for (let i = 0; i < oldSlice.length; i++) {
    const key = oldSlice[i]!.raw;
    if (oldCounts.get(key) === 1 && newCounts.get(key) === 1) {
      pairs.push([oldFirstIdx.get(key)!, newFirstIdx.get(key)!]);
    }
  }

  if (pairs.length === 0) {
    return [];
  }

  // Standard O(K log K) LIS by newIdx.
  const tailPairIdx: number[] = [];
  const prevPairIdx = new Int32Array(pairs.length).fill(-1);

  for (let k = 0; k < pairs.length; k++) {
    const target = pairs[k]![1];
    let lo = 0;
    let hi = tailPairIdx.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (pairs[tailPairIdx[mid]!]![1] < target) {
        lo = mid + 1;
      } else {
        hi = mid;
      }
    }
    if (lo > 0) {
      prevPairIdx[k] = tailPairIdx[lo - 1]!;
    }
    tailPairIdx[lo] = k;
  }

  const anchors: Array<[number, number]> = [];
  let cur = tailPairIdx.length > 0 ? tailPairIdx[tailPairIdx.length - 1]! : -1;
  while (cur >= 0) {
    anchors.push(pairs[cur]!);
    cur = prevPairIdx[cur]!;
  }
  anchors.reverse();
  return anchors;
}

interface RawOp {
  kind: "same" | "removed" | "added";
  record: LineRecord;
}

function emitSliceOps(
  oldSlice: readonly LineRecord[],
  newSlice: readonly LineRecord[],
  maxEditLength: number,
  allowPatience: boolean,
  out: RawOp[],
): void {
  // Trim identical prefix & suffix in O(N).
  let prefix = 0;
  const minLen = Math.min(oldSlice.length, newSlice.length);
  while (prefix < minLen && oldSlice[prefix]!.raw === newSlice[prefix]!.raw) {
    prefix += 1;
  }

  let suffix = 0;
  while (
    suffix < minLen - prefix &&
    oldSlice[oldSlice.length - 1 - suffix]!.raw === newSlice[newSlice.length - 1 - suffix]!.raw
  ) {
    suffix += 1;
  }

  for (let i = 0; i < prefix; i++) {
    out.push({ kind: "same", record: oldSlice[i]! });
  }

  const midOld = oldSlice.slice(prefix, oldSlice.length - suffix);
  const midNew = newSlice.slice(prefix, newSlice.length - suffix);

  if (midOld.length === 0) {
    for (const rec of midNew) {
      out.push({ kind: "added", record: rec });
    }
  } else if (midNew.length === 0) {
    for (const rec of midOld) {
      out.push({ kind: "removed", record: rec });
    }
  } else {
    const midOldRaw = midOld.map((r) => r.raw);
    const midNewRaw = midNew.map((r) => r.raw);
    const changes =
      maxEditLength > 0 ? diffArrays(midOldRaw, midNewRaw, { maxEditLength }) : undefined;

    if (changes) {
      let oi = 0;
      let ni = 0;
      for (const part of changes) {
        const count = part.value.length;
        if (part.removed) {
          for (let k = 0; k < count; k++) {
            out.push({ kind: "removed", record: midOld[oi++]! });
          }
        } else if (part.added) {
          for (let k = 0; k < count; k++) {
            out.push({ kind: "added", record: midNew[ni++]! });
          }
        } else {
          for (let k = 0; k < count; k++) {
            out.push({ kind: "same", record: midOld[oi++]! });
            ni += 1;
          }
        }
      }
    } else if (allowPatience) {
      const anchors = findUniqueLineAnchors(midOld, midNew);
      if (anchors.length > 0) {
        let prevOld = 0;
        let prevNew = 0;
        let subBudgetRemaining = MAX_LINE_EDIT_LENGTH;
        for (const [aOld, aNew] of anchors) {
          const gapOld = midOld.slice(prevOld, aOld);
          const gapNew = midNew.slice(prevNew, aNew);
          const gapCap = Math.min(MAX_SUB_HUNK_EDIT_LENGTH, subBudgetRemaining);
          if (gapOld.length + gapNew.length <= gapCap * 2) {
            emitSliceOps(gapOld, gapNew, gapCap, false, out);
            subBudgetRemaining = Math.max(0, subBudgetRemaining - Math.min(gapCap, gapOld.length + gapNew.length));
          } else {
            for (const rec of gapOld) out.push({ kind: "removed", record: rec });
            for (const rec of gapNew) out.push({ kind: "added", record: rec });
          }
          out.push({ kind: "same", record: midOld[aOld]! });
          prevOld = aOld + 1;
          prevNew = aNew + 1;
        }
        const tailOld = midOld.slice(prevOld);
        const tailNew = midNew.slice(prevNew);
        const tailCap = Math.min(MAX_SUB_HUNK_EDIT_LENGTH, subBudgetRemaining);
        if (tailOld.length + tailNew.length <= tailCap * 2) {
          emitSliceOps(tailOld, tailNew, tailCap, false, out);
        } else {
          for (const rec of tailOld) out.push({ kind: "removed", record: rec });
          for (const rec of tailNew) out.push({ kind: "added", record: rec });
        }
      } else {
        for (const rec of midOld) out.push({ kind: "removed", record: rec });
        for (const rec of midNew) out.push({ kind: "added", record: rec });
      }
    } else {
      for (const rec of midOld) out.push({ kind: "removed", record: rec });
      for (const rec of midNew) out.push({ kind: "added", record: rec });
    }
  }

  for (let i = oldSlice.length - suffix; i < oldSlice.length; i++) {
    out.push({ kind: "same", record: oldSlice[i]! });
  }
}

function bigramDiceSimilarity(a: string, b: string): number {
  if (a === b) return 1;
  if (a.length === 0 || b.length === 0) return 0;

  if (a.replace(/\s+/gu, "") === b.replace(/\s+/gu, "")) {
    return 0.99;
  }

  if (a.length < 2 || b.length < 2) {
    return a === b ? 1 : 0;
  }

  const counts = new Map<string, number>();
  const aBigrams = a.length - 1;
  const bBigrams = b.length - 1;

  for (let i = 0; i < aBigrams; i++) {
    const bg = a.slice(i, i + 2);
    counts.set(bg, (counts.get(bg) ?? 0) + 1);
  }

  let overlap = 0;
  for (let i = 0; i < bBigrams; i++) {
    const bg = b.slice(i, i + 2);
    const cur = counts.get(bg) ?? 0;
    if (cur > 0) {
      overlap += 1;
      counts.set(bg, cur - 1);
    }
  }

  return (2 * overlap) / (aBigrams + bBigrams);
}

/**
 * Finds the highest-similarity strictly-monotone pairing between removed and added lines.
 */
function pairSimilarLines(
  removed: readonly DiffLine[],
  added: readonly DiffLine[],
): Array<[number, number]> {
  const rLen = removed.length;
  const aLen = added.length;

  const scores: number[][] = Array.from({ length: rLen }, () => new Array<number>(aLen).fill(0));
  for (let i = 0; i < rLen; i++) {
    for (let j = 0; j < aLen; j++) {
      const sim = bigramDiceSimilarity(removed[i]!.text, added[j]!.text);
      scores[i]![j] = sim >= MIN_PAIR_SIMILARITY ? sim : 0;
    }
  }

  // DP: dp[i][j] = best total similarity matching removed[0..i) with added[0..j).
  const dp: number[][] = Array.from({ length: rLen + 1 }, () =>
    new Array<number>(aLen + 1).fill(0),
  );
  for (let i = 1; i <= rLen; i++) {
    for (let j = 1; j <= aLen; j++) {
      let best = Math.max(dp[i - 1]![j]!, dp[i]![j - 1]!);
      const sim = scores[i - 1]![j - 1]!;
      if (sim > 0) {
        best = Math.max(best, dp[i - 1]![j - 1]! + sim);
      }
      dp[i]![j] = best;
    }
  }

  const pairs: Array<[number, number]> = [];
  let i = rLen;
  let j = aLen;
  while (i > 0 && j > 0) {
    const sim = scores[i - 1]![j - 1]!;
    if (sim > 0 && Math.abs(dp[i]![j]! - (dp[i - 1]![j - 1]! + sim)) < 1e-9) {
      pairs.push([i - 1, j - 1]);
      i -= 1;
      j -= 1;
    } else if (dp[i - 1]![j]! >= dp[i]![j - 1]!) {
      i -= 1;
    } else {
      j -= 1;
    }
  }
  pairs.reverse();
  return pairs;
}

function pushMergedSegment(out: InlineDiffSegment[], seg: InlineDiffSegment): void {
  if (seg.text.length === 0) return;
  const last = out[out.length - 1];
  if (last && last.kind === seg.kind && Boolean(last.whitespace) === Boolean(seg.whitespace)) {
    last.text += seg.text;
  } else {
    out.push(seg);
  }
}

function computeInlinePairDiff(
  oldLine: DiffLine,
  newLine: DiffLine,
): {
  oldSegments: InlineDiffSegment[];
  newSegments: InlineDiffSegment[];
  whitespaceOnly: boolean;
} | null {
  const eolChanged = oldLine.eol !== newLine.eol;

  // Text identical, only line ending changed.
  if (oldLine.text === newLine.text) {
    const oldSegments: InlineDiffSegment[] = [];
    const newSegments: InlineDiffSegment[] = [];
    if (oldLine.text.length > 0) {
      oldSegments.push({ text: oldLine.text, kind: "same" });
      newSegments.push({ text: newLine.text, kind: "same" });
    }
    if (eolChanged) {
      if (oldLine.eol.length > 0) {
        oldSegments.push({
          text: formatVisibleEol(oldLine.eol),
          kind: "removed",
          whitespace: true,
        });
      }
      if (newLine.eol.length > 0) {
        newSegments.push({
          text: formatVisibleEol(newLine.eol),
          kind: "added",
          whitespace: true,
        });
      }
    }
    return { oldSegments, newSegments, whitespaceOnly: true };
  }

  const oldTokens = segmentWords(oldLine.text);
  const newTokens = segmentWords(newLine.text);
  const changes = diffArrays(oldTokens, newTokens, { maxEditLength: MAX_INLINE_EDIT_LENGTH });
  if (!changes) {
    return null;
  }

  let hasAnyChangedText = false;
  let allChangedAreWhitespace = true;
  let hasSameSegment = false;

  for (const part of changes) {
    const joined = part.value.join("");
    if (joined.length === 0) continue;
    if (part.removed || part.added) {
      hasAnyChangedText = true;
      if (!ONLY_WHITESPACE_RE.test(joined)) {
        allChangedAreWhitespace = false;
      }
    } else {
      hasSameSegment = true;
    }
  }

  const whitespaceOnly = (hasAnyChangedText && allChangedAreWhitespace) || (!hasAnyChangedText && eolChanged);

  if (!hasSameSegment && !whitespaceOnly) {
    return null;
  }

  const oldSegments: InlineDiffSegment[] = [];
  const newSegments: InlineDiffSegment[] = [];

  for (const part of changes) {
    const joined = part.value.join("");
    if (joined.length === 0) continue;
    if (part.removed) {
      if (whitespaceOnly) {
        pushMergedSegment(oldSegments, {
          text: formatVisibleWhitespace(joined),
          kind: "removed",
          whitespace: true,
        });
      } else {
        pushMergedSegment(oldSegments, { text: joined, kind: "removed" });
      }
    } else if (part.added) {
      if (whitespaceOnly) {
        pushMergedSegment(newSegments, {
          text: formatVisibleWhitespace(joined),
          kind: "added",
          whitespace: true,
        });
      } else {
        pushMergedSegment(newSegments, { text: joined, kind: "added" });
      }
    } else {
      pushMergedSegment(oldSegments, { text: joined, kind: "same" });
      pushMergedSegment(newSegments, { text: joined, kind: "same" });
    }
  }

  if (eolChanged) {
    if (oldLine.eol.length > 0) {
      pushMergedSegment(oldSegments, {
        text: formatVisibleEol(oldLine.eol),
        kind: "removed",
        whitespace: true,
      });
    }
    if (newLine.eol.length > 0) {
      pushMergedSegment(newSegments, {
        text: formatVisibleEol(newLine.eol),
        kind: "added",
        whitespace: true,
      });
    }
  }

  return { oldSegments, newSegments, whitespaceOnly };
}

function annotateInlineDiffs(lines: DiffLine[]): boolean {
  let remainingBudget = INLINE_CHAR_BUDGET;
  let budgetExceeded = false;
  let nextPairId = 1;

  let i = 0;
  while (i < lines.length) {
    if (lines[i]!.kind !== "removed") {
      i += 1;
      continue;
    }

    const remStart = i;
    while (i < lines.length && lines[i]!.kind === "removed") {
      i += 1;
    }
    const remEnd = i;

    const addStart = i;
    while (i < lines.length && lines[i]!.kind === "added") {
      i += 1;
    }
    const addEnd = i;

    const remLen = remEnd - remStart;
    const addLen = addEnd - addStart;
    if (remLen === 0 || addLen === 0) {
      continue;
    }

    if (
      remLen > MAX_PAIR_BLOCK_LINES ||
      addLen > MAX_PAIR_BLOCK_LINES ||
      remLen * addLen > MAX_PAIR_MATRIX_CELLS ||
      remainingBudget <= 0
    ) {
      budgetExceeded = true;
      continue;
    }

    const remSlice = lines.slice(remStart, remEnd);
    const addSlice = lines.slice(addStart, addEnd);
    const pairs = pairSimilarLines(remSlice, addSlice);

    for (const [rIdx, aIdx] of pairs) {
      const oldLine = remSlice[rIdx]!;
      const newLine = addSlice[aIdx]!;
      const cost = oldLine.text.length + newLine.text.length;
      if (cost > MAX_SINGLE_PAIR_CHARS || cost > remainingBudget) {
        budgetExceeded = true;
        continue;
      }
      remainingBudget -= cost;
      const inline = computeInlinePairDiff(oldLine, newLine);
      if (inline) {
        const pairId = nextPairId++;
        oldLine.segments = inline.oldSegments;
        oldLine.whitespaceOnly = inline.whitespaceOnly;
        oldLine.pairId = pairId;
        newLine.segments = inline.newSegments;
        newLine.whitespaceOnly = inline.whitespaceOnly;
        newLine.pairId = pairId;
      } else if (cost > 0) {
        budgetExceeded = true;
      }
    }
  }

  // B10: Also annotate unpaired (or budget-skipped) pure-whitespace added/removed lines so users
  // can tell spaces (`·`) from tabs (`⇥`) and visible blank EOLs (`↵`).
  for (const line of lines) {
    if (line.kind === "same" || line.segments !== undefined) {
      continue;
    }
    if (line.text.length > 0 && ONLY_WHITESPACE_RE.test(line.text)) {
      line.segments = [
        {
          text: formatVisibleWhitespace(line.text),
          kind: line.kind,
          whitespace: true,
        },
      ];
      line.whitespaceOnly = true;
    } else if (line.text.length === 0 && line.eol.length > 0) {
      line.segments = [
        {
          text: formatVisibleEol(line.eol),
          kind: line.kind,
          whitespace: true,
        },
      ];
      line.whitespaceOnly = true;
    }
  }

  return budgetExceeded;
}

function foldUnchangedContext(lines: readonly DiffLine[], contextLines: number): DiffBlock[] {
  const len = lines.length;
  if (len === 0) {
    return [];
  }

  const visible = new Uint8Array(len);
  for (let i = 0; i < len; i++) {
    if (lines[i]!.kind !== "same") {
      const lo = Math.max(0, i - contextLines);
      const hi = Math.min(len - 1, i + contextLines);
      for (let k = lo; k <= hi; k++) {
        visible[k] = 1;
      }
    }
  }

  const blocks: DiffBlock[] = [];
  let i = 0;
  let blockIdx = 0;
  while (i < len) {
    const isVis = visible[i] === 1;
    const start = i;
    while (i < len && (visible[i] === 1) === isVis) {
      i += 1;
    }
    const slice = lines.slice(start, i);
    if (isVis) {
      blocks.push({ kind: "lines", id: `lines-${blockIdx++}`, lines: slice });
    } else {
      blocks.push({ kind: "fold", id: `fold-${blockIdx++}`, lines: slice });
    }
  }

  return blocks;
}

/**
 * Computes a single-column git-style line diff with bounded-budget inline word diffs
 * (`Intl.Segmenter`), visible whitespace-only markers, and 3-line context folding (§12.6).
 */
export function computeLineDiff(
  oldText: string,
  newText: string,
  contextLines = DIFF_CONTEXT_LINES,
): LineDiffResult {
  if (oldText === newText) {
    const records = splitLinesPreservingEol(oldText);
    const sameLines: DiffLine[] = records.map((rec, idx) => ({
      kind: "same",
      oldLineNo: idx + 1,
      newLineNo: idx + 1,
      raw: rec.raw,
      text: rec.text,
      eol: rec.eol,
    }));
    return {
      hasChanges: false,
      removedCount: 0,
      addedCount: 0,
      blocks: sameLines.length > 0 ? [{ kind: "lines", id: "lines-0", lines: sameLines }] : [],
      inlineBudgetExceeded: false,
    };
  }

  const oldRecords = splitLinesPreservingEol(oldText);
  const newRecords = splitLinesPreservingEol(newText);

  const ops: RawOp[] = [];
  emitSliceOps(oldRecords, newRecords, MAX_LINE_EDIT_LENGTH, true, ops);

  let oldNo = 1;
  let newNo = 1;
  let removedCount = 0;
  let addedCount = 0;
  const lines: DiffLine[] = [];

  for (const op of ops) {
    if (op.kind === "same") {
      lines.push({
        kind: "same",
        oldLineNo: oldNo++,
        newLineNo: newNo++,
        raw: op.record.raw,
        text: op.record.text,
        eol: op.record.eol,
      });
    } else if (op.kind === "removed") {
      removedCount += 1;
      lines.push({
        kind: "removed",
        oldLineNo: oldNo++,
        newLineNo: null,
        raw: op.record.raw,
        text: op.record.text,
        eol: op.record.eol,
      });
    } else {
      addedCount += 1;
      lines.push({
        kind: "added",
        oldLineNo: null,
        newLineNo: newNo++,
        raw: op.record.raw,
        text: op.record.text,
        eol: op.record.eol,
      });
    }
  }

  const inlineBudgetExceeded = annotateInlineDiffs(lines);
  const blocks = foldUnchangedContext(lines, contextLines);

  return {
    hasChanges: removedCount > 0 || addedCount > 0,
    removedCount,
    addedCount,
    blocks,
    inlineBudgetExceeded,
  };
}

/**
 * Unfolds every block in `diff` and reconstructs exact `oldText` and `newText`.
 * Used to verify lossless line diffing and folding invariants (§12.6).
 */
export function reconstructFromDiff(diff: LineDiffResult): {
  oldText: string;
  newText: string;
} {
  const oldParts: string[] = [];
  const newParts: string[] = [];

  for (const block of diff.blocks) {
    for (const line of block.lines) {
      if (line.kind === "same") {
        oldParts.push(line.raw);
        newParts.push(line.raw);
      } else if (line.kind === "removed") {
        oldParts.push(line.raw);
      } else {
        newParts.push(line.raw);
      }
    }
  }

  return {
    oldText: oldParts.join(""),
    newText: newParts.join(""),
  };
}
