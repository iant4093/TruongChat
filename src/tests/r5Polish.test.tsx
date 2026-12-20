import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import type { AudioDeviceInfo, ChatMessage, MemberRecord, VoiceConfig } from '../types/ipc';
import * as daemonClient from '../lib/daemonClient';
import { MessageContent } from '../components/chat/MessageContent';
import { ChannelSidebar } from '../components/chat/ChannelSidebar';
import { MessageList } from '../components/chat/MessageList';
import { Titlebar } from '../components/chat/Titlebar';
import { GroupModals } from '../components/chat/GroupModals';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';

const LOCAL_PEER = 'a'.repeat(64);
const OTHER_PEER = 'b'.repeat(64);

const BASE_VOICE_CONFIG: VoiceConfig = {
  input_device_id: 'mic-1',
  output_device_id: 'spk-1',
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

const AUDIO_DEVICES: AudioDeviceInfo[] = [
  {
    id: 'mic-1',
    name: 'Built-in Mic',
    is_input: true,
    is_default: true,
    is_bluetooth_hfp: false,
    sample_rate_hz: 48000,
    channels: 1,
  },
  {
    id: 'mic-2',
    name: 'Shure MV7 USB',
    is_input: true,
    is_default: false,
    is_bluetooth_hfp: false,
    sample_rate_hz: 48000,
    channels: 1,
  },
  {
    id: 'spk-1',
    name: 'Studio Monitors',
    is_input: false,
    is_default: true,
    is_bluetooth_hfp: false,
    sample_rate_hz: 48000,
    channels: 2,
  },
  {
    id: 'spk-2',
    name: 'Headphones Pro',
    is_input: false,
    is_default: false,
    is_bluetooth_hfp: false,
    sample_rate_hz: 48000,
    channels: 2,
  },
];

function makeMsg(id: string, content: string, timestampMs: number, authorId = OTHER_PEER): ChatMessage {
  return {
    id,
    group_id: 'grp-r5',
    channel_id: 'ch-r5',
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
        display_name: 'Maya',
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
        id: 'grp-r5',
        name: 'Design Room',
        description: 'Weekly demos and feedback',
        icon_blob: null,
        current_epoch: 1,
        member_count: 2,
        unread_count: 0,
        mention_count: 0,
        created_at_ms: 1,
      },
    ],
    channelsByGroup: {
      'grp-r5': [
        {
          id: 'ch-r5',
          group_id: 'grp-r5',
          name: 'general',
          topic: 'Daily notes and quick shipping updates',
          kind: 'Text',
          position: 0,
          created_at_ms: 1,
          archived: false,
        },
      ],
    },
    membersByGroup: { 'grp-r5': members },
    emotesByGroup: { 'grp-r5': [] },
    messagesByChannel: { 'ch-r5': [] },
    hasMoreByChannel: { 'ch-r5': false },
    unreadByChannel: { 'ch-r5': 0 },
    mentionsByChannel: { 'ch-r5': 0 },
    lastReadMessageIdByChannel: {},
    activeGroupId: 'grp-r5',
    activeChannelId: 'ch-r5',
    activeModal: null,
    audioDevices: AUDIO_DEVICES,
    voiceConfig: { ...BASE_VOICE_CONFIG },
    ...overrides,
  });
}

