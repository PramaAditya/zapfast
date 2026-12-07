//! ElevenLabs Scribe v3 Speech-to-Text client and transcript sidecar formatter.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const STT_ENDPOINT: &str = "https://api.elevenlabs.io/v1/speech-to-text";
const MULTIPART_BOUNDARY: &str = "----ZapFastScribeBoundary9f8a7b6c5d4e3f2a";
const PAUSE_SPLIT_SECS: f64 = 1.5;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_secs: f64,
    pub end_secs: f64,
    pub speaker: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptResult {
    pub language_code: Option<String>,
    pub full_text: String,
    pub segments: Vec<TranscriptSegment>,
    pub markdown: String,
    pub raw_json: String,
}

#[derive(Clone, Debug)]
pub struct TranscribeRequest {
    pub audio_path: PathBuf,
    pub api_key: Zeroizing<String>,
    pub is_group: bool,
    pub is_ai_call: bool,
    pub contact_name: String,
    pub language: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ScribeResponse {
    language_code: Option<String>,
    text: Option<String>,
    #[serde(default)]
    words: Vec<ScribeWord>,
    #[serde(default)]
    transcripts: Vec<ScribeChannelTranscript>,
}

#[derive(Clone, Debug, Deserialize)]
struct ScribeChannelTranscript {
    channel_index: Option<u32>,
    text: Option<String>,
    #[serde(default)]
    words: Vec<ScribeWord>,
}

#[derive(Clone, Debug, Deserialize)]
struct ScribeWord {
    text: String,
    #[serde(default)]
    start: f64,
    #[serde(default)]
    end: f64,
    #[serde(rename = "type")]
    word_type: Option<String>,
    speaker_id: Option<String>,
    channel_index: Option<u32>,
}

#[derive(Serialize)]
struct SidecarJson<'a> {
    provider: &'static str,
    language_code: Option<&'a str>,
    full_text: &'a str,
    segments: &'a [TranscriptSegment],
}

fn append_text_part(buf: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    buf.extend_from_slice(b"--");
    buf.extend_from_slice(boundary.as_bytes());
    buf.extend_from_slice(b"\r\n");
    buf.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
    );
    buf.extend_from_slice(value.as_bytes());
    buf.extend_from_slice(b"\r\n");
}

fn build_multipart_body(
    audio_bytes: &[u8],
    is_group: bool,
    language: Option<&str>,
    boundary: &str,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(audio_bytes.len() + 1024);

    append_text_part(&mut body, boundary, "model_id", "scribe_v3");
    if is_group {
        append_text_part(&mut body, boundary, "use_multi_channel", "false");
        append_text_part(&mut body, boundary, "diarize", "true");
    } else {
        append_text_part(&mut body, boundary, "use_multi_channel", "true");
        append_text_part(&mut body, boundary, "diarize", "false");
        append_text_part(&mut body, boundary, "multichannel_output_style", "combined");
    }

    if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
        append_text_part(&mut body, boundary, "language_code", lang);
    }

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"recording.ogg\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: audio/ogg\r\n\r\n");
    body.extend_from_slice(audio_bytes);
    body.extend_from_slice(b"\r\n");

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");

    body
}

/// Sends an `.ogg` call recording to ElevenLabs Scribe v3 and returns the parsed transcript.
pub fn transcribe_audio(req: &TranscribeRequest) -> Result<TranscriptResult> {
    let api_key = req.api_key.trim();
    if api_key.is_empty() {
        bail!("ElevenLabs transcription API key is required");
    }

    let audio_bytes = std::fs::read(&req.audio_path).with_context(|| {
        format!(
            "Could not read audio recording at {}",
            req.audio_path.display()
        )
    })?;

    let body = build_multipart_body(
        &audio_bytes,
        req.is_group,
        req.language.as_deref(),
        MULTIPART_BOUNDARY,
    );

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .context("Could not initialize HTTP client")?;

    let response = client
        .post(STT_ENDPOINT)
        .header("xi-api-key", api_key)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}"),
        )
        .body(body)
        .send()
        .context("Could not reach ElevenLabs Speech-to-Text API")?;

    let status = response.status();
    let response_text = response
        .text()
        .context("Could not read ElevenLabs Speech-to-Text response")?;

    if !status.is_success() {
        let truncated: String = response_text.chars().take(300).collect();
        bail!("ElevenLabs Speech-to-Text failed ({status}): {truncated}");
    }

    parse_scribe_response(
        &response_text,
        req.is_group,
        req.is_ai_call,
        &req.contact_name,
    )
}

