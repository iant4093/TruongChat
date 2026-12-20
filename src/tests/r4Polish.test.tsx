import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { App } from '../App';
import { useAppStore } from '../store/useAppStore';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';
import * as daemonClient from '../lib/daemonClient';
import { DEMO_LOCAL_IDENTITY, DEMO_MEMBERS } from '../lib/demoData';
import {
  clearSessionVerifiedFingerprints,
  getSessionVerifiedFingerprint,
} from '../lib/safetySession';
import {
  filterMessagesLocally,
  parseSearchQuery,
  toggleSearchFilterToken,
} from '../lib/searchFilters';
import type { ChatMessage, PeerSafetyNumber } from '../types/ipc';

function resetState() {
  clearSessionVerifiedFingerprints();
  useChatStore.getState().dispose();
  useAppStore.setState({ page: 'home' });
  useChatStore.setState({
    lockStatus: { ...DEFAULT_LOCK_STATUS },
    verifiedPeers: {},
    safetyNumberPeerId: null,
    activeModal: null,
    quickSwitcherOpen: false,
    shortcutsModalOpen: false,
    screenShareModalOpen: false,
    inspectorOpen: true,
    settingsTab: 'appearance',
  });
  document.title = 'TruongChat';
}

describe('Round 4 UX parity, edge cases & polish', () => {
  beforeEach(() => {
    localStorage.clear();
    resetState();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    resetState();
  });

  it('opens ShortcutsModal on Cmd/Ctrl+/, closes on Escape, ignores inputs, and never opens when locked', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // Does NOT trigger while typing inside the composer.
    const composer = screen.getByRole('textbox', { name: /Message #/i });
    fireEvent.keyDown(composer, { key: '/', ctrlKey: true });
    expect(screen.queryByRole('dialog', { name: 'Keyboard Shortcuts' })).toBeNull();

    // Triggers globally when not inside an input.
    fireEvent.keyDown(window, { key: '/', ctrlKey: true });
    const dialog = await screen.findByRole(
      'dialog',
      { name: 'Keyboard Shortcuts' },
      { timeout: 5000 },
    );
    expect(within(dialog).getByText('Quick Switcher')).toBeTruthy();
    expect(within(dialog).getByText('Search messages')).toBeTruthy();
    expect(within(dialog).getByText('Edit last message')).toBeTruthy();
    expect(within(dialog).getByText('Mark group as read')).toBeTruthy();

    // Escape closes it cleanly via escapeStack.
    fireEvent.keyDown(document, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Keyboard Shortcuts' })).toBeNull();
    });

    // Never opens while locked.
    act(() => {
      useChatStore.setState({
        lockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: true },
      });
    });
    fireEvent.keyDown(window, { key: '/', metaKey: true });
    expect(screen.queryByRole('dialog', { name: 'Keyboard Shortcuts' })).toBeNull();
  });

  it('parses and filters Discord search syntax (from:, has:file, has:link, combined text)', () => {
    const labMembers = DEMO_MEMBERS['grp-lab'];
    const alice = labMembers[0];
    const bob = labMembers[1] ?? {
      ...alice,
      peer_id: 'b'.repeat(64),
      profile: { ...alice.profile, display_name: 'Bob Builder' },
    };
    const members = [alice, bob];

    const messages: ChatMessage[] = [
      {
        id: 'm1',
        group_id: 'grp-lab',
        channel_id: 'ch-general',
        author_id: alice.peer_id,
        timestamp_ms: 1000,
        content: 'Check this spec https://example.com/spec',
        edited_at_ms: null,
        deleted: false,
        reply_to: null,
        attachments: [],
        link_preview: null,
        reactions: [],
        pinned: false,
      },
      {
        id: 'm2',
        group_id: 'grp-lab',
        channel_id: 'ch-general',
        author_id: bob.peer_id,
        timestamp_ms: 2000,
        content: 'Uploading build log now',
        edited_at_ms: null,
        deleted: false,
        reply_to: null,
        attachments: [
          {
            blob_hash: 'c'.repeat(64),
            filename: 'build.log',
            mime_type: 'text/plain',
            size_bytes: 512,
            width: null,
            height: null,
            blurhash: null,
            thumb_blob_hash: null,
            seeder_count: 1,
          },
        ],
        link_preview: null,
        reactions: [],
        pinned: false,
      },
      {
        id: 'm3',
        group_id: 'grp-lab',
        channel_id: 'ch-general',
        author_id: bob.peer_id,
        timestamp_ms: 3000,
        content: 'Deleted secret https://example.com/nope',
        edited_at_ms: null,
        deleted: true,
        reply_to: null,
        attachments: [],
        link_preview: null,
        reactions: [],
        pinned: false,
      },
    ];

    const byAlice = parseSearchQuery(`from:"${alice.profile.display_name}" has:link spec`);
    expect(byAlice.fromFilters).toEqual([alice.profile.display_name]);
    expect(byAlice.hasLink).toBe(true);
    expect(byAlice.hasFile).toBe(false);
    expect(byAlice.textQuery).toBe('spec');
    expect(filterMessagesLocally(messages, byAlice, members).map((r) => r.message.id)).toEqual([
      'm1',
    ]);

    const onlyFiles = parseSearchQuery('has:file');
    expect(filterMessagesLocally(messages, onlyFiles, members).map((r) => r.message.id)).toEqual([
      'm2',
    ]);

    const onlyLinks = parseSearchQuery('has:link');
    expect(filterMessagesLocally(messages, onlyLinks, members).map((r) => r.message.id)).toEqual([
      'm1',
    ]);

    expect(toggleSearchFilterToken('hello', 'has:file')).toBe('hello has:file');
    expect(toggleSearchFilterToken('hello has:file', 'has:file')).toBe('hello');

    // Malformed / incomplete `from:` quotes must degrade gracefully without leaking quotes or bare `from:`.
    const unclosedSingleWord = parseSearchQuery('from:"Alice');
    expect(unclosedSingleWord.fromFilters).toEqual(['Alice']);
    expect(unclosedSingleWord.textQuery).toBe('');

    const unclosedMultiWord = parseSearchQuery('from:"Alice Smith');
    expect(unclosedMultiWord.fromFilters).toEqual(['Alice Smith']);
    expect(unclosedMultiWord.textQuery).toBe('');

    const unclosedSingleQuote = parseSearchQuery("from:'Bob");
    expect(unclosedSingleQuote.fromFilters).toEqual(['Bob']);
    expect(unclosedSingleQuote.textQuery).toBe('');

    const emptyQuotes = parseSearchQuery('from:"" hello');
    expect(emptyQuotes.fromFilters).toEqual([]);
    expect(emptyQuotes.textQuery).toBe('hello');

    const dangling = parseSearchQuery('from: hello');
    expect(dangling.fromFilters).toEqual([]);
    expect(dangling.textQuery).toBe('hello');
  });

  it('runs search filters end-to-end inside SearchDrawer with clickable hint chips', async () => {
    render(<App />);

    await waitFor(() => {
      expect(useChatStore.getState().activeChannelId).toBeTruthy();
    });

    const groupId = useChatStore.getState().activeGroupId!;
    const channelId = useChatStore.getState().activeChannelId!;
    const author = (useChatStore.getState().membersByGroup[groupId] ?? [])[0] ?? DEMO_MEMBERS['grp-lab'][0];

    const withFile: ChatMessage = {
      id: 'r4-file-msg',
      group_id: groupId,
      channel_id: channelId,
      author_id: author.peer_id,
      timestamp_ms: Date.now() - 2000,
      content: 'Here is the deck',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [
        {
          blob_hash: 'd'.repeat(64),
          filename: 'deck.pdf',
          mime_type: 'application/pdf',
          size_bytes: 2048,
          width: null,
          height: null,
          blurhash: null,
          thumb_blob_hash: null,
          seeder_count: 1,
        },
      ],
      link_preview: null,
      reactions: [],
      pinned: false,
    };

    const withLink: ChatMessage = {
      id: 'r4-link-msg',
      group_id: groupId,
      channel_id: channelId,
      author_id: author.peer_id,
      timestamp_ms: Date.now() - 1000,
      content: 'Docs at https://truongchat.local/guide',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [],
      link_preview: null,
      reactions: [],
      pinned: false,
    };

    act(() => {
      useChatStore.setState((s) => ({
        messagesByChannel: {
          ...s.messagesByChannel,
          [channelId]: [...(s.messagesByChannel[channelId] ?? []), withFile, withLink],
        },
      }));
    });

    // Cmd/Ctrl+F focuses the search input cleanly.
    fireEvent.keyDown(window, { key: 'f', ctrlKey: true });
    const searchInput = screen.getByRole('searchbox', { name: 'Search messages' });
    expect(document.activeElement).toBe(searchInput);

    // Search `has:file` -> only deck message appears; hint chips visible inside drawer.
    fireEvent.change(searchInput, { target: { value: 'has:file' } });
    fireEvent.submit(searchInput.closest('form')!);

    const drawer = await screen.findByRole('region', { name: 'Search results' });
    expect(within(drawer).getByText('Here is the deck')).toBeTruthy();
    expect(within(drawer).queryByText(/Docs at/)).toBeNull();
    expect(within(drawer).getByRole('button', { name: 'from:Name' })).toBeTruthy();

    // Clicking `has:link` chip combines filters; toggling `has:file` off shows the link message.
    fireEvent.click(within(drawer).getByRole('button', { name: 'has:link' }));
    fireEvent.click(within(drawer).getByRole('button', { name: 'has:file' }));
    await waitFor(() => {
      expect(within(drawer).getByText(/Docs at/)).toBeTruthy();
      expect(within(drawer).queryByText('Here is the deck')).toBeNull();
    });
  });

  it('shows member display names in reaction pill tooltips (title & aria-label)', async () => {
    render(<App />);

    await waitFor(() => {
      expect(useChatStore.getState().activeChannelId).toBeTruthy();
    });

    const groupId = useChatStore.getState().activeGroupId!;
    const channelId = useChatStore.getState().activeChannelId!;
    const members = useChatStore.getState().membersByGroup[groupId] ?? DEMO_MEMBERS['grp-lab'];
    const first = members[0];
    const second = members[1] ?? first;

    const reactedMsg: ChatMessage = {
      id: 'r4-react-msg',
      group_id: groupId,
      channel_id: channelId,
      author_id: first.peer_id,
      timestamp_ms: Date.now(),
      content: 'Ship it!',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [],
      link_preview: null,
      reactions: [
        {
          emoji: '🔥',
          emote_id: null,
          reactors: second.peer_id !== first.peer_id ? [first.peer_id, second.peer_id] : [first.peer_id],
        },
      ],
      pinned: false,
    };

    act(() => {
      useChatStore.setState((s) => ({
        messagesByChannel: {
          ...s.messagesByChannel,
          [channelId]: [...(s.messagesByChannel[channelId] ?? []), reactedMsg],
        },
      }));
    });

    const expectedNames =
      second.peer_id !== first.peer_id
        ? `${first.profile.display_name}, ${second.profile.display_name}`
        : first.profile.display_name;
    const expectedTooltip = `${expectedNames} reacted with 🔥`;

    const pill = await screen.findByRole('button', { name: expectedTooltip });
    expect(pill.getAttribute('title')).toBe(expectedTooltip);
    expect(pill.getAttribute('aria-label')).toBe(expectedTooltip);
  });

  it('syncs unread count and active channel to document.title, and strips both when locked', async () => {
    render(<App />);

    await waitFor(() => {
      expect(useChatStore.getState().activeChannelId).toBeTruthy();
    });

    const groupId = useChatStore.getState().activeGroupId!;
    const channelId = useChatStore.getState().activeChannelId!;
    const channel = (useChatStore.getState().channelsByGroup[groupId] ?? []).find(
      (c) => c.id === channelId,
    )!;

    act(() => {
      useChatStore.setState({
        unreadByChannel: { 'ch-other': 3, 'ch-muted': 9 },
        mutedChannelIds: { 'ch-muted': true },
      });
    });

    await waitFor(() => {
      expect(document.title).toBe(`(3) TruongChat · #${channel.name}`);
    });

    // If only muted channels have unread messages, title must NOT leak group unread_count.
    act(() => {
      useChatStore.setState({
        unreadByChannel: { 'ch-muted': 9 },
        mutedChannelIds: { 'ch-muted': true },
        groups: useChatStore.getState().groups.map((g, i) => (i === 0 ? { ...g, unread_count: 9 } : g)),
      });
    });
    await waitFor(() => {
      expect(document.title).toBe(`TruongChat · #${channel.name}`);
    });

    // External overwrites (e.g. synced appShell followPageInTitle timer) must not clobber our title.
    document.title = 'TruongChat';
    await waitFor(() => {
      expect(document.title).toBe(`TruongChat · #${channel.name}`);
    });

    // When locked, document.title MUST reset strictly to "TruongChat".
    act(() => {
      useChatStore.setState({
        lockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: true },
      });
    });

    await waitFor(() => {
      expect(document.title).toBe('TruongChat');
    });
  });

  it('warns in amber if a verified friend safety number changes in-session and clears on lock', async () => {
    const friend = DEMO_MEMBERS['grp-lab'].find((m) => m.peer_id !== DEMO_LOCAL_IDENTITY.peer_id)!;
    let currentFp = '1'.repeat(64);
    let currentVerified = true;

    const origRequest = daemonClient.daemonRequest.bind(daemonClient);
    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(async (req) => {
      if (typeof req === 'object' && req !== null && 'GetPeerSafetyNumber' in req) {
        const safety: PeerSafetyNumber = {
          peer_id: req.GetPeerSafetyNumber.peer_id,
          fingerprint: currentFp,
          formatted_groups: Array.from({ length: 12 }, (_, i) =>
            String(i + (currentFp.startsWith('1') ? 10000 : 90000)).padStart(5, '0'),
          ),
          verified: currentVerified,
          verified_at_ms: currentVerified ? Date.now() : null,
        };
        return { PeerSafetyNumber: safety };
      }
      if (typeof req === 'object' && req !== null && 'SetPeerVerified' in req) {
        currentVerified = req.SetPeerVerified.verified;
        return 'Ack';
      }
      return origRequest(req);
    });

    render(<App />);
    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // First open records verified fingerprint in session memory without warning.
    act(() => {
      useChatStore.getState().openSafetyNumber(friend.peer_id);
    });
    const dialog1 = await screen.findByRole(
      'dialog',
      { name: `Safety Number for ${friend.profile.display_name}` },
      { timeout: 5000 },
    );
    await within(dialog1).findByTestId('safety-number-grid');
    expect(within(dialog1).queryByTestId('safety-key-change-warning')).toBeNull();
    expect(getSessionVerifiedFingerprint(friend.peer_id)).toBe('1'.repeat(64));

    // Close modal, simulate key rotation, reopen -> amber warning MUST appear!
    act(() => {
      useChatStore.getState().openSafetyNumber(null);
    });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: /Safety Number for/i })).toBeNull();
    });

    currentFp = '9'.repeat(64);
    currentVerified = false;
    act(() => {
      useChatStore.getState().openSafetyNumber(friend.peer_id);
    });
    const dialog2 = await screen.findByRole('dialog', {
      name: `Safety Number for ${friend.profile.display_name}`,
    });
    const warning = await within(dialog2).findByTestId('safety-key-change-warning');
    expect(warning.textContent).toMatch(/Safety number changed/i);

    // Re-verifying updates session fingerprint and dismisses warning.
    fireEvent.click(within(dialog2).getByRole('button', { name: /Mark as Verified/i }));
    await waitFor(() => {
      expect(within(dialog2).queryByTestId('safety-key-change-warning')).toBeNull();
      expect(getSessionVerifiedFingerprint(friend.peer_id)).toBe('9'.repeat(64));
    });

    // Locking clears session fingerprints from RAM.
    act(() => {
      useChatStore.getState().handleDaemonEvent('AppLocked');
    });
    expect(getSessionVerifiedFingerprint(friend.peer_id)).toBeUndefined();
  });

  it('rejects whitespace-only messages and allows multi-line text paste in composer', async () => {
    render(<App />);
    await waitFor(() => {
      expect(useChatStore.getState().activeChannelId).toBeTruthy();
    });

    const composer = screen.getByRole('textbox', { name: /Message #/i });
    const sendBtn = screen.getByRole('button', { name: 'Send message' }) as HTMLButtonElement;

    fireEvent.change(composer, { target: { value: '   \n\t  ' } });
    expect(sendBtn.disabled).toBe(true);

    // Plain multi-line text paste is NOT prevented.
    const pasteEvt = new Event('paste', { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvt, 'clipboardData', {
      value: { items: [], getData: () => 'line 1\nline 2' },
    });
    composer.dispatchEvent(pasteEvt);
    expect(pasteEvt.defaultPrevented).toBe(false);
  });
});
