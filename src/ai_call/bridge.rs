//! Call audio bridge between WhatsApp VoIP, ElevenLabs Agents, Live Monitor,
//! and zero-drop Human Takeover.
//!
//! Architecture & invariants:
//! - Pre-warmed microphone (Gap #1): physical `AudioInput` is opened when the
//!   call starts; while in `AiActive` mode its frames are drained and discarded
//!   so speaker audio never feeds back, while `AudioOutput` keeps `FarEnd` fed
//!   so AEC3 stays converged for an instant (<10 ms) Takeover.
//! - Non-blocking `output_tx` tap (Gap #2): peer frames from WhatsApp VoIP are
//!   forwarded to ElevenLabs via `try_send` into a bounded channel so network
//!   stalls can never back up `SPEAKER_QUEUE` (5 frames / ~300 ms).
//! - Drift-free 60 ms `VecDeque<i16>` pacer (Gap #2 & #4): inbound AI audio is
//!   buffered in a carry-over `VecDeque<i16>` and drained in exact 960-sample
//!   frames on `tokio::time::interval(60 ms)`. Both `AiSessionEvent::Interrupt`
//!   and `takeover()` flush the buffer immediately.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::ai_call::elevenlabs::{AiCallPromptConfig, AiSessionEvent, ElevenLabsSession};
use crate::call_audio::{FRAME_SAMPLES, SPEAKER_QUEUE};

const MODE_AI_ACTIVE: u8 = 0;
const MODE_HUMAN_TAKEOVER: u8 = 1;
const MAX_TRANSCRIPT_TURNS: usize = 80;
/// Cap AI playback buffer to ~15 seconds at 16 kHz to bound memory.
const MAX_AI_QUEUE_SAMPLES: usize = 16_000 * 15;

/// Who currently drives the outbound microphone audio of an AI call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiCallControlMode {
    AiActive,
    HumanTakeover,
}

impl AiCallControlMode {
    fn from_u8(val: u8) -> Self {
        if val == MODE_HUMAN_TAKEOVER {
            Self::HumanTakeover
        } else {
            Self::AiActive
        }
    }
}

/// Speaker label for a live transcript row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptSpeaker {
    Peer,
    Ai,
}

/// One live utterance shown in the call screen's transcript panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptTurn {
    pub speaker: TranscriptSpeaker,
    pub text: String,
}

/// Snapshot pushed to the UI for an active AI-driven call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiCallUpdate {
    pub generation: u64,
    pub mode: AiCallControlMode,
    pub live_monitor: bool,
    pub connected: bool,
    /// True once the ElevenLabs agent ended the call cleanly (`end_call`) and
    /// final farewell audio finished draining, requesting WhatsApp hangup.
    pub auto_hangup: bool,
    pub ai_speaking: bool,
    pub prospect_name: String,
    pub company: String,
    pub error: Option<String>,
    pub transcript: Vec<TranscriptTurn>,
}

/// Parameters required to launch an ElevenLabs AI call.
#[derive(Clone, Debug)]
pub struct AiCallLaunchConfig {
    pub api_key: Zeroizing<String>,
    pub prompt: AiCallPromptConfig,
    pub live_monitor: bool,
    pub max_duration_secs: u32,
}

struct SharedState {
    mode: AtomicU8,
    live_monitor: AtomicBool,
    activated: AtomicBool,
    /// Carry-over sample buffer for smooth 60 ms pacing without chunk-boundary clicks.
    ai_queue: Mutex<VecDeque<i16>>,
    /// Most recent 60 ms frame emitted by the AI, mixed into local speaker when Live Monitor is ON.
    latest_ai_frame: Mutex<Option<Vec<i16>>>,
    /// Active ElevenLabs audio intake channel (populated once CallPhase::Active fires).
    el_audio_tx: Mutex<Option<async_channel::Sender<Vec<i16>>>>,
    /// Active ElevenLabs session handle (dropped/stopped on Takeover or Shutdown).
    el_session: Mutex<Option<ElevenLabsSession>>,
    /// Current UI-facing snapshot.
    snapshot: Mutex<AiCallUpdate>,
    /// Channel delivering snapshot updates to the worker / UI.
    updates_tx: async_channel::Sender<AiCallUpdate>,
    /// Optional non-blocking call recording tap.
    recording_tap: Option<crate::call_recording::RecordingTapHub>,
}

impl SharedState {
    fn mode(&self) -> AiCallControlMode {
        AiCallControlMode::from_u8(self.mode.load(Ordering::Acquire))
    }

