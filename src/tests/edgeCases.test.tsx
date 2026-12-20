import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import type { ChatMessage, MemberRecord } from '../types/ipc';
import * as daemonClient from '../lib/daemonClient';
import { extractInviteTicket } from '../lib/inviteUtils';
import { App } from '../App';
import { AttachmentCard, isSafeLocalMediaUrl } from '../components/chat/AttachmentCard';
import { ChannelSidebar } from '../components/chat/ChannelSidebar';
import { GroupModals } from '../components/chat/GroupModals';
import { MessageComposer } from '../components/chat/MessageComposer';
import { MessageList } from '../components/chat/MessageList';
import { SettingsModal } from '../components/chat/SettingsModal';
import { WelcomeView } from '../components/chat/WelcomeView';
import { useAppStore } from '../store/useAppStore';
import { useChatStore } from '../store/useChatStore';

function makeMember(peerId: string, displayName: string, role: MemberRecord['role'] = 'Member'): MemberRecord {
  return {
    peer_id: peerId,
    x25519_pubkey: 'ab'.repeat(32),
    role,
    joined_at_ms: 1_700_000_000_000,
    revoked: false,
    revoked_at_ms: null,
    devices: [],
    profile: {
      display_name: displayName,
      status: 'Online',
      status_text: null,
      avatar_blob: null,
      banner_blob: null,
      group_nicknames: {},
    },
  };
}

function makeMsg(id: string, authorId: string, content: string, timestampMs: number, channelId = 'ch-1'): ChatMessage {
  return {
    id,
    group_id: 'grp-1',
    channel_id: channelId,
    author_id: authorId,
    content,
    timestamp_ms: timestampMs,
    edited_at_ms: null,
    deleted: false,
    reply_to: null,
    attachments: [],
    link_preview: null,
    reactions: [],
    pinned: false,
  };
}

function seedStore(messages: ChatMessage[] = []) {
  useChatStore.setState({
    ready: true,
    daemonConnected: true,
    activeGroupId: 'grp-1',
    activeChannelId: 'ch-1',
    stageMode: 'text',
    activeModal: null,
    quickSwitcherOpen: false,
    screenShareModalOpen: false,
    groups: [
      {
        id: 'grp-1',
        name: 'Studio Lab',
        description: null,
        icon_blob: null,
        current_epoch: 1,
        member_count: 2,
        unread_count: 0,
        mention_count: 0,
        created_at_ms: 1_700_000_000_000,
      },
    ],
    channelsByGroup: {
      'grp-1': [
        {
          id: 'ch-1',
          group_id: 'grp-1',
          name: 'general',
          topic: 'Main chat',
          kind: 'Text',
          position: 0,
          created_at_ms: 1_700_000_000_000,
          archived: false,
        },
        {
          id: 'ch-2',
          group_id: 'grp-1',
          name: 'clips',
          topic: null,
          kind: 'Text',
          position: 1,
          created_at_ms: 1_700_000_000_000,
          archived: false,
        },
      ],
    },
    membersByGroup: {
      'grp-1': [
        makeMember('peer-me', 'Ian Truong', 'Owner'),
        makeMember('peer-maya', 'Maya Chen', 'Admin'),
      ],
    },
    emotesByGroup: { 'grp-1': [] },
    messagesByChannel: { 'ch-1': messages, 'ch-2': [] },
    hasMoreByChannel: { 'ch-1': false, 'ch-2': false },
    unreadByChannel: {},
    lastReadMessageIdByChannel: {},
    draftByChannel: {},
    mutedChannelIds: {},
    sendErrorByChannel: {},
    replyToMessage: null,
    editingMessageId: null,
    pendingAttachments: [],
    identity: {
      peer_id: 'peer-me',
      device_id: 'dev-1',
      x25519_pubkey: 'ef'.repeat(32),
      profile: {
        display_name: 'Ian Truong',
        status: 'Online',
        status_text: null,
        avatar_blob: null,
        banner_blob: null,
        group_nicknames: {},
      },
      devices: [],
    },
  });
}

