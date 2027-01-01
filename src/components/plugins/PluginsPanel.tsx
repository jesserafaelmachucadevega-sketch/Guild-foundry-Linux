// SPDX-License-Identifier: Apache-2.0
// Plugins, SKILL.md skills & marketplace sources.
// Progressive disclosure: installed cards + badges up front; install/add-source
// forms stay collapsed until needed.

import React, { useCallback, useEffect, useState } from 'react';
import { invoke, isDesktop } from '../../lib/api';
import './plugins.css';

interface Props {
  onToast: (msg: string) => void;
}

interface PluginMcpServer {
  name: string;
  transport: string;
  url?: string;
  command?: string;
}

interface InstalledPlugin {
  id: string;
  name: string;
  version: string;
  description: string;
  author: string;
  kind: string;
  source: string;
  homepage: string;
  enabled: boolean;
  installed_at: string;
  updated_at: string;
  skills: string[];
  mcp_servers: PluginMcpServer[];
}

interface MarketplaceSource {
  id: string;
  name: string;
  url: string;
}

interface MarketplaceEntry {
  id: string;
  name: string;
  version: string;
  description: string;
  author: string;
  kind: string;
  source: string;
  homepage: string;
  tags: string[];
  source_id: string;
}

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function PluginsPanel({ onToast }: Props): React.ReactElement {
  const [tab, setTab] = useState<'installed' | 'marketplaces'>('installed');
  const [plugins, setPlugins] = useState<InstalledPlugin[]>([]);
  const [sources, setSources] = useState<MarketplaceSource[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState('');

  const [showInstall, setShowInstall] = useState(false);
  const [installSource, setInstallSource] = useState('');
  const [installKind, setInstallKind] = useState('');
  const [installId, setInstallId] = useState('');
  const [showAddSource, setShowAddSource] = useState(false);
  const [sourceName, setSourceName] = useState('');
  const [sourceUrl, setSourceUrl] = useState('');
  const [browseSourceId, setBrowseSourceId] = useState<string | null>(null);
  const [browseQuery, setBrowseQuery] = useState('');
  const [entries, setEntries] = useState<MarketplaceEntry[]>([]);
  const [browsing, setBrowsing] = useState(false);
  const [browseError, setBrowseError] = useState('');

  const refresh = useCallback(async (): Promise<void> => {
    if (!isDesktop()) {
      setLoading(false);
      return;
    }
    try {
      const [reg, srcs] = await Promise.all([
        invoke<InstalledPlugin[]>('plugin_registry_list'),
        invoke<MarketplaceSource[]>('plugin_marketplace_list'),
      ]);
      setPlugins(reg ?? []);
      setSources(srcs ?? []);
    } catch (e) {
      setError(errText(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  if (!isDesktop()) {
    return (
      <div className="plugins-panel">
        <p className="plugins-muted">Desktop Capability Required</p>
      </div>
    );
  }

  const install = async (source: string, kind?: string, id?: string): Promise<void> => {
    if (!source.trim()) {
      onToast('Enter a plugin/skill URL or local path');
      return;
    }
    setBusy('install');
    setError('');
    try {
      const res = await invoke<InstalledPlugin>('plugin_install', {
        source: source.trim(),
        kind: kind || null,
        id: id ? id.trim() : null,
      });
      onToast(`Installed ${res.name} (${res.version})`);
      setShowInstall(false);
      setInstallSource('');
      setInstallId('');
      setInstallKind('');
      await refresh();
    } catch (e) {
      onToast(`Install failed: ${errText(e)}`);
    } finally {
      setBusy(null);
    }
  };

  const action = async (id: string, fn: () => Promise<unknown>, okText: string): Promise<void> => {
    setBusy(id);
    setError('');
    try {
      await fn();
      onToast(okText);
      await refresh();
    } catch (e) {
      onToast(errText(e));
    } finally {
      setBusy(null);
    }
  };

  const addSource = async (): Promise<void> => {
    if (!sourceName.trim() || !sourceUrl.trim()) {
      onToast('Marketplace name and URL/path are required');
      return;
    }
    setBusy('source');
    try {
      await invoke<MarketplaceSource>('plugin_marketplace_add', {
        input: { name: sourceName.trim(), url: sourceUrl.trim() },
      });
      onToast('Marketplace source added');
      setSourceName('');
      setSourceUrl('');
      setShowAddSource(false);
      await refresh();
    } catch (e) {
      onToast(errText(e));
    } finally {
      setBusy(null);
    }
  };

  const browse = async (sourceId: string, query?: string): Promise<void> => {
    setBrowseSourceId(sourceId);
    setBrowsing(true);
    setBrowseError('');
    try {
      const res = await invoke<MarketplaceEntry[]>('plugin_marketplace_browse', {
        source_id: sourceId,
        query: (query ?? browseQuery).trim() || null,
      });
      setEntries(res ?? []);
    } catch (e) {
      setBrowseError(errText(e));
      setEntries([]);
    } finally {
      setBrowsing(false);
    }
  };

  return (
    <div className="plugins-panel">
      <div className="plugins-head">
        <div>
          <h2 className="plugins-title">Plugins &amp; Skills</h2>
          <p className="plugins-muted plugins-small">
            Install SKILL.md skills, declarative plugin bundles, and browse marketplace sources.
            Installed skills appear in the agent&apos;s slash-skill picker; enabled plugins can also
            contribute MCP server presets.
          </p>
        </div>
        <div className="plugins-row">
          <button
            type="button"
            className="gf-btn gf-btn-sm"
            onClick={() => setShowInstall((v) => !v)}
          >
            {showInstall ? 'Close install' : 'Install from URL / file'}
          </button>
          <button type="button" className="gf-btn gf-btn-sm" onClick={() => void refresh()}>
            Refresh
          </button>
        </div>
      </div>

      {showInstall && (
        <div className="plugins-card">
          <strong className="plugins-small">Install a skill or plugin</strong>
          <p className="plugins-muted plugins-small">
            Supports a direct <code>SKILL.md</code> URL/path, a plugin manifest JSON, a plugin
            <code>.zip</code> bundle, or a local directory containing <code>plugin.json</code> /
            <code>SKILL.md</code>.
          </p>
          <label className="plugins-field">
            <span>Source URL or local path</span>
            <input
              className="gf-input plugins-mono"
              placeholder="https://example.com/my-skill/SKILL.md"
              value={installSource}
              onChange={(e) => setInstallSource(e.target.value)}
            />
          </label>
          <div className="plugins-grid-2">
            <label className="plugins-field">
              <span>Type (optional — inferred when blank)</span>
              <select
                className="gf-select"
                value={installKind}
                onChange={(e) => setInstallKind(e.target.value)}
              >
                <option value="">Auto-detect</option>
                <option value="skill">Skill (SKILL.md)</option>
                <option value="plugin">Plugin bundle / manifest</option>
              </select>
            </label>
            <label className="plugins-field">
              <span>Custom id (optional)</span>
              <input
                className="gf-input plugins-mono"
                placeholder="my-plugin"
                value={installId}
                onChange={(e) => setInstallId(e.target.value)}
              />
            </label>
          </div>
          <div className="plugins-row">
            <button
              type="button"
              className="gf-btn primary"
              disabled={busy !== null}
              onClick={() => void install(installSource, installKind, installId)}
            >
              {busy === 'install' ? 'Installing…' : 'Install'}
            </button>
          </div>
        </div>
      )}

      <div className="plugins-tabs" role="tablist" aria-label="Plugins views">
        <button
          type="button"
          role="tab"
          aria-selected={tab === 'installed'}
          className={tab === 'installed' ? 'active' : ''}
          onClick={() => setTab('installed')}
        >
          Installed ({plugins.length})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={tab === 'marketplaces'}
          className={tab === 'marketplaces' ? 'active' : ''}
          onClick={() => setTab('marketplaces')}
        >
          Marketplaces ({sources.length})
        </button>
      </div>

      {error && <p className="plugins-err plugins-small">{error}</p>}
      {loading && <p className="plugins-muted">Loading…</p>}

      {tab === 'installed' && (
        <div className="plugins-list">
          {!loading && plugins.length === 0 && (
            <p className="plugins-muted">
              No plugins or skills installed yet. Use <strong>Install from URL / file</strong>, or
              add a marketplace source under the Marketplaces tab.
            </p>
          )}
          {plugins.map((p) => (
            <div key={p.id} className="plugins-card">
              <div className="plugins-card-head">
                <div className="plugins-row">
                  <span className="plugins-name">{p.name}</span>
                  <span className="plugins-badge">{p.kind === 'skill' ? 'Skill' : 'Plugin'}</span>
                  <span className={`plugins-badge ${p.enabled ? 'ok' : 'off'}`}>
                    {p.enabled ? 'Enabled' : 'Disabled'}
                  </span>
                  {p.version && <span className="plugins-badge">v{p.version}</span>}
                </div>
                <div className="plugins-muted plugins-small plugins-mono">{p.id}</div>
              </div>
              {p.description && <p className="plugins-muted plugins-small">{p.description}</p>}
              <div className="plugins-meta">
                <span>
                  Skills: {p.skills.length > 0 ? p.skills.join(', ') : '—'}
                </span>
                {p.mcp_servers.length > 0 && (
                  <span>MCP presets: {p.mcp_servers.map((m) => m.name || m.url || 'server').join(', ')}</span>
                )}
                {p.author && <span>By {p.author}</span>}
              </div>
              <details className="plugins-details">
                <summary className="plugins-muted plugins-small">Source &amp; timestamps</summary>
                <div className="plugins-muted plugins-small plugins-mono">
                  {p.source || '(local/built-in)'}
                </div>
                <div className="plugins-muted plugins-small">
                  Installed {p.installed_at} · Updated {p.updated_at}
                </div>
              </details>
              <div className="plugins-row">
                <button
                  type="button"
                  className="gf-btn gf-btn-sm"
                  disabled={busy !== null}
                  onClick={() =>
                    void action(
                      p.id,
                      () => invoke(p.enabled ? 'plugin_disable' : 'plugin_enable', { plugin_id: p.id }),
                      p.enabled ? `Disabled ${p.name}` : `Enabled ${p.name}`,
                    )
                  }
                >
                  {p.enabled ? 'Disable' : 'Enable'}
                </button>
                <button
                  type="button"
                  className="gf-btn gf-btn-sm"
                  disabled={busy !== null || !p.source}
                  title={p.source ? 'Re-fetch and reinstall from the recorded source' : 'No source recorded'}
                  onClick={() =>
                    void action(p.id, () => invoke('plugin_update', { plugin_id: p.id }), `Updated ${p.name}`)
                  }
                >
                  {busy === p.id ? 'Working…' : 'Update'}
                </button>
                <button
                  type="button"
                  className="gf-btn gf-btn-sm danger"
                  disabled={busy !== null}
                  onClick={() => {
                    if (!window.confirm(`Uninstall "${p.name}"? Its installed files are removed.`)) return;
                    void action(p.id, () => invoke('plugin_uninstall', { plugin_id: p.id }), `Uninstalled ${p.name}`);
                  }}
                >
                  Remove
                </button>
              </div>
            </div>
          ))}
        </div>
      )}

      {tab === 'marketplaces' && (
        <div className="plugins-list">
          <div className="plugins-row">
            <button
              type="button"
              className="gf-btn gf-btn-sm"
              onClick={() => setShowAddSource((v) => !v)}
            >
              {showAddSource ? 'Close' : '+ Add marketplace source'}
            </button>
          </div>
          {showAddSource && (
            <div className="plugins-card">
              <strong className="plugins-small">Add marketplace source</strong>
              <p className="plugins-muted plugins-small">
                A JSON index URL (or local JSON file / directory) describing plugins and skills.
              </p>
              <div className="plugins-grid-2">
                <label className="plugins-field">
                  <span>Name</span>
                  <input
                    className="gf-input"
                    placeholder="Community plugins"
                    value={sourceName}
                    onChange={(e) => setSourceName(e.target.value)}
                  />
                </label>
                <label className="plugins-field">
                  <span>Index URL or local path</span>
                  <input
                    className="gf-input plugins-mono"
                    placeholder="https://example.com/marketplace.json"
                    value={sourceUrl}
                    onChange={(e) => setSourceUrl(e.target.value)}
                  />
                </label>
              </div>
              <div className="plugins-row">
                <button
                  type="button"
                  className="gf-btn primary"
                  disabled={busy !== null}
                  onClick={() => void addSource()}
                >
                  Add source
                </button>
              </div>
            </div>
          )}

          {!loading && sources.length === 0 && !showAddSource && (
            <p className="plugins-muted">
              No marketplace sources yet. Add one to browse installable plugins and skills.
            </p>
          )}

          {sources.map((s) => (
            <div key={s.id} className="plugins-card">
              <div className="plugins-card-head">
                <div className="plugins-row">
                  <span className="plugins-name">{s.name}</span>
                </div>
                <div className="plugins-muted plugins-small plugins-mono">{s.url}</div>
              </div>
              <div className="plugins-row">
                <button
                  type="button"
                  className="gf-btn gf-btn-sm primary"
                  disabled={browsing}
                  onClick={() => {
                    setBrowseQuery('');
                    void browse(s.id, '');
                  }}
                >
                  {browsing && browseSourceId === s.id ? 'Browsing…' : 'Browse'}
                </button>
                <button
                  type="button"
                  className="gf-btn gf-btn-sm danger"
                  disabled={busy !== null}
                  onClick={() => {
                    if (!window.confirm(`Remove marketplace source "${s.name}"?`)) return;
                    void action(
                      s.id,
                      () => invoke('plugin_marketplace_remove', { source_id: s.id }),
                      `Removed ${s.name}`,
                    );
                  }}
                >
                  Remove source
                </button>
              </div>
            </div>
          ))}

          {browseSourceId && (
            <div className="plugins-list">
              <div className="plugins-row">
                <input
                  className="gf-input"
                  placeholder="Filter results…"
                  value={browseQuery}
                  onChange={(e) => setBrowseQuery(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') void browse(browseSourceId, browseQuery);
                  }}
                />
                <button
                  type="button"
                  className="gf-btn gf-btn-sm"
                  disabled={browsing}
                  onClick={() => void browse(browseSourceId, browseQuery)}
                >
                  Filter
                </button>
              </div>
              {browseError && <p className="plugins-err plugins-small">{browseError}</p>}
              {browsing && <p className="plugins-muted plugins-small">Loading marketplace…</p>}
              {!browsing && !browseError && entries.length === 0 && (
                <p className="plugins-muted plugins-small">No entries found.</p>
              )}
              {entries.map((e) => (
                <div key={`${e.source_id}:${e.id}:${e.version}`} className="plugins-card">
                  <div className="plugins-card-head">
                    <div className="plugins-row">
                      <span className="plugins-name">{e.name || e.id}</span>
                      <span className="plugins-badge">{e.kind === 'skill' ? 'Skill' : 'Plugin'}</span>
                      {e.version && <span className="plugins-badge">v{e.version}</span>}
                    </div>
                    <button
                      type="button"
                      className="gf-btn gf-btn-sm primary"
                      disabled={busy !== null || !e.source}
                      onClick={() => void install(e.source, e.kind, e.id)}
                    >
                      {busy === 'install' ? 'Installing…' : 'Install'}
                    </button>
                  </div>
                  {e.description && <p className="plugins-muted plugins-small">{e.description}</p>}
                  <div className="plugins-meta">
                    {e.author && <span>By {e.author}</span>}
                    {e.tags.length > 0 && <span>Tags: {e.tags.join(', ')}</span>}
                  </div>
                  <div className="plugins-muted plugins-small plugins-mono">{e.source}</div>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