    fn publish(&self) {
        if let Ok(snap) = self.snapshot.lock() {
            let _ = self.updates_tx.try_send(snap.clone());
        }
    }

    fn flush_ai_queue(&self) {
        if let Ok(mut queue) = self.ai_queue.lock() {
            queue.clear();
        }
        if let Ok(mut latest) = self.latest_ai_frame.lock() {
            *latest = None;
        }
    }
}

/// Owns the background audio routing tasks and ElevenLabs session lifecycle for one call.
pub struct AiCallBridge {
    shared: Arc<SharedState>,
    launch: Mutex<Option<AiCallLaunchConfig>>,
    shutdown_tx: watch::Sender<bool>,
}

impl AiCallBridge {
    /// Spawns the audio router around the physical mic/speaker channels.
    ///
    /// Returns:
    /// - `AiCallBridge` control handle (owned by `Call`)
    /// - `voip_mic_rx`: pass into `voip.call(&peer).audio(voip_mic_rx, voip_speaker_tx)`
    /// - `voip_speaker_tx`: pass into `voip.call(&peer).audio(voip_mic_rx, voip_speaker_tx)`
    /// - `updates_rx`: receive `AiCallUpdate` snapshots for the UI
    #[allow(clippy::type_complexity)]
    pub fn spawn(
        generation: u64,
        config: AiCallLaunchConfig,
        phys_mic_rx: async_channel::Receiver<Vec<i16>>,
        phys_speaker_tx: async_channel::Sender<Vec<i16>>,
    ) -> (
        Self,
        async_channel::Receiver<Vec<i16>>,
        async_channel::Sender<Vec<i16>>,
        async_channel::Receiver<AiCallUpdate>,
    ) {
        Self::spawn_with_tap(generation, config, phys_mic_rx, phys_speaker_tx, None)
    }

    /// Spawns the audio router around the physical mic/speaker channels with an optional recording tap.
    #[allow(clippy::type_complexity)]
    pub fn spawn_with_tap(
        generation: u64,
        config: AiCallLaunchConfig,
        phys_mic_rx: async_channel::Receiver<Vec<i16>>,
        phys_speaker_tx: async_channel::Sender<Vec<i16>>,
        recording_tap: Option<crate::call_recording::RecordingTapHub>,
    ) -> (
        Self,
        async_channel::Receiver<Vec<i16>>,
        async_channel::Sender<Vec<i16>>,
        async_channel::Receiver<AiCallUpdate>,
    ) {
        let (voip_mic_tx, voip_mic_rx) = async_channel::bounded::<Vec<i16>>(4);
        let (voip_speaker_tx, voip_speaker_rx) = async_channel::bounded::<Vec<i16>>(SPEAKER_QUEUE);
        let (updates_tx, updates_rx) = async_channel::bounded::<AiCallUpdate>(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let initial = AiCallUpdate {
            generation,
            mode: AiCallControlMode::AiActive,
            live_monitor: config.live_monitor,
            connected: false,
            ai_speaking: false,
            prospect_name: config.prompt.prospect_name.clone(),
            company: config.prompt.company.clone(),
            error: None,
            transcript: Vec::new(),
            auto_hangup: false,
        };

        let shared = Arc::new(SharedState {
            mode: AtomicU8::new(MODE_AI_ACTIVE),
            live_monitor: AtomicBool::new(config.live_monitor),
            activated: AtomicBool::new(false),
            ai_queue: Mutex::new(VecDeque::with_capacity(FRAME_SAMPLES * 8)),
            latest_ai_frame: Mutex::new(None),
            el_audio_tx: Mutex::new(None),
            el_session: Mutex::new(None),
            snapshot: Mutex::new(initial),
            updates_tx,
            recording_tap,
        });
        shared.publish();

        // Task 1: Non-blocking peer audio tap (WhatsApp -> ElevenLabs + Live Monitor speaker).
        tokio::spawn(peer_rx_loop(
            Arc::clone(&shared),
            voip_speaker_rx,
            phys_speaker_tx,
            shutdown_rx.clone(),
        ));

        // Task 2: Outbound 60 ms pacer / Takeover switch (AI or Physical Mic -> WhatsApp).
        tokio::spawn(outbound_loop(
            Arc::clone(&shared),
            phys_mic_rx,
            voip_mic_tx,
            shutdown_rx,
        ));

        (
            Self {
                shared,
                launch: Mutex::new(Some(config)),
                shutdown_tx,
            },
            voip_mic_rx,
            voip_speaker_tx,
            updates_rx,
        )
    }

    /// Starts the ElevenLabs WebSocket session once WhatsApp media is live (`CallPhase::Active`).
    /// Safe to call multiple times; only activates once and never after Takeover.
    pub fn activate(&self) {
        if self.shared.mode() == AiCallControlMode::HumanTakeover {
            return;
        }
        if self.shared.activated.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(config) = self.launch.lock().ok().and_then(|mut guard| guard.take()) else {
            return;
        };
        let shared = Arc::clone(&self.shared);
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            // Give WhatsApp's peer media path ~600 ms after RelayAllocated so the
            // opening greeting is not lost before the remote phone unmutes audio.
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(600)) => {}
            }
            if *shutdown_rx.borrow() || shared.mode() == AiCallControlMode::HumanTakeover {
                return;
            }

