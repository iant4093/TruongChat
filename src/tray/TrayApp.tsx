import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  HeadphoneOff,
  Headphones,
  Lock,
  Mic,
  MicOff,
  Monitor,
  MonitorOff,
  PhoneOff,
} from 'lucide-react';
import type { ChannelId, DaemonStatus, VoicePresenceSnapshot } from '../types/ipc';
import {
  MiniActions,
  MiniNote,
  MiniRow,
  MiniView,
  useMiniViewVisibility,
  type MiniTone,
} from './MiniView';
import {
  daemonRequest,
  getDaemonStatus,
  hasVariant,
  subscribeDaemonEvents,
  trayQuickAction,
  type TrayQuickAction,
} from '../lib/daemonClient';

/** This computer's entry in a voice channel, when it is in it. */
const ownEntry = (snap: VoicePresenceSnapshot | null, peerId: string | undefined) =>
  snap?.participants.find((p) => p.peer_id === peerId);

/** The menu bar / tray mini view: quick voice controls and unread count. */
export const TrayApp: React.FC = () => {
  const [locked, setLocked] = useState<boolean | null>(null);
  const [status, setStatus] = useState<DaemonStatus | null>(null);
  const [unreadCount, setUnreadCount] = useState(0);
  const [call, setCall] = useState<VoicePresenceSnapshot | null>(null);
  const [roomNames, setRoomNames] = useState<Record<ChannelId, string>>({});
  const [error, setError] = useState<string | null>(null);

  const lockedRef = useRef<boolean | null>(null);
  const mountedRef = useRef(true);
  const refreshGenRef = useRef(0);
  const peerIdRef = useRef<string | undefined>(undefined);
  // Counts live call updates, so a slower read started before one can't undo it.
  const callGenRef = useRef(0);

  const applyLocked = useCallback(() => {
    refreshGenRef.current += 1;
    lockedRef.current = true;
    setLocked(true);
    setStatus(null);
    setUnreadCount(0);
    setCall(null);
    setRoomNames({});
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
          setCall(null);
        }
        return;
      }
      if (lockRes.LockStatus.locked) {
        applyLocked();
        return;
      }
      lockedRef.current = false;
      setLocked(false);

      const callGen = callGenRef.current;
      const stale = () =>
        !mountedRef.current || gen !== refreshGenRef.current || lockedRef.current !== false;
      const [nextStatus, groupsRes] = await Promise.all([
        getDaemonStatus(),
        daemonRequest('ListGroups').catch(() => null),
      ]);
      if (stale()) return;
      peerIdRef.current = nextStatus.peer_id;
      setStatus(nextStatus);
      setError(null);
      if (!hasVariant(groupsRes, 'Groups')) return;
      const groups = groupsRes.Groups;
      setUnreadCount(groups.reduce((acc, g) => acc + g.unread_count, 0));

      const presence = await Promise.all(
        groups.map((g) =>
          daemonRequest({ GetVoicePresence: { group_id: g.id } }).catch(() => null),
        ),
      );
      if (stale()) return;
      if (callGen === callGenRef.current) {
        const rooms = presence.flatMap((res) =>
          hasVariant(res, 'VoicePresence') ? res.VoicePresence : [],
        );
        setCall(rooms.find((room) => ownEntry(room, nextStatus.peer_id)) ?? null);
      }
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
      if (hasVariant(event, 'VoicePresenceChanged')) {
        const room = event.VoicePresenceChanged;
        if (lockedRef.current !== false || !peerIdRef.current) return;
        callGenRef.current += 1;
        setCall((current) =>
          ownEntry(room, peerIdRef.current)
            ? room
            : current?.channel_id === room.channel_id
              ? null
              : current,
        );
        return;
      }
      if (hasVariant(event, 'AppUnlocked')) {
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

  // The channel's name isn't part of the call's own updates.
  const callGroupId = call?.group_id;
  const callChannelId = call?.channel_id;
  useEffect(() => {
    if (!callGroupId) return;
    let cancelled = false;
    void daemonRequest({ ListChannels: { group_id: callGroupId } })
      .then((res) => {
        if (cancelled || lockedRef.current !== false || !hasVariant(res, 'Channels')) return;
        setRoomNames(Object.fromEntries(res.Channels.map((c) => [c.id, c.name])));
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [callGroupId, callChannelId]);

  const runAction = async (action: TrayQuickAction) => {
    if (lockedRef.current !== false) return;
    try {
      setError(null);
      const nextStatus = await trayQuickAction(action);
      if (!mountedRef.current || lockedRef.current !== false) return;
      // The call itself changes through the event every window gets.
      setStatus(nextStatus);
    } catch (err) {
      if (!mountedRef.current || lockedRef.current !== false) return;
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  if (locked !== false) {
    const isLocked = locked === true;
    return (
      <MiniView
        name="TruongChat"
        icon="/app-icon.png"
        status={{ label: isLocked ? 'Locked' : 'Checking…', tone: 'muted' }}
        error={null}
        onOpen={() => invoke('show_main_window')}
        onQuit={() => invoke('request_quit')}
      >
        {isLocked && (
          <MiniNote>
            <span className="row" style={{ gap: 6 }}>
              <Lock size={13} aria-hidden="true" />
              Open TruongChat to unlock
            </span>
          </MiniNote>
        )}
      </MiniView>
    );
  }

  const me = ownEntry(call, status?.peer_id);
  const inCall = Boolean(me);
  const muted = me?.muted ?? false;
  const deafened = me?.deafened ?? false;
  const sharing = me?.screen_sharing ?? false;

  let badge: { label: string; tone: MiniTone } = { label: 'Offline', tone: 'muted' };
  if (inCall) badge = { label: 'In a call', tone: 'ok' };
  else if (status?.running) badge = { label: 'Online', tone: 'ok' };

  return (
    <MiniView
      name="TruongChat"
      icon="/app-icon.png"
      status={badge}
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
              disabled={!inCall}
              onClick={() => void runAction('toggle_mute')}
            >
              {muted ? <MicOff size={14} /> : <Mic size={14} />}
              <span>{muted ? 'Unmute' : 'Mute'}</span>
            </button>
            <button
              type="button"
              className="button"
              aria-pressed={deafened}
              disabled={!inCall}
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
              disabled={!inCall}
              onClick={() => void runAction('toggle_screen_share')}
            >
              {sharing ? <MonitorOff size={14} /> : <Monitor size={14} />}
              <span>{sharing ? 'Stop Sharing' : 'Share Screen'}</span>
            </button>
            <button
              type="button"
              className="button"
              disabled={!inCall}
              onClick={() => void runAction('disconnect_voice')}
            >
              <PhoneOff size={14} />
              <span>Leave Call</span>
            </button>
          </MiniActions>
        </>
      }
    >
      <MiniRow label="Call">
        {call && inCall ? (roomNames[call.channel_id] ?? 'Voice channel') : 'Not in a call'}
      </MiniRow>
      <MiniRow label="Groups">{status?.active_groups ?? 0}</MiniRow>
      <MiniRow label="Unread">{unreadCount.toLocaleString()}</MiniRow>
    </MiniView>
  );
};