beforeEach(() => {
  localStorage.clear();
  useAppStore.setState({ page: 'home' });
  useChatStore.getState().dispose();
  useChatStore.setState({
    draftByChannel: {},
    mutedChannelIds: {},
    sendErrorByChannel: {},
    daemonConnected: true,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  useChatStore.getState().dispose();
});

describe('Forgiving invite extraction', () => {
  it('extracts clean truongchat://invite/... from noisy text, quotes, newlines, and trailing punctuation', () => {
    const ticket = 'truongchat://invite/v1/grp-lab-abc123?exp=1800000000';
    expect(extractInviteTicket(`Here join us:\n"${ticket}".`)).toBe(ticket);
    expect(extractInviteTicket(`(${ticket})`)).toBe(ticket);
    expect(extractInviteTicket(`  TRUONGCHAT://INVITE/v1/grp-lab-abc123?exp=1800000000! `)).toBe(
      ticket,
    );
    expect(extractInviteTicket('truongchat://invite/12')).toBeNull();
    expect(extractInviteTicket('https://example.com/not-an-invite')).toBeNull();
    expect(extractInviteTicket('')).toBeNull();
  });

  it('auto-extracts messy pasted invites in WelcomeView and GroupModals', async () => {
    const ticket = 'truongchat://invite/v1/night-crew-98765';
    const reqSpy = vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue({
      GroupCreated: {
        id: 'grp-joined',
        name: 'Night Crew',
        description: null,
        icon_blob: null,
        current_epoch: 1,
        member_count: 2,
        unread_count: 0,
        mention_count: 0,
        created_at_ms: 1,
      },
    });

    seedStore([]);
    const { unmount } = render(<WelcomeView />);
    const welcomeInput = screen.getByLabelText('Invite code') as HTMLInputElement;
    fireEvent.paste(welcomeInput, {
      clipboardData: { getData: () => `Join our room: "${ticket}"!` },
    });
    expect(welcomeInput.value).toBe(ticket);
    fireEvent.click(screen.getByRole('button', { name: 'Join Group' }));
    await waitFor(() => {
      expect(reqSpy).toHaveBeenCalledWith({ JoinGroupByTicket: { ticket } });
    });
    unmount();

    reqSpy.mockClear();
    useChatStore.setState({ activeModal: { kind: 'create-join-group', tab: 'join' } });
    render(<GroupModals />);
    const modalInput = screen.getByLabelText('Invite Code') as HTMLInputElement;
    fireEvent.change(modalInput, { target: { value: `yo hop in\n${ticket}.` } });
    fireEvent.click(screen.getByRole('button', { name: 'Join Group' }));
    await waitFor(() => {
      expect(reqSpy).toHaveBeenCalledWith({ JoinGroupByTicket: { ticket } });
    });
  });
});

describe('Per-channel drafts & failed-send retry', () => {
  it('preserves draftByChannel across channel switches', async () => {
    seedStore([]);
    vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue({
      Messages: { messages: [], has_more: false },
    });
    render(<MessageComposer />);

    const generalBox = screen.getByLabelText('Message #general') as HTMLTextAreaElement;
    fireEvent.change(generalBox, { target: { value: 'half typed in general' } });
    expect(useChatStore.getState().draftByChannel['ch-1']).toBe('half typed in general');

    await act(async () => {
      await useChatStore.getState().selectChannel('ch-2');
    });
    await waitFor(() => {
      expect((screen.getByLabelText('Message #clips') as HTMLTextAreaElement).value).toBe('');
    });

    const clipsBox = screen.getByLabelText('Message #clips') as HTMLTextAreaElement;
    fireEvent.change(clipsBox, { target: { value: 'note for clips' } });

    await act(async () => {
      await useChatStore.getState().selectChannel('ch-1');
    });
    await waitFor(() => {
      expect((screen.getByLabelText('Message #general') as HTMLTextAreaElement).value).toBe(
        'half typed in general',
      );
    });
    expect(useChatStore.getState().draftByChannel['ch-2']).toBe('note for clips');
  });

  it('keeps message text and offers Retry / Dismiss when sendMessage fails', async () => {
    seedStore([]);
    const reqSpy = vi
      .spyOn(daemonClient, 'daemonRequest')
      .mockRejectedValueOnce(new Error('Daemon hiccup'))
      .mockResolvedValueOnce({
        MessageSent: makeMsg('m-ok', 'peer-me', 'Important note', Date.now()),
      });

    render(<MessageComposer />);
    const composer = screen.getByLabelText('Message #general') as HTMLTextAreaElement;
    fireEvent.change(composer, { target: { value: 'Important note' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }));

    await waitFor(() => {
      expect(screen.getByRole('alert').textContent).toContain("Couldn't send");
    });
    expect(composer.value).toBe('Important note');
    expect(screen.getByRole('button', { name: 'Retry' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Dismiss' })).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => {
      expect(screen.queryByRole('alert')).toBeNull();
    });
    expect(reqSpy).toHaveBeenCalledTimes(2);
    expect(composer.value).toBe('');
  });
});

describe('Safe ConfirmDialogs & Shift+Click bypass', () => {
  it('opens ConfirmDialog for Delete Message and bypasses confirmation on Shift+Click', async () => {
    seedStore([makeMsg('m1', 'peer-me', 'Delete me carefully', Date.now())]);
    const reqSpy = vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue('Ack');

    render(<MessageList />);
    const deleteBtn = screen.getByRole('button', { name: 'Delete message' });

    // Normal click -> ConfirmDialog opens, nothing deleted yet
    fireEvent.click(deleteBtn);
    const dialog = screen.getByRole('dialog', { name: 'Delete Message' });
    expect(reqSpy).not.toHaveBeenCalled();

    // Escape cancels cleanly without deleting
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.queryByRole('dialog', { name: 'Delete Message' })).toBeNull();
    expect(reqSpy).not.toHaveBeenCalled();

    // Normal click + Confirm deletes
    fireEvent.click(deleteBtn);
    fireEvent.click(within(screen.getByRole('dialog', { name: 'Delete Message' })).getByRole('button', { name: 'Delete' }));
    await waitFor(() => {
      expect(reqSpy).toHaveBeenCalledWith({
        DeleteMessage: { group_id: 'grp-1', channel_id: 'ch-1', message_id: 'm1' },
      });
    });

    // Shift+Click bypasses dialog completely
    reqSpy.mockClear();
    fireEvent.click(deleteBtn, { shiftKey: true });
    expect(screen.queryByRole('dialog', { name: 'Delete Message' })).toBeNull();
    await waitFor(() => {
      expect(reqSpy).toHaveBeenCalledTimes(1);
    });
    void dialog;
  });

  it('opens ConfirmDialog for Leave Group and returns to WelcomeView when leaving last group', async () => {
    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(async (req) => {
      if (req === 'GetStatus') {
        return {
          Status: {
            running: true,
            protocol_version: 1,
            peer_id: 'peer-me',
            device_id: 'dev-1',
            health: 'DirectMesh',
            connected_peers: 1,
            active_groups: 1,
            uptime_secs: 10,
            relay_url: null,
          },
        };
      }
      if (req === 'GetIdentity') {
        return {
          Identity: {
            peer_id: 'peer-me',
            device_id: 'dev-1',
            x25519_pubkey: 'ef'.repeat(32),
            profile: {
              display_name: 'Ian Truong',
              status: 'Online',
              status_text: null,
              avatar_blob: null,
              banner_blob: null,
              group_nicknames: {},
            },
            devices: [],
          },
        };
      }
      if (req === 'ListGroups') {
        return {
          Groups: [
            {
              id: 'grp-only',
              name: 'Only Group',
              description: null,
              icon_blob: null,
              current_epoch: 1,
              member_count: 1,
              unread_count: 0,
              mention_count: 0,
              created_at_ms: 1,
            },
          ],
        };
      }
      if (typeof req === 'object' && 'ListChannels' in req) {
        return {
          Channels: [
            {
              id: 'ch-only',
              group_id: 'grp-only',
              name: 'general',
              topic: null,
              kind: 'Text',
              position: 0,
              created_at_ms: 1,
              archived: false,
            },
          ],
        };
      }
      if (typeof req === 'object' && 'ListMembers' in req) return { Members: [] };
      if (typeof req === 'object' && 'ListCustomEmotes' in req) return { CustomEmotes: [] };
      if (typeof req === 'object' && 'GetVoicePresence' in req) return { VoicePresence: [] };
      if (typeof req === 'object' && 'GetMessages' in req) return { Messages: { messages: [], has_more: false } };
      return 'Ack';
    });

    render(<App />);
    const channelsPane = await waitFor(() => screen.getByLabelText('Channels'));
    await waitFor(() => {
      expect(within(channelsPane).getByRole('button', { name: /Only Group/i })).toBeTruthy();
    });

    fireEvent.click(within(channelsPane).getByRole('button', { name: /Only Group/i }));
    fireEvent.click(screen.getByRole('menuitem', { name: 'Leave Group' }));

    const dialog = screen.getByRole('dialog', { name: 'Leave Group' });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Leave Group' }));

    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'Welcome to TruongChat' })).toBeTruthy();
    });
  });

  it('falls back to remaining text channel when deleting the active channel', async () => {
    seedStore([]);
    vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue({
      Messages: { messages: [], has_more: false },
    });

    render(<ChannelSidebar />);
    const generalBtn = screen.getByRole('button', { name: 'general' });
    fireEvent.contextMenu(generalBtn);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Delete Channel' }));

    const dialog = screen.getByRole('dialog', { name: 'Delete Channel' });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete Channel' }));

    await waitFor(() => {
      expect(useChatStore.getState().activeChannelId).toBe('ch-2');
    });
  });
});

