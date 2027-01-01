// SPDX-License-Identifier: Apache-2.0
// Phase 21 — Local Document Vault (Offline RAG Knowledge Base).
//
// Add any local folder of PDFs, Obsidian/Markdown notes, LibreOffice/Office
// documents, or CSVs. Extracts and chunks offline (plus GGUF embeddings when
// configured) and lets both the user and agent (`rag.search_docs`) query with
// exact file + chunk citations.

import React, { useCallback, useEffect, useState } from 'react';
import { invoke, isDesktop } from '../../lib/api';
import { pickFolder } from '../../lib/dialog';
import './memory.css';

interface RagCollection {
  id: string;
  name: string;
  folder_path: string;
  file_count: number;
  chunk_count: number;
  updated_at: string;
}

interface RagHit {
  collection_id: string;
  collection_name: string;
  file_path: string;
  file_name: string;
  chunk_index: number;
  citation: string;
  snippet: string;
  score: number;
  semantic: boolean;
}

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function DocumentVault(): React.ReactElement {
  const [collections, setCollections] = useState<RagCollection[]>([]);
  const [folderPath, setFolderPath] = useState('');
  const [label, setLabel] = useState('');
  const [query, setQuery] = useState('');
  const [hits, setHits] = useState<RagHit[]>([]);
  const [status, setStatus] = useState('');
  const [busy, setBusy] = useState(false);

  const refresh = useCallback(async () => {
    if (!isDesktop()) return;
    try {
      const list = await invoke<RagCollection[]>('rag_list_collections');
      setCollections(list ?? []);
    } catch (e) {
      setStatus(`Load failed — ${errText(e)}`);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const addFolder = async () => {
    if (!folderPath.trim()) {
      setStatus('Enter a local folder path first (e.g. /home/you/Documents)');
      return;
    }
    setBusy(true);
    setStatus('Indexing folder (PDFs, Markdown, Office, LibreOffice, text)…');
    try {
      const col = await invoke<RagCollection>('rag_add_folder', {
        folder_path: folderPath.trim(),
        name: label.trim() || null,
      });
      setFolderPath('');
      setLabel('');
      setStatus(`Indexed "${col.name}": ${col.file_count} files, ${col.chunk_count} chunks`);
      await refresh();
    } catch (e) {
      setStatus(`Index failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const reindex = async (col: RagCollection) => {
    setBusy(true);
    setStatus(`Reindexing "${col.name}"…`);
    try {
      const updated = await invoke<RagCollection>('rag_reindex', { collection_id: col.id });
      setStatus(`Reindexed "${updated.name}": ${updated.file_count} files, ${updated.chunk_count} chunks`);
      await refresh();
    } catch (e) {
      setStatus(`Reindex failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const remove = async (col: RagCollection) => {
    if (!window.confirm(`Remove "${col.name}" from the Document Vault? (Your files on disk are never deleted.)`)) return;
    setBusy(true);
    try {
      await invoke('rag_remove_collection', { collection_id: col.id });
      setStatus(`Removed "${col.name}" from vault`);
      await refresh();
    } catch (e) {
      setStatus(`Remove failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const search = async () => {
    if (query.trim().length < 2) return;
    setBusy(true);
    setStatus('');
    try {
      const res = await invoke<RagHit[]>('rag_search', {
        query: query.trim(),
        collection_id: null,
        limit: 12,
      });
      setHits(res ?? []);
      setStatus(`${(res ?? []).length} cited match(es)`);
    } catch (e) {
      setStatus(`Search failed — ${errText(e)}`);
    } finally {
      setBusy(false);
    }
  };

  if (!isDesktop()) {
    return (
      <div className="gf-pane mem-panel">
        <div className="gf-pwa-notice">
          Local Document Vault indexes files on disk. <strong>Desktop Capability Required.</strong>
        </div>
      </div>
    );
  }

  return (
    <div className="gf-pane mem-panel">
      <div className="gf-pane-header">
        <span>Local Document Vault (Offline RAG)</span>
        <span className="gf-badge ok">agent tool: rag.search_docs</span>
      </div>

      <p className="gf-muted" style={{ fontSize: 12, margin: 0 }}>
        Point Guild Foundry at any folder of PDFs, Obsidian/Markdown notes, LibreOffice documents, spreadsheets,
        or manuals. Your assistant automatically searches them offline with exact citations.
      </p>

      <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap' }}>
        <input
          className="gf-input gf-grow"
          value={folderPath}
          onChange={(e) => setFolderPath(e.target.value)}
          placeholder="/home/you/Documents or /home/you/ObsidianVault"
        />
        <button
          className="gf-btn"
          disabled={busy}
          onClick={async () => {
            const dir = await pickFolder('Choose folder to index in Document Vault');
            if (dir) setFolderPath(dir);
          }}
        >
          Browse…
        </button>
        <input
          className="gf-input"
          style={{ width: 160 }}
          value={label}
          onChange={(e) => setLabel(e.target.value)}
          placeholder="Label (optional)"
        />
        <button className="gf-btn primary" disabled={busy || !folderPath.trim()} onClick={() => void addFolder()}>
          {busy ? 'Indexing…' : 'Index folder'}
        </button>
      </div>

      <div className="mem-search">
        <input
          className="gf-input"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !busy && query.trim().length >= 2) void search();
          }}
          placeholder="Search your local documents with citations…"
        />
        <button className="gf-btn" disabled={busy || query.trim().length < 2} onClick={() => void search()}>
          Search vault
        </button>
      </div>

      {status && <div className="mem-status">{status}</div>}

      <div className="mem-list">
        {collections.length === 0 ? (
          <p className="gf-muted" style={{ fontSize: 12 }}>
            No folders indexed yet. Add a folder above to build your offline knowledge base.
          </p>
        ) : (
          collections.map((c) => (
            <div key={c.id} className="mem-entry">
              <div className="gf-row" style={{ justifyContent: 'space-between', flexWrap: 'wrap', gap: 6 }}>
                <div>
                  <strong>{c.name}</strong>{' '}
                  <span className="gf-badge idle">{c.file_count} files · {c.chunk_count} chunks</span>
                  <div className="gf-muted" style={{ fontSize: 11 }}>{c.folder_path}</div>
                </div>
                <div className="gf-row" style={{ gap: 6 }}>
                  <button className="gf-btn gf-btn-sm" disabled={busy} onClick={() => void reindex(c)}>
                    Reindex
                  </button>
                  <button className="gf-btn gf-btn-sm danger" disabled={busy} onClick={() => void remove(c)}>
                    Remove
                  </button>
                </div>
              </div>
            </div>
          ))
        )}
      </div>

      {hits.length > 0 && (
        <div className="mem-list">
          <div className="gf-label">Search results</div>
          {hits.map((h, i) => (
            <div key={`${h.file_path}:${h.chunk_index}:${i}`} className="mem-entry">
              <div className="mem-entry-key">
                {h.citation} · <span className="gf-muted">{h.collection_name}</span>
              </div>
              <div className="mem-entry-body">{h.snippet}</div>
              <div className="mem-entry-meta">
                {h.semantic && <span className="gf-badge ok">semantic</span>}
                <span className="gf-badge idle">score {h.score.toFixed(2)}</span>
                <span className="gf-muted" style={{ fontSize: 11 }}>{h.file_path}</span>
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
