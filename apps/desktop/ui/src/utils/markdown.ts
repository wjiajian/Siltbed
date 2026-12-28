import MarkdownIt, {
  type MarkdownIt as MarkdownItInstance,
  type Token,
} from "markdown-it";
import markdownItCjkFriendly from "markdown-it-cjk-friendly";

/** Maximum allowed block or inline nesting depth before falling back to raw text. */
export const MAX_MARKDOWN_NESTING_DEPTH = 20;

export type TableCellAlign = "left" | "center" | "right" | null;

export type MdInlineNode =
  | { type: "text"; text: string }
  | { type: "code_inline"; code: string }
  | { type: "break" }
  | { type: "strong"; children: MdInlineNode[] }
  | { type: "em"; children: MdInlineNode[] }
  | { type: "s"; children: MdInlineNode[] }
  | { type: "link"; href: string; title: string | null; children: MdInlineNode[] }
  | { type: "image"; src: string; title: string | null; alt: MdInlineNode[] };

export interface MdListItem {
  marker: string | null;
  children: MdBlockNode[];
}

export interface MdTableCell {
  header: boolean;
  align: TableCellAlign;
  children: MdInlineNode[];
}

export interface MdTableRow {
  cells: MdTableCell[];
}

export type MdBlockNode =
  | { type: "paragraph"; tight: boolean; children: MdInlineNode[] }
  | { type: "heading"; level: 1 | 2 | 3 | 4 | 5 | 6; children: MdInlineNode[] }
  | { type: "blockquote"; children: MdBlockNode[] }
  | { type: "bullet_list"; items: MdListItem[] }
  | { type: "ordered_list"; items: MdListItem[] }
  | { type: "code_block"; info: string; code: string }
  | { type: "table"; head: MdTableRow[]; body: MdTableRow[] }
  | { type: "hr" };

export type SafeMarkdownDocument =
  | { fallback: false; nodes: MdBlockNode[] }
  | { fallback: true; rawText: string };

const NON_ALNUM_RE = /[^\p{L}\p{N}]+/gu;

/**
 * Keeps only Unicode letters (`\p{L}`) and numbers (`\p{N}`) in order (§12.6).
 */
export function extractAlphaNum(text: string): string {
  return text.replace(NON_ALNUM_RE, "");
}

/**
 * Keeps all semantically meaningful non-syntax characters in exact order (B8):
 * - All Unicode letters (`\p{L}`), numbers (`\p{N}`)
 * - All symbols (`\p{So}`, `\p{Sc}`, `\p{Extended_Pictographic}` — emojis, ❌, ✅, ⚠️, ¥, $, etc.)
 * - All non-ASCII math/punctuation/modifier symbols (`≠`, `≤`, `≥`, `¬`, `！`, `？`, `「`, `」`, etc.)
 * - Non-Markdown-syntax ASCII punctuation (`!`, `?`, `%`, `&`, `@`, `;`, `,`, `/`, `^`, `<`).
 * Note: `!` is emitted for every parsed `image` AST node in `collectCompletenessText` so `![alt](src)`
 * matches verbatim while any dropped `!` falls back to raw text.
 */
const SIGNIFICANT_CHAR_RE =
  /[\p{L}\p{N}\p{So}\p{Sc}\p{Extended_Pictographic}]|(?!\p{ASCII})[\p{Sm}\p{P}\p{Sk}]|[!?%&@;,/^<]/gu;

export function extractSignificantContent(text: string): string {
  return text.match(SIGNIFICANT_CHAR_RE)?.join("") ?? "";
}

function createParser(): MarkdownItInstance {
  const parser = new MarkdownIt({
    html: false,
    linkify: false,
    breaks: true,
    typographer: false,
  })
    .disable(["entity", "reference", "autolink", "strip_references"])
    .use(markdownItCjkFriendly);

  // Preserve original URL text verbatim without percent-encoding or punycode rewriting (§12.6).
  parser.normalizeLink = (url: string) => url;
  return parser;
}

const markdownParser = createParser();

class MarkdownBuildError extends Error {}

function parseAlign(token: Token): TableCellAlign {
  const style = token.attrGet("style");
  if (typeof style !== "string") return null;
  const trimmed = style.trim().toLowerCase();
  if (trimmed === "text-align:left") return "left";
  if (trimmed === "text-align:center") return "center";
  if (trimmed === "text-align:right") return "right";
  return null;
}

function attrString(token: Token, name: string): string | null {
  const value = token.attrGet(name);
  if (value === null) return null;
  return String(value);
}