describe('Per-channel Mute Notifications', () => {
  it('toggles Mute Channel via context menu and suppresses unread dot/increments', () => {
    seedStore([]);
    render(<ChannelSidebar />);

    const clipsBtn = screen.getByRole('button', { name: 'clips' });
    fireEvent.contextMenu(clipsBtn);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Mute Channel' }));

    expect(useChatStore.getState().mutedChannelIds['ch-2']).toBe(true);
    expect(within(clipsBtn).getByLabelText('Channel muted')).toBeTruthy();

    // Incoming message on muted channel must NOT raise unread count
    act(() => {
      useChatStore.getState().handleDaemonEvent({
        MessageReceived: makeMsg('m-muted', 'peer-maya', 'Quiet ping', Date.now(), 'ch-2'),
      });
      useChatStore.getState().flushPendingEvents();
    });
    expect(useChatStore.getState().unreadByChannel['ch-2'] ?? 0).toBe(0);
    expect(screen.queryByLabelText('Unread messages')).toBeNull();

    // Unmute restores unread tracking
    fireEvent.contextMenu(clipsBtn);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Unmute Channel' }));
    expect(useChatStore.getState().mutedChannelIds['ch-2']).toBeUndefined();

    act(() => {
      useChatStore.getState().handleDaemonEvent({
        MessageReceived: makeMsg('m-live', 'peer-maya', 'Loud ping', Date.now() + 10, 'ch-2'),
      });
      useChatStore.getState().flushPendingEvents();
    });
    expect(useChatStore.getState().unreadByChannel['ch-2']).toBe(1);
    expect(screen.getByLabelText('Unread messages')).toBeTruthy();
  });
});