describe('Round 5 UX Polish', () => {
  beforeEach(() => {
    useChatStore.getState().dispose();
    seedStore();
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('code block renders language pill, copies raw code safely, and flips Copy to Copied! for 1.5s', async () => {
    vi.useFakeTimers();
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText },
      configurable: true,
    });

    const rawCode = 'fn main() {\n  println!("<script>alert(1)</script>");\n}';
    const { container } = render(
      <MessageContent
        content={`\`\`\`rust\n${rawCode}\n\`\`\``}
        customEmotes={[]}
        linkPreview={null}
      />,
    );

    // Language pill rendered safely; no raw <script> element injected.
    expect(screen.getByText('rust')).toBeTruthy();
    expect(container.querySelector('script')).toBeNull();

    const copyBtn = screen.getByRole('button', { name: 'Copy code block' });
    await act(async () => {
      fireEvent.click(copyBtn);
    });

    expect(writeText).toHaveBeenCalledWith(rawCode);
    expect(screen.getByRole('button', { name: 'Copied code block' }).textContent).toContain(
      'Copied!',
    );

    act(() => {
      vi.advanceTimersByTime(1500);
    });
    expect(screen.getByRole('button', { name: 'Copy code block' }).textContent).toContain('Copy');
  });

  it('code block falls back to "code" label when no language fence is provided', () => {
    render(
      <MessageContent
        content={'```\nplain line\n```'}
        customEmotes={[]}
        linkPreview={null}
      />,
    );
    expect(screen.getByText('code')).toBeTruthy();
  });

  it('right-clicking Mic opens Input Device switcher, switches device, and Escape restores focus', async () => {
    const reqSpy = vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(async (req) => {
      if (typeof req === 'object' && 'UpdateVoiceConfig' in req) {
        return { VoiceConfig: req.UpdateVoiceConfig };
      }
      return 'Ack';
    });

    render(<ChannelSidebar />);

    const micBtn = screen.getByRole('button', { name: 'Mute microphone' });
    fireEvent.contextMenu(micBtn);

    const dialog = await screen.findByRole('dialog', { name: 'Input devices' });
    const builtIn = within(dialog).getByRole('radio', { name: 'Built-in Mic' });
    const shure = within(dialog).getByRole('radio', { name: 'Shure MV7 USB' });
    expect(builtIn.getAttribute('aria-checked')).toBe('true');
    expect(shure.getAttribute('aria-checked')).toBe('false');

    // Escape closes and restores focus to the Mic button.
    fireEvent.keyDown(document, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Input devices' })).toBeNull();
    });
    expect(document.activeElement).toBe(micBtn);

    // Reopen and switch to Shure MV7 USB.
    fireEvent.contextMenu(micBtn);
    const reopened = await screen.findByRole('dialog', { name: 'Input devices' });
    fireEvent.click(within(reopened).getByRole('radio', { name: 'Shure MV7 USB' }));

    await waitFor(() => {
      expect(useChatStore.getState().voiceConfig?.input_device_id).toBe('mic-2');
      expect(reqSpy).toHaveBeenCalledWith({
        UpdateVoiceConfig: expect.objectContaining({ input_device_id: 'mic-2' }),
      });
    });
    expect(screen.queryByRole('dialog', { name: 'Input devices' })).toBeNull();
    expect(document.activeElement).toBe(micBtn);
  });

  it('right-clicking Deafen opens Output Device switcher, switches output, and auto-closes on lock', async () => {
    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(async (req) => {
      if (typeof req === 'object' && 'UpdateVoiceConfig' in req) {
        return { VoiceConfig: req.UpdateVoiceConfig };
      }
      return 'Ack';
    });

    render(<ChannelSidebar />);

    const deafenBtn = screen.getByRole('button', { name: 'Deafen audio' });
    fireEvent.contextMenu(deafenBtn);

    const dialog = await screen.findByRole('dialog', { name: 'Output devices' });
    fireEvent.click(within(dialog).getByRole('radio', { name: 'Headphones Pro' }));

    await waitFor(() => {
      expect(useChatStore.getState().voiceConfig?.output_device_id).toBe('spk-2');
    });

    // Reopen and verify lock auto-closes the popover.
    fireEvent.contextMenu(deafenBtn);
    await screen.findByRole('dialog', { name: 'Output devices' });
    act(() => {
      useChatStore.setState((s) => ({
        lockStatus: { ...s.lockStatus, enabled: true, locked: true },
      }));
    });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Output devices' })).toBeNull();
    });
  });

  it('shows slim top unread banner with count and dismisses cleanly on Mark as Read', () => {
    const base = Date.now() - 60_000;
    const msgs = [
      makeMsg('m1', 'old read message', base),
      makeMsg('m2', 'first unread', base + 1000),
      makeMsg('m3', 'second unread', base + 2000),
    ];
    seedStore({
      messagesByChannel: { 'ch-r5': msgs },
      unreadByChannel: { 'ch-r5': 2 },
      lastReadMessageIdByChannel: { 'ch-r5': 'm1' },
    });

    render(<MessageList />);

    const banner = screen.getByRole('status');
    expect(banner.textContent).toContain('2 unread messages');

    fireEvent.click(within(banner).getByRole('button', { name: 'Mark as Read' }));
    expect(useChatStore.getState().unreadByChannel['ch-r5']).toBe(0);
    expect(useChatStore.getState().lastReadMessageIdByChannel['ch-r5']).toBeNull();
    expect(screen.queryByText('2 unread messages')).toBeNull();
  });

  it('renders channel topic with hover tooltip in Titlebar and group description in Group Settings', () => {
    seedStore({
      activeModal: { kind: 'group-settings', groupId: 'grp-r5' },
    });

    render(
      <>
        <Titlebar inTauri={false} windowsCaption={false} onJumpToMessage={() => {}} />
        <GroupModals />
      </>,
    );

    const topicEl = screen.getByText('Daily notes and quick shipping updates');
    expect(topicEl.getAttribute('title')).toBe('Daily notes and quick shipping updates');
    expect(screen.getByText('Weekly demos and feedback')).toBeTruthy();
  });
});