function headingLevelFromTag(tag: string): 1 | 2 | 3 | 4 | 5 | 6 {
  switch (tag) {
    case "h1":
      return 1;
    case "h2":
      return 2;
    case "h3":
      return 3;
    case "h4":
      return 4;
    case "h5":
      return 5;
    case "h6":
      return 6;
    default:
      throw new MarkdownBuildError(`Unexpected heading tag: ${tag}`);
  }
}

function parseInlineRange(
  tokens: readonly Token[],
  startIdx: number,
  endType: string | null,
  depth: number,
): { nodes: MdInlineNode[]; nextIdx: number } {
  if (depth > MAX_MARKDOWN_NESTING_DEPTH) {
    throw new MarkdownBuildError("Inline nesting depth exceeded");
  }

  const nodes: MdInlineNode[] = [];
  let i = startIdx;

  while (i < tokens.length) {
    const tok = tokens[i]!;
    if (endType !== null && tok.type === endType) {
      return { nodes, nextIdx: i + 1 };
    }

    switch (tok.type) {
      case "text":
        if (tok.content.length > 0) {
          nodes.push({ type: "text", text: tok.content });
        }
        i += 1;
        break;

      case "code_inline":
        nodes.push({ type: "code_inline", code: tok.content });
        i += 1;
        break;

      case "softbreak":
      case "hardbreak":
        nodes.push({ type: "break" });
        i += 1;
        break;

      case "strong_open": {
        const inner = parseInlineRange(tokens, i + 1, "strong_close", depth + 1);
        nodes.push({ type: "strong", children: inner.nodes });
        i = inner.nextIdx;
        break;
      }

      case "em_open": {
        const inner = parseInlineRange(tokens, i + 1, "em_close", depth + 1);
        nodes.push({ type: "em", children: inner.nodes });
        i = inner.nextIdx;
        break;
      }

      case "s_open": {
        const inner = parseInlineRange(tokens, i + 1, "s_close", depth + 1);
        nodes.push({ type: "s", children: inner.nodes });
        i = inner.nextIdx;
        break;
      }

      case "link_open": {
        const href = attrString(tok, "href") ?? "";
        const title = attrString(tok, "title");
        const inner = parseInlineRange(tokens, i + 1, "link_close", depth + 1);
        nodes.push({ type: "link", href, title, children: inner.nodes });
        i = inner.nextIdx;
        break;
      }

      case "image": {
        const src = attrString(tok, "src") ?? "";
        const title = attrString(tok, "title");
        const alt =
          tok.children && tok.children.length > 0
            ? parseInlineRange(tok.children, 0, null, depth + 1).nodes
            : [];
        nodes.push({ type: "image", src, title, alt });
        i += 1;
        break;
      }

      default:
        throw new MarkdownBuildError(`Unsupported inline token: ${tok.type}`);
    }
  }

  if (endType !== null) {
    throw new MarkdownBuildError(`Unclosed inline token, expected ${endType}`);
  }
  return { nodes, nextIdx: i };
}

function parseInlineToken(tok: Token | undefined, depth: number): MdInlineNode[] {
  if (!tok || tok.type !== "inline") {
    throw new MarkdownBuildError(`Expected inline token, got ${tok?.type ?? "EOF"}`);
  }
  if (!tok.children || tok.children.length === 0) {
    return [];
  }
  return parseInlineRange(tok.children, 0, null, depth).nodes;
}

function parseTableSection(
  tokens: readonly Token[],
  startIdx: number,
  endType: "thead_close" | "tbody_close",
  depth: number,
): { rows: MdTableRow[]; nextIdx: number } {
  const rows: MdTableRow[] = [];
  let i = startIdx;

  while (i < tokens.length) {
    const tok = tokens[i]!;
    if (tok.type === endType) {
      return { rows, nextIdx: i + 1 };
    }
    if (tok.type !== "tr_open") {
      throw new MarkdownBuildError(`Expected tr_open in table, got ${tok.type}`);
    }
    i += 1;
    const cells: MdTableCell[] = [];
    while (i < tokens.length && tokens[i]!.type !== "tr_close") {
      const cellOpen = tokens[i]!;
      if (cellOpen.type !== "th_open" && cellOpen.type !== "td_open") {
        throw new MarkdownBuildError(`Expected cell open in table row, got ${cellOpen.type}`);
      }
      const header = cellOpen.type === "th_open";
      const closeType = header ? "th_close" : "td_close";
      const align = parseAlign(cellOpen);
      const children = parseInlineToken(tokens[i + 1], depth + 1);
      const cellClose = tokens[i + 2];
      if (!cellClose || cellClose.type !== closeType) {
        throw new MarkdownBuildError(`Expected ${closeType}, got ${cellClose?.type ?? "EOF"}`);
      }
      cells.push({ header, align, children });
      i += 3;
    }
    if (i >= tokens.length || tokens[i]!.type !== "tr_close") {
      throw new MarkdownBuildError("Unclosed tr_open");
    }
    rows.push({ cells });
    i += 1;
  }

  throw new MarkdownBuildError(`Unclosed table section, expected ${endType}`);
}

