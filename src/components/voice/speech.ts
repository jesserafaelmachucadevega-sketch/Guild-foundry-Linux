import { invoke } from '../../lib/api';
import { convertFileSrc } from '@tauri-apps/api/core';

const SPEECH_KEY = 'media.speech_enabled';

let currentAudio: HTMLAudioElement | null = null;
let currentDone: (() => void) | null = null;
let speechGen = 0;
let speechQueue: string[] = [];
let queueDraining = false;

export function isSpeechPlaying(): boolean {
  return currentAudio !== null || queueDraining;
}

type SpeechListener = (on: boolean) => void;
const speechListeners = new Set<SpeechListener>();
export function onSpeechToggle(fn: SpeechListener): () => void {
  speechListeners.add(fn);
  return () => {
    speechListeners.delete(fn);
  };
}

export function stopSpeech() {
  speechGen += 1;
  speechQueue = [];
  queueDraining = false;
  if (currentAudio) {
    currentAudio.pause();
    currentAudio.src = '';
    currentAudio = null;
  }
  currentDone?.();
  currentDone = null;
}

async function playSingleUtterance(clean: string, myGen: number): Promise<void> {
  if (!clean || myGen !== speechGen) return;
  const path = await invoke<string>('media_speak_text', { text: clean.slice(0, 5000) });
  if (myGen !== speechGen) return;
  await new Promise<void>((resolve, reject) => {
    const audio = new Audio(convertFileSrc(path));
    currentAudio = audio;
    currentDone = resolve;
    const cleanup = () => {
      if (currentAudio === audio) {
        currentAudio = null;
        currentDone = null;
      }
    };
    audio.onended = () => {
      cleanup();
      resolve();
    };
    audio.onerror = () => {
      cleanup();
      reject(new Error('audio playback failed'));
    };
    void audio.play().catch((err) => {
      cleanup();
      reject(err);
    });
  });
}

/** Queue a completed sentence for low-latency streaming TTS playback without
 *  cancelling sentences already queued in this turn. */
