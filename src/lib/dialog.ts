// SPDX-License-Identifier: Apache-2.0
// Native folder / file picker backed by @tauri-apps/plugin-dialog.
// Returns null if the user cancels or if running outside the desktop app.

import { open } from '@tauri-apps/plugin-dialog';
import { isDesktop } from './api';

export async function pickFolder(title = 'Choose a folder'): Promise<string | null> {
  if (!isDesktop()) return null;
  try {
    const selected = await open({ directory: true, multiple: false, title });
    if (typeof selected === 'string' && selected.trim()) return selected;
    return null;
  } catch {
    return null;
  }
}

export async function pickFile(
  title = 'Choose a file',
  extensions?: string[],
): Promise<string | null> {
  if (!isDesktop()) return null;
  try {
    const selected = await open({
      directory: false,
      multiple: false,
      title,
      filters: extensions ? [{ name: 'Files', extensions }] : undefined,
    });
    if (typeof selected === 'string' && selected.trim()) return selected;
    return null;
  } catch {
    return null;
  }
}
