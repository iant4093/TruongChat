import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import type { ChannelMeta, GroupSummary, MemberRecord } from '../types/ipc';
import { MAX_MESSAGE_BYTES } from '../types/ipc';
import { App } from '../App';
import { MessageComposer } from '../components/chat/MessageComposer';
import * as daemonClient from '../lib/daemonClient';
import { useAppStore } from '../store/useAppStore';
import { DEFAULT_LOCK_STATUS, TYPING_EXPIRY_MS, useChatStore } from '../store/useChatStore';

const LOCAL_PEER = 'a'.repeat(64);
const REMOTE_PEER = 'b'.repeat(64);
const REMOTE_PEER_2 = 'c'.repeat(64);
const GROUP_ID = 'grp-r9';

const CHANNEL_GENERAL: ChannelMeta = {
  id: 'ch-general',
  group_id: GROUP_ID,
  name: 'general',
  kind: 'Text',
  topic: null,
  position: 0,
  created_at_ms: 1,
  archived: false,
};

const GROUP: GroupSummary = {
  id: GROUP_ID,
  name: 'Round 9 Guild',
  description: null,
  icon_blob: null,
  member_count: 3,
  unread_count: 0,
  mention_count: 0,
  current_epoch: 1,
  created_at_ms: 1,
};

const MEMBERS: MemberRecord[] = [
  {
    peer_id: LOCAL_PEER,
    role: 'Owner',
    profile: {
      display_name: 'You',
      status: 'Online',
      status_text: null,
      avatar_blob: null,
      banner_blob: null,
      group_nicknames: {},
    },
    joined_at_ms: 1,
    revoked: false,
    revoked_at_ms: null,
    devices: [],
    x25519_pubkey: '1'.repeat(64),
  },
  {
    peer_id: REMOTE_PEER,
    role: 'Member',
    profile: {
      display_name: 'Alice',
      status: 'Online',
      status_text: null,
      avatar_blob: null,
      banner_blob: null,
      group_nicknames: {},
    },
    joined_at_ms: 2,
    revoked: false,
    revoked_at_ms: null,
    devices: [],
    x25519_pubkey: '2'.repeat(64),
  },
  {
    peer_id: REMOTE_PEER_2,
    role: 'Member',
    profile: {
      display_name: 'Bob',
      status: 'Online',
      status_text: null,
      avatar_blob: null,
      banner_blob: null,
      group_nicknames: {},
    },
    joined_at_ms: 3,
    revoked: false,
    revoked_at_ms: null,
    devices: [],
    x25519_pubkey: '3'.repeat(64),
  },
];

function seedStore(overrides: Partial<ReturnType<typeof useChatStore.getState>> = {}) {
  useAppStore.setState({ page: 'home' });
  useChatStore.setState({
    initialized: true,
    ready: true,
    daemonConnected: true,
    status: {
      running: true,
      protocol_version: 1,
      peer_id: LOCAL_PEER,
      device_id: 'dev-r9',
      health: 'DirectMesh',
      connected_peers: 2,
      active_groups: 1,
      uptime_secs: 10,
      relay_url: null,
    },
    identity: {
      peer_id: LOCAL_PEER,
      device_id: 'dev-r9',
      x25519_pubkey: '1'.repeat(64),
      profile: {
        display_name: 'You',
        status: 'Online',
        status_text: null,
        avatar_blob: null,
        banner_blob: null,
        group_nicknames: {},
      },
      devices: [],
    },
    groups: [GROUP],
    channelsByGroup: { [GROUP_ID]: [CHANNEL_GENERAL] },
    membersByGroup: { [GROUP_ID]: MEMBERS },
    emotesByGroup: {},
    messagesByChannel: { [CHANNEL_GENERAL.id]: [] },
    hasMoreByChannel: {},
    loadingOlderByChannel: {},
    unreadByChannel: {},
    mentionsByChannel: {},
    draftByChannel: {},
    mutedChannelIds: {},
    sendErrorByChannel: {},
    typingByChannel: {},
    activeGroupId: GROUP_ID,
    activeChannelId: CHANNEL_GENERAL.id,
    stageMode: 'text',
    activeModal: null,
    quickSwitcherOpen: false,
    shortcutsModalOpen: false,
    screenShareModalOpen: false,
    safetyNumberPeerId: null,
    pendingAttachments: [],
    replyToMessage: null,
    editingMessageId: null,
    lockStatus: DEFAULT_LOCK_STATUS,
    ...overrides,
  });
}

