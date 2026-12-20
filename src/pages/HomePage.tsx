import React from 'react';
import { Sparkles } from 'lucide-react';
import { EmptyState, ViewHeader } from '../components/ui';

export const HomePage: React.FC = () => (
  <div className="view">
    <ViewHeader title="Home" subtitle="Serverless P2P voice, text, and 4K60 screen sharing for tight-knit groups" />
    <EmptyState
      icon={<Sparkles size={28} strokeWidth={1.4} />}
      title="Nothing here yet"
      description="This is where TruongChat starts. Add its first page here."
    />
  </div>
);
