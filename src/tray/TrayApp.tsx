import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { HeadphoneOff, Headphones, Lock, Mic, MicOff, Monitor, MonitorOff, PhoneOff } from 'lucide-react';
import type { DaemonStatus } from '../types/ipc';
import { MiniActions, MiniRow, MiniView, useMiniViewVisibility, type MiniTone } from './MiniView';
import {
  daemonRequest,
  getDaemonStatus,
  getMockVoiceState,
  hasVariant,
  subscribeDaemonEvents,
  trayQuickAction,
  type TrayQuickAction,
} from '../lib/daemonClient';

/** The menu bar / tray mini view: quick voice controls and unread count. */
export const TrayApp: React.FC = () => {
  const [locked, setLocked] = useState<boolean | null>(null);
  const [status, setStatus] = useState<DaemonStatus | null>(null);
  const [unreadCount, setUnreadCount] = useState(0);
  const [muted, setMuted] = useState(false);
  const [deafened, setDeafened] = useState(false);
  const [sharing, setSharing] = useState(false);
  const [inVoice, setInVoice] = useState(false);
  const [voiceRoomName, setVoiceRoomName] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const lockedRef = useRef<boolean | null>(null);
  const mountedRef = useRef(true);
  const refreshGenRef = useRef(0);

  const applyLocked = useCallback(() => {
    refreshGenRef.current += 1;
    lockedRef.current = true;
    setLocked(true);
    setStatus(null);
    setUnreadCount(0);
    setMuted(false);
    setDeafened(false);
    setSharing(false);
    setInVoice(false);
    setVoiceRoomName(null);
    setError(null);
  }, []);

  const refresh = useCallback(async () => {
    const gen = ++refreshGenRef.current;
    try {
      const lockRes = await daemonRequest('GetLockStatus').catch(() => null);
      if (!mountedRef.current || gen !== refreshGenRef.current) return;
      if (!hasVariant(lockRes, 'LockStatus')) {
        if (lockedRef.current !== true) {
          lockedRef.current = null;
          setLocked(null);
          setStatus(null);
          setUnreadCount(0);
          setMuted(false);
          setDeafened(false);
          setSharing(false);
          setInVoice(false);
          setVoiceRoomName(null);
        }
        return;
      }
      if (lockRes.LockStatus.locked) {
        applyLocked();
        return;
      }
      lockedRef.current = false;
      setLocked(false);

      const [nextStatus, groupsRes] = await Promise.all([
        getDaemonStatus(),
        daemonRequest('ListGroups').catch(() => null),
      ]);
      if (!mountedRef.current || gen !== refreshGenRef.current || lockedRef.current !== false) {
        return;
      }
      setStatus(nextStatus);
      if (hasVariant(groupsRes, 'Groups')) {
        const total = groupsRes.Groups.reduce((acc, g) => acc + g.unread_count, 0);
        setUnreadCount(total);
      }
      const mockVoice = getMockVoiceState();
      if (mockVoice) {
        setInVoice(true);
        setMuted(mockVoice.muted);
        setDeafened(mockVoice.deafened);
        setSharing(mockVoice.sharing);
        const channelsRes = await daemonRequest({
          ListChannels: { group_id: mockVoice.groupId },
        }).catch(() => null);
        if (!mountedRef.current || gen !== refreshGenRef.current || lockedRef.current !== false) {
          return;
        }
        if (hasVariant(channelsRes, 'Channels')) {
          const ch = channelsRes.Channels.find((c) => c.id === mockVoice.channelId);
          setVoiceRoomName(ch?.name ?? null);
        }
      } else {
        setInVoice(false);
        setMuted(false);
        setDeafened(false);
        setSharing(false);
        setVoiceRoomName(null);
      }
      setError(null);
    } catch (err) {
      if (!mountedRef.current || gen !== refreshGenRef.current || lockedRef.current !== false) {
        return;
      }
      setError(err instanceof Error ? err.message : String(err));
    }
  }, [applyLocked]);

  useEffect(() => {
    mountedRef.current = true;
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    void subscribeDaemonEvents((event) => {
      if (cancelled) return;
      if (event === 'AppLocked') {
        applyLocked();
        return;
      }
      if (typeof event === 'object' && event !== null && 'AppUnlocked' in event) {
        if (event.AppUnlocked.locked) {
          applyLocked();
        } else {
          lockedRef.current = false;
          setLocked(false);
          void refresh();
        }
      }
    }).then((fn) => {
      if (cancelled) fn();
      else unlisten = fn;
    });
    return () => {
      cancelled = true;
      mountedRef.current = false;
      unlisten?.();
    };
  }, [applyLocked, refresh]);

  useMiniViewVisibility(() => {
    void refresh();
  });

  const runAction = async (action: TrayQuickAction) => {
    if (lockedRef.current !== false) return;
    try {
      setError(null);
      const nextStatus = await trayQuickAction(action);
      if (!mountedRef.current || lockedRef.current !== false) return;
      setStatus(nextStatus);
      if (action === 'toggle_mute') setMuted((v) => !v);
      if (action === 'toggle_deafen') setDeafened((v) => !v);
      if (action === 'toggle_screen_share') setSharing((v) => !v);
      if (action === 'disconnect_voice') {
        setInVoice(false);
        setSharing(false);
        setVoiceRoomName(null);
      }
    } catch (err) {
      if (!mountedRef.current || lockedRef.current !== false) return;
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  if (locked !== false) {
    const isLocked = locked === true;
    const lockedLabel = isLocked ? 'Locked' : 'Checking…';
    return (
      <MiniView
        name="TruongChat"
        icon="/app-icon.png"
        status={{ label: lockedLabel, tone: 'muted' }}
        error={null}
        onOpen={() => invoke('show_main_window')}
        onQuit={() => invoke('request_quit')}
      >
        <MiniRow label="Status">{lockedLabel}</MiniRow>
        {isLocked && (
          <div className="mini-view-row">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <Lock size={13} aria-hidden="true" />
              <span>TruongChat is locked — open to unlock</span>
            </span>
          </div>
        )}
      </MiniView>
    );
  }

  const tone: MiniTone = inVoice
    ? 'ok'
    : status?.running
      ? 'ok'
      : 'muted';

  const statusLabel = inVoice
    ? `In Voice · ${voiceRoomName ?? 'Call'}`
    : status?.running
      ? 'Ready · Online'
      : 'Offline';

  return (
    <MiniView
      name="TruongChat"
      icon="/app-icon.png"
      status={{ label: statusLabel, tone }}
      error={error}
      onOpen={() => invoke('show_main_window')}
      onQuit={() => invoke('request_quit')}
      actions={
        <>
          <MiniActions>
            <button
              type="button"
              className="button"
              aria-pressed={muted}
              onClick={() => void runAction('toggle_mute')}
            >
              {muted ? <MicOff size={14} /> : <Mic size={14} />}
              <span>{muted ? 'Unmute' : 'Mute'}</span>
            </button>
            <button
              type="button"
              className="button"
              aria-pressed={deafened}
              onClick={() => void runAction('toggle_deafen')}
            >
              {deafened ? <HeadphoneOff size={14} /> : <Headphones size={14} />}
              <span>{deafened ? 'Undeafen' : 'Deafen'}</span>
            </button>
          </MiniActions>
          <MiniActions>
            <button
              type="button"
              className={`button${sharing ? ' button-primary' : ''}`}
              aria-pressed={sharing}
              onClick={() => void runAction('toggle_screen_share')}
            >
              {sharing ? <MonitorOff size={14} /> : <Monitor size={14} />}
              <span>{sharing ? 'Stop Share' : 'Share Screen'}</span>
            </button>
            <button
              type="button"
              className="button"
              disabled={!inVoice}
              onClick={() => void runAction('disconnect_voice')}
            >
              <PhoneOff size={14} />
              <span>Leave Call</span>
            </button>
          </MiniActions>
        </>
      }
    >
      <MiniRow label="Status">{statusLabel}</MiniRow>
      <MiniRow label="Groups">{status?.active_groups ?? 0}</MiniRow>
      <MiniRow label="Unread">{unreadCount}</MiniRow>
    </MiniView>
  );
};
