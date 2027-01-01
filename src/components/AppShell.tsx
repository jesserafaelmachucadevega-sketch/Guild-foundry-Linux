import React, { useCallback, useEffect, useRef, useState } from 'react';
import type { ToastMsg, ViewMode } from '../lib/types';
import { invoke, isDesktop } from '../lib/api';
import { useUiMode } from '../lib/uiMode';

import builderIcon from '../assets/nav/builder.png';
import conferenceIcon from '../assets/nav/conference.png';
import projectsIcon from '../assets/nav/projects.png';
import settingsIcon from '../assets/nav/settings.png';
import agentIcon from '../assets/nav/agent.png';
import modelsIcon from '../assets/nav/models.png';
import appLogo from '../assets/logo/foundry-logo.png';

// Master spec Section 5: six primary hubs. Former single-purpose views live
// as interior tabs inside their hub (Builder, Model & API, System).
export type NavSection =
  | 'agent'
  | 'builder'
  | 'conference'
  | 'projects'
  | 'models-api'
  | 'settings-system';

export const NAV_ITEMS: { id: NavSection; label: string; fullName: string; detail: string; icon: string }[] = [
  { id: 'agent', label: 'Chat', fullName: 'Personal Chat', detail: 'Everyday assistant: chat, voice, files, web & tools.', icon: agentIcon },
  { id: 'builder', label: 'Build', fullName: 'App Builder', detail: 'Describe an app in plain English and let AI build it.', icon: builderIcon },
  { id: 'conference', label: 'Compare', fullName: 'Compare AI', detail: 'Ask 2–4 models side by side, vote, or run a debate.', icon: conferenceIcon },
  { id: 'projects', label: 'Code', fullName: 'Code Workspace', detail: 'Project files, code editor, terminal & Git.', icon: projectsIcon },
  { id: 'models-api', label: 'Models', fullName: 'AI Models', detail: 'Connect cloud API keys or download free offline AI.', icon: modelsIcon },
  { id: 'settings-system', label: 'Settings', fullName: 'Settings', detail: 'Apps, safety permissions, theme, updates & advanced.', icon: settingsIcon },
];

interface Props {
  section: NavSection;
  onSection: (s: NavSection) => void;
  viewMode: ViewMode;
  onViewMode: (v: ViewMode) => void;
  toasts: ToastMsg[];
  pushToast: (text: string) => void;
  connectionState: string;
  onOpenQuickAsk?: () => void;
  children: React.ReactNode;
}

const PALETTE_COMMANDS: { label: string; target: NavSection }[] = [
  { label: 'Personal Chat', target: 'agent' },
  { label: 'App Builder', target: 'builder' },
  { label: 'Compare AI Models', target: 'conference' },
  { label: 'Code Workspace', target: 'projects' },
  { label: 'AI Models (Cloud & Offline)', target: 'models-api' },
  { label: 'Settings & Connections', target: 'settings-system' },
];

