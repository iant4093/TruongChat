import type { ChatMessage, MemberRecord, SearchResult } from '../types/ipc';

export interface ParsedSearchQuery {
  raw: string;
  textQuery: string;
  fromFilters: string[];
  hasFile: boolean;
  hasLink: boolean;
  hasFilters: boolean;
}

const URL_IN_TEXT_RE = /https?:\/\/[^\s<>()]+/i;
const TOKEN_RE =
  /(?:^|\s)(from:(?:"([^"]*)"|'([^']*)'|"([^"]*)$|'([^']*)$|([^\s"']*))|has:(file|link))(?=\s|$)/gi;

export function parseSearchQuery(raw: string): ParsedSearchQuery {
  const fromFilters: string[] = [];
  let hasFile = false;
  let hasLink = false;

  const remaining = raw.replace(
    TOKEN_RE,
    (
      _full,
      _token,
      fromDoubleClosed: string | undefined,
      fromSingleClosed: string | undefined,
      fromDoubleOpen: string | undefined,
      fromSingleOpen: string | undefined,
      fromBare: string | undefined,
      hasKind: string | undefined,
    ) => {
      if (hasKind) {
        const kind = hasKind.toLowerCase();
        if (kind === 'file') hasFile = true;
        if (kind === 'link') hasLink = true;
      } else {
        const name = (
          fromDoubleClosed ??
          fromSingleClosed ??
          fromDoubleOpen ??
          fromSingleOpen ??
          fromBare ??
          ''
        ).trim();
        if (name) fromFilters.push(name);
      }
      return ' ';
    },
  );

  const textQuery = remaining.replace(/\s+/g, ' ').trim();
  const hasFilters = fromFilters.length > 0 || hasFile || hasLink;

  return {
    raw: raw.trim(),
    textQuery,
    fromFilters,
    hasFile,
    hasLink,
    hasFilters,
  };
}

export function messageMatchesSearchFilters(
  msg: ChatMessage,
  parsed: ParsedSearchQuery,
  members: readonly MemberRecord[],
): boolean {
  if (msg.deleted) return false;

  if (parsed.fromFilters.length > 0) {
    const author = members.find((m) => m.peer_id === msg.author_id);
    const displayName = (author?.profile.display_name ?? '').toLowerCase();
    const peerId = msg.author_id.toLowerCase();
    const matchesAuthor = parsed.fromFilters.some((f) => {
      const needle = f.toLowerCase();
      return (displayName.length > 0 && displayName.includes(needle)) || peerId.startsWith(needle);
    });
    if (!matchesAuthor) return false;
  }

  if (parsed.hasFile && msg.attachments.length === 0) {
    return false;
  }

  if (parsed.hasLink) {
    const hasUrl = Boolean(msg.link_preview) || URL_IN_TEXT_RE.test(msg.content);
    if (!hasUrl) return false;
  }

  if (parsed.textQuery.length > 0) {
    const needle = parsed.textQuery.toLowerCase();
    const inContent = msg.content.toLowerCase().includes(needle);
    const inAttachments = msg.attachments.some((a) => a.filename.toLowerCase().includes(needle));
    if (!inContent && !inAttachments) return false;
  }

  return true;
}

export function buildSearchSnippet(msg: ChatMessage, textQuery: string): string {
  const content = msg.content.trim();
  if (content.length > 0) {
    if (textQuery.length > 0) {
      const idx = content.toLowerCase().indexOf(textQuery.toLowerCase());
      if (idx >= 0) {
        const start = Math.max(0, idx - 32);
        const end = Math.min(content.length, idx + textQuery.length + 64);
        return content.slice(start, end);
      }
    }
    return content.length > 120 ? `${content.slice(0, 120)}…` : content;
  }
  if (msg.attachments.length > 0) {
    return msg.attachments.map((a) => a.filename).join(', ');
  }
  if (msg.link_preview?.title) {
    return msg.link_preview.title;
  }
  return msg.link_preview?.url ?? '';
}

export function filterMessagesLocally(
  messages: readonly ChatMessage[],
  parsed: ParsedSearchQuery,
  members: readonly MemberRecord[],
  limit = 40,
): SearchResult[] {
  const matches: SearchResult[] = [];
  for (const msg of messages) {
    if (messageMatchesSearchFilters(msg, parsed, members)) {
      matches.push({
        message: msg,
        snippet: buildSearchSnippet(msg, parsed.textQuery),
        rank: msg.timestamp_ms,
      });
    }
  }
  matches.sort((a, b) => b.message.timestamp_ms - a.message.timestamp_ms);
  return matches.slice(0, limit);
}

export function toggleSearchFilterToken(currentQuery: string, token: string): string {
  const trimmed = currentQuery.trim();
  const escaped = token.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const presentRe = new RegExp(`(?:^|\\s)${escaped}(?=\\s|$)`, 'i');
  if (presentRe.test(trimmed)) {
    return trimmed
      .replace(new RegExp(`(?:^|\\s)${escaped}(?=\\s|$)`, 'gi'), ' ')
      .replace(/\s+/g, ' ')
      .trim();
  }
  return trimmed.length > 0 ? `${trimmed} ${token}` : token;
}
