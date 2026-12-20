import './theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { App } from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import './styles/theme.css';
import './styles/motion.css';
import './styles/chat.css';
import './blockPrint';
import { installMotion } from './lib/motion';
import { installAppShell } from './lib/appShell';
import { loadAppSettings } from './lib/appSettings';
import { initialPage, rememberPage } from './lib/lastPage';
import { PAGES, useAppStore } from './store/useAppStore';

installMotion();
installAppShell({ appName: 'TruongChat', main: true });

// settings.json is read before the first paint, so the app opens on the page it was left on.
void loadAppSettings().then(() => {
  useAppStore.setState({ page: initialPage(PAGES, 'home') });
  useAppStore.subscribe((state, prev) => {
    if (state.page !== prev.page) rememberPage(state.page);
  });
  ReactDOM.createRoot(document.getElementById('root')!).render(
    <React.StrictMode>
      <ErrorBoundary>
        <App />
      </ErrorBoundary>
    </React.StrictMode>,
  );
});