export function enqueueSpeechSentence(sentence: string): void {
  const clean = sentence.replace(/```[\s\S]*?```/g, ' ').replace(/[#*_`>|]/g, '').trim();
  if (!clean) return;
  speechQueue.push(clean);
  if (queueDraining) return;
  queueDraining = true;
  const myGen = speechGen;
  void (async () => {
    try {
      while (speechQueue.length > 0 && myGen === speechGen) {
        const next = speechQueue.shift()!;
        await playSingleUtterance(next, myGen).catch(() => undefined);
      }
    } finally {
      if (myGen === speechGen) queueDraining = false;
    }
  })();
}

/** Persisted mute/unmute for agent speech output. */
export async function getSpeechEnabled(): Promise<boolean> {
  try {
    const v = await invoke<string | null>('settings_get', { key: SPEECH_KEY });
    return v === 'true';
  } catch {
    return false;
  }
}

export async function setSpeechEnabled(on: boolean): Promise<void> {
  try {
    await invoke('settings_set', { key: SPEECH_KEY, value: on ? 'true' : 'false' });
  } catch {
    /* settings unavailable — keep in-memory default */
  }
  if (!on) stopSpeech();
  speechListeners.forEach((fn) => fn(on));
}

/** Convert a recorded blob to 16 kHz mono Float32 (whisper's input format). */
async function blobToPcm16k(blob: Blob): Promise<Float32Array> {
  const arrayBuf = await blob.arrayBuffer();
  const ctx = new AudioContext();
  try {
    const decoded = await ctx.decodeAudioData(arrayBuf);
    const targetRate = 16000;
    const length = Math.max(1, Math.ceil(decoded.duration * targetRate));
    const offline = new OfflineAudioContext(1, length, targetRate);
    const source = offline.createBufferSource();
    source.buffer = decoded;
    source.connect(offline.destination);
    source.start();
    const rendered = await offline.startRendering();
    return rendered.getChannelData(0);
  } finally {
    void ctx.close();
  }
}

function float32ToBase64(pcm: Float32Array): string {
  const bytes = new Uint8Array(pcm.buffer, pcm.byteOffset, pcm.byteLength);
  let binary = '';
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

async function localSttAvailable(): Promise<boolean> {
  try {
    const st = await invoke<{ whisper_available?: boolean }>('media_local_voice_status');
    return !!st?.whisper_available;
  } catch {
    return false;
  }
}

/**
 * Speak text with the Kokoro voice (natural human speech, not the browser
 * voice). Returns when playback finishes. Any in-flight speech is stopped.
 */
export async function speakText(text: string): Promise<void> {
  const clean = text.replace(/```[\s\S]*?```/g, ' code block ').replace(/[#*_`>|]/g, '').trim();
  if (!clean) return;
  stopSpeech();
  const myGen = speechGen;
  await playSingleUtterance(clean, myGen);
}

/**
 * Full-duplex hands-free Live Voice loop using Web Audio API RMS energy VAD.
 * - Detects when the user starts speaking and triggers instant barge-in
 *   (`stopSpeech()`) if the assistant is talking.
 * - Captures speech and automatically transcribes after ~1.1s of silence.
 */
export async function startLiveVoiceSession(opts: {
  onTranscript: (text: string) => void;
  onState?: (state: 'listening' | 'speaking' | 'transcribing') => void;
  onError?: (msg: string) => void;
}): Promise<{ stop: () => void }> {
  const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
  const audioCtx = new AudioContext();
  const source = audioCtx.createMediaStreamSource(stream);
  const analyser = audioCtx.createAnalyser();
  analyser.fftSize = 1024;
  source.connect(analyser);
  const data = new Float32Array(analyser.fftSize);

  let active = true;
  let speaking = false;
  let silenceSince = 0;
  let rec: MediaRecorder | null = null;
  let chunks: Blob[] = [];
  const mime = MediaRecorder.isTypeSupported('audio/webm') ? 'audio/webm' : '';

  const transcribeBlob = async (blob: Blob) => {
    if (!blob.size || !active) return;
    opts.onState?.('transcribing');
    try {
      let text = '';
      if (await localSttAvailable()) {
        try {
          const pcm = await blobToPcm16k(blob);
          text = await invoke<string>('media_transcribe_pcm', { data_b64: float32ToBase64(pcm) });
        } catch {
          /* fall through to cloud */
        }
      }
      if (!text) {
        const base64 = await new Promise<string>((res, rej) => {
          const reader = new FileReader();
          reader.onloadend = () => res((reader.result as string).split(',')[1] ?? '');
          reader.onerror = () => rej(new Error('read failed'));
          reader.readAsDataURL(blob);
        });
        if (base64) {
          text = await invoke<string>('media_transcribe_mic', {
            audio_base64: base64,
            content_type: blob.type || 'audio/webm',
          });
        }
      }
      if (active && text.trim()) opts.onTranscript(text.trim());
    } catch (e) {
      if (active) opts.onError?.(e instanceof Error ? e.message : String(e));
    } finally {
      if (active) opts.onState?.('listening');
    }
  };

  opts.onState?.('listening');
  const interval = window.setInterval(() => {
    if (!active) return;
    analyser.getFloatTimeDomainData(data);
    let sum = 0;
    for (let i = 0; i < data.length; i++) sum += data[i] * data[i];
    const rms = Math.sqrt(sum / data.length);
    const now = Date.now();
    // Higher threshold while assistant audio is playing to avoid echo self-triggering,
    // while still allowing clear human speech to barge in immediately.
    const threshold = isSpeechPlaying() ? 0.055 : 0.022;

    if (rms > threshold) {
      silenceSince = 0;
      if (!speaking) {
        speaking = true;
        if (isSpeechPlaying()) stopSpeech();
        opts.onState?.('speaking');
        chunks = [];
        try {
          rec = new MediaRecorder(stream, mime ? { mimeType: mime } : undefined);
          rec.ondataavailable = (e) => {
            if (e.data.size > 0) chunks.push(e.data);
          };
          rec.start();
        } catch {
          speaking = false;
        }
      }
    } else if (speaking) {
      if (!silenceSince) silenceSince = now;
      if (now - silenceSince >= 1100) {
        speaking = false;
        silenceSince = 0;
        const finished = rec;
        const captured = chunks;
        rec = null;
        chunks = [];
        if (finished && finished.state !== 'inactive') {
          finished.onstop = () => {
            const blob = new Blob(captured, { type: finished.mimeType || 'audio/webm' });
            void transcribeBlob(blob);
          };
          finished.stop();
        }
      }
    }
  }, 80);

  return {
    stop: () => {
      active = false;
      window.clearInterval(interval);
      try {
        if (rec && rec.state !== 'inactive') rec.stop();
      } catch {
        /* ignore */
      }
      stream.getTracks().forEach((t) => t.stop());
      void audioCtx.close();
    },
  };
}

/**
 * Record from the microphone until `stop()` is called, then transcribe.
 * Returns a controller: call `stop()` to finish and get the transcript text.
 */
export async function startMicRecording(): Promise<{
  stop: () => Promise<string>;
  cancel: () => void;
}> {
  const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
  const mime = MediaRecorder.isTypeSupported('audio/webm') ? 'audio/webm' : '';
  let rec: MediaRecorder;
  try {
    rec = new MediaRecorder(stream, mime ? { mimeType: mime } : undefined);
  } catch (e) {
    stream.getTracks().forEach((t) => t.stop());
    throw e;
  }
  const chunks: Blob[] = [];
  let cancelled = false;
  rec.ondataavailable = (e) => {
    if (e.data.size > 0) chunks.push(e.data);
  };
  const done = new Promise<string>((resolve, reject) => {
    rec.onstop = () => {
      stream.getTracks().forEach((t) => t.stop());
      if (cancelled) {
        resolve('');
        return;
      }
      const blob = new Blob(chunks, { type: rec.mimeType || 'audio/webm' });
      void (async () => {
        try {
          if (!blob.size) throw new Error('empty recording — no audio captured');
          // Local-first: a configured Whisper model transcribes fully offline.
          // If local fails for any reason, fall back to cloud STT.
          if (await localSttAvailable()) {
            try {
              const pcm = await blobToPcm16k(blob);
              resolve(await invoke<string>('media_transcribe_pcm', { data_b64: float32ToBase64(pcm) }));
              return;
            } catch {
              /* fall through to cloud transcription */
            }
          }
          const base64 = await new Promise<string>((res, rej) => {
            const reader = new FileReader();
            reader.onloadend = () => res((reader.result as string).split(',')[1] ?? '');
            reader.onerror = () => rej(new Error('failed to read recording'));
            reader.readAsDataURL(blob);
          });
          if (!base64) throw new Error('empty recording — no audio captured');
          resolve(
            await invoke<string>('media_transcribe_mic', {
              audio_base64: base64,
              content_type: blob.type || 'audio/webm',
            }),
          );
        } catch (e) {
          reject(e);
        }
      })();
    };
    rec.onerror = () => {
      stream.getTracks().forEach((t) => t.stop());
      reject(new Error('recording failed'));
    };
  });
  rec.start();
  return {
    stop: () => {
      if (rec.state !== 'inactive') rec.stop();
      return done;
    },
    cancel: () => {
      cancelled = true;
      try {
        if (rec.state !== 'inactive') rec.stop();
      } catch {
        /* already inactive */
      }
      stream.getTracks().forEach((t) => t.stop());
    },
  };
}
