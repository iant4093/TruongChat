import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import type { ChannelMeta, MemberRecord } from '../types/ipc';
import { App } from '../App';
import { ShortcutsModal } from '../components/chat/ShortcutsModal';
import { VoiceStage } from '../components/chat/VoiceStage';
import { useAppStore } from '../store/useAppStore';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';

const LOCAL_PEER = 'a'.repeat(64);
const GROUP_ID = 'grp-r7';

const TEXT_CHANNELS: ChannelMeta[] = [
  {
    id: 'ch-general',
    group_id: GROUP_ID,
    name: 'general',
    kind: 'Text',
    topic: null,
    position: 0,
    created_at_ms: 1,
    archived: false,
  },
  {
    id: 'ch-builds',
    group_id: GROUP_ID,
    name: 'builds',
    kind: 'Text',
    topic: null,
    position: 1,
    created_at_ms: 2,
    archived: false,
  },
  {
    id: 'ch-voice',
    group_id: GROUP_ID,
    name: 'Lounge',
    kind: 'Voice',
    topic: null,
    position: 2,
    created_at_ms: 3,
    archived: false,
  },
  {
    id: 'ch-random',
    group_id: GROUP_ID,
    name: 'random',
    kind: 'Text',
    topic: null,
    position: 3,
    created_at_ms: 4,
    archived: false,
  },
];

const LOCAL_MEMBER: MemberRecord = {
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
};

function seedStore(overrides?: Partial<ReturnType<typeof useChatStore.getState>>) {
  useAppStore.setState({ page: 'home' });
  useChatStore.setState({
    initialized: true,
    ready: true,
    daemonConnected: true,
    lockStatus: { ...DEFAULT_LOCK_STATUS },
    identity: {
      peer_id: LOCAL_PEER,
      device_id: 'dev-1',
      x25519_pubkey: '1'.repeat(64),
      profile: LOCAL_MEMBER.profile,
      devices: [],
    },
    groups: [
      {
        id: GROUP_ID,
        name: 'Core Crew',
        description: 'Round 7 test group',
        icon_blob: null,
        current_epoch: 1,
        member_count: 1,
        unread_count: 0,
        mention_count: 0,
        created_at_ms: 1,
      },
    ],
    activeGroupId: GROUP_ID,
    activeChannelId: 'ch-general',
    joinedVoiceChannelId: null,
    stageMode: 'text',
    channelsByGroup: { [GROUP_ID]: TEXT_CHANNELS },
    membersByGroup: { [GROUP_ID]: [LOCAL_MEMBER] },
    messagesByChannel: { 'ch-general': [], 'ch-builds': [], 'ch-random': [] },
    voiceByGroup: { [GROUP_ID]: [] },
    activeModal: null,
    quickSwitcherOpen: false,
    shortcutsModalOpen: false,
    screenShareModalOpen: false,
    safetyNumberPeerId: null,
    ...overrides,
  });
}

describe('r7 polish: empty-call invite CTA, Alt+Arrow channel nav, and shortcuts modal', () => {
  beforeEach(() => {
    seedStore();
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it('lists someone who switches voice channels only in the new one', () => {
    const entry = (peer_id: string, channel_id: string) => ({
      peer_id,
      channel_id,
      muted: false,
      deafened: false,
      speaking: false,
      screen_sharing: false,
      screen_fps: null,
      screen_resolution: null,
      joined_at_ms: 1,
    });
    const snap = (channel_id: string, peers: string[]) => ({
      VoicePresenceChanged: {
        group_id: GROUP_ID,
        channel_id,
        participants: peers.map((p) => entry(p, channel_id)),
        active_screen_sharer: null,
        loopback_ws_url: null,
        loopback_ws_token: null,
      },
    });
    act(() => {
      useChatStore.setState({ voiceByGroup: {} });
      useChatStore.getState().handleDaemonEvent(snap('ch-voice', [LOCAL_PEER, 'maya']));
      useChatStore.getState().handleDaemonEvent(snap('ch-music', ['maya']));
    });
    const lists = useChatStore
      .getState()
      .voiceByGroup[GROUP_ID]!.map((v) => [v.channel_id, v.participants.map((p) => p.peer_id)]);
    expect(lists).toEqual([
      ['ch-voice', [LOCAL_PEER]],
      ['ch-music', ['maya']],
    ]);
  });

  it('shows "You\'re the only one here" and Invite Friends button when alone in voice', () => {
    seedStore({
      activeChannelId: 'ch-voice',
      joinedVoiceChannelId: 'ch-voice',
      stageMode: 'voice',
      voiceByGroup: {
        [GROUP_ID]: [
          {
            group_id: GROUP_ID,
            channel_id: 'ch-voice',
            participants: [
              {
                peer_id: LOCAL_PEER,
                channel_id: 'ch-voice',
                muted: false,
                deafened: false,
                speaking: false,
                screen_sharing: false,
                screen_resolution: null,
                screen_fps: null,
                joined_at_ms: 1,
              },
            ],
            active_screen_sharer: null,
            loopback_ws_url: null,
            loopback_ws_token: null,
          },
        ],
      },
    });

    render(<VoiceStage />);
    expect(screen.getByText("You're the only one here")).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /Invite Friends/i }));
    expect(useChatStore.getState().activeModal).toEqual({
      kind: 'invite-ticket',
      groupId: GROUP_ID,
    });
  });

  it('steps through text channels with Alt+ArrowDown/ArrowUp and respects lock/modal guards', () => {
    const selectSpy = vi.fn().mockImplementation(async (channelId: string) => {
      useChatStore.setState({ activeChannelId: channelId });
    });
    const bootstrapSpy = vi.fn().mockResolvedValue(undefined);
    seedStore({ selectChannel: selectSpy, bootstrap: bootstrapSpy });

    render(<App />);

    // Steps forward skipping voice channel: general -> builds -> random -> general
    fireEvent.keyDown(window, { key: 'ArrowDown', altKey: true });
    expect(selectSpy).toHaveBeenLastCalledWith('ch-builds');

    fireEvent.keyDown(window, { key: 'ArrowDown', altKey: true });
    expect(selectSpy).toHaveBeenLastCalledWith('ch-random');

    fireEvent.keyDown(window, { key: 'ArrowUp', altKey: true });
    expect(selectSpy).toHaveBeenLastCalledWith('ch-builds');

    // Guard: ignored when a modal is open
    selectSpy.mockClear();
    act(() => {
      useChatStore.setState({ activeModal: { kind: 'invite-ticket', groupId: GROUP_ID } });
    });
    fireEvent.keyDown(window, { key: 'ArrowDown', altKey: true });
    expect(selectSpy).not.toHaveBeenCalled();

    // Guard: ignored when app is locked
    act(() => {
      useChatStore.setState({
        activeModal: null,
        lockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: true },
      });
    });
    fireEvent.keyDown(window, { key: 'ArrowUp', altKey: true });
    expect(selectSpy).not.toHaveBeenCalled();
  });

  it('documents Alt/Option + Up/Down text channel navigation in ShortcutsModal', () => {
    render(<ShortcutsModal open={true} onClose={vi.fn()} />);
    const row = screen.getByText('Previous / next text channel').closest('.chat-shortcut-row');
    expect(row).toBeTruthy();
    expect(row?.textContent).toContain('↑ / ↓');
  });
});
