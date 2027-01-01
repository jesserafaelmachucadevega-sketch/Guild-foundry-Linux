// SPDX-License-Identifier: Apache-2.0
// Personal Agent Harness — the daily companion tab (chat + tasks).
//
// Interactive driver for the Phase 6 tool loop (`runToolLoop`): one user
// message starts/resumes the loop. Tool calls dispatch in the background via
// `tool_execute` and stream back as events; media results
// (`media.generate_image` / `media.generate_video`) render inline in the
// thread per the media rendering contract (local `output.path` via
// `convertFileSrc`, remote `output.url` as fallback). `artifact.create`
// results append to the message's artifacts and render via ChatBubble.
//
// Approval resume contract: `tool_execute` with an Ask permission returns
// `needs_approval` WITHOUT executing. On Approve the harness flips that
// tool's domain to `always_allow`, re-executes the exact same call, then
// restores the previous level (approve-once), and resumes the loop with the
// result in context. Deny resumes with the denial in context. `user.ask`
// (`needs_user`) resumes with the user's answer. The backend loop is
// stateless per invocation, so resume carries the last assistant text +
// the new result as the next user message — the visible thread keeps the
// full history.

import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { convertFileSrc } from '@tauri-apps/api/core';
import { invoke, isDesktop, DesktopCapabilityRequired, copyToClipboard } from '../../lib/api';
import {
  runToolLoop,
  type ToolCall,
  type ToolExecResult,
  type ToolLoopEvent,
} from '../../lib/toolLoop';
import {
  getProviders,
  isLocalProvider,
  listModels,
  type ModelInfo,
  type ProviderSummary,
} from '../../lib/providers';
import { generateSuggestions } from '../../lib/suggestions';
import { stripMachineSyntax } from '../../lib/sanitize';
import { compressText, fitToBudget, truncatePreserve } from '../../lib/contextEngine';
import type { ChatMsg } from '../../lib/chat';
import type { Artifact, ArtifactKind, ChatMessage } from '../../lib/types';
import type { NavSection } from '../AppShell';
import { ChatBubble } from '../ChatBubble';
import { SuggestedList } from '../SuggestedList';
import { AvatarStatus, getAvatarGender, onAvatarChange, type AvatarActivity, type AvatarGender } from '../avatar/AvatarStatus';
import type { ImageAttachment } from '../../lib/chat';
import { VoiceControls } from '../voice/VoiceControls';
import { enqueueSpeechSentence, getSpeechEnabled, speakText, stopSpeech } from '../voice/speech';
import { MemoryTabs } from '../memory/MemoryTabs';
import { AvatarPicker } from '../avatar/AvatarPicker';
import { FloatingShell } from '../common/FloatingWindow';
import { saveRecoveryPoint } from '../diagnostics/CrashRecovery';
import { ArtifactPreviewPane, type PreviewArtifact } from './ArtifactPreviewPane';
import type { QuickAskPayload } from '../common/QuickAskOverlay';
import { useUiMode } from '../../lib/uiMode';
import './agent.css';

type AutopilotMode = 'manual' | 'privacy_local' | 'smart_hybrid' | 'auto_failover';

interface AgentSkillRow {
  id: string;
  slug: string;
  title: string;
  description: string;
  prompt_template: string;
  builtin: boolean;
}

interface AgentComputerStatus {
  root: string;
  isolation: string;
  bwrap_available: boolean;
  python_available: boolean;
  libreoffice_available: boolean;
  disk_usage_bytes: number;
  file_count: number;
}

const SENSITIVE_RE = /\b(ssn|social security|password|secret|bank|credit card|medical|tax|private|confidential|libreoffice|clean my|local file)\b|\/home\//i;

interface Props {
  onToast: (t: string) => void;
  onNavigate: (s: NavSection) => void;
  /** Jump directly to a specific AI Models tab (Cloud AI vs Free Offline AI). */
  onOpenModels?: (tab: 'providers' | 'offline' | 'catalog') => void;
  /** 'agent' = the Personal Agent tab; 'projects' = the coding workspace. */
  variant?: 'agent' | 'projects';
  /** Incoming prompt (+ optional screenshot) from the Quick Ask overlay. */
  quickAsk?: QuickAskPayload | null;
}

const DEFAULT_AGENT_PROMPT = `You are the user's personal AI companion inside Guild Foundry.
Help with daily work: email triage, calendar and reminders, web research, creditor outreach scripts,
files, projects, and media creation. Be warm, direct, and concise.

You have tools — use them. To call one, emit a fenced block exactly like this and nothing else on those lines:

\`\`\`tool_call
{"tool": "tool.name", "args": {...}}
\`\`\`

One call per block; you may emit several blocks in one turn. After each block you receive
TOOL RESULT and continue.

RULES (mandatory):
- Never invent tool results, file contents, or actions. Only report what TOOL RESULT actually returned.
- Never say you cannot do something before trying the right tool. If a tool is listed as
  NEEDS SETUP, tell the user exactly where to connect it — do not pretend it works.
- Never claim an email/call/message was sent unless the tool returned success.
- Reads run silently. Anything that sends, deletes, publishes, spends money, or changes
  credentials needs the user's approval: propose the action and wait.
- When asked for an image or video, call media.generate_image / media.generate_video and
  confirm briefly once the result is rendered — do not paste raw JSON.`;

const DEFAULT_CODING_PROMPT = `You are the coding agent inside the Projects workspace. You work on the user's real project
files: read with project.read, search with project.search, edit with project.write /
project.create_file, run commands with terminal.exec, build with build.start, test with
test.run, and inspect history with git.status / git.diff / git.log. git.commit commits the
STAGED changes (approval-gated); pushing stays manual in the Git panel.

Work in small verified steps: read before writing, keep edits focused, run the build or
tests after changes, and report exactly what you changed. Never invent results — only
report what a TOOL RESULT actually returned.`;

interface MediaAtt {
  kind: 'image' | 'video';
  path: string;
  url?: string;
  model?: string;
}

interface ConversationSummary {
  id: string;
  workspace: string;
  title: string;
  pinned: boolean;
  message_count: number;
  created_at: number;
  updated_at: number;
}

interface ThreadMsg {
  id: string;
  role: 'user' | 'assistant' | 'system';
  /** Display text (tool_call fences stripped for assistant turns). */
  text: string;
  /** Full raw assistant text (kept for transcripts / resume context). */
  full?: string;
  /** Streamed reasoning / thinking trace (Claude / DeepSeek / Gemini / Qwen). */
  reasoning?: string;
  /** Whether the originating provider was local (preserves green/blue bubble across provider swaps). */
  isLocal?: boolean;
  media: MediaAtt[];
  artifacts: Artifact[];
  modelName?: string;
  ts: number;
  /** Replies to this message id — the quote is appended to the new user input. */
  replyTo?: string;
  /** Uploaded attachment: original file name + extracted text (documents). */
  attachName?: string;
  attachText?: string;
  /** Emoji reactions on this message. */
  reactions?: Record<string, number>;
  /** Live tool activity for this turn — rendered inline as chips and saved
   *  with the thread, so what the agent did stays visible. */
  activity?: ActivityItem[];
}

/** One inline activity chip (a tool the agent ran during a turn). */
interface ActivityItem {
  id: string;
  tool: string;
  label: string;
  status: 'running' | 'ok' | 'failed' | 'blocked';
  detail?: string;
  ms?: number;
  /** Friendly service name when the tool is a known provider (Tavily, Context7…). */
  service?: string;
  /** Capped copy of the call arguments (search terms, paths, commands). */
  args?: Record<string, unknown>;
  /** Capped preview of what came back, for the activity panel. */
  result?: string;
  /** Primary page/URL the tool touched, when there is one. */
  url?: string;
}

interface SamplingConfig {
  temperature?: number;
  topP?: number;
  topK?: number;
  seed?: number;
  presencePenalty?: number;
  frequencyPenalty?: number;
  stop?: string[];
}

interface TraceEntry {
  id: string;
  kind: 'info' | 'tool_call' | 'tool_result' | 'gate';
  label: string;
  detail?: string;
  ts: number;
}

interface PendingGate {
  call: ToolCall;
  callId: string;
  prevText: string;
}

interface PendingQuestion {
  call: ToolCall;
  callId: string;
  question: string;
  options: string[];
  prevText: string;
  answer: string;
}

const ARTIFACT_KINDS = new Set<string>(['poll', 'checklist', 'slider', 'card', 'whiteboard', 'sticky']);

const QUICK_SEND: { label: string; prompt: string }[] = [
  {
    label: 'Check Gmail',
    prompt:
      'Check my Gmail for new unread mail from the last 24 hours and brief me on anything urgent. Use your Gmail tools; read-only unless I ask otherwise.',
  },
  {
    label: 'Reminders',
    prompt:
      'What reminders, scheduled tasks, and upcoming calendar items do I have? Check my scheduled tasks and brief me on what is next.',
  },
];

const QUICK_INSERT: { label: string; starter: string }[] = [
  { label: 'Creditor script', starter: 'Draft a firm but polite creditor negotiation script. The creditor is ' },
  { label: 'Research', starter: 'Research the latest on ' },
  { label: 'Image', starter: 'Generate an image of ' },
  { label: 'Video', starter: 'Generate a short video of ' },
];

function newId(prefix: string): string {
  if (typeof crypto !== 'undefined' && 'randomUUID' in crypto) return `${prefix}-${crypto.randomUUID()}`;
  return `${prefix}-${Date.now()}-${Math.floor(Math.random() * 1e9)}`;
}

function stripToolFences(text: string): string {
  // Shared sanitizer: strips every tool-call dialect and template marker, not
  // just this app's fenced format (see lib/sanitize.ts).
  return stripMachineSyntax(text);
}

/** Read-only tools: auto-approved while the user keeps that default on.
 *  Writes, commands, and anything that spends money always ask. */
const READ_TOOLS = new Set<string>([
  'project.read',
  'project.list',
  'project.search',
  'project.tree',
  'index.search',
  'index_search',
  'git.status',
  'git.diff',
  'git.log',
  'web.fetch',
  'memory.search',
  'memory.get',
  'inbox.fetch',
  'email.list',
  'email.read',
  'calendar.list_events',
  'document.extract_text',
]);

/** Plain-language phrasing for the approval card — no raw JSON, no tool ids. */
function describeTool(tool: string): string {
  const map: Record<string, string> = {
    'project.read': 'read a file in this project',
    'project.list': 'list files in this project',
    'project.search': 'search this project',
    'project.write': 'write a file in this project',
    'project.create_file': 'create a file in this project',
    'project.delete': 'delete a file in this project',
    'terminal.exec': 'run a command in the terminal',
    'git.status': 'check git status',
    'git.diff': 'look at a diff',
    'git.log': 'read the git history',
    'git.commit': 'commit the staged changes',
    'web.fetch': 'fetch a web page',
    'email.send': 'send an email',
    'email.list': 'review your inbox',
    'email.read': 'read an email',
    'inbox.fetch': 'check your inbox and texts',
    'media.generate_image': 'generate an image',
    'media.generate_video': 'generate a video',
    'media.speak': 'speak text aloud',
    'phone.sms_send': 'send a text message',
    'phone.call_start': 'place a phone call',
    'memory.put': 'store something in memory',
    'calendar.create_event': 'create a calendar event',
  };
  return map[tool] ?? `use the “${tool}” tool`;
}

/** Pending decisions survive tab switches and restarts. The tool loop has
 *  already ended when a gate fires, so an in-memory-only prompt can strand the
 *  conversation forever — which is exactly what happened in practice. */
const GATE_SETTINGS_KEY = 'agent.pending_gate';
type PersistedGate =
  | { kind: 'approval'; agentId: string; call: ToolCall; callId: string; prevText: string }
  | {
      kind: 'question';
      agentId: string;
      call: ToolCall;
      callId: string;
      question: string;
      options: string[];
      prevText: string;
    };

/** Friendly service names for MCP server slugs. */
const MCP_SERVICE_NAMES: Record<string, string> = {
  context7: 'Context7',
  tavily: 'Tavily',
  exa: 'Exa',
  github: 'GitHub',
  notion: 'Notion',
  filesystem: 'the filesystem',
  memory: 'memory',
  postgres: 'Postgres',
  slack: 'Slack',
  fetch: 'the web',
};

function shortHost(url: string): string {
  try {
    return new URL(url).hostname.replace(/^www\./, '');
  } catch {
    return url.slice(0, 40);
  }
}

/** The italic live-status line: what is happening, in words, with the service
 *  named when we can (Tavily, Context7, …). */
