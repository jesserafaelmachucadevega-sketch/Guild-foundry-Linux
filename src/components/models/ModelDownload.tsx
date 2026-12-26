// SPDX-License-Identifier: Apache-2.0
// Phase 18 — Model Download: hardware probe, curated GGUF shortlist, Discover
// search, one-click resumable downloads with progress + cancel, and size checks.

import React, { useCallback, useEffect, useState } from 'react';
import { invoke, isDesktop } from '../../lib/api';
import './models.css';

interface Hardware {
  gpus: Array<{
    index: number;
    name: string;
    free_mb: number;
    total_mb: number;
    used_mb: number;
    util_pct: number;
    vendor: string;
  }>;
  ram_total_mb: number;
  ram_available_mb: number;
  budget_mb: number;
  verdict: string;
}

interface CatalogModel {
  id: string;
  repo: string;
  file: string;
  params_b: number;
  quant: string;
  size_mb: number;
  needs_mb: number;
  context_tokens: number;
  license: string;
  tags: string[];
  note: string;
  url: string;
  fits: boolean;
  headroom_mb: number;
}

interface CatalogResponse {
  hardware: Hardware;
  models: CatalogModel[];
}

interface DiscoveredRepo {
  repo: string;
  downloads: number;
  likes: number;
  gated: boolean;
  page: string;
}

interface DiscoveredFile {
  repo: string;
  file: string;
  size_bytes: number;
  url: string;
}

interface DownloadProgress {
  job_id: string;
  file: string;
  downloaded: number;
  total: number;
  percent: number;
  state: 'downloading' | 'done' | 'cancelled' | 'failed' | string;
  error?: string | null;
  path?: string | null;
}

function fmtGB(bytes: number): string {
  return `${(bytes / 1073741824).toFixed(2)} GB`;
}

function fmtMB(mb: number): string {
  return `${(mb / 1024).toFixed(1)} GB`;
}

