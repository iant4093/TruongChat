// The app's state. Start here: add what the pages show and the actions that change it.
import { create } from 'zustand';

export type Page = 'home' | 'settings';
export const PAGES = ['home', 'settings'] as const;

interface AppStore {
  page: Page;
  setPage: (page: Page) => void;
}

export const useAppStore = create<AppStore>((set) => ({
  page: 'home',
  setPage: (page) => set({ page }),
}));
