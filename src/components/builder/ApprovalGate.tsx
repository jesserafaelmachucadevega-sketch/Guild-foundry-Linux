// SPDX-License-Identifier: Apache-2.0
// Phase 5 — Human approval gate modal. Listens for the `agent://approval`
// Tauri event; Approve/Deny resolves via `approval_resolve`, which emits
// `agent://approval-resolved` for any waiting orchestration loop.

import { useEffect, useState } from 'react';
import { invoke } from '../../lib/api';
import { listen } from '@tauri-apps/api/event';
import { audit } from '../../lib/audit';
import type { ApprovalEvent, ApprovalRow } from './types';

export default function ApprovalGate({ runId }: { runId?: string }) {
  const [pending, setPending] = useState<ApprovalEvent[]>([]);
  const [reason, setReason] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [minimized, setMinimized] = useState(false);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    const add = (ev: ApprovalEvent) =>
      setPending((p) => (p.some((x) => x.approval_id === ev.approval_id) ? p : [...p, ev]));
    setPending((prev) => (runId ? prev.filter((x) => x.run_id === runId) : []));
    setMinimized(false);
    void listen<ApprovalEvent>('agent://approval', (event) => {
      if (event.payload.run_id !== runId) return;
      add(event.payload);
    }).then((u) => {
      if (cancelled) u();
      else unlisten = u;
    });
    // Catch approvals that were requested before this surface mounted (tab
    // switch / remount) so a waiting run can never be orphaned.
    if (runId) {
      void invoke<ApprovalRow[]>('approval_list', { run_id: runId })
        .then((rows) => {
          if (cancelled) return;
          for (const r of rows ?? []) {
            if (r.status !== 'pending') continue;
            add({
              approval_id: r.id,
              run_id: r.run_id,
              kind: r.kind,
              summary: r.summary,
              payload_json: r.payload_json,
              requested_at: r.requested_at,
            });
          }
        })
        .catch(() => undefined);
    }
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [runId]);

  useEffect(() => {
    if (pending.length === 0 || minimized) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        setMinimized(true);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [pending.length, minimized]);

  if (pending.length === 0) return null;
  const current = pending[0];
  if (!current) return null;

  if (minimized) {
    return (
      <div className="bld-approval-minimized">
        <button
          type="button"
          className="gf-btn gf-btn-sm bld-approval-restore"
          onClick={() => setMinimized(false)}
          title="Open approval request (Escape minimizes)"
        >
          Approval waiting: {current.kind.replace(/_/g, ' ')}
          {pending.length > 1 ? ` (+${pending.length - 1})` : ''} — Review
        </button>
      </div>
    );
  }

  const resolve = async (decision: 'approved' | 'denied') => {
    setBusy(true);
    setError('');
    try {
      await invoke('approval_resolve', {
        approval_id: current.approval_id,
        decision,
        reason,
      });
      audit(decision === 'approved' ? 'INFO' : 'WARN', 'approvals', `approval ${decision}: ${current.kind}`, {
        approval_id: current.approval_id,
        kind: current.kind,
      });
      setPending((p) => p.slice(1));
      setReason('');
      if (pending.length <= 1) setMinimized(false);
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  let payloadPretty = current.payload_json ?? '';
  try {
    payloadPretty = JSON.stringify(JSON.parse(current.payload_json ?? ''), null, 2);
  } catch {
    /* show raw */
  }

  return (
    <div className="gf-modal-backdrop" role="dialog" aria-modal="true" aria-label="Approval gate">
      <div className="gf-modal" style={{ maxWidth: 560 }}>
        <h3 style={{ color: 'var(--gf-gold)', marginTop: 0 }}>Approval required</h3>
        <div className="bld-approval-kind">{(current.kind ?? '').replace(/_/g, ' ')}</div>
        <p style={{ fontSize: 13 }}>{current.summary}</p>
        <pre
          className="bld-log"
          style={{ height: 120, fontSize: 11 }}
        >
          {payloadPretty}
        </pre>
        <div className="gf-muted" style={{ fontSize: 11, marginBottom: 8 }}>
          requested {current.requested_at}
          {pending.length > 1 && ` · ${pending.length - 1} more waiting`}
          {' · Esc to minimize'}
        </div>
        <input
          className="gf-input"
          placeholder="Reason (optional)"
          value={reason}
          onChange={(e) => setReason(e.target.value)}
          style={{ width: '100%', marginBottom: 8 }}
        />
        {error && <div className="bld-error">{error}</div>}
        <div className="gf-row" style={{ justifyContent: 'flex-end', gap: 8 }}>
          <button className="gf-btn" disabled={busy} onClick={() => setMinimized(true)}>
            Minimize
          </button>
          <button className="gf-btn danger" disabled={busy} onClick={() => void resolve('denied')}>
            Deny
          </button>
          <button className="gf-btn primary" disabled={busy} onClick={() => void resolve('approved')}>
            Approve
          </button>
        </div>
      </div>
    </div>
  );
}
