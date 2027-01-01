// SPDX-License-Identifier: Apache-2.0
// Phase 5 — Builder Studio: prompt-first goal input, contextual run controls,
// compact progress pill with an expandable details drawer, inline task graph
// and requirements, and a bottom orchestration log drawer. Drives
// src/lib/agentLoop.ts.

import { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '../../lib/api';
import { pickFolder } from '../../lib/dialog';
import { getProviders, listModels, type ModelInfo } from '../../lib/providers';
import { runAgentLoop } from '../../lib/agentLoop';
import TaskGraph from './TaskGraph';
import ApprovalGate from './ApprovalGate';
import RequirementsPanel from './RequirementsPanel';
import { saveRecoveryPoint } from '../diagnostics/CrashRecovery';
import './builder.css';
import {
  BUILDER_STATES,
  type AgentInfo,
  type BuilderState,
  type ModelChoice,
  type RunMode,
  type RunSummary,
} from './types';

interface LogLine {
  text: string;
  cls?: string;
  at: string;
}

const MODES: RunMode[] = ['SAFE', 'ASSISTED', 'AUTONOMOUS'];

const MODE_HELP: Record<RunMode, string> = {
  SAFE: 'Ask me before making big changes.',
  ASSISTED: 'Pause only on high-risk actions; handle routine edits automatically.',
  AUTONOMOUS: 'Only credentials, pushes, and releases ask.',
};

const LAST_PROVIDER_KEY = 'agent.active_provider';
const LAST_MODEL_KEY = 'agent.active_model';

const EXAMPLE_GOALS = [
  { label: 'Budget tracker', prompt: 'Build a clean personal budget tracker web app with monthly categories, spending charts, dark mode, and CSV export.' },
  { label: 'Habit & todo app', prompt: 'Build a daily habit and todo tracker with streaks, categories, local persistence, and a calm minimalist UI.' },
  { label: 'Markdown notes', prompt: 'Build a fast offline Markdown notes app with folders, live preview, full-text search, and export to HTML.' },
  { label: 'Invoice maker', prompt: 'Build a simple freelance invoice generator with line items, automatic tax/totals, client presets, and print-ready PDF view.' },
];

function folderLabel(path: string): string {
  const cleaned = path.replace(/\/+$/, '');
  if (!cleaned) return path;
  const parts = cleaned.split('/');
  return parts[parts.length - 1] || cleaned;
}

function prettyState(state?: string): string {
  if (!state) return '';
  return state
    .toLowerCase()
    .split('_')
    .map((word) => (word ? word[0].toUpperCase() + word.slice(1) : word))
    .join(' ');
}

export default function BuilderStudio({
  selectedRunId,
  initialGoal,
}: {
  selectedRunId?: string;
  initialGoal?: { goal: string; nonce: number } | null;
} = {}) {
  const [goal, setGoal] = useState('');
  const [mode, setMode] = useState<RunMode>('ASSISTED');
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [logOpen, setLogOpen] = useState(false);

  const [providers, setProviders] = useState<Array<{ id: string; name: string; status: string }>>([]);
  const [providerId, setProviderId] = useState('');
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [modelId, setModelId] = useState('');
  const [agents, setAgents] = useState<AgentInfo[]>([]);
  const [run, setRun] = useState<RunSummary | null>(null);
  const [recoverable, setRecoverable] = useState<RunSummary[]>([]);
  const [log, setLog] = useState<LogLine[]>([]);
  const [taskTick, setTaskTick] = useState(0);
  const [tab, setTab] = useState<'tasks' | 'requirements'>('tasks');
  const [error, setError] = useState('');
  const [projectRoot, setProjectRoot] = useState('');
  const [prompts, setPrompts] = useState<Record<string, string>>({});
  const [running, setRunning] = useState(false);
  const stopRef = useRef(false);
  const runningRef = useRef(false);
  const preferredProviderRef = useRef('');
  const preferredModelRef = useRef('');
  const advancedRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!advancedOpen) return;
    const onMouseDown = (e: MouseEvent) => {
      if (advancedRef.current && !advancedRef.current.contains(e.target as Node)) {
        setAdvancedOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setAdvancedOpen(false);
    };
    window.addEventListener('mousedown', onMouseDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('mousedown', onMouseDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [advancedOpen]);

  useEffect(() => {
    if (initialGoal?.goal) {
      setGoal(initialGoal.goal);
    }
  }, [initialGoal?.nonce, initialGoal?.goal]);

  const logLine = useCallback((text: string, cls?: string) => {
    setLog((prev) => [...prev.slice(-400), { text, cls, at: new Date().toLocaleTimeString() }]);
    if (cls === 'err') setLogOpen(true);
  }, []);

  const refreshRun = useCallback(async (id: string) => {
    try {
      const s = await invoke<RunSummary>('run_status', { run_id: id });
      setRun(s);
      return s;
    } catch (e: unknown) {
      logLine(`run_status failed: ${e instanceof Error ? e.message : String(e)}`, 'err');
      return null;
    }
  }, [logLine]);

  const loadRecoverable = useCallback(async () => {
    try {
      const found = await invoke<RunSummary[]>('run_recover');
      setRecoverable(found ?? []);
    } catch {
      setRecoverable([]);
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    void invoke<AgentInfo[]>('agent_list')
      .then((list) => {
        if (!cancelled) setAgents(list ?? []);
      })
      .catch((e: unknown) => {
        if (!cancelled) logLine(`agent_list: ${e instanceof Error ? e.message : String(e)}`, 'err');
      });
    void invoke<Record<string, string>>('settings_load_prompts')
      .then((p) => {
        if (!cancelled) setPrompts(p ?? {});
      })
      .catch(() => undefined);
    void invoke<string>('ws_project_root', { root: null })
      .then((root) => {
        if (!cancelled) setProjectRoot(root ?? '');
      })
      .catch(() => undefined);
    void loadRecoverable();
    void (async () => {
      try {
        const [savedProvider, savedModel] = await Promise.all([
          invoke<string | null>('settings_get', { key: LAST_PROVIDER_KEY }).catch(() => null),
          invoke<string | null>('settings_get', { key: LAST_MODEL_KEY }).catch(() => null),
        ]);
        if (typeof savedProvider === 'string') preferredProviderRef.current = savedProvider;
        if (typeof savedModel === 'string') preferredModelRef.current = savedModel;
        if (cancelled) return;
        const ps = await getProviders();
        if (cancelled) return;
        const mapped = (ps ?? []).map((p) => ({ id: p.id, name: p.name, status: p.status }));
        setProviders(mapped);
        const preferred = preferredProviderRef.current;
        const chosen =
          mapped.find((p) => p.id === preferred) ??
          mapped.find((p) => p.status === 'connected') ??
          mapped[0];
        if (chosen) setProviderId(chosen.id);
      } catch (e: unknown) {
        if (!cancelled) logLine(`providers: ${e instanceof Error ? e.message : String(e)}`, 'err');
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [logLine, loadRecoverable]);

  useEffect(() => {
    if (!providerId) {
      setModels([]);
      setModelId('');
      return;
    }
    let cancelled = false;
    listModels(providerId)
      .then((ms) => {
        if (cancelled) return;
        const list = ms ?? [];
        setModels(list);
        setModelId((prev) => {
          const preferred = preferredModelRef.current;
          if (preferred && list.some((m) => m.model_id === preferred)) return preferred;
          if (prev && list.some((m) => m.model_id === prev)) return prev;
          return list[0]?.model_id ?? '';
        });
      })
      .catch(() => {
        if (!cancelled) {
          setModels([]);
          setModelId('');
        }
      });
    return () => {
      cancelled = true;
    };
  }, [providerId]);

  const model: ModelChoice = { providerId, modelId };

  const launchLoop = useCallback(
    async (runId: string, runGoal: string, runMode: RunMode) => {
      if (runningRef.current) return;
      runningRef.current = true;
      setRunning(true);
      stopRef.current = false;
      setError('');
      void saveRecoveryPoint({ section: 'builder', runId, goal: runGoal, mode: runMode }).catch(
        () => undefined,
      );
      logLine(`starting orchestration loop (mode ${runMode})`, 'gold');
      try {
        await runAgentLoop({
          runId,
          goal: runGoal,
          mode: runMode,
          model: { providerId, modelId },
          getPrompt: (key) => prompts[key] ?? '',
          onLog: logLine,
          onStateChange: (s: BuilderState) =>
            setRun((r) => (r ? { ...r, state: s } : r)),
          onTasksChange: () => {
            setTaskTick((t) => t + 1);
            void refreshRun(runId);
          },
          shouldStop: () => stopRef.current,
          projectRoot: projectRoot || undefined,
        });
      } catch (e: unknown) {
        const msg = e instanceof Error ? e.message : String(e);
        logLine(`loop ended: ${msg}`, 'err');
        setError(msg);
      } finally {
        runningRef.current = false;
        setRunning(false);
        void invoke('crash_state_clear').catch(() => undefined);
        void refreshRun(runId);
        void loadRecoverable();
      }
    },
    [providerId, modelId, prompts, logLine, refreshRun, projectRoot, loadRecoverable],
  );

  useEffect(() => {
    if (!selectedRunId || runningRef.current) return;
    void refreshRun(selectedRunId).then((r) => {
      if (r) {
        setGoal(r.goal);
        setMode((r.mode as RunMode) || 'ASSISTED');
      }
    });
    void loadRecoverable();
  }, [selectedRunId, refreshRun, loadRecoverable]);

  useEffect(
    () => () => {
      stopRef.current = true;
    },
    [],
  );

  const selectProvider = (id: string) => {
    setProviderId(id);
    preferredProviderRef.current = id;
    void invoke('settings_set', { key: LAST_PROVIDER_KEY, value: id }).catch(() => undefined);
  };

  const selectModel = (id: string) => {
    setModelId(id);
    preferredModelRef.current = id;
    void invoke('settings_set', { key: LAST_MODEL_KEY, value: id }).catch(() => undefined);
  };

  const startRun = async () => {
    const g = goal.trim();
    if (!g) {
      setError('Describe what to build first.');
      return;
    }
    if (!providerId || !modelId) {
      setError('Connect an AI provider and pick a model in Advanced first.');
      return;
    }
    setError('');
    setAdvancedOpen(false);
    preferredProviderRef.current = providerId;
    preferredModelRef.current = modelId;
    void invoke('settings_set', { key: LAST_PROVIDER_KEY, value: providerId }).catch(() => undefined);
    void invoke('settings_set', { key: LAST_MODEL_KEY, value: modelId }).catch(() => undefined);
    try {
      const runId = await invoke<string>('run_start', { goal: g, mode });
      setLog([]);
      setLogOpen(false);
      setDetailsOpen(false);
      logLine(`run started: ${runId.slice(0, 8)}`, 'ok');
      await refreshRun(runId);
      void launchLoop(runId, g, mode);
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const cancelRun = async () => {
    stopRef.current = true;
    if (!run) return;
    try {
      await invoke('run_cancel', { run_id: run.id });
      logLine('run cancelled', 'err');
    } catch (e: unknown) {
      logLine(`cancel: ${e instanceof Error ? e.message : String(e)}`, 'err');
    }
    void refreshRun(run.id);
    void loadRecoverable();
  };

  const recoverRuns = async () => {
    setError('');
    try {
      const found = await invoke<RunSummary[]>('run_recover');
      setRecoverable(found ?? []);
      if (!found || found.length === 0) {
        logLine('no interrupted runs to recover', 'gold');
        return;
      }
      const r = found[0];
      setLog([]);
      setLogOpen(false);
      setDetailsOpen(false);
      logLine(`recovering run ${r.id.slice(0, 8)} at ${r.state}`, 'gold');
      setRun(r);
      setGoal(r.goal);
      setMode((r.mode as RunMode) || 'ASSISTED');
      void launchLoop(r.id, r.goal, r.mode as RunMode);
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const browseRoot = async () => {
    const dir = await pickFolder('Choose project folder for App Builder');
    if (dir) setProjectRoot(dir);
  };

  const stateIdx = run ? BUILDER_STATES.indexOf(run.state as BuilderState) : -1;
  const statePosition = stateIdx >= 0 ? stateIdx + 1 : 0;
  const errorCount = log.filter((line) => line.cls === 'err').length;

  return (
    <div className="bld-wrap">
      <ApprovalGate runId={run?.id} />

      <section className="bld-panel bld-hero">
        <h2 className="bld-hero-title">What do you want to build?</h2>
        <p className="gf-muted bld-hero-copy">
          Describe your app in plain English. The AI team plans, writes code, tests it, and asks
          before risky changes.
        </p>
        <textarea
          className="gf-textarea bld-prompt-input"
          placeholder="Example: Build me a personal budget tracker with dark mode, monthly charts, and CSV export…"
          value={goal}
          onChange={(e) => setGoal(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              if (!running) void startRun();
            }
          }}
          aria-label="Describe the app to build"
        />

        {!running && !goal.trim() && (
          <div className="bld-ideas" aria-label="Example goals">
            <span className="gf-muted bld-ideas-label">Ideas:</span>
            {EXAMPLE_GOALS.map((ex) => (
              <button
                key={ex.label}
                type="button"
                className="bld-chip bld-idea-chip"
                onClick={() => setGoal(ex.prompt)}
              >
                {ex.label}
              </button>
            ))}
          </div>
        )}

        {error && <div className="bld-error">{error}</div>}

        <div className="bld-prompt-bar">
          <div className="bld-prompt-controls">
            <button
              type="button"
              className={`bld-chip bld-folder-chip ${projectRoot ? 'is-set' : ''}`}
              onClick={() => void browseRoot()}
              title={projectRoot || 'Choose a project folder'}
            >
              <span className="bld-chip-label">Folder</span>
              <span className="bld-chip-value">
                {projectRoot ? folderLabel(projectRoot) : 'Choose folder'}
              </span>
            </button>

            <div className="bld-popover-wrap" ref={advancedRef}>
              <button
                type="button"
                className={`bld-chip bld-advanced-trigger ${advancedOpen ? 'is-open' : ''}`}
                onClick={() => setAdvancedOpen((open) => !open)}
                aria-expanded={advancedOpen}
                aria-haspopup="dialog"
              >
                Advanced
              </button>
              {advancedOpen && (
                <div className="bld-popover" role="dialog" aria-label="Advanced build settings">
                  <div>
                    <label className="gf-label" htmlFor="bld-adv-mode">Autonomy mode</label>
                    <select
                      id="bld-adv-mode"
                      className="gf-select"
                      value={mode}
                      onChange={(e) => setMode(e.target.value as RunMode)}
                      disabled={running}
                    >
                      {MODES.map((m) => (
                        <option key={m} value={m}>{m}</option>
                      ))}
                    </select>
                    <div className="gf-muted bld-mode-help">{MODE_HELP[mode]}</div>
                  </div>
                  <div>
                    <label className="gf-label" htmlFor="bld-adv-provider">Provider</label>
                    <select
                      id="bld-adv-provider"
                      className="gf-select"
                      value={providerId}
                      onChange={(e) => selectProvider(e.target.value)}
                      disabled={running}
                    >
                      {providers.length === 0 && <option value="">No AI connected — open Models</option>}
                      {providers.map((p) => (
                        <option key={p.id} value={p.id}>{p.name} ({p.status})</option>
                      ))}
                    </select>
                  </div>
                  <div>
                    <label className="gf-label" htmlFor="bld-adv-model">Model</label>
                    <select
                      id="bld-adv-model"
                      className="gf-select"
                      value={modelId}
                      onChange={(e) => selectModel(e.target.value)}
                      disabled={running}
                    >
                      {models.length === 0 && <option value="">No models available</option>}
                      {models.map((m) => (
                        <option key={m.id} value={m.model_id}>{m.name}</option>
                      ))}
                    </select>
                  </div>
                </div>
              )}
            </div>
          </div>

          <div className="bld-prompt-actions">
            {recoverable.length > 0 && !running && (
              <button
                type="button"
                className="gf-btn bld-resume-btn"
                onClick={() => void recoverRuns()}
                title="Resume an interrupted or crashed build"
              >
                Resume / Recover
              </button>
            )}
            {running ? (
              <button
                type="button"
                className="gf-btn danger bld-build-btn"
                onClick={() => void cancelRun()}
              >
                Stop
              </button>
            ) : (
              <button
                type="button"
                className="gf-btn primary bld-build-btn"
                onClick={() => void startRun()}
              >
                Build
              </button>
            )}
          </div>
        </div>
      </section>

      {run && (
        <section className="bld-panel bld-active-run">
          <div className="bld-run-head">
            <div className="bld-run-metadata">
              <strong>Build progress — {run.status}</strong>
              {run.pending_approvals > 0 && (
                <span className="bld-approval-badge">
                  {run.pending_approvals} waiting for approval
                </span>
              )}
              <div className="gf-muted bld-run-goal">{run.goal}</div>
            </div>
            <button
              type="button"
              className={`bld-progress-pill ${detailsOpen ? 'is-open' : ''}`}
              onClick={() => setDetailsOpen((open) => !open)}
              aria-expanded={detailsOpen}
              aria-label="Toggle detailed stages and AI team"
            >
              {prettyState(run.state)} · {statePosition}/14
            </button>
          </div>

          {detailsOpen && (
            <div className="bld-drawer">
              <div className="bld-drawer-col">
                <h3>Detailed stages</h3>
                <div className="bld-rail">
                  {BUILDER_STATES.map((s, i) => (
                    <div
                      key={s}
                      className={`bld-rail-state ${i < stateIdx ? 'done' : ''} ${i === stateIdx ? 'current' : ''}`}
                    >
                      <span className="dot" />
                      {prettyState(s)}
                    </div>
                  ))}
                </div>
              </div>
              <div className="bld-drawer-col">
                <h3>AI team ({agents.length})</h3>
                {agents.map((a) => (
                  <div key={a.id} className="bld-agent-row">
                    <div className="bld-agent-name">{a.name}</div>
                    <div className="gf-muted bld-agent-role">{a.role}</div>
                  </div>
                ))}
              </div>
            </div>
          )}

          <div className="bld-run-tabs" role="tablist" aria-label="Active build details">
            <button
              type="button"
              role="tab"
              aria-selected={tab === 'tasks'}
              className={tab === 'tasks' ? 'active' : ''}
              onClick={() => setTab('tasks')}
            >
              Task graph
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab === 'requirements'}
              className={tab === 'requirements' ? 'active' : ''}
              onClick={() => setTab('requirements')}
            >
              Requirements
            </button>
            <span className="gf-muted bld-run-id">
              {run.id.slice(0, 8)} · {run.state}
            </span>
          </div>

          {tab === 'tasks' ? (
            <TaskGraph runId={run.id} refreshKey={taskTick} />
          ) : (
            <RequirementsPanel
              runId={run.id}
              model={model}
              onChanged={() => {
                setTaskTick((t) => t + 1);
                void refreshRun(run.id);
              }}
            />
          )}
        </section>
      )}

      {log.length > 0 && (
        <section className={`bld-log-drawer ${logOpen ? 'open' : ''}`}>
          <button
            type="button"
            className="bld-log-drawer-head"
            onClick={() => setLogOpen((open) => !open)}
            aria-expanded={logOpen}
          >
            <span>Orchestration log</span>
            <span className="bld-log-badge">
              {errorCount > 0 && (
                <span className="bld-log-error-count">
                  {errorCount} error{errorCount === 1 ? '' : 's'}
                </span>
              )}
              {errorCount > 0 && ' · '}
              {log.length} line{log.length === 1 ? '' : 's'}
            </span>
          </button>
          {logOpen && (
            <div className="bld-log">
              {log.map((line, i) => (
                <div key={i} className={line.cls}>
                  <span className="t">[{line.at}]</span> {line.text}
                </div>
              ))}
            </div>
          )}
        </section>
      )}
    </div>
  );
}