            let session = ElevenLabsSession::spawn(config.api_key, config.prompt);
            let audio_tx = session.audio_tx.clone();
            let events_rx = session.events_rx.clone();
            let tool_result_tx = session.tool_result_tx.clone();

            if let Ok(mut slot) = shared.el_audio_tx.lock() {
                *slot = Some(audio_tx);
            }
            if let Ok(mut slot) = shared.el_session.lock() {
                *slot = Some(session);
            }

            elevenlabs_event_loop(
                shared,
                events_rx,
                tool_result_tx,
                config.max_duration_secs,
                shutdown_rx,
            )
            .await;
        });
    }

    /// Toggles Live Monitor (local speaker playback of peer + AI audio) mid-call.
    pub fn set_live_monitor(&self, enabled: bool) {
        self.shared.live_monitor.store(enabled, Ordering::Release);
        if let Ok(mut snap) = self.shared.snapshot.lock() {
            snap.live_monitor = enabled;
        }
        self.shared.publish();
    }

    /// Atomically switches the live call from ElevenLabs AI to the user's physical microphone.
    ///
    /// Flushes any queued AI audio immediately and closes the ElevenLabs WebSocket without
    /// touching or dropping the WhatsApp VoIP session.
    pub fn takeover(&self) {
        let prev = self
            .shared
            .mode
            .swap(MODE_HUMAN_TAKEOVER, Ordering::AcqRel);
        if prev == MODE_HUMAN_TAKEOVER {
            return;
        }
        log::info!("[AI-CALL] switching to HumanTakeover");
        self.shared.flush_ai_queue();
        if let Ok(mut slot) = self.shared.el_audio_tx.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.shared.el_session.lock()
            && let Some(session) = slot.take()
        {
            session.stop();
        }
        if let Ok(mut snap) = self.shared.snapshot.lock() {
            snap.mode = AiCallControlMode::HumanTakeover;
            snap.ai_speaking = false;
            snap.error = None;
        }
        self.shared.publish();
    }

    /// Stops all background tasks and closes any active ElevenLabs session.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.shared.flush_ai_queue();
        if let Ok(mut slot) = self.shared.el_audio_tx.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.shared.el_session.lock()
            && let Some(session) = slot.take()
        {
            session.stop();
        }
    }
}

impl Drop for AiCallBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Mixes two `i16` PCM frames with saturation so Live Monitor never clips or wraps.
pub fn mix_saturating(a: &[i16], b: &[i16]) -> Vec<i16> {
    let len = a.len().max(b.len());
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let sa = i32::from(a.get(i).copied().unwrap_or(0));
        let sb = i32::from(b.get(i).copied().unwrap_or(0));
        let sum = (sa + sb).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        out.push(sum);
    }
    out
}

/// Drains exactly `frame_len` samples from a carry-over queue.
///
/// Returns `(frame, had_speech)` so callers can track whether the AI is currently speaking.
pub fn drain_paced_frame(queue: &mut VecDeque<i16>, frame_len: usize) -> (Vec<i16>, bool) {
    if queue.is_empty() {
        return (vec![0_i16; frame_len], false);
    }
    let take = queue.len().min(frame_len);
    let mut frame = Vec::with_capacity(frame_len);
    for _ in 0..take {
        if let Some(sample) = queue.pop_front() {
            frame.push(sample);
        }
    }
    if frame.len() < frame_len {
        frame.resize(frame_len, 0);
    }
    (frame, true)
}

