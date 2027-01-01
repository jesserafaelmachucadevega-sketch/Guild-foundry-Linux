import React, { useEffect, useRef, useState } from 'react';
import { copyToClipboard } from '../lib/api';
import { stripMachineSyntax } from '../lib/sanitize';
import type { Artifact, ChatMessage } from '../lib/types';
import { ArtifactRenderer } from './ArtifactRenderer';

interface Props {
  message: ChatMessage;
  onToast: (text: string) => void;
  onBranch?: (messageId: string) => void;
  onReply?: (message: ChatMessage) => void;
  onEmojiReaction?: (messageId: string, emoji: string) => void;
  reactions?: Record<string, Record<string, number>>;
  onArtifactSubmit?: (message: ChatMessage, artifact: Artifact, values: Record<string, unknown>) => void;
  /** Optional slot rendered at the opposite end of the action row — used by
   *  the agent for its live "what is happening" line and the OPEN link. */
  statusSlot?: React.ReactNode;
  /** Assistant bubble color: blue for cloud models, green for local ones. */
  assistantVariant?: 'cloud' | 'local';
  /** Opens a live preview pane for HTML/SVG/Mermaid artifacts. */
  onPreviewArtifact?: (artifact: { lang: string; code: string; title?: string }) => void;
}

const EMOJI_REACTIONS = ['😊','😂','❓','❗','🤯','😛'];
const PREVIEWABLE_LANGS = new Set(['html', 'htm', 'svg', 'mermaid']);

