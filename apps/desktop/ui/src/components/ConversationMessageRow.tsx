import { Fragment, useLayoutEffect, useRef } from "react";
import type { QuotedSpanView, SessionEventItemView } from "../bindings";
import type { TranscriptDisplayItem } from "../utils/conversationLayout";
import { formatClockOnly, providerLabel } from "../utils/format";
import {
  applyPieceHighlightSpan,
  highlightQuoteAcrossPieces,
  type HighlightSegment,
} from "../utils/highlight";
import {
  chunksToDisplayPieces,
  getContiguousRunEnd,
  getSliceGap,
  getTrailingRemaining,
  initLongMessageChunks,
  ownWordsToDisplayPieces,
  resolveMessageDisplayMode,
  type LongMessageChunks,
  type OwnWordsDisplayMode,
  type SearchHitLocation,
} from "../utils/longMessage";
import { Icon } from "./Icon";
import { MarkdownView } from "./MarkdownView";

export type { OwnWordsDisplayMode };

export interface MessageSliceControl {
  chunks: LongMessageChunks;
  loading: boolean;
  error: string | null;
}

interface ConversationMessageRowProps {
  item: TranscriptDisplayItem;
  top: number;
  provider: string;
  tied: boolean;
  active: boolean;
  focused: boolean;
  /** Non-null ONLY when matched-in-session evidence highlights a quote in this message. */
  highlightQuote: string | null;
  /** Raw char span of the matched-in-session evidence quote, if available (§15.5). */
  highlightSpan?: QuotedSpanView | null;
  rawEnabled: boolean;
  /** Manual user choice for messages carrying `own_words` (§15.1). */
  ownWordsOverride?: OwnWordsDisplayMode;
  /** Active search focus location when opened from Search (§15.5). */
  searchFocus?: SearchHitLocation | null;
  sliceMap: ReadonlyMap<string, MessageSliceControl>;
  onToggleRaw(eventId: string): void;
  onSetOwnWordsMode?(eventId: string, mode: OwnWordsDisplayMode): void;
  onToggleHarnessGroup(groupId: string): void;
  onLoadMoreText(eventId: string, nextTextFrom: number): void;
  onFillTextGap(
    eventId: string,
    gapIndex: number,
    startOffset: number,
    targetOffset: number,
    targetEndOffset: number | null,
  ): void;
  onHeightChange(id: string, height: number): void;
  onRequestPurgeEvent?(eventId: string, excerpt: string): void;
}

function formatCharCount(n: number): string {
  return n.toLocaleString("en-US");
}

/**
 * Exact speaker label for the four conversation message kinds (§14.3):
 * - human -> "你"
 * - agent + role=user -> "由另一个 Agent 发来"
 * - agent -> providerLabel
 * - unknown -> "来历不明" (NEVER "你")
 * - program-inserted (harness/compaction/system) -> explicit system label
 */
export function conversationSpeakerLabel(
  ev: Pick<SessionEventItemView, "author_kind" | "role">,
  provider: string,
): string {
  if (ev.author_kind === "human") {
    return "你";
  }
  if (ev.author_kind === "agent") {
    return ev.role === "user" ? "由另一个 Agent 发来" : providerLabel(provider);
  }
  if (ev.author_kind === "unknown") {
    return "来历不明";
  }
  if (ev.author_kind === "compaction") {
    return "会话压缩";
  }
  if (ev.role === "system") {
    return "系统消息";
  }
  return "程序插入";
}

function renderHighlightedParagraph(segments: readonly HighlightSegment[], muted = false) {
  return (
    <p
      className={
        muted ? "conv-msg-text conv-msg-text-muted bidi-isolate" : "conv-msg-text bidi-isolate"
      }
    >
      {segments.map((seg, idx) =>
        seg.highlighted ? (
          <mark key={idx} className="quote-mark">
            {seg.text}
          </mark>
        ) : (
          <Fragment key={idx}>{seg.text}</Fragment>
        ),
      )}
    </p>
  );
}