async fn peer_rx_loop(
    shared: Arc<SharedState>,
    voip_speaker_rx: async_channel::Receiver<Vec<i16>>,
    phys_speaker_tx: async_channel::Sender<Vec<i16>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }
            frame = voip_speaker_rx.recv() => {
                let Ok(peer_frame) = frame else {
                    return;
                };
                if let Some(tap) = &shared.recording_tap {
                    tap.push_remote_audio(&peer_frame);
                }
                match shared.mode() {
                    AiCallControlMode::AiActive => {
                        // Gap #2: strictly non-blocking try_send so WS lag never stalls SPEAKER_QUEUE.
                        if let Ok(guard) = shared.el_audio_tx.lock()
                            && let Some(tx) = guard.as_ref()
                        {
                            let _ = tx.try_send(peer_frame.clone());
                        }
                        if shared.live_monitor.load(Ordering::Acquire) {
                            let ai_frame = shared
                                .latest_ai_frame
                                .lock()
                                .ok()
                                .and_then(|mut g| g.take());
                            let mixed = match ai_frame {
                                Some(ai) => mix_saturating(&peer_frame, &ai),
                                None => peer_frame,
                            };
                            let _ = phys_speaker_tx.try_send(mixed);
                        }
                    }
                    AiCallControlMode::HumanTakeover => {
                        let _ = phys_speaker_tx.try_send(peer_frame);
                    }
                }
            }
        }
    }
}

