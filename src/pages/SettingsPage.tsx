import React from 'react';
import { getVersion } from '@tauri-apps/api/app';
import { SectionTitle, ViewHeader } from '../components/ui';
import { ThemePicker } from '../theme/ThemePicker';
import { UpdateSettingsCard } from '../components/UpdateSettingsCard';
import { AboutCard } from '../components/AboutCard';
import { toast } from '../store/feedback';

export const SettingsPage: React.FC = () => {
  const [version, setVersion] = React.useState('');
  React.useEffect(() => {
    if ('__TAURI_INTERNALS__' in window) void getVersion().then(setVersion);
  }, []);
  const onError = (err: unknown, title: string) => toast.error(err, title);
  return (
    <div className="view">
      <ViewHeader title="Settings" />
      <SectionTitle>Theme</SectionTitle>
      <ThemePicker />
      <SectionTitle>Updates</SectionTitle>
      <UpdateSettingsCard
        appName="TruongChat"
        currentVersion={version}
        releasesUrl="https://github.com/iant4093/TruongChat/releases"
        onError={onError}
        autoUpdate
      />
      <SectionTitle>About</SectionTitle>
      <AboutCard onError={onError} />
    </div>
  );
};
