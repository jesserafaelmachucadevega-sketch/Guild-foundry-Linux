// SPDX-License-Identifier: Apache-2.0
// Phase 21 — Live Interactive Artifacts Preview Pane.
//
// Renders HTML/CSS/JS, SVG, Mermaid flowcharts (100% offline SVG renderer),
// and local dev-server URLs beside the chat without exposing Tauri IPC
// (`sandbox="allow-scripts"` without `allow-same-origin`).

import React, { useEffect, useMemo, useState } from 'react';
import { copyToClipboard } from '../../lib/api';

export interface PreviewArtifact {
  lang: string;
  code: string;
  title?: string;
}

interface Props {
  artifact: PreviewArtifact | null;
  onClose: () => void;
  onToast: (msg: string) => void;
}

/** Lightweight offline SVG renderer for Mermaid flowchart / graph blocks so
 *  diagrams render cleanly with zero external CDN requests. */
function renderOfflineMermaidSvg(src: string): string | null {
  const lines = src
    .split('\n')
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith('%%'));
  if (lines.length === 0) return null;
  const head = lines[0].toLowerCase();
  if (!head.startsWith('graph ') && !head.startsWith('flowchart ')) return null;

  const nodes = new Map<string, string>();
  const edges: Array<{ from: string; to: string; label: string }> = [];
  const parseNode = (raw: string): string => {
    const clean = raw.trim();
    const m = clean.match(/^([A-Za-z0-9_-]+)\s*(?:\[\s*"?([^"\]]+)"?\s*\]|\(\s*"?([^")]+)"?\s*\)|\{\s*"?([^"}]+)"?\s*\})?/);
    if (!m) return clean;
    const id = m[1];
    const label = (m[2] ?? m[3] ?? m[4] ?? id).trim();
    if (!nodes.has(id) || label !== id) nodes.set(id, label);
    return id;
  };

  for (const line of lines.slice(1)) {
    const edgeMatch = line.match(/^(.+?)\s*(?:--+>?|==+>?|\.-+>?)\s*(?:\|([^|]+)\|\s*)?(.+)$/);
    if (edgeMatch) {
      const from = parseNode(edgeMatch[1]);
      const label = (edgeMatch[2] ?? '').trim();
      const to = parseNode(edgeMatch[3]);
      if (from && to) edges.push({ from, to, label });
    }
  }
  if (nodes.size === 0) return null;

  const ids = Array.from(nodes.keys());
  const horizontal = head.includes('lr') || head.includes('rl');
  const boxW = 160;
  const boxH = 44;
  const gap = 56;
  const pad = 28;
  const pos = new Map<string, { x: number; y: number }>();

  ids.forEach((id, i) => {
    if (horizontal) {
      pos.set(id, { x: pad + i * (boxW + gap), y: pad + (i % 2) * 32 });
    } else {
      pos.set(id, { x: pad + (i % 2) * 44, y: pad + i * (boxH + gap) });
    }
  });

  const width = horizontal ? pad * 2 + ids.length * (boxW + gap) : boxW + pad * 2 + 64;
  const height = horizontal ? boxH + pad * 2 + 56 : pad * 2 + ids.length * (boxH + gap);
  const esc = (s: string) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

  const edgeSvg = edges
    .map((e) => {
      const a = pos.get(e.from);
      const b = pos.get(e.to);
      if (!a || !b) return '';
      const x1 = horizontal ? a.x + boxW : a.x + boxW / 2;
      const y1 = horizontal ? a.y + boxH / 2 : a.y + boxH;
      const x2 = horizontal ? b.x : b.x + boxW / 2;
      const y2 = horizontal ? b.y + boxH / 2 : b.y;
      const mx = (x1 + x2) / 2;
      const my = (y1 + y2) / 2;
      return `<line x1="${x1}" y1="${y1}" x2="${x2}" y2="${y2}" stroke="#5b8def" stroke-width="2" marker-end="url(#arrow)" />${
        e.label
          ? `<text x="${mx}" y="${my - 4}" text-anchor="middle" fill="#a8c2f0" font-size="11" font-family="sans-serif">${esc(e.label)}</text>`
          : ''
      }`;
    })
    .join('');

  const nodeSvg = ids
    .map((id) => {
      const p = pos.get(id)!;
      const label = nodes.get(id) ?? id;
      return `<g>
        <rect x="${p.x}" y="${p.y}" width="${boxW}" height="${boxH}" rx="8" fill="#13223d" stroke="#2e7de9" stroke-width="1.5" />
        <text x="${p.x + boxW / 2}" y="${p.y + boxH / 2 + 4}" text-anchor="middle" fill="#f4f7fd" font-size="12" font-family="sans-serif">${esc(label.slice(0, 24))}</text>
      </g>`;
    })
    .join('');

  return `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" style="background:#0a1222;border-radius:8px;max-width:100%">
    <defs><marker id="arrow" markerWidth="10" markerHeight="7" refX="9" refY="3.5" orient="auto"><polygon points="0 0, 10 3.5, 0 7" fill="#5b8def" /></marker></defs>
    ${edgeSvg}
    ${nodeSvg}
  </svg>`;
}

