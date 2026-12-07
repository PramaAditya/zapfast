---
title: "Call Recording 1: Non-Blocking Stereo Audio & GPU-Accelerated Video Recorder Engine"
status: todo
priority: high
created_at: 2026-12-07T23:37:01+07:00
tags:
  - call-recording
  - audio
  - video
  - gpu
  - calls
---

# Call Recording 1: Non-Blocking Stereo Audio & GPU-Accelerated Video Recorder Engine

**Target:** Build a zero-blocking, crash-safe call recording engine that captures dual-channel stereo `.ogg` (Opus) audio for all call types and GPU-accelerated 720p Picture-in-Picture `.mp4` video for video calls, with seamless mid-call Pause/Resume, mid-call Stop, and zero glitching when a mobile peer changes resolution or rotates their phone.

## Technical Design
- **Hard Real-Time Isolation:** Live call threads (`src/call_audio.rs`, `src/ai_call/bridge.rs`, `src/calls.rs`) never block on disk I/O or encoding; they tap frames via bounded `try_send` channels and shed recording frames under backpressure rather than degrading call quality.
- **Audio Capture (Always Saved as `.ogg` Opus Stereo):**
  - Tap 16 kHz `i16` streams: **Channel 0 (Left)** = local post-AEC3 microphone (or ElevenLabs AI voice stream during AI Voice Calls, switching cleanly to mic on Human Takeover), **Channel 1 (Right)** = remote peer audio (or SFU mixed group audio).
  - Encode incrementally on a background thread using existing `opus` + `ogg` crates (~48 kbps stereo, ~360 KB/min), flushing OGG pages periodically so files survive abrupt crashes.
- **Video Capture (Video Calls — Fixed Canvas + Aspect-Fit Picture-in-Picture):**
  - Tap already-decoded, upright RGBA frames (`VideoTick::Remote`, `VideoTick::RemoteFrom`, `VideoTick::Local` from `src/calls.rs`, which already applies `orientation_turns`).
  - Composite onto a fixed **`1280 x 720` BGRA** reusable buffer (zero per-frame heap allocation) at **15 FPS** with dirty-frame caching:
    - Remote frame is centered and aspect-fitted (`min(1280/w, 720/h)`) over `#121212` background so portrait/landscape phone rotations and ABR resolution switches transition instantaneously with zero encoder restarts or stretching.
    - Local camera renders as a bottom-right Picture-in-Picture tile (max `280 x 210`, aspect-fitted with subtle border) — naturally landing inside the right dark margin with 0% occlusion when the peer is portrait.
    - Group video calls auto-tile active participants in a `1x2` / `2x2` / `2x3` grid on the same `1280 x 720` canvas.
- **Cross-Platform GPU Hardware Encode + Pure-Rust Fallback:**
  - Auto-probe local `ffmpeg` hardware encoders: Windows `h264_amf` (`-usage webcam -quality speed -rc cqp -vbaq 0 -qp_i 26 -qp_p 28 -g 30` with direct `bgra` input, skipping slow `h264_mf`) -> `h264_nvenc` -> `h264_qsv`; macOS `h264_videotoolbox`; Linux `h264_vaapi` / `h264_nvenc`.
  - Output fragmented, crash-safe `.mp4` (`-movflags +frag_keyframe+empty_moov+default_base_moof`) muxed with stereo audio so files are directly readable by external video analysis tools (`read_video`) and standard players.
  - Fallback automatically to in-process pure-Rust `openh264` + `mp4` when `ffmpeg` or GPU hardware encode is unavailable.
- **Lifecycle State Machine (`Idle` / `Recording` / `Paused`):**
  - **Pause:** Gates incoming audio/video frames and freezes the recording clock without closing the file; **Resume** continues seamlessly into the same clip with contiguous timestamps (no long silent gaps).
  - **Stop mid-call:** Immediately flushes and finalizes the current clip and emits completion metadata while keeping the call alive; clicking **Record** again starts a fresh clip for the same call.
  - **Call End:** Automatically finalizes any active or paused recording cleanly.

## Checklist
- [ ] **Recording state & commands (`src/calls.rs`, `src/backend.rs`, `src/model.rs`):** Define `RecordingState` (`Idle`, `Recording`, `Paused`), `RecordingMode` (`AudioOnly`, `AudioVideo`), `RecordingSnapshot` (state, elapsed duration, mode, approximate bytes), and `Command`/`Action` variants (`StartRecording`, `PauseRecording`, `ResumeRecording`, `StopRecording`).
- [ ] **Stereo OGG/Opus audio recorder (`src/call_recording/audio.rs`):** Implement non-blocking dual-channel 16 kHz -> 48 kHz/Opus OGG writer with pause/resume timestamp continuity and periodic page flushes.
- [ ] **Fixed-canvas Picture-in-Picture compositor (`src/call_recording/compositor.rs`):** Implement zero-alloc `1280x720` BGRA canvas, aspect-fit scaling for remote portrait/landscape rotation changes, bottom-right PiP placement, group call grid layout, and dirty-frame reuse.
- [ ] **GPU FFmpeg pipe + `openh264` fallback (`src/call_recording/video.rs`):** Implement cross-platform GPU encoder probing (verified AMD `h264_amf` direct-BGRA flags, NVENC, QSV, VideoToolbox, VAAPI), fragmented MP4 muxing with stereo audio, and pure-Rust `openh264` fallback.
- [ ] **Call & AI Call tap integration (`src/call_audio.rs`, `src/ai_call/bridge.rs`, `src/backend/worker/calls.rs`):** Wire non-blocking audio & video taps across 1:1 voice, 1:1 video, group calls, call links, and AI Voice Calls (capturing AI voice + peer + human takeover mic), plus automatic finalize on hangup/drop.
- [ ] **Unit tests (`cargo gc test --lib`):** Cover aspect-fit math across portrait/landscape rotations, PiP bounds, pause/resume duration continuity, OGG stereo header/page integrity, and encoder fallback selection.
