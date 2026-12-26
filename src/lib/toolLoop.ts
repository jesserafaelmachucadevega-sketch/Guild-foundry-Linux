// SPDX-License-Identifier: Apache-2.0
// Phase 6 — frontend tool execution loop (master spec sections 38-39):
//
//   MODEL -> TOOL CALL -> TOOL EXECUTOR -> TOOL RESULT -> MODEL CONTEXT -> NEXT ACTION
//
// The critical invariant: tool results NEVER terminate at the executor. Every
// result returned by `tool_execute` is appended to the conversation as a
// `TOOL RESULT` message and fed back into the model until the model emits no
// more tool calls or `maxTurns` is reached.
//
// Gates (Phase 5 approval modal / inline user prompt) stop the loop and report
// their status via onEvent; the host resumes the loop after the user acts.

import { invoke } from './api';
import { streamChat, type ChatMsg, type ChatParams, type ImageAttachment, type StreamToolCall, type ToolSpec } from './chat';
import { detectAdapter, validateCall, fencedAdapter } from './toolAdapters';

export interface ToolCall {
  tool: string;
  args: Record<string, unknown>;
}

/** Mirrors the Rust `ToolResult` shape. */
export interface ToolExecResult {
  ok: boolean;
  output: unknown;
  error?: string;
  duration_ms: number;
  needs_approval: boolean;
  needs_user: boolean;
  tool: string;
  code: string;
  executed_at: string;
}

/** Mirrors the Rust `Handshake` shape. */
export interface CapabilityManifest {
  available: string[];
  unavailable: string[];
  requires_approval: string[];
  restricted: string[];
  /** Registered tools that need a user connection before they can run. */
  needs_setup: string[];
}

export interface ToolHandshake {
  manifest: CapabilityManifest;
  system_prompt: string;
  session_id: string;
}

export type ToolLoopStatus =
  | 'done'
  | 'max_turns'
  | 'approval_required'
  | 'user_input_required'
  | 'cancelled'
  | 'error';

export type ToolLoopEvent =
  | { type: 'handshake'; manifest: CapabilityManifest }
  | { type: 'assistant_delta'; delta: string }
  | { type: 'assistant_reasoning_delta'; delta: string }
  | { type: 'assistant_done'; turn: number; text: string; reasoning?: string }
  | { type: 'tool_call'; callId: string; call: ToolCall }
  | { type: 'tool_result'; callId: string; result: ToolExecResult }
  | {
      type: 'loop_end';
      status: ToolLoopStatus;
      finalText: string;
      detail?: string;
    };

export interface ToolLoopOptions {
  providerId: string;
  modelId: string;
  systemPrompt?: string;
  sessionId: string;
  agentId: string;
  maxTurns: number;
  /**
   * Prior conversation for model context (model-agnostic replay). The host
   * passes the visible transcript so any model swapped in mid-thread picks
   * up exactly where the last one left off.
   */
  history?: ChatMsg[];
  /** Sampling parameters forwarded to every turn for this run. */
  params?: ChatParams;
  /** First user message. Defaults to a generic task-start prompt. */
  userMessage?: string;
  /** Multimodal images attached to the current user message. */
  userImages?: ImageAttachment[];
  /** Send native structured tool schemas when supported (falls back to fenced). */
  useNativeTools?: boolean;
  onEvent: (e: ToolLoopEvent) => void;
}

function newCallId(): string {
  if (typeof crypto !== 'undefined' && 'randomUUID' in crypto) return crypto.randomUUID();
  return `tc-${Date.now()}-${Math.floor(Math.random() * 1e9)}`;
}

/**
 * Extract tool calls from fenced ```tool_call blocks (the canonical
 * dialect). Kept for callers that want the raw fenced parse; the loop
 * itself goes through the full adapter registry (toolAdapters.ts).
 */
export function parseToolCalls(text: string): Array<ToolCall | { malformed: string }> {
  return fencedAdapter.parse(text);
}

function malformedResult(block: string): ToolExecResult {
  return {
    ok: false,
    output: null,
    error: `tool call rejected: ${block.slice(0, 300)}`,
    duration_ms: 0,
    needs_approval: false,
    needs_user: false,
    tool: '(unparsed)',
    code: 'bad_args',
    executed_at: new Date().toISOString(),
  };
}

interface CollectedTurn {
  text: string;
  reasoning: string;
  nativeToolCalls: StreamToolCall[];
}