function describeActivity(tool: string, args?: Record<string, unknown>): { label: string; service?: string } {
  const str = (k: string): string | undefined => {
    const v = args?.[k];
    return typeof v === 'string' && v.trim() ? v.trim() : undefined;
  };
  if (tool === 'web.tavily_search') return { label: 'Searching online — Tavily', service: 'Tavily' };
  if (tool === 'web.exa_search') return { label: 'Searching online — Exa', service: 'Exa' };
  if (tool === 'web.fetch') {
    const u = str('url');
    return { label: u ? `Reading a web page — ${shortHost(u)}` : 'Reading a web page', service: 'the web' };
  }
  if (tool.startsWith('mcp.')) {
    const slug = tool.split('.')[1] ?? '';
    const sub = tool.split('.').slice(2).join(' ').replace(/[_-]/g, ' ').trim();
    const service = MCP_SERVICE_NAMES[slug] ?? slug.replace(/[_-]/g, ' ');
    return { label: `Using ${service}${sub ? ` — ${sub}` : ''}`, service };
  }
  if (tool.startsWith('research.')) return { label: 'Researching — gathering sources', service: 'research' };
  if (tool === 'project.read') {
    const rel = str('rel') ?? str('path');
    return { label: rel ? `Reading a file — ${rel}` : 'Reading a file' };
  }
  if (tool === 'project.search' || tool === 'index.search' || tool === 'index_search') {
    const q = str('query');
    return { label: q ? `Searching — “${q.slice(0, 60)}”` : 'Searching' };
  }
  if (tool === 'project.list') return { label: 'Listing project files' };
  if (tool === 'terminal.exec') {
    const cmd = str('command');
    return { label: cmd ? `Running a command — ${cmd.slice(0, 60)}` : 'Running a command' };
  }
  if (tool === 'git.status') return { label: 'Checking git status' };
  if (tool === 'git.diff') return { label: 'Looking at a diff' };
  if (tool === 'git.log') return { label: 'Reading the git history' };
  if (tool === 'git.commit') return { label: 'Committing the staged changes' };
  if (tool === 'media.generate_image') return { label: 'Generating an image', service: 'media' };
  if (tool === 'media.generate_video') return { label: 'Generating a video', service: 'media' };
  if (tool === 'media.speak') return { label: 'Speaking aloud', service: 'voice' };
  if (tool.startsWith('email.')) return { label: describeTool(tool), service: 'email' };
  if (tool.startsWith('phone.')) return { label: describeTool(tool), service: 'phone' };
  if (tool.startsWith('calendar.')) return { label: describeTool(tool), service: 'calendar' };
  if (tool.startsWith('memory.')) return { label: describeTool(tool), service: 'memory' };
  if (tool.startsWith('inbox.')) return { label: describeTool(tool), service: 'inbox' };
  return { label: describeTool(tool) };
}

/** Keep activity args small enough to persist with the thread. */
function capArgs(args: Record<string, unknown> | undefined): Record<string, unknown> | undefined {
  if (!args) return undefined;
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(args)) {
    if (typeof v === 'string') out[k] = v.length > 300 ? `${v.slice(0, 300)}…` : v;
    else if (typeof v === 'number' || typeof v === 'boolean' || v == null) out[k] = v;
    else {
      const s = JSON.stringify(v);
      out[k] = s.length > 300 ? `${s.slice(0, 300)}…` : s;
    }
  }
  return out;
}

/** Best-effort extraction of the page a tool touched, for the panel's link. */
function extractUrl(out: unknown): string | undefined {
  if (!out || typeof out !== 'object') return undefined;
  const o = out as Record<string, unknown>;
  const first = (a: unknown): string | undefined => {
    if (!Array.isArray(a)) return undefined;
    for (const entry of a) {
      if (entry && typeof entry === 'object') {
        const u = (entry as Record<string, unknown>).url ?? (entry as Record<string, unknown>).link;
        if (typeof u === 'string' && /^https?:\/\//.test(u)) return u;
      }
    }
    return undefined;
  };
  const candidates: unknown[] = [
    o.url,
    o.link,
    o.href,
    (o as Record<string, unknown>).source_url,
    Array.isArray(o.results) ? first(o.results) : undefined,
    Array.isArray(o.items) ? first(o.items) : undefined,
    Array.isArray(o.articles) ? first(o.articles) : undefined,
  ];
  for (const c of candidates) {
    if (typeof c === 'string' && /^https?:\/\//.test(c)) return c;
  }
  return undefined;
}

/** Capped result preview for the activity panel. */
function previewResult(out: unknown): string | undefined {
  if (out == null) return undefined;
  const s = typeof out === 'string' ? out : JSON.stringify(out);
  if (!s || s === 'null') return undefined;
  return s.length > 1500 ? `${s.slice(0, 1500)}…` : s;
}

function extractMedia(tool: string, output: unknown): MediaAtt | null {
  if (tool !== 'media.generate_image' && tool !== 'media.generate_video') return null;
  if (!output || typeof output !== 'object') return null;
  const o = output as Record<string, unknown>;
  if (typeof o.path !== 'string' || o.path.length === 0) return null;
  return {
    kind: tool === 'media.generate_image' ? 'image' : 'video',
    path: o.path,
    url: typeof o.url === 'string' ? o.url : undefined,
    model: typeof o.model === 'string' ? o.model : undefined,
  };
}

function extractArtifact(output: unknown): Artifact | null {
  if (!output || typeof output !== 'object') return null;
  const a = (output as Record<string, unknown>).artifact;
  if (!a || typeof a !== 'object') return null;
  const r = a as Record<string, unknown>;
  if (typeof r.kind !== 'string' || !ARTIFACT_KINDS.has(r.kind)) return null;
  if (typeof r.title !== 'string') return null;
  return { ...(r as object), kind: r.kind as ArtifactKind } as Artifact;
}

function MediaView({ media }: { media: MediaAtt }): React.ReactElement {
  const src = isDesktop() ? convertFileSrc(media.path) : (media.url ?? media.path);
  const [loaded, setLoaded] = useState(false);
  const isGenerating = !media.path && !media.url;

  if (isGenerating) {
    return (
      <figure className="agent-media agent-media-loading">
        <div style={{ background: 'var(--gf-dark-grey)', borderRadius: 4, minHeight: 160, display: 'flex', alignItems: 'center', justifyContent: 'center' }}>
          <div className="gf-muted">Generating…</div>
        </div>
        <figcaption className="gf-muted">
          {media.model ?? 'media'} · generating
        </figcaption>
      </figure>
    );
  }

  return (
    <figure className="agent-media">
      {!loaded && <div className="agent-media-skeleton">Loading…</div>}
      {media.kind === 'image' ? (
        // eslint-disable-next-line jsx-a11y/no-noninteractive-element-interactions
        <img src={src} alt={`Generated by ${media.model ?? 'agent'}`} loading="lazy" onLoad={() => setLoaded(true)} onError={() => setLoaded(true)} style={{ display: loaded ? 'block' : 'none' }} />
      ) : (
        <video
          src={src}
          controls
          preload="metadata"
          onLoadedMetadata={() => setLoaded(true)}
          onCanPlay={() => setLoaded(true)}
          onError={() => setLoaded(true)}
        />
      )}
      <figcaption className="gf-muted">
        {media.model ?? 'media'} ·{' '}
        {media.url ? (
          <a href={media.url} target="_blank" rel="noreferrer">
            remote copy
          </a>
        ) : (
          'local file'
        )}
      </figcaption>
    </figure>
  );
}

function SamplingEditor({
  providerId,
  sampling,
  onChange,
}: {
  providerId: string;
  sampling: SamplingConfig;
  onChange: (next: SamplingConfig) => void;
}): React.ReactElement {
  const [temperature, setTemperature] = useState(sampling.temperature?.toString() ?? '');
  const [topP, setTopP] = useState(sampling.topP?.toString() ?? '');
  const [topK, setTopK] = useState(sampling.topK?.toString() ?? '');
  const [seed, setSeed] = useState(sampling.seed?.toString() ?? '');
  const [presence, setPresence] = useState(sampling.presencePenalty?.toString() ?? '');
  const [frequency, setFrequency] = useState(sampling.frequencyPenalty?.toString() ?? '');
  const [stop, setStop] = useState((sampling.stop ?? []).join(', '));

  useEffect(() => {
    setTemperature(sampling.temperature?.toString() ?? '');
    setTopP(sampling.topP?.toString() ?? '');
    setTopK(sampling.topK?.toString() ?? '');
    setSeed(sampling.seed?.toString() ?? '');
    setPresence(sampling.presencePenalty?.toString() ?? '');
    setFrequency(sampling.frequencyPenalty?.toString() ?? '');
    setStop((sampling.stop ?? []).join(', '));
  }, [sampling, providerId]);

  const parse = (s: string, min: number, max: number): number | undefined => {
    if (!s.trim()) return undefined;
    const n = Number(s);
    if (!Number.isFinite(n)) return undefined;
    return Math.min(max, Math.max(min, n));
  };

  const parseSeed = (s: string): number | undefined => {
    if (!s.trim()) return undefined;
    const n = Number(s);
    return Number.isFinite(n) && Number.isInteger(n) ? n : undefined;
  };

  const parseStop = (s: string): string[] | undefined => {
    const parts = s
      .split(/[,\n]/)
      .map((x) => x.trim())
      .filter(Boolean);
    return parts.length > 0 ? parts : undefined;
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 6, marginTop: 6 }}>
      <label className="gf-label">
        Temperature (0–2)
        <input
          className="gf-input"
          value={temperature}
          onChange={(e) => setTemperature(e.target.value)}
          placeholder="provider default"
        />
      </label>
      <label className="gf-label">
        Top P (0–1)
        <input className="gf-input" value={topP} onChange={(e) => setTopP(e.target.value)} placeholder="provider default" />
      </label>
      <label className="gf-label">
        Top K (0–200)
        <input className="gf-input" value={topK} onChange={(e) => setTopK(e.target.value)} placeholder="provider default" />
      </label>
      <label className="gf-label">
        Seed
        <input className="gf-input" value={seed} onChange={(e) => setSeed(e.target.value)} placeholder="provider default" />
      </label>
      <label className="gf-label">
        Presence penalty (-2 to 2)
        <input
          className="gf-input"
          value={presence}
          onChange={(e) => setPresence(e.target.value)}
          placeholder="provider default"
        />
      </label>
      <label className="gf-label">
        Frequency penalty (-2 to 2)
        <input
          className="gf-input"
          value={frequency}
          onChange={(e) => setFrequency(e.target.value)}
          placeholder="provider default"
        />
      </label>
      <label className="gf-label">
        Stop sequences (comma-separated)
        <input className="gf-input" value={stop} onChange={(e) => setStop(e.target.value)} placeholder="optional" />
      </label>
      <div className="gf-row" style={{ gap: 8, marginTop: 4 }}>
        <button
          className="gf-btn gf-btn-sm"
          onClick={() =>
            onChange({
              temperature: parse(temperature, 0, 2),
              topP: parse(topP, 0, 1),
              topK: parse(topK, 0, 200),
              seed: parseSeed(seed),
              presencePenalty: parse(presence, -2, 2),
              frequencyPenalty: parse(frequency, -2, 2),
              stop: parseStop(stop),
            })
          }
        >
          Save sampling
        </button>
        <button className="gf-btn gf-btn-sm" onClick={() => onChange({})}>
          Clear
        </button>
      </div>
      <p className="conn-note" style={{ margin: '4px 0 0' }}>
        Applies to every request for this provider. Local GGUF models honor all of these; cloud providers apply the ones
        they support.
      </p>
    </div>
  );
}

