import React from 'react';
import { Plus, Settings } from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import { useAppStore } from '../../store/useAppStore';

function groupInitials(name: string): string {
  const words = name.trim().split(/\s+/).filter(Boolean);
  if (words.length === 0) return 'TC';
  if (words.length === 1) return words[0].slice(0, 2).toUpperCase();
  return `${words[0][0]}${words[1][0]}`.toUpperCase();
}

export const GroupRail: React.FC = () => {
  const groups = useChatStore((s) => s.groups);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const selectGroup = useChatStore((s) => s.selectGroup);
  const openModal = useChatStore((s) => s.openModal);
  const page = useAppStore((s) => s.page);
  const setPage = useAppStore((s) => s.setPage);

  return (
    <nav className="chat-group-rail" aria-label="Groups">
      <div className="chat-group-rail-list">
        {groups.map((group) => {
          const active = group.id === activeGroupId;
          return (
            <div key={group.id} className="chat-group-item-wrap">
              <span
                className={`chat-group-pill${active ? ' is-active' : group.unread_count > 0 ? ' is-unread' : ''}`}
                aria-hidden="true"
              />
              <button
                type="button"
                className={`chat-group-button${active ? ' is-active' : ''}`}
                aria-label={group.name}
                aria-pressed={active}
                title={`${group.name} (${group.member_count}/10)`}
                onClick={() => {
                  void selectGroup(group.id);
                }}
              >
                <span>{groupInitials(group.name)}</span>
                {group.mention_count > 0 ? (
                  <span className="chat-rail-badge is-mention" aria-label={`${group.mention_count} mentions`}>
                    {group.mention_count}
                  </span>
                ) : group.unread_count > 0 ? (
                  <span className="chat-rail-badge" aria-label={`${group.unread_count} unread`}>
                    {group.unread_count}
                  </span>
                ) : null}
              </button>
            </div>
          );
        })}

        <div className="chat-rail-divider" aria-hidden="true" />

        <button
          type="button"
          className="chat-group-button chat-group-add"
          aria-label="Create or join group"
          title="Create or join group"
          onClick={() => openModal({ kind: 'create-join-group', tab: 'create' })}
        >
          <Plus size={18} />
        </button>
      </div>

      <div className="chat-group-rail-footer">
        <button
          type="button"
          className={`chat-group-button chat-rail-settings${page === 'settings' ? ' is-active' : ''}`}
          aria-label="Settings"
          title="Settings (⌘,)"
          onClick={() => setPage('settings')}
        >
          <Settings size={17} />
        </button>
      </div>
    </nav>
  );
};
