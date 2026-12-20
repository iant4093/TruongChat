import React, { useCallback, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { HeadphoneOff, Headphones, Mic, MicOff, Monitor, MonitorOff, PhoneOff } from 'lucide-react';
import type { DaemonStatus } from '../types/ipc';
import { MiniActions, MiniRow, MiniView, useMiniViewVisibility, type MiniTone } from './MiniView';
import {
  daemonRequest,
  getDaemonStatus,
  getMockVoiceState,
  hasVariant,
  trayQuickAction,
  type TrayQuickAction,
} from '../lib/daemonClient';

/** The menu bar / tray mini view: quick voice controls and unread count. */
export const TrayApp: React.FC = () => {
  const [status, setStatus] = useState<DaemonStatus | null>(null);
  const [unreadCount, setUnreadCount] = useState(0);
  const [muted, setMuted] = useState(false);
  const [deafened, setDeafened] = useState(false);
  const [sharing, setSharing] = useState(false);
  const [inVoice, setInVoice] = useState(false);
  const [voiceRoomName, setVoiceRoomName] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      const [nextStatus, groupsRes] = await Promise.all([
        getDaemonStatus(),
        daemonRequest('ListGroups').catch(() => null),
      ]);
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
        if (hasVariant(channelsRes, 'Channels')) {
          const ch = channelsRes.Channels.find((c) => c.id === mockVoice.channelId);
          setVoiceRoomName(ch?.name ?? null);
        }
      } else {
        setInVoice(false);
        setVoiceRoomName(null);
      }
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }, []);

  useMiniViewVisibility(() => {
    void refresh();
  });

  const runAction = async (action: TrayQuickAction) => {
    try {
      setError(null);
      const nextStatus = await trayQuickAction(action);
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
      setError(err instanceof Error ? err.message : String(err));
    }
  };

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