describe('Type-anywhere-to-chat, startup skeleton, reconnect pill, and mic test', () => {
  it('focuses composer on printable key when idle and ignores keys while Settings/QuickSwitcher is open', async () => {
    render(<App />);
    await waitFor(() => {
      expect(screen.getByLabelText('Message #general')).toBeTruthy();
    });

    const composer = screen.getByLabelText('Message #general');
    (document.activeElement as HTMLElement | null)?.blur();

    // Open Quick Switcher -> should NOT focus composer
    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
    expect(screen.getByRole('dialog', { name: 'Quick Switcher' })).toBeTruthy();
    fireEvent.keyDown(window, { key: 'a' });
    expect(document.activeElement).not.toBe(composer);

    // Close Quick Switcher, open Settings -> should NOT focus composer
    fireEvent.keyDown(document, { key: 'Escape' });
    act(() => {
      useAppStore.getState().setPage('settings');
    });
    await waitFor(
      () => {
        expect(screen.getByRole('dialog', { name: 'Settings' })).toBeTruthy();
      },
      { timeout: 5000 },
    );
    fireEvent.keyDown(window, { key: 'b' });
    expect(document.activeElement).not.toBe(composer);

    // Return home -> printable key focuses composer!
    act(() => {
      useAppStore.getState().setPage('home');
    });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Settings' })).toBeNull();
    });
    fireEvent.keyDown(window, { key: 'h' });
    expect(document.activeElement).toBe(composer);
  });

  it('shows startup skeleton while ready === false and Reconnecting pill when disconnected', async () => {
    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
      () => new Promise(() => {}), // never resolves during assertion
    );
    render(<App />);
    expect(screen.getByRole('status', { name: 'Loading TruongChat' })).toBeTruthy();
    expect(screen.queryByRole('heading', { name: 'Welcome to TruongChat' })).toBeNull();

    await act(async () => {
      useChatStore.setState({ daemonConnected: false });
    });
    expect(screen.getByText('Reconnecting…')).toBeTruthy();

    await act(async () => {
      useChatStore.setState({ daemonConnected: true });
    });
    expect(screen.queryByText('Reconnecting…')).toBeNull();
  });

  it('renders Test Mic in basic Voice settings and stops tracks on Stop/unmount', async () => {
    const stopTrack = vi.fn();
    const closeCtx = vi.fn().mockResolvedValue(undefined);
    const mockGetUserMedia = vi.fn().mockResolvedValue({
      getTracks: () => [{ stop: stopTrack }],
    });
    const origMediaDevices = navigator.mediaDevices;
    const origAudioContext = window.AudioContext;
    Object.defineProperty(navigator, 'mediaDevices', {
      configurable: true,
      value: { getUserMedia: mockGetUserMedia },
    });
    (window as unknown as { AudioContext: unknown }).AudioContext = class {
      createMediaStreamSource() {
        return { connect: vi.fn() };
      }
      createAnalyser() {
        return {
          fftSize: 256,
          getByteTimeDomainData(arr: Uint8Array) {
            arr.fill(160);
          },
        };
      }
      close = closeCtx;
    };

    try {
      seedStore([]);
      useChatStore.setState({ settingsTab: 'voice' });
      const { unmount } = render(<SettingsModal open={true} onClose={() => {}} />);

      const testBtn = screen.getByRole('button', { name: 'Test Mic' });
      fireEvent.click(testBtn);
      await waitFor(() => {
        expect(screen.getByRole('button', { name: 'Stop Test' })).toBeTruthy();
      });
      expect(mockGetUserMedia).toHaveBeenCalledWith({ audio: true });

      fireEvent.click(screen.getByRole('button', { name: 'Stop Test' }));
      expect(stopTrack).toHaveBeenCalledTimes(1);
      expect(closeCtx).toHaveBeenCalledTimes(1);
      unmount();
    } finally {
      Object.defineProperty(navigator, 'mediaDevices', {
        configurable: true,
        value: origMediaDevices,
      });
      (window as unknown as { AudioContext: unknown }).AudioContext = origAudioContext;
    }
  });
});

