// SPDX-License-Identifier: Apache-2.0
import React, { useEffect, useState } from 'react';
import { invoke, isDesktop } from '../../lib/api';
import { pickFile } from '../../lib/dialog';
import { useUiMode } from '../../lib/uiMode';
import './memory.css';

// Phase 10 — MemoryPanel: model-isolated memory with composite-key display.
// Composite key = scope + provider + model + version + key. Every query
// carries all five parts; the backend enforces isolation at DB + app level.

const SCOPES = ['conversation', 'model', 'agent', 'project', 'workspace', 'global'] as const;

const CLAIM_TYPES = ['verified_fact', 'model_claim', 'user_decision', 'inference', 'unresolved'] as const;

interface MemoryEntry {
  scope: string;
  providerId: string;
  modelName: string;
  version: string;
  scopeId: string | null;
  key: string;
  content: string;
  metadata: unknown;
  claimType: string;
  importance: number;
  accessCount: number;
  createdAt: string;
  updatedAt: string;
  flagged: string;
}

interface MemoryHit {
  entry: MemoryEntry;
  score: number;
  semantic?: boolean;
}

interface SemanticStatus {
  enabled: boolean;
  model: string | null;
  embedded: number;
  total: number;
  note: string;
}

interface ReindexReport {
  total: number;
  embedded: number;
  failed: number;
  model: string;
  firstError: string | null;
}

interface ConsolidationReport {
  deduped: number;
  prunedStale: number;
  contradictionsFlagged: number;
  rescored: number;
}

