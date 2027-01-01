import React, { useEffect, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import './theme.css';
import './a11y.css';
import './fonts.css';
import { applyAppearance, loadAppearance } from './lib/appearance';
import type { ViewMode } from './lib/types';
import { AppShell, useToasts, type NavSection } from './components/AppShell';
import { AgentHarness } from './components/agent/AgentHarness';
import { BuilderHub } from './components/hubs/BuilderHub';
import { ModelsApiHub, type ModelsInitialTab } from './components/hubs/ModelsApiHub';
import { SystemHub, type BubbleStyle } from './components/hubs/SystemHub';
import { ProjectsPanel } from './components/projects/ProjectsPanel';
import { ConferenceRoom } from './components/conference/ConferenceRoom';
import { SchedulerRunner } from './components/scheduler/SchedulerRunner';
import { CrashRecovery, type RecoveryDecision } from './components/diagnostics/CrashRecovery';
import { QuickAskOverlay, type QuickAskPayload } from './components/common/QuickAskOverlay';
import { invoke, isDesktop, DesktopCapabilityRequired } from './lib/api';

// Six primary hubs. Former single-purpose views live as interior tabs inside
// their hub; every section below renders its real implementation.

const SECTION_TITLE: Record<NavSection, string> = {
  agent: 'Personal Chat',
  builder: 'App Builder',
  conference: 'Compare AI',
  projects: 'Code Workspace',
  'models-api': 'AI Models',
  'settings-system': 'Settings',
};

export default function App(): React.ReactElement {
  const [section, setSection] = useState<NavSection>('agent');
  const [modelsInitialTab, setModelsInitialTab] = useState<ModelsInitialTab>('providers');
  const [viewMode, setViewMode] = useState<ViewMode>('desktop');
  const [quickAskOpen, setQuickAskOpen] = useState(false);
  const [quickAskPayload, setQuickAskPayload] = useState<QuickAskPayload | null>(null);
  const [builderHandoff, setBuilderHandoff] = useState<{ goal: string; nonce: number } | null>(null);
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
    setSection(s);
  };

  const openModelsTab = (tab: ModelsInitialTab): void => {
    setModelsInitialTab(tab);
    setSection('models-api');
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

  // Ctrl+Shift+Space and tray "Quick Ask" open the Quick Ask overlay anywhere.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.code === 'Space') {
        e.preventDefault();
        setQuickAskOpen((o) => !o);
      }
    };
    window.addEventListener('keydown', onKey);
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    if (isDesktop()) {
      void listen('app://quick-ask', () => {
        if (!cancelled) setQuickAskOpen(true);
      })
        .then((u) => {
          if (cancelled) u();
          else unlisten = u;
        })
        .catch(() => undefined);
    }
    return () => {
      cancelled = true;
      window.removeEventListener('keydown', onKey);
      unlisten?.();
    };
  }, []);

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
      onOpenQuickAsk={() => setQuickAskOpen(true)}
    >
      <QuickAskOverlay
        open={quickAskOpen}
        onClose={() => setQuickAskOpen(false)}
        onToast={pushToast}
        onSubmit={(payload) => {
          setQuickAskPayload(payload);
          openSection('agent');
        }}
      />
      <SchedulerRunner onToast={pushToast} />
      <CrashRecovery onToast={pushToast} onDecide={handleRecovery} />
      <div style={{ flex: 1, minHeight: 0, display: 'flex', position: 'relative' }}>
        {section === 'agent' ? (
          <AgentHarness
            onToast={pushToast}
            onNavigate={openSection}
            onOpenModels={openModelsTab}
            quickAsk={quickAskPayload}
          />
        ) : section === 'builder' ? (
          <BuilderHub onToast={pushToast} initialGoal={builderHandoff} />
        ) : section === 'conference' ? (
          <ConferenceRoom
            onToast={pushToast}
            onShipToBuilder={(goal) => {
              setBuilderHandoff({ goal, nonce: Date.now() });
              openSection('builder');
              pushToast('Loaded blueprint into App Builder');
            }}
          />
        ) : section === 'projects' ? (
          <ProjectsPanel onToast={pushToast} onNavigate={openSection} />
        ) : section === 'models-api' ? (
          <ModelsApiHub onToast={pushToast} initialTab={modelsInitialTab} />
        ) : section === 'settings-system' ? (
          <SystemHub
            onToast={pushToast}
            onNavigate={openSection}
            theme={theme}
            onTheme={setTheme}
            bubbleStyle={bubbleStyle}
            onBubbleStyle={setBubbleStyle}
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
      </div>
    </AppShell>
    </div>
  );
}
