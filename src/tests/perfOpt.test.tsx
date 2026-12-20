import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type { ChatMessage, PeerAudioLevel, StreamStatsSnapshot } from '../types/ipc';
import * as daemonClient from '../lib/daemonClient';
import {
  EVENT_COALESCE_INTERVAL_MS,
  MAX_INACTIVE_CHANNEL_MESSAGES,
  MAX_TOTAL_CACHED_MESSAGES,
  useChatStore,
} from '../store/useChatStore';
import { MessageList } from '../components/chat/MessageList';
import { MessageContent } from '../components/chat/MessageContent';

function makeMessage(
  channelId: string,
  index: number,
  overrides: Partial<ChatMessage> = {},
): ChatMessage {
  return {
    id: `${channelId}-msg-${index}`,
    group_id: 'grp-perf',
    channel_id: channelId,
    author_id: 'peer-alice',
    timestamp_ms: 1_700_000_000_000 + index * 1_000,
    edited_at_ms: null,
    content: `Message #${index} in ${channelId}`,
    reply_to: null,
    attachments: [],
    reactions: [],
    pinned: false,
    deleted: false,
    link_preview: null,
    ...overrides,
  };
}

function makeMessages(channelId: string, count: number, startIndex = 0): ChatMessage[] {
  const list: ChatMessage[] = [];
  for (let i = 0; i < count; i += 1) {
    list.push(makeMessage(channelId, startIndex + i));
  }
  return list;
}

