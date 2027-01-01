// Shared provider contract — implemented by Phase 2 Rust commands.
// Phases 3/5/6/7 import this file; do not modify its exported shapes.

import { invoke } from './api';

export type ProviderKind =
  | 'openai'
  | 'openai-compatible'
  | 'azure-openai'
  | 'anthropic'
  | 'google'
  | 'openrouter'
  | 'ollama'
  | 'gguf'
  | 'command-code'
  | 'custom';

export type PricingVerified = 'free' | 'paid' | 'unknown';

/** True when this provider runs models on this machine (local files/servers).
 *  Drives the green-vs-blue bubble distinction in chat surfaces. */
export function isLocalProvider(p: ProviderSummary | undefined | null): boolean {
  if (!p) return false;
  if (p.kind === 'ollama' || p.kind === 'gguf') return true;
  try {
    const host = new URL(p.base_url).hostname;
    return host === 'localhost' || host === '127.0.0.1' || host === '::1' || host === '0.0.0.0';
  } catch {
    return false;
  }
}

export interface ProviderSummary {
  id: string;
  name: string;
  kind: ProviderKind;
  base_url: string;
  models_path: string;
  has_key: boolean;
  status: 'idle' | 'connected' | 'error';
  last_error_code?: string;
  last_error_detail?: string;
  last_error_url?: string;
  last_check_at?: number;
}

export interface ModelInfo {
  /** Stable row key, `"<provider_id>:<model_id>"`. Favorites/sorting only. */
  id: string;
  /** Provider-side model id (e.g. `gpt-4o`). Send this as `model_id`. */
  model_id: string;
  name: string;
  provider_id: string;
  pricing_verified: PricingVerified;
  context_length?: number;
  supports_tools?: boolean;
  supports_vision?: boolean;
  supports_reasoning?: boolean;
}

export interface HandshakeReport {
  provider_id: string;
  ok: boolean;
  http_status?: number;
  /** Raw status/code, always present on failure (e.g. "401", "ENOTFOUND"). */
  raw_code: string;
  /** Plain-language explanation, e.g. "API Key Incorrect". */
  layman: string;
  detail: string;
  latency_ms: number;
  models_found: number;
  /** Exact normalized handshake URL (secrets redacted), when a request was made. */
  request_url?: string;
  capabilities?: {
    tool_calling: boolean;
    vision: boolean;
    structured_output: boolean;
  };
}

export interface RouterSuggestion {
  provider_id: string;
  model_id: string;
  reason: string;
}

export const getProviders = (): Promise<ProviderSummary[]> =>
  invoke<ProviderSummary[]>('provider_list');

export const anyConnected = (): Promise<boolean> =>
  invoke<boolean>('providers_any_connected');

export const handshakeProvider = (providerId: string): Promise<HandshakeReport> =>
  invoke<HandshakeReport>('provider_handshake', { provider_id: providerId });

export const listModels = (providerId: string): Promise<ModelInfo[]> =>
  invoke<ModelInfo[]>('provider_list_models', { provider_id: providerId });

export const refreshModels = (providerId: string): Promise<ModelInfo[]> =>
  invoke<ModelInfo[]>('provider_refresh_models', { provider_id: providerId });

/**
 * camelCase wire payload for `provider_upsert` — mirrors the Rust
 * `ProviderUpsertPayload` struct (#[serde(rename_all = "camelCase")]) in
 * src-tauri/src/providers.rs. Nested under the `payload` invoke key because
 * the Rust command takes a single struct argument named `payload`.
 */
export interface ProviderUpsertPayload {
  id?: string;
  name: string;
  kind: ProviderKind;
  baseUrl?: string;
  modelsPath?: string;
  apiKey?: string;
}

export const upsertProvider = (p: {
  id?: string;
  name: string;
  kind: ProviderKind;
  /** snake_case inputs are also accepted and mapped to the camelCase payload. */
  base_url?: string;
  baseUrl?: string;
  models_path?: string;
  modelsPath?: string;
  api_key?: string;
  apiKey?: string;
}): Promise<ProviderSummary> => {
  const payload: ProviderUpsertPayload = {
    id: p.id,
    name: p.name,
    kind: p.kind,
    baseUrl: p.baseUrl ?? p.base_url,
    modelsPath: p.modelsPath ?? p.models_path,
    apiKey: p.apiKey ?? p.api_key,
  };
  return invoke<ProviderSummary>('provider_upsert', { payload });
};

