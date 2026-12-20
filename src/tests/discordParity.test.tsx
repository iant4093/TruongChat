import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import type { ChatMessage, MemberRecord } from '../types/ipc';
import * as daemonClient from '../lib/daemonClient';
import { playVoiceSound } from '../lib/voiceSounds';
import { App } from '../App';
import { MessageContent } from '../components/chat/MessageContent';
import { MessageList } from '../components/chat/MessageList';
import { MessageComposer } from '../components/chat/MessageComposer';
import { ImageLightbox } from '../components/chat/ImageLightbox';
import { EmotePicker } from '../components/chat/EmotePicker';
import { SettingsModal } from '../components/chat/SettingsModal';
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

function makeMsg(
  id: string,
  authorId: string,
  content: string,
  timestampMs: number,
  overrides: Partial<ChatMessage> = {},
): ChatMessage {
  return {
    id,
    group_id: 'grp-1',
    channel_id: 'ch-1',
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
    ...overrides,
  };
}

function seedUnitStore(messages: ChatMessage[] = []) {
  useChatStore.setState({
    activeGroupId: 'grp-1',
    activeChannelId: 'ch-1',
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
    emotesByGroup: {
      'grp-1': [
        {
          id: 'em-1',
          group_id: 'grp-1',
          name: 'shipit',
          blob_hash: 'cd'.repeat(32),
          animated: false,
          mime_type: 'image/png',
          uploader_id: 'peer-me',
          created_at_ms: 1_700_000_000_000,
        },
      ],
    },
    messagesByChannel: { 'ch-1': messages },
    hasMoreByChannel: { 'ch-1': false },
    lastReadMessageIdByChannel: {},
    unreadByChannel: {},
    editingMessageId: null,
    replyToMessage: null,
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
      devices: [
        {
          device_id: 'dev-1',
          device_name: 'MacBook Pro',
          platform: 'macOS',
          ed25519_pubkey: 'ef'.repeat(32),
          x25519_pubkey: 'ef'.repeat(32),
          added_at_ms: 1_700_000_000_000,
          last_seen_ms: 1_700_000_000_000,
          revoked: false,
          owner_signature: 'aa'.repeat(64),
        },
      ],
    },
  });
}

beforeEach(() => {
  useAppStore.setState({ page: 'home' });
  useChatStore.getState().dispose();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  useChatStore.getState().dispose();
});

