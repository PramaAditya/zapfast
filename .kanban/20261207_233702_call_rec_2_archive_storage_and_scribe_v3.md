---
title: "Call Recording 2: Per-Account Storage Index & ElevenLabs Scribe v3 Auto-Transcription"
status: todo
priority: high
created_at: 2026-12-07T23:37:02+07:00
tags:
  - call-recording
  - archive
  - elevenlabs
  - transcription
  - security
---

# Call Recording 2: Per-Account Storage Index & ElevenLabs Scribe v3 Auto-Transcription

**Target:** Persist call recordings and transcripts per account in both disk folders (`.ogg`, `.mp4`, `.transcript.md`, `.transcript.json`) and SQLite (`archive.db`), with a dedicated ElevenLabs Transcription API key in the OS keyring driving automatic `scribe_v3` multichannel/diarized transcription.

## Technical Design
- **Multi-Account Isolation & Disk Layout:**
  - Store recordings strictly under `state/accounts/<account_id>/recordings/<contact_slug_and_short_hash>/`:
    - `<YYYY-MM-DD_HH-MM-SS>_<voice|video>.ogg` (always retained, stereo dual-channel for 1:1 / mixed for group)
    - `<YYYY-MM-DD_HH-MM-SS>_video.mp4` (when video was recorded)
    - `<YYYY-MM-DD_HH-MM-SS>_transcript.md` (clean human- & agent-readable speaker-labeled transcript with `[MM:SS]` timestamps)
    - `<YYYY-MM-DD_HH-MM-SS>_transcript.json` (structured Scribe v3 segments + speaker labels + timestamps)
  - Never share recording folders or DB rows across accounts; hide locked-chat recordings whenever the locked folder is closed.
- **Archive Schema (`src/archive/recordings.rs`):**
  - Add `call_recordings` table in `archive.db` indexed by `(chat_id, started_at DESC)` and `call_message_id`: stores `id`, `chat_id`, `call_message_id`, `started_at`, `duration_secs`, `from_me`, `has_video`, `is_ai_call`, `is_group`, `audio_path`, `video_path`, `transcript_md_path`, `transcript_json_path`, `audio_size_bytes`, `video_size_bytes`, `transcript_status` (`none` | `pending` | `done` | `failed`), `transcript_text`, and `transcript_error`.
- **Dedicated ElevenLabs Transcription API Key (Isolated from AI Voice Call):**
  - Store under a separate OS keyring entry `elevenlabs_transcription_api_key` (service `rocks.zapfast.ZapFast`, fallback env `ELEVENLABS_TRANSCRIPTION_API_KEY`). Never write to `settings.json` or logs.
  - Persist non-secret preferences in `src/settings.rs`: `auto_transcribe_recordings: bool`, `transcription_language: Option<String>` (`None` = auto-detect, `"id"`, `"en"`, etc.).
- **ElevenLabs Scribe v3 Background Client (`src/call_recording/transcribe.rs`):**
  - Always upload the compact `.ogg` file (not the large `.mp4`) to `POST https://api.elevenlabs.io/v1/speech-to-text` with `model_id="scribe_v3"`.
  - **1:1 Calls (Voice / Video / AI Call):** Send `use_multi_channel=true`, `diarize=false`, `multichannel_output_style="combined"` and map Channel 0 -> `You` (or `AI`) and Channel 1 -> `<Contact Display Name>` for deterministic speaker attribution even during crosstalk.
  - **Group Calls:** Send `diarize=true` (`use_multi_channel=false`) to separate multiple participants on the mixed group channel.
  - Run asynchronously on the worker runtime so UI and ongoing calls are never blocked; emit `Event::RecordingUpdated` when transcription starts, completes, or fails.

## Checklist
- [ ] **Per-account paths (`src/paths.rs`):** Add helper returning `state/accounts/<account_id>/recordings/<contact_dir>/` and safe filename slug generator.
- [ ] **SQLite persistence (`src/archive/recordings.rs`, `src/archive.rs`):** Add schema migration for `call_recordings` table plus CRUD queries (`insert_recording`, `list_recordings_for_chat`, `list_recorded_contacts_summary`, `list_all_recordings`, `update_transcript`, `delete_recording`).
- [ ] **Separate keyring credential helper (`src/call_recording/credentials.rs`):** Implement `load_transcription_api_key()`, `save_transcription_api_key()`, `clear_transcription_api_key()`, and `test_transcription_api_key()` isolated from `ai_call::credentials`.
- [ ] **Settings persistence & UI (`src/settings.rs`, `src/ui/settings.rs`):** Add `CallRecordingSettings` (`auto_transcribe`, `language`) and a **Call Recording & Transcription (ElevenLabs Scribe v3)** subsection inside **Settings -> Audio** with masked Transcription API key input, Save/Clear/Test Key buttons, Auto-transcribe toggle, and language selector.
- [ ] **ElevenLabs Scribe v3 client (`src/call_recording/transcribe.rs`):** Implement multipart upload of `.ogg` with `model_id=scribe_v3`, multichannel mode for 1:1 calls, diarization mode for group calls, speaker-name mapping, `.transcript.md` + `.transcript.json` writers, and manual retry trigger.
- [ ] **Unit tests (`cargo gc test --lib`):** Verify `call_recordings` migration/CRUD/locked-chat filtering, settings JSON backward-compatibility, and Scribe v3 JSON parser for both `multichannel` and `diarize` payloads.
