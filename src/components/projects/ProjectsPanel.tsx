// SPDX-License-Identifier: Apache-2.0
// Guild Foundry AI — Phase 4: projects panel.
// Composes explorer + code editor + terminal + git + checkpoints over one
// sandboxed project root.
import React, { useEffect, useState } from 'react';
import { invoke, DesktopCapabilityRequired } from '../../lib/api';
import { pickFolder } from '../../lib/dialog';
import { useUiMode } from '../../lib/uiMode';
import { ProjectExplorer } from './ProjectExplorer';
import { CodeEditor, type AgentHighlight } from './CodeEditor';
import { Terminal } from './Terminal';
import { GitPanel } from './GitPanel';
import { CheckpointPanel } from './CheckpointPanel';
import type { NavSection } from '../AppShell';
import { AgentHarness } from '../agent/AgentHarness';
import './projects.css';

export function ProjectsPanel({
  onToast,
  onNavigate,
}: {
  onToast: (t: string) => void;
  onNavigate: (s: NavSection) => void;
}): React.ReactElement {
  const [uiMode] = useUiMode();
  const [projectRoot, setProjectRoot] = useState<string>('');
  const [rootInput, setRootInput] = useState<string>('');
  const [rootError, setRootError] = useState<string>('');
  const [loadingRoot, setLoadingRoot] = useState(true);
  const [openRequest, setOpenRequest] = useState<{ rel: string; nonce: number } | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [agentHighlight, setAgentHighlight] = useState<AgentHighlight | null>(null);
  const [showTerminal, setShowTerminal] = useState(uiMode === 'pro');
  const [rightPane, setRightPane] = useState<'none' | 'agent' | 'git' | 'checkpoints'>(
    uiMode === 'pro' ? 'agent' : 'none',
  );

  useEffect(() => {
    if (uiMode === 'pro') {
      setShowTerminal(true);
      setRightPane((cur) => (cur === 'none' ? 'agent' : cur));
    }
  }, [uiMode]);

  const browseProjectFolder = async () => {
    const dir = await pickFolder('Open project folder');
    if (!dir) return;
    setRootInput(dir);
    try {
      const r = await invoke<string>('ws_project_root', { root: dir });
      setProjectRoot(r);
      setRootInput(r);
      setRootError('');
      setOpenRequest(null);
      setSelected(null);
      onToast('Project folder opened');
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setRootError(msg);
      onToast(msg);
    }
  };

  const loadDefaultRoot = async () => {
    setLoadingRoot(true);
    try {
      const r = await invoke<string>('ws_project_root', { root: null });
      setProjectRoot(r);
      setRootInput(r);
      setRootError('');
    } catch (err) {
      const msg =
        err instanceof DesktopCapabilityRequired
          ? 'Desktop Capability Required — open this workspace in the native app.'
          : err instanceof Error
            ? err.message
            : String(err);
      setRootError(msg);
      onToast(msg);
    } finally {
      setLoadingRoot(false);
    }
  };

  useEffect(() => {
    void loadDefaultRoot();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const applyRoot = async () => {
    try {
      const r = await invoke<string>('ws_project_root', {
        root: rootInput.trim() || null,
      });
      setProjectRoot(r);
      setRootInput(r);
      setRootError('');
      setOpenRequest(null);
      setSelected(null);
      onToast('Project root set');
    } catch (err) {
      setRootError(err instanceof Error ? err.message : String(err));
      onToast(err instanceof Error ? err.message : String(err));
    }
  };

  const openFile = (rel: string) => {
    setSelected(rel);
    setOpenRequest((prev) => ({ rel, nonce: (prev?.nonce ?? 0) + 1 }));
    // Agent-change highlights are cleared when the user opens another file;
    // Phase 6 agents set them via this panel's prop.
    setAgentHighlight(null);
  };

  if (!projectRoot) {
    return (
      <div className="gf-workspace">
        <div className="gf-pane" style={{ flex: 1, padding: 16, gap: 10 }}>
          <div className="gf-pane-header">
            <span>Projects</span>
          </div>
          {loadingRoot ? (
            <p className="gf-muted">Resolving project workspace…</p>
          ) : (
            <>
              {rootError && <div className="gf-offline-note">{rootError}</div>}
              <div className="gf-row" style={{ gap: 8 }}>
                <span className="gf-label">Project folder</span>
                <input
                  className="gf-input gf-grow"
                  value={rootInput}
                  placeholder="/absolute/path/to/project"
                  onChange={(e) => setRootInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') void applyRoot();
                  }}
                />
                <button className="gf-btn primary" onClick={() => void browseProjectFolder()}>
                  Browse…
                </button>
                <button className="gf-btn" onClick={() => void applyRoot()}>
                  Open
                </button>
                <button className="gf-btn" onClick={() => void loadDefaultRoot()}>
                  Retry
                </button>
              </div>
            </>
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="gf-workspace" style={{ flexDirection: 'column' }}>
      <div
        className="gf-row"
        style={{
          padding: '6px 12px',
          gap: 6,
          flexWrap: 'wrap',
          borderBottom: '1px solid var(--gf-border)',
          background: 'var(--gf-panel)',
        }}
      >
        <span className="gf-label" style={{ margin: 0 }}>Project</span>
        <input
          className="gf-input gf-grow"
          style={{ fontFamily: 'var(--gf-mono)', fontSize: 12, minWidth: 180 }}
          value={rootInput}
          onChange={(e) => setRootInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void applyRoot();
          }}
          title="Project folder path — files, terminal, and Git stay inside this folder"
        />
        <button className="gf-btn gf-btn-sm" onClick={() => void browseProjectFolder()}>
          Browse…
        </button>
        <button className="gf-btn gf-btn-sm" onClick={() => void applyRoot()}>
          Open
        </button>
        <span style={{ width: 8 }} />
        <button
          className={`gf-btn gf-btn-sm${showTerminal ? ' primary' : ''}`}
          onClick={() => setShowTerminal((s) => !s)}
          title="Toggle sandboxed terminal at bottom"
        >
          Terminal
        </button>
        <button
          className={`gf-btn gf-btn-sm${rightPane === 'agent' ? ' primary' : ''}`}
          onClick={() => setRightPane((p) => (p === 'agent' ? 'none' : 'agent'))}
          title="Toggle AI coding assistant"
        >
          AI Assistant
        </button>
        <button
          className={`gf-btn gf-btn-sm${rightPane === 'git' ? ' primary' : ''}`}
          onClick={() => setRightPane((p) => (p === 'git' ? 'none' : 'git'))}
          title="Toggle Git source control"
        >
          Git
        </button>
        <button
          className={`gf-btn gf-btn-sm${rightPane === 'checkpoints' ? ' primary' : ''}`}
          onClick={() => setRightPane((p) => (p === 'checkpoints' ? 'none' : 'checkpoints'))}
          title="Toggle undoable file checkpoints"
        >
          Checkpoints
        </button>
      </div>
      <div className="gf-projects" style={{ flex: 1, minHeight: 0 }}>
        <ProjectExplorer
          projectRoot={projectRoot}
          selected={selected}
          onOpenFile={openFile}
          onToast={onToast}
        />
        <div className="gf-projects-col" style={{ flex: 1, minWidth: 0 }}>
          <div style={{ flex: 2, display: 'flex', minHeight: 0 }}>
            <CodeEditor
              projectRoot={projectRoot}
              openRequest={openRequest}
              agentHighlight={agentHighlight}
              onToast={onToast}
            />
          </div>
          {showTerminal && (
            <div
              style={{
                flex: 1,
                display: 'flex',
                minHeight: 180,
                borderTop: '1px solid var(--gf-border)',
              }}
            >
              <Terminal projectRoot={projectRoot} onToast={onToast} />
            </div>
          )}
        </div>
        {rightPane === 'agent' && (
          <div className="gf-projects-col" style={{ width: 420, minWidth: 320 }}>
            <AgentHarness variant="projects" onToast={onToast} onNavigate={onNavigate} />
          </div>
        )}
        {rightPane === 'git' && (
          <div className="gf-projects-col" style={{ width: 380, minWidth: 300 }}>
            <GitPanel projectRoot={projectRoot} onToast={onToast} />
          </div>
        )}
        {rightPane === 'checkpoints' && (
          <div className="gf-projects-col" style={{ width: 360, minWidth: 280 }}>
            <CheckpointPanel projectRoot={projectRoot} onToast={onToast} />
          </div>
        )}
      </div>
    </div>
  );
}
