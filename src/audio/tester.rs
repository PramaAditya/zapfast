//! Speaker and microphone tester for Settings -> Audio, modelled after Zoom's
//! Test Speaker and Test Mic controls with live output/input level meters.

use std::f32::consts::TAU;
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rodio::buffer::SamplesBuffer;

use crate::backend::Waker;

use super::microphone::{Microphone, microphones};
use super::output::{MixOutput, resolve_output_device};

/// Sample rate for the synthesized speaker test chime.
const CHIME_RATE: u32 = 48_000;
/// Maximum duration of a microphone test recording before automatic playback.
const MAX_MIC_TEST: Duration = Duration::from_secs(5);
/// Interval between meter updates while a test is running.
const METER_STEP: Duration = Duration::from_millis(25);

/// Current phase of the Settings audio tester.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioTestPhase {
    #[default]
    Idle,
    /// Playing a short test chime through the selected speaker.
    SpeakerPlaying,
    /// Recording from the selected microphone and metering input level.
    MicRecording,
    /// Playing back the recorded microphone clip through the selected speaker.
    MicPlaying,
}

#[derive(Default)]
struct TestState {
    phase: Mutex<AudioTestPhase>,
    output_level: AtomicU32,
    input_level: AtomicU32,
    error: Mutex<Option<String>>,
}

impl TestState {
    fn set_phase(&self, phase: AudioTestPhase) {
        *self.phase.lock().unwrap_or_else(PoisonError::into_inner) = phase;
    }

    fn set_error(&self, error: Option<String>) {
        *self.error.lock().unwrap_or_else(PoisonError::into_inner) = error;
    }

