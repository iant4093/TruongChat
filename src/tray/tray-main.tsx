import '../theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { TrayApp } from './TrayApp';
import '../styles/theme.css';
import '../styles/motion.css';
import '../blockPrint';
import { installMotion } from '../lib/motion';
import { installAppShell } from '../lib/appShell';
import { loadAppSettings } from '../lib/appSettings';

installMotion();
installAppShell({ appName: 'TruongChat' });

void loadAppSettings().then(() => {
  ReactDOM.createRoot(document.getElementById('tray-root') as HTMLElement).render(
    <React.StrictMode>
      <TrayApp />
    </React.StrictMode>,
  );
});