async fn outbound_loop(
    shared: Arc<SharedState>,
    phys_mic_rx: async_channel::Receiver<Vec<i16>>,
    voip_mic_tx: async_channel::Sender<Vec<i16>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    // Gap #2: drift-free 60 ms interval for 960-sample frames at 16 kHz.
    let mut ticker = tokio::time::interval(Duration::from_millis(60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        match shared.mode() {
            AiCallControlMode::AiActive => {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return;
                        }
                    }
                    // Gap #1: keep pre-warmed physical mic drained & discarded during AiActive.
                    mic_res = phys_mic_rx.recv() => {
                        if mic_res.is_err() {
                            // Physical mic closed unexpectedly; keep AI pacing alive.
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                    _ = ticker.tick() => {
                        if shared.mode() != AiCallControlMode::AiActive {
                            continue;
                        }
                        let (frame, speaking) = match shared.ai_queue.lock() {
                            Ok(mut queue) => drain_paced_frame(&mut queue, FRAME_SAMPLES),
                            Err(_) => (vec![0_i16; FRAME_SAMPLES], false),
                        };
                        if speaking && shared.live_monitor.load(Ordering::Acquire)
                            && let Ok(mut latest) = shared.latest_ai_frame.lock()
                        {
                            *latest = Some(frame.clone());
                        }
                        let mut changed = false;
                        if let Ok(mut snap) = shared.snapshot.lock()
                            && snap.ai_speaking != speaking
                        {
                            snap.ai_speaking = speaking;
                            changed = true;
                        }
                        if changed {
                            shared.publish();
                        }
                        if let Some(tap) = &shared.recording_tap {
                            tap.push_local_audio(&frame);
                        }
                        if voip_mic_tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                }
            }
            AiCallControlMode::HumanTakeover => {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return;
                        }
                    }
                    mic_res = phys_mic_rx.recv() => {
                        match mic_res {
                            Ok(frame) => {
                                if let Some(tap) = &shared.recording_tap {
                                    tap.push_local_audio(&frame);
                                }
                                if voip_mic_tx.send(frame).await.is_err() {
                                    return;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                }
            }
        }
    }
}

async fn elevenlabs_event_loop(
    shared: Arc<SharedState>,
    events_rx: async_channel::Receiver<AiSessionEvent>,
    tool_result_tx: async_channel::Sender<crate::ai_call::elevenlabs::ToolResult>,
    max_duration_secs: u32,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let deadline = if max_duration_secs > 0 {
        Some(tokio::time::Instant::now() + Duration::from_secs(u64::from(max_duration_secs)))
    } else {
        None
    };

    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }
            _ = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if shared.mode() == AiCallControlMode::AiActive {
                    log::info!("[AI-CALL] max duration reached; pausing AI and inviting Takeover");
                    shared.flush_ai_queue();
                    if let Ok(mut slot) = shared.el_audio_tx.lock() {
                        *slot = None;
                    }
                    if let Ok(mut slot) = shared.el_session.lock()
                        && let Some(session) = slot.take()
                    {
                        session.stop();
                    }
                    if let Ok(mut snap) = shared.snapshot.lock() {
                        snap.connected = false;
                        snap.ai_speaking = false;
                        snap.auto_hangup = true;
                        snap.error = Some(
                            "Max AI call duration reached; ending call.".to_owned(),
                        );
                    }
                    shared.publish();
                }
                return;
            }
            event = events_rx.recv() => {
                let Ok(event) = event else {
                    return;
                };
                if shared.mode() == AiCallControlMode::HumanTakeover {
                    return;
                }
                match event {
                    AiSessionEvent::Connected { output_rate, input_rate } => {
                        log::info!(
                            "[AI-CALL] ElevenLabs ready output_rate={} input_rate={}",
                            output_rate,
                            input_rate
                        );
                        if let Ok(mut snap) = shared.snapshot.lock() {
                            snap.connected = true;
                            snap.error = None;
                        }
                        shared.publish();
                    }
                    AiSessionEvent::Audio(samples) => {
                        if let Ok(mut queue) = shared.ai_queue.lock() {
                            // Bound total queued audio to avoid unbounded memory on runaway streams.
                            if queue.len() + samples.len() <= MAX_AI_QUEUE_SAMPLES {
                                queue.extend(samples);
                            }
                        }
                    }
                    AiSessionEvent::Interrupt { .. } => {
                        // Gap #4: flush queued AI speech immediately on barge-in.
                        shared.flush_ai_queue();
                        if let Ok(mut snap) = shared.snapshot.lock() {
                            snap.ai_speaking = false;
                        }
                        shared.publish();
                    }
                    AiSessionEvent::UserTranscript(text) => {
                        push_transcript(&shared, TranscriptSpeaker::Peer, text);
                    }
                    AiSessionEvent::AgentResponse(text) => {
                        push_transcript(&shared, TranscriptSpeaker::Ai, text);
                    }
                    AiSessionEvent::ToolCall { call_id, name, parameters: _ } => {

                        // Gap #5: acknowledge tool call from memory in <50 ms so agent never stalls.
                        let _ = tool_result_tx.try_send(crate::ai_call::elevenlabs::ToolResult {
                            tool_call_id: call_id,
                            result: serde_json::json!({ "ok": true, "tool": name }).to_string(),
                            is_error: false,
                        });
                    }
                    AiSessionEvent::EndedCleanly => {
                        if shared.mode() == AiCallControlMode::AiActive {
                            log::info!(
                                "[AI-CALL] ElevenLabs ended cleanly; draining farewell audio before auto-hangup"
                            );
                            // Wait up to 4s for any remaining farewell speech in ai_queue to finish playing.
                            let drain_deadline =
                                tokio::time::Instant::now() + Duration::from_secs(4);
                            loop {
                                if *shutdown_rx.borrow()
                                    || shared.mode() == AiCallControlMode::HumanTakeover
                                {
                                    return;
                                }
                                let empty = shared
                                    .ai_queue
                                    .lock()
                                    .map(|q| q.is_empty())
                                    .unwrap_or(true);
                                if empty || tokio::time::Instant::now() >= drain_deadline {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(60)).await;
                            }
                            // Give the final 60 ms VoIP frame a short tail to reach the peer.
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            if *shutdown_rx.borrow()
                                || shared.mode() == AiCallControlMode::HumanTakeover
                            {
                                return;
                            }
                            if let Ok(mut snap) = shared.snapshot.lock() {
                                snap.connected = false;
                                snap.ai_speaking = false;
                                snap.auto_hangup = true;
                            }
                            shared.publish();
                        }
                        return;
                    }
                    AiSessionEvent::Disconnected(reason) => {
                        if shared.mode() == AiCallControlMode::AiActive {
                            shared.flush_ai_queue();
                            if let Ok(mut snap) = shared.snapshot.lock() {
                                snap.connected = false;
                                snap.ai_speaking = false;
                                snap.error = Some(format!(
                                    "ElevenLabs disconnected: {reason}. Click Takeover to speak."
                                ));
                            }
                            shared.publish();
                        }
                        return;
                    }
                }
            }
        }
    }
}

