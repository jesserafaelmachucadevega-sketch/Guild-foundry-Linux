// SPDX-License-Identifier: Apache-2.0
// Phase 5 — Requirements engine panel: Q&A with the Supervisor refines the
// requirements document, which is saved via requirements_upsert; the
// architecture sign-off flips architecture_approved; ADRs are listed and can
// be added manually. Requirements render as an editable list by default with
// raw JSON and the ADR form available on demand.

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '../../lib/api';
import { streamChat } from '../../lib/chat';
import type { AdrRow, ModelChoice, RequirementsDoc } from './types';

interface QA {
  q: string;
  a: string;
}

type RequirementListKey = 'goals' | 'functional' | 'non_functional' | 'open_questions';

const LIST_FIELDS: Array<{ key: RequirementListKey; label: string; placeholder: string }> = [
  { key: 'goals', label: 'Goals', placeholder: 'Add a goal' },
  { key: 'functional', label: 'Functional requirements', placeholder: 'Add a functional requirement' },
  { key: 'non_functional', label: 'Non-functional requirements', placeholder: 'Add a non-functional requirement' },
  { key: 'open_questions', label: 'Open questions', placeholder: 'Add an open question' },
];

function parseRequirementsDoc(raw: string): Record<string, unknown> | null {
  if (!raw.trim()) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      return parsed as Record<string, unknown>;
    }
    return null;
  } catch {
    return null;
  }
}

function listValues(doc: Record<string, unknown>, key: RequirementListKey): string[] {
  const value = doc[key];
  if (!Array.isArray(value)) return [];
  return value.map((item) => {
    if (typeof item === 'string') return item;
    if (item === null || item === undefined) return '';
    try {
      return JSON.stringify(item);
    } catch {
      return String(item);
    }
  });
}

