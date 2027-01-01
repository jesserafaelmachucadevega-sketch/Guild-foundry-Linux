// SPDX-License-Identifier: Apache-2.0
// Pre-populated LLM provider presets — researched V1 handshake (models) URLs.
// The handshake in src-tauri/src/providers.rs does GET {base_url}{models_path}
// with `Authorization: Bearer <key>` (except google/anthropic/ollama families).
// All entries below are OpenAI-compatible unless noted.

import type { ProviderKind } from './providers';

export interface ProviderTemplate {
  /** Stable template id (used as default name slug). */
  id: string;
  /** Display name shown in the Provider dropdown. */
  name: string;
  kind: ProviderKind;
  base_url: string;
  models_path: string;
  /** Full handshake URL for display (base + models path). */
  handshakeUrl: string;
  keyPlaceholder: string;
  help: string;
}

const t = (
  id: string,
  name: string,
  kind: ProviderKind,
  base_url: string,
  models_path: string,
  keyPlaceholder: string,
  help: string,
): ProviderTemplate => ({
  id,
  name,
  kind,
  base_url,
  models_path,
  handshakeUrl: `${base_url.replace(/\/$/, '')}${models_path}`,
  keyPlaceholder,
  help,
});

export const PROVIDER_TEMPLATES: ProviderTemplate[] = [
  t(
    'openai',
    'OpenAI',
    'openai',
    'https://api.openai.com/v1',
    '/models',
    'sk-…',
    'Get a key at platform.openai.com → API keys. Handshake: GET /v1/models.',
  ),
  t(
    'anthropic',
    'Anthropic (Claude)',
    'anthropic',
    'https://api.anthropic.com',
    '/v1/models',
    'sk-ant-…',
    'Get a key at console.anthropic.com → API Keys. Uses x-api-key + anthropic-version headers and native prompt caching.',
  ),
  t(
    'google-gemini',
    'Google Gemini (AI Studio)',
    'google',
    'https://generativelanguage.googleapis.com/v1beta',
    '/models',
    'AIza… (Gemini API key)',
    'Get a key in Google AI Studio (aistudio.google.com → Get API key). Uses x-goog-api-key header auth.',
  ),
  t(
    'openrouter',
    'OpenRouter',
    'openrouter',
    'https://openrouter.ai/api/v1',
    '/models',
    'sk-or-v1-…',
    'Get a key at openrouter.ai → Keys. Unified gateway to 200+ cloud models (supports :free models and native vision/reasoning metadata).',
  ),
  t(
    'deepseek',
    'DeepSeek',
    'openai-compatible',
    'https://api.deepseek.com',
    '/models',
    'sk-… (DeepSeek API key)',
    'Get a key at platform.deepseek.com. OpenAI-compatible chat + reasoning streams.',
  ),
  t(
    'xai',
    'xAI (Grok)',
    'openai-compatible',
    'https://api.x.ai/v1',
    '/models',
    'xai-…',
    'Get a key at console.x.ai. OpenAI-compatible chat + vision + models.',
  ),
  t(
    'mistral',
    'Mistral (Mistral AI)',
    'openai-compatible',
    'https://api.mistral.ai/v1',
    '/models',
    'Mistral API key',
    'Get a key at console.mistral.ai. OpenAI-compatible chat + models.',
  ),
  t(
    'groq',
    'Groq',
    'openai-compatible',
    'https://api.groq.com/openai/v1',
    '/models',
    'gsk_…',
    'Get a key at console.groq.com → API Keys. Ultra-fast LPU inference, OpenAI-compatible.',
  ),
  t(
    'cerebras',
    'Cerebras',
    'openai-compatible',
    'https://api.cerebras.ai/v1',
    '/models',
    'csk-…',
    'Get a key at cloud.cerebras.ai. Wafer-scale ultra-low-latency OpenAI-compatible API.',
  ),
  t(
    'fireworks',
    'Fireworks AI',
    'openai-compatible',
    'https://api.fireworks.ai/inference/v1',
    '/models',
    'fw_…',
    'Get a key at fireworks.ai → API Keys. Fast serverless open-weight models.',
  ),
  t(
    'together',
    'Together AI',
    'openai-compatible',
    'https://api.together.xyz/v1',
    '/models',
    'Together API key',
    'Get a key at api.together.xyz → Settings. OpenAI-compatible chat + open-weight catalog.',
  ),
  t(
    'nvidia',
    'NVIDIA (Build / NIM)',
    'openai-compatible',
    'https://integrate.api.nvidia.com/v1',
    '/models',
    'nvapi-…',
    'Get a key at build.nvidia.com → Generate Key. All NIM endpoints share this base.',
  ),
  t(
    'deepinfra',
    'DeepInfra',
    'openai-compatible',
    'https://api.deepinfra.com/v1/openai',
    '/models',
    'DeepInfra token',
    'Base is /v1/openai (OpenAI-compat layer). Handshake: GET /v1/openai/models.',
  ),
  t(
    'huggingface-router',
    'Hugging Face Inference Router',
    'openai-compatible',
    'https://router.huggingface.co/v1',
    '/models',
    'hf_…',
    'Get a token at huggingface.co/settings/tokens. Unified OpenAI-compatible router across HF inference providers.',
  ),
  t(
    'perplexity',
    'Perplexity',
    'openai-compatible',
    'https://api.perplexity.ai',
    '/orchestrator/v1/models',
    'pplx-…',
    'Get a key at perplexity.ai/settings/api. Live web-grounded Sonar models.',
  ),
  t(
    'cohere',
    'Cohere (OpenAI-compat)',
    'openai-compatible',
    'https://api.cohere.ai/compatibility/v1',
    '/models',
    'Cohere API key',
    'Get a key at dashboard.cohere.com. Uses Cohere OpenAI-compatibility layer.',
  ),
  t(
    'siliconflow',
    'SiliconFlow',
    'openai-compatible',
    'https://api.siliconflow.com/v1',
    '/models',
    'sk-… (SiliconFlow)',
    'Global endpoint shown (CN endpoint: https://api.siliconflow.cn/v1). Key at cloud.siliconflow.com → API keys.',
  ),
  t(
    'azure-openai',
    'Microsoft Azure (OpenAI)',
    'azure-openai',
    'https://YOUR-RESOURCE.openai.azure.com/openai/v1',
    '/models',
    'Azure OpenAI API key',
    'Replace YOUR-RESOURCE with your Azure resource name. Uses Azure api-key header auth on /openai/v1.',
  ),
  // --- Coding agents driven through a local CLI (no endpoint) ---
  t(
    'command-code',
    'Command Code (coding only)',
    'command-code',
    '',
    '',
    '',
    'Coding only. Runs the Command Code CLI headlessly (`cmd -p`) on this machine: every request loads a full coding-agent context — measured 14,834 input tokens for a one-word answer. Excellent for real coding work, expensive for chat. Sign in once by running `cmd` in a terminal. Answers arrive in one piece, not word by word. Leave the model blank to use your Command Code default.',
  ),
  // --- Local model servers (no API key required on localhost) ---
  t(
    'ollama',
    'Ollama (Local)',
    'ollama',
    'http://localhost:11434',
    '/api/tags',
    'No key needed (local)',
    'Ollama serves models locally. The models list comes from GET /api/tags. No API key required — just run `ollama serve`.',
  ),
  t(
    'lm-studio',
    'LM Studio (Local)',
    'openai-compatible',
    'http://localhost:1234/v1',
    '/models',
    'No key needed (local)',
    'LM Studio runs models locally with an OpenAI-compatible server. Start it from the Developer section in LM Studio; default endpoint http://localhost:1234/v1.',
  ),
  t(
    'llamacpp-server',
    'llama.cpp Server (Local)',
    'openai-compatible',
    'http://localhost:8080/v1',
    '/models',
    'No key needed (local)',
    'Connect to a local `llama-server` instance (default http://localhost:8080/v1). No API key required.',
  ),
  t(
    'vllm-local',
    'vLLM / SGLang / Unsloth (Local)',
    'openai-compatible',
    'http://localhost:8000/v1',
    '/models',
    'No key needed (local)',
    'Serve a local or fine-tuned model with vLLM, SGLang, or Unsloth on port 8000 (default http://localhost:8000/v1). No API key required.',
  ),
  t(
    'jan',
    'Jan (Local)',
    'openai-compatible',
    'http://localhost:1337/v1',
    '/models',
    'No key needed (local)',
    'Jan is a local-first AI desktop. Point this at your Jan server (default http://localhost:1337/v1). No API key — models run on-device.',
  ),
];

export function templateByName(name: string): ProviderTemplate | undefined {
  return PROVIDER_TEMPLATES.find((p) => p.name.toLowerCase() === name.trim().toLowerCase());
}
