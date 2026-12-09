---
title: "Call Recording 3: Live Call Controls & Per-Contact Recordings Library UI"
status: done
priority: high
created_at: 2026-12-07T23:37:03+07:00
tags:
  - call-recording
  - ui
  - ux
  - calls
  - info-panel
---

# Call Recording 3: Live Call Controls & Per-Contact Recordings Library UI

**Target:** Deliver clean, native egui UX for manual Start/Pause/Resume/Stop call recording during active calls and an intuitive per-contact Call Recordings browser with in-app playback, speaker-labeled transcript viewing, and one-click file path copying.

## Technical Design
- **Live Call Screen (`src/ui/call.rs`):**
  - **Bottom control bar:** Add circular `Record` button beside Mute `^` / Camera / Hang Up (available on 1:1 Voice, 1:1 Video, Group, and AI Voice Calls). On video calls, allow optional quick toggle between `Audio + Video` (default) and `Audio Only`.
  - **Top recording status pill:**
    - When recording: `[● REC 02:14 | Pause | Stop]` with hover tooltip showing mode & live size.
    - When paused: amber/neutral `[PAUSED 02:14 | Resume | Stop]`.
    - Stopping mid-call immediately saves the clip, triggers background transcription (if enabled), shows a confirmation toast, and returns the control to `Record` so another clip can be recorded later in the same call.
  - **Minimized call strip (`call::strip`):** Display `[● REC 02:14]` or `[PAUSED 02:14]` badge so recording state remains visible while navigating chats.
- **Per-Contact Recordings Panel (`src/ui/info.rs`):**
  - Add **`Call recordings · N`** row in Contact Info Overview directly below *"Media, links and docs"*, opening `InfoView::Recordings` inside the docked right pane (or narrow overlay).
  - Header with contact name, summary strip (`N recordings · total duration · total size`), `[All] [Audio] [Video]` filter chips (shown when mixed), and `Open folder` button.
  - Compact 2-line recording card per clip:
    - **Left:** Play/Pause button — audio plays in-app via `audio::Player` (auto downmixing stereo split to mono for comfortable headphone listening while preserving raw stereo `.ogg` on disk); video opens ZapFast's built-in expanded video overlay (`Action::ExpandVideo`).
    - **Center:** Type badge (`Voice` / `Video` / `AI Call`), timestamp, duration, file size, direction, inline scrubber when playing, and Transcript status (`Transcribing...`, expandable `Transcript` viewer with `[MM:SS] Speaker: text` + `Copy Transcript`, or `Transcribe` / `Retry` button).
    - **Right:** `Copy path` (supports `.mp4` and `.ogg`), `Reveal in folder`, and `Delete` (confirmation dialog removing DB entry + disk files).
- **Calls Tab & Chat Timeline (`src/ui/calls.rs`, `src/ui/conversation.rs`):**
  - Add **`Recorded`** filter chip beside `All` and `Missed` in the Calls tab (`CallFilter::Recorded`), listing contacts that have recordings (avatar, name, recording count, total duration, latest date; searchable and locked-chat aware); clicking a contact opens their chat + `InfoView::Recordings`.
  - Show a subtle recorded badge / quick-play chip on `Content::Call` bubbles in chat history when linked recordings exist.

## Checklist
- [ ] **UI state & actions (`src/model.rs`, `src/app.rs`, `src/app/calls.rs`):** Add `InfoView::Recordings`, `CallFilter::Recorded`, `CallRecording` UI model, `Action::OpenContactRecordings`, `Action::TranscribeRecording`, `Action::DeleteRecording`, `Action::RevealRecording`, `Action::CopyRecordingPath`, and playback wiring (with mono downmix option in `src/audio.rs` for stereo call `.ogg` playback).
- [ ] **Active call & minimized strip controls (`src/ui/call.rs`):** Implement manual `Record`, `Pause`/`Resume`, and `Stop` controls, top recording pill, video `Audio+Video` vs `Audio Only` option, minimized strip indicator, and post-save toast.
- [ ] **Contact Info `Call recordings` view (`src/ui/info.rs`):** Add overview row + `InfoView::Recordings` list view with filter chips, in-app audio/video playback, expandable speaker-labeled transcript viewer, copy transcript/path buttons, reveal in folder, and delete confirmation dialog.
- [ ] **Calls tab `[Recorded]` chip & chat bubble indicator (`src/ui/calls.rs`, `src/ui/conversation.rs`):** Add `CallFilter::Recorded` grouped-by-contact list view and recorded indicator badge on `Content::Call` bubbles.
- [ ] **UI tests (`cargo gc test --lib`):** Verify `CallFilter::Recorded` filtering + locked-chat hiding, `InfoView::Recordings` state transitions, and live call recording button state changes.
