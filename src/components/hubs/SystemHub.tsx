// SPDX-License-Identifier: Apache-2.0
// System & Settings hub — overview, tools/registry, security, diagnostics,
// updates, and appearance in one multi-tab view.

import React, { useCallback, useEffect, useState } from 'react';
import { invoke, isDesktop } from '../../lib/api';
import { useUiMode } from '../../lib/uiMode';
import {
  COLOR_TOKENS,
  FONT_STACKS,
  TEXT_SECTIONS,
  applyAppearance,
  emptyAppearance,
  loadAppearance,
  saveAppearance,
  sectionPreviewStyle,
  type Appearance,
  type SectionType,
} from '../../lib/appearance';
import type { NavSection } from '../AppShell';
import type { ThemeMode } from '../SettingsDrawer';
import { ToolPanel } from '../tools/ToolPanel';
import { ConnectionsPanel } from '../connections/ConnectionsPanel';
import { McpPanel } from '../mcp/McpPanel';
import { PluginsPanel } from '../plugins/PluginsPanel';
import { SecurityView } from '../security/SecurityView';
import { DiagnosticsPanel } from '../diagnostics/DiagnosticsPanel';
import { UpdaterPanel } from '../diagnostics/UpdaterPanel';
import { CostPanel } from '../diagnostics/CostPanel';
import './hub.css';

interface Props {
  onToast: (t: string) => void;
  onNavigate: (s: NavSection) => void;
  theme: ThemeMode;
  onTheme: (t: ThemeMode) => void;
  bubbleStyle: BubbleStyle;
  onBubbleStyle: (b: BubbleStyle) => void;
}

export type BubbleStyle = 'classic' | 'minimal' | 'card';

const BUBBLE_STYLES: { id: BubbleStyle; label: string; hint: string }[] = [
  { id: 'classic', label: 'Classic', hint: 'Colored bubble with a labeled header band (the original look).' },
  { id: 'minimal', label: 'Minimal', hint: 'Soft rounded bubble, speaker name as a quiet caption, soft shadow instead of a border.' },
  { id: 'card', label: 'Card', hint: 'Quiet surface block with a speaker-colored side rail (blue cloud, green local, grey you).' },
];

/** Keeps one broken panel from blanking a whole tab: it shows the reason instead. */
class PanelBoundary extends React.Component<{ children: React.ReactNode }, { error: string | null }> {
  state: { error: string | null } = { error: null };

  static getDerivedStateFromError(err: unknown): { error: string } {
    return { error: err instanceof Error ? err.message : String(err) };
  }

