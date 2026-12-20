import React, { useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Home } from 'lucide-react';
import { useAppStore, type Page } from './store/useAppStore';
import { Sidebar } from './components/Sidebar';
import { FeedbackHost } from './components/Feedback';
import { ContextMenuHost } from './components/ContextMenu';
import { UpdateNotice } from './components/UpdateNotice';
import { WhatsNewNotice } from './components/WhatsNewNotice';
import {
  WindowsCaptionButtons,
  ensureWindowStateWatcher,
  isWindowsPlatform,
} from './components/WindowControls';
import { toast } from './store/feedback';
import { HomePage } from './pages/HomePage';
import { SettingsPage } from './pages/SettingsPage';

const inTauri = () => '__TAURI_INTERNALS__' in window;
const nativeMacTitlebar = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
const windowsCaption = !nativeMacTitlebar && isWindowsPlatform();

const TITLES: Record<Page, string> = { home: 'Home', settings: 'Settings' };

/** Background check for a newer version; Settings has the Install button. */
async function checkUpdate(): Promise<string | null> {
  const status = await invoke<{ available: boolean; version: string | null }>('check_update_feed');
  return status.available && status.version ? status.version : null;
}

export const App: React.FC = () => {
  const page = useAppStore((s) => s.page);
  const setPage = useAppStore((s) => s.setPage);

  useEffect(() => {
    if (!inTauri()) return;
    ensureWindowStateWatcher();
    if (windowsCaption) {
      document.documentElement.classList.add('tauri-frameless');
      document.body.classList.add('tauri-transparent');
    }
  }, []);

  // Command+comma on a Mac, Ctrl+comma on Windows: opens Settings, like other desktop apps.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== ',' || e.repeat || e.altKey || e.shiftKey || !(e.metaKey || e.ctrlKey)) return;
      e.preventDefault();
      useAppStore.getState().setPage('settings');
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const frameClass = [
    'app-window-frame studio-shell',
    nativeMacTitlebar ? 'native-titlebar' : '',
    windowsCaption ? 'windows-caption' : '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <div className={frameClass}>
      <Sidebar
        appName="TruongChat"
        active={page}
        onSelect={setPage}
        pages={[{ key: 'home', label: 'Home', icon: Home }]}
      />
      <main className="workspace">
        <header className="workspace-header" data-tauri-drag-region>
          <span className="workspace-title" data-tauri-drag-region>
            {TITLES[page]}
          </span>
          {inTauri() && windowsCaption && <WindowsCaptionButtons />}
        </header>
        <div className="workspace-body">
          <div className="content-viewport">
            {page === 'home' && <HomePage />}
            {page === 'settings' && <SettingsPage />}
          </div>
        </div>
      </main>
      <FeedbackHost floatingToasts={false} />
      <ContextMenuHost onError={(err, title) => toast.error(err, title)} />
      <WhatsNewNotice appName="TruongChat" />
      <UpdateNotice
        appName="TruongChat"
        enabled={inTauri()}
        hidden={page === 'settings'}
        check={checkUpdate}
        onView={() => setPage('settings')}
      />
    </div>
  );
};
