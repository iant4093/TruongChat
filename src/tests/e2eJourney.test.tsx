import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { App } from '../App';
import { useAppStore } from '../store/useAppStore';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';
import * as daemonClient from '../lib/daemonClient';
import type { ChatMessage, DaemonRequest, DaemonResponse } from '../types/ipc';
import { INVITE_TICKET_PREFIX } from '../types/ipc';
import { parseInline } from '../lib/markdown';
import { MessageContent } from '../components/chat/MessageContent';
import { DEMO_LOCAL_IDENTITY, DEMO_MEMBERS } from '../lib/demoData';

async function resetAppState(): Promise<void> {
  try {
    const res = await daemonClient.daemonRequest('GetLockStatus');
    if (daemonClient.hasVariant(res, 'LockStatus') && res.LockStatus.enabled) {
      if (res.LockStatus.locked) {
        await daemonClient.daemonRequest({ UnlockApp: { passcode: 'secret123' } });
      }
      await daemonClient.daemonRequest({ DisablePasscode: { current_passcode: 'secret123' } });
    }
    await daemonClient.daemonRequest({
      UpdateProfile: { profile: { ...DEMO_LOCAL_IDENTITY.profile } },
    });
  } catch {
    // Ignore cleanup errors when a spy overrides daemonRequest.
  }

  useChatStore.getState().dispose();
  useAppStore.setState({ page: 'home' });
  useChatStore.setState({
    lockStatus: { ...DEFAULT_LOCK_STATUS },
    verifiedPeers: {},
    safetyNumberPeerId: null,
    activeModal: null,
    quickSwitcherOpen: false,
    screenShareModalOpen: false,
    inspectorOpen: true,
    settingsTab: 'appearance',
    unreadByChannel: {},
    mentionsByChannel: {},
    lastReadMessageIdByChannel: {},
    draftByChannel: {},
    mutedChannelIds: {},
    joinedVoiceGroupId: null,
    joinedVoiceChannelId: null,
    muted: false,
    deafened: false,
    screenSharing: false,
    stageMode: 'text',
    searchQuery: '',
    searchOpen: false,
    searchResults: [],
  });
}

