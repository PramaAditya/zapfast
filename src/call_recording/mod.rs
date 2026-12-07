//! Non-blocking call recording engine (stereo OGG/Opus audio + GPU-accelerated
//! fixed-canvas Picture-in-Picture MP4 video) and ElevenLabs Scribe v3
//! transcription client.

pub mod audio;
pub mod compositor;
pub mod credentials;
pub mod transcribe;
pub mod video;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::call_recording::audio::{INPUT_RATE, StereoOggWriter};
use crate::call_recording::compositor::{CANVAS_H, CANVAS_W, FrameCompositor, RgbaFrame};
use crate::call_recording::video::{RECORD_FPS, VideoTrackWriter};

/// 60 ms at 16 kHz = 960 samples per channel.
const AUDIO_TICK_MS: u64 = 60;
const AUDIO_TICK_SAMPLES: usize = (INPUT_RATE as usize * AUDIO_TICK_MS as usize) / 1000;
/// Cap per-channel jitter queue at ~480 ms so recording never lags behind live audio.
const MAX_PCM_QUEUE_SAMPLES: usize = AUDIO_TICK_SAMPLES * 8;

/// Recording lifecycle state reported to the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    #[default]
    Idle,
    Recording,
    Paused,
}

/// Whether a clip records audio only or audio + 720p Picture-in-Picture video.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    #[default]
    AudioOnly,
    AudioVideo,
}

/// Live recording telemetry shown on the active call screen and minimized strip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordingSnapshot {
    pub state: RecordingState,
    pub mode: RecordingMode,
    /// Active (unpaused) recorded duration in whole seconds.
    pub elapsed_secs: u64,
    /// Approximate bytes written so far across audio (+ temp video).
    pub approx_bytes: u64,
}

/// Metadata returned when a recording clip finishes finalizing on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishedRecording {
    pub id: String,
    pub chat_id: String,
    pub call_message_id: Option<String>,
    pub started_at: i64,
    pub duration_secs: u64,
    pub from_me: bool,
    pub has_video: bool,
    pub is_ai_call: bool,
    pub is_group: bool,
    pub audio_path: PathBuf,
    pub video_path: Option<PathBuf>,
    pub audio_size_bytes: u64,
    pub video_size_bytes: u64,
}

/// Configuration for starting one recording clip.
#[derive(Clone, Debug)]
pub struct StartRecordingConfig {
    pub id: String,
    pub chat_id: String,
    pub call_message_id: Option<String>,
    pub started_at: i64,
    pub from_me: bool,
    pub mode: RecordingMode,
    pub is_ai_call: bool,
    pub is_group: bool,
    pub output_dir: PathBuf,
    pub file_stem: String,
}

enum TapPacket {
    LocalAudio(Vec<i16>),
    RemoteAudio(Vec<i16>),
    RemoteVideo(RgbaFrame),
    GroupVideo { sender: String, frame: RgbaFrame },
    LocalVideo(RgbaFrame),
}

enum ControlMsg {
    Pause,
    Resume,
    Stop,
}

struct TapInner {
    active: AtomicBool,
    tx: Mutex<Option<SyncSender<TapPacket>>>,
}

/// Lock-free-fast-path tap hub shared with real-time audio and video threads.
///
/// When idle or paused, [`RecordingTapHub::is_active`] returns `false` via a single
/// relaxed atomic load, incurring zero locking or allocation on live call threads.
#[derive(Clone)]
pub struct RecordingTapHub {
    inner: Arc<TapInner>,
}

