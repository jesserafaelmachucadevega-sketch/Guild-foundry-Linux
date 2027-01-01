// SPDX-License-Identifier: Apache-2.0
// Phase 7 — MCP server management panel: server list, add/edit form,
// test, OAuth authenticate/revoke, per-server tool browser with manual
// tool calls, and per-server permission boundaries. Tabs into PermissionCenter.

import React, { useCallback, useEffect, useState } from 'react';
import { invoke, isDesktop, DesktopCapabilityRequired, copyToClipboard } from '../../lib/api';
import { PermissionCenter } from './PermissionCenter';
import type {
  ComposioSetup,
  McpAuthType,
  McpCallResult,
  McpConfigInfo,
  McpServerInput,
  McpServerView,
  McpTestResult,
  McpToolInfo,
  McpTransport,
  OAuthCallbackResult,
} from './types';
import './mcp.css';

interface Props {
  onToast: (msg: string) => void;
}

function errText(e: unknown): string {
  if (e instanceof DesktopCapabilityRequired) return 'Desktop Capability Required';
  return e instanceof Error ? e.message : String(e);
}

function csvToList(s: string): string[] {
  return s.split(',').map((x) => x.trim()).filter((x) => x.length > 0);
}

/** MCP `resources/list` / `prompts/list` return JSON-RPC result objects, not
 * plain arrays. Normalize both shapes for display. */
function unwrapList(res: unknown, key: 'resources' | 'prompts'): unknown[] {
  if (Array.isArray(res)) return res;
  if (res && typeof res === 'object') {
    const o = res as Record<string, unknown>;
    if (Array.isArray(o[key])) return o[key] as unknown[];
    if (Array.isArray(o.items)) return o.items as unknown[];
  }
  return [];
}

function pairsToMap(s: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of s.split('\n')) {
    const i = line.indexOf('=');
    if (i > 0) out[line.slice(0, i).trim()] = line.slice(i + 1).trim();
  }
  return out;
}

interface RegistryServerCard {
  name: string;
  description: string;
  version: string;
  transport: string;
  url: string;
  command: string;
  args: string[];
  repository: string;
}

const COMPOSIO_URL = 'https://connect.composio.dev/mcp';

const REMOTE_PRESETS: Array<{ name: string; url: string; auth: McpAuthType }> = [
  { name: 'GitHub (Official)', url: 'https://api.githubcopilot.com/mcp/', auth: 'bearer' },
  { name: 'Context7 Docs (Official)', url: 'https://mcp.context7.com/mcp', auth: 'none' },
  { name: 'Linear (Official)', url: 'https://mcp.linear.app/mcp', auth: 'oauth' },
  { name: 'Notion (Official)', url: 'https://mcp.notion.com/mcp', auth: 'oauth' },
  { name: 'Stripe (Official)', url: 'https://mcp.stripe.com', auth: 'oauth' },
  { name: 'Sentry (Official)', url: 'https://mcp.sentry.dev/mcp', auth: 'oauth' },
  { name: 'Cloudflare (Official)', url: 'https://mcp.cloudflare.com/mcp', auth: 'oauth' },
  { name: 'Supabase (Official)', url: 'https://mcp.supabase.com/mcp', auth: 'oauth' },
];

const STDIO_PRESETS = [
  { name: 'Playwright Browser (Official)', command: 'npx', args: ['-y', '@playwright/mcp@latest'] },
  { name: 'Context7 Docs (stdio)', command: 'npx', args: ['-y', '@upstash/context7-mcp@latest'] },
  { name: 'DBHub SQL (Postgres/MySQL/SQLite)', command: 'npx', args: ['-y', '@bytebase/dbhub', '--dsn', 'sqlite:///path/to/db.sqlite'] },
  { name: 'Sequential Thinking (Official)', command: 'npx', args: ['-y', '@modelcontextprotocol/server-sequential-thinking'] },
  { name: 'Knowledge Graph Memory (Official)', command: 'npx', args: ['-y', '@modelcontextprotocol/server-memory'] },
  { name: 'Brave Web Search', command: 'npx', args: ['-y', '@brave/brave-search-mcp-server'] },
  { name: 'Tavily Deep Search', command: 'npx', args: ['-y', 'tavily-mcp@latest'] },
  { name: 'Firecrawl Web Scraper', command: 'npx', args: ['-y', 'firecrawl-mcp'] },
  { name: 'Filesystem (pick folder!)', command: 'npx', args: ['-y', '@modelcontextprotocol/server-filesystem', '/path/to/your/project'] },
];

type FormDraft = McpServerInput & {
  bearer_token: string;
  argsText: string;
  envText: string;
  headersText: string;
  allowedText: string;
  deniedText: string;
};

const EMPTY_FORM: FormDraft = {
  name: '',
  transport: 'streamable_http',
  url: '',
  auth_type: 'none',
  oauth_client_id: '',
  oauth_authorization_url: '',
  oauth_token_url: '',
  oauth_scopes: '',
  oauth_redirect_uri: '',
  allowed_tools: [],
  denied_tools: [],
  bearer_present: false,
  bearer_token: '',
  command: '',
  args: [],
  env: {},
  headers: {},
  argsText: '',
  envText: '',
  headersText: '',
  allowedText: '',
  deniedText: '',
};