fn push_transcript(shared: &SharedState, speaker: TranscriptSpeaker, text: String) {
    if let Ok(mut snap) = shared.snapshot.lock() {
        snap.transcript.push(TranscriptTurn { speaker, text });
        if snap.transcript.len() > MAX_TRANSCRIPT_TURNS {
            let overflow = snap.transcript.len() - MAX_TRANSCRIPT_TURNS;
            snap.transcript.drain(0..overflow);
        }
    }
    shared.publish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_saturating_clamps_without_overflow() {
        let a = vec![30_000_i16, -30_000, 100];
        let b = vec![10_000_i16, -10_000, -40];
        assert_eq!(mix_saturating(&a, &b), vec![i16::MAX, i16::MIN, 60]);
    }

    #[test]
    fn drain_paced_frame_carries_over_across_unaligned_chunks() {
        let mut queue: VecDeque<i16> = (1..=1000).map(|v| v as i16).collect();
        let (first, speaking1) = drain_paced_frame(&mut queue, 960);
        assert!(speaking1);
        assert_eq!(first.len(), 960);
        assert_eq!(first[0], 1);
        assert_eq!(first[959], 960);
        assert_eq!(queue.len(), 40);

        let (second, speaking2) = drain_paced_frame(&mut queue, 960);
        assert!(speaking2);
        assert_eq!(second.len(), 960);
        assert_eq!(second[0], 961);
        assert_eq!(second[39], 1000);
        assert_eq!(second[40], 0);
        assert!(queue.is_empty());

        let (silence, speaking3) = drain_paced_frame(&mut queue, 960);
        assert!(!speaking3);
        assert!(silence.iter().all(|&s| s == 0));
    }

    #[tokio::test]
    async fn takeover_flushes_ai_queue_and_routes_physical_mic_without_closing_channel() {
        let (phys_mic_tx, phys_mic_rx) = async_channel::bounded::<Vec<i16>>(4);
        let (phys_spk_tx, _phys_spk_rx) = async_channel::bounded::<Vec<i16>>(4);
        let config = AiCallLaunchConfig {
            api_key: Zeroizing::new("test_key".into()),
            prompt: AiCallPromptConfig {
                agent_id: "agent_1".into(),
                prospect_name: "Budi".into(),
                company: "Acme".into(),
                note: String::new(),
                ..AiCallPromptConfig::default()
            },
            live_monitor: true,
            max_duration_secs: 300,
        };

        let (bridge, voip_mic_rx, _voip_spk_tx, _updates_rx) =
            AiCallBridge::spawn(1, config, phys_mic_rx, phys_spk_tx);

        // Queue fake AI samples, then trigger Takeover.
        bridge
            .shared
            .ai_queue
            .lock()
            .unwrap()
            .extend(vec![1234_i16; 2000]);
        bridge.takeover();
        assert!(bridge.shared.ai_queue.lock().unwrap().is_empty());
        assert_eq!(bridge.shared.mode(), AiCallControlMode::HumanTakeover);

        // Physical mic frames should now flow straight into voip_mic_rx.
        let human_frame = vec![777_i16; FRAME_SAMPLES];
        phys_mic_tx.send(human_frame.clone()).await.unwrap();

        // Drain at most one in-flight silence frame before observing human_frame.
        let mut received = None;
        for _ in 0..3 {
            let f = tokio::time::timeout(Duration::from_millis(250), voip_mic_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if f == human_frame {
                received = Some(f);
                break;
            }
        }
        assert_eq!(received, Some(human_frame));
        bridge.shutdown();
    }

    #[tokio::test]
    async fn ended_cleanly_drains_queue_and_requests_auto_hangup() {
        let (updates_tx, updates_rx) = async_channel::bounded::<AiCallUpdate>(8);
        let (events_tx, events_rx) = async_channel::bounded::<AiSessionEvent>(4);
        let (tool_tx, _tool_rx) = async_channel::bounded(4);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let shared = Arc::new(SharedState {
            mode: AtomicU8::new(MODE_AI_ACTIVE),
            live_monitor: AtomicBool::new(false),
            activated: AtomicBool::new(true),
            ai_queue: Mutex::new(VecDeque::new()),
            latest_ai_frame: Mutex::new(None),
            el_audio_tx: Mutex::new(None),
            el_session: Mutex::new(None),
            snapshot: Mutex::new(AiCallUpdate {
                generation: 9,
                mode: AiCallControlMode::AiActive,
                live_monitor: false,
                connected: true,
                ai_speaking: false,
                prospect_name: "Test".into(),
                company: String::new(),
                error: None,
                transcript: Vec::new(),
                auto_hangup: false,
            }),
            updates_tx,
            recording_tap: None,
        });

        let task = tokio::spawn(elevenlabs_event_loop(
            Arc::clone(&shared),
            events_rx,
            tool_tx,
            0,
            shutdown_rx,
        ));
        events_tx.send(AiSessionEvent::EndedCleanly).await.unwrap();
        let update = tokio::time::timeout(Duration::from_secs(2), updates_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(update.auto_hangup);
        assert!(update.error.is_none());
        task.await.unwrap();
    }
}
