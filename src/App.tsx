import React, { useEffect, useState } from 'react';
import './theme.css';
import './a11y.css';
import './fonts.css';
import { applyAppearance, loadAppearance } from './lib/appearance';
import type { ViewMode } from './lib/types';
import { AppShell, useToasts, type NavSection } from './components/AppShell';
import { SettingsDrawer } from './components/SettingsDrawer';
import { AgentHarness } from './components/agent/AgentHarness';
import { BuilderHub } from './components/hubs/BuilderHub';
import { ModelsApiHub } from './components/hubs/ModelsApiHub';
import { SystemHub, type BubbleStyle } from './components/hubs/SystemHub';
import { ProjectsPanel } from './components/projects/ProjectsPanel';
import { ConferenceRoom } from './components/conference/ConferenceRoom';
import { SchedulerRunner } from './components/scheduler/SchedulerRunner';
import { CrashRecovery, type RecoveryDecision } from './components/diagnostics/CrashRecovery';
import { invoke, isDesktop, DesktopCapabilityRequired } from './lib/api';

// Six primary hubs. Former single-purpose views live as interior tabs inside
// their hub; every section below renders its real implementation.

const SECTION_TITLE: Record<NavSection, string> = {
  agent: 'Personal Agent',
  builder: 'App Builder Studio',
  conference: 'Conference Room',
  projects: 'Projects IDE',
  'models-api': 'Model & API Hub',
  'settings-system': 'System & Settings',
};

export default function App(): React.ReactElement {
  const [section, setSection] = useState<NavSection>('agent');
  const [viewMode, setViewMode] = useState<ViewMode>('desktop');
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [connectionState, setConnectionState] = useState('IDLE');
  // Light is the default theme (white and blues on deep blue-black).
  const [theme, setTheme] = useState<'light' | 'dark'>('light');
  // Chat bubble aesthetic (Settings → Appearance); Minimal is the owner's
  // preferred default, Classic and Card remain one click away.
  const [bubbleStyle, setBubbleStyle] = useState<BubbleStyle>('minimal');
  const { toasts, pushToast } = useToasts();

  const handleRecovery = (d: RecoveryDecision): void => {
    const outer = d.state as { state?: { section?: string } } | null;
    const raw =
      outer && typeof outer === 'object' && outer.state && typeof outer.state === 'object'
        ? outer.state
        : (d.state as { section?: string } | null);
    if (d.action === 'resume') {
      const section = raw?.section;
      if (section && section in SECTION_TITLE) setSection(section as NavSection);
      pushToast('Resumed the previous workspace');
    } else if (d.action === 'rollback') {
      if (!isDesktop()) {
        pushToast('Rollback needs the desktop app');
        return;
      }
      void invoke<Array<{ id: string }>>('run_recover')
        .then(async (runs) => {
          for (const r of runs ?? []) {
            await invoke('run_cancel', { run_id: r.id }).catch(() => undefined);
          }
          setSection('builder');
          pushToast(`Rolled back ${runs?.length ?? 0} interrupted run(s)`);
        })
        .catch(() => pushToast('Nothing to roll back'));
    } else {
      pushToast('Recovery snapshot discarded');
    }
  };

  const openSection = (s: NavSection): void => {
    setSettingsOpen(false);
    setSection(s);
  };

  useEffect(() => {
    if (!isDesktop()) return;
    const refresh = () => {
      void invoke<boolean>('providers_any_connected')
        .then((connected) => setConnectionState(connected ? 'CONNECTED' : 'IDLE'))
        .catch((err) => {
          if (!(err instanceof DesktopCapabilityRequired)) setConnectionState('IDLE');
        });
    };
    refresh();
    const timer = window.setInterval(refresh, 8000);
    // Restore saved theme; default stays light when nothing is stored.
    void invoke<string | null>('settings_get', { key: 'ui.theme' })
      .then((v) => {
        if (v === 'dark' || v === 'light') setTheme(v);
      })
      .catch(() => undefined);
    void invoke<string | null>('settings_get', { key: 'ui.bubble_style' })
      .then((v) => {
        if (v === 'classic' || v === 'minimal' || v === 'card') setBubbleStyle(v);
      })
      .catch(() => undefined);
    return () => window.clearInterval(timer);
  }, []);

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme);
  }, [theme]);

  useEffect(() => {
    document.documentElement.setAttribute('data-bubbles', bubbleStyle);
  }, [bubbleStyle]);

  // The user's theme overrides (colours + fonts) load once and are applied as
  // CSS variables; unset values leave the base theme in charge.
  useEffect(() => {
    void loadAppearance().then(applyAppearance);
  }, []);

  // Escape closes the Settings drawer overlay without disturbing the active workspace.
  useEffect(() => {
    if (!settingsOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setSettingsOpen(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [settingsOpen]);

  return (
    <div data-theme={theme} data-bubbles={bubbleStyle} style={{ height: '100%', width: '100%' }}>
    <AppShell
      section={section}
      onSection={openSection}
      viewMode={viewMode}
      onViewMode={setViewMode}
      toasts={toasts}
      pushToast={pushToast}
      connectionState={connectionState}
      onOpenSettings={() => setSettingsOpen((o) => !o)}
    >
      <SchedulerRunner onToast={pushToast} />
      <CrashRecovery onToast={pushToast} onDecide={handleRecovery} />
      <div style={{ flex: 1, minHeight: 0, display: 'flex', position: 'relative' }}>
        {section === 'agent' ? (
          <AgentHarness onToast={pushToast} onNavigate={openSection} />
        ) : section === 'builder' ? (
          <BuilderHub onToast={pushToast} />
        ) : section === 'conference' ? (
          <ConferenceRoom onToast={pushToast} />
        ) : section === 'projects' ? (
          <ProjectsPanel onToast={pushToast} onNavigate={openSection} />
        ) : section === 'models-api' ? (
          <ModelsApiHub onToast={pushToast} />
        ) : section === 'settings-system' ? (
          <SystemHub
            onToast={pushToast}
            onNavigate={openSection}
            theme={theme}
            onTheme={setTheme}
            bubbleStyle={bubbleStyle}
            onBubbleStyle={setBubbleStyle}
            onEditPrompts={() => setSettingsOpen(true)}
          />
        ) : (
          <div className="gf-workspace">
            <div className="gf-pane" style={{ flex: 1, padding: 16 }}>
              <div className="gf-pane-header">
                <span>{SECTION_TITLE[section]}</span>
              </div>
              <p className="gf-muted">Unknown section.</p>
            </div>
          </div>
        )}
        {settingsOpen && (
          <div
            role="dialog"
            aria-modal="true"
            aria-label="Settings and system prompts"
            style={{
              position: 'absolute',
              inset: 0,
              zIndex: 40,
              display: 'flex',
              background: 'rgba(0, 0, 0, 0.35)',
            }}
          >
            <div style={{ flex: 1 }} onClick={() => setSettingsOpen(false)} />
            <SettingsDrawer
              open={settingsOpen}
              onClose={() => setSettingsOpen(false)}
              onToast={pushToast}
              onNavigate={(s) => {
                setSettingsOpen(false);
                openSection(s);
              }}
            />
          </div>
        )}
      </div>
    </AppShell>
    </div>
  );
}
