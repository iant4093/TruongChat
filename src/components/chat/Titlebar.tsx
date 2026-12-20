import React, { useRef, useState } from 'react';
import {
  Hash,
  Pin,
  Search,
  Users,
  Volume2,
  X,
} from 'lucide-react';
import { WindowsCaptionButtons } from '../WindowControls';
import { useChatStore } from '../../store/useChatStore';
import { PinsPopover } from './PinsPopover';

export const Titlebar: React.FC<{
  inTauri: boolean;
  windowsCaption: boolean;
  onJumpToMessage: (channelId: string, messageId: string) => void;
}> = ({ inTauri, windowsCaption, onJumpToMessage }) => {
  const searchInputRef = useRef<HTMLInputElement>(null);
  const [pinsOpen, setPinsOpen] = useState(false);

  const groups = useChatStore((s) => s.groups);
  const daemonConnected = useChatStore((s) => s.daemonConnected);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const messagesByChannel = useChatStore((s) => s.messagesByChannel);
  const inspectorOpen = useChatStore((s) => s.inspectorOpen);
  const toggleInspector = useChatStore((s) => s.toggleInspector);
  const searchQuery = useChatStore((s) => s.searchQuery);
  const setSearchQuery = useChatStore((s) => s.setSearchQuery);
  const runSearch = useChatStore((s) => s.runSearch);
  const closeSearch = useChatStore((s) => s.closeSearch);

  const hasGroups = groups.length > 0;
  const activeChannel = activeGroupId
    ? (channelsByGroup[activeGroupId] ?? []).find((c) => c.id === activeChannelId)
    : undefined;
  const pinnedCount = activeChannelId
    ? (messagesByChannel[activeChannelId] ?? []).filter((m) => m.pinned && !m.deleted).length
    : 0;

  return (
    <header className="chat-titlebar" data-tauri-drag-region>
      <div className="chat-titlebar-left" data-tauri-drag-region>
        {hasGroups && activeChannel ? (
          <div className="chat-breadcrumb" data-tauri-drag-region>
            <span className="chat-breadcrumb-channel is-primary">
              {activeChannel.kind === 'Voice' ? (
                <Volume2 size={15} className="chat-titlebar-ch-icon" />
              ) : (
                <Hash size={15} className="chat-titlebar-ch-icon" />
              )}
              <span className="chat-breadcrumb-group">{activeChannel.name}</span>
            </span>
            {activeChannel.topic && (
              <>
                <span className="chat-breadcrumb-divider" aria-hidden="true" />
                <span className="chat-titlebar-topic" title={activeChannel.topic}>
                  {activeChannel.topic}
                </span>
              </>
            )}
          </div>
        ) : (
          <div className="chat-breadcrumb" data-tauri-drag-region>
            <span className="chat-breadcrumb-group">TruongChat</span>
          </div>
        )}
      </div>

      <div className="chat-titlebar-right">
        {!daemonConnected && (
          <span className="chat-reconnect-pill" role="status" aria-live="polite">
            Reconnecting…
          </span>
        )}
        {hasGroups && (
          <>
            <div className="chat-pins-anchor">
              <button
                type="button"
                className={`icon-button${pinsOpen ? ' is-active' : ''}`}
                aria-label="Pinned messages"
                aria-expanded={pinsOpen}
                title={
                  pinnedCount > 0
                    ? `Pinned Messages (${pinnedCount})`
                    : 'Pinned Messages'
                }
                onClick={() => setPinsOpen((v) => !v)}
              >
                <Pin size={15} />
                {pinnedCount > 0 && (
                  <span className="chat-pin-dot" aria-hidden="true">
                    {pinnedCount > 99 ? '99+' : pinnedCount}
                  </span>
                )}
              </button>
              {pinsOpen && (
                <PinsPopover
                  onClose={() => setPinsOpen(false)}
                  onJumpToMessage={onJumpToMessage}
                />
              )}
            </div>

            <form
              className="chat-search-form"
              onSubmit={(e) => {
                e.preventDefault();
                void runSearch();
              }}
            >
              <Search size={13} className="chat-search-icon" aria-hidden="true" />
              <input
                ref={searchInputRef}
                data-chat-search-input="true"
                type="search"
                className="chat-search-input"
                aria-label="Search messages"
                placeholder="Search"
                value={searchQuery}
                onChange={(e) => {
                  const next = e.target.value;
                  setSearchQuery(next);
                  if (!next.trim()) closeSearch();
                }}
                onKeyDown={(e) => {
                  if (e.key === 'Escape') {
                    // When SearchDrawer is mounted, its escapeStack capture listener owns Escape.
                    if (document.querySelector('[role="region"][aria-label="Search results"]')) {
                      return;
                    }
                    e.preventDefault();
                    e.stopPropagation();
                    setSearchQuery('');
                    closeSearch();
                    searchInputRef.current?.blur();
                  }
                }}
              />
              {searchQuery && (
                <button
                  type="button"
                  className="chat-search-clear"
                  aria-label="Clear search"
                  onClick={() => {
                    setSearchQuery('');
                    closeSearch();
                    searchInputRef.current?.focus();
                  }}
                >
                  <X size={12} />
                </button>
              )}
            </form>

            <button
              type="button"
              className={`icon-button${inspectorOpen ? ' is-active' : ''}`}
              aria-label={inspectorOpen ? 'Hide members list' : 'Show members list'}
              aria-pressed={inspectorOpen}
              title={inspectorOpen ? 'Hide Member List' : 'Show Member List'}
              onClick={toggleInspector}
            >
              <Users size={15} />
            </button>
          </>
        )}

        {inTauri && windowsCaption && <WindowsCaptionButtons />}
      </div>
    </header>
  );
};