describe('Inline safe media previews', () => {
  it('allows safe local video/audio URLs and strictly rejects SVG/data/script URLs', () => {
    expect(isSafeLocalMediaUrl('blob:http://localhost/123')).toBe(true);
    expect(isSafeLocalMediaUrl('http://127.0.0.1:9000/clip.mp4')).toBe(true);
    expect(isSafeLocalMediaUrl('asset://localhost/song.mp3')).toBe(true);
    expect(isSafeLocalMediaUrl('data:video/mp4;base64,AAA=')).toBe(false);
    expect(isSafeLocalMediaUrl('data:image/svg+xml;base64,PHN2Zz4=')).toBe(false);
    expect(isSafeLocalMediaUrl('javascript:alert(1)')).toBe(false);
    expect(isSafeLocalMediaUrl('blob:http://localhost/evil.svg')).toBe(false);

    const { rerender } = render(
      <AttachmentCard
        attachment={{
          blob_hash: 'h1',
          filename: 'highlight.mp4',
          mime_type: 'video/mp4',
          size_bytes: 2048,
          width: 1920,
          height: 1080,
          blurhash: null,
          thumb_blob_hash: null,
          seeder_count: 1,
        }}
        previewUrl="http://127.0.0.1:9123/highlight.mp4"
        onDownload={() => {}}
      />,
    );
    expect(screen.getByLabelText('Video preview: highlight.mp4')).toBeTruthy();

    rerender(
      <AttachmentCard
        attachment={{
          blob_hash: 'h2',
          filename: 'voice.ogg',
          mime_type: 'audio/ogg',
          size_bytes: 512,
          width: null,
          height: null,
          blurhash: null,
          thumb_blob_hash: null,
          seeder_count: 1,
        }}
        previewUrl="blob:http://localhost/voice.ogg"
        onDownload={() => {}}
      />,
    );
    expect(screen.getByLabelText('Audio preview: voice.ogg')).toBeTruthy();

    rerender(
      <AttachmentCard
        attachment={{
          blob_hash: 'h3',
          filename: 'evil.svg',
          mime_type: 'image/svg+xml',
          size_bytes: 100,
          width: null,
          height: null,
          blurhash: null,
          thumb_blob_hash: null,
          seeder_count: 1,
        }}
        previewUrl="data:image/svg+xml;base64,PHN2Zz4="
        onDownload={() => {}}
      />,
    );
    expect(screen.queryByRole('img')).toBeNull();
  });

  it('rejects file://, remote http(s), userinfo spoofing, and blob:data/javascript URLs', () => {
    expect(isSafeLocalMediaUrl('file:///etc/passwd')).toBe(false);
    expect(isSafeLocalMediaUrl('http://evil.example/video.mp4')).toBe(false);
    expect(isSafeLocalMediaUrl('https://evil.example/video.mp4')).toBe(false);
    expect(isSafeLocalMediaUrl('http://127.0.0.1@evil.example/video.mp4')).toBe(false);
    expect(isSafeLocalMediaUrl('https://127.0.0.1:8443/clip.mp4')).toBe(true);
    expect(isSafeLocalMediaUrl('blob:javascript:alert(1)')).toBe(false);
    expect(isSafeLocalMediaUrl('data:text/html,<script>alert(1)</script>')).toBe(false);
  });
});

