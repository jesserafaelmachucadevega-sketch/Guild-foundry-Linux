import { invoke } from '../../lib/api';
import { convertFileSrc } from '@tauri-apps/api/core';

const SPEECH_KEY = 'media.speech_enabled';

let currentAudio: HTMLAudioElement | null = null;
let currentDone: (() => void) | null = null;
let speechGen = 0;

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
  if (currentAudio) {
    currentAudio.pause();
    currentAudio.src = '';
    currentAudio = null;
  }
  currentDone?.();
  currentDone = null;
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
  const path = await invoke<string>('media_speak_text', { text: clean.slice(0, 5000) });
  // If user muted or started another utterance while synthesis was in flight, abort silently.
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