describe('Discord message grouping & date dividers', () => {
  it('groups consecutive same-author messages within 5 min and splits on different author or >5 min', () => {
    const now = new Date();
    const todayBase = new Date(now.getFullYear(), now.getMonth(), now.getDate(), 10, 0, 0).getTime();
    const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1, 23, 50, 0).getTime();

    const msgs = [
      makeMsg('m1', 'peer-maya', 'Yesterday note', yesterday),
      makeMsg('m2', 'peer-maya', 'Morning!', todayBase),
      makeMsg('m3', 'peer-maya', 'Follow up 2 min later', todayBase + 2 * 60_000),
      makeMsg('m4', 'peer-maya', 'After 6 min gap', todayBase + 8 * 60_000),
      makeMsg('m5', 'peer-me', 'Different author reply', todayBase + 9 * 60_000),
    ];

    seedUnitStore(msgs);
    const { container } = render(<MessageList />);

    // Date dividers for Yesterday and Today
    expect(screen.getByRole('separator', { name: 'Yesterday' })).toBeTruthy();
    expect(screen.getByRole('separator', { name: 'Today' })).toBeTruthy();

    const groupedFlag = (id: string) =>
      container.querySelector(`[data-message-id="${id}"]`)?.getAttribute('data-grouped');

    expect(groupedFlag('m1')).toBe('false');
    expect(groupedFlag('m2')).toBe('false'); // New day breaks grouping
    expect(groupedFlag('m3')).toBe('true');  // Same author within 5 min
    expect(groupedFlag('m4')).toBe('false'); // > 5 min gap breaks grouping
    expect(groupedFlag('m5')).toBe('false'); // Different author breaks grouping
  });

  it('renders a NEW unread divider and supports 1-click quick-react & right-click context menu', async () => {
    const now = Date.now();
    const msgs = [
      makeMsg('m1', 'peer-maya', 'Earlier message', now - 10_000),
      makeMsg('m2', 'peer-me', 'My own message', now - 5_000),
    ];
    seedUnitStore(msgs);
    useChatStore.setState({ lastReadMessageIdByChannel: { 'ch-1': 'm1' } });

    const reqSpy = vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue('Ack');
    render(<MessageList />);

    expect(screen.getByRole('separator', { name: 'New messages' })).toBeTruthy();

    const ownRow = screen.getByText('My own message').closest('article')!;
    const quickThumbs = within(ownRow).getByRole('button', { name: 'Quick react 👍' });
    fireEvent.click(quickThumbs);

    await waitFor(() => {
      expect(reqSpy).toHaveBeenCalledWith({
        ToggleReaction: {
          group_id: 'grp-1',
          channel_id: 'ch-1',
          message_id: 'm2',
          emoji: '👍',
          emote_id: null,
        },
      });
    });

    // Right-click opens Discord context menu with own-message actions
    fireEvent.contextMenu(ownRow);
    const menu = screen.getByRole('menu', { name: 'Message actions' });
    expect(within(menu).getByRole('menuitem', { name: 'Reply' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Copy Message' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Pin Message' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Edit Message' })).toBeTruthy();
    expect(within(menu).getByRole('menuitem', { name: 'Delete Message' })).toBeTruthy();
  });
});

describe('Keyboard muscle memory: Quick Switcher, Mute/Deafen, Up Arrow edit', () => {
  it('opens Cmd/Ctrl+K Quick Switcher, filters channels, and switches on Enter', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
    const dialog = screen.getByRole('dialog', { name: 'Quick Switcher' });
    const input = within(dialog).getByLabelText('Where would you like to go?');

    fireEvent.change(input, { target: { value: 'clips' } });
    await waitFor(() => {
      expect(within(dialog).getByRole('option', { name: /clips/i })).toBeTruthy();
    });

    fireEvent.keyDown(input, { key: 'Enter' });

    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Quick Switcher' })).toBeNull();
    });

    const activeChId = useChatStore.getState().activeChannelId;
    const activeGroupId = useChatStore.getState().activeGroupId;
    const activeCh = (useChatStore.getState().channelsByGroup[activeGroupId!] ?? []).find(
      (c) => c.id === activeChId,
    );
    expect(activeCh?.name).toBe('clips-and-builds');
  });

  it('toggles Mute with Cmd/Ctrl+Shift+M and Deafen with Cmd/Ctrl+Shift+D', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    expect(useChatStore.getState().muted).toBe(false);
    fireEvent.keyDown(window, { key: 'M', ctrlKey: true, shiftKey: true });
    await waitFor(() => {
      expect(useChatStore.getState().muted).toBe(true);
    });

    expect(useChatStore.getState().deafened).toBe(false);
    fireEvent.keyDown(window, { key: 'D', ctrlKey: true, shiftKey: true });
    await waitFor(() => {
      expect(useChatStore.getState().deafened).toBe(true);
    });
  });

  it('enters edit mode for the user last message when pressing Up Arrow in empty composer', () => {
    seedUnitStore([
      makeMsg('m1', 'peer-me', 'First mine', 1_700_000_001_000),
      makeMsg('m2', 'peer-maya', 'Maya reply', 1_700_000_002_000),
      makeMsg('m3', 'peer-me', 'Last mine', 1_700_000_003_000),
    ]);

    render(<MessageComposer />);
    const composer = screen.getByLabelText('Message #general');

    fireEvent.keyDown(composer, { key: 'ArrowUp' });
    expect(useChatStore.getState().editingMessageId).toBe('m3');
  });
});