fn map_speaker_label(
    channel_index: Option<u32>,
    speaker_id: Option<&str>,
    is_group: bool,
    is_ai_call: bool,
    contact_name: &str,
) -> String {
    if is_group {
        if let Some(raw) = speaker_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(idx_str) = raw.strip_prefix("speaker_")
                && let Ok(idx) = idx_str.parse::<u32>()
            {
                return format!("Speaker {}", idx + 1);
            }
            return raw.to_owned();
        }
        if let Some(ch) = channel_index {
            return format!("Speaker {}", ch + 1);
        }
        return "Speaker 1".to_owned();
    }

    let local_label = if is_ai_call { "AI" } else { "You" };
    let remote_label = {
        let trimmed = contact_name.trim();
        if trimmed.is_empty() {
            "Contact"
        } else {
            trimmed
        }
    };

    if let Some(ch) = channel_index {
        return if ch == 0 {
            local_label.to_owned()
        } else {
            remote_label.to_owned()
        };
    }

    if let Some(raw) = speaker_id.map(str::trim).filter(|s| !s.is_empty()) {
        if raw == "speaker_0" || raw == "0" {
            return local_label.to_owned();
        }
        return remote_label.to_owned();
    }

    local_label.to_owned()
}

fn format_timestamp(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let mins = total / 60;
    let rem_secs = total % 60;
    format!("{mins:02}:{rem_secs:02}")
}

fn format_markdown(segments: &[TranscriptSegment]) -> String {
    let mut out = String::from("# Call Transcript\n\n");
    for seg in segments {
        let ts = format_timestamp(seg.start_secs);
        out.push_str(&format!("- [{ts}] **{}**: {}\n", seg.speaker, seg.text));
    }
    out
}

fn group_words_into_segments(
    words: &[ScribeWord],
    is_group: bool,
    is_ai_call: bool,
    contact_name: &str,
) -> Vec<TranscriptSegment> {
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    let mut cur_speaker: Option<String> = None;
    let mut cur_start: f64 = 0.0;
    let mut cur_end: f64 = 0.0;
    let mut cur_text = String::new();

    for word in words {
        if word.word_type.as_deref() == Some("spacing") {
            if !cur_text.is_empty() && !cur_text.ends_with(' ') {
                cur_text.push_str(&word.text);
            }
            continue;
        }

        let speaker = map_speaker_label(
            word.channel_index,
            word.speaker_id.as_deref(),
            is_group,
            is_ai_call,
            contact_name,
        );

        let should_split = match &cur_speaker {
            Some(prev) => prev != &speaker || (word.start - cur_end) > PAUSE_SPLIT_SECS,
            None => false,
        };

        if should_split {
            let trimmed = cur_text.trim().to_owned();
            if !trimmed.is_empty() {
                segments.push(TranscriptSegment {
                    start_secs: cur_start,
                    end_secs: cur_end,
                    speaker: cur_speaker.take().unwrap_or_default(),
                    text: trimmed,
                });
            }
            cur_text.clear();
        }

        if cur_speaker.is_none() || cur_text.is_empty() {
            cur_speaker = Some(speaker);
            cur_start = word.start;
        }
        cur_end = word.end.max(cur_end);

        if !cur_text.is_empty() && !cur_text.ends_with(' ') && !word.text.starts_with(' ') {
            cur_text.push(' ');
        }
        cur_text.push_str(&word.text);
    }

    let trimmed = cur_text.trim().to_owned();
    if !trimmed.is_empty() {
        segments.push(TranscriptSegment {
            start_secs: cur_start,
            end_secs: cur_end,
            speaker: cur_speaker.unwrap_or_else(|| "Speaker 1".to_owned()),
            text: trimmed,
        });
    }

    segments
}

