// SPDX-License-Identifier: Apache-2.0
// Phase 21 — Quick Ask Overlay (Ctrl+Shift+Space or System Tray "Quick Ask").
//
// Lightweight floating command bar that can pull the current Linux clipboard,
// snap a desktop screenshot (via screen_capture_now), apply quick-action
// presets, and launch straight into the Personal Agent.

import React, { useEffect, useRef, useState } from 'react';
import { invoke, isDesktop } from '../../lib/api';

export interface QuickAskPayload {
  prompt: string;
  nonce: number;
  image?: { name: string; mime: string; data_base64: string; preview_url: string };
}

interface Props {
  open: boolean;
  onClose: () => void;
  onSubmit: (payload: QuickAskPayload) => void;
  onToast: (msg: string) => void;
}

const QUICK_ACTIONS = [
  { label: 'Explain', prefix: 'Explain this clearly:\n\n' },
  { label: 'Rewrite', prefix: 'Rewrite this to be clearer and more concise:\n\n' },
  { label: 'Fix Code', prefix: 'Find and fix any bugs in this code:\n\n' },
  { label: 'Summarize', prefix: 'Summarize the key points and action items:\n\n' },
];

export function QuickAskOverlay({ open, onClose, onSubmit, onToast }: Props): React.ReactElement | null {
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [shot, setShot] = useState<QuickAskPayload['image'] | undefined>(undefined);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    if (!open) return;
    window.setTimeout(() => inputRef.current?.focus(), 30);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onClose]);

  if (!open) return null;

  const pullClipboard = async () => {
    if (!isDesktop()) {
      onToast('Desktop Capability Required');
      return;
    }
    setBusy(true);
    try {
      const r = await invoke<{ text: string }>('clipboard_read_now');
      if (r?.text) {
        setText((prev) => (prev ? `${prev}\n\n${r.text}` : r.text));
      } else {
        onToast('Clipboard is empty');
      }
    } catch (e) {
      onToast(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const snapScreen = async () => {
    if (!isDesktop()) {
      onToast('Desktop Capability Required');
      return;
    }
    setBusy(true);
    try {
      const r = await invoke<{ path: string; data_url?: string }>('screen_capture_now');
      if (r?.data_url) {
        const b64 = r.data_url.split(',')[1] ?? '';
        setShot({
          name: r.path.split('/').pop() ?? 'screenshot.png',
          mime: 'image/png',
          data_base64: b64,
          preview_url: r.data_url,
        });
        onToast('Screen captured and attached');
      } else {
        onToast(`Screenshot saved to ${r.path}`);
      }
    } catch (e) {
      onToast(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const send = (prefix = '') => {
    const prompt = `${prefix}${text}`.trim();
    if (!prompt && !shot) return;
    onSubmit({
      prompt: prompt || 'Inspect this screenshot and explain what you see.',
      image: shot,
      nonce: Date.now(),
    });
    setText('');
    setShot(undefined);
    onClose();
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Quick Ask"
      onClick={onClose}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 90,
        background: 'rgba(6, 11, 22, 0.55)',
        display: 'flex',
        alignItems: 'flex-start',
        justifyContent: 'center',
        paddingTop: '12vh',
      }}
    >
      <div
        className="gf-pane"
        onClick={(e) => e.stopPropagation()}
        style={{
          width: 'min(640px, 92vw)',
          padding: 14,
          borderRadius: 12,
          boxShadow: '0 20px 50px rgba(0,0,0,0.45)',
          display: 'flex',
          flexDirection: 'column',
          gap: 10,
        }}
      >
        <div className="gf-row" style={{ justifyContent: 'space-between' }}>
          <strong>Quick Ask</strong>
          <span className="gf-muted" style={{ fontSize: 11 }}>
            Ctrl+Shift+Space · Enter to send · Esc to close
          </span>
        </div>

        <textarea
          ref={inputRef}
          className="gf-textarea"
          rows={3}
          value={text}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              send();
            }
          }}
          placeholder="Ask anything, paste from clipboard, or capture your screen…"
        />

        {shot && (
          <div className="gf-row" style={{ gap: 8, alignItems: 'center' }}>
            <img
              src={shot.preview_url}
              alt="Screen capture"
              style={{ height: 48, borderRadius: 6, border: '1px solid var(--gf-border)' }}
            />
            <span className="gf-muted" style={{ fontSize: 12 }}>
              {shot.name} attached
            </span>
            <button className="gf-btn gf-btn-sm" onClick={() => setShot(undefined)}>
              Remove
            </button>
          </div>
        )}

        <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap', justifyContent: 'space-between' }}>
          <div className="gf-row" style={{ gap: 6, flexWrap: 'wrap' }}>
            <button className="gf-btn gf-btn-sm" disabled={busy} onClick={() => void pullClipboard()}>
              Paste Clipboard
            </button>
            <button className="gf-btn gf-btn-sm" disabled={busy} onClick={() => void snapScreen()}>
              Capture Screen
            </button>
            {QUICK_ACTIONS.map((a) => (
              <button
                key={a.label}
                className="gf-btn gf-btn-sm"
                disabled={busy || (!text.trim() && !shot)}
                onClick={() => send(a.prefix)}
              >
                {a.label}
              </button>
            ))}
          </div>
          <div className="gf-row" style={{ gap: 6 }}>
            <button className="gf-btn gf-btn-sm" onClick={onClose}>
              Cancel
            </button>
            <button
              className="gf-btn primary gf-btn-sm"
              disabled={busy || (!text.trim() && !shot)}
              onClick={() => send()}
            >
              Ask Agent
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