export function ModelDownload({ onToast }: { onToast: (t: string) => void }): React.ReactElement {
  const desktop = isDesktop();
  const [hardware, setHardware] = useState<Hardware | null>(null);
  const [models, setModels] = useState<CatalogModel[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState('');
  const [progress, setProgress] = useState<Record<string, DownloadProgress>>({});
  const [jobs, setJobs] = useState<Record<string, string>>({});

  const [query, setQuery] = useState('');
  const [discover, setDiscover] = useState<DiscoveredRepo[] | null>(null);
  const [discoverBusy, setDiscoverBusy] = useState(false);
  const [discoverError, setDiscoverError] = useState('');
  const [filesByRepo, setFilesByRepo] = useState<Record<string, DiscoveredFile[] | 'loading' | 'error'>>({});

  const loadCatalog = useCallback(async () => {
    if (!isDesktop()) {
      setLoading(false);
      return;
    }
    setLoading(true);
    setLoadError('');
    try {
      const res = await invoke<CatalogResponse>('model_catalog');
      setHardware(res?.hardware ?? null);
      setModels(res?.models ?? []);
    } catch (e) {
      setLoadError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void loadCatalog();
  }, [loadCatalog]);

  useEffect(() => {
    if (!desktop) return;
    // Reattach any active in-flight downloads after switching tabs so progress
    // bars and Cancel buttons are never orphaned.
    void invoke<DownloadProgress[]>('model_download_list')
      .then((active) => {
        if (!Array.isArray(active) || active.length === 0) return;
        setProgress((prev) => {
          const next = { ...prev };
          for (const p of active) next[p.job_id] = p;
          return next;
        });
        setJobs((prev) => {
          const next = { ...prev };
          for (const p of active) next[p.file] = p.job_id;
          return next;
        });
      })
      .catch(() => undefined);
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void (async () => {
      try {
        const { listen } = await import('@tauri-apps/api/event');
        const u = await listen<DownloadProgress>('model://download-progress', (e) => {
          const p = e.payload;
          setProgress((prev) => ({ ...prev, [p.job_id]: p }));
          setJobs((prev) => ({ ...prev, [p.file]: p.job_id }));
          if (p.state === 'done') {
            onToast(`Downloaded ${p.file} — open Local Models to load it`);
            void invoke('gguf_scan').catch(() => undefined);
          } else if (p.state === 'failed') {
            onToast(`Download failed: ${p.file}${p.error ? ` — ${p.error}` : ''}`);
          } else if (p.state === 'cancelled') {
            onToast(`Download cancelled: ${p.file}`);
          }
        });
        if (cancelled) u();
        else unlisten = u;
      } catch {
        /* browser preview */
      }
    })();
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [desktop, onToast]);

  const startDownload = useCallback(
    async (key: string, url: string, fileName: string, expectedBytes?: number) => {
      try {
        const jobId = await invoke<string>('model_download_start', {
          url,
          file_name: fileName,
          expected_bytes: expectedBytes && expectedBytes > 0 ? Math.round(expectedBytes) : null,
        });
        setJobs((prev) => ({ ...prev, [key]: jobId, [fileName]: jobId }));
        setProgress((prev) => ({
          ...prev,
          [jobId]: {
            job_id: jobId,
            file: fileName,
            downloaded: 0,
            total: expectedBytes ?? 0,
            percent: 0,
            state: 'downloading',
            error: null,
            path: null,
          },
        }));
      } catch (e) {
        onToast(e instanceof Error ? e.message : String(e));
      }
    },
    [onToast],
  );

  const cancelDownload = useCallback(
    async (jobId: string) => {
      try {
        await invoke('model_download_cancel', { job_id: jobId });
      } catch (e) {
        onToast(e instanceof Error ? e.message : String(e));
      }
    },
    [onToast],
  );

  const runDiscover = async () => {
    setDiscoverBusy(true);
    setDiscoverError('');
    try {
      const q = query.trim();
      const rows = await invoke<DiscoveredRepo[]>('model_discover', { query: q ? q : null });
      setDiscover(rows ?? []);
    } catch (e) {
      setDiscoverError(e instanceof Error ? e.message : String(e));
      setDiscover([]);
    } finally {
      setDiscoverBusy(false);
    }
  };

  const loadRepoFiles = async (repo: string) => {
    setFilesByRepo((prev) => ({ ...prev, [repo]: 'loading' }));
    try {
      const files = await invoke<DiscoveredFile[]>('model_discover_files', { repo });
      setFilesByRepo((prev) => ({ ...prev, [repo]: files ?? [] }));
    } catch (e) {
      setFilesByRepo((prev) => ({ ...prev, [repo]: 'error' }));
      onToast(e instanceof Error ? e.message : String(e));
    }
  };

  const discardPartial = async (fileName: string, jid: string) => {
    try {
      await invoke('model_download_delete', { path_or_file: `${fileName}.part` });
      setJobs((prev) => {
        const next = { ...prev };
        for (const [k, v] of Object.entries(next)) {
          if (v === jid) delete next[k];
        }
        return next;
      });
      setProgress((prev) => {
        const next = { ...prev };
        delete next[jid];
        return next;
      });
      onToast(`Discarded partial file for ${fileName}`);
    } catch (e) {
      onToast(e instanceof Error ? e.message : String(e));
    }
  };

  const renderDownloadState = (key: string, fileName: string, retry: () => void) => {
    const jid = jobs[key] ?? jobs[fileName];
    const p = jid ? progress[jid] : undefined;
    if (!p) return null;
    return (
      <div style={{ minWidth: 220, flex: 1 }}>
        {p.state === 'downloading' && (
          <>
            <div className="gf-row" style={{ justifyContent: 'space-between', fontSize: 11 }}>
              <span>
                {fmtGB(p.downloaded)}
                {p.total > 0 ? ` / ${fmtGB(p.total)}` : ''}
              </span>
              <span>{p.total > 0 ? `${p.percent.toFixed(1)}%` : 'downloading…'}</span>
            </div>
            <div
              style={{
                height: 6,
                background: 'var(--gf-border)',
                borderRadius: 3,
                overflow: 'hidden',
                marginTop: 4,
              }}
            >
              <div
                style={{
                  width: `${Math.max(2, Math.min(100, p.percent))}%`,
                  height: '100%',
                  background: 'var(--gf-gold)',
                }}
              />
            </div>
            <button
              className="gf-btn gf-btn-sm"
              style={{ marginTop: 6 }}
              onClick={() => void cancelDownload(p.job_id)}
            >
              Cancel
            </button>
          </>
        )}
        {p.state === 'done' && (
          <div className="gf-muted" style={{ fontSize: 11, wordBreak: 'break-all' }}>
            Saved: {p.path ?? p.file}
          </div>
        )}
        {p.state === 'cancelled' && (
          <div className="gf-row" style={{ gap: 6, fontSize: 11, flexWrap: 'wrap' }}>
            <span className="gf-muted">Cancelled — partial file kept for resume.</span>
            <button className="gf-btn gf-btn-sm" onClick={retry}>
              Resume
            </button>
            <button className="gf-btn gf-btn-sm" onClick={() => void discardPartial(fileName, p.job_id)}>
              Discard partial
            </button>
          </div>
        )}
        {p.state === 'failed' && (
          <div className="gf-row" style={{ gap: 6, fontSize: 11, flexWrap: 'wrap' }}>
            <span style={{ color: 'var(--gf-danger)' }}>{p.error ?? 'download failed'}</span>
            <button className="gf-btn gf-btn-sm" onClick={retry}>
              Retry
            </button>
            <button className="gf-btn gf-btn-sm" onClick={() => void discardPartial(fileName, p.job_id)}>
              Discard partial
            </button>
          </div>
        )}
      </div>
    );
  };

  if (!desktop) {
    return (
      <div className="gf-models">
        <div className="gf-pwa-notice">
          Model Download needs the desktop app — downloads write into the local model folder.{' '}
          <strong>Desktop Capability Required.</strong>
        </div>
      </div>
    );
  }

  return (
    <div className="gf-models" style={{ overflowY: 'auto' }}>
      <div className="gf-models-head">
        <h2>Model Download</h2>
        <button className="gf-btn gf-btn-sm" onClick={() => void loadCatalog()} disabled={loading}>
          {loading ? '…' : 'Refresh'}
        </button>
      </div>

      {hardware && (
        <div className="gf-pane" style={{ padding: 10, marginBottom: 12 }}>
          <p style={{ margin: 0 }}>
            <strong>{hardware.verdict}</strong>
          </p>
          <p className="gf-muted" style={{ fontSize: 12, margin: '6px 0 0' }}>
            RAM: {fmtMB(hardware.ram_available_mb)} available of {fmtMB(hardware.ram_total_mb)} · model budget{' '}
            {fmtMB(hardware.budget_mb)}
          </p>
          {hardware.gpus.length > 0 && (
            <div className="gf-muted" style={{ fontSize: 12, marginTop: 4 }}>
              {hardware.gpus.map((g) => (
                <div key={`${g.vendor}-${g.index}`}>
                  {g.name}: {fmtMB(g.free_mb)} free of {fmtMB(g.total_mb)} {g.vendor.toUpperCase()}
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      {loadError && <div className="gf-offline-note">{loadError}</div>}

      <div className="gf-label">Recommended GGUF models</div>
      {loading && models.length === 0 && <p className="gf-muted">Reading hardware and catalog…</p>}
      {models.map((m) => {
        const key = `curated:${m.id}`;
        // Curated sizes are MB-rounded in the catalog; rely on Content-Length
        // verification instead of a guessed exact byte count.
        const retry = () => {
          if (!m.fits && !window.confirm(`${m.id} may not fit on this machine (${m.note}). Download anyway?`)) {
            return;
          }
          void startDownload(key, m.url, m.file);
        };
        return (
          <div key={m.id} className="gf-model-row" style={{ alignItems: 'flex-start', gap: 10 }}>
            <div className="gf-model-main" style={{ flex: 1 }}>
              <span className="gf-model-name">
                {m.id}{' '}
                <span className="gf-badge" style={{ marginLeft: 4 }}>
                  {m.fits ? 'fits' : 'too large'}
                </span>
              </span>
              <span className="gf-model-sub">
                {m.params_b}B · {m.quant} · {fmtMB(m.size_mb)} · {Math.round(m.context_tokens / 1024)}k ctx ·{' '}
                {m.license}
              </span>
              <span className="gf-muted" style={{ fontSize: 12 }}>
                {m.note}
              </span>
              <span className="gf-muted" style={{ fontSize: 11, wordBreak: 'break-all' }}>
                {m.repo} / {m.file}
              </span>
            </div>
            {renderDownloadState(key, m.file, retry) ?? (
              <button className="gf-btn primary gf-btn-sm" onClick={retry}>
                {m.fits ? 'Download' : 'Download anyway'}
              </button>
            )}
          </div>
        );
      })}

      <hr className="gf-divider" />
      <div className="gf-label">Discover trending GGUF models on Hugging Face</div>
      <div className="gf-row" style={{ gap: 6, marginBottom: 8 }}>
        <input
          className="gf-input gf-grow"
          value={query}
          placeholder="Search (optional) — e.g. qwen3, coder, gguf"
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void runDiscover();
          }}
        />
        <button className="gf-btn" onClick={() => void runDiscover()} disabled={discoverBusy}>
          {discoverBusy ? 'Searching…' : 'Search Hugging Face'}
        </button>
      </div>
      {discoverError && <div className="gf-offline-note">{discoverError}</div>}
      {discover && discover.length === 0 && <p className="gf-muted">No models found.</p>}
      {(discover ?? []).map((r) => {
        const files = filesByRepo[r.repo];
        return (
          <div key={r.repo} className="gf-pane" style={{ padding: 8, marginBottom: 6 }}>
            <div className="gf-row" style={{ gap: 8, flexWrap: 'wrap' }}>
              <strong style={{ fontFamily: 'var(--gf-mono)', fontSize: 12 }}>{r.repo}</strong>
              {r.gated && <span className="gf-badge high">gated</span>}
              <span className="gf-muted" style={{ fontSize: 11 }}>
                ↓ {r.downloads.toLocaleString()} · ♥ {r.likes.toLocaleString()}
              </span>
              <span style={{ flex: 1 }} />
              <button className="gf-btn gf-btn-sm" onClick={() => void loadRepoFiles(r.repo)}>
                {files === 'loading' ? 'Loading…' : 'Show GGUF files'}
              </button>
              <button className="gf-btn gf-btn-sm" onClick={() => window.open(r.page, '_blank', 'noopener,noreferrer')}>
                Open on Hugging Face
              </button>
            </div>
            {files === 'error' && <p className="gf-muted">Could not list files for this repo.</p>}
            {Array.isArray(files) && files.length === 0 && (
              <p className="gf-muted" style={{ fontSize: 12 }}>No .gguf files found in this repo.</p>
            )}
            {Array.isArray(files) &&
              files.map((f) => {
                const key = `discover:${r.repo}/${f.file}`;
                const retry = () => void startDownload(key, f.url, f.file, f.size_bytes || undefined);
                return (
                  <div key={f.file} className="gf-row" style={{ gap: 8, marginTop: 6, flexWrap: 'wrap' }}>
                    <span style={{ fontFamily: 'var(--gf-mono)', fontSize: 11, wordBreak: 'break-all' }}>
                      {f.file}
                    </span>
                    <span className="gf-muted" style={{ fontSize: 11 }}>
                      {f.size_bytes > 0 ? fmtGB(f.size_bytes) : 'size unknown'}
                    </span>
                    {renderDownloadState(key, f.file, retry) ?? (
                      <button className="gf-btn gf-btn-sm" onClick={retry}>
                        Download
                      </button>
                    )}
                  </div>
                );
              })}
          </div>
        );
      })}

      <p className="gf-muted" style={{ fontSize: 11, marginTop: 8 }}>
        Downloads go to the app's GGUF model folder and resume from the partial `.part` file after a cancel or
        failure. Size is verified before a model is made available.
      </p>
    </div>
  );
}