export function AppShell(props: Props): React.ReactElement {
  const { section, onSection, viewMode, onViewMode, connectionState, onOpenQuickAsk } = props;
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [uiMode, setUiMode] = useUiMode();
  const paletteRef = useRef<HTMLDivElement>(null);
  const desktop = isDesktop();

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setPaletteOpen((o) => !o);
      } else if (e.key === 'Escape' && paletteOpen) {
        setPaletteOpen(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [paletteOpen]);

  useEffect(() => {
    if (!paletteOpen) return;
    const onClick = (e: MouseEvent) => {
      if (paletteRef.current && !paletteRef.current.contains(e.target as Node)) {
        setPaletteOpen(false);
      }
    };
    window.addEventListener('mousedown', onClick);
    return () => window.removeEventListener('mousedown', onClick);
  }, [paletteOpen]);

  const switchView = useCallback(
    async (mode: ViewMode) => {
      onViewMode(mode);
      if (isDesktop()) {
        try {
          await invoke('window_set_compact', { compact: mode === 'compact' });
        } catch {
          /* window control unavailable — CSS still adapts */
        }
      }
    },
    [onViewMode],
  );

  const activeItem = NAV_ITEMS.find((i) => i.id === section);

  return (
    <div className={`gf-app view-${viewMode}`}>
      <nav className="gf-nav-rail" aria-label="Sections">
        {NAV_ITEMS.map((item) => (
          <button
            key={item.id}
            className={`gf-nav-btn ${section === item.id ? 'active' : ''}`}
            onClick={() => onSection(item.id)}
            title={`${item.fullName} — ${item.detail}`}
            aria-label={item.fullName}
          >
            <span className="gf-nav-glyph"><img src={item.icon} alt="" width={28} height={28} draggable={false} /></span>
            <span className="gf-nav-text">
              <span className="gf-nav-label">{item.fullName}</span>
              <span className="gf-nav-detail">{item.detail}</span>
            </span>
          </button>
        ))}
      </nav>

      <div className="gf-main">
        <header className="gf-header">
          <div className="gf-row">
            <img src={appLogo} alt="Agent Guild Foundry" className="gf-logo" draggable={false} />
            <strong className="gf-gold-text">Guild Foundry AI</strong>
            <span className="gf-muted" style={{ fontSize: 12 }}>
              {activeItem?.fullName ?? ''}
            </span>
            <span
              className={`gf-badge ${connectionState === 'CONNECTED' ? 'ok' : 'idle'}`}
              style={{ marginLeft: 8 }}
            >
              {connectionState}
            </span>
          </div>
          <div className="gf-row" style={{ gap: 6 }}>
            <div className="gf-view-switcher" role="group" aria-label="Interface mode" title="Simple hides developer clutter; Pro expands advanced controls">
              <button
                className={uiMode === 'simple' ? 'active' : ''}
                onClick={() => setUiMode('simple')}
              >
                Simple
              </button>
              <button
                className={uiMode === 'pro' ? 'active' : ''}
                onClick={() => setUiMode('pro')}
              >
                Pro
              </button>
            </div>
            {onOpenQuickAsk && (
              <button
                className="gf-icon-btn"
                title="Quick Ask overlay (Ctrl+Shift+Space)"
                onClick={onOpenQuickAsk}
              >
                Quick Ask
              </button>
            )}
            <button
              className="gf-icon-btn"
              title={viewMode === 'compact' ? 'Switch back to full desktop window' : 'Switch to compact side-panel window'}
              onClick={() => void switchView(viewMode === 'compact' ? 'desktop' : 'compact')}
            >
              {viewMode === 'compact' ? 'Full Window' : 'Compact'}
            </button>
            {!desktop && (
              <span className="gf-badge idle" title="Running in browser preview mode">
                Browser Preview
              </span>
            )}
          </div>
        </header>
        {paletteOpen && (
          <div ref={paletteRef} className="gf-pane" style={{ borderBottom: '1px solid var(--gf-border)', padding: 8 }}>
            <div className="gf-row" style={{ justifyContent: 'space-between', marginBottom: 4 }}>
              <span className="gf-label">Command palette (Ctrl+K)</span>
              <button className="gf-icon-btn" onClick={() => setPaletteOpen(false)} aria-label="Close command palette">✕</button>
            </div>
            <div className="gf-row" style={{ flexWrap: 'wrap' }}>
              {PALETTE_COMMANDS.map((c) => (
                <button
                  key={c.label}
                  className="gf-btn"
                  onClick={() => {
                    onSection(c.target);
                    setPaletteOpen(false);
                  }}
                >
                  {c.label}
                </button>
              ))}
            </div>
          </div>
        )}
        {props.children}
      </div>

      <div className="gf-toasts">
        {props.toasts.map((t) => (
          <div key={t.id} className="gf-toast">
            {t.text}
          </div>
        ))}
      </div>
    </div>
  );
}

export function useToasts(): { toasts: ToastMsg[]; pushToast: (text: string) => void } {
  const [toasts, setToasts] = useState<ToastMsg[]>([]);
  const pushToast = useCallback((text: string) => {
    const id = Date.now() + Math.random();
    setToasts((prev) => [...prev, { id, text }]);
    window.setTimeout(() => {
      setToasts((prev) => prev.filter((t) => t.id !== id));
    }, 2400);
  }, []);
  return { toasts, pushToast };
}