export function ConversationMessageRow({
  item,
  top,
  provider,
  tied,
  active,
  focused,
  highlightQuote,
  highlightSpan = null,
  rawEnabled,
  ownWordsOverride,
  searchFocus = null,
  sliceMap,
  onToggleRaw,
  onSetOwnWordsMode,
  onToggleHarnessGroup,
  onLoadMoreText,
  onFillTextGap,
  onHeightChange,
  onRequestPurgeEvent,
}: ConversationMessageRowProps) {
  const slotRef = useRef<HTMLDivElement | null>(null);
  const lastReportedHeightRef = useRef<number>(-1);

  useLayoutEffect(() => {
    const el = slotRef.current;
    if (!el) return;
    el.style.transform = `translateY(${top}px)`;
  }, [top]);

  useLayoutEffect(() => {
    const el = slotRef.current;
    if (!el) return;

    const report = () => {
      const h = el.getBoundingClientRect().height;
      if (h > 0 && Math.abs(h - lastReportedHeightRef.current) > 0.5) {
        lastReportedHeightRef.current = h;
        onHeightChange(item.id, h);
      }
    };

    report();
    if (typeof ResizeObserver === "undefined") {
      return;
    }
    const ro = new ResizeObserver(report);
    ro.observe(el);
    return () => ro.disconnect();
  }, [item.id, onHeightChange]);

  if (item.kind === "harness_group") {
    return (
      <div
        ref={slotRef}
        className="conv-msg-slot"
        data-msg-id={item.id}
        data-testid={`conv-msg-${item.id}`}
      >
        <div
          className={
            focused ? "conv-harness-box conv-msg-focused" : "conv-harness-box"
          }
        >
          <button
            type="button"
            className="conv-harness-toggle"
            aria-expanded={item.expanded}
            onClick={() => onToggleHarnessGroup(item.id)}
          >
            <Icon name={item.expanded ? "chevron_down" : "chevron_right"} size={16} />
            <span>
              {item.expanded
                ? `程序插入了 ${item.events.length} 条，点击收起`
                : `程序插入了 ${item.events.length} 条，已收起`}
            </span>
          </button>

          {item.expanded && (
            <div className="conv-harness-list">
              {item.events.map((ev) => {
                const evSliceCtrl = sliceMap.get(ev.event_id);
                const evChunks = evSliceCtrl?.chunks ?? initLongMessageChunks(ev);
                const evTrailing = getTrailingRemaining(evChunks);
                return (
                  <div key={ev.event_id} className="conv-harness-item">
                    <div className="conv-msg-head">
                      <span className="conv-msg-speaker">
                        {conversationSpeakerLabel(ev, provider)}
                        {ev.occurred_at !== null ? ` ${formatClockOnly(ev.occurred_at)}` : ""}
                      </span>
                      {onRequestPurgeEvent && (
                        <button
                          type="button"
                          className="btn btn-subtle btn-icon conv-msg-delete-btn"
                          aria-label="永久删除这条消息"
                          title="永久删除这条消息"
                          onClick={() => onRequestPurgeEvent(ev.event_id, ev.text.slice(0, 80))}
                        >
                          <Icon name="delete" size={16} />
                        </button>
                      )}
                    </div>
                    {evChunks.slices.map((slice) => (
                      <Fragment key={slice.textFrom}>
                        {renderHighlightedParagraph([{ text: slice.text, highlighted: false }], true)}
                      </Fragment>
                    ))}
                    {evSliceCtrl?.error && <p className="tone-error">{evSliceCtrl.error}</p>}
                    {evTrailing && (
                      <div className="conv-continue-bar">
                        <button
                          type="button"
                          className="btn btn-compact"
                          disabled={evSliceCtrl?.loading === true}
                          onClick={() => onLoadMoreText(ev.event_id, evTrailing.nextTextFrom)}
                        >
                          {evSliceCtrl?.loading
                            ? "正在继续读取…"
                            : `继续显示（还有 ${evTrailing.remainingChars} 字）`}
                        </button>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </div>
    );
  }

  const ev = item.event;
  const sliceControl = sliceMap.get(ev.event_id);
  const chunks = sliceControl?.chunks ?? initLongMessageChunks(ev);
  const trailing = getTrailingRemaining(chunks);
  const isHuman = ev.author_kind === "human";
  const isAgent = ev.author_kind === "agent";
  const isUnknown = ev.author_kind === "unknown";
  const isOtherAgentUser = isAgent && ev.role === "user";

  const ownWords = ev.own_words;
  const hasOwnWords = ownWords !== null;
  const displayMode = resolveMessageDisplayMode({
    event: ev,
    chunks,
    manualMode: ownWordsOverride,
    evidenceQuote: highlightQuote,
    evidenceSpan: highlightSpan,
    searchFocus,
  });
  const showOwnWordsView = hasOwnWords && displayMode === "own";
  const showFullFromOwnWords = hasOwnWords && displayMode === "full";

  // Precompute contiguous-run position-aware quote highlights for whichever view is rendered (§15.6.2).
  const chunkPieces = chunksToDisplayPieces(chunks);
  const ownTextPieces = ownWordsToDisplayPieces(ownWords);

  const ownHighlightResult =
    showOwnWordsView && ownWords
      ? highlightQuoteAcrossPieces({
          pieces: ownTextPieces,
          quote: highlightQuote,
          span: highlightSpan,
          extraLoadedPieces: chunkPieces,
        })
      : null;
  const ownPartHighlights = (() => {
    if (!showOwnWordsView || !ownWords || !ownHighlightResult) return [];
    let textIdx = 0;
    return ownWords.parts.map((part) => {
      if (part.type !== "text") return null;
      const pieceSpan = ownHighlightResult.spansByPiece[textIdx] ?? null;
      textIdx += 1;
      return applyPieceHighlightSpan(part.text, pieceSpan);
    });
  })();
  const hasQuoteInOwn = ownHighlightResult?.matched === true;

  const rawHighlightResult = !showOwnWordsView
    ? highlightQuoteAcrossPieces({
        pieces: chunkPieces,
        quote: highlightQuote,
        span: highlightSpan,
        extraLoadedPieces: ownTextPieces,
      })
    : null;
  const rawSliceHighlights = !showOwnWordsView && rawHighlightResult
    ? chunks.slices.map((slice, idx) =>
        applyPieceHighlightSpan(slice.text, rawHighlightResult.spansByPiece[idx] ?? null),
      )
    : [];
  const hasQuoteHighlight = rawHighlightResult?.matched === true;

  // §14.3: Agent messages render Markdown (with raw toggle) UNLESS a quote must be highlighted,
  // in which case raw text is required so highlighted offsets are guaranteed accurate.
  const useMarkdown = isAgent && !hasOwnWords && !hasQuoteHighlight && !rawEnabled;

  const totalT3Chars = ownWords
    ? ownWords.parts.reduce(
        (sum, part) => (part.type === "added" && part.kind === "t3" ? sum + part.chars : sum),
        0,
      )
    : 0;

  const boxClasses = [
    "conv-msg-box",
    isHuman ? "conv-msg-human" : isUnknown ? "conv-msg-unknown" : "conv-msg-agent",
    tied ? "conv-msg-tied" : "",
    tied && active ? "conv-msg-active" : "",
    focused ? "conv-msg-focused" : "",
  ]
    .filter(Boolean)
    .join(" ");

  const speaker = conversationSpeakerLabel(ev, provider);
  const clock = ev.occurred_at !== null ? formatClockOnly(ev.occurred_at) : "";

  return (
    <div
      ref={slotRef}
      className="conv-msg-slot"
      data-msg-id={ev.event_id}
      data-tied={tied ? "true" : "false"}
      data-own-words-view={showOwnWordsView ? "own" : hasOwnWords ? "full" : "none"}
      data-testid={`conv-msg-${ev.event_id}`}
    >
      <div className={boxClasses}>
        <div className="conv-msg-head">
          <span className="conv-msg-speaker">
            {isUnknown && <Icon name="warning" size={16} className="notice-icon-warn" />}
            <span className={isHuman ? "conv-msg-speaker-human" : undefined}>{speaker}</span>
            {clock && <span>{clock}</span>}
            {isOtherAgentUser && <span className="conv-msg-tag">非本人消息</span>}
            {ev.inherited && <span className="conv-msg-tag">来自父会话</span>}
          </span>

          <div className="conv-msg-head-actions">
            {hasOwnWords && showFullFromOwnWords && (
              <button
                type="button"
                className="btn btn-compact btn-subtle"
                onClick={() => onSetOwnWordsMode?.(ev.event_id, "own")}
              >
                只看原话
              </button>
            )}

            {isAgent && !hasOwnWords && !hasQuoteHighlight && (
              <button
                type="button"
                className={
                  rawEnabled ? "btn btn-compact btn-selected" : "btn btn-compact btn-subtle"
                }
                aria-pressed={rawEnabled}
                onClick={() => onToggleRaw(ev.event_id)}
              >
                原文
              </button>
            )}

            {onRequestPurgeEvent && (
              <button
                type="button"
                className="btn btn-subtle btn-icon conv-msg-delete-btn"
                aria-label="永久删除这条消息"
                title="永久删除这条消息"
                onClick={() => onRequestPurgeEvent(ev.event_id, ev.text.slice(0, 80))}
              >
                <Icon name="delete" size={16} />
              </button>
            )}
          </div>
        </div>

        <div className="conv-msg-body">
          {showOwnWordsView && ownWords ? (
            <>
              {ownWords.parts.map((part, idx) => {
                if (part.type === "text") {
                  const hl = ownPartHighlights[idx];
                  return (
                    <Fragment key={`t-${idx}`}>
                      {isAgent && !hasQuoteInOwn ? (
                        <MarkdownView content={part.text} raw={false} />
                      ) : (
                        renderHighlightedParagraph(
                          hl ?? [{ text: part.text, highlighted: false }],
                        )
                      )}
                    </Fragment>
                  );
                }
                if (part.kind === "t3") {
                  return null;
                }
                const chipLabel =
                  part.kind === "pasted"
                    ? `粘贴的内容 ${formatCharCount(part.chars)} 字`
                    : `工具附加的内容 ${formatCharCount(part.chars)} 字`;
                return (
                  <div key={`a-${idx}`} className="conv-own-chip-row">
                    <button
                      type="button"
                      className="btn btn-compact btn-subtle conv-own-chip"
                      onClick={() => onSetOwnWordsMode?.(ev.event_id, "full")}
                    >
                      {chipLabel}
                    </button>
                  </div>
                );
              })}

              {ownWords.truncated && (
                <div className="conv-own-truncated">
                  <span className="muted">还有没显示完的</span>
                  <button
                    type="button"
                    className="btn btn-compact"
                    onClick={() => onSetOwnWordsMode?.(ev.event_id, "full")}
                  >
                    看完整原文
                  </button>
                </div>
              )}

              {totalT3Chars > 0 && (
                <div className="conv-own-t3-row">
                  <button
                    type="button"
                    className="conv-own-t3-btn"
                    onClick={() => onSetOwnWordsMode?.(ev.event_id, "full")}
                  >
                    T3 Code 附加的说明 {formatCharCount(totalT3Chars)} 字，已收起
                  </button>
                </div>
              )}
            </>
          ) : (
            <>
              {chunks.slices.map((slice, idx) => {
                const prev = idx > 0 ? chunks.slices[idx - 1]! : null;
                const gapChars = prev ? getSliceGap(prev, slice) : 0;

                return (
                  <Fragment key={slice.textFrom}>
                    {prev && gapChars > 0 && prev.nextTextFrom !== null && (
                      <div className="conv-gap-bar">
                        <span className="muted">跳过了 {gapChars} 字</span>
                        <button
                          type="button"
                          className="link-btn"
                          disabled={sliceControl?.loading === true}
                          onClick={() =>
                            onFillTextGap(
                              ev.event_id,
                              idx - 1,
                              prev.nextTextFrom!,
                              slice.textFrom,
                              getContiguousRunEnd(chunks, idx),
                            )
                          }
                        >
                          {sliceControl?.loading ? "正在补齐…" : "补齐跳过的文字"}
                        </button>
                      </div>
                    )}

                    {useMarkdown ? (
                      <MarkdownView content={slice.text} raw={false} />
                    ) : (
                      renderHighlightedParagraph(
                        rawSliceHighlights[idx] ?? [
                          { text: slice.text, highlighted: false },
                        ],
                      )
                    )}
                  </Fragment>
                );
              })}

              {sliceControl?.error && <p className="tone-error">{sliceControl.error}</p>}

              {trailing && (
                <div className="conv-continue-bar">
                  <button
                    type="button"
                    className="btn btn-compact"
                    disabled={sliceControl?.loading === true}
                    onClick={() => onLoadMoreText(ev.event_id, trailing.nextTextFrom)}
                  >
                    {sliceControl?.loading
                      ? "正在继续读取…"
                      : `继续显示（还有 ${trailing.remainingChars} 字）`}
                  </button>
                </div>
              )}
            </>
          )}
        </div>
      </div>
    </div>
  );
}
