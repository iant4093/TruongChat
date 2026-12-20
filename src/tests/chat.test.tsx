import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { App } from '../App';
import { useAppStore } from '../store/useAppStore';
import { useChatStore } from '../store/useChatStore';

beforeEach(() => {
  useAppStore.setState({ page: 'home' });
  useChatStore.getState().dispose();
});

afterEach(() => {
  cleanup();
  useChatStore.getState().dispose();
});

describe('TruongChat 4-pane workspace', () => {
  it('renders the 4-pane workspace, FTS5 search input, and composer with spellCheck=true', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    // FTS5 search input must be <input type="search"> so appShell.ts Cmd/Ctrl+F focuses it
    const searchInput = screen.getByRole('searchbox', { name: /search messages/i });
    expect(searchInput.getAttribute('type')).toBe('search');

    // Composer textarea must override global spellcheck=false
    const composer = screen.getByLabelText(/message #general/i);
    expect(composer.getAttribute('spellcheck')).toBe('true');

    // 4-pane landmarks are present
    expect(screen.getByRole('navigation', { name: 'Groups' })).toBeTruthy();
    expect(screen.getByLabelText('Channels')).toBeTruthy();
    expect(screen.getByRole('log', { name: 'Message timeline' })).toBeTruthy();
    expect(screen.getByLabelText('Inspector')).toBeTruthy();
  });

  it('switches groups and displays the 10/10 member cap warning', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Weekend Crew' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Weekend Crew' }));

    await waitFor(() => {
      expect(screen.getByText('10/10 FULL')).toBeTruthy();
    });
    expect(screen.getByText(/Group is at the 10\/10 member cap/i)).toBeTruthy();
  });

  it('switches channels and opens voice stage mode', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: /clips-and-builds/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: /clips-and-builds/i }));

    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'clips-and-builds' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Stage' }));
    expect(screen.getByLabelText('Voice and screen share stage')).toBeTruthy();
    expect(screen.getByLabelText('4K60 screen share canvas')).toBeTruthy();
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

  it('validates truongchat://invite/ ticket format in Join Group modal', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Create or join group' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Create or join group' }));
    fireEvent.click(screen.getByRole('button', { name: 'Join Ticket' }));

    const input = screen.getByLabelText('Invite Ticket');
    fireEvent.change(input, { target: { value: 'https://evil.example/invite' } });
    fireEvent.click(screen.getByRole('button', { name: 'Join Group' }));

    await waitFor(() => {
      expect(screen.getByRole('alert').textContent).toContain('truongchat://invite/');
    });
  });

  it('opens Settings modal with ThemePicker and closes cleanly', async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getAllByText('Studio Lab').length).toBeGreaterThan(0);
    });

    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    expect(useAppStore.getState().page).toBe('settings');
    expect(screen.getByText('Theme')).toBeTruthy();
    expect(screen.getByRole('radiogroup', { name: 'Theme' })).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Close settings' }));
    expect(useAppStore.getState().page).toBe('home');
  });
});