  render(): React.ReactNode {
    if (this.state.error !== null) {
      return (
        <div className="gf-pane" style={{ padding: 16, gap: 8, display: 'flex', flexDirection: 'column' }}>
          <strong>This tab hit an error</strong>
          <p className="gf-muted" style={{ fontSize: 12 }}>
            {this.state.error}
          </p>
          <button className="gf-btn gf-btn-sm" style={{ alignSelf: 'flex-start' }} onClick={() => this.setState({ error: null })}>
            Try again
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

/** Clamped numeric font-size input that never applies out-of-range intermediate
 *  digits (e.g. typing "2" on the way to "12") to the live DOM. */
function ClampedSizeInput({
  value,
  min,
  max,
  width,
  placeholder,
  title,
  onCommit,
}: {
  value?: number;
  min: number;
  max: number;
  width: number;
  placeholder: string;
  title?: string;
  onCommit: (next?: number) => void;
}): React.ReactElement {
  const [draft, setDraft] = useState(value !== undefined ? String(value) : '');
  useEffect(() => {
    setDraft(value !== undefined ? String(value) : '');
  }, [value]);

  const commit = (raw: string): void => {
    const trimmed = raw.trim();
    if (!trimmed) {
      onCommit(undefined);
      return;
    }
    const n = Number(trimmed);
    if (!Number.isFinite(n)) {
      setDraft(value !== undefined ? String(value) : '');
      return;
    }
    const clamped = Math.max(min, Math.min(max, n));
    setDraft(String(clamped));
    onCommit(clamped);
  };

  return (
    <input
      className="gf-input"
      type="number"
      min={min}
      max={max}
      step={0.5}
      style={{ width }}
      value={draft}
      placeholder={placeholder}
      title={title}
      onChange={(e) => {
        const raw = e.target.value;
        setDraft(raw);
        if (!raw.trim()) {
          onCommit(undefined);
        } else {
          const n = Number(raw);
          if (Number.isFinite(n) && n >= min && n <= max) onCommit(n);
        }
      }}
      onBlur={() => commit(draft)}
      onKeyDown={(e) => {
        if (e.key === 'Enter') commit(draft);
      }}
    />
  );
}

/** Three-state toggle: theme default → on → off → theme default. */
function Tri({
  value,
  onChange,
  labels,
}: {
  value?: boolean;
  onChange: (v?: boolean) => void;
  labels: [string, string, string];
}): React.ReactElement {
  return (
    <select
      className="gf-select"
      style={{ width: 'auto' }}
      value={value === undefined ? 'd' : value ? 'y' : 'n'}
      onChange={(e) => onChange(e.target.value === 'd' ? undefined : e.target.value === 'y')}
      title={labels.join(' / ')}
    >
      <option value="d">{labels[0]}</option>
      <option value="y">{labels[1]}</option>
      <option value="n">{labels[2]}</option>
    </select>
  );
}

type HubTab = 'connections' | 'appearance' | 'usage' | 'health' | 'safety' | 'advanced';
type AdvancedTab = 'mcp' | 'plugins' | 'tools' | 'prompts';

const PROMPT_FIELDS = [
  { id: 'agent-harness', label: 'Personal Chat Assistant' },
  { id: 'projects-agent', label: 'Code Workspace Assistant' },
  { id: 'conference-1', label: 'Compare AI — Model 1' },
  { id: 'conference-2', label: 'Compare AI — Model 2' },
  { id: 'conference-3', label: 'Compare AI — Model 3' },
  { id: 'conference-4', label: 'Compare AI — Model 4' },
  { id: 'agent.supervisor', label: 'App Builder — Supervisor' },
  { id: 'agent.architect', label: 'App Builder — Architect' },
  { id: 'agent.frontend', label: 'App Builder — Frontend' },
  { id: 'agent.backend', label: 'App Builder — Backend' },
  { id: 'agent.qa', label: 'App Builder — QA Tester' },
  { id: 'agent.security', label: 'App Builder — Security Reviewer' },
];

function SystemPromptsPanel({ onToast }: { onToast: (t: string) => void }): React.ReactElement {
  const [prompts, setPrompts] = useState<Record<string, string>>({});
  const [saved, setSaved] = useState<Record<string, string>>({});

  useEffect(() => {
    if (!isDesktop()) return;
    void invoke<Record<string, string>>('settings_load_prompts')
      .then((p) => {
        setPrompts(p ?? {});
        setSaved(p ?? {});
      })
      .catch(() => undefined);
  }, []);

  const save = async () => {
    try {
      await invoke('settings_save_prompts', { prompts });
      setSaved({ ...prompts });
      onToast('Custom system prompts saved');
    } catch (e) {
      onToast(e instanceof Error ? e.message : String(e));
    }
  };

  return (
    <div className="gf-pane" style={{ flex: 1, minHeight: 0, overflowY: 'auto', padding: 16 }}>
      <div className="gf-row" style={{ justifyContent: 'space-between', marginBottom: 10 }}>
        <div>
          <strong>Custom System Prompts</strong>
          <p className="gf-muted" style={{ fontSize: 12, margin: '4px 0 0' }}>
            Optional overrides for each assistant role. Leave blank to use the built-in defaults.
          </p>
        </div>
        <div className="gf-row" style={{ gap: 6 }}>
          <button className="gf-btn" onClick={() => setPrompts({ ...saved })}>
            Discard
          </button>
          <button className="gf-btn primary" onClick={() => void save()}>
            Save prompts
          </button>
        </div>
      </div>
      {PROMPT_FIELDS.map((f) => (
        <div key={f.id} style={{ marginBottom: 10 }}>
          <label className="gf-label" htmlFor={`sys-prompt-${f.id}`}>
            {f.label}
          </label>
          <textarea
            id={`sys-prompt-${f.id}`}
            className="gf-textarea"
            rows={2}
            value={prompts[f.id] ?? ''}
            onChange={(e) => setPrompts((p) => ({ ...p, [f.id]: e.target.value }))}
            placeholder="Using built-in default…"
          />
        </div>
      ))}
    </div>
  );
}

function SystemHealthPanel({
  onNavigate,
  onToast,
}: {
  onNavigate: (s: NavSection) => void;
  onToast: (t: string) => void;
}): React.ReactElement {
  const [env, setEnv] = useState<Record<string, unknown> | null>(null);
  const [comp, setComp] = useState<{ isolation: string; file_count: number; libreoffice_available: boolean; python_available: boolean } | null>(null);

  useEffect(() => {
    if (!isDesktop()) return;
    void invoke<Record<string, unknown>>('detect_environment')
      .then(setEnv)
      .catch(() => undefined);
    void invoke<{ isolation: string; file_count: number; libreoffice_available: boolean; python_available: boolean }>('computer_status')
      .then(setComp)
      .catch(() => undefined);
  }, []);

  const str = (k: string): string => {
    const v = env?.[k];
    if (v === null || v === undefined) return '—';
    return typeof v === 'string' || typeof v === 'number' ? String(v) : JSON.stringify(v);
  };

  return (
    <div className="gf-pane" style={{ flex: 1, minHeight: 0, overflowY: 'auto', padding: 16 }}>
      <div className="gf-row" style={{ justifyContent: 'space-between', flexWrap: 'wrap', gap: 8, marginBottom: 12 }}>
        <div>
          <strong>System Health &amp; Machine Summary</strong>
          <p className="gf-muted" style={{ fontSize: 12, margin: '4px 0 0' }}>
            Local hardware, desktop tools, and sandbox readiness on this computer.
          </p>
        </div>
        <div className="gf-row" style={{ gap: 6 }}>
          <button className="gf-btn primary gf-btn-sm" onClick={() => onNavigate('agent')}>
            Open Chat
          </button>
          <button className="gf-btn gf-btn-sm" onClick={() => onNavigate('models-api')}>
            AI Models
          </button>
        </div>
      </div>

      {!isDesktop() ? (
        <p className="gf-muted">Browser preview mode — native system metrics require the desktop app.</p>
      ) : (
        <>
          <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(210px, 1fr))', gap: 10, marginBottom: 14 }}>
            <div className="conn-card">
              <div className="conn-card-head"><strong>Operating System</strong></div>
              <div className="gf-muted" style={{ fontSize: 12 }}>{str('distro')} · {str('desktop_env')} ({str('display_server')})</div>
            </div>
            <div className="conn-card">
              <div className="conn-card-head"><strong>Hardware</strong></div>
              <div className="gf-muted" style={{ fontSize: 12 }}>CPU: {str('cpu_cores')} cores · RAM: {str('ram_mb')} MB</div>
            </div>
            <div className="conn-card">
              <div className="conn-card-head"><strong>Agent Sandbox Computer</strong></div>
              <div className="gf-muted" style={{ fontSize: 12 }}>
                {comp ? `${comp.isolation} · Python ${comp.python_available ? 'ready' : 'missing'} · LibreOffice ${comp.libreoffice_available ? 'ready' : 'not installed'}` : 'Checking…'}
              </div>
            </div>
          </div>

          <DiagnosticsPanel onToast={onToast} />

          {env && (
            <details style={{ marginTop: 14 }}>
              <summary className="gf-muted" style={{ cursor: 'pointer', fontSize: 12 }}>
                Raw environment details (JSON)
              </summary>
              <pre
                style={{
                  background: 'var(--gf-panel)',
                  border: '1px solid var(--gf-border)',
                  padding: 12,
                  fontSize: 11,
                  overflowX: 'auto',
                  marginTop: 6,
                }}
              >
                {JSON.stringify(env, null, 2)}
              </pre>
            </details>
          )}
        </>
      )}
    </div>
  );
}

function AppearancePanel({ theme, onTheme, bubbleStyle, onBubbleStyle, onNavigate }: {
  theme: ThemeMode;
  onTheme: (t: ThemeMode) => void;
  bubbleStyle: BubbleStyle;
  onBubbleStyle: (b: BubbleStyle) => void;
  onNavigate: (s: NavSection) => void;
}): React.ReactElement {
  const [uiMode, setUiMode] = useUiMode();
  const setThemeAndPersist = async (t: ThemeMode): Promise<void> => {
    onTheme(t);
    try {
      await invoke('settings_set', { key: 'ui.theme', value: t });
    } catch {
      // Theme still applies for this session; persistence is best-effort.
    }
  };

  const setBubbleStyleAndPersist = async (b: BubbleStyle): Promise<void> => {
    onBubbleStyle(b);
    try {
      await invoke('settings_set', { key: 'ui.bubble_style', value: b });
    } catch {
      // Applies for this session; persistence is best-effort.
    }
  };

  // ---- Theme studio: the user's own colours and type, over the base theme ----
  const [appearance, setAppearance] = useState<Appearance>(emptyAppearance());

  useEffect(() => {
    void loadAppearance().then((a) => {
      setAppearance(a);
      applyAppearance(a);
    });
  }, []);

  const updateAppearance = useCallback((next: Appearance) => {
    setAppearance(next);
    applyAppearance(next);
    void saveAppearance(next);
  }, []);

  const setColor = (key: string, value: string): void => {
    const colors = { ...appearance.colors };
    if (value) colors[key] = value;
    else delete colors[key];
    updateAppearance({ ...appearance, colors });
  };

  const setSection = (key: string, patch: Partial<SectionType>): void => {
    const merged: SectionType = { ...(appearance.sections[key] ?? {}), ...patch };
    (Object.keys(merged) as (keyof SectionType)[]).forEach((k) => {
      if (merged[k] === undefined) delete merged[k];
    });
    const sections = { ...appearance.sections };
    if (Object.keys(merged).length === 0) delete sections[key];
    else sections[key] = merged;
    updateAppearance({ ...appearance, sections });
  };

  const clearSection = (key: string): void => {
    const sections = { ...appearance.sections };
    delete sections[key];
    updateAppearance({ ...appearance, sections });
  };

  const resetAllAppearance = (): void => {
    if (!window.confirm('Reset every colour and font override back to the theme defaults?')) return;
    updateAppearance(emptyAppearance());
  };

  return (
    <div className="gf-pane" style={{ flex: 1, minHeight: 0, overflowY: 'auto', padding: 16 }}>
      <span className="gf-label">Interface simplicity</span>
      <div className="gf-view-switcher" role="tablist" aria-label="Interface mode" style={{ alignSelf: 'flex-start' }}>
        <button role="tab" aria-selected={uiMode === 'simple'} className={uiMode === 'simple' ? 'active' : ''} onClick={() => setUiMode('simple')}>
          Simple (Recommended)
        </button>
        <button role="tab" aria-selected={uiMode === 'pro'} className={uiMode === 'pro' ? 'active' : ''} onClick={() => setUiMode('pro')}>
          Pro (All developer panels)
        </button>
      </div>
      <p className="gf-muted" style={{ fontSize: 12 }}>
        Simple keeps Chat, App Builder, and Compare AI clean and plain-English. Pro expands advanced engineering panels by default.
      </p>
      <hr className="gf-divider" />

      <span className="gf-label">Theme</span>
      <div className="gf-view-switcher" role="tablist" aria-label="Theme" style={{ alignSelf: 'flex-start' }}>
        <button role="tab" aria-selected={theme === 'light'} className={theme === 'light' ? 'active' : ''} onClick={() => void setThemeAndPersist('light')}>
          Light
        </button>
        <button role="tab" aria-selected={theme === 'dark'} className={theme === 'dark' ? 'active' : ''} onClick={() => void setThemeAndPersist('dark')}>
          Dark
        </button>
      </div>
      <hr className="gf-divider" />

      <span className="gf-label">Chat bubbles</span>
      <div className="gf-view-switcher" role="tablist" aria-label="Chat bubble style" style={{ alignSelf: 'flex-start' }}>
        {BUBBLE_STYLES.map((s) => (
          <button
            key={s.id}
            role="tab"
            aria-selected={bubbleStyle === s.id}
            className={bubbleStyle === s.id ? 'active' : ''}
            onClick={() => void setBubbleStyleAndPersist(s.id)}
          >
            {s.label}
          </button>
        ))}
      </div>
      <p className="gf-muted" style={{ fontSize: 12 }}>
        {BUBBLE_STYLES.find((s) => s.id === bubbleStyle)?.hint ?? ''}
      </p>
      <hr className="gf-divider" />

      <div className="gf-row" style={{ flexWrap: 'wrap', gap: 12, alignItems: 'flex-end' }}>
        <label className="gf-label" style={{ margin: 0 }}>
          Base font
          <select
            className="gf-select"
            value={appearance.baseFont ?? 'system'}
            onChange={(e) =>
              updateAppearance({ ...appearance, baseFont: e.target.value === 'system' ? undefined : e.target.value })
            }
          >
            {FONT_STACKS.map((f) => (
              <option key={f.id} value={f.id}>
                {f.label}
              </option>
            ))}
          </select>
        </label>
        <label className="gf-label" style={{ margin: 0 }}>
          Text size (px)
          <ClampedSizeInput
            min={10}
            max={22}
            width={92}
            value={appearance.baseSize}
            placeholder="default"
            onCommit={(n) => updateAppearance({ ...appearance, baseSize: n })}
          />
        </label>
        <button className="gf-btn gf-btn-sm" onClick={() => onNavigate('models-api')}>
          Manage AI Models &amp; Keys
        </button>
      </div>

      <details open={uiMode === 'pro'} style={{ marginTop: 16 }}>
        <summary className="gf-label" style={{ cursor: 'pointer' }}>
          Customize Colors &amp; Per-Section Fonts (Theme Studio)
        </summary>
        <div style={{ marginTop: 10 }}>
          <div className="ap-grid">
            {COLOR_TOKENS.map((t) => {
              const value = appearance.colors[t.key];
              const isText =
                t.key === 'buttonText' || t.key === 'accent' || t.key === 'chatText' || t.key === 'mutedText';
              const swatch = /^#[0-9a-fA-F]{6}$/.test(value ?? '') ? (value as string) : '#2e7de9';
              return (
                <div className="ap-row" key={t.key}>
                  <span className="ap-row-label" title={t.label}>
                    {t.label}
                    {!value && <em className="gf-muted"> · theme default</em>}
                  </span>
                  <span className="ap-sample" style={isText && value ? { color: value } : undefined}>
                    {isText ? t.sample : ''}
                    {!isText && (
                      <span
                        className="ap-swatch"
                        style={{
                          background: value || 'transparent',
                          borderColor: value || 'var(--gf-border)',
                          borderStyle: t.key === 'outline' ? 'dashed' : 'solid',
                        }}
                      />
                    )}
                  </span>
                  <input
                    className="ap-color"
                    type="color"
                    value={swatch}
                    onChange={(e) => setColor(t.key, e.target.value)}
                    title="Full colour wheel"
                  />
                  <input
                    className="gf-input ap-hex"
                    value={value ?? ''}
                    placeholder="#rrggbb"
                    onChange={(e) => setColor(t.key, e.target.value.trim())}
                  />
                  <button className="gf-btn gf-btn-sm" onClick={() => setColor(t.key, '')} disabled={!value} title="Back to the theme default">
                    Reset
                  </button>
                </div>
              );
            })}
          </div>

          <div style={{ marginTop: 12 }}>
            {TEXT_SECTIONS.map((s) => {
              const v = appearance.sections[s.key] ?? {};
              return (
                <div className="ap-section" key={s.key}>
                  <div className="ap-section-head">
                    <div>
                      <strong>{s.label}</strong>
                      <div className="gf-muted" style={{ fontSize: 11 }}>
                        {s.note}
                        {Object.keys(v).length > 0 ? ' · customised' : ''}
                      </div>
                    </div>
                    <button className="gf-btn gf-btn-sm" onClick={() => clearSection(s.key)} disabled={Object.keys(v).length === 0}>
                      Reset
                    </button>
                  </div>
                  <div className="ap-section-preview" style={sectionPreviewStyle(v)}>
                    {s.sample}
                  </div>
                  <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap' }}>
                    <select
                      className="gf-select"
                      value={v.family ?? 'system'}
                      onChange={(e) => setSection(s.key, { family: e.target.value === 'system' ? undefined : e.target.value })}
                      title="Font family for this section"
                    >
                      {FONT_STACKS.map((f) => (
                        <option key={f.id} value={f.id}>
                          {f.label}
                        </option>
                      ))}
                    </select>
                    <ClampedSizeInput
                      min={8}
                      max={34}
                      width={78}
                      value={v.size}
                      placeholder="size"
                      title="Size in px (blank = theme size)"
                      onCommit={(n) => setSection(s.key, { size: n })}
                    />
                    <Tri value={v.bold} onChange={(b) => setSection(s.key, { bold: b })} labels={['weight: default', 'bold', 'regular']} />
                    <Tri value={v.italic} onChange={(b) => setSection(s.key, { italic: b })} labels={['style: default', 'italic', 'upright']} />
                    <Tri value={v.strike} onChange={(b) => setSection(s.key, { strike: b })} labels={['strike: default', 'struck through', 'plain']} />
                  </div>
                </div>
              );
            })}
          </div>

          <div className="gf-row" style={{ marginTop: 12 }}>
            <button className="gf-btn danger" onClick={resetAllAppearance}>
              Reset all custom colors &amp; fonts
            </button>
          </div>
        </div>
      </details>
    </div>
  );
}

export function SystemHub(props: Props): React.ReactElement {
  const { onToast } = props;
  const [tab, setTab] = useState<HubTab>('connections');
  const [advTab, setAdvTab] = useState<AdvancedTab>('mcp');

  return (
    <div className="gf-workspace">
      <div className="gf-pane" style={{ flex: 1, minWidth: 0, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
        <div className="gf-pane-header">
          <span>Settings</span>
          <span className="gf-view-switcher" role="tablist" aria-label="Settings views">
            {(
              [
                ['connections', 'Connections & Apps'],
                ['appearance', 'Appearance'],
                ['usage', 'Usage & Updates'],
                ['health', 'System Health'],
                ['safety', 'Safety & Logs'],
                ['advanced', 'Advanced'],
              ] as [HubTab, string][]
            ).map(([id, label]) => (
              <button key={id} role="tab" aria-selected={tab === id} className={tab === id ? 'active' : ''} onClick={() => setTab(id)}>
                {label}
              </button>
            ))}
          </span>
        </div>
        <div className="hub-fill">
          {tab === 'connections' && <ConnectionsPanel onToast={onToast} />}
          {tab === 'appearance' && (
            <PanelBoundary>
              <AppearancePanel
                theme={props.theme}
                onTheme={props.onTheme}
                bubbleStyle={props.bubbleStyle}
                onBubbleStyle={props.onBubbleStyle}
                onNavigate={props.onNavigate}
              />
            </PanelBoundary>
          )}
          {tab === 'usage' && (
            <div style={{ flex: 1, minHeight: 0, overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 12 }}>
              <CostPanel onToast={onToast} />
              <UpdaterPanel onToast={onToast} />
            </div>
          )}
          {tab === 'health' && <SystemHealthPanel onNavigate={props.onNavigate} onToast={onToast} />}
          {tab === 'safety' && <SecurityView onToast={onToast} />}
          {tab === 'advanced' && (
            <div style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
              <div className="hub-nested-tabs" role="tablist" aria-label="Advanced views">
                {(
                  [
                    ['mcp', 'MCP Servers & Registry'],
                    ['plugins', 'Plugins, Skills & Marketplaces'],
                    ['tools', 'Tool Registry'],
                    ['prompts', 'Custom System Prompts'],
                  ] as [AdvancedTab, string][]
                ).map(([id, label]) => (
                  <button key={id} role="tab" aria-selected={advTab === id} className={advTab === id ? 'active' : ''} onClick={() => setAdvTab(id)}>
                    {label}
                  </button>
                ))}
              </div>
              <div className="hub-fill">
                {advTab === 'mcp' && <McpPanel onToast={onToast} />}
                {advTab === 'plugins' && <PluginsPanel onToast={onToast} />}
                {advTab === 'tools' && <ToolPanel onToast={onToast} />}
                {advTab === 'prompts' && <SystemPromptsPanel onToast={onToast} />}
              </div>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
