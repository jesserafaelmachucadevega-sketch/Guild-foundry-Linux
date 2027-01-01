// SPDX-License-Identifier: Apache-2.0
// App Builder Studio hub — the multi-agent developer workbench with interior
// sub-tabs: Build (workspace), Runs (history), Scheduled (background tasks),
// and Artifacts (builds/templates/releases) share one hub instead of four
// sparse sidebar entries.

import React, { useState } from 'react';
import BuilderStudio from '../builder/BuilderStudio';
import RunHistory from '../builder/RunHistory';
import { ScheduledPanel } from '../scheduler/ScheduledPanel';
import { ArtifactsTabs } from '../artifacts/ArtifactsTabs';
import './hub.css';

interface Props {
  onToast: (t: string) => void;
  initialGoal?: { goal: string; nonce: number } | null;
}

type BuilderTab = 'build' | 'runs' | 'scheduled' | 'artifacts';

export function BuilderHub({ onToast, initialGoal }: Props): React.ReactElement {
  const [tab, setTab] = useState<BuilderTab>('build');
  const [runsTick, setRunsTick] = useState(0);
  const [selectedRunId, setSelectedRunId] = useState<string | undefined>(undefined);

  React.useEffect(() => {
    if (initialGoal?.goal) setTab('build');
  }, [initialGoal?.nonce, initialGoal?.goal]);

  const openTab = (t: BuilderTab) => {
    if (t === 'runs') setRunsTick((n) => n + 1);
    setTab(t);
  };

  return (
    <div className="gf-workspace">
      <div className="gf-pane" style={{ flex: 1, minWidth: 0, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
        <div className="gf-pane-header">
          <span>App Builder</span>
          <span className="gf-view-switcher" role="tablist" aria-label="Builder views">
            {(
              [
                ['build', 'Build'],
                ['runs', 'Runs'],
                ['scheduled', 'Scheduled'],
                ['artifacts', 'Artifacts'],
              ] as [BuilderTab, string][]
            ).map(([id, label]) => (
              <button key={id} role="tab" aria-selected={tab === id} className={tab === id ? 'active' : ''} onClick={() => openTab(id)}>
                {label}
              </button>
            ))}
          </span>
        </div>
        <div className="hub-fill">
          <div
            style={{
              display: tab === 'build' ? 'flex' : 'none',
              flex: 1,
              flexDirection: 'column',
              minHeight: 0,
            }}
          >
            <BuilderStudio selectedRunId={selectedRunId} initialGoal={initialGoal} />
          </div>
          {tab === 'runs' && (
            <div className="gf-pane" style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
              <RunHistory
                refreshKey={runsTick}
                selectedId={selectedRunId}
                onSelect={(r) => {
                  setSelectedRunId(r.id);
                  setTab('build');
                  onToast(`Opened run ${r.id.slice(0, 8)} in the workspace`);
                }}
              />
            </div>
          )}
          {tab === 'scheduled' && <ScheduledPanel onToast={onToast} />}
          {tab === 'artifacts' && <ArtifactsTabs onToast={onToast} />}
        </div>
      </div>
    </div>
  );
}