/** Stream one assistant turn to completion, collecting text, reasoning, and native tool calls. */
function collectTurn(
  opts: ToolLoopOptions,
  messages: ChatMsg[],
  params: ChatParams | undefined,
  onDelta: (delta: string) => void,
  onReasoningDelta: (delta: string) => void,
  onCancel: (cancel: () => void) => void,
  isCancelled: () => boolean,
): Promise<CollectedTurn> {
  return new Promise((resolve, reject) => {
    let text = '';
    let reasoning = '';
    void streamChat(
      { providerId: opts.providerId, modelId: opts.modelId, messages, params },
      {
        onDelta: (d) => {
          text += d;
          onDelta(d);
        },
        onReasoningDelta: (r) => {
          reasoning += r;
          onReasoningDelta(r);
        },
        onDone: (stats) =>
          resolve({
            text,
            reasoning,
            nativeToolCalls: stats.toolCalls ?? [],
          }),
        onError: (e) => reject(e),
        onCancelled: () => reject(new Error('cancelled by user')),
      },
    )
      .then((cancel) => {
        // Fix race: if cancel() ran before streamChat resolved, abort immediately.
        if (isCancelled()) {
          cancel();
        } else {
          onCancel(cancel);
        }
      })
      .catch(reject);
  });
}

/**
 * Run the agentic tool loop. Returns a `cancel()` handle.
 *
 * Flow: handshake (capability manifest + anti-fabrication prompt) ->
 * per turn: stream assistant text/reasoning + native tool calls -> execute each
 * via `tool_execute` -> append `TOOL RESULT` messages -> repeat.
 */