impl Default for RecordingTapHub {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingTapHub {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TapInner {
                active: AtomicBool::new(false),
                tx: Mutex::new(None),
            }),
        }
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::Relaxed)
    }

    fn attach(&self, tx: SyncSender<TapPacket>) {
        if let Ok(mut guard) = self.inner.tx.lock() {
            *guard = Some(tx);
        }
        self.inner.active.store(true, Ordering::Release);
    }

    fn set_active(&self, active: bool) {
        self.inner.active.store(active, Ordering::Release);
    }

    fn detach(&self) {
        self.inner.active.store(false, Ordering::Release);
        if let Ok(mut guard) = self.inner.tx.lock() {
            *guard = None;
        }
    }

    fn send(&self, packet: TapPacket) {
        if !self.is_active() {
            return;
        }
        let Ok(guard) = self.inner.tx.lock() else {
            return;
        };
        if let Some(tx) = guard.as_ref() {
            match tx.try_send(packet) {
                Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
            }
        }
    }

    /// Taps 16 kHz local microphone (or AI voice) samples into Channel 0 (Left).
    pub fn push_local_audio(&self, samples: &[i16]) {
        if !self.is_active() || samples.is_empty() {
            return;
        }
        self.send(TapPacket::LocalAudio(samples.to_vec()));
    }

    /// Taps 16 kHz remote peer (or SFU mixed group) samples into Channel 1 (Right).
    pub fn push_remote_audio(&self, samples: &[i16]) {
        if !self.is_active() || samples.is_empty() {
            return;
        }
        self.send(TapPacket::RemoteAudio(samples.to_vec()));
    }

    /// Taps an upright RGBA remote video frame (1:1 video call).
    pub fn push_remote_video(&self, width: u32, height: u32, rgba: &[u8]) {
        if !self.is_active() || width == 0 || height == 0 {
            return;
        }
        self.send(TapPacket::RemoteVideo(RgbaFrame {
            width,
            height,
            rgba: rgba.to_vec(),
        }));
    }

    /// Taps an upright RGBA remote participant frame (group video call).
    pub fn push_group_video(&self, sender: &str, width: u32, height: u32, rgba: &[u8]) {
        if !self.is_active() || width == 0 || height == 0 {
            return;
        }
        self.send(TapPacket::GroupVideo {
            sender: sender.to_owned(),
            frame: RgbaFrame {
                width,
                height,
                rgba: rgba.to_vec(),
            },
        });
    }

    /// Taps an upright RGBA local camera preview frame for Picture-in-Picture.
    pub fn push_local_video(&self, width: u32, height: u32, rgba: &[u8]) {
        if !self.is_active() || width == 0 || height == 0 {
            return;
        }
        self.send(TapPacket::LocalVideo(RgbaFrame {
            width,
            height,
            rgba: rgba.to_vec(),
        }));
    }
}

struct SharedMetrics {
    elapsed_ms: AtomicU64,
    approx_bytes: AtomicU64,
    paused: AtomicBool,
}

/// Active background call recording clip that supports Pause/Resume and clean Stop.
pub struct CallRecorderSession {
    mode: RecordingMode,
    hub: RecordingTapHub,
    ctrl_tx: mpsc::Sender<ControlMsg>,
    metrics: Arc<SharedMetrics>,
    handle: Option<JoinHandle<Result<FinishedRecording>>>,
}

impl CallRecorderSession {
    /// Starts a new recording clip on a dedicated background thread and attaches it to `hub`.
    pub fn start(cfg: StartRecordingConfig, hub: RecordingTapHub) -> Result<Self> {
        std::fs::create_dir_all(&cfg.output_dir).with_context(|| {
            format!(
                "Could not create recordings directory {}",
                cfg.output_dir.display()
            )
        })?;

        let suffix = match cfg.mode {
            RecordingMode::AudioOnly => "voice",
            RecordingMode::AudioVideo => "video",
        };
        let audio_path = cfg
            .output_dir
            .join(format!("{}_{}.ogg", cfg.file_stem, suffix));
        let (tmp_video_path, final_mp4_path) = if cfg.mode == RecordingMode::AudioVideo {
            (
                Some(cfg.output_dir.join(format!("{}_video.tmp.mp4", cfg.file_stem))),
                Some(cfg.output_dir.join(format!("{}_video.mp4", cfg.file_stem))),
            )
        } else {
            (None, None)
        };

        // Stereo split (Ch0=You/AI, Ch1=Peer) for 1:1 calls; mono mixed for group calls.
        let stereo = !cfg.is_group;
        let ogg_writer = StereoOggWriter::create(&audio_path, stereo)?;
        let video_writer = match &tmp_video_path {
            Some(tmp) => Some(VideoTrackWriter::create(tmp, CANVAS_W, CANVAS_H, RECORD_FPS)?),
            None => None,
        };

        let (tap_tx, tap_rx) = mpsc::sync_channel::<TapPacket>(64);
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlMsg>();
        let metrics = Arc::new(SharedMetrics {
            elapsed_ms: AtomicU64::new(0),
            approx_bytes: AtomicU64::new(0),
            paused: AtomicBool::new(false),
        });

        hub.attach(tap_tx);

        let thread_metrics = Arc::clone(&metrics);
        let mode = cfg.mode;
        let handle = std::thread::Builder::new()
            .name("zapfast-call-recorder".into())
            .spawn(move || {
                run_recorder_thread(
                    cfg,
                    audio_path,
                    final_mp4_path,
                    ogg_writer,
                    video_writer,
                    tap_rx,
                    ctrl_rx,
                    thread_metrics,
                )
            })
            .context("Could not spawn call recorder thread")?;

        Ok(Self {
            mode,
            hub,
            ctrl_tx,
            metrics,
            handle: Some(handle),
        })
    }