describe('@mention & :emoji autocomplete + mention pill rendering', () => {
  it('shows @ mention and : emoji autocomplete suggestions and inserts on Enter', () => {
    seedUnitStore([]);
    render(<MessageComposer />);
    const composer = screen.getByLabelText('Message #general') as HTMLTextAreaElement;

    // @mention autocomplete
    fireEvent.change(composer, { target: { value: '@Ma', selectionStart: 3 } });
    const mentionList = screen.getByRole('listbox', { name: 'Mention suggestions' });
    expect(within(mentionList).getByRole('option', { name: /Maya Chen/i })).toBeTruthy();

    fireEvent.keyDown(composer, { key: 'Enter' });
    expect(composer.value).toBe('@Maya Chen ');

    // :emoji autocomplete (2+ chars)
    fireEvent.change(composer, { target: { value: 'nice :fi', selectionStart: 8 } });
    const emojiList = screen.getByRole('listbox', { name: 'Emoji suggestions' });
    expect(within(emojiList).getByRole('option', { name: /:fire:/i })).toBeTruthy();

    fireEvent.keyDown(composer, { key: 'Tab' });
    expect(composer.value).toBe('nice 🔥 ');
  });

  it('renders @Display Name tokens as soft accent mention pills', () => {
    const { container } = render(
      <MessageContent
        content="Hey @Maya Chen check this out!"
        customEmotes={[]}
        linkPreview={null}
        mentionNames={['Maya Chen', 'Ian Truong']}
      />,
    );
    const pill = container.querySelector('.chat-mention');
    expect(pill).not.toBeNull();
    expect(pill?.textContent).toBe('@Maya Chen');
  });
});

describe('Settings Basic-vs-Advanced split on every tab', () => {
  it('hides advanced controls by default across My Account, Voice & Video, and Storage', async () => {
    seedUnitStore([]);
    useChatStore.setState({ settingsTab: 'account' });

    render(<SettingsModal open={true} onClose={() => {}} />);

    // My Account: Basic visible (Display Name, Status, Invisible, Avatar), Advanced hidden
    expect(screen.getByLabelText('Display Name')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Invisible' })).toBeTruthy();
    expect(screen.getByRole('button', { name: /Change Avatar/i })).toBeTruthy();
    expect(screen.queryByTestId('account-backup-section')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: /^Advanced$/i }));
    expect(screen.getByTestId('account-backup-section')).toBeTruthy();
    expect(screen.getByText('Encrypted Recovery Backup')).toBeTruthy();

    // Voice & Video: Basic visible (Output volume, Voice Sounds, Standard/Strong/Off), Advanced hidden
    fireEvent.click(screen.getByRole('button', { name: 'Voice & Video' }));
    expect(screen.getByLabelText('Output volume')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Standard' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Strong' })).toBeTruthy();
    expect(screen.getByText('Voice Sounds')).toBeTruthy();
    expect(screen.queryByTestId('advanced-audio-section')).toBeNull();
    expect(screen.queryByLabelText('Audio bitrate kbps')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: /^Advanced$/i }));
    expect(screen.getByTestId('advanced-audio-section')).toBeTruthy();
    expect(screen.getByLabelText('Audio bitrate kbps')).toBeTruthy();
    expect(screen.getByText('Echo Cancellation')).toBeTruthy();

    // Appearance: ThemePicker + Cozy/Compact density
    fireEvent.click(screen.getByRole('button', { name: 'Appearance' }));
    expect(screen.getByRole('radiogroup', { name: 'Theme' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Cozy' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Compact' })).toBeTruthy();

    // Storage: Basic single Clear Cache button visible, Max Cache GB Limit hidden
    fireEvent.click(screen.getByRole('button', { name: 'Storage' }));
    expect(screen.getByRole('button', { name: /Clear Cache/i })).toBeTruthy();
    expect(screen.queryByTestId('storage-advanced-section')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: /^Advanced$/i }));
    expect(screen.getByTestId('storage-advanced-section')).toBeTruthy();
    expect(screen.getByLabelText(/Studio Lab media cache limit GB/i)).toBeTruthy();

    // Flush async SettingsModal effects (version/audio/storage loads) inside act.
    await act(async () => {
      await Promise.resolve();
    });
  });
});