describe('Frontend virtualization, LRU caching, coalescing & code-block safety', () => {
  beforeEach(() => {
    useChatStore.getState().dispose();
    useChatStore.setState({
      activeGroupId: 'grp-perf',
      activeChannelId: 'ch-1',
      identity: {
        peer_id: 'peer-alice',
        device_id: 'dev-1',
        x25519_pubkey: 'aa'.repeat(32),
        profile: {
          display_name: 'Alice',
          avatar_blob: null,
          banner_blob: null,
          status: 'Online',
          status_text: null,
          group_nicknames: {},
        },
        devices: [],
      },
      groups: [],
      channelsByGroup: {
        'grp-perf': [
          {
            id: 'ch-1',
            group_id: 'grp-perf',
            name: 'general',
            kind: 'Text',
            topic: null,
            position: 0,
            created_at_ms: 1_700_000_000_000,
            archived: false,
          },
          {
            id: 'ch-2',
            group_id: 'grp-perf',
            name: 'media',
            kind: 'Text',
            topic: null,
            position: 1,
            created_at_ms: 1_700_000_000_000,
            archived: false,
          },
        ],
      },
      membersByGroup: {
        'grp-perf': [
          {
            peer_id: 'peer-alice',
            x25519_pubkey: 'aa'.repeat(32),
            role: 'Owner',
            joined_at_ms: 1_700_000_000_000,
            revoked: false,
            revoked_at_ms: null,
            devices: [],
            profile: {
              display_name: 'Alice',
              avatar_blob: null,
              banner_blob: null,
              status: 'Online',
              status_text: null,
              group_nicknames: {},
            },
          },
        ],
      },
      emotesByGroup: { 'grp-perf': [] },
      messagesByChannel: {},
      hasMoreByChannel: {},
      loadingOlderByChannel: {},
      channelAccessOrder: ['ch-1'],
      blobTransfers: {},
      audioLevelsByPeer: {},
      streamStats: null,
      editingMessageId: null,
      replyToMessage: null,
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.useRealTimers();
    useChatStore.getState().dispose();
  });

  it('virtualizes 2,000 messages to strictly bounded DOM rows and scrolls smoothly', () => {
    const twoThousand = makeMessages('ch-1', 2000);
    useChatStore.setState({
      messagesByChannel: { 'ch-1': twoThousand },
      hasMoreByChannel: { 'ch-1': true },
    });

    const { container } = render(<MessageList />);
    const log = screen.getByRole('log', { name: 'Message timeline' });
    const initialRows = container.querySelectorAll('[data-message-id]');
    expect(initialRows.length).toBeGreaterThan(0);
    expect(initialRows.length).toBeLessThan(80);
    expect(screen.getByRole('button', { name: 'Load older messages' })).toBeTruthy();

    // Scroll into the middle of the 2,000-message history (~row 1000).
    const firstIdBefore = initialRows[0]?.getAttribute('data-message-id');
    fireEvent.scroll(log, { target: { scrollTop: 1000 * 86 } });

    const midRows = container.querySelectorAll('[data-message-id]');
    expect(midRows.length).toBeGreaterThan(0);
    expect(midRows.length).toBeLessThan(80);
    expect(midRows[0]?.getAttribute('data-message-id')).not.toBe(firstIdBefore);
  });

  it('triggers cursor scrollback when scrolling near top and renders end-of-history marker', async () => {
    const daemonSpy = vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue({
      Messages: {
        messages: makeMessages('ch-1', 50, 0),
        has_more: false,
      },
    });

    useChatStore.setState({
      messagesByChannel: { 'ch-1': makeMessages('ch-1', 100, 50) },
      hasMoreByChannel: { 'ch-1': true },
    });

    render(<MessageList />);
    const log = screen.getByRole('log', { name: 'Message timeline' });
    fireEvent.scroll(log, { target: { scrollTop: 24 } });

    await waitFor(() => {
      expect(daemonSpy).toHaveBeenCalledWith({
        GetMessages: {
          group_id: 'grp-perf',
          channel_id: 'ch-1',
          before_timestamp_ms: 1_700_000_000_000 + 50 * 1_000,
          limit: 50,
        },
      });
    });

    await waitFor(() => {
      expect(screen.getByText('Beginning of channel history')).toBeTruthy();
    });
    expect(useChatStore.getState().messagesByChannel['ch-1']).toHaveLength(150);
  });

  it('trims inactive channels to 150 messages on switch and caps total cached messages at 1,500', async () => {
    vi.spyOn(daemonClient, 'daemonRequest').mockResolvedValue({
      Messages: {
        messages: makeMessages('ch-2', 20, 0),
        has_more: false,
      },
    });

    useChatStore.setState({
      activeChannelId: 'ch-1',
      channelAccessOrder: ['ch-1'],
      messagesByChannel: {
        'ch-1': makeMessages('ch-1', 500, 0),
      },
      hasMoreByChannel: {
        'ch-1': false,
      },
    });

    await useChatStore.getState().selectChannel('ch-2');

    const afterSwitch = useChatStore.getState();
    expect(afterSwitch.messagesByChannel['ch-1']).toHaveLength(MAX_INACTIVE_CHANNEL_MESSAGES);
    expect(afterSwitch.messagesByChannel['ch-1'][0].id).toBe('ch-1-msg-350');
    expect(afterSwitch.hasMoreByChannel['ch-1']).toBe(true);

    // Populate 14 inactive channels (150 each = 2,100) + active channel (50) => must trim total <= 1,500.
    const bulkMessages: Record<string, ChatMessage[]> = {
      'ch-active': makeMessages('ch-active', 50),
    };
    const bulkHasMore: Record<string, boolean> = {};
    const order: string[] = [];
    for (let c = 0; c < 14; c += 1) {
      const cid = `ch-lru-${c}`;
      bulkMessages[cid] = makeMessages(cid, 150);
      bulkHasMore[cid] = false;
      order.push(cid);
    }
    order.push('ch-active');

    useChatStore.setState({
      activeChannelId: 'ch-active',
      channelAccessOrder: order,
      messagesByChannel: bulkMessages,
      hasMoreByChannel: bulkHasMore,
      channelsByGroup: {
        'grp-perf': [
          {
            id: 'ch-next',
            group_id: 'grp-perf',
            name: 'next',
            kind: 'Text',
            topic: null,
            position: 0,
            created_at_ms: 1_700_000_000_000,
            archived: false,
          },
        ],
      },
    });

    await useChatStore.getState().selectChannel('ch-next');

    const totalCached = Object.values(useChatStore.getState().messagesByChannel).reduce(
      (sum, list) => sum + list.length,
      0,
    );
    expect(totalCached).toBeLessThanOrEqual(MAX_TOTAL_CACHED_MESSAGES);
    expect(useChatStore.getState().hasMoreByChannel['ch-lru-0']).toBe(true);
  });

  it('deduplicates cursor-paginated pages in loadOlderMessages without dropping concurrent appends', async () => {
    const initial = makeMessages('ch-1', 5, 10); // msg-10..msg-14
    useChatStore.setState({
      messagesByChannel: { 'ch-1': initial },
      hasMoreByChannel: { 'ch-1': true },
    });

    let resolveFetch!: (value: Awaited<ReturnType<typeof daemonClient.daemonRequest>>) => void;
    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveFetch = resolve;
        }),
    );

    const pendingLoad = useChatStore.getState().loadOlderMessages('grp-perf', 'ch-1');

    // Simulate a new message arriving while the cursor request is in flight.
    useChatStore.setState((s) => ({
      messagesByChannel: {
        ...s.messagesByChannel,
        'ch-1': [...(s.messagesByChannel['ch-1'] ?? []), makeMessage('ch-1', 15)],
      },
    }));

    // Return overlapping msg-10 and msg-11 alongside older msg-8 and msg-9.
    resolveFetch({
      Messages: {
        messages: [
          makeMessage('ch-1', 8),
          makeMessage('ch-1', 9),
          makeMessage('ch-1', 10, { content: 'stale duplicate' }),
          makeMessage('ch-1', 11, { content: 'stale duplicate' }),
        ],
        has_more: true,
      },
    });

    await pendingLoad;

    const result = useChatStore.getState().messagesByChannel['ch-1'];
    const ids = result.map((m) => m.id);
    expect(ids).toEqual([
      'ch-1-msg-8',
      'ch-1-msg-9',
      'ch-1-msg-10',
      'ch-1-msg-11',
      'ch-1-msg-12',
      'ch-1-msg-13',
      'ch-1-msg-14',
      'ch-1-msg-15',
    ]);
    // Existing version of overlapping msg-10 is preserved.
    expect(result.find((m) => m.id === 'ch-1-msg-10')?.content).toBe('Message #10 in ch-1');
  });

  it('coalesces high-frequency MessageReceived, AudioLevels, StreamStatsUpdated, and BlobProgress bursts', () => {
    vi.useFakeTimers();

    const store = useChatStore.getState();
    let notifications = 0;
    const unsubscribe = useChatStore.subscribe(() => {
      notifications += 1;
    });

    try {
      for (let i = 0; i < 40; i += 1) {
        store.handleDaemonEvent({ MessageReceived: makeMessage('ch-1', 1000 + i) });
      }
      for (let i = 0; i < 10; i += 1) {
        const levels: PeerAudioLevel[] = [
          { peer_id: `peer-${i}`, rms_db: -20 - i, is_speaking: i % 2 === 0 },
        ];
        store.handleDaemonEvent({ AudioLevels: levels });
      }
      const stats: StreamStatsSnapshot = {
        codec: 'Av1',
        width: 3840,
        height: 2160,
        fps: 60,
        bitrate_kbps: 18_500,
        hop_depth: 1,
        rtt_ms: 12,
        jitter_ms: 1.4,
        packet_loss_pct: 0.1,
        dropped_gops: 0,
        active_rung: 'Primary4k60',
        decoder_backend: 'webgpu',
      };
      store.handleDaemonEvent({ StreamStatsUpdated: stats });
      store.handleDaemonEvent({
        BlobProgress: {
          blob_hash: 'deadbeef'.repeat(8),
          filename: 'clip.mp4',
          direction: 'Download',
          bytes_transferred: 500,
          total_bytes: 1000,
          seeder_count: 2,
          state: 'Transferring',
          error: null,
        },
      });

      // Before the batch window fires, no store storms have occurred.
      expect(notifications).toBe(0);

      act(() => {
        vi.advanceTimersByTime(EVENT_COALESCE_INTERVAL_MS + 30);
      });

      expect(notifications).toBe(1);
      const next = useChatStore.getState();
      expect(next.messagesByChannel['ch-1']).toHaveLength(40);
      expect(Object.keys(next.audioLevelsByPeer)).toHaveLength(10);
      expect(next.streamStats?.fps).toBe(60);
      expect(next.blobTransfers['deadbeef'.repeat(8)]?.bytes_transferred).toBe(500);
    } finally {
      unsubscribe();
    }
  });

  it('renders massive 10 KB+ code blocks safely without injecting script or svg elements', () => {
    const line =
      'const payload = "<script>window.__xss=1</script><svg onload=window.__svg=1></svg><img src=x onerror=alert(1)>";\n';
    const bigCode = line.repeat(120); // > 13 KB
    expect(bigCode.length).toBeGreaterThan(10_000);

    const content = `\`\`\`ts\n${bigCode}\`\`\``;
    const { container } = render(
      <MessageContent content={content} customEmotes={[]} linkPreview={null} />,
    );

    expect(container.querySelector('.chat-codeblock')).not.toBeNull();
    expect(container.querySelector('script')).toBeNull();
    expect(container.querySelector('svg')).toBeNull();
    expect(container.querySelector('img')).toBeNull();
    expect(container.textContent).toContain('<script>window.__xss=1</script>');
    expect(container.textContent).toContain('<svg onload=window.__svg=1></svg>');
  });
});
