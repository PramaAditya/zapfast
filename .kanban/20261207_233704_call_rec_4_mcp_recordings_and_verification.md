---
title: "Call Recording 4: MCP `list_call_recordings` Tool & End-to-End Verification"
status: done
priority: medium
created_at: 2026-12-07T23:37:04+07:00
tags:
  - call-recording
  - mcp
  - testing
  - release
---

# Call Recording 4: MCP `list_call_recordings` Tool & End-to-End Verification

**Target:** Expose call recordings (including `.mp4`, `.ogg`, and Scribe v3 transcript paths & text) via ZapFast's MCP server so agents can directly feed recorded videos into `read_video` or analyze conversations, then verify the complete feature end-to-end before cutting a release.

## Technical Design
- **MCP Tool (`list_call_recordings`):**
  - Add read-only tool in ZapFast's `whatsapp-mcp` implementation (`src/archive/mcp.rs` and MCP tool registry) accepting optional filters: `account_id`, `chat_jid` / `contact` (fuzzy name or phone match), `has_video` (`bool`), `limit` (default 20), and `include_transcript` (`bool`, default `true`).
  - Each returned recording object includes: `id`, `chat_jid`, `contact_name`, `started_at`, `duration_secs`, `from_me`, `has_video`, `is_ai_call`, `is_group`, `audio_path` (absolute `.ogg` path), `video_path` (absolute `.mp4` path or `null`), `transcript_md_path`, `transcript_json_path`, `transcript_status`, and `transcript_text` (when requested).
  - Respect account isolation and skip locked chats unless explicitly unlocked.

## Checklist
- [ ] **MCP tool implementation (`list_call_recordings`):** Register tool schema and handler returning per-contact or global call recordings with both `video_path` (`.mp4`) and `audio_path` (`.ogg`) plus transcript file paths and text.
- [ ] **Automated checks:** Pass targeted `cargo gc test --lib` suites and `cargo gc clippy --lib --bins` with 0 warnings in all new/modified files.
- [ ] **Local Windows release build & install:** Build optimized binary via `cargo gc build --release` (using the Windows OpenSSL + Strawberry Perl + CMake + NASM toolchain recipe) and non-destructively swap the installed `zapfast.exe` for manual testing.
- [ ] **Manual E2E verification:**
  - 1:1 Voice Call: manual Record -> Pause -> Resume -> mid-call Stop -> Record second clip; verify stereo `.ogg` + Scribe v3 multichannel speaker attribution (`You` vs `<Contact>`).
  - 1:1 Video Call: verify GPU `h264_amf` encoding CPU load (<10%), peer phone rotation mid-call (portrait <-> landscape with zero glitch and 0% PiP occlusion in portrait), both `.mp4` and `.ogg` saved, and `.mp4` readable by `read_video`.
  - AI Voice Call: verify recording captures AI voice + peer + Takeover mic.
  - Per-Contact UI & MCP: verify Contact Info `Call recordings`, Calls tab `[Recorded]`, Transcript copy/viewer, Delete cleanup, and MCP `list_call_recordings` output.
- [ ] **Zone A OPSEC check & release prep:** Verify `--local` author identity, run Zone A leak scan, commit, push `main`, and cut release tag if confirmed by user.
