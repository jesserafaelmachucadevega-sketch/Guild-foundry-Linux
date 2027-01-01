// SPDX-License-Identifier: Apache-2.0
// Global Simple / Pro UI density mode.
// Defaults to 'simple' so everyday users get clean plain-English workspaces
// without developer clutter, while 'pro' auto-expands advanced engineering
// panels (state machines, model tuning, composite memory keys, raw MCP/tools).

import { useEffect, useState } from 'react';
import { invoke, isDesktop } from './api';

export type UiMode = 'simple' | 'pro';

const KEY = 'ui.mode';
let currentMode: UiMode = 'simple';
let loaded = false;
const listeners = new Set<(m: UiMode) => void>();

export function getUiMode(): UiMode {
  return currentMode;
}

export async function initUiMode(): Promise<UiMode> {
  if (loaded) return currentMode;
  loaded = true;
  if (!isDesktop()) {
    try {
      const v = window.localStorage.getItem(KEY);
      if (v === 'pro' || v === 'simple') currentMode = v;
    } catch {
      /* ignore */
    }
    return currentMode;
  }
  try {
    const v = await invoke<string | null>('settings_get', { key: KEY });
    if (v === 'pro' || v === 'simple') {
      currentMode = v;
      listeners.forEach((fn) => fn(currentMode));
    }
  } catch {
    /* keep default simple */
  }
  return currentMode;
}

export async function setUiMode(next: UiMode): Promise<void> {
  currentMode = next;
  listeners.forEach((fn) => fn(next));
  try {
    window.localStorage.setItem(KEY, next);
  } catch {
    /* ignore */
  }
  if (isDesktop()) {
    await invoke('settings_set', { key: KEY, value: next }).catch(() => undefined);
  }
}

export function useUiMode(): [UiMode, (next: UiMode) => void] {
  const [mode, setMode] = useState<UiMode>(currentMode);
  useEffect(() => {
    void initUiMode().then((m) => setMode(m));
    const fn = (m: UiMode) => setMode(m);
    listeners.add(fn);
    return () => {
      listeners.delete(fn);
    };
  }, []);
  const update = (next: UiMode) => {
    void setUiMode(next);
  };
  return [mode, update];
}
