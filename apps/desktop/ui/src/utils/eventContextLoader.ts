import type { DesktopTransport } from "../api/types";
import type { EventContextOutcomeView, EventWindowView } from "../bindings";
import { splitQuoteHighlight } from "./highlight";

const MAX_LONG_MESSAGE_CHUNKS = 16;

function quotePresentInText(text: string, quote: string | null): boolean {
  if (!quote) return false;
  return splitQuoteHighlight(text, quote).some((seg) => seg.highlighted);
}

/**
 * Fetch an event window and, if a matched quote is absent from a truncated long message
 * (`text_from + text.length < total_chars`), fetch subsequent slices via `text_from` until the
 * quote is located or the message ends (§12.4, Blocking #10).
 */
export async function fetchEventWindowForQuote(
  transport: DesktopTransport,
  params: {
    eventId: string;
    sessionId: string | null;
    before: number;
    after: number;
    quote: string | null;
    isCurrent?: () => boolean;
  },
): Promise<EventContextOutcomeView> {
  const first = await transport.eventContext({
    event_id: params.eventId,
    session_id: params.sessionId,
    before: params.before,
    after: params.after,
    text_from: 0,
  });

  if (first.outcome !== "found" || !params.quote) {
    return first;
  }

  const baseWindow: EventWindowView = first.detail;
  let currentEvent = baseWindow.event;

  if (quotePresentInText(currentEvent.text, params.quote)) {
    return first;
  }

  const quoteLen = [...params.quote].length;
  let chunksFetched = 0;

  while (
    chunksFetched < MAX_LONG_MESSAGE_CHUNKS &&
    currentEvent.text_from + currentEvent.text.length < currentEvent.total_chars
  ) {
    if (params.isCurrent && !params.isCurrent()) {
      return first;
    }
    const chunkChars = [...currentEvent.text].length;
    if (chunkChars === 0) {
      break;
    }
    // Slight overlap so a quote straddling a chunk boundary is never missed.
    const overlap = Math.min(quoteLen, Math.floor(chunkChars / 2));
    const nextOffset = currentEvent.text_from + Math.max(1, chunkChars - overlap);
    if (nextOffset <= currentEvent.text_from || nextOffset >= currentEvent.total_chars) {
      break;
    }

    chunksFetched += 1;
    const slice = await transport.eventContext({
      event_id: params.eventId,
      session_id: baseWindow.session_id,
      before: 0,
      after: 0,
      text_from: nextOffset,
    });
    if (slice.outcome !== "found") {
      break;
    }
    currentEvent = slice.detail.event;
    if (quotePresentInText(currentEvent.text, params.quote)) {
      return {
        outcome: "found",
        detail: {
          ...baseWindow,
          event: currentEvent,
          hidden_chars: baseWindow.hidden_chars || currentEvent.hidden_chars,
        },
      };
    }
  }

  return first;
}