describe('ImageLightbox raster safety & voiceSounds graceful no-op', () => {
  it('renders raster image lightbox and rejects SVG data URLs', () => {
    const onClose = vi.fn();
    const { rerender } = render(
      <ImageLightbox src="data:image/svg+xml;base64,PHN2Zz4=" filename="evil.svg" onClose={onClose} />,
    );
    expect(screen.queryByRole('dialog')).toBeNull();

    rerender(
      <ImageLightbox src="data:image/png;base64,iVBORw0KGgo=" filename="shot.png" onClose={onClose} />,
    );
    expect(screen.getByRole('dialog', { name: /shot\.png/i })).toBeTruthy();
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('voiceSounds safely no-ops when AudioContext is unavailable', () => {
    expect(() => playVoiceSound('join', true)).not.toThrow();
    expect(() => playVoiceSound('leave', true)).not.toThrow();
    expect(() => playVoiceSound('mute', true)).not.toThrow();
    expect(() => playVoiceSound('unmute', true)).not.toThrow();
    expect(() => playVoiceSound('join', false)).not.toThrow();
  });

  it('wires activeGroupId into UploadBlob, rejects SVG uploads/pastes, and cleans up preview URLs', async () => {
    const spy = vi.spyOn(daemonClient, 'daemonRequest');
    useChatStore.setState({
      activeGroupId: 'grp-e2ee',
      activeChannelId: 'ch-e2ee',
      pendingAttachments: [],
      attachmentPreviewUrls: { 'deadbeef': 'data:image/png;base64,AAA=' },
    });

    await useChatStore.getState().stageAttachmentPaths(['/tmp/notes.pdf', '/tmp/evil.svg']);
    const uploadPathCalls = spy.mock.calls
      .map((c) => c[0])
      .filter((req): req is Extract<typeof req, { UploadBlob: unknown }> => typeof req === 'object' && req !== null && 'UploadBlob' in req);
    expect(uploadPathCalls).toHaveLength(1);
    expect(uploadPathCalls[0].UploadBlob).toEqual({
      file_path: '/tmp/notes.pdf',
      mime_type: 'application/pdf',
      group_id: 'grp-e2ee',
    });

    spy.mockClear();
    const svgFile = new File(['<svg onload="alert(1)"/>'], 'evil.svg', { type: 'image/svg+xml' });
    await useChatStore.getState().stageAttachmentFiles([svgFile]);
    expect(spy).not.toHaveBeenCalled();

    const pngFile = new File(['png-bytes'], 'ok.png', { type: 'image/png' });
    await useChatStore.getState().stageAttachmentFiles([pngFile]);
    const uploadFileCalls = spy.mock.calls
      .map((c) => c[0])
      .filter((req): req is Extract<typeof req, { UploadBlob: unknown }> => typeof req === 'object' && req !== null && 'UploadBlob' in req);
    expect(uploadFileCalls).toHaveLength(1);
    expect(uploadFileCalls[0].UploadBlob).toEqual({
      file_path: 'ok.png',
      mime_type: 'image/png',
      group_id: 'grp-e2ee',
    });

    useChatStore.setState({
      pendingAttachments: [
        {
          blob_hash: 'deadbeef',
          filename: 'old.png',
          mime_type: 'image/png',
          size_bytes: 10,
          width: null,
          height: null,
          blurhash: null,
          thumb_blob_hash: null,
          seeder_count: 1,
        },
      ],
    });
    useChatStore.getState().removePendingAttachment('deadbeef');
    expect(useChatStore.getState().pendingAttachments).toHaveLength(0);
    expect(useChatStore.getState().attachmentPreviewUrls['deadbeef']).toBeUndefined();
    spy.mockRestore();
  });

  it('EmotePicker closes on Escape and stops propagation to underlying window listeners', () => {
    const onClose = vi.fn();
    const windowEsc = vi.fn();
    window.addEventListener('keydown', windowEsc);
    try {
      render(<EmotePicker customEmotes={[]} onPick={vi.fn()} onClose={onClose} />);
      fireEvent.keyDown(document, { key: 'Escape' });
      expect(onClose).toHaveBeenCalledTimes(1);
      expect(windowEsc).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener('keydown', windowEsc);
    }
  });
});
