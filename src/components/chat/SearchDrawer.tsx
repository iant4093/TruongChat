import React, { useEffect } from 'react';
import { Hash, Search, X } from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { formatRelativeTime } from '../../lib/format';
import { parseSearchQuery, toggleSearchFilterToken } from '../../lib/searchFilters';

const MAX_HIGHLIGHT_TERMS = 16;
const MAX_HIGHLIGHT_QUERY_LEN = 256;

function renderHighlightedSnippet(snippet: string, textQuery: string): React.ReactNode {
  const trimmed = textQuery.trim().slice(0, MAX_HIGHLIGHT_QUERY_LEN);
  if (!trimmed || !snippet) return snippet;

  const lowerSnippet = snippet.toLowerCase();
  // Guard against Unicode case-folding length shifts so indices stay exact UTF-16 offsets.
  if (lowerSnippet.length !== snippet.length) return snippet;

  // Deduplicate case-insensitively and cap term count; zero RegExp eliminates ReDoS risk.
  const seenLower = new Set<string>();
  const terms: string[] = [];
  for (const candidate of [trimmed, ...trimmed.split(/\s+/)]) {
    const lower = candidate.toLowerCase();
    if (!lower || lower.length !== candidate.length || seenLower.has(lower)) continue;
    seenLower.add(lower);
    terms.push(lower);
    if (terms.length >= MAX_HIGHLIGHT_TERMS) break;
  }
  if (terms.length === 0) return snippet;
  terms.sort((a, b) => b.length - a.length);

  const matches: Array<{ start: number; end: number }> = [];
  for (const term of terms) {
    let from = 0;
    while (from < lowerSnippet.length) {
      const idx = lowerSnippet.indexOf(term, from);
      if (idx === -1) break;
      matches.push({ start: idx, end: idx + term.length });
      from = idx + term.length;
    }
  }
  if (matches.length === 0) return snippet;

  matches.sort((a, b) => a.start - b.start || b.end - a.end);
  const parts: React.ReactNode[] = [];
  let cursor = 0;
  for (const match of matches) {
    if (match.start < cursor || match.end <= match.start) continue;
    if (match.start > cursor) {
      parts.push(snippet.slice(cursor, match.start));
    }
    parts.push(
      <mark key={match.start} className="chat-search-mark">
        {snippet.slice(match.start, match.end)}
      </mark>,
    );
    cursor = match.end;
  }
  if (cursor < snippet.length) {
    parts.push(snippet.slice(cursor));
  }
  return parts.length > 0 ? parts : snippet;
}

export const SearchDrawer: React.FC<{
  onJumpToMessage: (channelId: string, messageId: string) => void;
}> = ({ onJumpToMessage }) => {
  const searchOpen = useChatStore((s) => s.searchOpen);
  const searchQuery = useChatStore((s) => s.searchQuery);
  const searchLoading = useChatStore((s) => s.searchLoading);
  const searchResults = useChatStore((s) => s.searchResults);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const setSearchQuery = useChatStore((s) => s.setSearchQuery);
  const runSearch = useChatStore((s) => s.runSearch);
  const closeSearch = useChatStore((s) => s.closeSearch);

  useEffect(() => {
    if (!searchOpen) return;
    const token = pushEscapeLayer();
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        setSearchQuery('');
        closeSearch();
        const input = document.querySelector<HTMLInputElement>('[data-chat-search-input="true"]');
        input?.blur();
      }
    };
    document.addEventListener('keydown', onKeyDown, true);
    return () => {
      document.removeEventListener('keydown', onKeyDown, true);
      popEscapeLayer(token);
    };
  }, [searchOpen, setSearchQuery, closeSearch]);

  if (!searchOpen) return null;

  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const members = activeGroupId ? (membersByGroup[activeGroupId] ?? []) : [];
  const parsed = parseSearchQuery(searchQuery);

  const handleToggleFilter = (token: string) => {
    const next = toggleSearchFilterToken(searchQuery, token);
    if (!next) {
      setSearchQuery('');
      closeSearch();
      return;
    }
    void runSearch(next);
  };

  const handleInsertFrom = () => {
    const input = document.querySelector<HTMLInputElement>('[data-chat-search-input="true"]');
    const trimmed = searchQuery.trim();
    if (!/(?:^|\s)from:/i.test(trimmed)) {
      const next = trimmed ? `${trimmed} from:` : 'from:';
      setSearchQuery(next);
    }
    if (input) {
      input.focus();
      const len = input.value.length;
      window.setTimeout(() => {
        if (document.activeElement === input) {
          input.setSelectionRange(input.value.length, input.value.length);
        }
      }, 0);
      void len;
    }
  };

  return (
    <div className="chat-search-drawer" role="region" aria-label="Search results">
      <div className="chat-search-drawer-header">
        <div className="row">
          <Search size={13} />
          <span>
            Results for <strong>&ldquo;{searchQuery}&rdquo;</strong>
          </span>
          <span className="badge">
            {searchResults.length} {searchResults.length === 1 ? 'result' : 'results'}
          </span>
        </div>
        <button
          type="button"
          className="icon-button"
          aria-label="Close search results"
          onClick={closeSearch}
        >
          <X size={14} />
        </button>
      </div>

      <div className="chat-search-filter-hints" aria-label="Search filter hints">
        <button
          type="button"
          className={`chat-search-filter-chip${parsed.fromFilters.length > 0 ? ' is-active' : ''}`}
          aria-pressed={parsed.fromFilters.length > 0}
          onClick={handleInsertFrom}
        >
          from:Name
        </button>
        <button
          type="button"
          className={`chat-search-filter-chip${parsed.hasFile ? ' is-active' : ''}`}
          aria-pressed={parsed.hasFile}
          onClick={() => handleToggleFilter('has:file')}
        >
          has:file
        </button>
        <button
          type="button"
          className={`chat-search-filter-chip${parsed.hasLink ? ' is-active' : ''}`}
          aria-pressed={parsed.hasLink}
          onClick={() => handleToggleFilter('has:link')}
        >
          has:link
        </button>
      </div>

      <div className="chat-search-drawer-list">
        {searchLoading ? (
          <div className="muted chat-search-empty">Searching messages…</div>
        ) : searchResults.length === 0 ? (
          <div className="muted chat-search-empty">No messages matched your search.</div>
        ) : (
          searchResults.map((res) => {
            const ch = channels.find((c) => c.id === res.message.channel_id);
            const author = members.find((m) => m.peer_id === res.message.author_id);
            return (
              <button
                key={res.message.id}
                type="button"
                className="chat-search-result"
                onClick={() => onJumpToMessage(res.message.channel_id, res.message.id)}
              >
                <div className="chat-search-result-meta">
                  <span className="row">
                    <Hash size={11} />
                    <span>{ch?.name ?? 'channel'}</span>
                  </span>
                  <strong>{author?.profile.display_name ?? res.message.author_id.slice(0, 8)}</strong>
                  <span className="muted">{formatRelativeTime(res.message.timestamp_ms)}</span>
                </div>
                <div className="chat-search-result-snippet">
                  {renderHighlightedSnippet(res.snippet, parsed.textQuery)}
                </div>
              </button>
            );
          })
        )}
      </div>
    </div>
  );
};
