---
title: "Phase 2: ElevenLabs Conversational AI WebSocket Client"
status: done
priority: high
created_at: 2026-11-28T18:45:02+07:00
completed_at: 2026-11-28T20:25:00+07:00
tags:
  - phase-2
  - elevenlabs
  - websocket
  - audio
---

# Phase 2: ElevenLabs Conversational AI WebSocket Client

**Target:** Build a native Rust async client (`src/ai_call/elevenlabs.rs`) that streams 16 kHz mono PCM (Pulse-Code Modulation) audio bidirectionally with ElevenLabs Agents using existing workspace crates (`reqwest`, `tokio-websockets`, `base64`, `serde_json`).

## Technical Design
- **Audio Format Parity:** ZapFast's VoIP (Voice over Internet Protocol) engine (`src/call_audio.rs`) runs at 16,000 Hz mono `i16` (960 samples = 60 ms per frame), which matches ElevenLabs `pcm_16000` (16-bit signed little-endian PCM) directly with zero resampling.
- **Session Bootstrap:** Request a signed WebSocket URL from `GET https://api.elevenlabs.io/v1/convai/conversation/get-signed-url?agent_id=...` with header `xi-api-key`, then open the WebSocket with `tokio-websockets` and send `conversation_initiation_client_data` (including dynamic variables like `prospect_name`, `company`, and `meeting_link`).
- **Event Stream:** Emit typed internal events (`AiSessionEvent::Audio(Vec<i16>)`, `AiSessionEvent::Interrupt`, `AiSessionEvent::UserTranscript(String)`, `AiSessionEvent::AgentResponse(String)`, `AiSessionEvent::ToolCall { id, name, args }`, `AiSessionEvent::Disconnected(String)`).

- **Handshake Format Validation (Gap #3):** Parse `conversation_initiation_metadata_event` (`agent_output_audio_format`, `user_input_audio_format`). If the agent outputs `pcm_24000` or `pcm_44100` instead of `pcm_16000`, automatically resample to 16 kHz via `crate::call_audio::resample`; fail fast with a clear error on unsupported encodings (e.g. `ulaw_8000` without decoder).
- **Stale Audio Guard (Gap #4):** Track the latest `interruption` `event_id` and drop any inbound `audio` chunk whose `event_id <= last_interruption_event_id` so delayed network packets from an interrupted turn never play.
```mermaid
sequenceDiagram
    participant Bridge as ZapFast Audio Bridge
    participant Client as elevenlabs.rs
    participant EL as ElevenLabs Agents WS

    Bridge->>Client: start(agent_id, dynamic_vars)
    Client->>EL: GET signed-url (xi-api-key)
    Client->>EL: WS Connect + conversation_initiation_client_data
    loop Active AI Call
        Bridge->>Client: peer PCM i16 (16 kHz, 960 samples)
        Client->>EL: user_audio_chunk (base64 PCM LE)
        EL-->>Client: audio (base64 PCM LE)
        Client-->>Bridge: AiSessionEvent::Audio(Vec<i16>)
        EL-->>Client: interruption
        Client-->>Bridge: AiSessionEvent::Interrupt (flush queue)
        EL-->>Client: ping(event_id)
        Client->>EL: pong(event_id)
    end
```

## Checklist
- [x] **Signed URL & WS handshake (`src/ai_call/elevenlabs.rs`):** Fetches signed URL via `reqwest` inside `spawn_blocking`, connects via `default_tls_connector` + `tokio-websockets`, and sends `conversation_initiation_client_data` with `prospect_name`/`company`/`note`.
- [x] **Audio codec helpers:** Implemented `pcm_to_base64`, `base64_to_pcm` (with odd-byte validation), and `resample_i16`.
- [x] **Protocol event handling:** Parses `audio`, `interruption`, `ping` (auto-replies `pong`), `user_transcript`, `agent_response`, and `client_tool_call`; supports `client_tool_result`.
- [x] **Handshake metadata & resampling:** Parses `conversation_initiation_metadata_event`, validates PCM formats (rejects `ulaw_8000`), and auto-resamples non-16 kHz PCM via `crate::call_audio::resample`.
- [x] **Stale audio filtering:** Tracks `last_interruption_event_id` and discards stale `audio` chunks with `event_id <= last_interruption_event_id`.
- [x] **Clean teardown:** `ElevenLabsSession` sends WS Close on `stop()` / `Drop` via `watch` channel.
- [x] **Unit tests:** 5 unit tests passing in `ai_call::elevenlabs::tests`.