function parseTable(
  tokens: readonly Token[],
  startIdx: number,
  depth: number,
): { node: MdBlockNode; nextIdx: number } {
  let head: MdTableRow[] = [];
  let body: MdTableRow[] = [];
  let i = startIdx;

  while (i < tokens.length) {
    const tok = tokens[i]!;
    if (tok.type === "table_close") {
      return { node: { type: "table", head, body }, nextIdx: i + 1 };
    }
    if (tok.type === "thead_open") {
      const parsed = parseTableSection(tokens, i + 1, "thead_close", depth + 1);
      head = parsed.rows;
      i = parsed.nextIdx;
    } else if (tok.type === "tbody_open") {
      const parsed = parseTableSection(tokens, i + 1, "tbody_close", depth + 1);
      body = parsed.rows;
      i = parsed.nextIdx;
    } else {
      throw new MarkdownBuildError(`Unexpected token in table: ${tok.type}`);
    }
  }

  throw new MarkdownBuildError("Unclosed table_open");
}

function parseList(
  tokens: readonly Token[],
  startIdx: number,
  ordered: boolean,
  depth: number,
): { node: MdBlockNode; nextIdx: number } {
  if (depth > MAX_MARKDOWN_NESTING_DEPTH) {
    throw new MarkdownBuildError("List nesting depth exceeded");
  }
  const closeType = ordered ? "ordered_list_close" : "bullet_list_close";
  const items: MdListItem[] = [];
  let i = startIdx;

  while (i < tokens.length) {
    const tok = tokens[i]!;
    if (tok.type === closeType) {
      return {
        node: ordered ? { type: "ordered_list", items } : { type: "bullet_list", items },
        nextIdx: i + 1,
      };
    }
    if (tok.type !== "list_item_open") {
      throw new MarkdownBuildError(`Expected list_item_open, got ${tok.type}`);
    }
    const marker = ordered ? `${tok.info}${tok.markup}` : null;
    const inner = parseBlockRange(tokens, i + 1, "list_item_close", depth + 1);
    items.push({ marker, children: inner.nodes });
    i = inner.nextIdx;
  }

  throw new MarkdownBuildError(`Unclosed list, expected ${closeType}`);
}

function stripSingleTrailingNewline(code: string): string {
  return code.endsWith("\n") ? code.slice(0, -1) : code;
}

