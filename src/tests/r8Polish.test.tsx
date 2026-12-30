import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type {
  AppLockStatus,
  ChannelMeta,
  DaemonEvent,
  DaemonRequest,
  DaemonResponse,
  DaemonStatus,
  GroupSummary,
  MemberRecord,
  VoicePresenceSnapshot,
  VoiceRosterEntry,
} from '../types/ipc';
import { App } from '../App';
import { LockScreen } from '../components/chat/LockScreen';
import { MessageComposer } from '../components/chat/MessageComposer';
import { ShortcutsModal } from '../components/chat/ShortcutsModal';
import { WelcomeView } from '../components/chat/WelcomeView';
import * as daemonClient from '../lib/daemonClient';
import { useAppStore } from '../store/useAppStore';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';
import { TrayApp } from '../tray/TrayApp';

const LOCAL_PEER = 'a'.repeat(64);
const GROUP_ID = 'grp-r8';

const CHANNELS: ChannelMeta[] = [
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
    id: 'ch-muted-unread',
    group_id: GROUP_ID,
    name: 'noisy',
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
    id: 'ch-builds',
    group_id: GROUP_ID,
    name: 'builds',
    kind: 'Text',
    topic: null,
    position: 3,
    created_at_ms: 4,
    archived: false,
  },
  {
    id: 'ch-read',
    group_id: GROUP_ID,
    name: 'archive',
    kind: 'Text',
    topic: null,
    position: 4,
    created_at_ms: 5,
    archived: false,
  },
  {
    id: 'ch-random',
    group_id: GROUP_ID,
    name: 'random',
    kind: 'Text',
    topic: null,
    position: 5,
    created_at_ms: 6,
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

const ONLINE_STATUS: DaemonStatus = {
  running: true,
  protocol_version: 1,
  peer_id: LOCAL_PEER,
  device_id: 'dev-1',
  health: 'DirectMesh',
  connected_peers: 5,
  active_groups: 3,
  uptime_secs: 120,
  relay_url: 'https://relay.iroh.network',
};

const SAMPLE_GROUPS: GroupSummary[] = [
  {
    id: GROUP_ID,
    name: 'Private Crew',
    description: 'Secret group',
    icon_blob: null,
    current_epoch: 1,
    member_count: 4,
    unread_count: 7,
    mention_count: 2,
    created_at_ms: 1,
  },
];

/** The Lounge with this computer in it, or with `me` null after it left. */
function voiceRoom(me: Partial<VoiceRosterEntry> | null = {}): VoicePresenceSnapshot {
  const entry = (peer_id: string, over: Partial<VoiceRosterEntry> = {}): VoiceRosterEntry => ({
    peer_id,
    channel_id: 'ch-voice',
    muted: false,
    deafened: false,
    speaking: false,
    screen_sharing: false,
    screen_fps: null,
    screen_resolution: null,
    joined_at_ms: 1,
    ...over,
  });
  return {
    group_id: GROUP_ID,
    channel_id: 'ch-voice',
    participants: [...(me ? [entry(LOCAL_PEER, me)] : []), entry('b'.repeat(64))],
    active_screen_sharer: me?.screen_sharing ? LOCAL_PEER : null,
    loopback_ws_url: null,
    loopback_ws_token: null,
  };
}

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
    groups: SAMPLE_GROUPS,
    activeGroupId: GROUP_ID,
    activeChannelId: 'ch-general',
    joinedVoiceChannelId: null,
    stageMode: 'text',
    channelsByGroup: { [GROUP_ID]: CHANNELS },
    membersByGroup: { [GROUP_ID]: [LOCAL_MEMBER] },
    messagesByChannel: {
      'ch-general': [],
      'ch-muted-unread': [],
      'ch-builds': [],
      'ch-read': [],
      'ch-random': [],
    },
    draftByChannel: {},
    unreadByChannel: {
      'ch-muted-unread': 9,
      'ch-builds': 3,
      'ch-random': 2,
    },
    mutedChannelIds: {
      'ch-muted-unread': true,
    },
    pendingAttachments: [],
    attachmentPreviewUrls: {},
    replyToMessage: null,
    sendErrorByChannel: {},
    voiceByGroup: { [GROUP_ID]: [] },
    activeModal: null,
    quickSwitcherOpen: false,
    shortcutsModalOpen: false,
    screenShareModalOpen: false,
    safetyNumberPeerId: null,
    ...overrides,
  });
}