export default function RequirementsPanel({
  runId,
  model,
  onChanged,
}: {
  runId: string;
  model: ModelChoice;
  onChanged: () => void;
}) {
  const [doc, setDoc] = useState(() => JSON.stringify({ summary: '' }, null, 2));
  const [approved, setApproved] = useState(false);
  const [qa, setQa] = useState<QA[]>([]);
  const [draft, setDraft] = useState<QA | null>(null);
  const [question, setQuestion] = useState('');
  const [busy, setBusy] = useState(false);
  const cancelRef = useRef<(() => void) | null>(null);
  const cancelRequestedRef = useRef(false);
  const mountedRef = useRef(true);
  const [adrs, setAdrs] = useState<AdrRow[]>([]);
  const [adrTitle, setAdrTitle] = useState('');
  const [adrContext, setAdrContext] = useState('');
  const [adrDecision, setAdrDecision] = useState('');
  const [adrConsequences, setAdrConsequences] = useState('');
  const [error, setError] = useState('');
  const [loadFailed, setLoadFailed] = useState(false);
  const [supervisorPrompt, setSupervisorPrompt] = useState('');
  const [editJson, setEditJson] = useState(false);
  const [addAdrOpen, setAddAdrOpen] = useState(false);

  const load = useCallback(() => {
    invoke<Record<string, string>>('settings_load_prompts')
      .then((p) => setSupervisorPrompt(p?.['agent.supervisor'] ?? ''))
      .catch(() => undefined);
    invoke<RequirementsDoc>('requirements_get', { run_id: runId })
      .then((d) => {
        setDoc(d.doc_json);
        setApproved(d.architecture_approved);
        setLoadFailed(false);
      })
      .catch(() => {
        setDoc(JSON.stringify({ summary: '' }, null, 2));
        setLoadFailed(true);
      });
    invoke<AdrRow[]>('adr_list', { run_id: runId })
      .then(setAdrs)
      .catch(() => setAdrs([]));
  }, [runId]);

  useEffect(() => {
    load();
  }, [load]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      cancelRequestedRef.current = true;
      cancelRef.current?.();
      cancelRef.current = null;
    };
  }, []);

  const parsedDoc = useMemo(() => parseRequirementsDoc(doc), [doc]);

  const updateDoc = (mutate: (next: Record<string, unknown>) => void) => {
    const base = parseRequirementsDoc(doc) ?? {};
    const next = { ...base };
    mutate(next);
    setDoc(JSON.stringify(next, null, 2));
  };

  const ask = async () => {
    const q = question.trim();
    if (!q || busy) return;
    if (!model.providerId || !model.modelId) {
      setError('Pick a provider and model before asking.');
      return;
    }
    setBusy(true);
    setError('');
    setQuestion('');
    cancelRequestedRef.current = false;
    let a = '';
    let settled = false;
    setDraft({ q, a: '' });
    const finish = (fn: () => void) => {
      if (settled) return;
      settled = true;
      cancelRef.current = null;
      fn();
    };
    try {
      const cleanup = await streamChat(
        {
          providerId: model.providerId,
          modelId: model.modelId,
          messages: [
            {
              role: 'system',
              content:
                supervisorPrompt.trim() ||
                'You are the Supervisor helping the user refine build requirements. Answer concisely. When the requirements look complete, say so and summarize them.',
            },
            { role: 'user', content: `Current requirements draft:\n${doc}\n\nUser question: ${q}` },
          ],
          params: { temperature: 0.4 },
        },
        {
          onDelta: (d) => {
            a += d;
            setDraft({ q, a });
          },
          onDone: () => {
            finish(() => {
              setQa((prev) => [...prev, { q, a }]);
              setDraft(null);
              setBusy(false);
            });
          },
          onError: (e) => {
            finish(() => {
              setError(e.message);
              setDraft(null);
              setBusy(false);
            });
          },
          onCancelled: () => {
            finish(() => {
              if (a.trim()) setQa((prev) => [...prev, { q, a }]);
              setDraft(null);
              setBusy(false);
            });
          },
        },
      );
      if (settled || cancelRequestedRef.current || !mountedRef.current) cleanup();
      else cancelRef.current = cleanup;
    } catch (e: unknown) {
      finish(() => {
        setError(e instanceof Error ? e.message : String(e));
        setDraft(null);
        setBusy(false);
      });
    }
  };

  const cancelAsk = () => {
    cancelRequestedRef.current = true;
    cancelRef.current?.();
  };

  const save = async () => {
    setError('');
    try {
      JSON.parse(doc);
    } catch {
      setError('Document is not valid JSON.');
      return;
    }
    try {
      await invoke('requirements_upsert', { run_id: runId, doc_json: doc });
      onChanged();
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const signoff = async () => {
    setError('');
    try {
      await invoke('requirements_signoff', { run_id: runId });
      setApproved(true);
      onChanged();
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const addAdr = async () => {
    const title = adrTitle.trim();
    if (!title) return;
    setError('');
    try {
      await invoke('adr_create', {
        run_id: runId,
        title,
        context: adrContext,
        decision: adrDecision,
        consequences: adrConsequences,
      });
      setAdrTitle('');
      setAdrContext('');
      setAdrDecision('');
      setAdrConsequences('');
      setAddAdrOpen(false);
      const rows = await invoke<AdrRow[]>('adr_list', { run_id: runId });
      setAdrs(rows);
      onChanged();
    } catch (e: unknown) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  return (
    <div className="bld-req">
      <h3>Requirements &amp; architecture</h3>

      <div className="gf-label">Refine with the Supervisor</div>
      {qa.map((item, i) => (
        <div key={i} className="bld-qa">
          <div className="q">Q: {item.q}</div>
          <div className="a">{item.a}</div>
        </div>
      ))}
      {draft && (
        <div className="bld-qa">
          <div className="q">Q: {draft.q}</div>
          <div className="a">{draft.a || '…'}</div>
        </div>
      )}
      <div className="bld-form-row">
        <input
          className="gf-input"
          placeholder="Ask about the requirements…"
          value={question}
          onChange={(e) => setQuestion(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void ask();
          }}
        />
        {busy ? (
          <button type="button" className="gf-btn danger" onClick={cancelAsk}>
            Cancel
          </button>
        ) : (
          <button type="button" className="gf-btn" disabled={busy} onClick={() => void ask()}>
            Ask
          </button>
        )}
      </div>

      <div className="bld-req-head">
        <div className="gf-label">Requirements document</div>
        <button
          type="button"
          className={`bld-chip bld-json-toggle ${editJson ? 'is-open' : ''}`}
          onClick={() => setEditJson((open) => !open)}
          aria-pressed={editJson}
        >
          {editJson ? 'Done editing JSON' : 'Edit JSON'}
        </button>
      </div>

      {loadFailed && (
        <div className="bld-error">Could not load saved requirements — showing a blank template. Saving is disabled until the document loads.</div>
      )}

      {editJson ? (
        <textarea
          className="gf-textarea bld-json-editor"
          aria-label="Requirements document JSON"
          value={doc}
          onChange={(e) => setDoc(e.target.value)}
        />
      ) : parsedDoc ? (
        <div className="bld-req-view">
          <section className="bld-req-section">
            <h4>Summary</h4>
            <textarea
              className="gf-textarea bld-req-summary"
              placeholder="What is this app for?"
              value={typeof parsedDoc.summary === 'string' ? parsedDoc.summary : ''}
              onChange={(e) => updateDoc((next) => { next.summary = e.target.value; })}
            />
          </section>

          {LIST_FIELDS.map((field) => {
            const items = listValues(parsedDoc, field.key);
            return (
              <section key={field.key} className="bld-req-section">
                <div className="bld-req-section-head">
                  <h4>{field.label} ({items.length})</h4>
                  <button
                    type="button"
                    className="bld-chip"
                    onClick={() => updateDoc((next) => { next[field.key] = [...items, '']; })}
                  >
                    Add item
                  </button>
                </div>
                {items.length === 0 ? (
                  <div className="gf-muted bld-req-empty">No {field.label.toLowerCase()} yet.</div>
                ) : (
                  <ul className="bld-req-list">
                    {items.map((item, index) => (
                      <li key={index} className="bld-req-item">
                        <span className="bld-req-bullet" aria-hidden="true" />
                        <input
                          className="gf-input bld-req-input"
                          aria-label={`${field.label} item ${index + 1}`}
                          value={item}
                          placeholder={field.placeholder}
                          onChange={(e) => {
                            const nextItems = [...items];
                            nextItems[index] = e.target.value;
                            updateDoc((next) => { next[field.key] = nextItems; });
                          }}
                        />
                        <button
                          type="button"
                          className="bld-chip bld-remove-item"
                          aria-label={`Remove ${field.label} item ${index + 1}`}
                          onClick={() => updateDoc((next) => {
                            next[field.key] = items.filter((_, i) => i !== index);
                          })}
                        >
                          Remove
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </section>
            );
          })}
        </div>
      ) : (
        <div className="bld-error">
          Requirements document is not valid JSON. Use Edit JSON to fix it.
        </div>
      )}

      <div className="bld-form-row bld-req-actions">
        <button type="button" className="gf-btn" onClick={() => void save()} disabled={loadFailed}>
          Save requirements
        </button>
        <button type="button" className="gf-btn primary" onClick={() => void signoff()} disabled={approved || loadFailed}>
          {approved ? 'Architecture signed off ✓' : 'Sign off architecture'}
        </button>
      </div>

      <div className="bld-adr-head">
        <div className="gf-label">Architecture decision records ({adrs.length})</div>
        <button
          type="button"
          className={`bld-chip bld-add-adr-btn ${addAdrOpen ? 'is-open' : ''}`}
          onClick={() => setAddAdrOpen((open) => !open)}
          aria-expanded={addAdrOpen}
        >
          {addAdrOpen ? 'Close ADR form' : 'Add ADR'}
        </button>
      </div>

      {adrs.map((a) => (
        <div key={a.id} className="bld-adr">
          <h4>{a.title}</h4>
          {a.context && <p><span className="lbl">Context: </span>{a.context}</p>}
          {a.decision && <p><span className="lbl">Decision: </span>{a.decision}</p>}
          {a.consequences && <p><span className="lbl">Consequences: </span>{a.consequences}</p>}
        </div>
      ))}

      {addAdrOpen && (
        <div className="bld-adr-form">
          <div className="bld-form-row">
            <input
              className="gf-input"
              placeholder="ADR title"
              value={adrTitle}
              onChange={(e) => setAdrTitle(e.target.value)}
            />
          </div>
          <div className="bld-form-row">
            <input
              className="gf-input"
              placeholder="Context"
              value={adrContext}
              onChange={(e) => setAdrContext(e.target.value)}
            />
            <input
              className="gf-input"
              placeholder="Decision"
              value={adrDecision}
              onChange={(e) => setAdrDecision(e.target.value)}
            />
            <input
              className="gf-input"
              placeholder="Consequences"
              value={adrConsequences}
              onChange={(e) => setAdrConsequences(e.target.value)}
            />
          </div>
          <div className="bld-form-row">
            <button type="button" className="gf-btn" onClick={() => void addAdr()} disabled={!adrTitle.trim()}>
              Save ADR
            </button>
            <button type="button" className="gf-btn" onClick={() => setAddAdrOpen(false)}>
              Cancel
            </button>
          </div>
        </div>
      )}

      {error && <div className="bld-error">{error}</div>}
    </div>
  );
}
