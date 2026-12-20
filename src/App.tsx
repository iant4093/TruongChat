import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Columns2, Hash, MessageSquare, Monitor, Volume2 } from 'lucide-react';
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
import { ScreenShareModal } from './components/chat/ScreenShareModal';
import { SettingsModal } from './components/chat/SettingsModal';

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

  const bootstrap = useChatStore((s) => s.bootstrap);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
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

  // Command+comma on Mac, Ctrl+comma on Windows: opens Settings.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== ',' || e.repeat || e.altKey || e.shiftKey || !(e.metaKey || e.ctrlKey)) return;
      e.preventDefault();
      useAppStore.getState().setPage('settings');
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

  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const activeChannel = channels.find((c) => c.id === activeChannelId);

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

  return (
    <div className={frameClass}>
      <Titlebar inTauri={inTauri()} windowsCaption={windowsCaption} />

      <div
        className={`chat-workspace-grid${inspectorOpen ? '' : ' is-members-hidden'}`}
        style={gridStyle}
      >
        <GroupRail />
        <ChannelSidebar />

        <main className="chat-main-pane">
          {/* Channel / stage sub-header */}
          <div className="chat-stage-header">
            <div className="chat-stage-title-wrap">
              {activeChannel?.kind === 'Voice' ? <Volume2 size={16} /> : <Hash size={16} />}
              <h2 className="chat-stage-title">{activeChannel?.name ?? 'general'}</h2>
              {activeChannel?.topic && (
                <span className="chat-stage-topic muted" title={activeChannel.topic}>
                  {activeChannel.topic}
                </span>
              )}
            </div>

            <div className="segmented-control chat-mode-switch" role="group" aria-label="Stage mode">
              <button
                type="button"
                className="button"
                aria-pressed={stageMode === 'text'}
                onClick={() => setStageMode('text')}
              >
                <MessageSquare size={13} />
                <span>Text</span>
              </button>
              <button
                type="button"
                className="button"
                aria-pressed={stageMode === 'split'}
                onClick={() => setStageMode('split')}
              >
                <Columns2 size={13} />
                <span>Split</span>
              </button>
              <button
                type="button"
                className="button"
                aria-pressed={stageMode === 'voice'}
                onClick={() => setStageMode('voice')}
              >
                <Monitor size={13} />
                <span>Stage</span>
              </button>
            </div>
          </div>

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

        <RightInspector onJumpToMessage={jumpToMessage} />
      </div>

      <GroupModals />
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
