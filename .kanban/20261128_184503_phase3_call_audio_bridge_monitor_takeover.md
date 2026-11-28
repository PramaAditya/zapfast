---
title: "Phase 3: Call Audio Bridge, Live Monitor & Instant Takeover"
status: done
priority: high
created_at: 2026-11-28T18:45:03+07:00
completed_at: 2026-11-28T20:25:00+07:00
tags:
  - phase-3
  - voip
  - audio
  - takeover
---

# Phase 3: Call Audio Bridge, Live Monitor & Instant Takeover

**Target:** Wire an AI-aware audio bridge into ZapFast's VoIP pipeline (`src/calls.rs` & `src/backend/worker/calls.rs`) so WhatsApp calls can be driven by ElevenLabs while letting the user listen live (Live Monitor) and switch seamlessly to their physical microphone at any moment (Takeover).

## Technical Design
- **Integration Point:** `client.voip().call(&peer).audio(mic_rx, output_tx)` in `src/calls.rs` takes stable `async_channel` endpoints (`Receiver<Vec<i16>>` and `Sender<Vec<i16>>`, 960 samples at 16 kHz). The bridge owns those channels so mode switching never drops or restarts the WhatsApp VoIP session.
- **Two Modes (`AiCallControlMode`):**
  - `AiActive`: Peer audio (`output_tx`) streams into ElevenLabs; AI playback buffer drains into `mic_rx` paced strictly every 60 ms (960 samples), outputting silence when idle and flushing immediately on `AiSessionEvent::Interrupt` (barge-in). Physical microphone is muted/not routed to prevent speaker feedback loops.
  - `HumanTakeover`: Immediately stops routing AI audio, closes/detaches the ElevenLabs WebSocket, routes physical `AudioInput` (with `FarEnd` echo cancellation intact) into `mic_rx`, and routes peer audio directly to `AudioOutput`.
- **Live Monitor (`AtomicBool`):** When enabled during `AiActive`, both peer audio and AI outbound audio are mixed (clamped `i16`) into the local `AudioOutput` speaker stream so the user hears both sides in real time. Toggling Live Monitor OFF silences the local speaker without interrupting the AI call.

- **Pre-Warmed Microphone for Zero-Lag Takeover (Gap #1):** Spawn `AudioInput` as soon as the call reaches `CallPhase::Active` (discarding mic frames while in `AiActive`, while keeping `FarEnd` fed with peer audio so AEC3 stays converged). Clicking Takeover then swaps the audio source in <10 ms with zero Windows WASAPI / Bluetooth open-device delay and no initial echo burst.
- **Non-Blocking Tap & Drift-Free 60 ms Pacer (Gap #2):** Never block `output_tx` (whose `SPEAKER_QUEUE` is only 5 frames / ~300 ms) on ElevenLabs WebSocket writes. Use a non-blocking `try_send` tap into a bounded queue for the WS task while always feeding the local speaker mixer. Buffer inbound AI samples in a `VecDeque<i16>` carry-over buffer and drain exact 960-sample slices using `tokio::time::interval(Duration::from_millis(60))` (never `sleep`) to prevent clock drift and chunk-boundary clicks.
- **Takeover Queue Flush (Gap #4):** Immediately clear the `VecDeque<i16>` pacer buffer on both `AiSessionEvent::Interrupt` and `HumanTakeover` so residual AI audio never collides with the human speaker.
```mermaid
flowchart LR
    Peer[WhatsApp Peer VoIP] -->|output_tx 16kHz PCM| Router[Call Audio Bridge]
    Router -->|AiActive| EL[ElevenLabs WS]
    EL -->|AI PCM chunks| Pacer[60ms Pacer + Interrupt Flush]
    Pacer -->|AiActive| Mux[Outbound Mux -> mic_rx]
    PhysMic[Physical Mic + AEC3] -->|HumanTakeover| Mux
    Mux -->|mic_rx 16kHz PCM| Peer
    Router -->|Live Monitor ON / Takeover| Mix[Local Speaker Mixer]
    Pacer -->|Live Monitor ON| Mix
    Mix --> Speaker[AudioOutput Local Speaker]
```

## Checklist
- [x] **Audio router & 60 ms pacer (`src/ai_call/bridge.rs`):** Implemented `AiCallBridge` owning `voip_mic_rx`/`voip_speaker_tx`, drift-free 60 ms pacer, `Interrupt` flush, and `mix_saturating` for Live Monitor.
- [x] **Zero-drop Takeover state machine:** Implemented atomic `AiActive -> HumanTakeover` switch that flushes `ai_queue`, stops ElevenLabs cleanly, and routes physical mic without closing `voip_mic_rx`.
- [x] **Backend commands & events (`src/backend.rs`, `src/backend/worker/calls.rs`, `src/backend/worker.rs`):** Added `Command::StartAiCall`, `Command::SetAiMonitor`, `Command::TakeoverAiCall`, and `Event::AiCall`.
- [x] **Audio lifecycle parity (`src/calls.rs`):** `bridge.activate()` fires inside `Call::became_active()` (`CallPhase::Active`) and `bridge.shutdown()` runs in `Call::cleanup()`.
- [x] **Pre-warmed mic & FarEnd convergence:** Physical `AudioInput` starts with the call (frames drained/discarded during `AiActive`), while `AudioOutput` keeps `FarEnd` fed for AEC3 convergence.
- [x] **Non-blocking output_tx tap & VecDeque pacer:** Uses non-blocking `try_send` to ElevenLabs + `VecDeque<i16>` carry-over buffer with `tokio::time::interval(60 ms)`.
- [x] **Unit tests:** 3 unit tests passing in `ai_call::bridge::tests`.