export function AgentHarness({ onToast, onNavigate, onOpenModels, variant = 'agent', quickAsk }: Props): React.ReactElement {
  const [uiMode] = useUiMode();
  const [moreMenuOpen, setMoreMenuOpen] = useState(false);
  const moreMenuRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!moreMenuOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMoreMenuOpen(false);
    };
    const onClick = (e: MouseEvent) => {
      if (moreMenuRef.current && !moreMenuRef.current.contains(e.target as Node)) {
        setMoreMenuOpen(false);
      }
    };
    window.addEventListener('keydown', onKey);
    window.addEventListener('mousedown', onClick);
    return () => {
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('mousedown', onClick);
    };
  }, [moreMenuOpen]);
  const isProjects = variant === 'projects';
  const workspaceKey = isProjects ? 'projects' : 'agent';
  const promptKey = isProjects ? 'projects-agent' : 'agent-harness';
  const agentId = isProjects ? 'projects-agent' : 'agent-harness';
  const defaultConvId = isProjects ? 'projects' : 'main';
  const [conversationId, setConversationId] = useState<string>(defaultConvId);
  const [conversations, setConversations] = useState<ConversationSummary[]>([]);
  const [showChats, setShowChats] = useState(false);
  const [chatSearch, setChatSearch] = useState('');
  const [pendingImages, setPendingImages] = useState<Array<{ name: string; mimeType: string; base64: string }>>([]);
  const [previewArtifact, setPreviewArtifact] = useState<PreviewArtifact | null>(null);
  const [autopilot, setAutopilot] = useState<AutopilotMode>('auto_failover');
  const [skills, setSkills] = useState<AgentSkillRow[]>([]);
  const [showSkillsModal, setShowSkillsModal] = useState(false);
  const [skillForm, setSkillForm] = useState<{ id?: string; slug: string; title: string; description: string; prompt_template: string }>({
    slug: '',
    title: '',
    description: '',
    prompt_template: '',
  });
  const [compStatus, setCompStatus] = useState<AgentComputerStatus | null>(null);
  const speechOnRef = useRef(false);
  const speechBufRef = useRef('');
  const streamedSpeechRef = useRef(false);
  const failoverAttemptedRef = useRef(false);
  const lastUserPromptRef = useRef('');
  const handledQuickAskRef = useRef<number>(0);

  const refreshSkills = useCallback(async () => {
    if (!isDesktop()) return;
    try {
      const list = await invoke<AgentSkillRow[]>('skills_list');
      setSkills(list ?? []);
    } catch {
      /* ignore */
    }
  }, []);

  const refreshComputerStatus = useCallback(async () => {
    if (!isDesktop()) return;
    try {
      setCompStatus(await invoke<AgentComputerStatus>('computer_status'));
    } catch {
      setCompStatus(null);
    }
  }, []);

  useEffect(() => {
    void refreshSkills();
    void refreshComputerStatus();
    void getSpeechEnabled().then((on) => {
      speechOnRef.current = on;
    });
  }, [refreshSkills, refreshComputerStatus]);
  const [tab, setTab] = useState<'chat' | 'memory'>('chat');
  const [providers, setProviders] = useState<ProviderSummary[]>([]);
  const [providerId, setProviderId] = useState('');
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [modelId, setModelId] = useState('');
  const [thread, setThreadState] = useState<ThreadMsg[]>([]);
  const [trace, setTrace] = useState<TraceEntry[]>([]);
  const [showTrace, setShowTrace] = useState(false);
  const [input, setInput] = useState('');
  const [running, setRunning] = useState(false);
  const [toolActive, setToolActive] = useState(false);
  const dirtySaveRef = useRef(false);
  const reactionsRef = useRef<Record<string, Record<string, number>>>({});
  const [pendingApproval, setPendingApproval] = useState<PendingGate | null>(null);
  const [pendingQuestion, setPendingQuestion] = useState<PendingQuestion | null>(null);
  /** Read-only tools are auto-approved by default (writes/commands/money
   *  always ask). Toggle lives in the agent settings. */
  const [autoAllowReads, setAutoAllowReads] = useState(true);

  useEffect(() => {
    void invoke<boolean | null>('settings_get', { key: 'agent.auto_allow_reads' })
      .then((v) => {
        if (typeof v === 'boolean') setAutoAllowReads(v);
      })
      .catch(() => undefined);
  }, []);

  // Restore a decision that was still pending when this surface unmounted
  // (switching tabs or restarting destroys in-memory state; the loop already
  // ended, so the gate must come back or the conversation is stranded).
  useEffect(() => {
    if (!isDesktop()) return;
    void invoke<PersistedGate | null>('settings_get', { key: GATE_SETTINGS_KEY })
      .then((g) => {
        if (!g || g.agentId !== agentId) return;
        markRunning(false);
        setToolActive(false);
        asstFullRef.current = g.prevText || '';
        if (g.kind === 'approval') {
          setPendingApproval({ call: g.call, callId: g.callId, prevText: g.prevText });
        } else {
          setPendingQuestion({
            call: g.call,
            callId: g.callId,
            question: g.question,
            options: g.options ?? [],
            prevText: g.prevText,
            answer: '',
          });
        }
        setTrace((prev) => [
          ...prev,
          { id: `tr-${Date.now()}`, kind: 'gate', label: 'Restored a pending decision', ts: Date.now() },
        ]);
      })
      .catch(() => undefined);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [agentId]);
  const [toolCount, setToolCount] = useState(0);
  const [sessionId, setSessionId] = useState(() => newId('agent'));
  const [suggestToken, setSuggestToken] = useState(0);
  const [gender, setGender] = useState<AvatarGender>('girl');
  const [toolDomains, setToolDomains] = useState<Record<string, string>>({});
  const [agentPrompt, setAgentPrompt] = useState(() =>
    variant === 'projects' ? DEFAULT_CODING_PROMPT : DEFAULT_AGENT_PROMPT,
  );
  const [floating, setFloating] = useState(false);
  const [showAgentSettings, setShowAgentSettings] = useState(false);
  const [sampling, setSampling] = useState<SamplingConfig>({});
  const [replyTo, setReplyTo] = useState<ThreadMsg | null>(null);
  const [reactions, setReactions] = useState<Record<string, Record<string, number>>>({});
  const [showDocUpload, setShowDocUpload] = useState(false);
  const [showPreview, setShowPreview] = useState(false);
  const [docPreview, setDocPreview] = useState<{ name: string; text: string } | null>(null);
  const [showScrollBottom, setShowScrollBottom] = useState(false);

  const cancelRef = useRef<(() => void) | null>(null);
  const threadRef = useRef<ThreadMsg[]>([]);
  const runningRef = useRef(false);
  const setThreadSync = useCallback((updater: React.SetStateAction<ThreadMsg[]>) => {
    const prev = threadRef.current;
    const next =
      typeof updater === 'function'
        ? (updater as (p: ThreadMsg[]) => ThreadMsg[])(prev)
        : updater;
    threadRef.current = next;
    setThreadState(next);
  }, []);
  const markRunning = useCallback((v: boolean) => {
    runningRef.current = v;
    setRunning(v);
  }, []);
  const asstIdRef = useRef<string | null>(null);
  const asstFullRef = useRef('');
  const callArgsRef = useRef(new Map<string, ToolCall>());
  const threadEndRef = useRef<HTMLDivElement | null>(null);
  const threadContainerRef = useRef<HTMLDivElement | null>(null);
  const historyReadyRef = useRef(false);
  const preferredProviderRef = useRef('');
  const preferredModelRef = useRef('');
  const desktop = isDesktop();

  const pushTrace = useCallback((kind: TraceEntry['kind'], label: string, detail?: string) => {
    setTrace((prev) => [...prev.slice(-199), { id: newId('tr'), kind, label, detail, ts: Date.now() }]);
  }, []);

  const loadModels = useCallback(
    async (pid: string) => {
      try {
        const list = await listModels(pid);
        setModels(list ?? []);
        const preferred =
          pid === preferredProviderRef.current ? preferredModelRef.current : '';
        setModelId((prev) =>
          prev && (list ?? []).some((m) => m.model_id === prev)
            ? prev
            : preferred && (list ?? []).some((m) => m.model_id === preferred)
              ? preferred
              : (list[0]?.model_id ?? ''),
        );
      } catch {
        setModels([]);
        setModelId('');
      }
    },
    [],
  );

  const reloadProviders = useCallback(async () => {
    try {
      const list = await getProviders();
      setProviders(list ?? []);
      setProviderId((prev) => {
        if (prev && (list ?? []).some((p) => p.id === prev)) return prev;
        const saved = preferredProviderRef.current;
        if (saved && (list ?? []).some((p) => p.id === saved)) return saved;
        const connected = (list ?? []).find((p) => p.status === 'connected');
        return connected?.id ?? list[0]?.id ?? '';
      });
    } catch {
      setProviders([]);
    }
  }, []);

  useEffect(() => {
    if (!desktop) return;
    void (async () => {
      try {
        const [sp, sm] = await Promise.all([
          invoke<string | null>('settings_get', { key: 'agent.active_provider' }),
          invoke<string | null>('settings_get', { key: 'agent.active_model' }),
        ]);
        if (typeof sp === 'string') preferredProviderRef.current = sp;
        if (typeof sm === 'string') preferredModelRef.current = sm;
      } catch {
        /* first run */
      }
      await reloadProviders();
    })();
    void invoke<Array<{ name: string; domain: string }>>('tool_list')
      .then((defs) => {
        const map: Record<string, string> = {};
        for (const d of defs ?? []) if (d?.name) map[d.name] = d.domain || 'shell';
        setToolDomains(map);
      })
      .catch(() => undefined);
     void invoke<string | null>('settings_get', { key: 'avatar.gender' })
       .then((g) => {
         if (g === 'girl' || g === 'boy') setGender(g);
       })
       .catch(() => undefined);
     const offAvatar = onAvatarChange(() => {
       void getAvatarGender().then(setGender);
     });
     void invoke<string | null>('settings_load_prompts')
        .then((prompts) => {
          const p = (prompts ?? {}) as Record<string, string>;
          if (p[promptKey] && p[promptKey].trim()) {
            setAgentPrompt(p[promptKey]);
          }
        })
        .catch(() => undefined);
     // Load conversations list for this workspace.
     void invoke<ConversationSummary[]>('harness_conversations_list', { workspace: workspaceKey })
       .then((list) => setConversations(list ?? []))
       .catch(() => undefined);
     // Load the persisted thread (SQLite — survives restarts AND model swaps).
     historyReadyRef.current = false;
     void (async () => {
       try {
         let saved = await invoke<ThreadMsg[]>('harness_thread_load', { conversation_id: conversationId });
         // Only migrate legacy agent.thread_history into the Personal Agent 'main' thread (never projects).
         if ((!Array.isArray(saved) || saved.length === 0) && !isProjects && conversationId === 'main') {
           const legacy = await invoke<unknown>('settings_get', { key: 'agent.thread_history' }).catch(() => null);
           if (Array.isArray(legacy) && legacy.length > 0) {
             saved = legacy as ThreadMsg[];
             await invoke('harness_thread_save', { messages: legacy, conversation_id: conversationId }).catch(() => undefined);
           }
           await invoke('settings_set', { key: 'agent.thread_history', value: null }).catch(() => undefined);
         }
         if (Array.isArray(saved) && saved.length > 0) {
           setThreadSync(saved);
           const loadedReactions = saved.reduce((acc, m) => {
             const msgReactions = m.reactions;
             if (msgReactions) acc[m.id] = msgReactions;
             return acc;
           }, {} as Record<string, Record<string, number>>);
           setReactions(loadedReactions);
           reactionsRef.current = loadedReactions;
         } else {
           setThreadSync([]);
           setReactions({});
           reactionsRef.current = {};
         }
       } catch {
         // unreadable history — start fresh
       } finally {
         historyReadyRef.current = true;
       }
     })();
     return () => {
       offAvatar();
     };
    }, [desktop, reloadProviders, promptKey, conversationId, isProjects, workspaceKey]);

  const refreshConversations = useCallback(
    async (query?: string) => {
      if (!desktop) return;
      try {
        const q = (query ?? chatSearch).trim();
        const list = q
          ? await invoke<ConversationSummary[]>('harness_conversation_search', {
              workspace: workspaceKey,
              query: q,
            })
          : await invoke<ConversationSummary[]>('harness_conversations_list', {
              workspace: workspaceKey,
            });
        setConversations(list ?? []);
      } catch {
        /* ignore */
      }
    },
    [desktop, workspaceKey, chatSearch],
  );

  // Persist the model selection so other surfaces (the LAN mobile companion)
  // know which provider/model the desktop is using (Personal Agent only).
  useEffect(() => {
    if (!desktop || !providerId || isProjects) return;
    void invoke('settings_set', { key: 'agent.active_provider', value: providerId }).catch(() => undefined);
  }, [desktop, providerId, isProjects]);

  useEffect(() => {
    if (!desktop || !modelId || isProjects) return;
    void invoke('settings_set', { key: 'agent.active_model', value: modelId }).catch(() => undefined);
  }, [desktop, modelId, isProjects]);

  // Persist the thread (debounced) to SQLite and flush on unmount/switch so
  // switching tabs never drops recent messages.
  useEffect(() => {
    reactionsRef.current = reactions;
    if (!desktop || !historyReadyRef.current) return;
    dirtySaveRef.current = true;
    const serializable = thread.map((m) => ({
      ...m,
      reactions: reactions[m.id],
    }));
    const conv = conversationId;
    const handle = window.setTimeout(() => {
      dirtySaveRef.current = false;
      void invoke('harness_thread_save', { messages: serializable, conversation_id: conv })
        .then(() => void refreshConversations())
        .catch(() => undefined);
    }, 800);
    return () => {
      window.clearTimeout(handle);
      if (dirtySaveRef.current) {
        dirtySaveRef.current = false;
        void invoke('harness_thread_save', { messages: serializable, conversation_id: conv }).catch(() => undefined);
      }
    };
  }, [thread, reactions, desktop, conversationId, refreshConversations]);

  useEffect(() => {
    if (providerId) void loadModels(providerId);
  }, [providerId, loadModels]);

  // Sampling settings are per provider (temperature / top-p / top-k).
  useEffect(() => {
    if (!desktop || !providerId) {
      setSampling({});
      return;
    }
    void invoke<Record<string, unknown> | null>('settings_get', { key: `sampling.${providerId}` })
      .then((v) => {
        if (!v || typeof v !== 'object') {
          setSampling({});
          return;
        }
        const num = (x: unknown): number | undefined =>
          typeof x === 'number' && Number.isFinite(x) ? x : undefined;
        setSampling({
          temperature: num(v.temperature),
          topP: num(v.topP),
          topK: num(v.topK),
          seed: num(v.seed),
          presencePenalty: num(v.presencePenalty),
          frequencyPenalty: num(v.frequencyPenalty),
          stop: Array.isArray(v.stop)
            ? v.stop.filter((x): x is string => typeof x === 'string' && x.length > 0)
            : undefined,
        });
      })
      .catch(() => setSampling({}));
  }, [desktop, providerId]);

  /** Stick-to-bottom: the thread follows the stream unless the user has
   *  deliberately scrolled up to read something. */
  const stickRef = useRef(true);

  const stickToBottom = useCallback((behavior: ScrollBehavior = 'smooth') => {
    const container = threadContainerRef.current;
    if (!container) return;
    stickRef.current = true;
    setShowScrollBottom(false);
    container.scrollTo({ top: container.scrollHeight, behavior });
  }, []);

  useEffect(() => {
    const container = threadContainerRef.current;
    if (!container) return;
    // A freshly mounted (or tab-switched) thread starts at its newest point.
    container.scrollTop = container.scrollHeight;
    stickRef.current = true;
    setShowScrollBottom(false);
    const onScroll = () => {
      const atBottom = container.scrollHeight - container.scrollTop <= container.clientHeight + 40;
      stickRef.current = atBottom;
      setShowScrollBottom(!atBottom);
    };
    container.addEventListener('scroll', onScroll, { passive: true });
    return () => container.removeEventListener('scroll', onScroll);
  }, [tab]);

  // Follow every thread mutation — streaming deltas, activity chips, new
  // messages — on the next frame so content laid out this tick is included.
  // Direct scrollTop assignment (never scrollIntoView) keeps the motion inside
  // this container and cannot fight a queued smooth animation. The old version
  // only re-ran every ~240 characters, so short replies never followed and
  // long ones jumped.
  useEffect(() => {
    if (!stickRef.current) return;
    const id = requestAnimationFrame(() => {
      const container = threadContainerRef.current;
      if (container && stickRef.current) container.scrollTop = container.scrollHeight;
    });
    return () => cancelAnimationFrame(id);
  }, [thread]);

  /** The OPEN panel: every tool the agent has used in this thread, live. */
  const [activityPanel, setActivityPanel] = useState<{ open: boolean; focus?: string }>({ open: false });
  const allActivities = useMemo(
    () => thread.flatMap((m) => (m.activity ?? []).map((a) => ({ item: a, ts: m.ts }))).reverse(),
    [thread],
  );

  const openExternal = useCallback(
    async (url: string) => {
      try {
        const w = window.open(url, '_blank', 'noopener,noreferrer');
        if (w) return;
      } catch {
        /* fall through to copying the link */
      }
      try {
        await copyToClipboard(url);
        onToast('Link copied — paste it into your browser');
      } catch {
        onToast(url);
      }
    },
    [onToast],
  );

  const toChatMessage = (m: ThreadMsg): ChatMessage => ({
    id: m.id,
    role: m.role,
    content: m.text,
    reasoning: m.reasoning,
    modelName: m.modelName,
    createdAt: m.ts,
    artifacts: m.artifacts.length > 0 ? m.artifacts : undefined,
  });

  const transcript = useCallback((): ChatMsg[] => {
    const out: ChatMsg[] = [];
    for (const m of threadRef.current) {
      if (m.role === 'user') out.push({ role: 'user', content: m.text });
      else if (m.role === 'assistant') out.push({ role: 'assistant', content: m.full ?? m.text });
    }
    return out.slice(-12);
  }, []);

  const finishTurn = useCallback(
    (status: string, detail?: string) => {
      markRunning(false);
      setToolActive(false);
      pushTrace('info', `Turn ${status}`, detail);
      if (status === 'done') {
        const t = transcript();
        const pid = providerId;
        const mid = modelId;
        const cid = conversationId;
        void generateSuggestions({ conversationId: cid, providerId: pid, modelId: mid, transcript: t })
          .then(() => setSuggestToken((n) => n + 1))
          .catch(() => undefined);
        void getSpeechEnabled()
          .then((on) => {
            if (!on || streamedSpeechRef.current) return;
            const last = t.filter((m) => m.role === 'assistant').pop();
            if (last?.content.trim()) void speakText(stripToolFences(last.content)).catch(() => undefined);
          })
          .catch(() => undefined);
      }
    },
    [providerId, modelId, conversationId, transcript, pushTrace, markRunning],
  );

  /** Settle an inline activity chip once its tool result arrives. */
  const settleActivity = useCallback(
    (
      callId: string,
      status: ActivityItem['status'],
      detail?: string,
      ms?: number,
      patch?: Partial<ActivityItem>,
    ) => {
      setThreadSync((prev) =>
        prev.map((m) => {
          if (!m.activity?.some((a) => a.id === callId)) return m;
          return {
            ...m,
            activity: m.activity.map((a) =>
              a.id === callId
                ? { ...a, status, detail: detail ?? a.detail, ms: ms ?? a.ms, ...(patch ?? {}) }
                : a,
            ),
          };
        }),
      );
    },
    [],
  );

  const handleEvent = useCallback(
    (e: ToolLoopEvent) => {
      switch (e.type) {
        case 'handshake':
          pushTrace('info', `Handshake — ${e.manifest.available.length} tools available`);
          break;
        case 'assistant_reasoning_delta': {
          const id = asstIdRef.current;
          if (!id) break;
          const chunk = e.delta;
          setThreadSync((prev) =>
            prev.map((m) => (m.id === id ? { ...m, reasoning: (m.reasoning ?? '') + chunk } : m)),
          );
          break;
        }
        case 'assistant_delta': {
          const id = asstIdRef.current;
          if (!id) break;
          asstFullRef.current += e.delta;
          const chunk = e.delta;
          setThreadSync((prev) =>
            prev.map((m) => {
              if (m.id !== id) return m;
              // Replace '(working…)' placeholder cleanly instead of concatenating onto it.
              const base = m.text === '(working…)' ? '' : m.text;
              return { ...m, text: base + chunk, full: (m.full ?? '') + chunk };
            }),
          );
          if (speechOnRef.current) {
            speechBufRef.current += chunk;
            const buf = speechBufRef.current;
            // Stream each completed sentence outside fenced code blocks immediately to Kokoro TTS.
            if (!buf.includes('```')) {
              const m = buf.match(/^([\s\S]+?[.!?])(\s+)([\s\S]*)$/);
              if (m && m[1].trim().length >= 16) {
                streamedSpeechRef.current = true;
                enqueueSpeechSentence(m[1].trim());
                speechBufRef.current = m[3];
              }
            }
          }
          break;
        }
        case 'assistant_done': {
          const id = asstIdRef.current;
          asstFullRef.current = e.text;
          if (id) {
            const turnClean = stripToolFences(e.text);
            setThreadSync((prev) =>
              prev.map((m) => {
                if (m.id !== id) return m;
                const display = turnClean || (m.text && m.text !== '(working…)' ? m.text : '(working…)');
                return {
                  ...m,
                  text: display,
                  full: e.text,
                  reasoning: e.reasoning ?? m.reasoning,
                };
              }),
            );
          }
          break;
        }
        case 'tool_call':
          callArgsRef.current.set(e.callId, e.call);
          setToolActive(true);
          setToolCount((n) => n + 1);
          pushTrace('tool_call', e.call.tool, JSON.stringify(e.call.args).slice(0, 500));
          // Inline activity chip + the italic "what is happening" line.
          if (asstIdRef.current) {
            const target = asstIdRef.current;
            const d = describeActivity(e.call.tool, e.call.args);
            const item: ActivityItem = {
              id: e.callId,
              tool: e.call.tool,
              label: d.label,
              service: d.service,
              status: 'running',
              args: capArgs(e.call.args),
            };
            setThreadSync((prev) =>
              prev.map((m) => (m.id === target ? { ...m, activity: [...(m.activity ?? []), item] } : m)),
            );
          }
          if ((e.call.tool === 'media.generate_image' || e.call.tool === 'media.generate_video') && asstIdRef.current) {
            const id = asstIdRef.current;
            const kind: 'image' | 'video' = e.call.tool === 'media.generate_video' ? 'video' : 'image';
            setThreadSync((prev) =>
              prev.map((m) => (m.id === id ? { ...m, media: [...m.media, { kind, path: '' }] } : m)),
            );
          }
          break;
        case 'tool_result': {
          setToolActive(false);
          const r = e.result;
          settleActivity(
            e.callId,
            r.ok ? 'ok' : 'failed',
            r.ok ? undefined : (r.error ?? undefined),
            r.duration_ms,
            r.ok
              ? { result: previewResult(r.output), url: extractUrl(r.output) }
              : undefined,
          );
          pushTrace('tool_result', `${r.tool} — ${r.ok ? 'ok' : `FAILED [${r.code}]`} (${r.duration_ms}ms)`, r.ok ? undefined : (r.error ?? undefined));
          const media = extractMedia(r.tool, r.ok ? r.output : null);
          const artifact = extractArtifact(r.ok ? r.output : null);
          const isMediaTool = r.tool === 'media.generate_image' || r.tool === 'media.generate_video';
          if ((media || artifact) && asstIdRef.current) {
            const id = asstIdRef.current;
            setThreadSync((prev) =>
              prev.map((m) => {
                if (m.id !== id) return m;
                let nextMedia = m.media;
                if (media) {
                  // Replace the "Generating…" placeholder when one exists.
                  const idx = m.media.findIndex((x) => !x.path && !x.url);
                  nextMedia =
                    idx >= 0 ? m.media.map((x, i) => (i === idx ? media : x)) : [...m.media, media];
                }
                return {
                  ...m,
                  media: nextMedia,
                  artifacts: artifact ? [...m.artifacts, artifact] : m.artifacts,
                };
              }),
            );
          } else if (isMediaTool && !r.ok && asstIdRef.current) {
            // Failed/denied media call: remove the stuck "Generating…" card.
            const id = asstIdRef.current;
            setThreadSync((prev) =>
              prev.map((m) =>
                m.id === id ? { ...m, media: m.media.filter((x) => x.path || x.url) } : m,
              ),
            );
          }
          if (r.needs_approval) {
            const call = callArgsRef.current.get(e.callId);
            settleActivity(e.callId, 'blocked', r.error ?? 'waiting for your approval');
            if (call) {
              if (autoAllowReads && READ_TOOLS.has(call.tool)) {
                // Reads run without interrupting the flow; visible in the trace
                // and the inline chip, and switchable in the agent settings.
                pushTrace(
                  'gate',
                  `Auto-approved read: ${call.tool}`,
                  'Read-only tools are auto-approved — turn this off in the agent settings',
                );
                approveGateRef.current?.(call, e.callId, true);
              } else {
                const gate: PendingGate = { call, callId: e.callId, prevText: asstFullRef.current };
                setPendingApproval(gate);
                void invoke('settings_set', {
                  key: GATE_SETTINGS_KEY,
                  value: { kind: 'approval', agentId, ...gate },
                }).catch(() => undefined);
                onToast(`Approval needed — ${describeTool(call.tool)} (waiting above the message box)`);
              }
            }
          }
          if (r.needs_user) {
            const call = callArgsRef.current.get(e.callId);
            let question = 'Input needed';
            let options: string[] = [];
            try {
              const o = typeof r.output === 'string' ? JSON.parse(r.output) : r.output;
              if (o && typeof o === 'object') {
                const rec = o as Record<string, unknown>;
                if (typeof rec.question === 'string') question = rec.question;
                if (Array.isArray(rec.options)) options = rec.options.filter((x): x is string => typeof x === 'string');
              }
            } catch {
              /* keep defaults */
            }
            if (call) {
              const gate: PendingQuestion = {
                call,
                callId: e.callId,
                question,
                options,
                prevText: asstFullRef.current,
                answer: '',
              };
              setPendingQuestion(gate);
              void invoke('settings_set', {
                key: GATE_SETTINGS_KEY,
                value: { kind: 'question', agentId, ...gate },
              }).catch(() => undefined);
              onToast(question);
            }
          }
          break;
        }
        case 'loop_end':
          void invoke('crash_state_clear').catch(() => undefined);
          if (e.status === 'approval_required' || e.status === 'user_input_required') {
            markRunning(false);
            setToolActive(false);
            pushTrace('gate', `Waiting on you — ${e.status}`, e.detail);
          } else if (e.status === 'cancelled') {
            markRunning(false);
            setToolActive(false);
            pushTrace('info', 'Stopped by user', e.detail);
          } else if (e.status === 'error') {
            markRunning(false);
            setToolActive(false);
            // Automatic failover in Auto Failover / Smart Hybrid mode: try next connected provider once.
            const canFailover =
              (autopilot === 'auto_failover' || autopilot === 'smart_hybrid') &&
              !failoverAttemptedRef.current &&
              lastUserPromptRef.current.trim().length > 0;
            const fallbackProv = canFailover
              ? providers.find((p) => p.id !== providerId && (p.status === 'connected' || isLocalProvider(p)))
              : undefined;
            if (fallbackProv) {
              failoverAttemptedRef.current = true;
              onToast(`Primary provider failed — failing over to ${fallbackProv.name}`);
              void listModels(fallbackProv.id)
                .then((ms) => {
                  const nextModel = ms[0]?.model_id;
                  if (!nextModel) throw new Error('no models on fallback provider');
                  setProviderId(fallbackProv.id);
                  setModelId(nextModel);
                  pushTrace('info', `Autopilot failover → ${fallbackProv.name}/${nextModel}`, e.detail);
                  const retryText = lastUserPromptRef.current;
                  window.setTimeout(() => {
                    startLoopRef.current?.(retryText, { resume: true, resumeNote: `Failover to ${fallbackProv.name}` });
                  }, 120);
                })
                .catch(() => {
                  setThreadSync((prev) => [
                    ...prev,
                    { id: newId('sys'), role: 'system', text: `Loop error: ${e.detail ?? 'unknown'}`, media: [], artifacts: [], ts: Date.now() },
                  ]);
                });
            } else {
              setThreadSync((prev) => [...prev, { id: newId('sys'), role: 'system', text: `Loop error: ${e.detail ?? 'unknown'}`, media: [], artifacts: [], ts: Date.now() }]);
              pushTrace('info', 'Turn error', e.detail);
            }
          } else {
            if (speechOnRef.current && streamedSpeechRef.current && speechBufRef.current.trim()) {
              enqueueSpeechSentence(speechBufRef.current.trim());
              speechBufRef.current = '';
            }
            finishTurn(e.status, e.detail);
          }
          break;
      }
    },
    [finishTurn, pushTrace, settleActivity, autoAllowReads, markRunning, agentId, onToast],
  );

  /** Token-budgeted transcript for model context — model-agnostic by design.
   *  Uses the Phase 6 context engine (compression, relevance ranking + budget,
   *  head/tail-preserving truncation). */
  const buildHistory = useCallback((query?: string): ChatMsg[] => {
    const budgetTokens = 30_000; // ≈120k chars — safe headroom for cloud + local models
    const items: Array<{ index: number; role: 'assistant' | 'user'; content: string }> = [];
    const current = threadRef.current;
    for (let i = 0; i < current.length; i += 1) {
      const m = current[i];
      if (m.role === 'system') continue;
      let content = compressText(m.text);
      if (m.attachText) {
        // Truncate large attached documents BEFORE fitToBudget so a >30k-token
        // PDF/DOCX is condensed rather than silently dropped from context.
        content += `\n\n[Attached document: ${m.attachName ?? 'file'}]\n${truncatePreserve(m.attachText, 14_000)}`;
      }
      if (!content.trim()) continue;
      items.push({ index: i, role: m.role === 'assistant' ? 'assistant' : 'user', content: truncatePreserve(content, 16_000) });
    }
    const newestFirst = [...items].reverse();
    const fit = fitToBudget(newestFirst, budgetTokens, query ?? '', (it) => it.content);
    return fit.kept
      .sort((a, b) => a.index - b.index)
      .map((it) => ({
        role: it.role,
        content: it.content,
      }));
  }, []);

  const startLoopRef = useRef<((u: string, o?: { resume?: boolean; resumeNote?: string; replyToId?: string }) => void) | null>(null);

  const startLoop = useCallback(
    (userText: string, opts?: { resume?: boolean; resumeNote?: string; replyToId?: string }) => {
      if (runningRef.current) return;
      if (!desktop) {
        onToast('Desktop Capability Required');
        return;
      }
      if (!providerId || !modelId) {
        onToast('Connect a provider first — open the Model & API Hub');
        return;
      }
      // Privacy / Hybrid routing: keep sensitive/local prompts on a local GGUF/Ollama model when configured.
      let chosenProviderId = providerId;
      let chosenModelId = modelId;
      if (!opts?.resume && (autopilot === 'privacy_local' || (autopilot === 'smart_hybrid' && SENSITIVE_RE.test(userText)))) {
        const curProv = providers.find((p) => p.id === providerId);
        if (!isLocalProvider(curProv)) {
          const localProv = providers.find((p) => isLocalProvider(p) && p.status === 'connected');
          if (localProv) {
            chosenProviderId = localProv.id;
            onToast(`Privacy Autopilot routed this prompt locally (${localProv.name})`);
          }
        }
      }
      if (!opts?.resume) {
        failoverAttemptedRef.current = false;
        lastUserPromptRef.current = userText;
      }
      speechBufRef.current = '';
      streamedSpeechRef.current = false;
      void getSpeechEnabled().then((on) => {
        speechOnRef.current = on;
      });
      stopSpeech();
      markRunning(true);
      setPendingApproval(null);
      asstFullRef.current = '';
      const history = buildHistory(userText);
      const currentIsLocal = isLocalProvider(providers.find((p) => p.id === chosenProviderId));
      const attachedImages: ImageAttachment[] = !opts?.resume
        ? pendingImages.map((img) => ({ mimeType: img.mimeType, base64: img.base64 }))
        : [];
      if (attachedImages.length > 0) setPendingImages([]);
      if (!opts?.resume) {
        const uid = newId('u');
        const aid = newId('a');
        asstIdRef.current = aid;
        setThreadSync((prev) => [
          ...prev,
          { id: uid, role: 'user', text: userText, media: [], artifacts: [], ts: Date.now(), replyTo: opts?.replyToId },
          { id: aid, role: 'assistant', text: '', full: '', isLocal: currentIsLocal, media: [], artifacts: [], modelName: chosenModelId, ts: Date.now() },
        ]);
      } else {
        const aid = newId('a');
        asstIdRef.current = aid;
        setThreadSync((prev) => [...prev, { id: aid, role: 'assistant', text: '', full: '', isLocal: currentIsLocal, media: [], artifacts: [], modelName: chosenModelId, ts: Date.now() }]);
        pushTrace('info', 'Resuming loop', opts.resumeNote);
      }
      if (desktop) {
        void saveRecoveryPoint({
          section: isProjects ? 'projects' : 'agent',
          conversationId,
          userText: userText.slice(0, 4000),
          at: Date.now(),
        }).catch(() => undefined);
      }
      const launch = (pid: string, mid: string) => {
        const handle = runToolLoop({
          providerId: pid,
          modelId: mid,
          systemPrompt: agentPrompt,
          sessionId,
          agentId,
          maxTurns: 12,
          history,
          params: {
            temperature: sampling.temperature,
            topP: sampling.topP,
            topK: sampling.topK,
            seed: sampling.seed,
            presencePenalty: sampling.presencePenalty,
            frequencyPenalty: sampling.frequencyPenalty,
            stop: sampling.stop,
          },
          userMessage: userText,
          userImages: attachedImages.length > 0 ? attachedImages : undefined,
          onEvent: handleEvent,
        });
        cancelRef.current = handle.cancel;
      };
      if (chosenProviderId !== providerId) {
        void listModels(chosenProviderId)
          .then((ms) => {
            const lm = ms[0]?.model_id ?? chosenModelId;
            launch(chosenProviderId, lm);
          })
          .catch(() => launch(providerId, modelId));
      } else {
        launch(chosenProviderId, chosenModelId);
      }
    },
    [desktop, providerId, modelId, providers, pendingImages, sessionId, handleEvent, onToast, pushTrace, buildHistory, sampling, agentId, markRunning, agentPrompt, isProjects, conversationId, autopilot],
  );
  startLoopRef.current = startLoop;

  // Handle incoming Quick Ask payloads (Ctrl+Shift+Space / tray Quick Ask).
  useEffect(() => {
    if (!quickAsk || quickAsk.nonce === handledQuickAskRef.current) return;
    handledQuickAskRef.current = quickAsk.nonce;
    if (quickAsk.image) {
      setPendingImages((prev) => [
        ...prev,
        {
          name: quickAsk.image!.name,
          mimeType: quickAsk.image!.mime,
          base64: quickAsk.image!.data_base64,
        },
      ]);
    }
    setTab('chat');
    if (providerId && modelId && !runningRef.current) {
      window.setTimeout(() => startLoopRef.current?.(quickAsk.prompt), 60);
    } else {
      setInput(quickAsk.prompt);
    }
  }, [quickAsk, providerId, modelId]);

  const send = useCallback(
    (text: string) => {
      const t = text.trim();
      if (!t || runningRef.current || pendingApproval || pendingQuestion) return;
      setInput('');
      setReplyTo(null);
      startLoop(t);
    },
    [pendingApproval, pendingQuestion, startLoop],
  );

  const sendWithReply = useCallback(
    (text: string) => {
      const t = text.trim();
      if (!t || runningRef.current || pendingApproval || pendingQuestion) return;
      setInput('');
      const prefix = replyTo ? `↳ Re: ${replyTo.text.slice(0, 200)}\n\n` : '';
      const replyId = replyTo?.id;
      setReplyTo(null);
      // Sending is an act of intent: snap back to the bottom and follow.
      stickToBottom('smooth');
      startLoop(`${prefix}${t}`, replyId ? { replyToId: replyId } : undefined);
    },
    [pendingApproval, pendingQuestion, replyTo, startLoop, stickToBottom],
  );

  /** Artifact answers (polls/checklists) flow back into the loop as user input. */
  const handleArtifactSubmit = useCallback(
    (message: ChatMessage, artifact: Artifact, values: Record<string, unknown>) => {
      void message;
      const label = artifact.title || artifact.kind;
      const answer = String(values.value ?? '').trim();
      if (!answer) return;
      pushTrace('info', `Artifact answered — ${label}`, answer.slice(0, 200));
      startLoop(`[${artifact.kind} answer — ${label}]: ${answer}`);
    },
    [pushTrace, startLoop],
  );

  const saveAgentPrompt = useCallback(
    async (text: string) => {
      const fallback = isProjects ? DEFAULT_CODING_PROMPT : DEFAULT_AGENT_PROMPT;
      const trimmed = text.trim() || fallback;
      setAgentPrompt(trimmed);
      try {
        let prompts: Record<string, string> = {};
        try {
          prompts = (await invoke<Record<string, string>>('settings_load_prompts')) ?? {};
        } catch {
          prompts = {};
        }
        prompts[promptKey] = trimmed;
        await invoke('settings_save_prompts', { prompts });
        onToast('Agent prompt saved');
      } catch (e) {
        onToast(e instanceof Error ? e.message : String(e));
      }
    },
    [onToast, promptKey, isProjects],
  );

  const applySampling = useCallback(
    async (next: SamplingConfig) => {
      setSampling(next);
      if (!providerId) return;
      try {
        await invoke('settings_set', { key: `sampling.${providerId}`, value: next });
        onToast('Sampling settings saved');
      } catch (e) {
        onToast(e instanceof Error ? e.message : String(e));
      }
    },
    [providerId, onToast],
  );

  const readFileBase64 = useCallback((file: File): Promise<string> => {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onerror = () => reject(new Error(`could not read ${file.name}`));
      reader.onload = () => {
        const result = String(reader.result ?? '');
        const comma = result.indexOf(',');
        if (comma < 0) {
          reject(new Error(`could not read ${file.name}`));
          return;
        }
        resolve(result.slice(comma + 1));
      };
      reader.readAsDataURL(file);
    });
  }, []);

  const isImageFile = (file: File): boolean =>
    file.type.startsWith('image/') ||
    ['jpg', 'jpeg', 'png', 'gif', 'webp', 'bmp'].includes(
      (file.name.split('.').pop() ?? '').toLowerCase(),
    );

  const handleFileUpload = useCallback(
    async (files: FileList | null, icon: string) => {
      if (!files || files.length === 0) return;
      const toProcess = Array.from(files).slice(0, 20);
      setShowDocUpload(false);
      let attached = 0;

      for (const file of toProcess) {
        if (file.size > 25 * 1024 * 1024) {
          onToast(`${file.name} is too large (25 MB limit)`);
          continue;
        }
        const id = newId('attach');
        try {
          const b64 = await readFileBase64(file);
          if (isImageFile(file)) {
            const saved = await invoke<{ path: string }>('upload_save_b64', {
              name: file.name,
              data_b64: b64,
            });
            const mimeType = file.type && file.type.startsWith('image/') ? file.type : 'image/png';
            setPendingImages((prev) => [...prev.slice(-7), { name: file.name, mimeType, base64: b64 }]);
            setThreadSync((prev) => [
              ...prev,
              {
                id,
                role: 'user',
                text: `📎 Attached ${icon}: ${file.name} (queued for vision)`,
                media: [{ kind: 'image', path: saved.path }],
                artifacts: [],
                ts: Date.now(),
              },
            ]);
          } else {
            const extracted = await invoke<{ chars: number; truncated: boolean; text: string }>(
              'document_extract_upload',
              { name: file.name, data_b64: b64 },
            );
            const text = (extracted.text ?? '').trim();
            setThreadSync((prev) => [
              ...prev,
              {
                id,
                role: 'user',
                text: text
                  ? `📎 Attached ${icon}: ${file.name} — ${extracted.chars.toLocaleString()} chars read${extracted.truncated ? ' (truncated)' : ''}`
                  : `📎 Attached ${icon}: ${file.name} — no extractable text`,
                media: [],
                artifacts: [],
                ts: Date.now(),
                attachName: file.name,
                attachText: text || undefined,
              },
            ]);
            if (text && text.length < 20_000) {
              setDocPreview({ name: file.name, text });
              setShowPreview(true);
            }
          }
          attached += 1;
        } catch (err) {
          onToast(`${file.name}: ${err instanceof Error ? err.message : String(err)}`);
        }
      }

      if (attached > 0) {
        onToast(`${attached} file(s) attached — their text is sent with your next message`);
      }
    },
    [onToast, readFileBase64],
  );

  const resumeLoop = useCallback(
    (note: string) => {
      const prevText = asstFullRef.current || '(no assistant text yet)';
      startLoop(`[Continuing from where you left off]\n\nLast assistant message:\n${prevText}\n\n${note}\n\nContinue.`, {
        resume: true,
        resumeNote: note.slice(0, 200),
      });
    },
    [startLoop],
  );

  /** Approve one gate using a tool-scoped one-shot temporal permission grant
   *  (`perm_grant` with duration='once'). Avoids unlocking the whole domain
   *  and works reliably alongside Permission Center temporal rules. */
  const approveGate = useCallback(
    async (call: ToolCall, callId: string, viaAuto = false) => {
      void invoke('settings_set', { key: GATE_SETTINGS_KEY, value: null }).catch(() => undefined);
      settleActivity(callId, 'running');
      const domain =
        toolDomains[call.tool] ??
        (call.tool.includes('.') && !call.tool.startsWith('media.') && !call.tool.startsWith('user.')
          ? 'mcp'
          : 'shell');
      markRunning(true);
      let grantId: string | null = null;
      try {
        const g = await invoke<{ id: string }>('perm_grant', {
          tool: call.tool,
          domain,
          level: 'always_allow',
          duration: 'once',
          metadata: JSON.stringify({ callId, agentId, grantedBy: viaAuto ? 'auto_read' : 'user' }),
        });
        grantId = g?.id ?? null;
      } catch (e) {
        markRunning(false);
        settleActivity(callId, 'failed', 'could not open the permission gate');
        onToast(`Approval failed: ${e instanceof Error ? e.message : String(e)}`);
        return;
      }
      let result: ToolExecResult;
      try {
        result = await invoke<ToolExecResult>('tool_execute', {
          tool: call.tool,
          args_json: JSON.stringify(call.args),
          agent_id: agentId,
          session_id: sessionId,
        });
      } catch (e) {
        result = {
          ok: false,
          output: null,
          error: e instanceof Error ? e.message : String(e),
          duration_ms: 0,
          needs_approval: false,
          needs_user: false,
          tool: call.tool,
          code: 'exec_error',
          executed_at: new Date().toISOString(),
        };
      } finally {
        if (grantId) {
          void invoke('perm_revoke', { grant_id: grantId }).catch(() => undefined);
        }
        markRunning(false);
      }
      settleActivity(
        callId,
        result.ok ? 'ok' : 'failed',
        result.ok ? undefined : (result.error ?? undefined),
        result.duration_ms,
        result.ok ? { result: previewResult(result.output), url: extractUrl(result.output) } : undefined,
      );
      pushTrace(
        'tool_result',
        `${call.tool} — ${viaAuto ? 'auto-approved read' : 'approved'}, executed (${result.duration_ms}ms)`,
        result.ok ? undefined : (result.error ?? undefined),
      );
      const media = extractMedia(call.tool, result.ok ? result.output : null);
      const artifact = extractArtifact(result.ok ? result.output : null);
      const isMediaTool = call.tool === 'media.generate_image' || call.tool === 'media.generate_video';
      if ((media || artifact) && asstIdRef.current) {
        const id = asstIdRef.current;
        setThreadSync((prev) =>
          prev.map((m) => {
            if (m.id !== id) return m;
            let nextMedia = m.media;
            if (media) {
              const idx = m.media.findIndex((x) => !x.path && !x.url);
              nextMedia =
                idx >= 0 ? m.media.map((x, i) => (i === idx ? media : x)) : [...m.media, media];
            }
            return {
              ...m,
              media: nextMedia,
              artifacts: artifact ? [...m.artifacts, artifact] : m.artifacts,
            };
          }),
        );
      } else if (isMediaTool && !result.ok && asstIdRef.current) {
        const id = asstIdRef.current;
        setThreadSync((prev) =>
          prev.map((m) =>
            m.id === id ? { ...m, media: m.media.filter((x) => x.path || x.url) } : m,
          ),
        );
      }
      resumeLoop(
        `You ${viaAuto ? 'auto-' : ''}approved and executed ${call.tool}. TOOL RESULT [${call.tool}]:\n${JSON.stringify(result)}`,
      );
    },
    [toolDomains, sessionId, agentId, onToast, pushTrace, resumeLoop, settleActivity],
  );

  const approvePending = useCallback(() => {
    if (!pendingApproval) return;
    const { call, callId, prevText } = pendingApproval;
    if (prevText) asstFullRef.current = prevText;
    setPendingApproval(null);
    void approveGate(call, callId);
  }, [pendingApproval, approveGate]);

  /** handleEvent runs before approveGate is created; route through a ref so
   *  the auto-approve path can call it without a hook-order hazard. */
  const approveGateRef = useRef<typeof approveGate | null>(null);
  useEffect(() => {
    approveGateRef.current = approveGate;
  }, [approveGate]);

  /** One-click durable grant: "always allow this tool" via the temporal
   *  permission system (revocable in the Permission Center), then run it. */
  const allowAlways = useCallback(async () => {
    if (!pendingApproval) return;
    const { call, callId, prevText } = pendingApproval;
    if (prevText) asstFullRef.current = prevText;
    const domain =
      toolDomains[call.tool] ??
      (call.tool.includes('.') && !call.tool.startsWith('media.') && !call.tool.startsWith('user.')
        ? 'mcp'
        : 'shell');
    try {
      await invoke('perm_grant', {
        domain,
        tool: call.tool,
        level: 'always_allow',
        duration: 'forever',
        metadata: null,
      });
      pushTrace('gate', `Granted “${call.tool}” permanently`, 'Revoke any time in the Permission Center');
    } catch (e) {
      onToast(`Could not grant: ${e instanceof Error ? e.message : String(e)}`);
      return;
    }
    setPendingApproval(null);
    void approveGate(call, callId);
  }, [pendingApproval, toolDomains, approveGate, pushTrace, onToast]);

  const denyPending = useCallback(() => {
    if (!pendingApproval) return;
    const { call, callId, prevText } = pendingApproval;
    if (prevText) asstFullRef.current = prevText;
    setPendingApproval(null);
    void invoke('settings_set', { key: GATE_SETTINGS_KEY, value: null }).catch(() => undefined);
    settleActivity(callId, 'failed', 'denied by you');
    pushTrace('gate', `Denied ${call.tool} by user`);
    resumeLoop(`The user DENIED the pending ${call.tool} call. Do not retry it — work around it or explain what you need instead.`);
  }, [pendingApproval, pushTrace, resumeLoop, settleActivity]);

  const answerPending = useCallback(() => {
    if (!pendingQuestion || !pendingQuestion.answer.trim()) return;
    const { call, callId, answer, prevText } = pendingQuestion;
    if (prevText) asstFullRef.current = prevText;
    setPendingQuestion(null);
    void invoke('settings_set', { key: GATE_SETTINGS_KEY, value: null }).catch(() => undefined);
    settleActivity(callId, 'ok', 'answered');
    pushTrace('info', `Answered ${call.tool}`, answer.slice(0, 200));
    resumeLoop(`ANSWER [${call.tool}]: ${answer.trim()}`);
  }, [pendingQuestion, pushTrace, resumeLoop, settleActivity]);

  const dismissPendingQuestion = useCallback(() => {
    if (!pendingQuestion) return;
    const { callId, call } = pendingQuestion;
    setPendingQuestion(null);
    void invoke('settings_set', { key: GATE_SETTINGS_KEY, value: null }).catch(() => undefined);
    settleActivity(callId, 'blocked', 'dismissed by user');
    pushTrace('info', `Dismissed question (${call.tool})`);
  }, [pendingQuestion, pushTrace, settleActivity]);

  const stop = useCallback(() => {
    cancelRef.current?.();
    cancelRef.current = null;
    markRunning(false);
    setToolActive(false);
    pushTrace('info', 'Stopped by user');
  }, [pushTrace, markRunning]);

  const createConversation = useCallback(async () => {
    cancelRef.current?.();
    cancelRef.current = null;
    markRunning(false);
    setToolActive(false);
    setPendingApproval(null);
    setPendingQuestion(null);
    setPendingImages([]);
    setTrace([]);
    setToolCount(0);
    asstIdRef.current = null;
    asstFullRef.current = '';
    callArgsRef.current.clear();
    setSessionId(newId('agent'));
    setSuggestToken((t) => t + 1);
    if (desktop) {
      try {
        const created = await invoke<ConversationSummary>('harness_conversation_create', {
          workspace: workspaceKey,
          title: 'New chat',
        });
        setConversationId(created.id);
        setThreadSync([]);
        setReactions({});
        await refreshConversations();
        void invoke('settings_set', { key: GATE_SETTINGS_KEY, value: null }).catch(() => undefined);
        return;
      } catch {
        /* fall back to clearing current thread */
      }
      void invoke('harness_thread_clear', { conversation_id: conversationId }).catch(() => undefined);
      void invoke('suggestions_clear', { conversation_id: conversationId }).catch(() => undefined);
      void invoke('settings_set', { key: GATE_SETTINGS_KEY, value: null }).catch(() => undefined);
    }
    setThreadSync([]);
    setReactions({});
  }, [desktop, workspaceKey, conversationId, markRunning, refreshConversations]);

  const newChat = useCallback(() => {
    void createConversation();
  }, [createConversation]);

  const deleteConversation = useCallback(
    async (id: string) => {
      if (!window.confirm('Delete this conversation and its messages?')) return;
      try {
        await invoke('harness_conversation_delete', { conversation_id: id });
        const remaining = conversations.filter((c) => c.id !== id);
        setConversations(remaining);
        if (id === conversationId) {
          if (remaining.length > 0) {
            setConversationId(remaining[0].id);
          } else {
            await createConversation();
          }
        }
        onToast('Conversation deleted');
      } catch (e) {
        onToast(e instanceof Error ? e.message : String(e));
      }
    },
    [conversations, conversationId, createConversation, onToast],
  );

  const renameConversation = useCallback(
    async (c: ConversationSummary) => {
      const next = window.prompt('Rename conversation:', c.title);
      if (!next || !next.trim() || next.trim() === c.title) return;
      try {
        await invoke('harness_conversation_rename', {
          conversation_id: c.id,
          title: next.trim(),
          pinned: c.pinned,
        });
        await refreshConversations();
      } catch (e) {
        onToast(e instanceof Error ? e.message : String(e));
      }
    },
    [refreshConversations, onToast],
  );

  // Escape closes non-critical agent overlays cleanly.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return;
      if (showDocUpload) setShowDocUpload(false);
      else if (showPreview) setShowPreview(false);
      else if (activityPanel.open) setActivityPanel({ open: false });
      else if (showAgentSettings) setShowAgentSettings(false);
      else if (showChats) setShowChats(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [showDocUpload, showPreview, activityPanel.open, showAgentSettings, showChats]);

  useEffect(() => () => cancelRef.current?.(), []);

  const activity: AvatarActivity = !running ? 'idle' : toolActive ? 'waiting' : 'typing';
  const modelLabel = models.find((m) => m.model_id === modelId)?.model_id ?? modelId;

  if (!desktop) {
    return (
      <div className="agent-harness">
        <div className="gf-pwa-notice">
          The Personal Agent needs the desktop app: tools, keyring, and model calls are native capabilities.{' '}
          <strong>Desktop Capability Required.</strong>
        </div>
      </div>
    );
  }

  return (
    <div className="agent-harness">
      <div className="agent-tabs" role="tablist" aria-label="Personal agent views">
        <button role="tab" aria-selected={tab === 'chat'} className={tab === 'chat' ? 'active' : ''} onClick={() => setTab('chat')}>
          Agent Chat
        </button>
        <button role="tab" aria-selected={tab === 'memory'} className={tab === 'memory' ? 'active' : ''} onClick={() => setTab('memory')}>
          Memory & Research
        </button>
      </div>

      {tab === 'memory' ? (
        <div className="agent-fill">
          <MemoryTabs />
        </div>
      ) : (
        <FloatingShell floating={floating} onClose={() => setFloating(false)} title="Agent chat" storageKey={variant}>
          <div className="agent-head">
            <AvatarStatus gender={gender} activity={activity} size={56} title="Your personal agent" />
            <div className="agent-selects">
              <label className="gf-label">
                Provider
                <select className="gf-select" value={providerId} onChange={(e) => setProviderId(e.target.value)} disabled={running}>
                  {providers.length === 0 && <option value="">No providers</option>}
                  {providers.map((p) => (
                    <option key={p.id} value={p.id}>
                      {p.name} — {p.status}
                    </option>
                  ))}
                </select>
              </label>
              <label className="gf-label">
                Model
                <select className="gf-select" value={modelId} onChange={(e) => setModelId(e.target.value)} disabled={running}>
                  {models.length === 0 && <option value="">No models</option>}
                  {models.map((m) => (
                    <option key={m.id} value={m.model_id}>
                      {m.name || m.model_id}
                    </option>
                  ))}
                </select>
              </label>
            </div>
            <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap', position: 'relative' }} ref={moreMenuRef}>
              <button
                className={`gf-icon-btn ${showChats ? 'active' : ''}`}
                onClick={() => {
                  setShowChats((s) => !s);
                  void refreshConversations();
                }}
                title="Browse, search, rename, or delete conversations"
              >
                Chats ({conversations.length})
              </button>
              <button className="gf-icon-btn" onClick={newChat} title="Start a new conversation">
                + New chat
              </button>
              {uiMode === 'pro' && (
                <>
                  <select
                    className="gf-select"
                    style={{ width: 'auto', fontSize: 12, padding: '2px 6px' }}
                    value={autopilot}
                    onChange={(e) => setAutopilot(e.target.value as AutopilotMode)}
                    title="Routing Autopilot"
                  >
                    <option value="auto_failover">Autopilot: Failover</option>
                    <option value="smart_hybrid">Autopilot: Hybrid</option>
                    <option value="privacy_local">Autopilot: Local First</option>
                    <option value="manual">Autopilot: Manual</option>
                  </select>
                  <button
                    className={`gf-icon-btn ${showSkillsModal ? 'active' : ''}`}
                    onClick={() => {
                      setShowSkillsModal((s) => !s);
                      void refreshSkills();
                    }}
                  >
                    /Skills
                  </button>
                  <button
                    className={`gf-icon-btn ${previewArtifact ? 'active' : ''}`}
                    onClick={() =>
                      setPreviewArtifact((cur) =>
                        cur
                          ? null
                          : {
                              lang: 'html',
                              title: 'Live Preview',
                              code: '<h2>Live Artifact Preview</h2><p>Click <strong>Preview</strong> on any HTML, SVG, or Mermaid block in chat, or switch to the <strong>Localhost</strong> tab to inspect a running app.</p>',
                            },
                      )
                    }
                  >
                    Preview
                  </button>
                  <button className="gf-icon-btn" onClick={() => setShowTrace((s) => !s)}>
                    {showTrace ? 'Hide trace' : 'Trace'}
                  </button>
                </>
              )}
              {docPreview && !showPreview && (
                <button className="gf-icon-btn" onClick={() => setShowPreview(true)} title={`Reopen ${docPreview.name}`}>
                  Doc
                </button>
              )}
              <button
                className={`gf-icon-btn ${moreMenuOpen ? 'active' : ''}`}
                onClick={() => setMoreMenuOpen((o) => !o)}
                title="More chat tools, skills, autopilot, preview & settings"
              >
                ⋯ More
              </button>
              {moreMenuOpen && (
                <div
                  className="gf-pane"
                  style={{
                    position: 'absolute',
                    right: 0,
                    top: '100%',
                    marginTop: 6,
                    zIndex: 50,
                    minWidth: 230,
                    padding: 8,
                    borderRadius: 8,
                    boxShadow: '0 10px 30px rgba(0,0,0,0.35)',
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 6,
                  }}
                >
                  <label className="gf-label" style={{ margin: 0, fontSize: 11 }}>
                    Smart Routing
                    <select
                      className="gf-select"
                      style={{ width: '100%', marginTop: 3, fontSize: 12 }}
                      value={autopilot}
                      onChange={(e) => setAutopilot(e.target.value as AutopilotMode)}
                    >
                      <option value="auto_failover">Auto Failover</option>
                      <option value="smart_hybrid">Smart Hybrid (Private = Local)</option>
                      <option value="privacy_local">Local First</option>
                      <option value="manual">Manual</option>
                    </select>
                  </label>
                  <button
                    className="gf-btn gf-btn-sm"
                    onClick={() => {
                      setShowSkillsModal((s) => !s);
                      void refreshSkills();
                      setMoreMenuOpen(false);
                    }}
                  >
                    /Skills &amp; Shortcuts
                  </button>
                  <button
                    className="gf-btn gf-btn-sm"
                    onClick={() => {
                      setPreviewArtifact((cur) =>
                        cur
                          ? null
                          : {
                              lang: 'html',
                              title: 'Live Preview',
                              code: '<h2>Live Artifact Preview</h2><p>Click <strong>Preview</strong> on any HTML, SVG, or Mermaid block in chat, or switch to the <strong>Localhost</strong> tab to inspect a running app.</p>',
                            },
                      );
                      setMoreMenuOpen(false);
                    }}
                  >
                    {previewArtifact ? 'Close Live Preview' : 'Open Live Preview'}
                  </button>
                  <button
                    className="gf-btn gf-btn-sm"
                    onClick={() => {
                      setShowTrace((s) => !s);
                      setMoreMenuOpen(false);
                    }}
                  >
                    {showTrace ? 'Hide Activity Trace' : 'Show Activity Trace'}
                  </button>
                  <button
                    className="gf-btn gf-btn-sm"
                    onClick={() => {
                      setShowAgentSettings((s) => !s);
                      void refreshComputerStatus();
                      setMoreMenuOpen(false);
                    }}
                  >
                    {showAgentSettings ? 'Hide Chat Settings' : 'Chat Settings & Sandbox'}
                  </button>
                  <button
                    className="gf-btn gf-btn-sm"
                    onClick={() => {
                      setFloating((f) => !f);
                      setMoreMenuOpen(false);
                    }}
                  >
                    {floating ? 'Dock Window' : 'Pop Out Floating Chat'}
                  </button>
                  <button
                    className="gf-btn gf-btn-sm"
                    onClick={() => {
                      void reloadProviders();
                      setMoreMenuOpen(false);
                    }}
                  >
                    Reload Providers
                  </button>
                </div>
              )}
            </div>
          </div>

          {showChats && (
            <div
              className="gf-pane"
              style={{
                borderBottom: '1px solid var(--gf-border)',
                padding: '8px 12px',
                maxHeight: 220,
                overflowY: 'auto',
                display: 'flex',
                flexDirection: 'column',
                gap: 6,
              }}
            >
              <div className="gf-row" style={{ gap: 6 }}>
                <input
                  className="gf-input"
                  style={{ flex: 1 }}
                  placeholder="Search conversations…"
                  value={chatSearch}
                  onChange={(e) => {
                    setChatSearch(e.target.value);
                    void refreshConversations(e.target.value);
                  }}
                />
                <button className="gf-btn gf-btn-sm primary" onClick={newChat} disabled={running}>
                  + New
                </button>
                <button className="gf-icon-btn" onClick={() => setShowChats(false)} title="Close chats">
                  ✕
                </button>
              </div>
              <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                {conversations.map((c) => (
                  <div
                    key={c.id}
                    className="gf-row"
                    style={{
                      justifyContent: 'space-between',
                      padding: '4px 8px',
                      borderRadius: 6,
                      background: c.id === conversationId ? 'var(--gf-surface-hover, rgba(255,255,255,0.08))' : 'transparent',
                    }}
                  >
                    <button
                      className="gf-icon-btn"
                      style={{ flex: 1, textAlign: 'left', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}
                      disabled={running}
                      onClick={() => {
                        setConversationId(c.id);
                        setShowChats(false);
                      }}
                    >
                      {c.pinned ? '📌 ' : ''}{c.title} <span className="gf-muted">({c.message_count})</span>
                    </button>
                    <span className="gf-row" style={{ gap: 4 }}>
                      <button
                        className="gf-icon-btn"
                        style={{ fontSize: 11 }}
                        title="Rename"
                        onClick={() => void renameConversation(c)}
                      >
                        ✎
                      </button>
                      <button
                        className="gf-icon-btn"
                        style={{ fontSize: 11 }}
                        title="Delete"
                        disabled={running}
                        onClick={() => void deleteConversation(c.id)}
                      >
                        🗑
                      </button>
                    </span>
                  </div>
                ))}
              </div>
            </div>
          )}

          {showAgentSettings && (
            <div className="agent-settings">
              <div className="agent-settings-col">
                <div className="gf-label">Agent system prompt (editable)</div>
                <textarea
                  className="gf-input"
                  rows={8}
                  value={agentPrompt}
                  onChange={(e) => setAgentPrompt(e.target.value)}
                />
                <div className="gf-row" style={{ gap: 8, marginTop: 6 }}>
                  <button className="gf-btn gf-btn-sm" onClick={() => void saveAgentPrompt(agentPrompt)}>
                    Save prompt
                  </button>
                  <button className="gf-btn gf-btn-sm" onClick={() => void saveAgentPrompt(isProjects ? DEFAULT_CODING_PROMPT : DEFAULT_AGENT_PROMPT)}>
                    Reset to default
                  </button>
                </div>
                <label className="gf-row" style={{ gap: 8, marginTop: 8, alignItems: 'center', cursor: 'pointer' }}>
                  <input
                    type="checkbox"
                    checked={autoAllowReads}
                    onChange={(e) => {
                      const next = e.target.checked;
                      setAutoAllowReads(next);
                      void invoke('settings_set', { key: 'agent.auto_allow_reads', value: next }).catch(
                        () => undefined,
                      );
                    }}
                  />
                  <span className="gf-muted conn-small" style={{ fontSize: 12 }}>
                    Auto-approve read-only tools (writes, commands, and anything that spends money always ask)
                  </span>
                </label>
              </div>
              <div className="agent-settings-col">
                <AvatarPicker onToast={onToast} />
              </div>
              <div className="agent-settings-col">
                <div className="gf-label">Sampling — {providerId || 'select a provider first'}</div>
                <SamplingEditor providerId={providerId} sampling={sampling} onChange={(next) => void applySampling(next)} />
                {compStatus && (
                  <div style={{ marginTop: 12, paddingTop: 10, borderTop: '1px solid var(--gf-border)' }}>
                    <div className="gf-label">Agent&apos;s Own Computer (Sandbox)</div>
                    <div className="gf-muted" style={{ fontSize: 12, lineHeight: 1.5 }}>
                      Isolation: <strong>{compStatus.isolation}</strong>
                      <br />
                      Files: {compStatus.file_count} · {(compStatus.disk_usage_bytes / (1024 * 1024)).toFixed(2)} MB
                      <br />
                      Python: {compStatus.python_available ? 'ready' : 'missing'} · LibreOffice: {compStatus.libreoffice_available ? 'ready' : 'not installed'}
                    </div>
                    <button
                      className="gf-btn gf-btn-sm danger"
                      style={{ marginTop: 6 }}
                      onClick={() => {
                        if (!window.confirm("Wipe all files inside the Agent's Own Computer sandbox?")) return;
                        void invoke('computer_reset')
                          .then(() => {
                            onToast("Agent's sandbox computer reset");
                            void refreshComputerStatus();
                          })
                          .catch((e) => onToast(e instanceof Error ? e.message : String(e)));
                      }}
                    >
                      Reset Agent Computer
                    </button>
                  </div>
                )}
              </div>
            </div>
          )}

          {showSkillsModal && (
            <div
              className="gf-pane"
              style={{
                borderBottom: '1px solid var(--gf-border)',
                padding: '10px 12px',
                maxHeight: 280,
                overflowY: 'auto',
                display: 'flex',
                flexDirection: 'column',
                gap: 8,
              }}
            >
              <div className="gf-row" style={{ justifyContent: 'space-between' }}>
                <strong>Slash Skills (type / in chat to invoke)</strong>
                <button className="gf-icon-btn" onClick={() => setShowSkillsModal(false)}>✕</button>
              </div>
              <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap' }}>
                {skills.map((sk) => (
                  <span
                    key={sk.id}
                    className="gf-badge"
                    style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}
                    title={sk.description}
                    onClick={() => {
                      setInput(`/${sk.slug} `);
                      setShowSkillsModal(false);
                    }}
                  >
                    /{sk.slug}
                    {!sk.builtin && (
                      <button
                        className="gf-icon-btn"
                        style={{ padding: '0 3px', fontSize: 10 }}
                        onClick={(e) => {
                          e.stopPropagation();
                          void invoke('skills_delete', { id: sk.id })
                            .then(() => refreshSkills())
                            .then(() => onToast(`Deleted /${sk.slug}`));
                        }}
                      >
                        ✕
                      </button>
                    )}
                  </span>
                ))}
              </div>
              <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap' }}>
                <input
                  className="gf-input"
                  style={{ width: 140 }}
                  placeholder="slug (e.g. standup)"
                  value={skillForm.slug}
                  onChange={(e) => setSkillForm((f) => ({ ...f, slug: e.target.value }))}
                />
                <input
                  className="gf-input"
                  style={{ width: 170 }}
                  placeholder="Title"
                  value={skillForm.title}
                  onChange={(e) => setSkillForm((f) => ({ ...f, title: e.target.value }))}
                />
                <input
                  className="gf-input gf-grow"
                  placeholder="Prompt template (use {{input}} for extra text)"
                  value={skillForm.prompt_template}
                  onChange={(e) => setSkillForm((f) => ({ ...f, prompt_template: e.target.value }))}
                />
                <button
                  className="gf-btn primary gf-btn-sm"
                  onClick={() => {
                    void invoke('skills_save', { input: skillForm })
                      .then(() => {
                        setSkillForm({ slug: '', title: '', description: '', prompt_template: '' });
                        onToast('Skill saved');
                        void refreshSkills();
                      })
                      .catch((e) => onToast(e instanceof Error ? e.message : String(e)));
                  }}
                >
                  Save skill
                </button>
              </div>
            </div>
          )}

          {providers.length === 0 && (
            <div style={{ padding: '14px 16px', display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(240px, 1fr))', gap: 12 }}>
              <div className="conn-card">
                <div className="conn-card-head">
                  <strong>Use Free Offline AI</strong>
                  <span className="conn-badge conn-badge-ok">100% Private</span>
                </div>
                <p className="conn-tagline">
                  Download a model that fits your computer and chat completely offline — no API key or subscription needed.
                </p>
                <button
                  className="gf-btn primary"
                  onClick={() => (onOpenModels ? onOpenModels('offline') : onNavigate('models-api'))}
                >
                  Download Free Offline AI →
                </button>
              </div>
              <div className="conn-card">
                <div className="conn-card-head">
                  <strong>Connect a Cloud AI</strong>
                  <span className="conn-badge">OpenAI · Claude · Gemini</span>
                </div>
                <p className="conn-tagline">
                  Paste an API key from OpenAI, Anthropic, Google Gemini, OpenRouter, or DeepSeek — stored safely in your OS keyring.
                </p>
                <button
                  className="gf-btn"
                  onClick={() => (onOpenModels ? onOpenModels('providers') : onNavigate('models-api'))}
                >
                  Connect Cloud API Key →
                </button>
              </div>
            </div>
          )}

          <div style={{ flex: 1, minHeight: 0, display: 'flex', overflow: 'hidden' }}>
          <div className="agent-thread" style={{ flex: 1, minWidth: 0 }} aria-live="polite" ref={threadContainerRef}>
            {thread.length === 0 && (
              <div className="agent-empty">
                <p>
                  <strong>Your daily companion.</strong> Ask for email triage, reminders, research, creditor scripts —
                  or an image or video, rendered right here.
                </p>
                <p className="gf-muted">Powered by {modelLabel || 'no model selected'} · tools run in the background, consequential ones ask first.</p>
              </div>
            )}
            {thread.map((m) => {
              const live =
                m.activity?.find((a) => a.status === 'running') ?? m.activity?.[m.activity.length - 1];
              return (
              <div key={m.id}>
                <ChatBubble
                  message={toChatMessage(m)}
                  onToast={onToast}
                  onReply={(msg) => {
                    const found = thread.find((t) => t.id === msg.id);
                    if (found) setReplyTo(found);
                  }}
                  onBranch={(msgId) => {
                    if (runningRef.current) {
                      onToast('Stop the active reply before forking');
                      return;
                    }
                    const idx = threadRef.current.findIndex((m) => m.id === msgId);
                    if (idx < 0) return;
                    const kept = threadRef.current.slice(0, idx + 1);
                    setPendingApproval(null);
                    setPendingQuestion(null);
                    setThreadSync(kept);
                    callArgsRef.current.clear();
                    pushTrace('info', 'Branched conversation', `kept ${kept.length} message(s)`);
                    onToast('Branched conversation from this reply — later messages were dropped');
                  }}
                  onEmojiReaction={(msgId, emoji) => {
                    setReactions((prev) => {
                      const existing = prev[msgId] ?? {};
                      const nextCount = (existing[emoji] ?? 0) > 0 ? 0 : 1;
                      const updated = { ...existing };
                      if (nextCount === 0) delete updated[emoji];
                      else updated[emoji] = nextCount;
                      return { ...prev, [msgId]: updated };
                    });
                    setThreadSync((prev) => prev.map((m) => {
                      if (m.id !== msgId) return m;
                      const cur = { ...(m.reactions ?? {}) };
                      if ((cur[emoji] ?? 0) > 0) delete cur[emoji];
                      else cur[emoji] = 1;
                      return { ...m, reactions: cur };
                    }));
                  }}
                  reactions={reactions}
                  onPreviewArtifact={(art) => setPreviewArtifact(art)}
                  onArtifactSubmit={running || pendingApproval || pendingQuestion ? undefined : handleArtifactSubmit}
                  assistantVariant={
                    (m.isLocal ?? isLocalProvider(providers.find((p) => p.id === providerId))) ? 'local' : 'cloud'
                  }
                  statusSlot={
                    m.role === 'assistant' && (m.activity?.length ?? 0) > 0 ? (
                      <>
                        <span className="agent-live-status" title={live?.detail ?? live?.tool}>
                          {live ? `${live.label}${live.status === 'running' ? '…' : ''}` : ''}
                        </span>
                        <button
                          className="agent-open-link"
                          onClick={() => setActivityPanel({ open: true, focus: live?.id })}
                          title="What was used, what it searched for, and the page it read"
                        >
                          open
                        </button>
                      </>
                    ) : undefined
                  }
                />
                {m.role === 'assistant' && (m.activity?.length ?? 0) > 0 && (
                  <div className="agent-activity" aria-label="Agent activity">
                    {m.activity!.map((a) => (
                      <span
                        key={a.id}
                        className={`agent-activity-chip act-${a.status}`}
                        title={a.detail ?? a.tool}
                      >
                        <span className="act-dot" aria-hidden="true" />
                        {a.label}
                        {a.status === 'ok' && a.ms ? ` · ${a.ms}ms` : ''}
                        {a.status === 'blocked' ? ' · needs approval' : ''}
                      </span>
                    ))}
                  </div>
                )}
                {m.media.length > 0 && (
                  <div className="agent-media-row">
                    {m.media.map((md, i) => (
                      <MediaView key={`${m.id}-md-${i}`} media={md} />
                    ))}
                  </div>
                )}
              </div>
              );
            })}
            <div ref={threadEndRef} />
          </div>
          <ArtifactPreviewPane
            artifact={previewArtifact}
            onClose={() => setPreviewArtifact(null)}
            onToast={onToast}
          />
          </div>

          {showScrollBottom && (
            <button
              className="gf-btn gf-scroll-bottom"
              title="Scroll to bottom"
              onClick={() => stickToBottom('smooth')}
            >
              ↓
            </button>
          )}

          {showTrace && (
            <div className="agent-trace" aria-label="Activity trace">
              <div className="gf-label">Activity trace {toolCount > 0 && `· ${toolCount} tool calls`}</div>
              {trace.length === 0 && <div className="gf-muted">No activity yet.</div>}
              {trace.slice(-60).map((t) => (
                <div key={t.id} className={`agent-trace-entry trace-${t.kind}`}>
                  <span className="agent-trace-label">{t.label}</span>
                  {t.detail && <span className="agent-trace-detail">{t.detail}</span>}
                </div>
              ))}
            </div>
          )}

          {/* Gate cards moved out of the scroll area — they are pinned above
              the message box so a pending decision can never be scrolled out
              of view or lost to a remount. */}

          {(thread.length === 0 || uiMode === 'pro') && (
            <div className="agent-quick" aria-label="Quick actions">
              {QUICK_SEND.map((q) => (
                <button key={q.label} className="gf-btn gf-btn-sm" disabled={running || !providerId} onClick={() => send(q.prompt)}>
                  {q.label}
                </button>
              ))}
              {QUICK_INSERT.map((q) => (
                <button key={q.label} className="gf-btn gf-btn-sm" disabled={running} onClick={() => setInput(q.starter)}>
                  {q.label}…
                </button>
              ))}
            </div>
          )}

          <SuggestedList conversationId={conversationId} onRun={(prompt) => send(prompt)} refreshToken={suggestToken} />

          {/* Gate cards live OUTSIDE the scroll container, pinned above the
              message box, so a pending decision can never be scrolled out of
              view or missed. */}
          {(running || pendingApproval || pendingQuestion) && (
            <div className="agent-status-line" role="status">
              {pendingApproval
                ? 'Waiting for your approval'
                : pendingQuestion
                  ? 'Waiting for your answer'
                  : toolActive
                    ? 'Working — using tools'
                    : 'Working…'}
            </div>
          )}

          {pendingApproval && (
            <div className="agent-gate" role="alertdialog" aria-label="Tool approval">
              <div style={{ flex: 1, minWidth: 0 }}>
                <strong>Approval needed</strong>
                <div className="agent-gate-line">
                  Your assistant wants to {describeTool(pendingApproval.call.tool)}.
                </div>
                {Object.entries(pendingApproval.call.args ?? {})
                  .slice(0, 6)
                  .map(([k, v]) => (
                    <div key={k} className="agent-gate-arg">
                      <span className="gf-muted">{k}</span>{' '}
                      {String(typeof v === 'string' ? v : JSON.stringify(v)).slice(0, 200)}
                    </div>
                  ))}
              </div>
              <div className="gf-row" style={{ gap: 8, flexWrap: 'wrap' }}>
                <button className="gf-btn danger" onClick={denyPending}>
                  Deny
                </button>
                <button
                  className="gf-btn"
                  onClick={() => void allowAlways()}
                  title="Grant this tool permanently — revoke any time in the Permission Center"
                >
                  Always allow
                </button>
                <button className="gf-btn primary" onClick={() => void approvePending()}>
                  Approve &amp; run
                </button>
              </div>
            </div>
          )}

          {pendingQuestion && (
            <div className="agent-gate" role="alertdialog" aria-label="Agent question">
              <div style={{ flex: 1 }}>
                <strong>{pendingQuestion.question}</strong>
                {pendingQuestion.options.length > 0 && (
                  <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap', marginTop: 6 }}>
                    {pendingQuestion.options.map((o) => (
                      <button key={o} className="gf-btn gf-btn-sm" onClick={() => setPendingQuestion((p) => (p ? { ...p, answer: o } : p))}>
                        {o}
                      </button>
                    ))}
                  </div>
                )}
                <input
                  className="gf-input"
                  style={{ marginTop: 8 }}
                  value={pendingQuestion.answer}
                  placeholder="Your answer"
                  onChange={(e) => setPendingQuestion((p) => (p ? { ...p, answer: e.target.value } : p))}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') answerPending();
                  }}
                />
              </div>
              <div className="gf-row" style={{ gap: 8 }}>
                <button className="gf-btn" onClick={dismissPendingQuestion}>
                  Dismiss
                </button>
                <button className="gf-btn primary" onClick={answerPending} disabled={!pendingQuestion.answer.trim()}>
                  Answer
                </button>
              </div>
            </div>
          )}

          {pendingImages.length > 0 && (
            <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap', padding: '4px 12px', fontSize: 12 }}>
              <span className="gf-muted">Vision images queued:</span>
              {pendingImages.map((img, i) => (
                <span key={`${img.name}-${i}`} className="gf-badge ok" style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                  🖼 {img.name}
                  <button
                    className="gf-icon-btn"
                    style={{ padding: '0 4px', fontSize: 11 }}
                    onClick={() => setPendingImages((prev) => prev.filter((_, idx) => idx !== i))}
                    title="Remove image"
                  >
                    ✕
                  </button>
                </span>
              ))}
            </div>
          )}

          {input.startsWith('/') && !running && skills.length > 0 && (() => {
            const q = input.slice(1).split(/\s/)[0].toLowerCase();
            const matches = skills.filter((s) => s.slug.startsWith(q) || s.title.toLowerCase().includes(q)).slice(0, 6);
            if (matches.length === 0) return null;
            return (
              <div
                className="gf-pane"
                style={{
                  margin: '0 12px 4px',
                  padding: 6,
                  display: 'flex',
                  gap: 6,
                  flexWrap: 'wrap',
                  borderRadius: 6,
                }}
              >
                {matches.map((sk) => (
                  <button
                    key={sk.id}
                    className="gf-btn gf-btn-sm"
                    title={sk.description}
                    onClick={() => {
                      const extra = input.replace(/^\/\S*\s*/, '').trim();
                      const expanded = sk.prompt_template.includes('{{input}}')
                        ? sk.prompt_template.replace('{{input}}', extra)
                        : extra
                          ? `${sk.prompt_template}\n\n${extra}`
                          : sk.prompt_template;
                      setInput(expanded);
                    }}
                  >
                    <strong>/{sk.slug}</strong> — {sk.title}
                  </button>
                ))}
              </div>
            );
          })()}

          <div className="agent-inputrow">
            <button
              className="gf-icon-btn"
              title="Attach document, photo, or any file"
              onClick={() => setShowDocUpload(true)}
              disabled={running}
            >
              📎
            </button>
            <VoiceControls onTranscript={(t) => setInput((prev) => (prev ? `${prev} ${t}` : t))} onToast={onToast} disabled={running} />
            <input
              className="gf-input"
              value={input}
              placeholder={running ? 'Agent is working…' : replyTo ? `Replying to "${replyTo.text.slice(0, 40)}"` : 'Ask your agent anything… (type / for skills)'}
              disabled={running}
              onChange={(e) => setInput(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !e.shiftKey) {
                  const trimmed = input.trim();
                  if (trimmed.startsWith('/')) {
                    const slug = trimmed.slice(1).split(/\s/)[0].toLowerCase();
                    const rest = trimmed.replace(/^\/\S*\s*/, '').trim();
                    const match = skills.find((s) => s.slug === slug);
                    if (match) {
                      e.preventDefault();
                      const expanded = match.prompt_template.includes('{{input}}')
                        ? match.prompt_template.replace('{{input}}', rest)
                        : rest
                          ? `${match.prompt_template}\n\n${rest}`
                          : match.prompt_template;
                      sendWithReply(expanded);
                      return;
                    }
                  }
                  sendWithReply(input);
                }
              }}
            />
            {running ? (
              <button className="gf-btn danger" onClick={stop}>
                Stop
              </button>
            ) : (
              <button
                className="gf-btn primary"
                onClick={() => sendWithReply(input)}
                disabled={!input.trim() || !providerId || !!pendingApproval || !!pendingQuestion}
              >
                Send
              </button>
            )}
          </div>

          {/* Tool activity panel: non-modal, so the chat stays visible and the
              list keeps updating live as new tools run. */}
          {activityPanel.open && (
            <div className="agent-activity-panel" role="dialog" aria-label="Tool activity">
              <div className="agent-activity-head">
                <strong>Tool activity</strong>
                <span className="gf-muted" style={{ fontSize: 11 }}>
                  live — updates as tools run
                </span>
                <button className="gf-btn gf-btn-sm" onClick={() => setActivityPanel({ open: false })}>
                  Close
                </button>
              </div>
              {allActivities.length === 0 && <div className="gf-muted">No tool activity yet.</div>}
              {allActivities.map(({ item, ts }) => (
                <div
                  key={item.id}
                  className={`agent-activity-entry${item.id === activityPanel.focus ? ' focus' : ''}${
                    item.status === 'running' ? ' hot' : ''
                  }`}
                >
                  <div className="agent-activity-line">
                    {item.label}
                    {item.status === 'running'
                      ? ' — running…'
                      : item.status === 'failed'
                        ? ' — failed'
                        : item.status === 'blocked'
                          ? ' — needs approval'
                          : item.ms != null
                            ? ` — ${item.ms}ms`
                            : ''}
                  </div>
                  <div className="agent-activity-meta">
                    {item.tool} · {new Date(ts).toLocaleTimeString()}
                    {item.service ? ` · ${item.service}` : ''}
                  </div>
                  {item.args && Object.keys(item.args).length > 0 && (
                    <div className="agent-activity-args">
                      {Object.entries(item.args)
                        .slice(0, 8)
                        .map(([k, v]) => (
                          <div key={k}>
                            <span className="gf-muted">{k}</span>:{' '}
                            {String(typeof v === 'string' ? v : JSON.stringify(v)).slice(0, 400)}
                          </div>
                        ))}
                    </div>
                  )}
                  {item.url && (
                    <div className="agent-activity-url">
                      <span className="gf-muted">page</span>
                      <button className="agent-open-link" onClick={() => void openExternal(item.url!)}>
                        {item.url.slice(0, 100)}
                      </button>
                    </div>
                  )}
                  {item.result && <pre className="agent-activity-result">{item.result}</pre>}
                  {item.detail && !item.result && (
                    <div className="agent-activity-meta">{item.detail.slice(0, 300)}</div>
                  )}
                </div>
              ))}
            </div>
          )}

          {replyTo && (
            <div className="gf-row" style={{ gap: 6, padding: '4px 10px', background: 'var(--gf-panel-2)', borderRadius: 4, marginTop: 4 }}>
              <span className="gf-muted">Replying to:</span>
              <span style={{ flex: 1, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                {replyTo.text.slice(0, 120)}
              </span>
              <button className="gf-icon-btn" style={{ padding: '0 6px', fontSize: 12 }} onClick={() => setReplyTo(null)}>
                ✕
              </button>
            </div>
          )}

          {showPreview && docPreview && (
            <div className="agent-preview-window">
              <div className="agent-preview-header">
                <span className="gf-label">{docPreview.name}</span>
                <div style={{ display: 'flex', gap: 4 }}>
                  <button className="gf-btn gf-btn-sm" onClick={() => setShowPreview(false)}>
                    Minimize
                  </button>
                  <button
                    className="gf-btn gf-btn-sm primary"
                    onClick={() => {
                      setShowPreview(false);
                      setDocPreview(null);
                    }}
                  >
                    Close
                  </button>
                </div>
              </div>
              <div className="agent-preview-body">
                <pre style={{ whiteSpace: 'pre-wrap', margin: 0 }}>{docPreview.text}</pre>
              </div>
            </div>
          )}

          {showDocUpload && (
            <div className="agent-doc-upload">
              <div className="gf-label">Attach files (up to 20)</div>
              <div className="gf-row" style={{ gap: 8, flexWrap: 'wrap', marginTop: 8 }}>
                <label className="gf-btn" style={{ cursor: 'pointer', padding: '8px 14px', display: 'flex', alignItems: 'center', gap: 6 }}>
                  📄 Document
                  <input type="file" multiple accept=".pdf,.doc,.docx,.txt,.md,.csv,.xlsx,.pptx,.rtf,.odt" hidden onChange={(e) => handleFileUpload(e.target.files, 'doc')} />
                </label>
                <label className="gf-btn" style={{ cursor: 'pointer', padding: '8px 14px', display: 'flex', alignItems: 'center', gap: 6 }}>
                  📸 Photo
                  <input type="file" multiple accept="image/*" hidden onChange={(e) => handleFileUpload(e.target.files, 'photo')} />
                </label>
                <label className="gf-btn" style={{ cursor: 'pointer', padding: '8px 14px', display: 'flex', alignItems: 'center', gap: 6 }}>
                  📷 Camera
                  <input type="file" multiple accept="image/*" capture="environment" hidden onChange={(e) => handleFileUpload(e.target.files, 'camera')} />
                </label>
                <label className="gf-btn" style={{ cursor: 'pointer', padding: '8px 14px', display: 'flex', alignItems: 'center', gap: 6 }}>
                  📁 Any
                  <input type="file" multiple hidden onChange={(e) => handleFileUpload(e.target.files, 'any')} />
                </label>
              </div>
              <div style={{ marginTop: 8, display: 'flex', gap: 8 }}>
                <button className="gf-btn gf-btn-sm" onClick={() => setShowDocUpload(false)}>
                  Cancel
                </button>
              <button
                className="gf-btn primary gf-btn-sm"
                onClick={() => setShowDocUpload(false)}
              >
                Done
              </button>
              </div>
            </div>
          )}
        </FloatingShell>
      )}
    </div>
  );
}
