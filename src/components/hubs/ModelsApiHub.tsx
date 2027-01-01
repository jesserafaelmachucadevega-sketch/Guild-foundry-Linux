// SPDX-License-Identifier: Apache-2.0
// AI Models Hub — consolidated into 3 plain-English tabs:
//   1. Cloud AI (API keys & quick connect)
//   2. Offline AI (download recommended GGUF + manage installed local models)
//   3. All Models (searchable catalog, favorites, aliases, and router)

import React, { useEffect, useState } from 'react';
import { ProvidersPanel } from '../providers/ProvidersPanel';
import { ModelCatalog } from '../models/ModelCatalog';
import { LocalModels } from '../models/LocalModels';
import { ModelDownload } from '../models/ModelDownload';
import './hub.css';

export type ModelsInitialTab = 'providers' | 'offline' | 'catalog';

interface Props {
  onToast: (t: string) => void;
  initialTab?: ModelsInitialTab;
}

export function ModelsApiHub({ onToast, initialTab = 'providers' }: Props): React.ReactElement {
  const [tab, setTab] = useState<ModelsInitialTab>(initialTab);

  useEffect(() => {
    setTab(initialTab);
  }, [initialTab]);

  return (
    <div className="gf-workspace">
      <div className="gf-pane" style={{ flex: 1, minWidth: 0, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
        <div className="gf-pane-header">
          <span>AI Models</span>
          <span className="gf-view-switcher" role="tablist" aria-label="AI Models views">
            {(
              [
                ['providers', 'Cloud AI'],
                ['offline', 'Offline AI (Free & Private)'],
                ['catalog', 'All Models'],
              ] as [ModelsInitialTab, string][]
            ).map(([id, label]) => (
              <button
                key={id}
                role="tab"
                aria-selected={tab === id}
                className={tab === id ? 'active' : ''}
                onClick={() => setTab(id)}
              >
                {label}
              </button>
            ))}
          </span>
        </div>
        <div className="hub-fill">
          {tab === 'providers' && <ProvidersPanel onToast={onToast} />}
          {tab === 'offline' && (
            <div style={{ flex: 1, minHeight: 0, overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 14, padding: 12 }}>
              <ModelDownload onToast={onToast} />
              <hr className="gf-divider" />
              <div>
                <h3 style={{ margin: '0 0 8px' }}>Installed Offline Models (.gguf)</h3>
                <LocalModels onToast={onToast} />
              </div>
            </div>
          )}
          {tab === 'catalog' && <ModelCatalog onToast={onToast} />}
        </div>
      </div>
    </div>
  );
}
