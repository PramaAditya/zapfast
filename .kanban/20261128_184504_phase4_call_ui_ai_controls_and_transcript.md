---
title: "Phase 4: Built-in AI Call UI, Live Monitor Toggle & Takeover Button"
status: done
priority: high
created_at: 2026-11-28T18:45:04+07:00
completed_at: 2026-11-28T20:25:00+07:00
tags:
  - phase-4
  - ui
  - calls
  - ux
---

# Phase 4: Built-in AI Call UI, Live Monitor Toggle & Takeover Button

**Target:** Add native egui controls in ZapFast's chat header and live call screen so the user can launch an AI cold call in one click, monitor the live conversation with real-time transcripts, and click Takeover to jump in seamlessly.

## Technical Design
- **UI/Runtime Boundary:** Views in `src/ui/` only render state from `CallUpdate` and emit `model::Action` variants (`StartAiCall`, `ToggleAiMonitor`, `TakeoverAiCall`); `src/app/calls.rs` dispatches matching `Command`s to the worker and wakes the window on every update.
- **Visual Clarity:** Clearly distinguish AI-driven calls from human calls using status pills (`AI Dialing`, `AI Speaking`, `AI Listening`, `Human Takeover`) so the user always knows whether the microphone is live.

## Checklist
- [x] **Model & App actions (`src/model.rs`, `src/app.rs`, `src/app/calls.rs`):** Added `Dialog::StartAiCall`, `Action::StartAiCall`, `Action::SetAiMonitor`, `Action::TakeoverAiCall`, and `App::ai_call` state.
- [x] **Chat header trigger (`src/ui/conversation.rs`, `src/ui/dialogs.rs`):** Added "AI Voice Call (ElevenLabs)" button in 1:1 chat headers opening the pre-call context modal (prospect name, company, objective).
- [x] **Cold vs Warm pre-call check (Gap #6):** Pre-call modal checks chat history and shows a red warning banner when 0 prior messages exist.
- [x] **Live Call Screen (`src/ui/call.rs`):**
  - Status pill (`AI Standing By`, `AI Connecting`, `AI Speaking`, `AI Listening`, `Human Takeover`).
  - **Live Monitor toggle button** (`Live Monitor: ON/OFF`) switching local speaker monitoring mid-call.
  - High-contrast **Takeover Mic** button switching immediately to physical mic and unlocking standard Mute control.
  - Scrollable **Live Transcript panel** streaming `Peer:` and `AI:` utterances with auto-scroll.
- [x] **Minimized Call Strip (`src/ui/call.rs::strip`):** Shows `[AI]` / `[Takeover]` badge while minimized.
- [x] **Verification:** `cargo test --lib -j 8 ai_call` (12/12 passing) and `cargo build --bin zapfast` clean.