describe('Round 9 security, reliability & P2P UX edge cases', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    seedStore();
  });

  afterEach(() => {
    useChatStore.getState().dispose();
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  describe('stale typing indicator expiry', () => {
    it('auto-expires stale typers after 6 seconds and refreshes window on repeat events', () => {
      vi.useFakeTimers();
      vi.setSystemTime(new Date('2026-12-20T12:00:00Z'));

      const store = useChatStore.getState();
      act(() => {
        store.handleDaemonEvent({
          TypingChanged: {
            group_id: GROUP_ID,
            channel_id: CHANNEL_GENERAL.id,
            peer_id: REMOTE_PEER,
            is_typing: true,
          },
        });
      });
      expect(useChatStore.getState().typingByChannel[CHANNEL_GENERAL.id]).toEqual([REMOTE_PEER]);

      // Still active before 6s.
      act(() => {
        vi.advanceTimersByTime(TYPING_EXPIRY_MS - 1_000);
      });
      expect(useChatStore.getState().typingByChannel[CHANNEL_GENERAL.id]).toEqual([REMOTE_PEER]);

      // Refresh typing timestamp; should extend expiry by another 6s.
      act(() => {
        useChatStore.getState().handleDaemonEvent({
          TypingChanged: {
            group_id: GROUP_ID,
            channel_id: CHANNEL_GENERAL.id,
            peer_id: REMOTE_PEER,
            is_typing: true,
          },
        });
        vi.advanceTimersByTime(2_000);
      });
      expect(useChatStore.getState().typingByChannel[CHANNEL_GENERAL.id]).toEqual([REMOTE_PEER]);

      // Expires once full 6s elapses after last typing event.
      act(() => {
        vi.advanceTimersByTime(TYPING_EXPIRY_MS - 2_000);
      });
      expect(useChatStore.getState().typingByChannel[CHANNEL_GENERAL.id]).toEqual([]);
    });

    it('clears pending typing expiry timer on dispose() and expires multiple peers independently', () => {
      vi.useFakeTimers();
      vi.setSystemTime(new Date('2026-12-20T12:00:00Z'));

      act(() => {
        useChatStore.getState().handleDaemonEvent({
          TypingChanged: {
            group_id: GROUP_ID,
            channel_id: CHANNEL_GENERAL.id,
            peer_id: REMOTE_PEER,
            is_typing: true,
          },
        });
      });
      act(() => {
        vi.advanceTimersByTime(2_000);
        useChatStore.getState().handleDaemonEvent({
          TypingChanged: {
            group_id: GROUP_ID,
            channel_id: CHANNEL_GENERAL.id,
            peer_id: REMOTE_PEER_2,
            is_typing: true,
          },
        });
      });
      expect(useChatStore.getState().typingByChannel[CHANNEL_GENERAL.id]).toEqual([
        REMOTE_PEER,
        REMOTE_PEER_2,
      ]);

      // After +4s more (6s total for Alice, 4s for Bob), only Alice expires.
      act(() => {
        vi.advanceTimersByTime(4_000);
      });
      expect(useChatStore.getState().typingByChannel[CHANNEL_GENERAL.id]).toEqual([REMOTE_PEER_2]);

      // Dispose clears the remaining timer cleanly.
      act(() => {
        useChatStore.getState().dispose();
      });
      expect(vi.getTimerCount()).toBe(0);
    });

    it('clears typing state and cancels expiry timer on lockApp() and ignores typing while locked', async () => {
      vi.useFakeTimers();
      vi.setSystemTime(new Date('2026-12-20T12:00:00Z'));

      seedStore({
        lockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: false },
      });
      vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue({
        LockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: true },
      });

      act(() => {
        useChatStore.getState().handleDaemonEvent({
          TypingChanged: {
            group_id: GROUP_ID,
            channel_id: CHANNEL_GENERAL.id,
            peer_id: REMOTE_PEER,
            is_typing: true,
          },
        });
      });
      expect(useChatStore.getState().typingByChannel[CHANNEL_GENERAL.id]).toEqual([REMOTE_PEER]);
      expect(vi.getTimerCount()).toBe(1);

      await act(async () => {
        const res = await useChatStore.getState().lockApp();
        expect(res.ok).toBe(true);
      });
      expect(useChatStore.getState().typingByChannel).toEqual({});
      expect(vi.getTimerCount()).toBe(0);

      // Events arriving while locked do not re-arm typing indicators or timers.
      act(() => {
        useChatStore.getState().handleDaemonEvent({
          TypingChanged: {
            group_id: GROUP_ID,
            channel_id: CHANNEL_GENERAL.id,
            peer_id: REMOTE_PEER_2,
            is_typing: true,
          },
        });
      });
      expect(useChatStore.getState().typingByChannel).toEqual({});
      expect(vi.getTimerCount()).toBe(0);
    });
  });

  describe('MessageComposer over-limit UTF-8 send guard', () => {
    it('disables Send button, blocks Enter send, and displays plain-English over-limit byte count', () => {
      const sendSpy = vi.fn().mockResolvedValue({ ok: true });
      seedStore({ sendMessage: sendSpy });

      render(<MessageComposer />);
      const textarea = screen.getByLabelText('Message #general');
      const sendBtn = screen.getByRole('button', { name: 'Send message' }) as HTMLButtonElement;

      // ASCII message 116 bytes over 16,384.
      fireEvent.change(textarea, { target: { value: 'a'.repeat(MAX_MESSAGE_BYTES + 116) } });
      expect(sendBtn.disabled).toBe(true);
      expect(screen.getByTestId('composer-char-count').textContent).toBe(
        'Message too long (116 bytes over limit)',
      );

      fireEvent.keyDown(textarea, { key: 'Enter' });
      fireEvent.click(sendBtn);
      expect(sendSpy).not.toHaveBeenCalled();

      // Multi-byte emoji: 4,097 × 4 bytes = 16,388 UTF-8 bytes (4 bytes over limit) while UTF-16 length is only 8,194.
      fireEvent.change(textarea, { target: { value: '😀'.repeat(4_097) } });
      expect(sendBtn.disabled).toBe(true);
      expect(screen.getByTestId('composer-char-count').textContent).toBe(
        'Message too long (4 bytes over limit)',
      );

      fireEvent.keyDown(textarea, { key: 'Enter' });
      fireEvent.click(sendBtn);
      expect(sendSpy).not.toHaveBeenCalled();

      // Back to exactly 16,384 bytes: Send re-enabled.
      fireEvent.change(textarea, { target: { value: 'a'.repeat(MAX_MESSAGE_BYTES) } });
      expect(sendBtn.disabled).toBe(false);
    });
  });

  describe('Cmd/Ctrl + , Settings shortcut', () => {
    it('opens Settings when unlocked and is blocked while locked', async () => {
      vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockResolvedValue(() => {});
      vi.spyOn(daemonClient, 'getDaemonStatus').mockResolvedValue({
        running: true,
        protocol_version: 1,
        peer_id: LOCAL_PEER,
        device_id: 'dev-r9',
        health: 'DirectMesh',
        connected_peers: 2,
        active_groups: 1,
        uptime_secs: 10,
        relay_url: null,
      });
      vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue({
        LockStatus: DEFAULT_LOCK_STATUS,
      });

      seedStore({
        bootstrap: async () => {},
        quickSwitcherOpen: true,
        shortcutsModalOpen: true,
      });

      render(<App />);
      expect(useAppStore.getState().page).toBe('home');

      // Cmd+, opens Settings and dismisses quick switcher / shortcuts modals.
      fireEvent.keyDown(window, { key: ',', metaKey: true });
      expect(useAppStore.getState().page).toBe('settings');
      expect(useChatStore.getState().quickSwitcherOpen).toBe(false);
      expect(useChatStore.getState().shortcutsModalOpen).toBe(false);

      // Ctrl+, also opens Settings.
      act(() => {
        useAppStore.getState().setPage('home');
      });
      fireEvent.keyDown(window, { key: ',', ctrlKey: true });
      expect(useAppStore.getState().page).toBe('settings');

      // Locked state blocks Cmd/Ctrl + , completely.
      act(() => {
        useAppStore.getState().setPage('home');
        useChatStore.setState({
          lockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: true },
        });
      });
      fireEvent.keyDown(window, { key: ',', metaKey: true });
      fireEvent.keyDown(window, { key: ',', ctrlKey: true });
      expect(useAppStore.getState().page).toBe('home');
    });
  });
});
