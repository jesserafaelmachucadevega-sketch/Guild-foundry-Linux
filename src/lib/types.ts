// Shared types for Guild Foundry AI (renderer + main agree on these shapes).

export type ViewMode = 'desktop' | 'compact' | 'pwa';
export type Workspace = 'builder' | 'conference';

export type { ProviderKind, ModelInfo } from './providers';

export type ConnectionStatus =
  | { state: 'idle' }
  | { state: 'checking' }
  | { state: 'connected'; latencyMs: number }
  | { state: 'error'; code: number | string; detail: string };

export interface ChatMessage {
  id: string;
  role: 'user' | 'assistant' | 'system' | 'winner';
  content: string;
  /** Optional streamed reasoning / thinking trace shown in a collapsible accordion. */
  reasoning?: string;
  modelId?: string;
  modelName?: string;
  createdAt: number;
  parentId?: string | null;
  artifacts?: Artifact[];
}

export type ArtifactKind = 'poll' | 'checklist' | 'slider' | 'card' | 'whiteboard' | 'sticky';

export interface WhiteboardNote {
  id?: string;
  /** Position as percentage of board width/height (0-100). */
  x: number;
  y: number;
  color?: string;
  title?: string;
  body?: string;
}

export interface Artifact {
  kind: ArtifactKind;
  title: string;
  // poll
  options?: string[];
  // checklist
  items?: { label: string; checked: boolean }[];
  // slider
  min?: number;
  max?: number;
  value?: number;
  // card, sticky
  body?: string;
  // sticky, whiteboard notes
  color?: string;
  // whiteboard
  notes?: WhiteboardNote[];
}

export interface AgentConfig {
  id: string;
  name: string;
  systemPrompt: string;
  providerId: string;
  modelId: string;
}

export interface ToastMsg {
  id: number;
  text: string;
}

export type BuildPhase =
  | 'DISCOVERY'
  | 'PLANNING'
  | 'AWAITING_USER_APPROVAL'
  | 'IMPLEMENTATION'
  | 'BUILDING'
  | 'TESTING'
  | 'FIXING'
  | 'READY';

export interface ProjectFile {
  path: string;
  content: string;
  updatedAt: number;
}

export interface PermissionRule {
  agentId: string;
  tool: string;
  mode: 'ALLOW_ALWAYS' | 'ASK_USER' | 'DENY';
}

export interface Diagnostics {
  models: { modelId: string; state: string }[];
  memoryMb: number;
  tokensPerSec: number;
  buildWorker: string;
}
