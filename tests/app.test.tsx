import { afterEach, expect, it } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import { App } from '../src/App';
import { useAppStore } from '../src/store/useAppStore';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(resetTauriMock);

it('opens Settings from the sidebar', async () => {
  mockCommands({ check_update_feed: () => ({ available: false, version: null, notes: null }) });
  render(<App />);
  fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
  expect(useAppStore.getState().page).toBe('settings');
  expect(await screen.findByText('Theme', {}, { timeout: 5000 })).toBeTruthy();
});