function parseBlockRange(
  tokens: readonly Token[],
  startIdx: number,
  endType: string | null,
  depth: number,
): { nodes: MdBlockNode[]; nextIdx: number } {
  if (depth > MAX_MARKDOWN_NESTING_DEPTH) {
    throw new MarkdownBuildError("Block nesting depth exceeded");
  }

  const nodes: MdBlockNode[] = [];
  let i = startIdx;

  while (i < tokens.length) {
    const tok = tokens[i]!;
    if (endType !== null && tok.type === endType) {
      return { nodes, nextIdx: i + 1 };
    }

    switch (tok.type) {
      case "paragraph_open": {
        const children = parseInlineToken(tokens[i + 1], depth + 1);
        const close = tokens[i + 2];
        if (!close || close.type !== "paragraph_close") {
          throw new MarkdownBuildError("Unclosed paragraph_open");
        }
        nodes.push({ type: "paragraph", tight: tok.hidden, children });
        i += 3;
        break;
      }

      case "heading_open": {
        const level = headingLevelFromTag(tok.tag);
        const children = parseInlineToken(tokens[i + 1], depth + 1);
        const close = tokens[i + 2];
        if (!close || close.type !== "heading_close") {
          throw new MarkdownBuildError("Unclosed heading_open");
        }
        nodes.push({ type: "heading", level, children });
        i += 3;
        break;
      }

      case "blockquote_open": {
        const inner = parseBlockRange(tokens, i + 1, "blockquote_close", depth + 1);
        nodes.push({ type: "blockquote", children: inner.nodes });
        i = inner.nextIdx;
        break;
      }

      case "bullet_list_open": {
        const parsed = parseList(tokens, i + 1, false, depth + 1);
        nodes.push(parsed.node);
        i = parsed.nextIdx;
        break;
      }

      case "ordered_list_open": {
        const parsed = parseList(tokens, i + 1, true, depth + 1);
        nodes.push(parsed.node);
        i = parsed.nextIdx;
        break;
      }

      case "fence": {
        nodes.push({
          type: "code_block",
          info: tok.info.trim(),
          code: stripSingleTrailingNewline(tok.content),
        });
        i += 1;
        break;
      }

      case "code_block": {
        nodes.push({
          type: "code_block",
          info: "",
          code: stripSingleTrailingNewline(tok.content),
        });
        i += 1;
        break;
      }

      case "table_open": {
        const parsed = parseTable(tokens, i + 1, depth + 1);
        nodes.push(parsed.node);
        i = parsed.nextIdx;
        break;
      }

      case "hr": {
        nodes.push({ type: "hr" });
        i += 1;
        break;
      }

      default:
        throw new MarkdownBuildError(`Unsupported block token: ${tok.type}`);
    }
  }

  if (endType !== null) {
    throw new MarkdownBuildError(`Unclosed block token, expected ${endType}`);
  }
  return { nodes, nextIdx: i };
}

function collectInlineText(
  nodes: readonly MdInlineNode[],
  out: string[],
  includeImageBang: boolean,
): void {
  for (const node of nodes) {
    switch (node.type) {
      case "text":
        out.push(node.text);
        break;
      case "code_inline":
        out.push(node.code);
        break;
      case "break":
        break;
      case "strong":
      case "em":
      case "s":
        collectInlineText(node.children, out, includeImageBang);
        break;
      case "link":
        collectInlineText(node.children, out, includeImageBang);
        out.push(node.href);
        if (node.title !== null) {
          out.push(node.title);
        }
        break;
      case "image":
        if (includeImageBang) {
          out.push("!");
        }
        collectInlineText(node.alt, out, includeImageBang);
        out.push(node.src);
        if (node.title !== null) {
          out.push(node.title);
        }
        break;
    }
  }
}

function collectBlockText(
  nodes: readonly MdBlockNode[],
  out: string[],
  includeImageBang: boolean,
): void {
  for (const node of nodes) {
    switch (node.type) {
      case "paragraph":
      case "heading":
        collectInlineText(node.children, out, includeImageBang);
        break;
      case "blockquote":
        collectBlockText(node.children, out, includeImageBang);
        break;
      case "bullet_list":
        for (const item of node.items) {
          collectBlockText(item.children, out, includeImageBang);
        }
        break;
      case "ordered_list":
        for (const item of node.items) {
          if (item.marker !== null) {
            out.push(item.marker);
          }
          collectBlockText(item.children, out, includeImageBang);
        }
        break;
      case "code_block":
        if (node.info.length > 0) {
          out.push(node.info);
        }
        out.push(node.code);
        break;
      case "table":
        for (const row of node.head) {
          for (const cell of row.cells) {
            collectInlineText(cell.children, out, includeImageBang);
          }
        }
        for (const row of node.body) {
          for (const cell of row.cells) {
            collectInlineText(cell.children, out, includeImageBang);
          }
        }
        break;
      case "hr":
        break;
    }
  }
}

function splitRawTableRowCells(rawLine: string): string[] {
  const stripped = rawLine.replace(/^\s*(?:>\s*)*/, "").trim();
  const cells: string[] = [];
  let current = "";
  let escaped = false;
  for (let i = 0; i < stripped.length; i++) {
    const ch = stripped[i]!;
    if (escaped) {
      current += `\\${ch}`;
      escaped = false;
      continue;
    }
    if (ch === "\\") {
      escaped = true;
      continue;
    }
    if (ch === "|") {
      cells.push(current);
      current = "";
      continue;
    }
    current += ch;
  }
  if (escaped) {
    current += "\\";
  }
  cells.push(current);

  if (cells.length > 0 && cells[0] === "" && stripped.startsWith("|")) {
    cells.shift();
  }
  if (cells.length > 0 && cells[cells.length - 1] === "") {
    let backslashes = 0;
    for (let k = stripped.length - 2; k >= 0 && stripped[k] === "\\"; k--) {
      backslashes += 1;
    }
    if (stripped.endsWith("|") && backslashes % 2 === 0) {
      cells.pop();
    }
  }
  return cells;
}