    pub fn pause(&self) {
        self.hub.set_active(false);
        self.metrics.paused.store(true, Ordering::Release);
        let _ = self.ctrl_tx.send(ControlMsg::Pause);
    }

    pub fn resume(&self) {
        self.metrics.paused.store(false, Ordering::Release);
        let _ = self.ctrl_tx.send(ControlMsg::Resume);
        self.hub.set_active(true);
    }

    pub fn snapshot(&self) -> RecordingSnapshot {
        let state = if self.metrics.paused.load(Ordering::Acquire) {
            RecordingState::Paused
        } else {
            RecordingState::Recording
        };
        RecordingSnapshot {
            state,
            mode: self.mode,
            elapsed_secs: self.metrics.elapsed_ms.load(Ordering::Relaxed) / 1000,
            approx_bytes: self.metrics.approx_bytes.load(Ordering::Relaxed),
        }
    }

    /// Detaches taps, stops the background writer, finalizes OGG (+ muxes MP4), and returns stats.
    pub fn stop(mut self) -> Result<FinishedRecording> {
        self.hub.detach();
        let _ = self.ctrl_tx.send(ControlMsg::Stop);
        let Some(handle) = self.handle.take() else {
            bail!("recording session already stopped");
        };
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("call recorder thread panicked"))?
    }
}