/// Parses an ElevenLabs Scribe v3 JSON response into normalized segments and markdown.
pub fn parse_scribe_response(
    body: &str,
    is_group: bool,
    is_ai_call: bool,
    contact_name: &str,
) -> Result<TranscriptResult> {
    let parsed: ScribeResponse =
        serde_json::from_str(body).context("Could not parse ElevenLabs Scribe JSON response")?;

    let mut segments = if !parsed.words.is_empty() {
        group_words_into_segments(&parsed.words, is_group, is_ai_call, contact_name)
    } else if !parsed.transcripts.is_empty() {
        let mut merged_words: Vec<ScribeWord> = Vec::new();
        for ch in &parsed.transcripts {
            if ch.words.is_empty() {
                if let Some(text) = ch.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    merged_words.push(ScribeWord {
                        text: text.to_owned(),
                        start: 0.0,
                        end: 0.0,
                        word_type: Some("word".to_owned()),
                        speaker_id: None,
                        channel_index: ch.channel_index,
                    });
                }
            } else {
                for w in &ch.words {
                    let mut word = w.clone();
                    if word.channel_index.is_none() {
                        word.channel_index = ch.channel_index;
                    }
                    merged_words.push(word);
                }
            }
        }
        merged_words.sort_by(|a, b| a.start.total_cmp(&b.start));
        group_words_into_segments(&merged_words, is_group, is_ai_call, contact_name)
    } else {
        Vec::new()
    };

    if segments.is_empty()
        && let Some(text) = parsed
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        segments.push(TranscriptSegment {
            start_secs: 0.0,
            end_secs: 0.0,
            speaker: map_speaker_label(Some(0), None, is_group, is_ai_call, contact_name),
            text: text.to_owned(),
        });
    }

    let full_text = if let Some(text) = parsed
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        text.to_owned()
    } else {
        segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    };

    let markdown = format_markdown(&segments);

    Ok(TranscriptResult {
        language_code: parsed.language_code,
        full_text,
        segments,
        markdown,
        raw_json: body.to_owned(),
    })
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Could not create directory {}", parent.display()))?;
    }
    let tmp_path = path.with_extension("tmp");
    std::fs::write(&tmp_path, bytes)
        .with_context(|| format!("Could not write temporary file {}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("Could not finalize file {}", path.display()))?;
    Ok(())
}

/// Writes `.transcript.md` and `.transcript.json` sidecar files atomically.
pub fn write_transcript_sidecars(
    md_path: &Path,
    json_path: &Path,
    result: &TranscriptResult,
) -> Result<()> {
    atomic_write(md_path, result.markdown.as_bytes())?;

    let sidecar = SidecarJson {
        provider: "elevenlabs_scribe_v3",
        language_code: result.language_code.as_deref(),
        full_text: &result.full_text,
        segments: &result.segments,
    };
    let pretty =
        serde_json::to_vec_pretty(&sidecar).context("Could not serialize transcript JSON")?;
    atomic_write(json_path, &pretty)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_1on1_multichannel_combined_words() {
        let payload = r#"{
            "language_code": "en",
            "text": "Hey there! Doing great, thanks.",
            "words": [
                {"text": "Hey", "start": 0.1, "end": 0.4, "type": "word", "channel_index": 0},
                {"text": " ", "start": 0.4, "end": 0.4, "type": "spacing", "channel_index": 0},
                {"text": "there!", "start": 0.4, "end": 0.8, "type": "word", "channel_index": 0},
                {"text": "Doing", "start": 1.2, "end": 1.5, "type": "word", "channel_index": 1},
                {"text": "great,", "start": 1.6, "end": 1.9, "type": "word", "channel_index": 1},
                {"text": "thanks.", "start": 2.0, "end": 2.4, "type": "word", "channel_index": 1}
            ]
        }"#;

        let res = parse_scribe_response(payload, false, false, "Alex").expect("parse");
        assert_eq!(res.language_code.as_deref(), Some("en"));
        assert_eq!(res.segments.len(), 2);
        assert_eq!(res.segments[0].speaker, "You");
        assert_eq!(res.segments[0].text, "Hey there!");
        assert_eq!(res.segments[1].speaker, "Alex");
        assert_eq!(res.segments[1].text, "Doing great, thanks.");
        assert!(res.markdown.contains("- [00:00] **You**: Hey there!"));
        assert!(res.markdown.contains("- [00:01] **Alex**: Doing great, thanks."));
    }

    #[test]
    fn parse_1on1_multichannel_transcripts_array() {
        let payload = r#"{
            "language_code": "id",
            "transcripts": [
                {
                    "channel_index": 0,
                    "text": "Halo",
                    "words": [
                        {"text": "Halo", "start": 0.2, "end": 0.6, "type": "word"}
                    ]
                },
                {
                    "channel_index": 1,
                    "text": "Iya halo",
                    "words": [
                        {"text": "Iya", "start": 1.0, "end": 1.2, "type": "word"},
                        {"text": "halo", "start": 1.3, "end": 1.6, "type": "word"}
                    ]
                }
            ]
        }"#;

        let res = parse_scribe_response(payload, false, false, "Budi").expect("parse");
        assert_eq!(res.segments.len(), 2);
        assert_eq!(res.segments[0].speaker, "You");
        assert_eq!(res.segments[0].text, "Halo");
        assert_eq!(res.segments[1].speaker, "Budi");
        assert_eq!(res.segments[1].text, "Iya halo");
    }

    #[test]
    fn parse_ai_voice_call_speaker_mapping() {
        let payload = r#"{
            "language_code": "en",
            "words": [
                {"text": "Hello!", "start": 0.0, "end": 0.5, "type": "word", "channel_index": 0},
                {"text": "Hi!", "start": 1.0, "end": 1.3, "type": "word", "channel_index": 1}
            ]
        }"#;

        let res = parse_scribe_response(payload, false, true, "Sam").expect("parse");
        assert_eq!(res.segments.len(), 2);
        assert_eq!(res.segments[0].speaker, "AI");
        assert_eq!(res.segments[1].speaker, "Sam");
    }

    #[test]
    fn parse_group_diarize_speaker_id() {
        let payload = r#"{
            "language_code": "en",
            "words": [
                {"text": "First", "start": 0.0, "end": 0.4, "type": "word", "speaker_id": "speaker_0"},
                {"text": "Second", "start": 0.8, "end": 1.2, "type": "word", "speaker_id": "speaker_1"}
            ]
        }"#;

        let res = parse_scribe_response(payload, true, false, "Group").expect("parse");
        assert_eq!(res.segments.len(), 2);
        assert_eq!(res.segments[0].speaker, "Speaker 1");
        assert_eq!(res.segments[1].speaker, "Speaker 2");
    }

    #[test]
    fn multipart_body_builder_structure() {
        let body = build_multipart_body(b"OGG_BYTES", false, Some("id"), "BOUND");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("--BOUND\r\nContent-Disposition: form-data; name=\"model_id\"\r\n\r\nscribe_v3\r\n"));
        assert!(text.contains("name=\"use_multi_channel\"\r\n\r\ntrue\r\n"));
        assert!(text.contains("name=\"diarize\"\r\n\r\nfalse\r\n"));
        assert!(text.contains("name=\"multichannel_output_style\"\r\n\r\ncombined\r\n"));
        assert!(text.contains("name=\"language_code\"\r\n\r\nid\r\n"));
        assert!(text.contains("Content-Disposition: form-data; name=\"file\"; filename=\"recording.ogg\"\r\nContent-Type: audio/ogg\r\n\r\nOGG_BYTES\r\n--BOUND--\r\n"));
    }
}
