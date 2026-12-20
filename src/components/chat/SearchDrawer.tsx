import React from 'react';
import { Hash, Search, X } from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import { formatRelativeTime } from '../../lib/format';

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
  const closeSearch = useChatStore((s) => s.closeSearch);

  if (!searchOpen) return null;

  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const members = activeGroupId ? (membersByGroup[activeGroupId] ?? []) : [];

  return (
    <div className="chat-search-drawer" role="region" aria-label="Search results">
      <div className="chat-search-drawer-header">
        <div className="row">
          <Search size={13} />
          <span>
            FTS5 results for <strong>&ldquo;{searchQuery}&rdquo;</strong>
          </span>
          <span className="badge">{searchResults.length}</span>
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

      <div className="chat-search-drawer-list">
        {searchLoading ? (
          <div className="muted chat-search-empty">Searching local encrypted index…</div>
        ) : searchResults.length === 0 ? (
          <div className="muted chat-search-empty">No matching messages in this group.</div>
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
                <div className="chat-search-result-snippet">{res.snippet}</div>
              </button>
            );
          })
        )}
      </div>
    </div>
  );
};