function renderText(
  content: string,
  onCopyCode: (code: string) => void,
  onPreviewArtifact?: (artifact: { lang: string; code: string; title?: string }) => void,
): React.ReactNode {
  const parts = content.split(/(```[\s\S]*?```)/g);
  return parts.map((part, i) => {
    if (part.startsWith('```')) {
      const firstNl = part.indexOf('\n');
      const lang = firstNl > 3 ? part.slice(3, firstNl).trim() : '';
      const code = (firstNl > 0 ? part.slice(firstNl + 1) : part.slice(3)).replace(/```$/, '');
      const canPreview = Boolean(onPreviewArtifact && PREVIEWABLE_LANGS.has(lang.toLowerCase()));
      return (
        <div key={i} className="gf-code-block" style={{ position: 'relative', margin: '6px 0' }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', fontSize: 11, opacity: 0.75, padding: '2px 8px', borderBottom: '1px solid var(--gf-border)' }}>
            <span>{lang || 'code'}</span>
            <span className="gf-row" style={{ gap: 4 }}>
              {canPreview && onPreviewArtifact && (
                <button
                  className="gf-icon-btn"
                  style={{ fontSize: 11, padding: '1px 6px' }}
                  onClick={() => onPreviewArtifact({ lang: lang.toLowerCase(), code })}
                  title="Open live sandboxed preview"
                >
                  Preview
                </button>
              )}
              <button
                className="gf-icon-btn"
                style={{ fontSize: 11, padding: '1px 6px' }}
                onClick={() => onCopyCode(code)}
                title="Copy code block"
              >
                Copy
              </button>
            </span>
          </div>
          <pre style={{ margin: 0 }}>{code}</pre>
        </div>
      );
    }
    return <span key={i}>{part}</span>;
  });
}

export function ChatBubble({ message, onToast, onBranch, onReply, onEmojiReaction, reactions, onArtifactSubmit, statusSlot, assistantVariant, onPreviewArtifact }: Props): React.ReactElement {
  const [showEmojis, setShowEmojis] = useState(false);
  const emojiRef = useRef<HTMLSpanElement>(null);
  const isUser = message.role === 'user';

  useEffect(() => {
    if (!showEmojis) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setShowEmojis(false);
    };
    const onClick = (e: MouseEvent) => {
      if (emojiRef.current && !emojiRef.current.contains(e.target as Node)) {
        setShowEmojis(false);
      }
    };
    window.addEventListener('keydown', onKey);
    window.addEventListener('mousedown', onClick);
    return () => {
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('mousedown', onClick);
    };
  }, [showEmojis]);

  const copy = async (): Promise<void> => {
    try {
      await copyToClipboard(message.content);
      onToast('Copied to clipboard');
    } catch (e) {
      onToast(`Copy failed — ${e instanceof Error ? e.message : String(e)}`);
    }
  };

  const copyCode = (code: string): void => {
    void copyToClipboard(code)
      .then(() => onToast('Code copied'))
      .catch((e) => onToast(`Copy failed — ${e instanceof Error ? e.message : String(e)}`));
  };

  const branch = (): void => {
    if (onBranch) onBranch(message.id);
  };

  const reply = (): void => {
    if (onReply) onReply(message);
  };

  const react = (emoji: string): void => {
    if (onEmojiReaction) onEmojiReaction(message.id, emoji);
    setShowEmojis(false);
  };

  const msgReactions = reactions?.[message.id];

  const roleClass = isUser
    ? 'gf-bubble-user'
    : `gf-bubble-assistant gf-bubble-assistant--${assistantVariant ?? 'cloud'}`;
  // Never strip user messages; only sanitize assistant replies from leaked machine tags.
  const displayContent = isUser ? message.content : stripMachineSyntax(message.content);
  return (
    <div className={`gf-bubble ${roleClass}`}>
      <div className="gf-bubble-header">
        <span className="gf-bubble-role">
          {isUser ? 'You' : message.modelName ?? message.role}
        </span>
        {msgReactions && Object.keys(msgReactions).length > 0 && (
          <span className="gf-reaction-summary">
            {Object.entries(msgReactions)
              .filter(([, count]) => count > 0)
              .map(([emoji, count]) => `${emoji} ${count}`)
              .join(' ')}
          </span>
        )}
      </div>
      <div className="gf-bubble-body">
        {!isUser && message.reasoning && message.reasoning.trim().length > 0 && (
          <details
            className="gf-reasoning"
            style={{
              marginBottom: 8,
              padding: '6px 10px',
              borderRadius: 6,
              background: 'rgba(0,0,0,0.12)',
              fontSize: 12,
            }}
          >
            <summary style={{ cursor: 'pointer', fontWeight: 600, opacity: 0.85 }}>
              Thinking process ({message.reasoning.trim().length} chars)
            </summary>
            <div style={{ whiteSpace: 'pre-wrap', marginTop: 6, opacity: 0.85, maxHeight: 220, overflowY: 'auto' }}>
              {message.reasoning}
            </div>
          </details>
        )}
        {renderText(displayContent, copyCode, onPreviewArtifact)}
        {(message.artifacts ?? []).map((a: Artifact, i: number) => (
          <ArtifactRenderer
            key={i}
            artifact={a}
            onSubmit={onArtifactSubmit ? (values) => onArtifactSubmit(message, a, values) : undefined}
          />
        ))}
      </div>
      <div className="gf-bubble-actions-row">
        {statusSlot}
        <span className="gf-bubble-actions" ref={emojiRef}>
          {onReply && (
            <button className="gf-icon-btn gf-reply" onClick={reply} title="Reply">
              ↩
            </button>
          )}
          {onEmojiReaction && (
            <>
              <button className="gf-icon-btn gf-emoji-btn" onClick={() => setShowEmojis((s) => !s)} title="React">
                😊
              </button>
              {showEmojis && (
                <div className="gf-emoji-picker">
                  {EMOJI_REACTIONS.map((e) => (
                    <button key={e} className="gf-emoji-option" onClick={() => react(e)}>
                      {e}
                    </button>
                  ))}
                </div>
              )}
            </>
          )}
          {onBranch && message.role !== 'user' && (
            <button className="gf-icon-btn" onClick={branch} title="Fork thread from here">
              Fork
            </button>
          )}
          <button className="gf-icon-btn" onClick={copy} title="Copy to clipboard">
            Copy
          </button>
        </span>
      </div>
    </div>
  );
}