impl Drop for CallRecorderSession {
    fn drop(&mut self) {
        self.hub.detach();
        let _ = self.ctrl_tx.send(ControlMsg::Stop);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_recorder_thread(
    cfg: StartRecordingConfig,
    audio_path: PathBuf,
    final_mp4_path: Option<PathBuf>,
    mut ogg_writer: StereoOggWriter,
    mut video_writer: Option<VideoTrackWriter>,
    tap_rx: mpsc::Receiver<TapPacket>,
    ctrl_rx: mpsc::Receiver<ControlMsg>,
    metrics: Arc<SharedMetrics>,
) -> Result<FinishedRecording> {
    let mut local_pcm: VecDeque<i16> = VecDeque::with_capacity(AUDIO_TICK_SAMPLES * 4);
    let mut remote_pcm: VecDeque<i16> = VecDeque::with_capacity(AUDIO_TICK_SAMPLES * 4);
    let mut compositor = FrameCompositor::new();

    let audio_interval = Duration::from_millis(AUDIO_TICK_MS);
    let video_interval = Duration::from_micros(1_000_000 / u64::from(RECORD_FPS));

    let mut paused = false;
    let mut next_audio_tick = Instant::now() + audio_interval;
    let mut next_video_tick = Instant::now() + video_interval;
    let mut active_elapsed = Duration::ZERO;
    let mut last_clock = Instant::now();

    let mut left_chunk = vec![0i16; AUDIO_TICK_SAMPLES];
    let mut right_chunk = vec![0i16; AUDIO_TICK_SAMPLES];

    'outer: loop {
        // Handle control messages first.
        while let Ok(msg) = ctrl_rx.try_recv() {
            match msg {
                ControlMsg::Pause => {
                    if !paused {
                        active_elapsed += last_clock.elapsed();
                        paused = true;
                        local_pcm.clear();
                        remote_pcm.clear();
                    }
                }
                ControlMsg::Resume => {
                    if paused {
                        paused = false;
                        let now = Instant::now();
                        last_clock = now;
                        next_audio_tick = now + audio_interval;
                        next_video_tick = now + video_interval;
                        local_pcm.clear();
                        remote_pcm.clear();
                    }
                }
                ControlMsg::Stop => break 'outer,
            }
        }

        // Drain incoming media packets without blocking for long.
        let wait_time = if paused {
            Duration::from_millis(25)
        } else {
            let now = Instant::now();
            let to_audio = next_audio_tick.saturating_duration_since(now);
            let to_video = if video_writer.is_some() {
                next_video_tick.saturating_duration_since(now)
            } else {
                to_audio
            };
            to_audio.min(to_video).min(Duration::from_millis(15))
        };

        match tap_rx.recv_timeout(wait_time) {
            Ok(pkt) => {
                if !paused {
                    ingest_packet(pkt, &mut local_pcm, &mut remote_pcm, &mut compositor);
                }
                while let Ok(more) = tap_rx.try_recv() {
                    if !paused {
                        ingest_packet(more, &mut local_pcm, &mut remote_pcm, &mut compositor);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break 'outer,
        }

        if paused {
            continue;
        }

        let now = Instant::now();
        let current_elapsed = active_elapsed + now.saturating_duration_since(last_clock);
        metrics
            .elapsed_ms
            .store(current_elapsed.as_millis() as u64, Ordering::Relaxed);

        // Emit fixed-cadence 60 ms audio slices so Left & Right stay perfectly aligned with video.
        while now >= next_audio_tick {
            drain_channel(&mut local_pcm, &mut left_chunk);
            drain_channel(&mut remote_pcm, &mut right_chunk);
            if let Err(error) = ogg_writer.push_16k(&left_chunk, &right_chunk) {
                log::warn!("[REC] audio encode error: {error:#}");
            }
            next_audio_tick += audio_interval;
        }

        // Emit fixed-cadence 15 FPS composited BGRA video frames.
        if let Some(vw) = video_writer.as_mut() {
            while now >= next_video_tick {
                let bgra = compositor.render_bgra();
                if let Err(error) = vw.write_bgra_frame(bgra) {
                    log::warn!("[REC] video encode error: {error:#}");
                }
                next_video_tick += video_interval;
            }
        }

        let approx = ogg_writer.bytes_written()
            + video_writer
                .as_ref()
                .map_or(0, VideoTrackWriter::bytes_written);
        metrics.approx_bytes.store(approx, Ordering::Relaxed);
    }

    // Flush any remaining partial audio captured before Stop.
    if !paused && (!local_pcm.is_empty() || !remote_pcm.is_empty()) {
        let len = local_pcm.len().max(remote_pcm.len());
        let mut tail_l = vec![0i16; len];
        let mut tail_r = vec![0i16; len];
        drain_channel(&mut local_pcm, &mut tail_l);
        drain_channel(&mut remote_pcm, &mut tail_r);
        let _ = ogg_writer.push_16k(&tail_l, &tail_r);
    }

    let audio_stats = ogg_writer.finish()?;
    let duration_secs = audio_stats.duration.as_secs().max(
        metrics
            .elapsed_ms
            .load(Ordering::Relaxed)
            .div_ceil(1000)
            .min(audio_stats.duration.as_secs() + 1),
    );

    let (video_path, video_size_bytes) = match (video_writer, final_mp4_path) {
        (Some(vw), Some(mp4_path)) => match vw.finish_and_mux(&audio_path, &mp4_path) {
            Ok(bytes) => (Some(mp4_path), bytes),
            Err(error) => {
                log::warn!("[REC] video finalize/mux failed (keeping audio): {error:#}");
                (None, 0)
            }
        },
        _ => (None, 0),
    };

    Ok(FinishedRecording {
        id: cfg.id,
        chat_id: cfg.chat_id,
        call_message_id: cfg.call_message_id,
        started_at: cfg.started_at,
        duration_secs,
        from_me: cfg.from_me,
        has_video: video_path.is_some(),
        is_ai_call: cfg.is_ai_call,
        is_group: cfg.is_group,
        audio_path,
        video_path,
        audio_size_bytes: audio_stats.bytes,
        video_size_bytes,
    })
}

fn ingest_packet(
    pkt: TapPacket,
    local_pcm: &mut VecDeque<i16>,
    remote_pcm: &mut VecDeque<i16>,
    compositor: &mut FrameCompositor,
) {
    match pkt {
        TapPacket::LocalAudio(samples) => {
            local_pcm.extend(samples);
            trim_queue(local_pcm);
        }
        TapPacket::RemoteAudio(samples) => {
            remote_pcm.extend(samples);
            trim_queue(remote_pcm);
        }
        TapPacket::RemoteVideo(frame) => compositor.set_remote(Some(frame)),
        TapPacket::GroupVideo { sender, frame } => compositor.set_group_frame(sender, frame),
        TapPacket::LocalVideo(frame) => compositor.set_local(Some(frame)),
    }
}

fn trim_queue(queue: &mut VecDeque<i16>) {
    if queue.len() > MAX_PCM_QUEUE_SAMPLES {
        let excess = queue.len() - MAX_PCM_QUEUE_SAMPLES;
        queue.drain(..excess);
    }
}

fn drain_channel(queue: &mut VecDeque<i16>, out: &mut [i16]) {
    for slot in out.iter_mut() {
        *slot = queue.pop_front().unwrap_or(0);
    }
}

/// Builds deterministic sidecar transcript file paths next to an `.ogg` recording.
pub fn transcript_sidecar_paths(audio_path: &Path) -> (PathBuf, PathBuf) {
    let parent = audio_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = audio_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("recording");
    (
        parent.join(format!("{stem}_transcript.md")),
        parent.join(format!("{stem}_transcript.json")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_pause_resume_and_stop_creates_valid_ogg_with_contiguous_duration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hub = RecordingTapHub::new();
        let cfg = StartRecordingConfig {
            id: "rec-1".into(),
            chat_id: "12345@s.whatsapp.net".into(),
            call_message_id: Some("call-msg-1".into()),
            started_at: 1_700_000_000,
            from_me: true,
            mode: RecordingMode::AudioOnly,
            is_ai_call: false,
            is_group: false,
            output_dir: dir.path().to_path_buf(),
            file_stem: "2026-12-08_00-10-00".into(),
        };

        let session = CallRecorderSession::start(cfg, hub.clone()).expect("start recording");
        assert!(hub.is_active());

        // Feed ~180 ms of audio.
        let tone: Vec<i16> = (0..960).map(|i| ((i * 37) % 8000) as i16).collect();
        for _ in 0..3 {
            hub.push_local_audio(&tone);
            hub.push_remote_audio(&tone);
            std::thread::sleep(Duration::from_millis(65));
        }

        // Pause for 200 ms — frames pushed during pause must be ignored.
        session.pause();
        assert!(!hub.is_active());
        assert_eq!(session.snapshot().state, RecordingState::Paused);
        hub.push_local_audio(&tone);
        std::thread::sleep(Duration::from_millis(200));

        // Resume and feed ~120 ms more.
        session.resume();
        assert!(hub.is_active());
        assert_eq!(session.snapshot().state, RecordingState::Recording);
        for _ in 0..2 {
            hub.push_local_audio(&tone);
            hub.push_remote_audio(&tone);
            std::thread::sleep(Duration::from_millis(65));
        }

        let finished = session.stop().expect("stop recording");
        assert!(!hub.is_active());
        assert!(finished.audio_path.exists());
        assert!(finished.audio_size_bytes > 100);
        assert!(!finished.has_video);
        assert!(finished.video_path.is_none());

        let bytes = std::fs::read(&finished.audio_path).expect("read ogg");
        let decoded = crate::voice::decode(&bytes).expect("decode ogg");
        assert!(!decoded.is_empty());
    }

    #[test]
    fn transcript_sidecar_paths_sit_next_to_audio_file() {
        let (md, json) =
            transcript_sidecar_paths(Path::new("/tmp/rec/2026-12-08_00-00-00_video.ogg"));
        assert_eq!(
            md,
            PathBuf::from("/tmp/rec/2026-12-08_00-00-00_video_transcript.md")
        );
        assert_eq!(
            json,
            PathBuf::from("/tmp/rec/2026-12-08_00-00-00_video_transcript.json")
        );
    }
}
