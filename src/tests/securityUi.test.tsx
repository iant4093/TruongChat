import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { App } from '../App';
import { useAppStore } from '../store/useAppStore';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';
import * as daemonClient from '../lib/daemonClient';
import { DEMO_LOCAL_IDENTITY, DEMO_MEMBERS } from '../lib/demoData';

async function resetAppAndLockState(): Promise<void> {
  // Ensure mock daemon passcode lock is disabled cleanly between tests.
  try {
    const res = await daemonClient.daemonRequest('GetLockStatus');
    if (daemonClient.hasVariant(res, 'LockStatus') && res.LockStatus.enabled) {
      if (res.LockStatus.locked) {
        await daemonClient.daemonRequest({ UnlockApp: { passcode: 'secret123' } });
        await daemonClient.daemonRequest({ UnlockApp: { passcode: 'newpass456' } });
      }
      await daemonClient.daemonRequest({ DisablePasscode: { current_passcode: 'secret123' } });
      await daemonClient.daemonRequest({ DisablePasscode: { current_passcode: 'newpass456' } });
    }
  } catch {
    // Ignore cleanup errors when a test spies on daemonRequest.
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
  });
}

describe('Minimalist Passcode Lock, Zero-Leak RAM Wipe & Safety Numbers', () => {
  beforeEach(async () => {
    localStorage.clear();
    await resetAppAndLockState();
  });

  afterEach(async () => {
    vi.restoreAllMocks();
    cleanup();
    await resetAppAndLockState();
  });

  it('hides User Bar lock button when disabled, enables passcode in Privacy & Security, locks and wipes RAM, then unlocks and reloads', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // Lock icon must be hidden when passcode lock is off.
    expect(screen.queryByRole('button', { name: 'Lock app' })).toBeNull();

    // Seed transient sensitive state in RAM to verify lock wipes all of it.
    act(() => {
      useChatStore.setState({
        draftByChannel: { 'ch-general': 'super secret draft' },
        attachmentPreviewUrls: { hash1: 'data:image/png;base64,abc' },
        searchResults: [
          {
            message: {
              id: 'tmp-1',
              group_id: 'grp-lab',
              channel_id: 'ch-general',
              author_id: DEMO_LOCAL_IDENTITY.peer_id,
              timestamp_ms: Date.now(),
              content: 'secret search hit',
              edited_at_ms: null,
              deleted: false,
              reply_to: null,
              attachments: [],
              link_preview: null,
              reactions: [],
              pinned: false,
            },
            snippet: 'secret search hit',
            rank: 100,
          },
        ],
      });
    });

    expect(useChatStore.getState().groups.length).toBeGreaterThan(0);
    expect(Object.keys(useChatStore.getState().messagesByChannel).length).toBeGreaterThan(0);

    // Open Settings -> Privacy & Security.
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    fireEvent.click(
      await screen.findByRole('button', { name: 'Privacy & Security' }, { timeout: 5000 }),
    );

    // Calm green summary card is visible; Advanced section is collapsed by default.
    expect(screen.getByText('End-to-end encrypted')).toBeTruthy();
    expect(screen.queryByTestId('security-advanced-section')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: /^Advanced$/i }));
    expect(screen.getByTestId('security-advanced-section')).toBeTruthy();

    // Enable passcode lock.
    fireEvent.click(screen.getByRole('button', { name: /Enable Passcode Lock/i }));
    fireEvent.change(screen.getByLabelText('New passcode'), { target: { value: 'secret123' } });
    fireEvent.change(screen.getByLabelText('Confirm passcode'), { target: { value: 'secret123' } });
    fireEvent.click(screen.getByRole('button', { name: 'Enable' }));

    await waitFor(() => {
      expect(screen.getByText('Passcode Lock is On')).toBeTruthy();
    });

    // Click Lock Now -> renders LockScreen AND wipes Zustand RAM.
    fireEvent.click(screen.getByRole('button', { name: /Lock Now/i }));

    await waitFor(() => {
      expect(screen.getByTestId('lock-screen')).toBeTruthy();
    });

    const lockedState = useChatStore.getState();
    expect(lockedState.lockStatus.locked).toBe(true);
    expect(lockedState.groups).toEqual([]);
    expect(lockedState.channelsByGroup).toEqual({});
    expect(lockedState.membersByGroup).toEqual({});
    expect(lockedState.messagesByChannel).toEqual({});
    expect(lockedState.searchResults).toEqual([]);
    expect(lockedState.draftByChannel).toEqual({});
    expect(lockedState.attachmentPreviewUrls).toEqual({});
    expect(lockedState.voiceByGroup).toEqual({});
    expect(lockedState.identity).toBeNull();
    expect(lockedState.activeModal).toBeNull();
    expect(lockedState.quickSwitcherOpen).toBe(false);
    expect(useAppStore.getState().page).toBe('home');

    // Sensitive channel names are not in the DOM while locked.
    expect(screen.queryByText('Studio Lab')).toBeNull();

    // Incoming MessageReceived event while locked must be ignored.
    useChatStore.getState().handleDaemonEvent({
      MessageReceived: {
        id: 'leak-1',
        group_id: 'grp-lab',
        channel_id: 'ch-general',
        author_id: DEMO_LOCAL_IDENTITY.peer_id,
        timestamp_ms: Date.now(),
        content: 'should not leak',
        edited_at_ms: null,
        deleted: false,
        reply_to: null,
        attachments: [],
        link_preview: null,
        reactions: [],
        pinned: false,
      },
    });
    useChatStore.getState().flushPendingEvents();
    expect(useChatStore.getState().messagesByChannel).toEqual({});

    // Eye toggle switches password <-> text cleanly.
    const passInput = screen.getByLabelText('Passcode') as HTMLInputElement;
    expect(passInput.type).toBe('password');
    fireEvent.click(screen.getByRole('button', { name: 'Show passcode' }));
    expect(passInput.type).toBe('text');
    fireEvent.click(screen.getByRole('button', { name: 'Hide passcode' }));
    expect(passInput.type).toBe('password');

    // Wrong passcode shows friendly inline error and stays locked.
    fireEvent.change(passInput, { target: { value: 'wrongpass' } });
    fireEvent.click(screen.getByRole('button', { name: 'Unlock' }));

    await waitFor(() => {
      expect(screen.getByRole('alert').textContent).toContain('Incorrect passcode');
    });
    expect(useChatStore.getState().lockStatus.locked).toBe(true);

    // Right passcode unlocks and reloads groups & messages cleanly.
    fireEvent.change(passInput, { target: { value: 'secret123' } });
    fireEvent.click(screen.getByRole('button', { name: 'Unlock' }));

    await waitFor(() => {
      expect(screen.queryByTestId('lock-screen')).toBeNull();
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    expect(useChatStore.getState().groups.length).toBeGreaterThan(0);
    expect(Object.keys(useChatStore.getState().messagesByChannel).length).toBeGreaterThan(0);

    // Lock icon in User Bar is now VISIBLE because passcode lock is enabled.
    expect(screen.getByRole('button', { name: 'Lock app' })).toBeTruthy();

    // Cmd/Ctrl + Shift + L immediately locks the app and wipes RAM again.
    fireEvent.keyDown(window, { key: 'L', metaKey: true, shiftKey: true });

    await waitFor(() => {
      expect(screen.getByTestId('lock-screen')).toBeTruthy();
    });
    expect(useChatStore.getState().groups).toEqual([]);
    expect(useChatStore.getState().messagesByChannel).toEqual({});
  });

  it('shows cooldown countdown when retry_after_ms > 0 on LockScreen', () => {
    useChatStore.setState({
      ready: true,
      lockStatus: {
        enabled: true,
        locked: true,
        auto_lock_minutes: 15,
        failed_attempts: 5,
        retry_after_ms: 8000,
        storage_encrypted_at_rest: true,
      },
    });

    render(<App />);

    expect(screen.getByTestId('lock-screen')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toMatch(/Too many tries\. Try again in \d+ s\./);
    expect((screen.getByLabelText('Passcode') as HTMLInputElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Unlock' }) as HTMLButtonElement).disabled).toBe(
      true,
    );
  });

  it('throttles TouchActivity pings to at most once every 30s when active', async () => {
    const reqSpy = vi.spyOn(daemonClient, 'daemonRequest');
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(1_000_000);

    useChatStore.setState({
      lockStatus: {
        enabled: true,
        locked: false,
        auto_lock_minutes: 15,
        failed_attempts: 0,
        retry_after_ms: 0,
        storage_encrypted_at_rest: true,
      },
    });

    useChatStore.getState().touchActivity();
    useChatStore.getState().touchActivity();
    expect(reqSpy.mock.calls.filter(([r]) => r === 'TouchActivity').length).toBe(1);

    nowSpy.mockReturnValue(1_031_000);
    useChatStore.getState().touchActivity();
    expect(reqSpy.mock.calls.filter(([r]) => r === 'TouchActivity').length).toBe(2);
  });

  it('opens Verify Safety Number from Member Popover, renders 12 groups, and toggles Verified badge', async () => {
    const friend = DEMO_MEMBERS['grp-lab'].find((m) => m.peer_id !== DEMO_LOCAL_IDENTITY.peer_id)!;

    render(<App />);

    const membersRail = await screen.findByLabelText('Members');
    await waitFor(() => {
      expect(within(membersRail).getByText(friend.profile.display_name)).toBeTruthy();
    });

    // Click friend in Members list to open popover.
    fireEvent.click(
      within(membersRail).getByRole('button', { name: new RegExp(friend.profile.display_name) }),
    );
    const verifyBtn = await screen.findByRole('button', { name: /Verify Safety Number/i });
    fireEvent.click(verifyBtn);

    // SafetyNumberModal opens and displays 12 5-digit groups.
    await waitFor(() => {
      expect(screen.getByTestId('safety-number-grid')).toBeTruthy();
    });
    const grid = screen.getByTestId('safety-number-grid');
    expect(grid.querySelectorAll('.chat-safety-cell').length).toBe(12);
    expect(screen.getByText(/Not yet verified/i)).toBeTruthy();

    // Mark as Verified -> calls SetPeerVerified and updates verified badge in Members list.
    fireEvent.click(screen.getByRole('button', { name: /Mark as Verified/i }));

    await waitFor(() => {
      expect(screen.getByRole('button', { name: /Remove Verification/i })).toBeTruthy();
    });
    expect(useChatStore.getState().verifiedPeers[friend.peer_id]).toBe(true);

    // Close modal -> verified shield-check icon shows next to friend in Members list.
    fireEvent.click(screen.getByRole('button', { name: 'Close safety number' }));
    await waitFor(() => {
      expect(screen.queryByTestId('safety-number-grid')).toBeNull();
    });
    expect(within(membersRail).getByLabelText('Verified')).toBeTruthy();

    // Re-open and remove verification.
    fireEvent.click(
      within(membersRail).getByRole('button', { name: new RegExp(friend.profile.display_name) }),
    );
    fireEvent.click(await screen.findByRole('button', { name: /Verify Safety Number/i }));
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /Remove Verification/i })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole('button', { name: /Remove Verification/i }));

    await waitFor(() => {
      expect(useChatStore.getState().verifiedPeers[friend.peer_id]).toBe(false);
    });
  });
});
