// SPDX-License-Identifier: Apache-2.0
import React, { useEffect, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { invoke, isDesktop, DesktopCapabilityRequired } from '../../lib/api';
import './memory.css';

// Phase 10 — ResearchPanel: web research engine UI.
// Starts a background job, follows research://update progress events,
// renders cited extractive results with provenance links.

interface CitedResult {
  index: number;
  title: string;
  url: string;
  snippet: string;
  keySentences: string[];
}

interface ResearchUpdate {
  job_id?: string;
  jobId?: string;
  stage: string;
  progress: number;
  message: string;
}

interface ResearchStatus {
  id: string;
  query: string;
  state: string;
  stage: string;
  progress: number;
  results: CitedResult[];
  synthesis: string;
  comparisons: string[];
  error: string;
}

const STAGES = ['search', 'collect', 'deduplicate', 'extract', 'cite', 'compare', 'synthesize'] as const;

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function ResearchPanel(): React.ReactElement {
  const [query, setQuery] = useState('');
  const [jobId, setJobId] = useState<string | null>(null);
  const [stage, setStage] = useState('');
  const [progress, setProgress] = useState(0);
  const [message, setMessage] = useState('');
  const [status, setStatus] = useState<ResearchStatus | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const activeJob = useRef<string | null>(null);

  useEffect(() => {
    if (!isDesktop()) return;
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void listen<ResearchUpdate>('research://update', (event) => {
      if (cancelled) return;
      const u = event.payload;
      const incomingId = u.job_id ?? u.jobId;
      if (!incomingId || incomingId !== activeJob.current) return;
      setStage(u.stage);
      setProgress(u.progress);
      setMessage(u.message);
      if (u.stage === 'synthesize' || u.stage === 'failed' || u.stage === 'cancelled') {
        void invoke<ResearchStatus>('research_status', { job_id: incomingId })
          .then((s) => {
            if (cancelled) return;
            // Backend serializes snake_case (key_sentences); normalize for the UI.
            const raw = s as unknown as Record<string, unknown>;
            const results = (Array.isArray(raw.results) ? raw.results : []).map((r) => {
              const rr = r as Record<string, unknown>;
              const keySentences = Array.isArray(rr.keySentences)
                ? (rr.keySentences as string[])
                : Array.isArray(rr.key_sentences)
                  ? (rr.key_sentences as string[])
                  : [];
              return {
                index: typeof rr.index === 'number' ? rr.index : 0,
                title: typeof rr.title === 'string' ? rr.title : '',
                url: typeof rr.url === 'string' ? rr.url : '',
                snippet: typeof rr.snippet === 'string' ? rr.snippet : '',
                keySentences,
              } as CitedResult;
            });
            const norm: ResearchStatus = {
              id: typeof raw.id === 'string' ? raw.id : '',
              query: typeof raw.query === 'string' ? raw.query : '',
              state: typeof raw.state === 'string' ? raw.state : '',
              stage: typeof raw.stage === 'string' ? raw.stage : '',
              progress: typeof raw.progress === 'number' ? raw.progress : 0,
              results,
              synthesis: typeof raw.synthesis === 'string' ? raw.synthesis : '',
              comparisons: Array.isArray(raw.comparisons) ? (raw.comparisons as string[]) : [],
              error: typeof raw.error === 'string' ? raw.error : '',
            };
            setStatus(norm);
            if (norm.state === 'failed') setError(norm.error);
            setBusy(false);
          })
          .catch((e: unknown) => {
            if (cancelled) return;
            setError(errText(e));
            setBusy(false);
          });
      }
    }).then((u) => {
      if (cancelled) u();
      else unlisten = u;
    });
    return () => {
      cancelled = true;
      if (unlisten) unlisten();
    };
  }, []);

  async function start(): Promise<void> {
    if (busy || query.trim().length < 3) return;
    setBusy(true);
    setError('');
    setStatus(null);
    setProgress(0);
    setStage('search');
    setMessage('');
    try {
      const id = await invoke<string>('research_start', { query: query.trim() });
      activeJob.current = id;
      setJobId(id);
      // Guard against a fast failure/completion emitted before activeJob was set.
      const snap = await invoke<Record<string, unknown>>('research_status', { job_id: id }).catch(() => null);
      if (snap && (snap.state === 'done' || snap.state === 'failed' || snap.state === 'cancelled')) {
        if (snap.state === 'failed') setError(String(snap.error ?? 'research failed'));
        setBusy(false);
      }
    } catch (e) {
      setError(e instanceof DesktopCapabilityRequired ? 'Desktop Capability Required' : errText(e));
      setBusy(false);
    }
  }

  async function cancelResearch(): Promise<void> {
    if (!jobId) return;
    try {
      await invoke('research_cancel', { job_id: jobId });
      setMessage('Cancellation requested…');
      setBusy(false);
    } catch (e) {
      setError(errText(e));
    }
  }

  if (!isDesktop()) {
    return (
      <div className="gf-pane mem-panel">
        <div className="gf-pwa-notice">
          Research requires the desktop runtime. <strong>Desktop Capability Required.</strong>
        </div>
      </div>
    );
  }

  return (
    <div className="gf-pane mem-panel">
      <div className="gf-pane-header">
        <span>Research</span>
        <span className="gf-badge">extractive synthesis — not LLM-generated</span>
      </div>

      <div className="mem-search">
        <input
          className="gf-input"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder="research query…"
          onKeyDown={(e) => { if (e.key === 'Enter' && !busy && query.trim().length >= 3) void start(); }}
        />
        <button className="gf-btn primary" disabled={busy || query.trim().length < 3} onClick={() => void start()}>
          Research
        </button>
        {busy && jobId && (
          <button className="gf-btn danger" onClick={() => void cancelResearch()}>
            Cancel
          </button>
        )}
      </div>

      {(busy || stage) && (
        <div className="mem-progress">
          <div className="mem-progress-bar">
            <div className="mem-progress-fill" style={{ width: `${Math.round(progress * 100)}%` }} />
          </div>
          <div className="mem-status">
            {stage && <span className="gf-badge">{stage}</span>} {message}
          </div>
          <div className="mem-stages">
            {STAGES.map((s) => (
              <span key={s} className={`gf-badge${stage === s ? ' ok' : ' idle'}`}>{s}</span>
            ))}
          </div>
        </div>
      )}

      {error && <div className="mem-error">{error}</div>}

      {status && status.state === 'done' && (
        <div className="mem-research-results">
          <section className="mem-synthesis">
            <h4>Synthesis</h4>
            <pre>{status.synthesis}</pre>
          </section>

          {status.comparisons && status.comparisons.length > 0 && (
            <section className="mem-compare">
              <h4>Source comparison</h4>
              <ul>{status.comparisons.map((c, i) => <li key={i}>{c}</li>)}</ul>
            </section>
          )}

          <section className="mem-sources">
            <h4>Sources ({status.results?.length ?? 0})</h4>
            {(status.results ?? []).map((r) => (
              <div key={r.index} className="mem-entry">
                <div className="mem-entry-key">
                  [{r.index}] <a href={r.url} target="_blank" rel="noreferrer">{r.title || r.url}</a>
                </div>
                <div className="mem-entry-body">{r.snippet}</div>
                {(r.keySentences ?? []).map((s, i) => (
                  <div key={i} className="mem-quote">“{s}” <span className="gf-badge idle">[{r.index}]</span></div>
                ))}
              </div>
            ))}
          </section>
        </div>
      )}

      {jobId && <div className="mem-hint">job {jobId}</div>}
    </div>
  );
}
