import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import type { AudioDeviceInfo, ChatMessage, MemberRecord, VoiceConfig } from '../types/ipc';
import * as daemonClient from '../lib/daemonClient';
import { popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { GroupRail } from '../components/chat/GroupRail';
import { MessageList } from '../components/chat/MessageList';
import { Titlebar } from '../components/chat/Titlebar';
import { SearchDrawer } from '../components/chat/SearchDrawer';
import { useFeedback } from '../store/feedback';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';

const LOCAL_PEER = 'a'.repeat(64);
const OTHER_PEER = 'b'.repeat(64);

const BASE_VOICE_CONFIG: VoiceConfig = {
  input_device_id: 'mic-usb',
  output_device_id: 'spk-studio',
  input_gain: 1.0,
  output_gain: 1.0,
  bitrate_kbps: 96,
  stereo_music_mode: false,
  noise_suppression: 'RnNoise',
  echo_cancellation: true,
  ptt_enabled: false,
  ptt_keybind: 'Space',
  duck_screen_share_pct: 35,
};

const MIC_BUILTIN: AudioDeviceInfo = {
  id: 'mic-builtin',
  name: 'Built-in Mic',
  is_input: true,
  is_default: true,
  is_bluetooth_hfp: false,
  sample_rate_hz: 48000,
  channels: 1,
};

const MIC_USB: AudioDeviceInfo = {
  id: 'mic-usb',
  name: 'USB Condenser Mic',
  is_input: true,
  is_default: false,
  is_bluetooth_hfp: false,
  sample_rate_hz: 48000,
  channels: 1,
};

const SPK_DEFAULT: AudioDeviceInfo = {
  id: 'spk-default',
  name: 'Built-in Speakers',
  is_input: false,
  is_default: true,
  is_bluetooth_hfp: false,
  sample_rate_hz: 48000,
  channels: 2,
};

const SPK_STUDIO: AudioDeviceInfo = {
  id: 'spk-studio',
  name: 'Studio Headphones',
  is_input: false,
  is_default: false,
  is_bluetooth_hfp: false,
  sample_rate_hz: 48000,
  channels: 2,
};

function makeMsg(
  id: string,
  content: string,
  timestampMs: number,
  authorId = OTHER_PEER,
): ChatMessage {
  return {
    id,
    group_id: 'grp-r6',
    channel_id: 'ch-r6',
    author_id: authorId,
    timestamp_ms: timestampMs,
    content,
    edited_at_ms: null,
    deleted: false,
    reply_to: null,
    attachments: [],
    link_preview: null,
    reactions: [],
    pinned: false,
  };
}

function seedStore(overrides?: Partial<ReturnType<typeof useChatStore.getState>>) {
  const members: MemberRecord[] = [
    {
      peer_id: LOCAL_PEER,
      x25519_pubkey: '1'.repeat(64),
      role: 'Owner',
      profile: {
        display_name: 'Alex',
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
    },
    {
      peer_id: OTHER_PEER,
      x25519_pubkey: '2'.repeat(64),
      role: 'Member',
      profile: {
        display_name: 'Jordan',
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
    },
  ];

  useChatStore.setState({
    initialized: true,
    ready: true,
    daemonConnected: true,
    lockStatus: { ...DEFAULT_LOCK_STATUS },
    identity: {
      peer_id: LOCAL_PEER,
      device_id: 'dev-1',
      x25519_pubkey: '1'.repeat(64),
      profile: members[0].profile,
      devices: [],
    },
    groups: [
      {
        id: 'grp-r6',
        name: 'Core Crew',
        description: 'Round 6 test group',
        icon_blob: null,
        current_epoch: 1,
        member_count: 2,
        unread_count: 3,
        mention_count: 1,
        created_at_ms: 1000,
      },
    ],
    activeGroupId: 'grp-r6',
    activeChannelId: 'ch-r6',
    channelsByGroup: {
      'grp-r6': [
        {
          id: 'ch-r6',
          group_id: 'grp-r6',
          name: 'general',
          topic: 'Main chat',
          kind: 'Text',
          position: 0,
          created_at_ms: 1000,
          archived: false,
        },
        {
          id: 'ch-r6-2',
          group_id: 'grp-r6',
          name: 'design',
          topic: null,
          kind: 'Text',
          position: 1,
          created_at_ms: 1001,
          archived: false,
        },
      ],
    },
    membersByGroup: { 'grp-r6': members },
    emotesByGroup: { 'grp-r6': [] },
    messagesByChannel: { 'ch-r6': [], 'ch-r6-2': [] },
    hasMoreByChannel: { 'ch-r6': false, 'ch-r6-2': false },
    loadingOlderByChannel: {},
    unreadByChannel: { 'ch-r6': 1, 'ch-r6-2': 2 },
    mentionsByChannel: { 'ch-r6': 1 },
    lastReadMessageIdByChannel: { 'ch-r6': 'm-0' },
    activeModal: null,
    searchQuery: '',
    searchOpen: false,
    searchLoading: false,
    searchResults: [],
    audioDevices: [MIC_BUILTIN, MIC_USB, SPK_DEFAULT, SPK_STUDIO],
    voiceConfig: { ...BASE_VOICE_CONFIG },
    ...overrides,
  });
}

describe('Round 6 UI Polish', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    useFeedback.getState().clearAll();
    seedStore();
  });

  afterEach(() => {
    cleanup();
    useFeedback.getState().clearAll();
  });

  it('opens group context menu on right-click in GroupRail and clears unreads via Mark As Read', () => {
    render(<GroupRail />);

    const groupBtn = screen.getByRole('button', { name: 'Core Crew' });
    fireEvent.contextMenu(groupBtn, { clientX: 48, clientY: 72 });

    const menu = screen.getByRole('menu', { name: 'Group actions' });
    expect(within(menu).getByRole('menuitem', { name: 'Invite People' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Mark As Read' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Group Settings' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Leave Group' })).toBeTruthy();

    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Mark As Read' }));

    const state = useChatStore.getState();
    expect(state.groups[0].unread_count).toBe(0);
    expect(state.groups[0].mention_count).toBe(0);
    expect(state.unreadByChannel['ch-r6']).toBe(0);
    expect(state.unreadByChannel['ch-r6-2']).toBe(0);
    expect(state.mentionsByChannel['ch-r6']).toBe(0);
    expect(screen.queryByRole('menu', { name: 'Group actions' })).toBeNull();
  });

  it('wires Invite People, Group Settings, Leave Group confirmation, and lock auto-close in GroupRail', async () => {
    const reqSpy = vi
      .spyOn(daemonClient, 'daemonRequest')
      .mockResolvedValue('Ok' as never);

    render(<GroupRail />);
    const groupBtn = screen.getByRole('button', { name: 'Core Crew' });

    // Invite People opens invite-ticket modal
    fireEvent.contextMenu(groupBtn);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Invite People' }));
    expect(useChatStore.getState().activeModal).toEqual({
      kind: 'invite-ticket',
      groupId: 'grp-r6',
    });

    // Group Settings opens group-settings modal
    fireEvent.contextMenu(groupBtn);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Group Settings' }));
    expect(useChatStore.getState().activeModal).toEqual({
      kind: 'group-settings',
      groupId: 'grp-r6',
    });

    // Leave Group requires ConfirmDialog before leaving
    fireEvent.contextMenu(groupBtn);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Leave Group' }));
    const dialog = screen.getByRole('dialog', { name: 'Leave Group' });
    expect(reqSpy).not.toHaveBeenCalled();

    fireEvent.click(within(dialog).getByRole('button', { name: 'Leave Group' }));
    await waitFor(() => {
      expect(reqSpy).toHaveBeenCalledWith({ LeaveGroup: { group_id: 'grp-r6' } });
      expect(useChatStore.getState().groups).toHaveLength(0);
    });

    // Re-seed group and verify auto-close on lock
    act(() => {
      seedStore();
    });
    fireEvent.contextMenu(screen.getByRole('button', { name: 'Core Crew' }));
    expect(screen.getByRole('menu', { name: 'Group actions' })).toBeTruthy();

    // Pressing Escape closes the context menu via escapeStack
    fireEvent.keyDown(document, { key: 'Escape', bubbles: true, cancelable: true });
    expect(screen.queryByRole('menu', { name: 'Group actions' })).toBeNull();

    // Re-open and verify auto-close on lock
    fireEvent.contextMenu(screen.getByRole('button', { name: 'Core Crew' }));
    expect(screen.getByRole('menu', { name: 'Group actions' })).toBeTruthy();

    act(() => {
      useChatStore.setState((s) => ({
        lockStatus: { ...s.lockStatus, locked: true },
      }));
    });
    await waitFor(() => {
      expect(screen.queryByRole('menu', { name: 'Group actions' })).toBeNull();
    });
  });

  it('exposes full localized date/time title tooltips on primary and grouped message timestamps', () => {
    const t1 = Date.UTC(2026, 11, 20, 23, 4, 12);
    const t2 = t1 + 30_000;
    const expectedFull = (ms: number) =>
      new Date(ms).toLocaleString(undefined, {
        weekday: 'long',
        month: 'long',
        day: 'numeric',
        year: 'numeric',
        hour: 'numeric',
        minute: '2-digit',
        second: '2-digit',
      });

    seedStore({
      lastReadMessageIdByChannel: {},
      messagesByChannel: {
        'ch-r6': [makeMsg('m-1', 'First message', t1), makeMsg('m-2', 'Grouped follow-up', t2)],
      },
    });

    const { container } = render(<MessageList />);
    const primaryTime = container.querySelector('.chat-message-time');
    const gutterTime = container.querySelector('.chat-message-gutter-time');

    expect(primaryTime?.getAttribute('title')).toBe(expectedFull(t1));
    expect(gutterTime?.getAttribute('title')).toBe(expectedFull(t2));
  });

  it('closes SearchDrawer cleanly on Escape without leaking and respects escapeStack', () => {
    const windowEscapeSpy = vi.fn();
    window.addEventListener('keydown', windowEscapeSpy);

    try {
      seedStore({
        searchQuery: 'nonexistent',
        searchOpen: true,
        searchLoading: false,
        searchResults: [],
      });

      render(
        <>
          <Titlebar inTauri={false} windowsCaption={false} onJumpToMessage={vi.fn()} />
          <SearchDrawer onJumpToMessage={vi.fn()} />
        </>,
      );

      expect(screen.getByText('No messages matched your search.')).toBeTruthy();

      const input = screen.getByLabelText('Search messages') as HTMLInputElement;
      input.focus();
      expect(document.activeElement).toBe(input);

      // A newer escape layer on top prevents SearchDrawer from closing first.
      const modalToken = pushEscapeLayer();
      fireEvent.keyDown(input, { key: 'Escape', bubbles: true, cancelable: true });
      expect(useChatStore.getState().searchOpen).toBe(true);
      popEscapeLayer(modalToken);

      // With SearchDrawer on top of escapeStack, Escape clears, closes, blurs, and stops propagation.
      windowEscapeSpy.mockClear();
      fireEvent.keyDown(input, { key: 'Escape', bubbles: true, cancelable: true });
      expect(useChatStore.getState().searchOpen).toBe(false);
      expect(useChatStore.getState().searchQuery).toBe('');
      expect(document.activeElement).not.toBe(input);
      expect(screen.queryByRole('region', { name: 'Search results' })).toBeNull();
      expect(windowEscapeSpy).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener('keydown', windowEscapeSpy);
    }
  });

  it('handles AudioDeviceChanged hot-swap fallback to system default with a single subtle toast', () => {
    // 1) Active devices still present -> update list silently, preserve selected IDs.
    act(() => {
      useChatStore.getState().handleDaemonEvent({
        AudioDeviceChanged: [MIC_BUILTIN, MIC_USB, SPK_DEFAULT, SPK_STUDIO],
      });
    });
    expect(useChatStore.getState().voiceConfig?.input_device_id).toBe('mic-usb');
    expect(useChatStore.getState().voiceConfig?.output_device_id).toBe('spk-studio');
    expect(useFeedback.getState().toasts).toHaveLength(0);

    // 2) Active mic disconnected -> clear input_device_id to null, keep output_device_id, one toast.
    act(() => {
      useChatStore.getState().handleDaemonEvent({
        AudioDeviceChanged: [MIC_BUILTIN, SPK_DEFAULT, SPK_STUDIO],
      });
    });
    expect(useChatStore.getState().audioDevices).toEqual([MIC_BUILTIN, SPK_DEFAULT, SPK_STUDIO]);
    expect(useChatStore.getState().voiceConfig?.input_device_id).toBeNull();
    expect(useChatStore.getState().voiceConfig?.output_device_id).toBe('spk-studio');
    expect(useFeedback.getState().toasts).toHaveLength(1);
    expect(useFeedback.getState().toasts[0].message).toBe(
      'Audio device disconnected — switched to system default.',
    );

    // 3) Both input & output disconnected in a single event -> still only ONE toast emitted.
    useFeedback.getState().clearAll();
    useChatStore.setState({ voiceConfig: { ...BASE_VOICE_CONFIG } });
    act(() => {
      useChatStore.getState().handleDaemonEvent({
        AudioDeviceChanged: [MIC_BUILTIN, SPK_DEFAULT],
      });
    });
    expect(useChatStore.getState().voiceConfig?.input_device_id).toBeNull();
    expect(useChatStore.getState().voiceConfig?.output_device_id).toBeNull();
    expect(useFeedback.getState().toasts).toHaveLength(1);
  });
});