function viewToForm(v: McpServerView): FormDraft {
  return {
    ...EMPTY_FORM,
    name: v.name,
    transport: (v.transport === 'sse' ? 'sse' : v.transport === 'stdio' ? 'stdio' : 'streamable_http') as McpTransport,
    url: v.url,
    auth_type: (['none', 'bearer', 'oauth'].includes(v.auth_type) ? v.auth_type : 'none') as McpAuthType,
    allowed_tools: v.allowed_tools,
    denied_tools: v.denied_tools,
    bearer_present: v.bearer_present,
    command: v.command ?? '',
    args: v.args ?? [],
    env: v.env ?? {},
    headers: v.headers ?? {},
    argsText: (v.args ?? []).join('\n'),
    envText: Object.entries(v.env ?? {}).map(([k, val]) => `${k}=${val}`).join('\n'),
    headersText: Object.entries(v.headers ?? {}).map(([k, val]) => `${k}=${val}`).join('\n'),
    allowedText: (v.allowed_tools ?? []).join(', '),
    deniedText: (v.denied_tools ?? []).join(', '),
  };
}

export function McpPanel({ onToast }: Props): React.ReactElement {
  const [tab, setTab] = useState<'servers' | 'registry' | 'permissions'>('servers');
  const [registryQuery, setRegistryQuery] = useState('');
  const [registryItems, setRegistryItems] = useState<RegistryServerCard[]>([]);
  const [registryLoading, setRegistryLoading] = useState(false);
  const [registryError, setRegistryError] = useState('');
  const [servers, setServers] = useState<McpServerView[]>([]);
  const [loading, setLoading] = useState(true);
  const [formOpen, setFormOpen] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [form, setForm] = useState<FormDraft>(EMPTY_FORM);
  const [testResults, setTestResults] = useState<Record<string, McpTestResult>>({});
  const [testing, setTesting] = useState<Record<string, boolean>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [tools, setTools] = useState<Record<string, McpToolInfo[]>>({});
  const [resources, setResources] = useState<Record<string, unknown[]>>({});
  const [prompts, setPrompts] = useState<Record<string, unknown[]>>({});
  const [connecting, setConnecting] = useState<Record<string, boolean>>({});
  const [callArgs, setCallArgs] = useState<Record<string, string>>({});
  const [calling, setCalling] = useState<Record<string, boolean>>({});
  const [callResults, setCallResults] = useState<Record<string, McpCallResult>>({});
  const [oauth, setOauth] = useState<{
    serverId: string;
    authUrl: string;
    state: string;
    code: string;
    waiting?: boolean;
    waitError?: string;
  } | null>(null);
  const [configInfo, setConfigInfo] = useState<McpConfigInfo | null>(null);
  const [composioBusy, setComposioBusy] = useState(false);

  const refresh = useCallback(async (): Promise<void> => {
    if (!isDesktop()) {
      setLoading(false);
      return;
    }
    try {
      const list = await invoke<McpServerView[]>('mcp_server_list');
      setServers(list ?? []);
      void invoke<McpConfigInfo>('mcp_config_info')
        .then(setConfigInfo)
        .catch(() => undefined);
    } catch (e) {
      onToast(errText(e));
    } finally {
      setLoading(false);
    }
  }, [onToast]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    if (!formOpen && !oauth) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        if (oauth) {
          void invoke('mcp_oauth_cancel', { state: oauth.state }).catch(() => undefined);
          setOauth(null);
        } else {
          setFormOpen(false);
        }
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [formOpen, oauth]);

  const searchRegistry = useCallback(
    async (q?: string): Promise<void> => {
      setRegistryLoading(true);
      setRegistryError('');
      try {
        const res = await invoke<RegistryServerCard[]>('mcp_registry_search', {
          query: (q ?? registryQuery).trim() || null,
          limit: 30,
        });
        setRegistryItems(res ?? []);
      } catch (e) {
        setRegistryError(errText(e));
      } finally {
        setRegistryLoading(false);
      }
    },
    [registryQuery],
  );

  const disconnectServer = async (v: McpServerView): Promise<void> => {
    try {
      await invoke('mcp_disconnect', { server_id: v.id });
      onToast(`Disconnected ${v.name}`);
    } catch (e) {
      onToast(errText(e));
    }
  };

  const refreshTools = async (v: McpServerView): Promise<void> => {
    try {
      const list = await invoke<McpToolInfo[]>('mcp_list_tools', { server_id: v.id });
      setTools((t) => ({ ...t, [v.id]: list ?? [] }));
      onToast(`Refreshed ${list?.length ?? 0} tool(s) from ${v.name}`);
    } catch (e) {
      onToast(errText(e));
    }
  };

  if (!isDesktop()) {
    return (
      <div className="mcp-panel">
        <p className="mcp-muted">Desktop Capability Required</p>
      </div>
    );
  }

  const set = <K extends keyof typeof EMPTY_FORM>(k: K, v: (typeof EMPTY_FORM)[K]): void =>
    setForm((f) => ({ ...f, [k]: v }));

  const openAdd = (): void => {
    setEditingId(null);
    setForm(EMPTY_FORM);
    setFormOpen(true);
  };

  const openEdit = (v: McpServerView): void => {
    setEditingId(v.id);
    setForm(viewToForm(v));
    setFormOpen(true);
  };

  const saveServer = async (): Promise<void> => {
    const parsedArgs = form.argsText
      .split('\n')
      .map((x) => x.trim())
      .filter((x) => x.length > 0);
    const input: McpServerInput = {
      name: form.name.trim(),
      transport: form.transport,
      url: form.url.trim(),
      auth_type: form.auth_type,
      oauth_client_id: form.oauth_client_id || '',
      oauth_authorization_url: form.oauth_authorization_url || '',
      oauth_token_url: form.oauth_token_url || '',
      oauth_scopes: form.oauth_scopes || '',
      oauth_redirect_uri: form.oauth_redirect_uri || '',
      command: form.command || '',
      args: parsedArgs,
      env: pairsToMap(form.envText),
      headers: pairsToMap(form.headersText),
      allowed_tools: csvToList(form.allowedText),
      denied_tools: csvToList(form.deniedText),
      bearer_present: (form.bearer_token?.length ?? 0) > 0 || form.bearer_present === true,
    };
    try {
      let id = editingId;
      if (id) {
        await invoke('mcp_server_update', { server_id: id, input });
      } else {
        id = await invoke<string>('mcp_server_add', { input });
      }
      // Bearer <redacted> go to the keyring only — never the database. Phase 2's
      // secret_set is the primary writer; the Rust side reads the same keyring entry.
      if (form.bearer_token && form.bearer_token.length > 0 && id) {
        try {
          await invoke('secret_set', { key: `gfa-mcp-bearer:${id}`, value: form.bearer_token });
        } catch (e) {
          onToast(`Server saved, but the token could not be stored: ${errText(e)}`);
        }
      }
      setFormOpen(false);
      onToast(editingId ? 'Server updated' : 'Server added');
      await refresh();
    } catch (e) {
      onToast(errText(e));
    }
  };

  const removeServer = async (id: string, name: string): Promise<void> => {
    if (!window.confirm(`Remove MCP server "${name}"? Its stored credentials are deleted too.`)) return;
    try {
      await invoke('mcp_server_remove', { server_id: id });
      onToast('Server removed');
      await refresh();
    } catch (e) {
      onToast(errText(e));
    }
  };

  const toggleEnabled = async (v: McpServerView): Promise<void> => {
    try {
      await invoke(v.enabled ? 'mcp_server_disable' : 'mcp_server_enable', { server_id: v.id });
      await refresh();
    } catch (e) {
      onToast(errText(e));
    }
  };

  const testServer = async (id: string): Promise<void> => {
    setTesting((t) => ({ ...t, [id]: true }));
    try {
      const res = await invoke<McpTestResult>('mcp_server_test', { server_id: id });
      setTestResults((r) => ({ ...r, [id]: res }));
    } catch (e) {
      onToast(errText(e));
    } finally {
      setTesting((t) => ({ ...t, [id]: false }));
    }
  };

  const toggleTools = async (v: McpServerView): Promise<void> => {
    const open = !expanded[v.id];
    setExpanded((e) => ({ ...e, [v.id]: open }));
    if (open && !tools[v.id]) {
      try {
        const list = await invoke<McpToolInfo[]>('mcp_list_tools', { server_id: v.id });
        setTools((t) => ({ ...t, [v.id]: list ?? [] }));
      } catch (e) {
        onToast(errText(e));
      }
      // Best-effort: resources + prompts share the expanded view.
      try {
        const rs = await invoke<unknown>('mcp_list_resources', { server_id: v.id });
        setResources((r) => ({ ...r, [v.id]: unwrapList(rs, 'resources') }));
      } catch {
        /* servers without resources just show tools */
      }
      try {
        const ps = await invoke<unknown>('mcp_list_prompts', { server_id: v.id });
        setPrompts((p) => ({ ...p, [v.id]: unwrapList(ps, 'prompts') }));
      } catch {
        /* servers without prompts just show tools */
      }
    }
  };

  const connectServer = async (v: McpServerView): Promise<void> => {
    setConnecting((c) => ({ ...c, [v.id]: true }));
    try {
      await invoke('mcp_connect', { server_id: v.id });
      onToast(`Connected to ${v.name}`);
      await refresh();
    } catch (e) {
      onToast(errText(e));
    } finally {
      setConnecting((c) => ({ ...c, [v.id]: false }));
    }
  };

  const callTool = async (serverId: string, toolName: string): Promise<void> => {
    const key = `${serverId}:${toolName}`;
    const argsJson = callArgs[key] ?? '{}';
    setCalling((c) => ({ ...c, [key]: true }));
    try {
      const res = await invoke<McpCallResult>('mcp_call_tool', {
        server_id: serverId,
        tool_name: toolName,
        args_json: argsJson,
      });
      setCallResults((r) => ({ ...r, [key]: res }));
      if (res.approval_required) onToast('Tool call needs approval (permission policy: ask every time)');
    } catch (e) {
      onToast(errText(e));
    } finally {
      setCalling((c) => ({ ...c, [key]: false }));
    }
  };

  const openAuthUrl = async (url: string): Promise<void> => {
    try {
      await invoke('open_external_url', { url });
    } catch (e) {
      onToast(`Browser launch failed (${errText(e)}). Copy the URL below and open it manually.`);
    }
  };

  const waitForBrowserAuth = async (state: string, label: string): Promise<void> => {
    try {
      const res = await invoke<OAuthCallbackResult>('mcp_oauth_wait', {
        state,
        timeout_ms: 300000,
      });
      setOauth((o) => (o && o.state === state ? null : o));
      if (res.ok) onToast(`${label}: authenticated`);
      await refresh();
    } catch (e) {
      setOauth((o) =>
        o && o.state === state
          ? { ...o, waiting: false, waitError: errText(e) }
          : o,
      );
    }
  };

  const beginOAuth = async (serverId: string, label: string): Promise<void> => {
    const res = await invoke<{ auth_url: string; state: string }>('mcp_oauth_start', {
      server_id: serverId,
    });
    setOauth({
      serverId,
      authUrl: res.auth_url,
      state: res.state,
      code: '',
      waiting: true,
    });
    await openAuthUrl(res.auth_url);
    void waitForBrowserAuth(res.state, label);
  };

  const startOAuth = async (v: McpServerView): Promise<void> => {
    try {
      await beginOAuth(v.id, v.name);
    } catch (e) {
      onToast(errText(e));
    }
  };

  const cancelOAuth = (): void => {
    if (oauth?.state) {
      void invoke('mcp_oauth_cancel', { state: oauth.state }).catch(() => undefined);
    }
    setOauth(null);
  };

  const completeOAuth = async (): Promise<void> => {
    if (!oauth || !oauth.code.trim()) {
      onToast('Paste the authorization code first');
      return;
    }
    const state = oauth.state;
    try {
      await invoke('mcp_oauth_callback', { state, code: oauth.code.trim() });
      void invoke('mcp_oauth_cancel', { state }).catch(() => undefined);
      setOauth(null);
      onToast('Authenticated');
      await refresh();
    } catch (e) {
      onToast(errText(e));
    }
  };

  const connectComposio = async (): Promise<void> => {
    setComposioBusy(true);
    try {
      const setup = await invoke<ComposioSetup>('mcp_composio_setup');
      await refresh();
      if (setup.already_connected) {
        onToast(setup.message);
        return;
      }
      if (setup.auth_url && setup.state) {
        setOauth({
          serverId: setup.server_id,
          authUrl: setup.auth_url,
          state: setup.state,
          code: '',
          waiting: true,
        });
        await openAuthUrl(setup.auth_url);
        void waitForBrowserAuth(setup.state, setup.name);
      } else {
        onToast(setup.message);
      }
    } catch (e) {
      onToast(errText(e));
      await refresh();
    } finally {
      setComposioBusy(false);
    }
  };

  const revokeOAuth = async (v: McpServerView): Promise<void> => {
    if (!window.confirm(`Revoke OAuth access for "${v.name}"?`)) return;
    try {
      const res = await invoke<{ ok: boolean; detail: string }>('mcp_oauth_revoke', {
        server_id: v.id,
      });
      onToast(res.detail || 'Access revoked');
      await refresh();
    } catch (e) {
      onToast(errText(e));
    }
  };

  const authBadge = (v: McpServerView): React.ReactElement => {
    if (v.auth_type === 'oauth') {
      return v.oauth_connected ? (
        <span className="mcp-badge mcp-ok">OAuth connected</span>
      ) : (
        <span className="mcp-badge">OAuth not connected</span>
      );
    }
    if (v.auth_type === 'bearer') {
      return v.bearer_present ? (
        <span className="mcp-badge mcp-ok">Token stored</span>
      ) : (
        <span className="mcp-badge mcp-warn">No token</span>
      );
    }
    return <span className="mcp-badge">No auth</span>;
  };

  const composioServer = servers.find(
    (s) => s.id === 'composio-connect' || s.url === COMPOSIO_URL,
  );

  return (
    <div className="mcp-panel">
      <div className="mcp-tabs">
        <button
          type="button"
          className={tab === 'servers' ? 'mcp-tab active' : 'mcp-tab'}
          onClick={() => setTab('servers')}
        >
          Servers
        </button>
        <button
          type="button"
          className={tab === 'registry' ? 'mcp-tab active' : 'mcp-tab'}
          onClick={() => {
            setTab('registry');
            if (registryItems.length === 0 && !registryLoading) void searchRegistry();
          }}
        >
          Official Registry
        </button>
        <button
          type="button"
          className={tab === 'permissions' ? 'mcp-tab active' : 'mcp-tab'}
          onClick={() => setTab('permissions')}
        >
          Permission Center
        </button>
      </div>

      {tab === 'permissions' ? (
        <PermissionCenter onToast={onToast} />
      ) : tab === 'registry' ? (
        <div>
          <div className="mcp-header-row">
            <h2 className="mcp-title">Official MCP Registry</h2>
            <div className="gf-row" style={{ gap: 6 }}>
              <input
                className="gf-input"
                placeholder="Search registry.modelcontextprotocol.io…"
                value={registryQuery}
                onChange={(e) => setRegistryQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') void searchRegistry();
                }}
              />
              <button
                type="button"
                className="gf-btn primary"
                disabled={registryLoading}
                onClick={() => void searchRegistry()}
              >
                {registryLoading ? 'Searching…' : 'Search'}
              </button>
            </div>
          </div>
          <p className="mcp-muted mcp-small">
            Live catalog from <code>registry.modelcontextprotocol.io</code>. Click <strong>Configure &amp; Add</strong> to pre-fill the server form and review permissions before connecting.
          </p>
          {registryError && <p className="mcp-err-text">{registryError}</p>}
          {!registryLoading && registryItems.length === 0 && !registryError && (
            <p className="mcp-muted">No matching MCP servers found.</p>
          )}
          {registryItems.map((item) => (
            <div key={`${item.name}-${item.version}`} className="mcp-server-card">
              <div className="mcp-server-head">
                <div>
                  <span className="mcp-server-name">{item.name}</span>{' '}
                  {item.version && <span className="mcp-badge">v{item.version}</span>}{' '}
                  <span className="mcp-badge">{item.transport === 'stdio' ? 'stdio' : 'Streamable HTTP'}</span>
                </div>
                <button
                  type="button"
                  className="gf-btn primary"
                  onClick={() => {
                    setEditingId(null);
                    setForm({
                      ...EMPTY_FORM,
                      name: item.name,
                      transport: (item.transport === 'sse' ? 'sse' : item.transport === 'stdio' ? 'stdio' : 'streamable_http') as McpTransport,
                      url: item.url,
                      command: item.command,
                      args: item.args,
                      argsText: item.args.join('\n'),
                      auth_type: item.transport === 'stdio' ? 'none' : 'oauth',
                    });
                    setTab('servers');
                    setFormOpen(true);
                  }}
                >
                  Configure &amp; Add
                </button>
              </div>
              {item.description && <p className="mcp-muted mcp-small">{item.description}</p>}
              <div className="mcp-muted mcp-small mcp-mono">
                {item.transport === 'stdio'
                  ? [item.command, ...item.args].join(' ')
                  : item.url}
              </div>
            </div>
          ))}
        </div>
      ) : (
        <>
          <div className="mcp-header-row">
            <h2 className="mcp-title">MCP Servers</h2>
            <button type="button" className="gf-btn primary" onClick={openAdd}>
              Add server
            </button>
          </div>
          <p className="mcp-muted">
            Local and remote servers over Streamable HTTP or legacy HTTP+SSE. Tools are
            normalized into the registry; each server enforces its own permission boundary.
          </p>
          {configInfo && (
            <p className="mcp-muted mcp-small">
              Config file: <code>{configInfo.path}</code> (plain JSON, user-only permissions;
              credentials stay in the OS keyring).
            </p>
          )}

          {!composioServer && !loading && (
            <div className="mcp-server-card">
              <div className="mcp-server-head">
                <div>
                  <span className="mcp-server-name">Composio Connect</span>{' '}
                  <span className="mcp-badge">Built-in</span>{' '}
                  <span className="mcp-badge">OAuth</span>
                </div>
                <div className="mcp-muted mcp-small mcp-mono">{COMPOSIO_URL}</div>
              </div>
              <p className="mcp-muted mcp-small">
                One-click remote MCP server for GitHub, Notion, Slack and other apps through
                Composio. Adds the server and opens the real browser OAuth flow — it is only
                marked connected after you approve access.
              </p>
              <div className="mcp-btn-row">
                <button
                  type="button"
                  className="gf-btn primary"
                  disabled={composioBusy}
                  onClick={() => void connectComposio()}
                >
                  {composioBusy ? 'Preparing…' : 'Connect Composio'}
                </button>
              </div>
            </div>
          )}

          {loading && <p className="mcp-muted">Loading&hellip;</p>}
          {!loading && servers.length === 0 && (
            <p className="mcp-muted">No MCP servers configured yet.</p>
          )}

          {servers.map((v) => {
            const test = testResults[v.id];
            return (
              <div key={v.id} className="mcp-server-card">
                <div className="mcp-server-head">
                  <div>
                    <span className="mcp-server-name">{v.name}</span>{' '}
                    <span className={`mcp-badge ${v.enabled ? 'mcp-ok' : ''}`}>
                      {v.enabled ? 'enabled' : 'disabled'}
                    </span>{' '}
                    <span className="mcp-badge">
                      {v.transport === 'stdio'
                        ? 'stdio'
                        : v.transport === 'sse'
                          ? 'HTTP+SSE'
                          : 'Streamable HTTP'}
                    </span>{' '}
                    {authBadge(v)}
                  </div>
                  <div className="mcp-muted mcp-small mcp-mono">
                    {v.transport === 'stdio'
                      ? [v.command, ...(v.args ?? [])].filter(Boolean).join(' ')
                      : v.url}
                  </div>
                </div>

                {test && (
                  <div className={`mcp-test ${test.ok ? 'mcp-ok-text' : 'mcp-err-text'}`}>
                    {test.ok
                      ? `Connected in ${test.latency_ms} ms — ${test.tool_count} tools${test.protocol_version ? ` (protocol ${test.protocol_version})` : ''}`
                      : `Failed after ${test.latency_ms} ms: ${test.error ?? 'unknown error'}`}
                  </div>
                )}

                <div className="mcp-btn-row">
                  <button type="button" className="gf-btn" onClick={() => void toggleEnabled(v)}>
                    {v.enabled ? 'Disable' : 'Enable'}
                  </button>
                  <button
                    type="button"
                    className="gf-btn"
                    disabled={connecting[v.id] === true}
                    onClick={() => void connectServer(v)}
                    title="Establish the MCP session now"
                  >
                    {connecting[v.id] ? 'Connecting…' : 'Connect'}
                  </button>
                  <button
                    type="button"
                    className="gf-btn"
                    onClick={() => void disconnectServer(v)}
                    title="Stop any warm stdio subprocess and reset session"
                  >
                    Disconnect
                  </button>
                  <button
                    type="button"
                    className="gf-btn"
                    disabled={testing[v.id] === true}
                    onClick={() => void testServer(v.id)}
                  >
                    {testing[v.id] ? 'Testing…' : 'Test'}
                  </button>
                  <button type="button" className="gf-btn" onClick={() => void toggleTools(v)}>
                    {expanded[v.id] ? 'Hide tools' : `Tools${v.tool_count > 0 ? ` (${v.tool_count})` : ''}`}
                  </button>
                  {expanded[v.id] && (
                    <button type="button" className="gf-btn" onClick={() => void refreshTools(v)}>
                      Refresh tools
                    </button>
                  )}
                  {v.auth_type === 'oauth' &&
                    (v.oauth_connected ? (
                      <button type="button" className="gf-btn" onClick={() => void revokeOAuth(v)}>
                        Revoke access
                      </button>
                    ) : (
                      <button type="button" className="gf-btn" onClick={() => void startOAuth(v)}>
                        Authenticate
                      </button>
                    ))}
                  <button type="button" className="gf-btn" onClick={() => openEdit(v)}>
                    Edit
                  </button>
                  <button type="button" className="gf-btn danger" onClick={() => void removeServer(v.id, v.name)}>
                    Remove
                  </button>
                </div>

                {expanded[v.id] && (
                  <div className="mcp-tools">
                    {(tools[v.id] ?? []).length === 0 && (
                      <p className="mcp-muted mcp-small">No tools discovered.</p>
                    )}
                    {(resources[v.id] ?? []).length > 0 && (
                      <details className="mcp-small" open>
                        <summary>Resources ({(resources[v.id] ?? []).length})</summary>
                        <pre className="mcp-pre">{JSON.stringify(resources[v.id], null, 2).slice(0, 4000)}</pre>
                      </details>
                    )}
                    {(prompts[v.id] ?? []).length > 0 && (
                      <details className="mcp-small">
                        <summary>Prompts ({(prompts[v.id] ?? []).length})</summary>
                        <pre className="mcp-pre">{JSON.stringify(prompts[v.id], null, 2).slice(0, 4000)}</pre>
                      </details>
                    )}
                    {(tools[v.id] ?? []).map((t) => {
                      const key = `${v.id}:${t.name}`;
                      const res = callResults[key];
                      return (
                        <div key={t.name} className="mcp-tool">
                          <div className="mcp-tool-head">
                            <span className="mcp-mono">{t.name}</span>{' '}
                            <span className={`mcp-badge mcp-risk-${t.risk_class === 'high' ? 'high' : t.risk_class === 'low' ? 'low' : 'mid'}`}>
                              {t.risk_class}
                            </span>{' '}
                            {!t.enabled && <span className="mcp-badge">disabled</span>}
                          </div>
                          {t.description && <div className="mcp-muted mcp-small">{t.description}</div>}
                          <details className="mcp-small">
                            <summary>Input schema</summary>
                            <pre className="mcp-pre">{JSON.stringify(t.input_schema, null, 2)}</pre>
                          </details>
                          <div className="mcp-call-row">
                            <input
                              className="gf-input mcp-mono"
                              placeholder='Arguments JSON, e.g. {"path": "/tmp"}'
                              value={callArgs[key] ?? '{}'}
                              onChange={(e) => setCallArgs((c) => ({ ...c, [key]: e.target.value }))}
                            />
                            <button
                              type="button"
                              className="gf-btn"
                              disabled={calling[key] === true || !t.enabled}
                              onClick={() => void callTool(v.id, t.name)}
                            >
                              {calling[key] ? 'Calling…' : 'Call'}
                            </button>
                          </div>
                          {res && (
                            <div className="mcp-result">
                              <div className="mcp-muted mcp-small">
                                {res.approval_required
                                  ? 'Approval required by permission policy — not executed.'
                                  : `${res.ok ? 'OK' : 'Error'} in ${res.latency_ms} ms · audit ${res.audit.decision} (${res.audit.policy})`}
                              </div>
                              <pre className="mcp-pre">{JSON.stringify(res.result, null, 2)}</pre>
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                )}
              </div>
            );
          })}

          {formOpen && (
            <div className="mcp-modal-backdrop" onClick={() => setFormOpen(false)}>
              <div className="mcp-modal" onClick={(e) => e.stopPropagation()}>
                <h3 className="mcp-subtitle">{editingId ? 'Edit server' : 'Add server'}</h3>
                {!editingId && (
                  <>
                    <div className="mcp-field">
                      <span>Quick add — official remote (Streamable HTTP) servers</span>
                      <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap' }}>
                        {REMOTE_PRESETS.map((p) => (
                          <button
                            key={p.name}
                            type="button"
                            className="gf-btn"
                            onClick={() =>
                              setForm({
                                ...EMPTY_FORM,
                                name: p.name,
                                transport: 'streamable_http',
                                url: p.url,
                                auth_type: p.auth,
                              })
                            }
                          >
                            {p.name}
                          </button>
                        ))}
                      </div>
                    </div>
                    <div className="mcp-field">
                      <span>Quick add — local (stdio) servers</span>
                      <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap' }}>
                        {STDIO_PRESETS.map((p) => (
                          <button
                            key={p.name}
                            type="button"
                            className="gf-btn"
                            onClick={() =>
                              setForm({
                                ...EMPTY_FORM,
                                name: p.name,
                                transport: 'stdio',
                                command: p.command,
                                args: p.args,
                                argsText: p.args.join('\n'),
                              })
                            }
                          >
                            {p.name}
                          </button>
                        ))}
                      </div>
                    </div>
                  </>
                )}
                <label className="mcp-field">
                  <span>Name</span>
                  <input className="gf-input" value={form.name} onChange={(e) => set('name', e.target.value)} />
                </label>
                <label className="mcp-field">
                  <span>Transport</span>
                  <select
                    className="gf-select"
                    value={form.transport}
                    onChange={(e) => set('transport', e.target.value as McpTransport)}
                  >
                    <option value="streamable_http">Streamable HTTP</option>
                    <option value="sse">Legacy HTTP+SSE</option>
                    <option value="stdio">Local process (stdio)</option>
                  </select>
                </label>
                {form.transport === 'stdio' ? (
                  <>
                    <label className="mcp-field">
                      <span>Command</span>
                      <input
                        className="gf-input mcp-mono"
                        placeholder="npx"
                        value={form.command ?? ''}
                        onChange={(e) => set('command', e.target.value)}
                      />
                    </label>
                    <label className="mcp-field">
                      <span>Arguments (one per line)</span>
                      <textarea
                        className="gf-textarea mcp-mono mcp-small"
                        rows={4}
                        value={form.argsText}
                        onChange={(e) => set('argsText', e.target.value)}
                      />
                    </label>
                    <label className="mcp-field">
                      <span>
                        Environment variables (KEY=VALUE per line, optional — TOKEN/KEY/SECRET/PASSWORD
                        values go to the OS keyring; leave a saved secret blank to keep it)
                      </span>
                      <textarea
                        className="gf-textarea mcp-mono mcp-small"
                        rows={3}
                        value={form.envText}
                        onChange={(e) => set('envText', e.target.value)}
                      />
                    </label>
                  </>
                ) : (
                  <>
                    <label className="mcp-field">
                      <span>URL</span>
                      <input
                        className="gf-input mcp-mono"
                        placeholder="https://example.com/mcp"
                        value={form.url}
                        onChange={(e) => set('url', e.target.value)}
                      />
                    </label>
                    <label className="mcp-field">
                      <span>
                        Custom headers (KEY=VALUE per line, optional — secret-looking headers go to
                        the OS keyring, never the JSON config)
                      </span>
                      <textarea
                        className="gf-textarea mcp-mono mcp-small"
                        rows={3}
                        value={form.headersText}
                        onChange={(e) => set('headersText', e.target.value)}
                      />
                    </label>
                  </>
                )}
                <label className="mcp-field">
                  <span>Authentication</span>
                  <select
                    className="gf-select"
                    value={form.auth_type}
                    onChange={(e) => set('auth_type', e.target.value as McpAuthType)}
                  >
                    <option value="none">None</option>
                    <option value="bearer">Bearer token</option>
                    <option value="oauth">OAuth 2.1 + PKCE</option>
                  </select>
                </label>
                {form.auth_type === 'bearer' && (
                  <label className="mcp-field">
                    <span>Bearer token{form.bearer_present ? ' (stored — enter a new one to replace)' : ''}</span>
                    <input
                      className="gf-input mcp-mono"
                      type="password"
                      autoComplete="off"
                      value={form.bearer_token}
                      onChange={(e) => set('bearer_token', e.target.value)}
                    />
                  </label>
                )}
                {form.auth_type === 'oauth' && (
                  <>
                    <label className="mcp-field">
                      <span>Client ID</span>
                      <input className="gf-input mcp-mono" value={form.oauth_client_id ?? ''} onChange={(e) => set('oauth_client_id', e.target.value)} />
                    </label>
                    <label className="mcp-field">
                      <span>Authorization URL</span>
                      <input className="gf-input mcp-mono" value={form.oauth_authorization_url ?? ''} onChange={(e) => set('oauth_authorization_url', e.target.value)} />
                    </label>
                    <label className="mcp-field">
                      <span>Token URL</span>
                      <input className="gf-input mcp-mono" value={form.oauth_token_url ?? ''} onChange={(e) => set('oauth_token_url', e.target.value)} />
                    </label>
                    <label className="mcp-field">
                      <span>Scopes (space separated, optional)</span>
                      <input className="gf-input mcp-mono" value={form.oauth_scopes ?? ''} onChange={(e) => set('oauth_scopes', e.target.value)} />
                    </label>
                    <label className="mcp-field">
                      <span>Redirect URI (optional)</span>
                      <input className="gf-input mcp-mono" placeholder="http://127.0.0.1:18793/oauth/callback" value={form.oauth_redirect_uri ?? ''} onChange={(e) => set('oauth_redirect_uri', e.target.value)} />
                    </label>
                    {editingId && (
                      <p className="mcp-muted mcp-small">
                        Leave these OAuth fields blank to keep the stored configuration unchanged.
                      </p>
                    )}
                  </>
                )}
                <label className="mcp-field">
                  <span>Allowed tools (comma separated; empty = all)</span>
                  <input
                    className="gf-input mcp-mono"
                    value={form.allowedText}
                    onChange={(e) => set('allowedText', e.target.value)}
                  />
                </label>
                <label className="mcp-field">
                  <span>Denied tools (comma separated)</span>
                  <input
                    className="gf-input mcp-mono"
                    value={form.deniedText}
                    onChange={(e) => set('deniedText', e.target.value)}
                  />
                </label>
                <div className="mcp-btn-row">
                  <button type="button" className="gf-btn primary" onClick={() => void saveServer()}>
                    Save
                  </button>
                  <button type="button" className="gf-btn" onClick={() => setFormOpen(false)}>
                    Cancel
                  </button>
                </div>
              </div>
            </div>
          )}

          {oauth && (
            <div className="mcp-modal-backdrop" onClick={() => cancelOAuth()}>
              <div className="mcp-modal" onClick={(e) => e.stopPropagation()}>
                <h3 className="mcp-subtitle">Authenticate with OAuth</h3>
                <p className="mcp-muted mcp-small">
                  {oauth.waiting
                    ? 'Waiting for you to approve access in your browser… You can also paste the authorization code below if the browser cannot redirect back.'
                    : 'Open this URL in your browser, approve access, then paste the authorization code below if needed.'}
                </p>
                {oauth.waiting && (
                  <p className="mcp-muted mcp-small">Browser sign-in in progress…</p>
                )}
                {oauth.waitError && (
                  <p className="mcp-err-text mcp-small">{oauth.waitError}</p>
                )}
                <textarea className="gf-textarea mcp-mono mcp-small" readOnly rows={4} value={oauth.authUrl} />
                <div className="mcp-btn-row">
                  <button
                    type="button"
                    className="gf-btn primary"
                    onClick={() => void openAuthUrl(oauth.authUrl)}
                  >
                    Open in Browser
                  </button>
                  <button
                    type="button"
                    className="gf-btn"
                    onClick={() => {
                      void copyToClipboard(oauth.authUrl).then(
                        () => onToast('Authorization URL copied'),
                        () => onToast('Copy failed'),
                      );
                    }}
                  >
                    Copy URL
                  </button>
                </div>
                <label className="mcp-field">
                  <span>Authorization code (manual fallback)</span>
                  <input
                    className="gf-input mcp-mono"
                    value={oauth.code}
                    onChange={(e) => setOauth((o) => (o ? { ...o, code: e.target.value } : o))}
                  />
                </label>
                <div className="mcp-btn-row">
                  <button type="button" className="gf-btn primary" onClick={() => void completeOAuth()}>
                    Complete
                  </button>
                  <button type="button" className="gf-btn" onClick={() => cancelOAuth()}>
                    Cancel
                  </button>
                </div>
              </div>
            </div>
          )}
        </>
      )}
    </div>
  );
}
