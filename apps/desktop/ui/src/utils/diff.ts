import { diffArrays } from "diff";

/** Maximum Unicode character count per side before disabling diff highlighting (§12.4). */
export const MAX_DIFF_CHARS = 4000;

export interface DiffSegment {
  text: string;
  kind: "same" | "removed" | "added";
}

export interface WordDiffResult {
  tooLong: boolean;
  oldSegments: DiffSegment[];
  newSegments: DiffSegment[];
}

function charCount(text: string): number {
  let count = 0;
  for (const _ of text) {
    count += 1;
  }
  return count;
}

function segmentWords(text: string): string[] {
  if (typeof Intl !== "undefined" && typeof Intl.Segmenter === "function") {
    const segmenter = new Intl.Segmenter("zh-CN", { granularity: "word" });
    const tokens: string[] = [];
    for (const seg of segmenter.segment(text)) {
      tokens.push(seg.segment);
    }
    return tokens;
  }
  return Array.from(text);
}

/**
 * Computes a word-segmented diff between `oldText` and `newText` using `Intl.Segmenter` (§12.4).
 * If either side exceeds 4000 characters, skips diff highlighting and returns `tooLong: true`.
 */
export function computeWordDiff(oldText: string, newText: string): WordDiffResult {
  if (charCount(oldText) > MAX_DIFF_CHARS || charCount(newText) > MAX_DIFF_CHARS) {
    return {
      tooLong: true,
      oldSegments: [{ text: oldText, kind: "same" }],
      newSegments: [{ text: newText, kind: "same" }],
    };
  }

  const oldTokens = segmentWords(oldText);
  const newTokens = segmentWords(newText);
  const changes = diffArrays(oldTokens, newTokens);

  const oldSegments: DiffSegment[] = [];
  const newSegments: DiffSegment[] = [];

  for (const part of changes) {
    const joined = part.value.join("");
    if (joined.length === 0) {
      continue;
    }
    if (part.removed) {
      oldSegments.push({ text: joined, kind: "removed" });
    } else if (part.added) {
      newSegments.push({ text: joined, kind: "added" });
    } else {
      oldSegments.push({ text: joined, kind: "same" });
      newSegments.push({ text: joined, kind: "same" });
    }
  }

  return {
    tooLong: false,
    oldSegments,
    newSegments,
  };
}
