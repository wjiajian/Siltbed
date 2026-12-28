export interface HighlightSegment {
  text: string;
  highlighted: boolean;
}

/**
 * Highlights a quoted snippet inside displayed message text strictly by substring search,
 * NEVER using `span.char_start`/`char_end` offsets (§12.4).
 * If the quote is absent or empty, returns the full message unhighlighted.
 */
export function splitQuoteHighlight(
  messageText: string,
  quote: string | null | undefined,
): HighlightSegment[] {
  if (!quote || quote.length === 0 || messageText.length === 0) {
    return [{ text: messageText, highlighted: false }];
  }

  const index = messageText.indexOf(quote);
  if (index === -1) {
    return [{ text: messageText, highlighted: false }];
  }

  const segments: HighlightSegment[] = [];
  if (index > 0) {
    segments.push({ text: messageText.slice(0, index), highlighted: false });
  }
  segments.push({
    text: messageText.slice(index, index + quote.length),
    highlighted: true,
  });
  const end = index + quote.length;
  if (end < messageText.length) {
    segments.push({ text: messageText.slice(end), highlighted: false });
  }
  return segments;
}