/**
 * Verifies every parsed Markdown table against its exact raw source lines so extra columns
 * (even symbol-only cells like `|发布|❌|` or `|发布|-|`) or unexpected delimiter content
 * ALWAYS fall back to raw text instead of being silently dropped (B8).
 */
function verifyRawTables(tokens: readonly Token[], source: string): void {
  const sourceLines = source.split(/\r?\n/);
  let i = 0;
  while (i < tokens.length) {
    if (tokens[i]!.type !== "table_open") {
      i += 1;
      continue;
    }
    let headerCols = 0;
    let inHead = false;
    let j = i + 1;
    while (j < tokens.length && tokens[j]!.type !== "table_close") {
      const t = tokens[j]!;
      if (t.type === "thead_open") {
        inHead = true;
      } else if (t.type === "thead_close") {
        inHead = false;
      } else if (t.type === "tr_open") {
        let parsedCells = 0;
        let k = j + 1;
        while (k < tokens.length && tokens[k]!.type !== "tr_close") {
          if (tokens[k]!.type === "th_open" || tokens[k]!.type === "td_open") {
            parsedCells += 1;
          }
          k += 1;
        }
        if (inHead) {
          headerCols = parsedCells;
        }
        if (!t.map || t.map.length !== 2) {
          throw new MarkdownBuildError("Table row missing source line mapping");
        }
        const [startLine, endLine] = t.map;
        for (let ln = startLine; ln < endLine; ln++) {
          const rawLine = sourceLines[ln];
          if (rawLine === undefined) {
            throw new MarkdownBuildError("Table row map out of bounds");
          }
          const rawCells = splitRawTableRowCells(rawLine);
          if (headerCols > 0 && rawCells.length > headerCols) {
            throw new MarkdownBuildError("Table row has extra cells beyond header columns");
          }
        }
        if (inHead && endLine < sourceLines.length) {
          const sepLine = sourceLines[endLine];
          if (sepLine !== undefined) {
            const sepStripped = sepLine.replace(/^\s*(?:>\s*)*/, "").trim();
            if (/[^\s|:-]/.test(sepStripped)) {
              throw new MarkdownBuildError("Table delimiter row contains non-delimiter text");
            }
            const sepCells = splitRawTableRowCells(sepLine);
            if (headerCols > 0 && sepCells.length !== headerCols) {
              throw new MarkdownBuildError("Table delimiter column count mismatch");
            }
          }
        }
        j = k;
      }
      j += 1;
    }
    i = j + 1;
  }
}

/**
 * Collects all source-derived text emitted by a parsed safe Markdown AST in render order
 * (excluding static UI chrome such as the "图片：" prefix).
 */
export function collectAstText(nodes: readonly MdBlockNode[]): string {
  const parts: string[] = [];
  collectBlockText(nodes, parts, false);
  return parts.join("");
}

function collectCompletenessText(nodes: readonly MdBlockNode[]): string {
  const parts: string[] = [];
  collectBlockText(nodes, parts, true);
  return parts.join("");
}

/**
 * Parses untrusted Markdown into a safe React-renderable AST without generating any HTML string.
 * Verifies:
 * 1. Raw table rows never have extra cells or dropped content beyond header columns (B8).
 * 2. Every Unicode letter/number (`\p{L}\p{N}`) AND every semantic non-syntax symbol (emojis,
 *    negation/check symbols, currency, non-ASCII math/punctuation, `!`, `?`, etc.) from `source`
 *    appears in exact order in the rendered output; falls back to raw text on any mismatch (§12.6, B8).
 */
export function parseSafeMarkdown(
  source: string,
  parseFn: (src: string) => Token[] = (src) => markdownParser.parse(src, {}),
): SafeMarkdownDocument {
  try {
    const tokens = parseFn(source);
    verifyRawTables(tokens, source);
    const { nodes } = parseBlockRange(tokens, 0, null, 0);
    const astText = collectAstText(nodes);
    if (extractAlphaNum(astText) !== extractAlphaNum(source)) {
      return { fallback: true, rawText: source };
    }
    if (
      extractSignificantContent(collectCompletenessText(nodes)) !==
      extractSignificantContent(source)
    ) {
      return { fallback: true, rawText: source };
    }
    return { fallback: false, nodes };
  } catch {
    return { fallback: true, rawText: source };
  }
}
