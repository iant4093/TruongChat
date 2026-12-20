import React from 'react';
import { invoke } from '@tauri-apps/api/core';
import { MiniRow, MiniView } from './MiniView';

/** The menu bar / tray mini view: a glance at the app and its quick actions. */
export const TrayApp: React.FC = () => (
  <MiniView
    name="TruongChat"
    icon="/app-icon.png"
    status={{ label: 'Ready', tone: 'ok' }}
    onOpen={() => invoke('show_main_window')}
    onQuit={() => invoke('request_quit')}
  >
    <MiniRow label="Status">Nothing running</MiniRow>
  </MiniView>
);