describe('Cycle 2 adversarial edge-case regressions', () => {
  it('stops resolved MediaStream tracks immediately when modal closes before getUserMedia resolves', async () => {
    let resolveMedia!: (stream: { getTracks: () => Array<{ stop: () => void }> }) => void;
    const stopTrack = vi.fn();
    const pendingPromise = new Promise<{ getTracks: () => Array<{ stop: () => void }> }>((resolve) => {
      resolveMedia = resolve;
    });
    const origMediaDevices = navigator.mediaDevices;
    const origAudioContext = window.AudioContext;
    Object.defineProperty(navigator, 'mediaDevices', {
      configurable: true,
      value: { getUserMedia: vi.fn().mockReturnValue(pendingPromise) },
    });
    (window as unknown as { AudioContext: unknown }).AudioContext = class {
      createMediaStreamSource() {
        return { connect: vi.fn() };
      }
      createAnalyser() {
        return { fftSize: 256, getByteTimeDomainData() {} };
      }
      close = vi.fn().mockResolvedValue(undefined);
    };

    try {
      seedStore([]);
      useChatStore.setState({ settingsTab: 'voice' });
      const { rerender } = render(<SettingsModal open={true} onClose={() => {}} />);

      fireEvent.click(screen.getByRole('button', { name: 'Test Mic' }));
      // Close modal BEFORE getUserMedia resolves!
      rerender(<SettingsModal open={false} onClose={() => {}} />);

      await act(async () => {
        resolveMedia({ getTracks: () => [{ stop: stopTrack }] });
        await pendingPromise;
      });
      expect(stopTrack).toHaveBeenCalledTimes(1);
    } finally {
      Object.defineProperty(navigator, 'mediaDevices', {
        configurable: true,
        value: origMediaDevices,
      });
      (window as unknown as { AudioContext: unknown }).AudioContext = origAudioContext;
    }
  });

  it('debounces draft localStorage writes and caps stored draft count', () => {
    vi.useFakeTimers();
    const setItemSpy = vi.spyOn(Storage.prototype, 'setItem');
    try {
      seedStore([]);
      act(() => {
        useChatStore.getState().setChannelDraft('ch-1', 'a');
        useChatStore.getState().setChannelDraft('ch-1', 'ab');
        useChatStore.getState().setChannelDraft('ch-1', 'abc');
      });
      expect(setItemSpy).not.toHaveBeenCalled();

      act(() => {
        vi.advanceTimersByTime(300);
      });
      expect(setItemSpy).toHaveBeenCalledTimes(1);

      for (let i = 0; i < 65; i += 1) {
        act(() => {
          useChatStore.getState().setChannelDraft(`ch-cap-${i}`, `draft-${i}`);
        });
      }
      act(() => {
        vi.advanceTimersByTime(300);
      });
      const stored = JSON.parse(localStorage.getItem('truongchat.drafts.v1') ?? '{}') as Record<string, string>;
      expect(Object.keys(stored).length).toBeLessThanOrEqual(50);
    } finally {
      vi.useRealTimers();
    }
  });
});
