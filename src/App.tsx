import React, { Suspense, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { getDaemonStatus } from './lib/daemonClient';
import { useAppStore } from './store/useAppStore';
import { useChatStore } from './store/useChatStore';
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
import { WelcomeView } from './components/chat/WelcomeView';
import { LockScreen } from './components/chat/LockScreen';

const ScreenShareModal = React.lazy(() =>
  import('./components/chat/ScreenShareModal').then((m) => ({ default: m.ScreenShareModal })),
);
const SettingsModal = React.lazy(() =>
  import('./components/chat/SettingsModal').then((m) => ({ default: m.SettingsModal })),
);
const SafetyNumberModal = React.lazy(() =>
  import('./components/chat/SafetyNumberModal').then((m) => ({ default: m.SafetyNumberModal })),
);
const ShortcutsModal = React.lazy(() =>
  import('./components/chat/ShortcutsModal').then((m) => ({ default: m.ShortcutsModal })),
);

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
  const daemonConnected = useChatStore((s) => s.daemonConnected);
  const setDaemonConnected = useChatStore((s) => s.setDaemonConnected);
  const groups = useChatStore((s) => s.groups);
  const bootstrap = useChatStore((s) => s.bootstrap);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const stageMode = useChatStore((s) => s.stageMode);
  const setStageMode = useChatStore((s) => s.setStageMode);
  const inspectorOpen = useChatStore((s) => s.inspectorOpen);
  const sidebarWidth = useChatStore((s) => s.sidebarWidth);
  const screenShareModalOpen = useChatStore((s) => s.screenShareModalOpen);
  const setScreenShareModalOpen = useChatStore((s) => s.setScreenShareModalOpen);
  const shortcutsModalOpen = useChatStore((s) => s.shortcutsModalOpen);
  const setShortcutsModalOpen = useChatStore((s) => s.setShortcutsModalOpen);
  const unreadByChannel = useChatStore((s) => s.unreadByChannel);
  const mutedChannelIds = useChatStore((s) => s.mutedChannelIds);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const pttEnabled = useChatStore((s) => s.audioPrefs.pttEnabled);
  const pttKeybind = useChatStore((s) => s.audioPrefs.pttKeybind);
  const setPttActive = useChatStore((s) => s.setPttActive);
  const selectChannel = useChatStore((s) => s.selectChannel);
  const closeSearch = useChatStore((s) => s.closeSearch);
  const lockStatus = useChatStore((s) => s.lockStatus);
  const touchActivity = useChatStore((s) => s.touchActivity);
  const safetyNumberPeerId = useChatStore((s) => s.safetyNumberPeerId);
  const openSafetyNumber = useChatStore((s) => s.openSafetyNumber);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const wasNarrowRef = useRef(
    typeof window !== 'undefined' ? window.innerWidth < 960 : false,
  );
  const highlightTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (highlightTimerRef.current !== null) {
        window.clearTimeout(highlightTimerRef.current);
        highlightTimerRef.current = null;
      }
    };
  }, []);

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

  // Auto-collapse right Members rail when window drops below 960px (user can toggle back open).
  useEffect(() => {
    if (typeof window === 'undefined') return;
    if (window.innerWidth < 960 && useChatStore.getState().inspectorOpen) {
      useChatStore.setState({ inspectorOpen: false });
    }
    const onResize = () => {
      const narrow = window.innerWidth < 960;
      if (narrow && !wasNarrowRef.current && useChatStore.getState().inspectorOpen) {
        useChatStore.setState({ inspectorOpen: false });
      }
      wasNarrowRef.current = narrow;
    };
    window.addEventListener('resize', onResize);
    return () => window.removeEventListener('resize', onResize);
  }, []);

  // Silently retry daemon status while disconnected so the Reconnecting pill clears automatically,
  // and re-run workspace bootstrap if identity/profile failed to load during initial startup.
  useEffect(() => {
    if (daemonConnected) return;
    let cancelled = false;
    let inFlight = false;
    const timer = window.setInterval(() => {
      if (inFlight) return;
      inFlight = true;
      void getDaemonStatus()
        .then((next) => {
          if (!cancelled && next?.running !== false) {
            setDaemonConnected(true);
            useChatStore.setState({ status: next });
            const st = useChatStore.getState();
            if (!st.lockStatus.locked && (!st.identity || st.bootstrapError)) {
              void st.retryBootstrap();
            }
          }
        })
        .catch(() => {})
        .finally(() => {
          inFlight = false;
        });
    }, 4000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [daemonConnected, setDaemonConnected]);

  // Idle activity heartbeat for auto-lock (throttled in store to at most once every 30s).
  useEffect(() => {
    if (!lockStatus.enabled || lockStatus.locked || lockStatus.auto_lock_minutes <= 0) {
      return;
    }
    const onActivity = () => {
      touchActivity();
    };
    window.addEventListener('pointerdown', onActivity, { passive: true });
    window.addEventListener('keydown', onActivity, { passive: true });
    return () => {
      window.removeEventListener('pointerdown', onActivity);
      window.removeEventListener('keydown', onActivity);
    };
  }, [lockStatus.enabled, lockStatus.locked, lockStatus.auto_lock_minutes, touchActivity]);

  // Keep window title in sync with unread count + active channel when unlocked.
  // Never leak channel names or unread counts while locked. Also guards against the synced
  // appShell `followPageInTitle` timer overwriting `document.title` back to bare "TruongChat".
  useEffect(() => {
    const applyTitle = (next: string) => {
      if (document.title !== next) {
        document.title = next;
      }
      if (inTauri()) {
        void getCurrentWindow()
          .setTitle(next)
          .catch(() => {});
      }
    };

    let expectedTitle = 'TruongChat';
    if (!lockStatus.locked) {
      const hasChannelEntries = Object.keys(unreadByChannel).length > 0;
      const channelUnreadSum = Object.entries(unreadByChannel).reduce(
        (acc, [cid, count]) => acc + (mutedChannelIds[cid] || count <= 0 ? 0 : count),
        0,
      );
      const totalUnread = hasChannelEntries
        ? channelUnreadSum
        : groups.reduce((acc, g) => acc + Math.max(0, g.unread_count), 0);
      const activeChannel =
        activeGroupId && activeChannelId
          ? (channelsByGroup[activeGroupId] ?? []).find((c) => c.id === activeChannelId)
          : undefined;
      const prefix = totalUnread > 0 ? `(${totalUnread}) ` : '';
      const suffix = activeChannel
        ? ` · ${activeChannel.kind === 'Voice' ? activeChannel.name : `#${activeChannel.name}`}`
        : '';
      expectedTitle = `${prefix}TruongChat${suffix}`;
    }

    applyTitle(expectedTitle);

    const titleEl = document.querySelector('title');
    if (!titleEl || typeof MutationObserver === 'undefined') return;
    const observer = new MutationObserver(() => {
      if (document.title !== expectedTitle) {
        applyTitle(expectedTitle);
      }
    });
    observer.observe(titleEl, { childList: true, characterData: true, subtree: true });
    return () => {
      observer.disconnect();
    };
  }, [
    lockStatus.locked,
    unreadByChannel,
    mutedChannelIds,
    groups,
    activeGroupId,
    activeChannelId,
    channelsByGroup,
  ]);

  useEffect(() => {
    return () => {
      document.title = 'TruongChat';
    };
  }, []);

  // Type-anywhere-to-chat: typing a printable key with no modal/input/control focused focuses the composer.
  useEffect(() => {
    const isInteractiveOrEditable = (el: EventTarget | null): boolean => {
      if (!(el instanceof HTMLElement)) return false;
      const tag = el.tagName;
      if (
        tag === 'INPUT' ||
        tag === 'TEXTAREA' ||
        tag === 'SELECT' ||
        tag === 'BUTTON' ||
        tag === 'A' ||
        el.isContentEditable
      ) {
        return true;
      }
      return Boolean(
        el.closest(
          '[role="menu"], [role="menuitem"], [role="listbox"], [role="option"], [role="combobox"], [aria-expanded="true"]',
        ),
      );
    };
    const onTypeAnywhere = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.metaKey || e.ctrlKey || e.altKey || e.isComposing) return;
      if (e.key.length !== 1) return;
      if (isInteractiveOrEditable(e.target) || isInteractiveOrEditable(document.activeElement)) return;
      if (useAppStore.getState().page === 'settings') return;
      const st = useChatStore.getState();
      if (
        st.lockStatus.locked ||
        !st.ready ||
        st.groups.length === 0 ||
        !st.activeChannelId ||
        st.stageMode === 'voice' ||
        st.activeModal !== null ||
        st.quickSwitcherOpen ||
        st.shortcutsModalOpen ||
        st.screenShareModalOpen ||
        st.safetyNumberPeerId !== null
      ) {
        return;
      }
      if (document.querySelector('[role="dialog"][aria-modal="true"]')) return;
      const composer = document.querySelector<HTMLTextAreaElement>('[data-chat-composer="true"]');
      if (composer && !composer.disabled) {
        composer.focus();
      }
    };
    window.addEventListener('keydown', onTypeAnywhere);
    return () => window.removeEventListener('keydown', onTypeAnywhere);
  }, []);

  // Discord keyboard shortcuts:
  // - Cmd/Ctrl + , : Settings
  // - Cmd/Ctrl + K : Quick Switcher
  // - Cmd/Ctrl + Shift + L : Lock App (when passcode lock is enabled)
  // - Cmd/Ctrl + Shift + M : Toggle Mute
  // - Cmd/Ctrl + Shift + D : Toggle Deafen
  // - Alt + ArrowUp / ArrowDown : Step between text channels in active group
  // - Alt + Shift + ArrowUp / ArrowDown : Jump to previous / next unread unmuted text channel
  // - Shift + Escape (when no modal/input focused): mark all channels in active group as read
  // - Escape (when no modal/popover owns it): clear unread / NEW divider on active channel
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.repeat) return;
      const mod = e.metaKey || e.ctrlKey;
      const key = e.key.toLowerCase();
      const st = useChatStore.getState();

      if (st.lockStatus.locked) {
        return;
      }

      if (mod && e.shiftKey && !e.altKey && key === 'l') {
        if (st.lockStatus.enabled) {
          e.preventDefault();
          void st.lockApp();
        }
        return;
      }

      if (mod && !e.altKey && !e.shiftKey && key === ',') {
        e.preventDefault();
        st.setQuickSwitcherOpen(false);
        st.setShortcutsModalOpen(false);
        useAppStore.getState().setPage('settings');
        return;
      }

      if (mod && !e.altKey && !e.shiftKey && key === 'k') {
        e.preventDefault();
        st.setQuickSwitcherOpen(!st.quickSwitcherOpen);
        return;
      }

      if (mod && !e.altKey && !e.shiftKey && (key === '/' || e.code === 'Slash')) {
        const target = e.target;
        const isEditable =
          target instanceof HTMLElement &&
          (target.tagName === 'INPUT' ||
            target.tagName === 'TEXTAREA' ||
            target.tagName === 'SELECT' ||
            target.isContentEditable);
        if (!isEditable) {
          e.preventDefault();
          st.setShortcutsModalOpen(!st.shortcutsModalOpen);
        }
        return;
      }

      if (mod && !e.altKey && !e.shiftKey && key === 'f') {
        const searchInput = document.querySelector<HTMLInputElement>(
          '[data-chat-search-input="true"]',
        );
        if (searchInput && st.groups.length > 0) {
          e.preventDefault();
          searchInput.focus();
          searchInput.select();
        }
        return;
      }

      if (mod && e.shiftKey && !e.altKey && key === 'm') {
        e.preventDefault();
        void st.toggleMute();
        return;
      }

      if (mod && e.shiftKey && !e.altKey && key === 'd') {
        e.preventDefault();
        void st.toggleDeafen();
        return;
      }

      if (
        e.altKey &&
        !mod &&
        !e.defaultPrevented &&
        (e.key === 'ArrowUp' || e.key === 'ArrowDown')
      ) {
        const isInputOrPopover = (el: EventTarget | null): boolean => {
          if (!(el instanceof HTMLElement)) return false;
          const tag = el.tagName;
          if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || el.isContentEditable) {
            return true;
          }
          return Boolean(
            el.closest(
              '[role="menu"], [role="menuitem"], [role="listbox"], [role="option"], [role="combobox"], [aria-expanded="true"]',
            ),
          );
        };
        const hasModal =
          st.activeModal !== null ||
          st.quickSwitcherOpen ||
          st.shortcutsModalOpen ||
          st.screenShareModalOpen ||
          st.safetyNumberPeerId !== null ||
          useAppStore.getState().page === 'settings' ||
          Boolean(document.querySelector('[role="dialog"][aria-modal="true"]'));
        if (!isInputOrPopover(e.target) && !isInputOrPopover(document.activeElement) && !hasModal) {
          const textChannels = st.activeGroupId
            ? (st.channelsByGroup[st.activeGroupId] ?? []).filter((c) => c.kind === 'Text')
            : [];
          const dir = e.key === 'ArrowDown' ? 1 : -1;
          if (e.shiftKey) {
            const len = textChannels.length;
            if (len > 0) {
              const curIdx = textChannels.findIndex((c) => c.id === st.activeChannelId);
              const startIdx =
                curIdx < 0 ? (dir === 1 ? 0 : len - 1) : (curIdx + dir + len) % len;
              let target: (typeof textChannels)[number] | undefined;
              for (let i = 0; i < len; i += 1) {
                const idx = (((startIdx + i * dir) % len) + len) % len;
                const candidate = textChannels[idx];
                if (
                  candidate.id !== st.activeChannelId &&
                  !st.mutedChannelIds[candidate.id] &&
                  (st.unreadByChannel[candidate.id] ?? 0) > 0
                ) {
                  target = candidate;
                  break;
                }
              }
              if (target) {
                e.preventDefault();
                void st.selectChannel(target.id);
              }
            }
          } else if (textChannels.length > 1) {
            e.preventDefault();
            const curIdx = textChannels.findIndex((c) => c.id === st.activeChannelId);
            const nextIdx =
              dir === 1
                ? curIdx < 0
                  ? 0
                  : (curIdx + 1) % textChannels.length
                : curIdx < 0
                  ? textChannels.length - 1
                  : (curIdx - 1 + textChannels.length) % textChannels.length;
            void st.selectChannel(textChannels[nextIdx].id);
          }
        }
        return;
      }

      if (e.key === 'Escape' && e.shiftKey && !mod && !e.altKey && !e.defaultPrevented) {
        const target = e.target;
        const isInput =
          target instanceof HTMLElement &&
          (target.tagName === 'INPUT' ||
            target.tagName === 'TEXTAREA' ||
            target.tagName === 'SELECT' ||
            target.isContentEditable);
        const hasModal =
          st.activeModal !== null ||
          st.quickSwitcherOpen ||
          st.shortcutsModalOpen ||
          st.screenShareModalOpen ||
          st.safetyNumberPeerId !== null ||
          useAppStore.getState().page === 'settings' ||
          Boolean(document.querySelector('[role="dialog"][aria-modal="true"]'));
        if (!isInput && !hasModal && st.activeGroupId) {
          e.preventDefault();
          st.markGroupRead(st.activeGroupId);
        }
        return;
      }

      if (e.key === 'Escape' && !e.defaultPrevented) {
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

  const scheduleHighlightClear = (messageId: string) => {
    setHighlightedMessageId(messageId);
    if (highlightTimerRef.current !== null) {
      window.clearTimeout(highlightTimerRef.current);
    }
    highlightTimerRef.current = window.setTimeout(() => {
      highlightTimerRef.current = null;
      setHighlightedMessageId(null);
    }, 2200);
  };

  const jumpToMessage = (channelId: string, messageId: string) => {
    closeSearch();
    if (channelId !== activeChannelId) {
      void selectChannel(channelId).then(() => {
        scheduleHighlightClear(messageId);
      });
    } else {
      setStageMode('text');
      scheduleHighlightClear(messageId);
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
  const safetyNumberPeerName = safetyNumberPeerId
    ? ((activeGroupId
        ? (membersByGroup[activeGroupId] ?? []).find((m) => m.peer_id === safetyNumberPeerId)
            ?.profile.display_name
        : undefined) ?? safetyNumberPeerId.slice(0, 8))
    : '';

  if (lockStatus.locked) {
    return (
      <div className={frameClass}>
        <header className="chat-titlebar chat-titlebar-locked" data-tauri-drag-region>
          <div className="chat-titlebar-left" data-tauri-drag-region>
            <div className="chat-breadcrumb" data-tauri-drag-region>
              <span className="chat-breadcrumb-group">TruongChat</span>
            </div>
          </div>
          <div className="chat-titlebar-right">
            {inTauri() && windowsCaption && <WindowsCaptionButtons />}
          </div>
        </header>
        <LockScreen />
        <FeedbackHost floatingToasts={true} />
      </div>
    );
  }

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
            {!ready ? (
              <div
                className="chat-startup-skeleton"
                role="status"
                aria-label="Loading TruongChat"
              >
                <div className="chat-skeleton-row">
                  <div className="chat-skeleton-avatar" />
                  <div className="chat-skeleton-lines">
                    <div className="chat-skeleton-line" style={{ width: '24%' }} />
                    <div className="chat-skeleton-line" style={{ width: '62%' }} />
                  </div>
                </div>
                <div className="chat-skeleton-row">
                  <div className="chat-skeleton-avatar" />
                  <div className="chat-skeleton-lines">
                    <div className="chat-skeleton-line" style={{ width: '18%' }} />
                    <div className="chat-skeleton-line" style={{ width: '48%' }} />
                    <div className="chat-skeleton-line" style={{ width: '36%' }} />
                  </div>
                </div>
                <div className="chat-skeleton-row">
                  <div className="chat-skeleton-avatar" />
                  <div className="chat-skeleton-lines">
                    <div className="chat-skeleton-line" style={{ width: '22%' }} />
                    <div className="chat-skeleton-line" style={{ width: '54%' }} />
                  </div>
                </div>
              </div>
            ) : (
              <>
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
              </>
            )}
          </main>

          {ready && <RightInspector />}
        </div>
      )}

      <GroupModals />
      <QuickSwitcherModal />
      <Suspense fallback={null}>
        {shortcutsModalOpen && (
          <ShortcutsModal
            open={shortcutsModalOpen}
            onClose={() => setShortcutsModalOpen(false)}
          />
        )}
        {screenShareModalOpen && (
          <ScreenShareModal
            open={screenShareModalOpen}
            onClose={() => setScreenShareModalOpen(false)}
          />
        )}
        {page === 'settings' && (
          <SettingsModal open={page === 'settings'} onClose={() => setPage('home')} />
        )}
        {safetyNumberPeerId !== null && (
          <SafetyNumberModal
            peerId={safetyNumberPeerId}
            peerName={safetyNumberPeerName}
            onClose={() => openSafetyNumber(null)}
          />
        )}
      </Suspense>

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
