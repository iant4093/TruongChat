import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';
import type { ChannelMeta, ChatMessage, MemberRecord } from '../types/ipc';
import { Titlebar } from '../components/chat/Titlebar';
import { SearchDrawer } from '../components/chat/SearchDrawer';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';

const LOCAL_PEER = 'a'.repeat(64);
const GROUP_ID = 'grp-r11';
const CHANNEL_ID = 'ch-general';

const CHANNELS: ChannelMeta[] = [
  {
    id: CHANNEL_ID,
    group_id: GROUP_ID,
    name: 'general',
    kind: 'Text',
    topic: 'Round 11 polish',
    position: 0,
    created_at_ms: 1,
    archived: false,
  },
];

const MEMBERS: MemberRecord[] = [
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
];

function makeMessage(id: string, content: string, pinned = false): ChatMessage {
  return {
    id,
    group_id: GROUP_ID,
    channel_id: CHANNEL_ID,
    author_id: LOCAL_PEER,
    content,
    timestamp_ms: 1_765_000_000_000,
    edited_at_ms: null,
    reply_to: null,
    reactions: [],
    attachments: [],
    link_preview: null,
    pinned,
    deleted: false,
  };
}

function seedStore(overrides?: Partial<ReturnType<typeof useChatStore.getState>>) {
  useChatStore.setState({
    initialized: true,
    ready: true,
    daemonConnected: true,
    lockStatus: { ...DEFAULT_LOCK_STATUS },
    identity: {
      peer_id: LOCAL_PEER,
      device_id: 'dev-1',
      x25519_pubkey: '1'.repeat(64),
      profile: MEMBERS[0].profile,
      devices: [],
    },
    groups: [
      {
        id: GROUP_ID,
        name: 'R11 Crew',
        description: null,
        icon_blob: null,
        current_epoch: 1,
        member_count: 1,
        unread_count: 0,
        mention_count: 0,
        created_at_ms: 1,
      },
    ],
    activeGroupId: GROUP_ID,
    activeChannelId: CHANNEL_ID,
    channelsByGroup: { [GROUP_ID]: CHANNELS },
    membersByGroup: { [GROUP_ID]: MEMBERS },
    messagesByChannel: { [CHANNEL_ID]: [] },
    searchOpen: false,
    searchQuery: '',
    searchLoading: false,
    searchResults: [],
    ...overrides,
  });
}

describe('r11 polish: Titlebar pin count badge & SearchDrawer highlights', () => {
  beforeEach(() => {
    seedStore();
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it('hides Titlebar pin count badge when the active channel has 0 pinned messages', () => {
    seedStore({
      messagesByChannel: {
        [CHANNEL_ID]: [
          makeMessage('m1', 'regular message', false),
          { ...makeMessage('m2', 'deleted pin', true), deleted: true },
        ],
      },
    });
    const { container } = render(
      <Titlebar inTauri={false} windowsCaption={false} onJumpToMessage={vi.fn()} />,
    );
    const pinButton = screen.getByRole('button', { name: 'Pinned messages' });
    expect(pinButton.getAttribute('title')).toBe('Pinned Messages');
    expect(container.querySelector('.chat-pin-dot')).toBeNull();
  });

  it('shows subtle pin count badge on existing Titlebar Pin button when pinnedCount > 0', () => {
    seedStore({
      messagesByChannel: {
        [CHANNEL_ID]: [
          makeMessage('m1', 'first pin', true),
          makeMessage('m2', 'second pin', true),
          makeMessage('m3', 'not pinned', false),
        ],
      },
    });
    const { container } = render(
      <Titlebar inTauri={false} windowsCaption={false} onJumpToMessage={vi.fn()} />,
    );
    const pinButton = screen.getByRole('button', { name: 'Pinned messages' });
    expect(pinButton.getAttribute('title')).toBe('Pinned Messages (2)');
    const badge = container.querySelector('.chat-pin-dot');
    expect(badge).toBeTruthy();
    expect(badge?.textContent).toBe('2');
  });

  it('shows crisp "N results" count in SearchDrawer header and highlights matched keywords', () => {
    const m1 = makeMessage('m1', 'Alpha deploy complete for beta');
    const m2 = makeMessage('m2', 'Checking ALPHA logs now');
    seedStore({
      searchOpen: true,
      searchQuery: 'from:Alex alpha',
      searchResults: [
        { message: m1, snippet: m1.content, rank: 2 },
        { message: m2, snippet: m2.content, rank: 1 },
      ],
    });
    const { container } = render(<SearchDrawer onJumpToMessage={vi.fn()} />);
    expect(screen.getByText('2 results')).toBeTruthy();
    const marks = Array.from(container.querySelectorAll('mark.chat-search-mark'));
    expect(marks.map((el) => el.textContent)).toEqual(['Alpha', 'ALPHA']);
  });

  it('safely escapes regex special characters and renders HTML payloads as plain text', () => {
    const payload = '[test](1)+<script>alert(1)</script>';
    const m1 = makeMessage('m1', `prefix ${payload} suffix`);
    seedStore({
      searchOpen: true,
      searchQuery: payload,
      searchResults: [{ message: m1, snippet: m1.content, rank: 1 }],
    });
    const { container } = render(<SearchDrawer onJumpToMessage={vi.fn()} />);
    expect(screen.getByText('1 result')).toBeTruthy();
    expect(container.querySelector('script')).toBeNull();
    const marks = container.querySelectorAll('mark.chat-search-mark');
    expect(marks).toHaveLength(1);
    expect(marks[0].textContent).toBe(payload);
  });

  it('produces zero empty <mark> spans for filter-only, whitespace, or repeated long queries', () => {
    const m1 = makeMessage('m1', 'attached quarterly report.pdf');
    seedStore({
      searchOpen: true,
      searchQuery: 'has:file   ',
      searchResults: [{ message: m1, snippet: m1.content, rank: 1 }],
    });
    const { container, rerender } = render(<SearchDrawer onJumpToMessage={vi.fn()} />);
    expect(container.querySelectorAll('mark.chat-search-mark')).toHaveLength(0);

    seedStore({
      searchOpen: true,
      searchQuery: 'a '.repeat(200) + 'report report',
      searchResults: [{ message: m1, snippet: m1.content, rank: 1 }],
    });
    rerender(<SearchDrawer onJumpToMessage={vi.fn()} />);
    const marks = Array.from(container.querySelectorAll('mark.chat-search-mark'));
    for (const mark of marks) {
      expect(mark.textContent?.length ?? 0).toBeGreaterThan(0);
    }
  });
});
