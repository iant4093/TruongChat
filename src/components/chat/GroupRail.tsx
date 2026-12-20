import React, { useEffect, useMemo, useState } from 'react';
import { CheckCheck, LogOut, Plus, Settings2, UserPlus } from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import { toast } from '../../store/feedback';
import { ChatContextMenu, type ChatContextMenuEntry } from './ChatContextMenu';
import { ConfirmDialog } from './ConfirmDialog';

function groupInitials(name: string): string {
  const words = name.trim().split(/\s+/).filter(Boolean);
  if (words.length === 0) return 'TC';
  if (words.length === 1) return words[0].slice(0, 2).toUpperCase();
  return `${words[0][0]}${words[1][0]}`.toUpperCase();
}

export const GroupRail: React.FC = () => {
  const groups = useChatStore((s) => s.groups);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const unreadByChannel = useChatStore((s) => s.unreadByChannel);
  const mentionsByChannel = useChatStore((s) => s.mentionsByChannel);
  const lastReadMessageIdByChannel = useChatStore((s) => s.lastReadMessageIdByChannel);
  const locked = useChatStore((s) => s.lockStatus.locked);
  const selectGroup = useChatStore((s) => s.selectGroup);
  const markGroupRead = useChatStore((s) => s.markGroupRead);
  const leaveGroup = useChatStore((s) => s.leaveGroup);
  const openModal = useChatStore((s) => s.openModal);

  const [contextMenu, setContextMenu] = useState<{
    x: number;
    y: number;
    groupId: string;
    name: string;
  } | null>(null);
  const [pendingLeaveGroup, setPendingLeaveGroup] = useState<{
    groupId: string;
    name: string;
  } | null>(null);

  useEffect(() => {
    if (locked) {
      setContextMenu(null);
      setPendingLeaveGroup(null);
    }
  }, [locked]);

  const contextMenuItems = useMemo<ChatContextMenuEntry[]>(() => {
    if (!contextMenu) return [];
    const targetGroup = groups.find((g) => g.id === contextMenu.groupId);
    const channels = channelsByGroup[contextMenu.groupId] ?? [];
    const hasUnread = Boolean(
      (targetGroup && (targetGroup.unread_count > 0 || targetGroup.mention_count > 0)) ||
        channels.some(
          (c) =>
            (unreadByChannel[c.id] ?? 0) > 0 ||
            (mentionsByChannel[c.id] ?? 0) > 0 ||
            lastReadMessageIdByChannel[c.id] != null,
        ),
    );
    const groupName = targetGroup?.name ?? contextMenu.name;

    return [
      {
        label: 'Invite People',
        icon: <UserPlus size={14} />,
        onSelect: () => openModal({ kind: 'invite-ticket', groupId: contextMenu.groupId }),
      },
      {
        label: 'Mark As Read',
        icon: <CheckCheck size={14} />,
        disabled: !hasUnread,
        onSelect: () => {
          markGroupRead(contextMenu.groupId);
          toast.success(`Marked ${groupName} as read`);
        },
      },
      {
        label: 'Group Settings',
        icon: <Settings2 size={14} />,
        onSelect: () => openModal({ kind: 'group-settings', groupId: contextMenu.groupId }),
      },
      { type: 'separator' },
      {
        label: 'Leave Group',
        icon: <LogOut size={14} />,
        danger: true,
        onSelect: () => setPendingLeaveGroup({ groupId: contextMenu.groupId, name: groupName }),
      },
    ];
  }, [
    contextMenu,
    groups,
    channelsByGroup,
    unreadByChannel,
    mentionsByChannel,
    lastReadMessageIdByChannel,
    openModal,
    markGroupRead,
  ]);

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
                title={group.name}
                onClick={() => {
                  void selectGroup(group.id);
                }}
                onContextMenu={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  setContextMenu({
                    x: e.clientX,
                    y: e.clientY,
                    groupId: group.id,
                    name: group.name,
                  });
                }}
              >
                <span>{groupInitials(group.name)}</span>
                {group.mention_count > 0 ? (
                  <span
                    className="chat-rail-badge is-mention"
                    aria-label={`${group.mention_count} mentions`}
                  >
                    {group.mention_count}
                  </span>
                ) : group.unread_count > 0 ? (
                  <span
                    className="chat-rail-badge"
                    aria-label={`${group.unread_count} unread`}
                  >
                    {group.unread_count}
                  </span>
                ) : null}
              </button>
            </div>
          );
        })}

        {groups.length > 0 && <div className="chat-rail-divider" aria-hidden="true" />}

        <button
          type="button"
          className="chat-group-button chat-group-add"
          aria-label="Add a Group"
          title="Add a Group"
          onClick={() => openModal({ kind: 'create-join-group', tab: 'create' })}
        >
          <Plus size={20} />
        </button>
      </div>

      {contextMenu && (
        <ChatContextMenu
          x={contextMenu.x}
          y={contextMenu.y}
          label="Group actions"
          items={contextMenuItems}
          onClose={() => setContextMenu(null)}
        />
      )}

      <ConfirmDialog
        open={pendingLeaveGroup !== null}
        title="Leave Group"
        description={
          pendingLeaveGroup
            ? `Are you sure you want to leave ${pendingLeaveGroup.name}? You'll need a new invite code to rejoin.`
            : ''
        }
        confirmLabel="Leave Group"
        onCancel={() => setPendingLeaveGroup(null)}
        onConfirm={() => {
          const target = pendingLeaveGroup;
          setPendingLeaveGroup(null);
          if (!target) return;
          void leaveGroup(target.groupId).then(() => {
            toast.success(`Left ${target.name}`);
          });
        }}
      />
    </nav>
  );
};