export function runToolLoop(opts: ToolLoopOptions): { cancel: () => void } {
  let cancelled = false;
  let cancelStream: (() => void) | null = null;
  const cancel = () => {
    cancelled = true;
    if (cancelStream) cancelStream();
  };

  void (async () => {
    try {
      // 1. Handshake: per-session capability manifest + anti-fabrication prompt.
      const handshake = await invoke<ToolHandshake>('tool_handshake', {
        session_id: opts.sessionId,
      });
      if (cancelled) {
        opts.onEvent({
          type: 'loop_end',
          status: 'cancelled',
          finalText: '',
          detail: 'cancelled by user',
        });
        return;
      }
      opts.onEvent({ type: 'handshake', manifest: handshake.manifest });
      // Build native tool schemas for providers that accept structured `tools[]`.
      let nativeTools: ToolSpec[] | undefined;
      if (opts.useNativeTools !== false) {
        try {
          const reg = await invoke<Array<{ name: string; description: string; schema: Record<string, unknown>; ready: boolean }>>('tool_list');
          const allowed = new Set([
            ...handshake.manifest.available,
            ...handshake.manifest.requires_approval,
          ]);
          const specs: ToolSpec[] = (reg ?? [])
            .filter((t) => t.ready && allowed.has(t.name))
            .map((t) => ({
              name: t.name,
              description: t.description,
              parameters: t.schema ?? { type: 'object', properties: {} },
            }));
          if (specs.length > 0) nativeTools = specs;
        } catch {
          /* fall back to prompt-based tool calling */
        }
      }
      const turnParams: ChatParams | undefined = nativeTools
        ? { ...(opts.params ?? {}), tools: nativeTools }
        : opts.params;

      // Quota awareness: free-tier models are told their budget so they spend
      // turns wisely. Paid/local models get no notice (None) — no constraint.
      let quotaNotice = '';
      try {
        const notice = await invoke<string | null>('ratelimit_quota_notice', {
          provider_id: opts.providerId,
          model_id: opts.modelId,
        });
        if (notice) quotaNotice = notice;
      } catch {
        // Non-fatal: the loop works without the notice; enforcement lives
        // server-side in the rate limiter regardless.
      }
      const system = [opts.systemPrompt, handshake.system_prompt, quotaNotice]
        .filter((s): s is string => !!s && s.length > 0)
        .join('\n\n');

      const messages: ChatMsg[] = [
        { role: 'system', content: system },
        ...(opts.history ?? []),
        {
          role: 'user',
          content: opts.userMessage ?? 'Begin executing your assigned task.',
          ...(opts.userImages && opts.userImages.length > 0 ? { images: opts.userImages } : {}),
        },
      ];

      // 2. Turn loop.
      let finalText = '';
      for (let turn = 0; turn < opts.maxTurns && !cancelled; turn += 1) {
        cancelStream = null;
        const collected = await collectTurn(
          opts,
          messages,
          turnParams,
          (delta) => opts.onEvent({ type: 'assistant_delta', delta }),
          (delta) => opts.onEvent({ type: 'assistant_reasoning_delta', delta }),
          (c) => {
            cancelStream = c;
          },
          () => cancelled,
        );
        cancelStream = null;
        if (cancelled) {
          opts.onEvent({
            type: 'loop_end',
            status: 'cancelled',
            finalText,
            detail: 'cancelled by user',
          });
          return;
        }
        const { text, reasoning, nativeToolCalls } = collected;
        finalText = text;
        opts.onEvent({ type: 'assistant_done', turn, text, reasoning: reasoning || undefined });
        messages.push({ role: 'assistant', content: text || (nativeToolCalls.length > 0 ? '(calling tools)' : '') });

        // Prefer native structured tool calls when the model returned them;
        // otherwise fall back to the prompt-based adapter registry.
        let calls: Array<ToolCall | { malformed: string }> = [];
        if (nativeToolCalls.length > 0) {
          calls = nativeToolCalls.map((tc) => {
            const parsed = { tool: tc.name, args: (tc.arguments ?? {}) as Record<string, unknown> };
            const v = validateCall(parsed, handshake.manifest);
            if (!v.ok) return { malformed: v.error ?? 'invalid tool call' };
            return v.call as ToolCall;
          });
        } else {
          const adapter = detectAdapter(text);
          calls = adapter.parse(text).map((parsed) => {
            const v = validateCall(parsed, handshake.manifest);
            if (!v.ok) return { malformed: v.error ?? 'invalid tool call' };
            return v.call as ToolCall;
          });
        }
        if (calls.length === 0) {
          opts.onEvent({ type: 'loop_end', status: 'done', finalText });
          return;
        }

        for (const call of calls) {
          if (cancelled) break;
          const callId = newCallId();
          if ('malformed' in call) {
            const result = malformedResult(call.malformed);
            opts.onEvent({ type: 'tool_result', callId, result });
            messages.push({
              role: 'user',
              content: `TOOL RESULT [invalid tool_call]:\n${JSON.stringify(result)}`,
            });
            continue;
          }
          opts.onEvent({ type: 'tool_call', callId, call });
          let result: ToolExecResult;
          try {
            result = await invoke<ToolExecResult>('tool_execute', {
              tool: call.tool,
              args_json: JSON.stringify(call.args),
              agent_id: opts.agentId,
              session_id: opts.sessionId,
            });
          } catch (err) {
            result = {
              ok: false,
              output: null,
              error: err instanceof Error ? err.message : String(err),
              duration_ms: 0,
              needs_approval: false,
              needs_user: false,
              tool: call.tool,
              code: 'exec_error',
              executed_at: new Date().toISOString(),
            };
          }
          // Fix race: if user clicked Stop while tool_execute was in flight,
          // do NOT pop up stale approval/question dialogs.
          if (cancelled) {
            opts.onEvent({
              type: 'loop_end',
              status: 'cancelled',
              finalText,
              detail: 'cancelled by user',
            });
            return;
          }
          opts.onEvent({ type: 'tool_result', callId, result });

          if (result.needs_approval) {
            opts.onEvent({
              type: 'loop_end',
              status: 'approval_required',
              finalText: text,
              detail: result.error,
            });
            return;
          }
          if (result.needs_user) {
            opts.onEvent({
              type: 'loop_end',
              status: 'user_input_required',
              finalText: text,
              detail: JSON.stringify(result.output),
            });
            return;
          }

          messages.push({
            role: 'user',
            content: `TOOL RESULT [${call.tool}]:\n${JSON.stringify(result)}`,
          });
        }
      }

      opts.onEvent({
        type: 'loop_end',
        status: cancelled ? 'cancelled' : 'max_turns',
        finalText,
        detail: cancelled ? 'cancelled by user' : `reached maxTurns=${opts.maxTurns}`,
      });
    } catch (err) {
      const detail = err instanceof Error ? err.message : String(err);
      if (cancelled) {
        opts.onEvent({ type: 'loop_end', status: 'cancelled', finalText: '', detail: 'cancelled by user' });
        return;
      }
      opts.onEvent({
        type: 'loop_end',
        status: 'error',
        finalText: '',
        detail,
      });
    }
  })();

  return { cancel };
}