function buildSrcDoc(artifact: PreviewArtifact): string {
  const lang = artifact.lang.toLowerCase();
  if (lang === 'svg') {
    return `<!doctype html><html><body style="margin:0;padding:16px;background:#0a1222;color:#f4f7fd;display:flex;align-items:center;justify-content:center;min-height:100vh;box-sizing:border-box">${artifact.code}</body></html>`;
  }
  if (lang === 'mermaid') {
    const svg = renderOfflineMermaidSvg(artifact.code);
    if (svg) {
      return `<!doctype html><html><body style="margin:0;padding:16px;background:#0a1222;color:#f4f7fd;overflow:auto">${svg}</body></html>`;
    }
    const safe = artifact.code.replace(/&/g, '&amp;').replace(/</g, '&lt;');
    return `<!doctype html><html><body style="margin:0;padding:16px;background:#0a1222;color:#f4f7fd;font-family:monospace;white-space:pre-wrap">${safe}</body></html>`;
  }
  if (artifact.code.toLowerCase().includes('<html') || artifact.code.toLowerCase().includes('<!doctype')) {
    return artifact.code;
  }
  return `<!doctype html><html><head><meta charset="utf-8"><style>body{margin:0;padding:16px;font-family:system-ui,sans-serif;background:#ffffff;color:#111827}</style></head><body>${artifact.code}</body></html>`;
}

export function ArtifactPreviewPane({ artifact, onClose, onToast }: Props): React.ReactElement | null {
  const [tab, setTab] = useState<'preview' | 'source' | 'localhost'>('preview');
  const [localUrl, setLocalUrl] = useState('http://localhost:5173');
  const [activeLocalUrl, setActiveLocalUrl] = useState('');

  useEffect(() => {
    setTab('preview');
  }, [artifact]);

  useEffect(() => {
    if (!artifact) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [artifact, onClose]);

  const srcDoc = useMemo(() => (artifact ? buildSrcDoc(artifact) : ''), [artifact]);

  if (!artifact) return null;

  const downloadHtml = () => {
    const blob = new Blob([tab === 'preview' && artifact.lang.toLowerCase() === 'svg' ? artifact.code : srcDoc], {
      type: artifact.lang.toLowerCase() === 'svg' ? 'image/svg+xml' : 'text/html',
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `artifact.${artifact.lang.toLowerCase() === 'svg' ? 'svg' : 'html'}`;
    a.click();
    window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  };

  const openLocalhost = () => {
    const trimmed = localUrl.trim();
    if (!/^https?:\/\/(localhost|127\.0\.0\.1)(:\d+)?(\/.*)?$/i.test(trimmed)) {
      onToast('Localhost preview only allows http://localhost or http://127.0.0.1 URLs');
      return;
    }
    setActiveLocalUrl(trimmed);
  };

  return (
    <aside
      aria-label="Live artifact preview"
      style={{
        width: '44%',
        minWidth: 320,
        maxWidth: 680,
        borderLeft: '1px solid var(--gf-border)',
        display: 'flex',
        flexDirection: 'column',
        background: 'var(--gf-surface)',
      }}
    >
      <div className="gf-pane-header" style={{ gap: 6, flexWrap: 'wrap' }}>
        <span>{artifact.title || `Artifact (${artifact.lang || 'html'})`}</span>
        <span className="gf-row" style={{ gap: 4 }}>
          <button
            className={`gf-btn gf-btn-sm${tab === 'preview' ? ' primary' : ''}`}
            onClick={() => setTab('preview')}
          >
            Preview
          </button>
          <button
            className={`gf-btn gf-btn-sm${tab === 'source' ? ' primary' : ''}`}
            onClick={() => setTab('source')}
          >
            Source
          </button>
          <button
            className={`gf-btn gf-btn-sm${tab === 'localhost' ? ' primary' : ''}`}
            onClick={() => setTab('localhost')}
            title="Preview a local dev server"
          >
            Localhost
          </button>
          <button
            className="gf-btn gf-btn-sm"
            onClick={() =>
              void copyToClipboard(artifact.code)
                .then(() => onToast('Artifact code copied'))
                .catch(() => onToast('Copy failed'))
            }
          >
            Copy
          </button>
          <button className="gf-btn gf-btn-sm" onClick={downloadHtml}>
            Save
          </button>
          <button className="gf-icon-btn" onClick={onClose} title="Close preview (Esc)">
            ✕
          </button>
        </span>
      </div>

      {tab === 'preview' && (
        <iframe
          title="Sandboxed artifact preview"
          sandbox="allow-scripts"
          srcDoc={srcDoc}
          style={{ flex: 1, width: '100%', border: 'none', background: '#0a1222' }}
        />
      )}

      {tab === 'source' && (
        <pre
          style={{
            flex: 1,
            margin: 0,
            padding: 12,
            overflow: 'auto',
            fontSize: 12,
            fontFamily: 'var(--gf-mono)',
            whiteSpace: 'pre-wrap',
          }}
        >
          {artifact.code}
        </pre>
      )}

      {tab === 'localhost' && (
        <div style={{ flex: 1, display: 'flex', flexDirection: 'column', minHeight: 0 }}>
          <div className="gf-row" style={{ padding: 8, gap: 6, borderBottom: '1px solid var(--gf-border)' }}>
            <input
              className="gf-input gf-grow"
              value={localUrl}
              onChange={(e) => setLocalUrl(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') openLocalhost();
              }}
              placeholder="http://localhost:3000"
            />
            <button className="gf-btn primary gf-btn-sm" onClick={openLocalhost}>
              Load
            </button>
          </div>
          {activeLocalUrl ? (
            <iframe
              title="Localhost dev preview"
              src={activeLocalUrl}
              style={{ flex: 1, width: '100%', border: 'none', background: '#fff' }}
            />
          ) : (
            <p className="gf-muted" style={{ padding: 14, fontSize: 12 }}>
              Enter a local dev server URL (for example <code>http://localhost:3000</code>) and click Load.
            </p>
          )}
        </div>
      )}
    </aside>
  );
}
