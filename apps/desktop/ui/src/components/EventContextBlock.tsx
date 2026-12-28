import type { EventTextView, EventWindowView } from "../bindings";
import { formatClockOnly, transcriptSpeakerLabel } from "../utils/format";
import { splitQuoteHighlight } from "../utils/highlight";
import { Icon } from "./Icon";

interface EventContextBlockProps {
  window: EventWindowView;
  /** Non-null ONLY when evidence is `matched`; when null, no message is marked or highlighted. */
  highlightMatchedEventId: string | null;
  highlightQuote: string | null;
}

export function EventContextBlock({
  window: win,
  highlightMatchedEventId,
  highlightQuote,
}: EventContextBlockProps) {
  const messages: EventTextView[] = [...win.before, win.event, ...win.after];

  return (
    <div className="transcript-list">
      {messages.map((msg) => {
        const isMatched =
          highlightMatchedEventId !== null && msg.event_id === highlightMatchedEventId;
        const isHumanAuthor = msg.author_kind === "human";
        const segments = isMatched
          ? splitQuoteHighlight(msg.text, highlightQuote)
          : [{ text: msg.text, highlighted: false }];
        const quoteFound = isMatched && segments.some((seg) => seg.highlighted);

        return (
          <div
            key={msg.event_id}
            className={
              quoteFound ? "transcript-row transcript-row-matched" : "transcript-row"
            }
          >
            <div className="transcript-speaker">
              <span>{transcriptSpeakerLabel(msg.author_kind, msg.role, win.provider)}</span>
              {msg.occurred_at !== null && <span>{formatClockOnly(msg.occurred_at)}</span>}
            </div>
            <div className="transcript-body">
              <p className="transcript-text bidi-isolate">
                {segments.map((seg, idx) =>
                  seg.highlighted ? (
                    <mark key={idx} className="quote-mark">
                      {seg.text}
                    </mark>
                  ) : (
                    <span key={idx}>{seg.text}</span>
                  ),
                )}
              </p>
              {isMatched &&
                (quoteFound ? (
                  isHumanAuthor ? (
                    <p className="verified-caption">
                      <Icon name="checkmark_circle" size={16} />
                      <span>已核对，是你说的</span>
                    </p>
                  ) : (
                    <p className="warning-caption">
                      <Icon name="warning" size={16} className="notice-icon-warn" />
                      <span>原话对得上，但这句不是你说的</span>
                    </p>
                  )
                ) : (
                  <p className="muted">已定位到对应消息，但当前显示文字中未找到完整原话</p>
                ))}
            </div>
          </div>
        );
      })}
    </div>
  );
}