export const deleteProvider = (providerId: string): Promise<void> =>
  invoke<void>('provider_delete', { provider_id: providerId });

export const suggestModel = (task: string): Promise<RouterSuggestion> =>
  invoke<RouterSuggestion>('provider_router_suggest', { task });

function isLoopbackHost(host: string): boolean {
  const h = host.replace(/^\[|\]$/g, '').toLowerCase();
  return h === 'localhost' || h === '127.0.0.1' || h === '::1' || h === '0.0.0.0';
}

/** Mirrors `normalize_base_url` in src-tauri/src/providers.rs so the UI preview
 *  shows the exact URL the backend will call. */
export function normalizeProviderBaseUrl(raw: string, kind: ProviderKind): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  let candidate = trimmed;
  if (!candidate.includes('://')) {
    const hostPort = candidate.split('/')[0];
    const lastColon = hostPort.lastIndexOf(':');
    const maybePort = lastColon > 0 ? hostPort.slice(lastColon + 1) : '';
    const host = lastColon > 0 && /^\d+$/.test(maybePort) ? hostPort.slice(0, lastColon) : hostPort;
    const local =
      isLoopbackHost(host) || ['11434', '1234', '8080', '8000', '1337'].includes(maybePort);
    candidate = `${local ? 'http' : 'https'}://${candidate}`;
  }
  let url: URL;
  try {
    url = new URL(candidate);
  } catch {
    return trimmed.replace(/\/+$/, '');
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return trimmed;
  url.username = '';
  url.password = '';
  url.hash = '';
  let segs = url.pathname.split('/').filter((s) => s.trim().length > 0);
  segs = segs.filter((s, i) => i === 0 || s !== segs[i - 1]);
  const n = segs.length;
  if (n >= 2 && segs[n - 2] === 'chat' && segs[n - 1] === 'completions') segs.splice(-2);
  else if (n >= 2 && segs[n - 2] === 'api' && (segs[n - 1] === 'tags' || segs[n - 1] === 'chat')) segs.splice(-2);
  else if (n >= 1 && ['completions', 'messages', 'models', 'tags', 'chat'].includes(segs[n - 1])) segs.pop();
  if (segs.length === 0) {
    const host = url.hostname.toLowerCase();
    if (kind === 'openai' && (host === 'api.openai.com' || host === 'openai.com')) {
      segs.push('v1');
    } else if (kind === 'openrouter' && host.endsWith('openrouter.ai')) {
      segs.push('api', 'v1');
    } else if (kind === 'google' && host.endsWith('generativelanguage.googleapis.com')) {
      segs.push('v1beta');
    }
  }
  const path = segs.length ? `/${segs.join('/')}` : '';
  return `${url.protocol}//${url.host}${path}${url.search}`;
}

/** Mirrors `join_url` in src-tauri/src/providers.rs (slash handling, shared
 *  version-segment dedupe, query merging). */
export function joinProviderUrl(base: string, path: string): string {
  const trimmedBase = base.trim();
  const rawPath = path.trim();
  if (!trimmedBase) return '';
  const fallback = () => {
    if (!rawPath) return trimmedBase.replace(/\/+$/, '');
    return `${trimmedBase.replace(/\/+$/, '')}${rawPath.startsWith('/') ? rawPath : `/${rawPath}`}`;
  };
  let url: URL;
  try {
    url = new URL(trimmedBase);
  } catch {
    return fallback();
  }
  if (/^https?:\/\//i.test(rawPath)) return rawPath;
  const withoutFrag = rawPath.split('#')[0];
  const [pathPart, queryPart] = withoutFrag.split('?');
  const baseSegs = url.pathname.split('/').filter((s) => s.length > 0);
  const pathSegs = pathPart.split('/').filter((s) => s.length > 0);
  const last = baseSegs[baseSegs.length - 1];
  if (last && pathSegs.length > 0 && last === pathSegs[0] && /^v\d/i.test(last)) {
    pathSegs.shift();
  }
  const combined = [...baseSegs, ...pathSegs];
  url.pathname = combined.length ? `/${combined.join('/')}` : '/';
  if (queryPart) {
    const existing = url.search.replace(/^\?/, '');
    url.search = existing ? `?${existing}&${queryPart}` : `?${queryPart}`;
  }
  url.hash = '';
  return url.toString();
}
