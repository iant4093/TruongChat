import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { useAppStore } from './store/useAppStore';
import { useChatStore } from './store/useChatStore';
import { FeedbackHost } from './components/Feedback';
import { ContextMenuHost } from './components/ContextMenu';
import { UpdateNotice } from './components/UpdateNotice';
import { WhatsNewNotice } from './components/WhatsNewNotice';
import {
  ensureWindowStateWatcher,
  isWindowsPlatform,
} from './components/WindowControls';
import { toast } from './store/feedback';
import { Titlebar } from './components/chat/Titlebar';
import { GroupRail } from './components/chat/GroupRail';
import { ChannelSidebar } from './components/chat/ChannelSidebar';
import { MessageList } from './components/chat/MessageList';
import { MessageComposer } from './components/chat/MessageComposer';
import { SearchDrawer } from './components/chat/SearchDrawer';
import { VoiceStage } from './components/chat/VoiceStage';
import { RightInspector } from './components/chat/RightInspector';
import { GroupModals } from './components/chat/GroupModals';
import { QuickSwitcherModal } from './components/chat/QuickSwitcherModal';
import { ScreenShareModal } from './components/chat/ScreenShareModal';
import { SettingsModal } from './components/chat/SettingsModal';
import { WelcomeView } from './components/chat/WelcomeView';

const inTauri = () => '__TAURI_INTERNALS__' in window;
const nativeMacTitlebar = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
const windowsCaption = !nativeMacTitlebar && isWindowsPlatform();

async function checkUpdate(): Promise<string | null> {
  const status = await invoke<{ available: boolean; version: string | null }>('check_update_feed');
  return status.available && status.version ? status.version : null;
}

