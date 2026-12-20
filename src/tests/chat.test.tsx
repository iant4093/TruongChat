import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { App } from '../App';
import { useAppStore } from '../store/useAppStore';
import { useChatStore } from '../store/useChatStore';
import * as daemonClient from '../lib/daemonClient';
import type { DaemonRequest, DaemonResponse } from '../types/ipc';

beforeEach(() => {
  useAppStore.setState({ page: 'home' });
  useChatStore.getState().dispose();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  useChatStore.getState().dispose();
});

describe('TruongChat Discord-style UX workspace', () => {
  it('renders the clean 4-pane Discord workspace with search, spellCheck, User Bar, and Members list', async () => {
    const { container } = render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // Search input must be <input type="search"> so appShell.ts Cmd/Ctrl+F focuses it
    const searchInput = screen.getByRole('searchbox', { name: /search messages/i });
    expect(searchInput.getAttribute('type')).toBe('search');

    // Noisy mesh pill should NOT appear in the top titlebar
    expect(container.querySelector('.chat-mesh-pill')).toBeNull();

    // Composer textarea must override global spellcheck=false
    const composer = screen.getByLabelText(/message #general/i);
    expect(composer.getAttribute('spellcheck')).toBe('true');

    // 4-pane landmarks + classic Discord User Bar
    expect(screen.getByRole('navigation', { name: 'Groups' })).toBeTruthy();
    expect(screen.getByLabelText('Channels')).toBeTruthy();
    expect(screen.getByLabelText('User controls')).toBeTruthy();
    expect(screen.getByRole('log', { name: 'Message timeline' })).toBeTruthy();
    expect(screen.getByLabelText('Members')).toBeTruthy();

    // Voice Connected bar is hidden when idle
    expect(screen.queryByLabelText('Voice connected')).toBeNull();
  });

  it('shows the Welcome Start Screen when there are no groups and supports display name & group creation', async () => {
    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
      async (req: DaemonRequest): Promise<DaemonResponse> => {
        if (req === 'GetIdentity') {
          return {
            Identity: {
              peer_id: 'a'.repeat(64),
              device_id: 'dev-1',
              x25519_pubkey: 'b'.repeat(64),
              profile: {
                display_name: '',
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
        if (req === 'ListGroups') return { Groups: [] };
        if (typeof req === 'object' && 'UpdateProfile' in req) {
          return {
            Identity: {
              peer_id: 'a'.repeat(64),
              device_id: 'dev-1',
              x25519_pubkey: 'b'.repeat(64),
              profile: req.UpdateProfile.profile,
              devices: [],
            },
          };
        }
        if (typeof req === 'object' && 'CreateGroup' in req) {
          return {
            GroupCreated: {
              id: 'grp-new',
              name: req.CreateGroup.name,
              description: null,
              icon_blob: null,
              current_epoch: 1,
              member_count: 1,
              unread_count: 0,
              mention_count: 0,
              created_at_ms: Date.now(),
            },
          };
        }
        if (typeof req === 'object' && 'ListChannels' in req) {
          return {
            Channels: [
              {
                id: 'ch-new-general',
                group_id: 'grp-new',
                name: 'general',
                topic: null,
                kind: 'Text',
                position: 0,
                created_at_ms: Date.now(),
                archived: false,
              },
              {
                id: 'vc-new-lounge',
                group_id: 'grp-new',
                name: 'Lounge',
                topic: null,
                kind: 'Voice',
                position: 1,
                created_at_ms: Date.now(),
                archived: false,
              },
            ],
          };
        }
        if (typeof req === 'object' && 'ListMembers' in req) return { Members: [] };
        if (typeof req === 'object' && 'ListCustomEmotes' in req) return { CustomEmotes: [] };
        if (typeof req === 'object' && 'GetVoicePresence' in req) return { VoicePresence: [] };
        if (typeof req === 'object' && 'GetMessages' in req) {
          return { Messages: { messages: [], has_more: false } };
        }
        return 'Ack';
      },
    );

    render(<App />);

    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'Welcome to TruongChat' })).toBeTruthy();
    });

    const nameInput = screen.getByLabelText('What should friends call you?');
    fireEvent.change(nameInput, { target: { value: 'Alex' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => {
      expect(useChatStore.getState().identity?.profile.display_name).toBe('Alex');
    });

    // Invalid invite code gives friendly feedback
    fireEvent.change(screen.getByLabelText('Invite code'), { target: { value: 'bad-code' } });
    fireEvent.click(screen.getByRole('button', { name: 'Join Group' }));
    await waitFor(() => {
      expect(screen.getByRole('alert').textContent).toContain('truongchat://invite/');
    });

    // Create Group jumps straight into #general with Welcome starter banner
    fireEvent.change(screen.getByLabelText('Group name'), { target: { value: 'Game Night' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create Group' }));

    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'Welcome to #general!' })).toBeTruthy();
      expect(screen.getAllByRole('button', { name: 'Invite Friends' }).length).toBeGreaterThanOrEqual(2);
      expect(screen.getByRole('button', { name: /Join Lounge Voice/i })).toBeTruthy();
    });
  });

  it('auto-generates an invite code immediately when opening Invite Friends', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Invite People' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Invite People' }));

    await waitFor(() => {
      expect(screen.getByRole('dialog', { name: /Invite friends to Studio Lab/i })).toBeTruthy();
      const input = screen.getByLabelText('Invite code') as HTMLInputElement;
      expect(input.value).toContain('truongchat://invite/');
    });

    expect(screen.getByRole('button', { name: 'Copy Invite' })).toBeTruthy();
  });

  it('opens the Member Popover with 0-200% User Volume slider and Pinned Messages popover in titlebar', async () => {
    render(<App />);

    const membersPane = await waitFor(() => screen.getByLabelText('Members'));
    await waitFor(() => {
      expect(within(membersPane).getByRole('button', { name: /Maya Chen/i })).toBeTruthy();
    });

    fireEvent.click(within(membersPane).getByRole('button', { name: /Maya Chen/i }));

    await waitFor(() => {
      expect(screen.getByRole('dialog', { name: 'Maya Chen profile' })).toBeTruthy();
      expect(screen.getByLabelText('Volume for Maya Chen')).toBeTruthy();
    });

    const slider = screen.getByLabelText('Volume for Maya Chen') as HTMLInputElement;
    expect(slider.min).toBe('0');
    expect(slider.max).toBe('200');
    fireEvent.change(slider, { target: { value: '140' } });
    expect(Object.values(useChatStore.getState().memberVolumes)).toContain(140);

    fireEvent.click(screen.getByRole('button', { name: 'Pinned messages' }));
    await waitFor(() => {
      expect(screen.getByRole('dialog', { name: 'Pinned messages' })).toBeTruthy();
    });
  });

  it('switches groups and displays the 10/10 full indicator in Members', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Weekend Crew' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Weekend Crew' }));

    await waitFor(() => {
      expect(screen.getByText('10 / 10')).toBeTruthy();
    });
    expect(screen.getByText(/Group is full/i)).toBeTruthy();
  });

  it('joins a voice channel, shows Voice Connected panel, and opens the clean voice stage', async () => {
    render(<App />);

    const channelsPane = await waitFor(() => screen.getByLabelText('Channels'));
    await waitFor(() => {
      expect(within(channelsPane).getByRole('button', { name: 'Pairing Stage' })).toBeTruthy();
    });

    fireEvent.click(within(channelsPane).getByRole('button', { name: 'Pairing Stage' }));

    await waitFor(() => {
      expect(screen.getByLabelText('Voice connected')).toBeTruthy();
      expect(screen.getByLabelText('Voice and screen share stage')).toBeTruthy();
      expect(screen.getByLabelText('Screen share canvas')).toBeTruthy();
      expect(screen.getByRole('button', { name: 'Leave Call' })).toBeTruthy();
    });
  });

  it('renders XSS and raw SVG payloads safely as inert text', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByLabelText(/message #general/i)).toBeTruthy();
    });

    const payload = '<script>window.__xss=1</script><svg onload="window.__svg=1"></svg>';
    const composer = screen.getByLabelText(/message #general/i);
    fireEvent.change(composer, { target: { value: payload } });
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }));

    await waitFor(() => {
      expect(screen.getByText(payload)).toBeTruthy();
    });

    const sentNode = screen.getByText(payload);
    const sentContainer = sentNode.closest('.chat-message-content');
    expect(sentContainer).not.toBeNull();
    expect(sentContainer?.querySelector('script')).toBeNull();
    expect(sentContainer?.querySelector('svg')).toBeNull();
  });

  it('validates invite code format in Add a Group modal', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Add a Group' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Add a Group' }));
    fireEvent.click(screen.getByRole('button', { name: 'Join a Group' }));

    const input = screen.getByLabelText('Invite Code');
    fireEvent.change(input, { target: { value: 'https://evil.example/invite' } });
    fireEvent.click(screen.getByRole('button', { name: 'Join Group' }));

    await waitFor(() => {
      expect(screen.getByRole('alert').textContent).toContain('truongchat://invite/');
    });
  });

  it('opens Settings modal with plain 5-tab nav, collapsed Backup section, and ThemePicker', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    expect(useAppStore.getState().page).toBe('settings');

    // Appearance tab opens first with synced ThemePicker
    expect(screen.getByText('Theme')).toBeTruthy();
    expect(screen.getByRole('radiogroup', { name: 'Theme' })).toBeTruthy();

    // My Account tab keeps Backup & Linked Devices collapsed by default
    fireEvent.click(screen.getByRole('button', { name: 'My Account' }));
    expect(screen.getByRole('button', { name: /Account Backup & Linked Devices/i })).toBeTruthy();
    expect(screen.queryByTestId('account-backup-section')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: /Account Backup & Linked Devices/i }));
    expect(screen.getByTestId('account-backup-section')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Close settings' }));
    expect(useAppStore.getState().page).toBe('home');
  });
});