function compositeKey(e: MemoryEntry): string {
  return `${e.scope} / ${e.providerId} / ${e.modelName} / ${e.version || '—'} / ${e.key}`;
}

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function MemoryPanel(): React.ReactElement {
  const [uiMode] = useUiMode();
  const [scope, setScope] = useState<string>('project');
  const [providerId, setProviderId] = useState('local');
  const [modelName, setModelName] = useState('');
  const [version, setVersion] = useState('');
  const [key, setKey] = useState('');
  const [content, setContent] = useState('');
  const [claimType, setClaimType] = useState<string>('unresolved');
  const [query, setQuery] = useState('');
  const [hits, setHits] = useState<MemoryHit[]>([]);
  const [report, setReport] = useState<ConsolidationReport | null>(null);
  const [status, setStatus] = useState('');
  const [busy, setBusy] = useState(false);
  const [sem, setSem] = useState<SemanticStatus | null>(null);
  const [embedPath, setEmbedPath] = useState('');

  const refreshSem = async (): Promise<void> => {
    try {
      const st = await invoke<SemanticStatus>('memory_semantic_status');
      setSem(st);
      setEmbedPath(st.model ?? '');
    } catch {
      setSem(null);
    }
  };

  useEffect(() => {
    if (!isDesktop()) return;
    void refreshSem();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const saveEmbedModel = async (): Promise<void> => {
    setBusy(true);
    try {
      await invoke('memory_embed_set_model', { path: embedPath.trim() });
      await refreshSem();
      setStatus('embedding model set — run Reindex to index existing entries');
    } catch (e) {
      setStatus(`Model set failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const reindex = async (): Promise<void> => {
    setBusy(true);
    setStatus('indexing…');
    try {
      const r = await invoke<ReindexReport>('memory_embed_reindex');
      await refreshSem();
      setStatus(
        r.failed > 0
          ? `indexed ${r.embedded}/${r.total} — ${r.failed} failed${r.firstError ? ` (first: ${r.firstError})` : ''}`
          : `indexed ${r.embedded}/${r.total} entries with ${r.model.split('/').pop()}`,
      );
    } catch (e) {
      setStatus(`Reindex failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  };

  async function put(): Promise<void> {
    setBusy(true);
    setStatus('');
    try {
      await invoke<void>('memory_put', {
        scope,
        provider_id: providerId,
        model_name: modelName,
        version,
        scope_id: null,
        key,
        content,
        metadata_json: null,
        claim_type: claimType,
      });
      setStatus(`stored under ${scope} / ${providerId} / ${modelName || '—'} / ${version || '—'} / ${key}`);
      setKey('');
      setContent('');
    } catch (e) {
      setStatus(`Store failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  }

  async function get(): Promise<void> {
    setBusy(true);
    setStatus('');
    try {
      const value = await invoke<string | null>('memory_get', {
        scope,
        provider_id: providerId,
        model_name: modelName,
        version,
        key,
      });
      if (value == null) {
        setStatus('no entry under that composite key');
      } else {
        setContent(value);
        setStatus('loaded');
      }
    } catch (e) {
      setStatus(`Load failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  }

  async function search(): Promise<void> {
    setBusy(true);
    setStatus('');
    try {
      const r = await invoke<MemoryHit[]>('memory_search', {
        query,
        scope,
        provider_id: providerId,
        model_name: modelName,
        version,
      });
      const hits = r ?? [];
      setHits(hits);
      setStatus(`${hits.length} hit(s)`);
    } catch (e) {
      setStatus(`Search failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  }

  async function consolidate(): Promise<void> {
    if (!window.confirm('Run memory consolidation now? Duplicate and stale entries will be pruned.')) return;
    setBusy(true);
    setStatus('');
    try {
      const r = await invoke<ConsolidationReport>('memory_consolidate');
      setReport(r);
      setStatus('consolidation complete');
    } catch (e) {
      setStatus(`Consolidation failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  }

  async function removeEntry(entry: MemoryEntry): Promise<void> {
    if (!window.confirm(`Delete memory entry "${entry.key}"?`)) return;
    setBusy(true);
    try {
      await invoke('memory_delete', {
        provider_id: entry.providerId,
        model_name: entry.modelName,
        version: entry.version,
        scope: entry.scope,
        key: entry.key,
      });
      setHits((prev) =>
        prev.filter(
          (h) =>
            !(
              h.entry.scope === entry.scope &&
              h.entry.providerId === entry.providerId &&
              h.entry.modelName === entry.modelName &&
              h.entry.version === entry.version &&
              h.entry.key === entry.key
            ),
        ),
      );
      setStatus(`deleted ${entry.key}`);
    } catch (e) {
      setStatus(`Delete failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  }

  if (!isDesktop()) {
    return (
      <div className="gf-pane mem-panel">
        <div className="gf-pwa-notice">
          Memory requires the local SQLite database. <strong>Desktop Capability Required.</strong>
        </div>
      </div>
    );
  }

  return (
    <div className="gf-pane mem-panel">
      <div className="gf-pane-header">
        <span>Memory</span>
        <span className={`gf-badge${sem?.enabled ? ' ok' : ''}`} title={sem?.note}>
          {sem
            ? sem.enabled
              ? `Semantic search on · ${sem.embedded}/${sem.total}`
              : 'Keyword search active'
            : 'Checking…'}
        </span>
      </div>

      <div className="mem-search">
        <input
          className="gf-input"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !busy && query.trim().length >= 2) void search();
          }}
          placeholder="Search what your AI remembers…"
        />
        <button className="gf-btn primary" disabled={busy || query.trim().length < 2} onClick={() => void search()}>
          Search
        </button>
      </div>

      <div className="mem-grid">
        <label className="mem-span2">
          Title / topic
          <input className="gf-input" value={key} onChange={(e) => setKey(e.target.value)} placeholder="e.g. My preferred tone, project deadline, favorite tools" />
        </label>
        <label className="mem-span2">
          What should the AI remember?
          <textarea className="gf-textarea" value={content} onChange={(e) => setContent(e.target.value)} rows={3} placeholder="Write a plain-English note…" />
        </label>
      </div>

      <div className="mem-actions">
        <button className="gf-btn primary" disabled={busy || !key} onClick={() => void put()}>Save memory</button>
        <button className="gf-btn" disabled={busy || !key} onClick={() => void get()}>Load by title</button>
        <button className="gf-btn" disabled={busy} onClick={() => void consolidate()}>Clean up duplicates</button>
      </div>

      <details open={uiMode === 'pro'} style={{ marginTop: 8 }}>
        <summary className="gf-muted" style={{ cursor: 'pointer', fontSize: 12 }}>
          Advanced isolation &amp; semantic indexing ({scope} · {providerId})
        </summary>
        <div style={{ marginTop: 8, display: 'flex', flexDirection: 'column', gap: 8 }}>
          <div className="mem-tabs">
            {SCOPES.map((s) => (
              <button
                key={s}
                className={`gf-btn gf-btn-sm${scope === s ? ' primary' : ''}`}
                onClick={() => setScope(s)}
              >
                {s}
              </button>
            ))}
          </div>
          <div className="mem-grid">
            <label>Provider <input className="gf-input" value={providerId} onChange={(e) => setProviderId(e.target.value)} /></label>
            <label>Model <input className="gf-input" value={modelName} onChange={(e) => setModelName(e.target.value)} placeholder="model name" /></label>
            <label>Version <input className="gf-input" value={version} onChange={(e) => setVersion(e.target.value)} placeholder="optional" /></label>
            <label>Claim type
              <select className="gf-select" value={claimType} onChange={(e) => setClaimType(e.target.value)}>
                {CLAIM_TYPES.map((c) => <option key={c} value={c}>{c}</option>)}
              </select>
            </label>
          </div>
          <div className="mem-search">
            <input
              className="gf-input"
              value={embedPath}
              onChange={(e) => setEmbedPath(e.target.value)}
              placeholder="Offline embedding .gguf path (optional)"
            />
            <button
              className="gf-btn gf-btn-sm"
              disabled={busy}
              onClick={async () => {
                const f = await pickFile('Pick embedding GGUF model', ['gguf']);
                if (f) setEmbedPath(f);
              }}
            >
              Browse…
            </button>
            <button className="gf-btn gf-btn-sm" disabled={busy} onClick={() => void saveEmbedModel()}>Use model</button>
            <button className="gf-btn gf-btn-sm" disabled={busy || !sem?.enabled} onClick={() => void reindex()}>Reindex</button>
          </div>
        </div>
      </details>

      {status && <div className="mem-status">{status}</div>}

      {report && (
        <div className="mem-report">
          <span className="gf-badge">deduped {report.deduped}</span>
          <span className="gf-badge">pruned stale {report.prunedStale}</span>
          <span className="gf-badge err">contradictions {report.contradictionsFlagged}</span>
          <span className="gf-badge ok">rescored {report.rescored}</span>
        </div>
      )}

      <div className="mem-list">
        {hits.map((h) => (
          <div key={`${h.entry.scope}:${h.entry.providerId}:${h.entry.modelName}:${h.entry.version}:${h.entry.key}`} className="mem-entry">
            <div className="mem-entry-key">{compositeKey(h.entry)}</div>
            <div className="mem-entry-body">{h.entry.content}</div>
            <div className="mem-entry-meta">
              <span className="gf-badge">{h.entry.claimType}</span>
              {h.semantic && <span className="gf-badge ok">semantic</span>}
              <span className="gf-badge idle">score {(typeof h.score === 'number' ? h.score : 0).toFixed(2)}</span>
              <span className="gf-badge idle">importance {(typeof h.entry.importance === 'number' ? h.entry.importance : 0).toFixed(2)}</span>
              {h.entry.flagged && <span className="gf-badge err">flagged: {h.entry.flagged}</span>}
              <button
                className="gf-btn gf-btn-sm"
                style={{ marginLeft: 'auto' }}
                disabled={busy}
                onClick={() => void removeEntry(h.entry)}
              >
                Delete
              </button>
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}