export const App: React.FC = () => {
  const [highlightedMessageId, setHighlightedMessageId] = useState<string | null>(null);

  const page = useAppStore((s) => s.page);
  const setPage = useAppStore((s) => s.setPage);

  const ready = useChatStore((s) => s.ready);
  const groups = useChatStore((s) => s.groups);
  const bootstrap = useChatStore((s) => s.bootstrap);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const stageMode = useChatStore((s) => s.stageMode);
  const setStageMode = useChatStore((s) => s.setStageMode);
  const inspectorOpen = useChatStore((s) => s.inspectorOpen);
  const sidebarWidth = useChatStore((s) => s.sidebarWidth);
  const screenShareModalOpen = useChatStore((s) => s.screenShareModalOpen);
  const setScreenShareModalOpen = useChatStore((s) => s.setScreenShareModalOpen);
  const pttEnabled = useChatStore((s) => s.audioPrefs.pttEnabled);
  const pttKeybind = useChatStore((s) => s.audioPrefs.pttKeybind);
  const setPttActive = useChatStore((s) => s.setPttActive);
  const selectChannel = useChatStore((s) => s.selectChannel);
  const closeSearch = useChatStore((s) => s.closeSearch);

  useEffect(() => {
    void bootstrap();
  }, [bootstrap]);

  useEffect(() => {
    if (!inTauri()) return;
    ensureWindowStateWatcher();
    if (windowsCaption) {
      document.documentElement.classList.add('tauri-frameless');
      document.body.classList.add('tauri-transparent');
    }
  }, []);

  // Discord keyboard shortcuts:
  // - Cmd/Ctrl + , : Settings
  // - Cmd/Ctrl + K : Quick Switcher
  // - Cmd/Ctrl + Shift + M : Toggle Mute
  // - Cmd/Ctrl + Shift + D : Toggle Deafen
  // - Escape (when no modal/popover owns it): clear unread / NEW divider on active channel
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.repeat) return;
      const mod = e.metaKey || e.ctrlKey;
      const key = e.key.toLowerCase();

      if (mod && !e.altKey && !e.shiftKey && key === ',') {
        e.preventDefault();
        useAppStore.getState().setPage('settings');
        return;
      }

      if (mod && !e.altKey && !e.shiftKey && key === 'k') {
        e.preventDefault();
        const st = useChatStore.getState();
        st.setQuickSwitcherOpen(!st.quickSwitcherOpen);
        return;
      }

      if (mod && e.shiftKey && !e.altKey && key === 'm') {
        e.preventDefault();
        void useChatStore.getState().toggleMute();
        return;
      }

      if (mod && e.shiftKey && !e.altKey && key === 'd') {
        e.preventDefault();
        void useChatStore.getState().toggleDeafen();
        return;
      }

      if (e.key === 'Escape' && !e.defaultPrevented) {
        const st = useChatStore.getState();
        if (st.activeChannelId && !st.quickSwitcherOpen && useAppStore.getState().page !== 'settings') {
          st.markChannelRead(st.activeChannelId);
        }
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  // Live Push-to-Talk (PTT) keyboard listener when PTT mode is enabled.
  useEffect(() => {
    if (!pttEnabled || !pttKeybind) return;
    const targetKey = pttKeybind.toLowerCase();
    const isEditable = (target: EventTarget | null) => {
      if (!(target instanceof HTMLElement)) return false;
      const tag = target.tagName;
      return tag === 'INPUT' || tag === 'TEXTAREA' || target.isContentEditable;
    };
    const matches = (e: KeyboardEvent) =>
      e.key.toLowerCase() === targetKey || e.code.toLowerCase() === targetKey;

    const onDown = (e: KeyboardEvent) => {
      if (e.repeat || isEditable(e.target) || !matches(e)) return;
      void setPttActive(true);
    };
    const onUp = (e: KeyboardEvent) => {
      if (!matches(e)) return;
      void setPttActive(false);
    };
    const onBlur = () => {
      void setPttActive(false);
    };

    window.addEventListener('keydown', onDown);
    window.addEventListener('keyup', onUp);
    window.addEventListener('blur', onBlur);
    return () => {
      window.removeEventListener('keydown', onDown);
      window.removeEventListener('keyup', onUp);
      window.removeEventListener('blur', onBlur);
      void setPttActive(false);
    };
  }, [pttEnabled, pttKeybind, setPttActive]);

  const jumpToMessage = (channelId: string, messageId: string) => {
    closeSearch();
    if (channelId !== activeChannelId) {
      void selectChannel(channelId).then(() => {
        setHighlightedMessageId(messageId);
        window.setTimeout(() => setHighlightedMessageId(null), 2200);
      });
    } else {
      setStageMode('text');
      setHighlightedMessageId(messageId);
      window.setTimeout(() => setHighlightedMessageId(null), 2200);
    }
  };

  const frameClass = [
    'app-window-frame chat-app-shell',
    nativeMacTitlebar ? 'native-titlebar' : '',
    windowsCaption ? 'windows-caption' : '',
  ]
    .filter(Boolean)
    .join(' ');

  const gridStyle = {
    ['--chat-channel-sidebar-width' as string]: `${sidebarWidth}px`,
  } as React.CSSProperties;

  const showWelcome = ready && groups.length === 0;

  return (
    <div className={frameClass}>
      <Titlebar
        inTauri={inTauri()}
        windowsCaption={windowsCaption}
        onJumpToMessage={jumpToMessage}
      />

      {showWelcome ? (
        <WelcomeView />
      ) : (
        <div
          className={`chat-workspace-grid${inspectorOpen ? '' : ' is-members-hidden'}`}
          style={gridStyle}
        >
          <GroupRail />
          <ChannelSidebar />

          <main className="chat-main-pane">
            <SearchDrawer onJumpToMessage={jumpToMessage} />

            <div className={`chat-stage-content is-mode-${stageMode}`}>
              {(stageMode === 'voice' || stageMode === 'split') && <VoiceStage />}

              {(stageMode === 'text' || stageMode === 'split') && (
                <div className="chat-text-pane">
                  <MessageList highlightedMessageId={highlightedMessageId} />
                  <MessageComposer />
                </div>
              )}
            </div>
          </main>

          <RightInspector />
        </div>
      )}

      <GroupModals />
      <QuickSwitcherModal />
      <ScreenShareModal
        open={screenShareModalOpen}
        onClose={() => setScreenShareModalOpen(false)}
      />
      <SettingsModal open={page === 'settings'} onClose={() => setPage('home')} />

      <FeedbackHost floatingToasts={true} />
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
