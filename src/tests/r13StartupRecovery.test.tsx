import { describe, expect, it, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { WelcomeView } from '../components/chat/WelcomeView';
import { DEFAULT_LOCK_STATUS, useChatStore } from '../store/useChatStore';
import * as daemonClient from '../lib/daemonClient';
import { DEMO_LOCAL_IDENTITY, DEMO_STATUS } from '../lib/demoData';

describe('R13 startup & profile loading recovery', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    useChatStore.getState().dispose();
    useChatStore.setState({
      initialized: false,
      ready: false,
      daemonConnected: true,
      bootstrapError: null,
      retryingBootstrap: false,
      identity: null,
      groups: [],
      lockStatus: { ...DEFAULT_LOCK_STATUS },
    });
  });

  it('bootstrap retries transient startup failure and loads identity cleanly', async () => {
    let lockCalls = 0;
    vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockResolvedValue(() => {});
    vi.spyOn(daemonClient, 'getDaemonStatus').mockResolvedValue({ ...DEMO_STATUS });
    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(async (req) => {
      if (req === 'GetLockStatus') {
        lockCalls += 1;
        if (lockCalls === 1) {
          throw new Error('daemon still starting');
        }
        return { LockStatus: { ...DEFAULT_LOCK_STATUS } };
      }
      if (req === 'GetIdentity') {
        return { Identity: DEMO_LOCAL_IDENTITY };
      }
      if (req === 'ListGroups') {
        return { Groups: [] };
      }
      return 'Ack';
    });

    await useChatStore.getState().bootstrap();

    const st = useChatStore.getState();
    expect(lockCalls).toBe(2);
    expect(st.ready).toBe(true);
    expect(st.daemonConnected).toBe(true);
    expect(st.bootstrapError).toBeNull();
    expect(st.identity?.peer_id).toBe(DEMO_LOCAL_IDENTITY.peer_id);
  });

  it('bootstrap exposes a clear error instead of hanging when daemon is unreachable', async () => {
    vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockResolvedValue(() => {});
    vi.spyOn(daemonClient, 'daemonRequest').mockRejectedValue(new Error('IPC unavailable'));
    vi.spyOn(daemonClient, 'getDaemonStatus').mockRejectedValue(new Error('IPC unavailable'));

    await useChatStore.getState().bootstrap();

    const st = useChatStore.getState();
    expect(st.ready).toBe(true);
    expect(st.daemonConnected).toBe(false);
    expect(st.identity).toBeNull();
    expect(st.bootstrapError).toContain("Couldn't connect");
  });

  it('bootstrap shows the reason the desktop shell gives', async () => {
    const reason = 'TruongChat needs your permission to open the chats saved on this Mac.';
    vi.spyOn(daemonClient, 'subscribeDaemonEvents').mockResolvedValue(() => {});
    vi.spyOn(daemonClient, 'daemonRequest').mockRejectedValue(reason);
    vi.spyOn(daemonClient, 'getDaemonStatus').mockRejectedValue(reason);

    await useChatStore.getState().bootstrap();

    expect(useChatStore.getState().bootstrapError).toBe(reason);
  });

  it('WelcomeView renders a Retry banner when profile failed to load and retries on click', async () => {
    const retrySpy = vi.fn().mockResolvedValue(undefined);
    useChatStore.setState({
      ready: true,
      daemonConnected: false,
      identity: null,
      groups: [],
      bootstrapError: "Couldn't connect to TruongChat's background service. Please try again.",
      retryBootstrap: retrySpy,
    });

    render(<WelcomeView />);

    const alert = screen.getByRole('alert');
    expect(alert.textContent).toContain("Couldn't connect");

    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    await waitFor(() => expect(retrySpy).toHaveBeenCalledTimes(1));
  });
});
