import React, { useEffect, useRef, useState } from 'react';
import {
  getSpeechEnabled,
  onSpeechToggle,
  setSpeechEnabled,
  startLiveVoiceSession,
  startMicRecording,
  stopSpeech,
} from './speech';

interface Props {
  /** Transcript lands here — the parent puts it in its input or sends it. */
  onTranscript: (text: string) => void;
  onToast: (msg: string) => void;
  disabled?: boolean;
}

/**
 * Mic button (record → transcribe → text) + speech mute/unmute toggle.
 * Speech mute stays enabled even while an agent/debate is active so the user
 * can always silence playback immediately.
 */
export function VoiceControls({ onTranscript, onToast, disabled }: Props) {
  const [speechOn, setSpeechOn] = useState(false);
  const [recording, setRecording] = useState(false);
  const [working, setWorking] = useState(false);
  const [liveMode, setLiveMode] = useState(false);
  const [liveState, setLiveState] = useState<'listening' | 'speaking' | 'transcribing'>('listening');
  const startingRef = useRef(false);
  const recRef = useRef<{ stop: () => Promise<string>; cancel: () => void } | null>(null);
  const liveRef = useRef<{ stop: () => void } | null>(null);

  useEffect(() => {
    let cancelled = false;
    void getSpeechEnabled().then((on) => {
      if (!cancelled) setSpeechOn(on);
    });
    const off = onSpeechToggle((on) => {
      if (!cancelled) setSpeechOn(on);
    });
    return () => {
      cancelled = true;
      off();
      stopSpeech();
      liveRef.current?.stop();
      liveRef.current = null;
      const rec = recRef.current;
      recRef.current = null;
      rec?.cancel();
    };
  }, []);

  const toggleLiveVoice = async () => {
    if (liveMode) {
      liveRef.current?.stop();
      liveRef.current = null;
      setLiveMode(false);
      onToast('Live Voice stopped');
      return;
    }
    if (recording) {
      recRef.current?.cancel();
      recRef.current = null;
      setRecording(false);
    }
    try {
      if (!speechOn) {
        setSpeechOn(true);
        await setSpeechEnabled(true);
      }
      liveRef.current = await startLiveVoiceSession({
        onTranscript: (text) => onTranscript(text),
        onState: (st) => setLiveState(st),
        onError: (msg) => onToast(`Live Voice: ${msg}`),
      });
      setLiveMode(true);
      onToast('Live Voice active — speak naturally; interrupt anytime to barge in');
    } catch {
      setLiveMode(false);
      onToast('Microphone unavailable for Live Voice');
    }
  };

  const toggleSpeech = async () => {
    const next = !speechOn;
    setSpeechOn(next);
    await setSpeechEnabled(next);
    onToast(next ? 'Speech on — agent replies will be read aloud' : 'Speech off');
  };

  const toggleMic = async () => {
    if (startingRef.current) return;
    if (recording) {
      const rec = recRef.current;
      if (!rec) {
        setRecording(false);
        return;
      }
      setWorking(true);
      try {
        const text = await rec.stop();
        if (text.trim()) onTranscript(text.trim());
        else onToast('Did not catch that — try again');
      } catch (e) {
        onToast(`Mic failed: ${e instanceof Error ? e.message : String(e)}`);
      } finally {
        recRef.current = null;
        setRecording(false);
        setWorking(false);
      }
      return;
    }
    startingRef.current = true;
    try {
      recRef.current = await startMicRecording();
      setRecording(true);
    } catch {
      recRef.current = null;
      setRecording(false);
      onToast('Microphone unavailable — check browser permission');
    } finally {
      startingRef.current = false;
    }
  };

  return (
    <span className="gf-row" style={{ gap: 4 }}>
      <button
        className={`gf-icon-btn${recording ? ' gf-rec' : ''}`}
        onClick={() => void toggleMic()}
        disabled={liveMode || (!recording && disabled) || working}
        title={recording ? 'Stop and transcribe' : 'Dictate (push-to-talk)'}
      >
        {working ? '…' : recording ? 'Stop' : 'Mic'}
      </button>
      <button
        className={`gf-icon-btn${liveMode ? ' gf-rec' : ''}`}
        onClick={() => void toggleLiveVoice()}
        disabled={recording || working}
        title="Full-duplex Live Voice (auto VAD + instant barge-in)"
      >
        {liveMode
          ? liveState === 'speaking'
            ? 'Live ●'
            : liveState === 'transcribing'
              ? 'Live …'
              : 'Live'
          : 'Live Voice'}
      </button>
      <button
        className="gf-icon-btn"
        onClick={() => void toggleSpeech()}
        title={speechOn ? 'Mute speech' : 'Unmute speech'}
      >
        {speechOn ? 'Sound on' : 'Muted'}
      </button>
    </span>
  );
}