describe('Full Frontend User-Journey E2E Suite', () => {
  beforeEach(async () => {
    localStorage.clear();
    await resetAppState();
  });

  afterEach(async () => {
    vi.restoreAllMocks();
    cleanup();
    await resetAppState();
  });

  it('Journey 1: Fresh install -> set name -> create group -> invite -> markdown (spoiler/quote/strike) -> edit via ArrowUp -> pin -> search + @mention badges & Shift+Escape', async () => {
    const origRequest = daemonClient.daemonRequest;
    let emptyUntilCreated = true;

    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
      async (req: DaemonRequest): Promise<DaemonResponse> => {
        if (req === 'ListGroups' && emptyUntilCreated) {
          return { Groups: [] };
        }
        if (typeof req === 'object' && 'CreateGroup' in req) {
          emptyUntilCreated = false;
        }
        return origRequest(req);
      },
    );

    render(<App />);

    // 1. Fresh empty state renders WelcomeView.
    await waitFor(() => {
      expect(screen.getByRole('heading', { name: /Welcome to TruongChat/i })).toBeTruthy();
    });

    // 2. Set display name.
    const nameInput = screen.getByLabelText('What should friends call you?');
    fireEvent.change(nameInput, { target: { value: 'Alex' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => {
      expect(useChatStore.getState().identity?.profile.display_name).toBe('Alex');
    });

    // 3. Create group "Game Night".
    const groupNameInput = screen.getByLabelText('Group name');
    fireEvent.change(groupNameInput, { target: { value: 'Game Night' } });
    fireEvent.click(screen.getByRole('button', { name: /Create Group/i }));

    // 4. Lands in #general with starter banner.
    await waitFor(() => {
      expect(screen.getByText('Welcome to #general!')).toBeTruthy();
      expect(screen.getAllByText('Game Night').length).toBeGreaterThan(0);
    });

    // 5. Open Invite Friends and verify auto-generated invite code.
    fireEvent.click(screen.getAllByRole('button', { name: 'Invite Friends' })[0]);
    const inviteDialog = await screen.findByRole('dialog', {
      name: /Invite friends to Game Night/i,
    });
    const inviteInput = within(inviteDialog).getByLabelText('Invite code') as HTMLInputElement;
    await waitFor(() => {
      expect(inviteInput.value.startsWith(INVITE_TICKET_PREFIX)).toBe(true);
    });
    fireEvent.keyDown(document, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: /Invite friends to Game Night/i })).toBeNull();
    });

    // 6. Send message with ||spoiler||, > quote, and ~~strike~~.
    const composer = screen.getByLabelText('Message #general') as HTMLTextAreaElement;
    const richText = '> Quoted tip\nSecret is ||hidden treasure|| and ~~old news~~';
    fireEvent.change(composer, { target: { value: richText } });
    fireEvent.keyDown(composer, { key: 'Enter', shiftKey: false });

    await waitFor(() => {
      expect(screen.getByText('Quoted tip').closest('blockquote')).toBeTruthy();
      const del = screen.getByText('old news');
      expect(del.tagName).toBe('DEL');
      const spoilerBtn = screen.getByRole('button', { name: 'Reveal spoiler' });
      expect(spoilerBtn.getAttribute('data-revealed')).toBe('false');
      expect(spoilerBtn.getAttribute('aria-pressed')).toBe('false');
    });

    // 7. Click spoiler to reveal smoothly.
    const spoilerBtn = screen.getByRole('button', { name: 'Reveal spoiler' });
    fireEvent.click(spoilerBtn);
    await waitFor(() => {
      const revealed = screen.getByRole('button', { name: 'Hide spoiler' });
      expect(revealed.getAttribute('data-revealed')).toBe('true');
      expect(revealed.getAttribute('aria-pressed')).toBe('true');
    });

    // 8. Edit last message via Up Arrow.
    expect(composer.value).toBe('');
    fireEvent.keyDown(composer, { key: 'ArrowUp' });
    const editBox = await screen.findByRole('textbox', { name: 'Edit message' });
    fireEvent.change(editBox, { target: { value: 'Quest note alpha-99 updated' } });
    fireEvent.keyDown(editBox, { key: 'Enter', shiftKey: false });

    await waitFor(() => {
      expect(screen.getByText('Quest note alpha-99 updated')).toBeTruthy();
    });

    // 9. Pin the message and verify in Pins Popover.
    const pinBtn = screen.getAllByRole('button', { name: 'Pin message' })[0];
    fireEvent.click(pinBtn);
    await waitFor(() => {
      expect(screen.getAllByRole('button', { name: 'Unpin message' }).length).toBeGreaterThan(0);
    });

    fireEvent.click(screen.getByRole('button', { name: 'Pinned messages' }));
    const pinsDialog = await screen.findByRole('dialog', { name: 'Pinned messages' });
    expect(within(pinsDialog).getByText('Quest note alpha-99 updated')).toBeTruthy();
    fireEvent.click(within(pinsDialog).getByRole('button', { name: 'Close pinned messages' }));

    // 10. Search message via Search box.
    const searchInput = screen.getByLabelText('Search messages');
    fireEvent.change(searchInput, { target: { value: 'alpha-99' } });
    fireEvent.submit(searchInput.closest('form')!);
    await waitFor(() => {
      expect(screen.getByText(/Quest note alpha-99 updated/i)).toBeTruthy();
      expect(useChatStore.getState().searchOpen).toBe(true);
    });

    // 11. Test @mention red notification badge + Shift+Escape mark group read.
    const grpId = useChatStore.getState().activeGroupId!;
    const secondChannelId = `${grpId}-alerts`;
    act(() => {
      useChatStore.setState((s) => ({
        channelsByGroup: {
          ...s.channelsByGroup,
          [grpId]: [
            ...(s.channelsByGroup[grpId] ?? []),
            {
              id: secondChannelId,
              group_id: grpId,
              name: 'alerts',
              topic: 'Pings',
              kind: 'Text',
              position: 2,
              created_at_ms: Date.now(),
              archived: false,
            },
          ],
        },
      }));
    });

    const mentionAuthor = Object.values(DEMO_MEMBERS)[0].find(
      (m) => m.peer_id !== DEMO_LOCAL_IDENTITY.peer_id,
    )!;
    const mentionMsg: ChatMessage = {
      id: 'msg-mention-1',
      group_id: grpId,
      channel_id: secondChannelId,
      author_id: mentionAuthor.peer_id,
      timestamp_ms: Date.now(),
      content: 'Hey @alex ready to queue?',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [],
      link_preview: null,
      reactions: [],
      pinned: false,
    };
    act(() => {
      useChatStore.getState().handleDaemonEvent({ MessageReceived: mentionMsg });
      useChatStore.getState().flushPendingEvents();
    });

    await waitFor(() => {
      expect(useChatStore.getState().mentionsByChannel[secondChannelId]).toBe(1);
      expect(screen.getAllByLabelText('1 mention').length).toBeGreaterThan(0);
    });

    // Shift + Escape marks all channels in the active group as read.
    document.body.focus();
    fireEvent.keyDown(window, { key: 'Escape', shiftKey: true });
    await waitFor(() => {
      expect(useChatStore.getState().mentionsByChannel[secondChannelId]).toBe(0);
      expect(useChatStore.getState().unreadByChannel[secondChannelId]).toBe(0);
      expect(screen.queryByLabelText('1 mention')).toBeNull();
    });
  });

  it('Journey 2: Quick Status popover -> Cmd+K to Lounge -> join voice -> Cmd+Shift+M mute -> Share Screen (Advanced collapsed) -> Go Live -> Verify Safety Number -> Leave voice', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // 1. Click own User Bar -> set status Idle + custom status "In Raid".
    const userTrigger = screen.getByRole('button', {
      name: new RegExp(`Set status for ${DEMO_LOCAL_IDENTITY.profile.display_name}`, 'i'),
    });
    fireEvent.click(userTrigger);

    const statusPopover = await screen.findByRole('dialog', { name: 'Quick status menu' });
    fireEvent.click(within(statusPopover).getByRole('button', { name: 'Idle' }));
    await waitFor(() => {
      expect(useChatStore.getState().identity?.profile.status).toBe('Idle');
    });

    const customInput = within(statusPopover).getByLabelText('Custom status');
    fireEvent.change(customInput, { target: { value: 'In Raid' } });
    fireEvent.submit(customInput.closest('form')!);

    await waitFor(() => {
      expect(useChatStore.getState().identity?.profile.status_text).toBe('In Raid');
      expect(screen.queryByRole('dialog', { name: 'Quick status menu' })).toBeNull();
      expect(screen.getAllByText('In Raid').length).toBeGreaterThanOrEqual(2);
    });

    // Re-open Quick Status and verify Clear works.
    fireEvent.click(userTrigger);
    const statusPopover2 = await screen.findByRole('dialog', { name: 'Quick status menu' });
    fireEvent.click(within(statusPopover2).getByRole('button', { name: 'Clear custom status' }));
    await waitFor(() => {
      expect(useChatStore.getState().identity?.profile.status_text).toBeNull();
    });
    fireEvent.keyDown(document, { key: 'Escape' });

    // 2. Ensure we're in Studio Lab (which has friends) and use Cmd/Ctrl + K Quick Switcher to jump to Lounge voice room.
    fireEvent.click(screen.getAllByRole('button', { name: 'Studio Lab' })[0]);
    await waitFor(() => {
      expect(useChatStore.getState().activeGroupId).toBe('grp-lab');
    });
    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
    const switcher = await screen.findByRole('dialog', { name: 'Quick Switcher' });
    const switcherInput = within(switcher).getByRole('textbox', {
      name: 'Where would you like to go?',
    });
    fireEvent.change(switcherInput, { target: { value: 'Lounge' } });
    const studioLoungeOption = within(switcher)
      .getAllByRole('option')
      .find((el) => /Lounge/i.test(el.textContent ?? '') && /Studio Lab/i.test(el.textContent ?? ''));
    if (studioLoungeOption) {
      fireEvent.click(studioLoungeOption);
    } else {
      fireEvent.keyDown(switcherInput, { key: 'Enter' });
    }

    await waitFor(() => {
      expect(screen.getByRole('status', { name: 'Voice connected' })).toBeTruthy();
      expect(useChatStore.getState().joinedVoiceChannelId).toBeTruthy();
    });

    // 3. Toggle Mute via Cmd/Ctrl + Shift + M.
    expect(useChatStore.getState().muted).toBe(false);
    fireEvent.keyDown(window, { key: 'm', ctrlKey: true, shiftKey: true });
    await waitFor(() => {
      expect(useChatStore.getState().muted).toBe(true);
    });

    // 4. Open Share Your Screen -> verify Advanced collapsed -> Go Live.
    fireEvent.click(screen.getAllByRole('button', { name: 'Share screen' })[0]);
    const shareDialog = await screen.findByRole('dialog', { name: 'Share Your Screen' });
    expect(within(shareDialog).queryByText('Codec')).toBeNull();
    fireEvent.click(within(shareDialog).getByRole('button', { name: /Go Live/i }));

    await waitFor(() => {
      expect(useChatStore.getState().screenSharing).toBe(true);
      expect(screen.getAllByRole('button', { name: 'Stop screen share' }).length).toBeGreaterThan(0);
    });

    // 5. Switch to Studio Lab (multi-member group), click friend in Members list -> open Verify Safety Number -> mark verified.
    fireEvent.click(screen.getAllByRole('button', { name: 'Studio Lab' })[0]);
    await waitFor(() => {
      expect(useChatStore.getState().activeGroupId).toBe('grp-lab');
      expect(
        (useChatStore.getState().membersByGroup['grp-lab'] ?? []).some(
          (m) => m.peer_id !== DEMO_LOCAL_IDENTITY.peer_id,
        ),
      ).toBe(true);
    });
    const activeMembers = useChatStore.getState().membersByGroup['grp-lab'] ?? [];
    const friend = activeMembers.find((m) => m.peer_id !== DEMO_LOCAL_IDENTITY.peer_id)!;
    const friendRow = screen
      .getAllByRole('button', { name: new RegExp(friend.profile.display_name, 'i') })
      .find((el) => el.classList.contains('chat-member-row'))!;
    fireEvent.click(friendRow);

    const verifyTrigger = await screen.findByRole('button', { name: /Verify Safety Number/i });
    fireEvent.click(verifyTrigger);

    const safetyDialog = await screen.findByRole('dialog', {
      name: new RegExp(`Safety Number for ${friend.profile.display_name}`, 'i'),
    });
    const markBtn = await within(safetyDialog).findByRole('button', {
      name: /Mark as Verified/i,
    });
    fireEvent.click(markBtn);

    await waitFor(() => {
      expect(useChatStore.getState().verifiedPeers[friend.peer_id]).toBe(true);
      expect(within(safetyDialog).getByRole('button', { name: /Verified/i })).toBeTruthy();
    });
    fireEvent.keyDown(document, { key: 'Escape' });

    // 6. Leave voice cleanly.
    fireEvent.click(screen.getByRole('button', { name: 'Disconnect voice' }));
    await waitFor(() => {
      expect(useChatStore.getState().joinedVoiceChannelId).toBeNull();
      expect(screen.queryByRole('status', { name: 'Voice connected' })).toBeNull();
    });
  });

  it('auto-resizes multiline composer on Shift+Enter and resets cleanly on send', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    const composer = screen.getByLabelText('Message #general') as HTMLTextAreaElement;
    Object.defineProperty(composer, 'scrollHeight', {
      configurable: true,
      get: () => (composer.value.includes('\n') ? 190 : 32),
    });

    fireEvent.change(composer, { target: { value: 'line 1\nline 2\nline 3\nline 4\nline 5\nline 6' } });
    await waitFor(() => {
      expect(composer.style.height).toBe('140px');
      expect(composer.style.overflowY).toBe('auto');
    });

    fireEvent.keyDown(composer, { key: 'Enter', shiftKey: false });
    await waitFor(() => {
      expect(composer.value).toBe('');
      expect(composer.style.height).toBe('');
      expect(composer.style.overflowY).toBe('hidden');
    });
  });

  it('Journey 3: Passcode Lock lifecycle -> Cmd+Shift+L wipes RAM & drafts -> wrong passcode error -> unlock restores -> Leave Group returns to WelcomeView', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // Seed a draft in localStorage before enabling passcode.
    useChatStore.getState().setChannelDraft('ch-general', 'top secret draft');
    await waitFor(() => {
      expect(useChatStore.getState().draftByChannel['ch-general']).toBe('top secret draft');
    });

    // 1. Open Settings -> Privacy & Security -> enable Passcode Lock.
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    fireEvent.click(
      await screen.findByRole('button', { name: 'Privacy & Security' }, { timeout: 5000 }),
    );
    fireEvent.click(screen.getByRole('button', { name: /Enable Passcode Lock/i }));
    fireEvent.change(screen.getByLabelText('New passcode'), { target: { value: 'secret123' } });
    fireEvent.change(screen.getByLabelText('Confirm passcode'), { target: { value: 'secret123' } });
    fireEvent.click(screen.getByRole('button', { name: 'Enable' }));

    await waitFor(() => {
      expect(screen.getByText('Passcode Lock is On')).toBeTruthy();
      expect(localStorage.getItem('truongchat.drafts.v1')).toBeNull();
    });

    // Close Settings and press Cmd/Ctrl + Shift + L to lock.
    fireEvent.click(screen.getByRole('button', { name: /Close/i }));
    fireEvent.keyDown(window, { key: 'l', ctrlKey: true, shiftKey: true });

    // 2. Verify LockScreen renders, workspace unmounts, RAM wiped, drafts scrubbed.
    await waitFor(() => {
      expect(screen.getByTestId('lock-screen')).toBeTruthy();
    });
    expect(screen.queryByRole('navigation', { name: 'Groups' })).toBeNull();
    expect(useChatStore.getState().groups).toEqual([]);
    expect(useChatStore.getState().messagesByChannel).toEqual({});
    expect(useChatStore.getState().draftByChannel).toEqual({});
    expect(localStorage.getItem('truongchat.drafts.v1')).toBeNull();

    // 3. Wrong passcode shows friendly error.
    const passInput = screen.getByLabelText('Passcode');
    fireEvent.change(passInput, { target: { value: 'wrongpass' } });
    fireEvent.click(screen.getByRole('button', { name: 'Unlock' }));
    await waitFor(() => {
      expect(screen.getByRole('alert')).toBeTruthy();
    });

    // 4. Right passcode restores workspace.
    fireEvent.change(screen.getByLabelText('Passcode'), { target: { value: 'secret123' } });
    fireEvent.click(screen.getByRole('button', { name: 'Unlock' }));
    await waitFor(() => {
      expect(screen.queryByTestId('lock-screen')).toBeNull();
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // 5. Leave all groups via ConfirmDialog -> returns cleanly to WelcomeView.
    while (useChatStore.getState().groups.length > 0) {
      const currentGroup = useChatStore.getState().groups[0];
      const headerBtn = screen
        .getAllByRole('button')
        .find(
          (b) =>
            b.getAttribute('aria-haspopup') === 'menu' &&
            b.classList.contains('chat-sidebar-group-btn'),
        )!;
      fireEvent.click(headerBtn);
      const menu = await screen.findByRole('menu', { name: 'Group menu' });
      fireEvent.click(within(menu).getByRole('menuitem', { name: /Leave Group/i }));

      const confirmDialog = await screen.findByRole('dialog', { name: 'Leave Group' });
      fireEvent.click(within(confirmDialog).getByRole('button', { name: 'Leave Group' }));

      await waitFor(() => {
        expect(useChatStore.getState().groups.some((g) => g.id === currentGroup.id)).toBe(false);
      });
    }

    await waitFor(() => {
      expect(screen.getByRole('heading', { name: /Welcome to TruongChat/i })).toBeTruthy();
    });
  });

  it('Edge cases: mention safety, inert spoilers/strikethrough, and status popover focus/lock guards', async () => {
    // 1. parseInline must not treat emails as @mentions and must match regex-special names safely.
    const emailTokens = parseInline('mail alice@example.com or @Dr. [A+] now', 0, ['Dr. [A+]']);
    expect(emailTokens.filter((t) => t.type === 'mention').map((t) => t.label)).toEqual([
      '@Dr. [A+]',
    ]);

    // 2. Unclosed spoiler/strike and HTML/SVG text stay pure React text; button supports keyboard reveal.
    const { unmount } = render(
      <MessageContent
        content={'||<script>alert(1)</script>|| and ~~done~~ ||unclosed ~~open <svg onload=1>'}
        customEmotes={[]}
        linkPreview={null}
      />,
    );
    expect(document.querySelector('script')).toBeNull();
    expect(document.querySelector('svg')).toBeNull();
    const spoilerBtn = screen.getByRole('button', { name: 'Reveal spoiler' });
    expect(spoilerBtn.getAttribute('data-revealed')).toBe('false');
    fireEvent.click(spoilerBtn);
    expect(spoilerBtn.getAttribute('data-revealed')).toBe('true');
    expect(spoilerBtn.textContent).toBe('<script>alert(1)</script>');
    expect(screen.getByText('done').tagName).toBe('DEL');
    expect(screen.getByText(/\|\|unclosed/).textContent).toContain('~~open <svg onload=1>');
    unmount();

    // 3. Create a fresh group with two text channels to test mention badge & status popover.
    render(<App />);
    await waitFor(() => {
      expect(screen.getByRole('heading', { name: /Welcome to TruongChat/i })).toBeTruthy();
    });
    const nameInput = screen.getByLabelText('What should friends call you?');
    fireEvent.change(nameInput, { target: { value: 'Dr. [A+]' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => {
      expect(useChatStore.getState().identity?.profile.display_name).toBe('Dr. [A+]');
    });
    const groupInput = screen.getByLabelText('Group name');
    fireEvent.change(groupInput, { target: { value: 'Edge Lab' } });
    fireEvent.click(screen.getByRole('button', { name: /Create Group/i }));
    await waitFor(() => {
      expect(screen.getAllByText('Edge Lab').length).toBeGreaterThan(0);
    });
    const st = useChatStore.getState();
    const group = st.groups.find((g) => g.name === 'Edge Lab')!;
    const secondChannelId = `${group.id}-alerts`;
    act(() => {
      useChatStore.setState((s) => ({
        channelsByGroup: {
          ...s.channelsByGroup,
          [group.id]: [
            ...(s.channelsByGroup[group.id] ?? []),
            {
              id: secondChannelId,
              group_id: group.id,
              name: 'alerts',
              kind: 'Text',
              topic: null,
              position: 2,
              created_at_ms: Date.now(),
              archived: false,
            },
          ],
        },
      }));
    });
    const otherChannel = useChatStore
      .getState()
      .channelsByGroup[group.id].find((c) => c.id === secondChannelId)!;
    if (otherChannel) {
      act(() => {
        useChatStore.setState((s) => ({
          identity: s.identity
            ? { ...s.identity, profile: { ...s.identity.profile, display_name: 'Dr. [A+]' } }
            : s.identity,
        }));
      });
      const mentionAuthor = Object.values(DEMO_MEMBERS)[0].find(
        (m) => m.peer_id !== DEMO_LOCAL_IDENTITY.peer_id,
      )!;
      // Email must NOT increment mentions.
      const beforeMentions = useChatStore.getState().mentionsByChannel[otherChannel.id] ?? 0;
      const emailMsg: ChatMessage = {
        id: 'edge-email-1',
        group_id: group.id,
        channel_id: otherChannel.id,
        author_id: mentionAuthor.peer_id,
        content: 'Reach me at dr. [a+]@example.com please',
        timestamp_ms: Date.now() + 10,
        edited_at_ms: null,
        deleted: false,
        reply_to: null,
        attachments: [],
        reactions: [],
        pinned: false,
        link_preview: null,
      };
      act(() => {
        useChatStore.getState().handleDaemonEvent({ MessageReceived: emailMsg });
        useChatStore.getState().flushPendingEvents();
      });
      expect(useChatStore.getState().mentionsByChannel[otherChannel.id] ?? 0).toBe(beforeMentions);

      // Exact regex-special mention MUST increment mentions.
      const mentionMsg: ChatMessage = {
        ...emailMsg,
        id: 'edge-mention-2',
        content: 'Hey @Dr. [A+] check this',
        timestamp_ms: Date.now() + 20,
      };
      act(() => {
        useChatStore.getState().handleDaemonEvent({ MessageReceived: mentionMsg });
        useChatStore.getState().flushPendingEvents();
      });
      await waitFor(() => {
        expect(useChatStore.getState().mentionsByChannel[otherChannel.id]).toBe(
          beforeMentions + 1,
        );
      });
    }

    // 4. UserStatusPopover closes on Escape (restoring focus) and closes on outside click.
    const profileBtn = screen.getByRole('button', { name: /Set status for/i });
    fireEvent.click(profileBtn);
    await screen.findByRole('dialog', { name: 'Quick status menu' });
    fireEvent.keyDown(document, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Quick status menu' })).toBeNull();
    });
    expect(document.activeElement).toBe(profileBtn);

    fireEvent.click(profileBtn);
    await screen.findByRole('dialog', { name: 'Quick status menu' });
    fireEvent.mouseDown(document.body);
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Quick status menu' })).toBeNull();
    });

    // 5. Popover refuses status edits and closes immediately when lockStatus.locked becomes true.
    fireEvent.click(profileBtn);
    const popover = await screen.findByRole('dialog', { name: 'Quick status menu' });
    const reqSpy = vi.spyOn(daemonClient, 'daemonRequest');
    act(() => {
      useChatStore.setState((s) => ({
        lockStatus: { ...s.lockStatus, enabled: true, locked: true },
      }));
    });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: 'Quick status menu' })).toBeNull();
    });
    fireEvent.click(within(popover).getByRole('button', { name: 'Idle' }));
    expect(reqSpy).not.toHaveBeenCalled();
    reqSpy.mockRestore();
  });
});
