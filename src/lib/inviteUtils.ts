import { INVITE_TICKET_PREFIX } from '../types/ipc';

const INVITE_PATTERN = /truongchat:\/\/invite\/[^\s"'<>()[\]{}]+/i;
const TRAILING_PUNCT_RE = /[.,!?;:'"`]+$/;

/**
 * Extracts a clean `truongchat://invite/...` ticket from noisy pasted text
 * (surrounding chat messages, quotes, angle brackets, newlines, or trailing punctuation).
 * Returns `null` when no plausible invite ticket is found.
 */
export function extractInviteTicket(raw: string): string | null {
  if (!raw) return null;
  const match = raw.match(INVITE_PATTERN);
  if (!match) return null;
  const cleaned = match[0].replace(TRAILING_PUNCT_RE, '').trim();
  const payload = cleaned.slice(INVITE_TICKET_PREFIX.length);
  if (payload.length <= 6) return null;
  return `${INVITE_TICKET_PREFIX}${payload}`;
}

export function isValidInviteTicket(raw: string): boolean {
  const extracted = extractInviteTicket(raw);
  return extracted !== null && extracted === raw.trim();
}
