import React, { useEffect, useMemo, useRef, useState } from 'react';
import { Hash, Search, Users, Volume2 } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { useChatStore } from '../../store/useChatStore';

interface SwitcherItem {
  id: string;
  kind: 'group' | 'text' | 'voice';
  label: string;
  sublabel?: string;
  groupId: string;
  channelId?: string;
  unread?: number;
}

function fuzzyScore(query: string, text: string): number {
  const q = query.trim().toLowerCase();
  if (!q) return 1;
  const t = text.toLowerCase();
  const exactIdx = t.indexOf(q);
  if (exactIdx === 0) return 100 - t.length * 0.1;
  if (exactIdx > 0) return 70 - exactIdx;

  let qi = 0;
  let score = 0;
  let consecutive = 0;
  for (let ti = 0; ti < t.length && qi < q.length; ti += 1) {
    if (t[ti] === q[qi]) {
      qi += 1;
      consecutive += 1;
      score += 4 + consecutive * 2;
    } else {
      consecutive = 0;
    }
  }
  return qi === q.length ? score : -1;
}

export const QuickSwitcherModal: React.FC = () => {
  const open = useChatStore((s) => s.quickSwitcherOpen);
  const setOpen = useChatStore((s) => s.setQuickSwitcherOpen);
  const groups = useChatStore((s) => s.groups);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const unreadByChannel = useChatStore((s) => s.unreadByChannel);
  const selectGroup = useChatStore((s) => s.selectGroup);
  const selectGroupAndChannel = useChatStore((s) => s.selectGroupAndChannel);

  const [query, setQuery] = useState('');
  const [activeIndex, setActiveIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!open) return;
    setQuery('');
    setActiveIndex(0);
    const id = window.setTimeout(() => inputRef.current?.focus(), 0);
    const token = pushEscapeLayer();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      window.clearTimeout(id);
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [open, setOpen]);

  const allItems = useMemo<SwitcherItem[]>(() => {
    const items: SwitcherItem[] = [];
    for (const grp of groups) {
      const channels = channelsByGroup[grp.id] ?? [];
      for (const ch of channels) {
        items.push({
          id: `${grp.id}:${ch.id}`,
          kind: ch.kind === 'Voice' ? 'voice' : 'text',
          label: ch.name,
          sublabel: grp.name,
          groupId: grp.id,
          channelId: ch.id,
          unread: unreadByChannel[ch.id] ?? 0,
        });
      }
      items.push({
        id: `grp:${grp.id}`,
        kind: 'group',
        label: grp.name,
        sublabel: 'Group',
        groupId: grp.id,
        unread: grp.unread_count,
      });
    }
    return items;
  }, [groups, channelsByGroup, unreadByChannel]);

  const filtered = useMemo(() => {
    const q = query.trim();
    if (!q) {
      return [...allItems].sort((a, b) => (b.unread ?? 0) - (a.unread ?? 0)).slice(0, 12);
    }
    const prefixKind = q.startsWith('#') ? 'text' : q.startsWith('!') ? 'voice' : null;
    const cleanQ = prefixKind ? q.slice(1).trim() : q;
    return allItems
      .filter((item) => !prefixKind || item.kind === prefixKind)
      .map((item) => ({
        item,
        score: Math.max(
          fuzzyScore(cleanQ, item.label),
          item.sublabel ? fuzzyScore(cleanQ, `${item.sublabel} ${item.label}`) * 0.75 : -1,
        ),
      }))
      .filter((entry) => entry.score >= 0)
      .sort((a, b) => b.score - a.score)
      .slice(0, 12)
      .map((entry) => entry.item);
  }, [allItems, query]);

  useEffect(() => {
    setActiveIndex(0);
  }, [query]);

  if (!open) return null;

  const choose = (item: SwitcherItem) => {
    setOpen(false);
    if (item.kind === 'group' || !item.channelId) {
      void selectGroup(item.groupId);
    } else {
      void selectGroupAndChannel(item.groupId, item.channelId);
    }
  };

  const onInputKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (filtered.length > 0) setActiveIndex((i) => (i + 1) % filtered.length);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (filtered.length > 0) setActiveIndex((i) => (i - 1 + filtered.length) % filtered.length);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      const target = filtered[activeIndex] ?? filtered[0];
      if (target) choose(target);
    }
  };

  return (
    <div className="modal-backdrop" onClick={() => setOpen(false)}>
      <div
        className="panel chat-quick-switcher"
        role="dialog"
        aria-modal="true"
        aria-label="Quick Switcher"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="chat-quick-switcher-input-wrap">
          <Search size={15} className="chat-quick-switcher-icon" aria-hidden="true" />
          <input
            ref={inputRef}
            type="text"
            className="chat-quick-switcher-input"
            aria-label="Where would you like to go?"
            placeholder="Where would you like to go?"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={onInputKeyDown}
          />
        </div>

        <div className="chat-quick-switcher-list" role="listbox" aria-label="Search results">
          {filtered.length === 0 ? (
            <div className="chat-quick-switcher-empty muted">No channels or groups found</div>
          ) : (
            filtered.map((item, idx) => {
              const selected = idx === activeIndex;
              return (
                <button
                  key={item.id}
                  type="button"
                  role="option"
                  aria-selected={selected}
                  className={`chat-quick-switcher-item${selected ? ' is-active' : ''}`}
                  onMouseEnter={() => setActiveIndex(idx)}
                  onClick={() => choose(item)}
                >
                  <span className="chat-quick-switcher-item-icon">
                    {item.kind === 'voice' ? (
                      <Volume2 size={14} />
                    ) : item.kind === 'text' ? (
                      <Hash size={14} />
                    ) : (
                      <Users size={14} />
                    )}
                  </span>
                  <span className="chat-quick-switcher-item-label">{item.label}</span>
                  {item.unread != null && item.unread > 0 && (
                    <span className="chat-quick-switcher-unread" aria-label={`${item.unread} unread`} />
                  )}
                  {item.sublabel && (
                    <span className="chat-quick-switcher-item-sub muted">{item.sublabel}</span>
                  )}
                </button>
              );
            })
          )}
        </div>

        <div className="chat-quick-switcher-hint muted">
          <span>↑↓ navigate</span>
          <span>↵ jump</span>
          <span>esc close</span>
        </div>
      </div>
    </div>
  );
};