    fn set_output_level(&self, level: f32) {
        self.output_level
            .store(level.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn set_input_level(&self, level: f32) {
        self.input_level
            .store(level.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn clear_levels(&self) {
        self.set_output_level(0.0);
        self.set_input_level(0.0);
    }
}

/// Manages background speaker and microphone tests without blocking the UI thread.
pub struct AudioTester {
    state: Arc<TestState>,
    stop: Option<Arc<AtomicBool>>,
    finish_record: Option<Arc<AtomicBool>>,
}

impl Default for AudioTester {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioTester {
    fn drop(&mut self) {
        self.stop();
    }
}

impl AudioTester {
    pub fn new() -> Self {
        Self {
            state: Arc::new(TestState::default()),
            stop: None,
            finish_record: None,
        }
    }

    pub fn phase(&self) -> AudioTestPhase {
        *self
            .state
            .phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn is_running(&self) -> bool {
        self.phase() != AudioTestPhase::Idle
    }

    pub fn output_level(&self) -> f32 {
        f32::from_bits(self.state.output_level.load(Ordering::Relaxed))
    }

    pub fn input_level(&self) -> f32 {
        f32::from_bits(self.state.input_level.load(Ordering::Relaxed))
    }

    pub fn error(&self) -> Option<String> {
        self.state
            .error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Cancels any active speaker or microphone test and resets levels immediately.
    pub fn stop(&mut self) {
        if let Some(flag) = self.stop.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.finish_record = None;
        self.state.clear_levels();
        self.state.set_phase(AudioTestPhase::Idle);
    }

    /// Ends the microphone recording phase early so the captured clip plays back immediately.
    pub fn finish_mic_recording(&self) {
        if let Some(flag) = &self.finish_record {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Plays a short test chime on `speaker` (`None` = system default) and updates `output_level`.
    pub fn start_speaker_test(&mut self, speaker: Option<String>, waker: Waker) {
        self.stop();
        self.state.set_error(None);
        if cfg!(test) {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Some(Arc::clone(&stop));
        let state = Arc::clone(&self.state);
        state.set_phase(AudioTestPhase::SpeakerPlaying);
        waker.wake();

        let _ = std::thread::Builder::new()
            .name("audio-test-speaker".into())
            .spawn(move || {
                run_speaker_test(speaker, &stop, &state, &waker);
            });
    }

    /// Records up to 5 seconds from `mic` while metering `input_level`, then plays back on
    /// `speaker` while metering `output_level`.
    pub fn start_mic_test(
        &mut self,
        mic: Option<String>,
        speaker: Option<String>,
        waker: Waker,
    ) {
        self.stop();
        self.state.set_error(None);
        if cfg!(test) {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let finish_record = Arc::new(AtomicBool::new(false));
        self.stop = Some(Arc::clone(&stop));
        self.finish_record = Some(Arc::clone(&finish_record));
        let state = Arc::clone(&self.state);
        state.set_phase(AudioTestPhase::MicRecording);
        waker.wake();

        let _ = std::thread::Builder::new()
            .name("audio-test-mic".into())
            .spawn(move || {
                run_mic_test(mic, speaker, &stop, &finish_record, &state, &waker);
            });
    }
}

/// Synthesizes a clean ascending 3-note chime (C5 -> E5 -> G5, played twice) at [`CHIME_RATE`].
pub(crate) fn speaker_chime() -> Vec<f32> {
    let total_secs = 1.8_f32;
    let total_samples = (CHIME_RATE as f32 * total_secs) as usize;
    let mut out = vec![0.0_f32; total_samples];
    // Two gentle arpeggio phrases, like a desktop audio-check ringtone.
    let notes: [(f32, f32, f32); 6] = [
        (0.00, 0.28, 523.25), // C5
        (0.22, 0.28, 659.25), // E5
        (0.44, 0.42, 783.99), // G5
        (0.95, 0.28, 523.25), // C5
        (1.17, 0.28, 659.25), // E5
        (1.39, 0.40, 783.99), // G5
    ];
    let attack = 0.015_f32;
    for (start_s, len_s, freq) in notes {
        let start = (start_s * CHIME_RATE as f32) as usize;
        let len = (len_s * CHIME_RATE as f32) as usize;
        for i in 0..len {
            let idx = start + i;
            if idx >= out.len() {
                break;
            }
            let t = i as f32 / CHIME_RATE as f32;
            let env = if t < attack {
                t / attack
            } else {
                let decay = ((t - attack) / (len_s - attack).max(0.01)).clamp(0.0, 1.0);
                (1.0 - decay).powf(1.6)
            };
            // Fundamental + soft octave harmonic for a warm bell timbre.
            let wave = (TAU * freq * t).sin() * 0.8 + (TAU * freq * 2.0 * t).sin() * 0.2;
            out[idx] += wave * env * 0.28;
        }
    }
    for sample in &mut out {
        *sample = sample.clamp(-0.9, 0.9);
    }
    out
}

/// Computes a perceptually scaled meter level in `0.0..=1.0` from a slice of mono samples.
pub(crate) fn meter_level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
    let rms = (sum_sq / samples.len() as f32).sqrt();
    // Square-root curve maps quiet speech (~0.02-0.15 RMS) to a readable 25%-75% bar.
    (rms * 3.2).sqrt().clamp(0.0, 1.0)
}

fn open_test_output(speaker: Option<&str>) -> Result<MixOutput, String> {
    if let Some(id) = speaker.filter(|id| !id.is_empty()) {
        let listed = fastframe_audio::output_devices()
            .map_err(|err| format!("Could not list speakers: {err}"))?;
        if !listed.iter().any(|dev| dev.id.as_str() == id) {
            return Err("Selected speaker is not connected.".to_owned());
        }
    }
    let target = resolve_output_device(speaker);
    MixOutput::open(target, None, false, None)
        .map_err(|err| format!("Could not open speaker: {err}"))
}

fn open_test_microphone(mic: Option<&str>) -> Result<Microphone, String> {
    let target = match mic.filter(|id| !id.is_empty()) {
        Some(id) => {
            let listed =
                microphones().map_err(|err| format!("Could not list microphones: {err}"))?;
            if !listed.iter().any(|(known, _)| known == id) {
                return Err("Selected microphone is not connected.".to_owned());
            }
            fastframe_audio::Device::Id(fastframe_audio::DeviceId::new(id))
        }
        None => fastframe_audio::Device::Default,
    };
    Microphone::open(target, "microphone test", false)
}

fn play_metered(
    output: &mut MixOutput,
    samples: Vec<f32>,
    rate: u32,
    stop: &AtomicBool,
    state: &TestState,
    waker: &Waker,
) {
    let Some(nz_rate) = NonZero::new(rate) else {
        return;
    };
    let duration = Duration::from_secs_f32(samples.len() as f32 / rate as f32);
    let player = rodio::Player::connect_new(output.mixer());
    player.append(SamplesBuffer::new(NonZero::<u16>::MIN, nz_rate, samples.clone()));
    player.play();

    let started = Instant::now();
    let window = ((rate as usize) / 40).max(1); // 25 ms slice
    while !stop.load(Ordering::Relaxed) && started.elapsed() < duration && !player.empty() {
        let _ = output.maintain("audio test speaker");
        let pos = ((started.elapsed().as_secs_f32() * rate as f32) as usize).min(samples.len());
        let end = (pos + window).min(samples.len());
        state.set_output_level(meter_level(&samples[pos..end]));
        waker.wake();
        std::thread::sleep(METER_STEP);
    }
    player.stop();
}

fn run_speaker_test(
    speaker: Option<String>,
    stop: &AtomicBool,
    state: &TestState,
    waker: &Waker,
) {
    match open_test_output(speaker.as_deref()) {
        Ok(mut output) => {
            let chime = speaker_chime();
            play_metered(&mut output, chime, CHIME_RATE, stop, state, waker);
        }
        Err(err) => {
            if !stop.load(Ordering::Relaxed) {
                state.set_error(Some(err));
            }
        }
    }
    if !stop.load(Ordering::Relaxed) {
        state.clear_levels();
        state.set_phase(AudioTestPhase::Idle);
        waker.wake();
    }
}

fn run_mic_test(
    mic: Option<String>,
    speaker: Option<String>,
    stop: &AtomicBool,
    finish_record: &AtomicBool,
    state: &TestState,
    waker: &Waker,
) {
    let mut microphone = match open_test_microphone(mic.as_deref()) {
        Ok(mic) => mic,
        Err(err) => {
            if !stop.load(Ordering::Relaxed) {
                state.set_error(Some(err));
                state.clear_levels();
                state.set_phase(AudioTestPhase::Idle);
                waker.wake();
            }
            return;
        }
    };

    let channels = usize::from(microphone.channels().max(1));
    let rate = microphone.rate().max(8_000);
    let mut recorded: Vec<f32> = Vec::with_capacity(rate as usize * 5);
    let mut chunk_mono: Vec<f32> = Vec::new();
    let started = Instant::now();

    while !stop.load(Ordering::Relaxed)
        && !finish_record.load(Ordering::Relaxed)
        && started.elapsed() < MAX_MIC_TEST
    {
        chunk_mono.clear();
        let mut frame_acc = 0.0_f32;
        let mut ch = 0usize;
        for sample in microphone.by_ref() {
            frame_acc += sample;
            ch += 1;
            if ch == channels {
                chunk_mono.push(frame_acc / channels as f32);
                frame_acc = 0.0;
                ch = 0;
            }
        }
        if microphone.failed() {
            if !stop.load(Ordering::Relaxed) {
                state.set_error(Some("Microphone stream disconnected.".to_owned()));
            }
            break;
        }
        if !chunk_mono.is_empty() {
            let level = meter_level(&chunk_mono);
            state.set_input_level(level);
            recorded.extend_from_slice(&chunk_mono);
            waker.wake();
        } else {
            // Decay the bar gently during silence so it doesn't freeze.
            let prev = f32::from_bits(state.input_level.load(Ordering::Relaxed));
            if prev > 0.01 {
                state.set_input_level(prev * 0.72);
                waker.wake();
            }
        }
        std::thread::sleep(METER_STEP);
    }

    drop(microphone);
    state.set_input_level(0.0);

    if stop.load(Ordering::Relaxed) {
        return;
    }

    if recorded.is_empty() {
        state.set_error(Some("No audio captured from the microphone.".to_owned()));
        state.clear_levels();
        state.set_phase(AudioTestPhase::Idle);
        waker.wake();
        return;
    }

    state.set_phase(AudioTestPhase::MicPlaying);
    waker.wake();
    match open_test_output(speaker.as_deref()) {
        Ok(mut output) => {
            play_metered(&mut output, recorded, rate, stop, state, waker);
        }
        Err(err) => {
            if !stop.load(Ordering::Relaxed) {
                state.set_error(Some(err));
            }
        }
    }

    if !stop.load(Ordering::Relaxed) {
        state.clear_levels();
        state.set_phase(AudioTestPhase::Idle);
        waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_chime_is_non_empty_and_bounded() {
        let chime = speaker_chime();
        assert_eq!(chime.len(), (CHIME_RATE as f32 * 1.8) as usize);
        let peak = chime.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(peak > 0.1 && peak <= 0.9, "peak was {peak}");
    }

    #[test]
    fn meter_level_scales_silence_and_speech_cleanly() {
        assert_eq!(meter_level(&[]), 0.0);
        assert_eq!(meter_level(&[0.0; 128]), 0.0);
        let speech = meter_level(&[0.1; 128]);
        assert!(speech > 0.4 && speech < 0.9, "speech meter was {speech}");
        assert_eq!(meter_level(&[1.0; 128]), 1.0);
    }

    #[test]
    fn tester_stays_idle_in_tests() {
        let mut tester = AudioTester::new();
        assert_eq!(tester.phase(), AudioTestPhase::Idle);
        tester.start_speaker_test(None, Waker::default());
        assert_eq!(tester.phase(), AudioTestPhase::Idle);
        tester.start_mic_test(None, None, Waker::default());
        assert_eq!(tester.phase(), AudioTestPhase::Idle);
    }
}