describe('r8 deep UX, tray lock security & edge-case polish', () => {
  beforeEach(() => {
    localStorage.clear();
    seedStore();
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  describe('TrayApp passcode lock zero-leak security', () => {
    it('renders zero-leak locked view on initial locked status and never fetches groups', async () => {
      const lockedStatus: AppLockStatus = {
        ...DEFAULT_LOCK_STATUS,
        enabled: true,
        locked: true,
      };
      const reqSpy = vi
        .spyOn(daemonClient, 'daemonRequest')
        .mockImplementation(async (req: DaemonRequest): Promise<DaemonResponse> => {
          if (req === 'GetLockStatus') return { LockStatus: lockedStatus };
          if (req === 'ListGroups') return { Groups: SAMPLE_GROUPS };
          return 'Ack';
        });
      const statusSpy = vi.spyOn(daemonClient, 'getDaemonStatus').mockResolvedValue(ONLINE_STATUS);
      vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockResolvedValue(() => {});

      render(<TrayApp />);

      await waitFor(() => {
        expect(screen.getByText('Open TruongChat to unlock')).toBeTruthy();
      });

      expect(screen.getAllByText('Locked').length).toBeGreaterThanOrEqual(1);
      expect(screen.queryByText('Unread')).toBeNull();
      expect(screen.queryByText('Groups')).toBeNull();
      expect(screen.queryByText('7')).toBeNull();
      expect(screen.queryByRole('button', { name: /Mute|Unmute/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Deafen|Undeafen/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Share Screen|Stop Share/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Leave Call/i })).toBeNull();
      expect(reqSpy).not.toHaveBeenCalledWith('ListGroups');
      expect(statusSpy).not.toHaveBeenCalled();
    });

    it('clears cached unread/group/voice state on AppLocked and restores cleanly on AppUnlocked', async () => {
      let currentLocked = false;
      let eventHandler: ((ev: DaemonEvent) => void) | null = null;

      vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
        async (req: DaemonRequest): Promise<DaemonResponse> => {
          if (req === 'GetLockStatus') {
            return {
              LockStatus: {
                ...DEFAULT_LOCK_STATUS,
                enabled: true,
                locked: currentLocked,
              },
            };
          }
          if (req === 'ListGroups') {
            return { Groups: SAMPLE_GROUPS };
          }
          if (typeof req === 'object' && 'ListChannels' in req) {
            return { Channels: CHANNELS };
          }
          if (typeof req === 'object' && 'GetVoicePresence' in req) {
            return { VoicePresence: [voiceRoom({ muted: true })] };
          }
          return 'Ack';
        },
      );
      vi.spyOn(daemonClient, 'getDaemonStatus').mockResolvedValue(ONLINE_STATUS);
      vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockImplementation(async (cb) => {
        eventHandler = cb;
        return () => {
          eventHandler = null;
        };
      });

      render(<TrayApp />);

      await waitFor(() => {
        expect(screen.getByText('Unread')).toBeTruthy();
        expect(screen.getByText('7')).toBeTruthy();
        expect(screen.getByRole('button', { name: /Unmute/i })).toBeTruthy();
      });

      // Emit AppLocked while tray is open.
      currentLocked = true;
      await act(async () => {
        eventHandler?.('AppLocked');
      });

      await waitFor(() => {
        expect(screen.getByText('Open TruongChat to unlock')).toBeTruthy();
      });
      expect(screen.queryByText('Unread')).toBeNull();
      expect(screen.queryByText('7')).toBeNull();
      expect(screen.queryByText('3')).toBeNull();
      expect(screen.queryByText(/Lounge/)).toBeNull();
      expect(screen.queryByRole('button', { name: /Mute|Unmute/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Deafen|Undeafen/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Share Screen|Stop Share/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Leave Call/i })).toBeNull();

      // Emit AppUnlocked -> refreshes and restores unread/groups/controls.
      currentLocked = false;
      await act(async () => {
        eventHandler?.({
          AppUnlocked: {
            ...DEFAULT_LOCK_STATUS,
            enabled: true,
            locked: false,
          },
        });
      });

      await waitFor(() => {
        expect(screen.getByText('Unread')).toBeTruthy();
        expect(screen.getByText('7')).toBeTruthy();
        expect(screen.getByRole('button', { name: /Unmute/i })).toBeTruthy();
      });
    });

    it('ignores stale in-flight ListGroups response if AppLocked fires mid-refresh', async () => {
      let eventHandler: ((ev: DaemonEvent) => void) | null = null;
      let resolveGroups!: (res: DaemonResponse) => void;

      vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
        async (req: DaemonRequest): Promise<DaemonResponse> => {
          if (req === 'GetLockStatus') {
            return { LockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: false } };
          }
          if (req === 'ListGroups') {
            return await new Promise<DaemonResponse>((resolve) => {
              resolveGroups = resolve;
            });
          }
          return 'Ack';
        },
      );
      vi.spyOn(daemonClient, 'getDaemonStatus').mockResolvedValue(ONLINE_STATUS);
      vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockImplementation(async (cb) => {
        eventHandler = cb;
        return () => {
          eventHandler = null;
        };
      });

      render(<TrayApp />);

      await waitFor(() => {
        expect(resolveGroups).toBeTypeOf('function');
      });

      await act(async () => {
        eventHandler?.('AppLocked');
      });
      await act(async () => {
        resolveGroups({ Groups: SAMPLE_GROUPS });
      });

      expect(screen.getByText('Open TruongChat to unlock')).toBeTruthy();
      expect(screen.queryByText('7')).toBeNull();
      expect(screen.queryByText('Unread')).toBeNull();
    });

    it('stays fail-closed and never fetches groups or status when GetLockStatus fails', async () => {
      const reqSpy = vi
        .spyOn(daemonClient, 'daemonRequest')
        .mockImplementation(async (req: DaemonRequest): Promise<DaemonResponse> => {
          if (req === 'GetLockStatus') throw new Error('daemon unreachable');
          if (req === 'ListGroups') return { Groups: SAMPLE_GROUPS };
          return 'Ack';
        });
      const statusSpy = vi.spyOn(daemonClient, 'getDaemonStatus').mockResolvedValue(ONLINE_STATUS);
      vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockResolvedValue(() => {});

      render(<TrayApp />);

      await waitFor(() => {
        expect(reqSpy).toHaveBeenCalledWith('GetLockStatus');
      });

      expect(screen.getAllByText('Checking…').length).toBeGreaterThanOrEqual(1);
      expect(screen.queryByText('Unread')).toBeNull();
      expect(screen.queryByText('Groups')).toBeNull();
      expect(screen.queryByRole('button', { name: /Mute|Unmute/i })).toBeNull();
      expect(reqSpy).not.toHaveBeenCalledWith('ListGroups');
      expect(statusSpy).not.toHaveBeenCalled();
    });
  });

  describe('one call shared by the main window and the mini view', () => {
    it('mini view shows the call it was opened during and follows every change', async () => {
      let emit: ((ev: DaemonEvent) => void) | null = null;
      vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
        async (req: DaemonRequest): Promise<DaemonResponse> => {
          if (req === 'GetLockStatus') return { LockStatus: DEFAULT_LOCK_STATUS };
          if (req === 'ListGroups') return { Groups: SAMPLE_GROUPS };
          if (typeof req === 'object' && 'ListChannels' in req) return { Channels: CHANNELS };
          if (typeof req === 'object' && 'GetVoicePresence' in req)
            return { VoicePresence: [voiceRoom()] };
          return 'Ack';
        },
      );
      vi.spyOn(daemonClient, 'getDaemonStatus').mockResolvedValue(ONLINE_STATUS);
      vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockImplementation(async (cb) => {
        emit = cb;
        return () => {};
      });
      const button = (name: string) => screen.getByRole('button', { name }) as HTMLButtonElement;

      render(<TrayApp />);
      await waitFor(() => expect(screen.getByText('Lounge')).toBeTruthy());
      expect(screen.getByText('In a call')).toBeTruthy();
      for (const name of ['Mute', 'Deafen', 'Share Screen', 'Leave Call'])
        expect(button(name).disabled).toBe(false);

      act(() =>
        emit?.({
          VoicePresenceChanged: voiceRoom({ muted: true, deafened: true, screen_sharing: true }),
        }),
      );
      for (const name of ['Unmute', 'Undeafen', 'Stop Sharing']) expect(button(name)).toBeTruthy();

      act(() => emit?.({ VoicePresenceChanged: voiceRoom(null) }));
      expect(screen.getByText('Not in a call')).toBeTruthy();
      for (const name of ['Mute', 'Deafen', 'Share Screen', 'Leave Call'])
        expect(button(name).disabled).toBe(true);
    });

    it('main window follows mute, sharing and leaving done from the mini view', () => {
      const store = useChatStore.getState;
      store().handleDaemonEvent({ VoicePresenceChanged: voiceRoom({ muted: true }) });
      expect(store().joinedVoiceChannelId).toBe('ch-voice');
      expect(store().muted).toBe(true);

      store().handleDaemonEvent({ VoicePresenceChanged: voiceRoom({ screen_sharing: true }) });
      expect(store().muted).toBe(false);
      expect(store().screenSharing).toBe(true);

      store().handleDaemonEvent({ VoicePresenceChanged: voiceRoom(null) });
      expect(store().joinedVoiceChannelId).toBeNull();
      expect(store().screenSharing).toBe(false);
    });
  });

  describe('Alt + Shift + ArrowUp / ArrowDown next-unread channel jump', () => {
    it('jumps strictly between unread unmuted text channels and wraps cleanly', () => {
      const selectSpy = vi.fn().mockImplementation(async (channelId: string) => {
        useChatStore.setState({ activeChannelId: channelId });
      });
      const bootstrapSpy = vi.fn().mockResolvedValue(undefined);
      seedStore({ selectChannel: selectSpy, bootstrap: bootstrapSpy });

      render(<App />);

      // general -> skips muted unread & voice -> builds
      fireEvent.keyDown(window, { key: 'ArrowDown', altKey: true, shiftKey: true });
      expect(selectSpy).toHaveBeenLastCalledWith('ch-builds');

      // builds -> skips read -> random
      fireEvent.keyDown(window, { key: 'ArrowDown', altKey: true, shiftKey: true });
      expect(selectSpy).toHaveBeenLastCalledWith('ch-random');

      // random -> wraps around, skips general (read) & muted unread & voice -> builds
      fireEvent.keyDown(window, { key: 'ArrowDown', altKey: true, shiftKey: true });
      expect(selectSpy).toHaveBeenLastCalledWith('ch-builds');

      // ArrowUp from builds -> wraps backwards -> random
      fireEvent.keyDown(window, { key: 'ArrowUp', altKey: true, shiftKey: true });
      expect(selectSpy).toHaveBeenLastCalledWith('ch-random');

      // Respects modal guard
      selectSpy.mockClear();
      act(() => {
        useChatStore.setState({ activeModal: { kind: 'invite-ticket', groupId: GROUP_ID } });
      });
      fireEvent.keyDown(window, { key: 'ArrowDown', altKey: true, shiftKey: true });
      expect(selectSpy).not.toHaveBeenCalled();

      // Respects lock guard
      act(() => {
        useChatStore.setState({
          activeModal: null,
          lockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: true },
        });
      });
      fireEvent.keyDown(window, { key: 'ArrowUp', altKey: true, shiftKey: true });
      expect(selectSpy).not.toHaveBeenCalled();
    });

    it('documents Alt/Option + Shift + Up/Down unread channel jump in ShortcutsModal', () => {
      render(<ShortcutsModal open={true} onClose={vi.fn()} />);
      expect(screen.getByText('Previous / next unread channel')).toBeTruthy();
    });
  });

  describe('LockScreen empty & whitespace-only submit guard', () => {
    it('ignores empty and whitespace-only submits without calling unlockApp', () => {
      const unlockSpy = vi.fn().mockResolvedValue({ ok: true });
      seedStore({
        lockStatus: { ...DEFAULT_LOCK_STATUS, enabled: true, locked: true },
        unlockApp: unlockSpy,
      });

      const { container } = render(<LockScreen />);
      const input = screen.getByLabelText('Passcode');
      const submitBtn = screen.getByRole('button', { name: 'Unlock' }) as HTMLButtonElement;
      const form = container.querySelector('form')!;

      // Empty submit
      expect(submitBtn.disabled).toBe(true);
      fireEvent.submit(form);
      expect(unlockSpy).not.toHaveBeenCalled();

      // Whitespace-only submit
      fireEvent.change(input, { target: { value: '   \t  ' } });
      expect(submitBtn.disabled).toBe(true);
      fireEvent.submit(form);
      expect(unlockSpy).not.toHaveBeenCalled();
      expect(screen.getByRole('alert').textContent).toContain('Enter your passcode');
    });
  });

  describe('MessageComposer character counter & double-Enter send guard', () => {
    it('hides counter for normal messages and shows warning counter above 13,000 chars', () => {
      render(<MessageComposer />);
      const textarea = screen.getByLabelText('Message #general');

      // Normal message: zero counter clutter
      fireEvent.change(textarea, { target: { value: 'hello world' } });
      expect(screen.queryByTestId('composer-char-count')).toBeNull();

      // Exactly 13,000 chars: still hidden
      fireEvent.change(textarea, { target: { value: 'a'.repeat(13_000) } });
      expect(screen.queryByTestId('composer-char-count')).toBeNull();

      // 13,500 chars: warning counter visible (not over 16,384)
      fireEvent.change(textarea, { target: { value: 'a'.repeat(13_500) } });
      const counter = screen.getByTestId('composer-char-count');
      expect(counter.textContent).toContain('13,500');
      expect(counter.textContent).toContain('16,384');
      expect(counter.className).not.toContain('is-over-limit');

      // Over 16,384 bytes: over-limit styling active
      fireEvent.change(textarea, { target: { value: 'a'.repeat(16_500) } });
      expect(screen.getByTestId('composer-char-count').className).toContain('is-over-limit');
    });

    it('guards against rapid double-Enter duplicate sends while a send is in-flight', async () => {
      let resolveSend!: (res: { ok: boolean }) => void;
      const sendSpy = vi.fn().mockImplementation(
        () =>
          new Promise<{ ok: boolean }>((resolve) => {
            resolveSend = resolve;
          }),
      );
      seedStore({ sendMessage: sendSpy });

      render(<MessageComposer />);
      const textarea = screen.getByLabelText('Message #general');

      fireEvent.change(textarea, { target: { value: 'ship it' } });
      fireEvent.keyDown(textarea, { key: 'Enter' });
      fireEvent.keyDown(textarea, { key: 'Enter' });

      expect(sendSpy).toHaveBeenCalledTimes(1);

      await act(async () => {
        resolveSend({ ok: true });
      });

      await waitFor(() => {
        expect((textarea as HTMLTextAreaElement).value).toBe('');
      });
    });
  });

  describe('WelcomeView double-submit guard & input trimming', () => {
    it('prevents duplicate group creation on rapid double-submit and trims group name', async () => {
      let resolveCreate!: (res: { ok: boolean }) => void;
      const createSpy = vi.fn().mockImplementation(
        () =>
          new Promise<{ ok: boolean }>((resolve) => {
            resolveCreate = resolve;
          }),
      );
      seedStore({ groups: [], createGroup: createSpy });

      render(<WelcomeView />);
      const input = screen.getByLabelText('Group name');
      const createBtn = screen.getByRole('button', { name: /Create Group/i }) as HTMLButtonElement;
      const form = input.closest('form')!;

      fireEvent.change(input, { target: { value: '  Weekend Crew  ' } });
      fireEvent.submit(form);
      fireEvent.submit(form);

      expect(createSpy).toHaveBeenCalledTimes(1);
      expect(createSpy).toHaveBeenCalledWith('Weekend Crew', null);
      expect(createBtn.disabled).toBe(true);

      await act(async () => {
        resolveCreate({ ok: true });
      });

      await waitFor(() => {
        expect(createBtn.disabled).toBe(false);
      });
    });
  });
});
