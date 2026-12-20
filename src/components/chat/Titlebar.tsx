import React, { useRef } from 'react';
import {
  Hash,
  PanelRightClose,
  PanelRightOpen,
  Search,
  Volume2,
  Wifi,
  WifiOff,
  X,
} from 'lucide-react';
import { WindowsCaptionButtons } from '../WindowControls';
import { useChatStore } from '../../store/useChatStore';

export const Titlebar: React.FC<{
  inTauri: boolean;
  windowsCaption: boolean;
}> = ({ inTauri, windowsCaption }) => {
  const searchInputRef = useRef<HTMLInputElement>(null);
  const status = useChatStore((s) => s.status);
  const groups = useChatStore((s) => s.groups);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const metricsByGroup = useChatStore((s) => s.metricsByGroup);
  const inspectorOpen = useChatStore((s) => s.inspectorOpen);
  const toggleInspector = useChatStore((s) => s.toggleInspector);
  const searchQuery = useChatStore((s) => s.searchQuery);
  const setSearchQuery = useChatStore((s) => s.setSearchQuery);
  const runSearch = useChatStore((s) => s.runSearch);
  const closeSearch = useChatStore((s) => s.closeSearch);

  const activeGroup = groups.find((g) => g.id === activeGroupId);
  const activeChannel = activeGroupId
    ? (channelsByGroup[activeGroupId] ?? []).find((c) => c.id === activeChannelId)
    : undefined;
  const metrics = activeGroupId ? (metricsByGroup[activeGroupId] ?? []) : [];
  const avgRtt =
    metrics.length > 0
      ? Math.round(
          metrics.reduce((acc, m) => acc + (m.rtt_ms ?? 0), 0) /
            Math.max(1, metrics.filter((m) => m.rtt_ms != null).length),
        )
      : null;

  const health = status?.health ?? 'Offline';
  const healthLabel =
    health === 'DirectMesh'
      ? 'Direct P2P'
      : health === 'Relayed'
        ? 'Relayed'
        : health === 'Connecting'
          ? 'Connecting'
          : 'Offline';

  return (
    <header className="chat-titlebar" data-tauri-drag-region>
      <div className="chat-titlebar-left" data-tauri-drag-region>
        <div className="chat-breadcrumb" data-tauri-drag-region>
          <span className="chat-breadcrumb-group">{activeGroup?.name ?? 'TruongChat'}</span>
          {activeChannel && (
            <>
              <span className="chat-breadcrumb-sep" aria-hidden="true">
                /
              </span>
              <span className="chat-breadcrumb-channel">
                {activeChannel.kind === 'Voice' ? <Volume2 size={13} /> : <Hash size={13} />}
                <span>{activeChannel.name}</span>
              </span>
            </>
          )}
        </div>
        <div
          className={`chat-mesh-pill is-${health.toLowerCase()}`}
          title={`Network health: ${healthLabel}`}
        >
          {health === 'Offline' ? <WifiOff size={12} /> : <Wifi size={12} />}
          <span>{healthLabel}</span>
          <span className="chat-mesh-divider">·</span>
          <span className="tabular">{status?.connected_peers ?? 0} peers</span>
          {avgRtt != null && avgRtt > 0 && (
            <>
              <span className="chat-mesh-divider">·</span>
              <span className="tabular">{avgRtt}ms</span>
            </>
          )}
        </div>
      </div>

      <div className="chat-titlebar-right">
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
            type="search"
            className="chat-search-input"
            aria-label="Search messages (FTS5)"
            placeholder="Search messages… (⌘F)"
            value={searchQuery}
            onChange={(e) => {
              const next = e.target.value;
              setSearchQuery(next);
              if (!next.trim()) closeSearch();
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
          aria-label={inspectorOpen ? 'Hide inspector' : 'Show inspector'}
          title={inspectorOpen ? 'Hide inspector' : 'Show inspector'}
          onClick={toggleInspector}
        >
          {inspectorOpen ? <PanelRightClose size={15} /> : <PanelRightOpen size={15} />}
        </button>

        {inTauri && windowsCaption && <WindowsCaptionButtons />}
      </div>
    </header>
  );
};
