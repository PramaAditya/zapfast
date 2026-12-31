//! ElevenLabs Conversational AI (ElevenAgents) WebSocket client.
//!
//! Speaks ElevenLabs' real-time PCM protocol over TLS WebSocket using the
//! workspace's existing `reqwest`, `tokio-websockets`, `base64`, and
//! `whatsapp_rust::transport::default_tls_connector`.
//!
//! Key guarantees:
//! - Handshake format validation (Gap #3): reads
//!   `conversation_initiation_metadata_event` and automatically resamples
//!   non-16 kHz PCM via `crate::call_audio::resample`, failing fast on
//!   unsupported codecs (e.g. `ulaw_8000`).
//! - Stale audio filtering (Gap #4): tracks `last_interruption_event_id` and
//!   discards delayed `audio` chunks with `event_id <= last_interruption_event_id`.
//! - Never logs API keys, signed URLs, or transcript text.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_websockets::Message;
use zeroize::Zeroizing;

use crate::call_audio::{RATE, resample};

const SIGNED_URL_ENDPOINT: &str =
    "https://api.elevenlabs.io/v1/convai/conversation/get-signed-url";

/// Per-call context and optional ElevenLabs `conversation_config_override` fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AiCallPromptConfig {
    pub agent_id: String,
    pub prospect_name: String,
    pub company: String,
    pub note: String,
    pub calendar_link: String,
    /// Optional per-call system prompt override (requires agent prompt override enabled).
    pub system_prompt: Option<String>,
    /// Optional per-call opening greeting override.
    pub first_message: Option<String>,
    /// Optional per-call ElevenLabs voice ID override.
    pub voice_id: Option<String>,
    /// Optional per-call ISO language code override (e.g. `"id"`, `"en"`).
    pub language: Option<String>,
    /// Optional per-call server-side max duration override in seconds.
    pub max_duration_secs: Option<u32>,
}

/// Result returned to ElevenLabs for an agent `client_tool_call`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub result: String,
    pub is_error: bool,
}

/// Events emitted by an active ElevenLabs Conversational AI WebSocket session.
#[derive(Clone, Debug, PartialEq)]
pub enum AiSessionEvent {
    /// WebSocket handshake and metadata succeeded.
    Connected { output_rate: u32, input_rate: u32 },
    /// Decoded AI speech samples at ZapFast's 16 kHz mono `i16` rate.
    Audio(Vec<i16>),
    /// ElevenLabs detected user barge-in; consumers must flush queued AI audio.
    Interrupt { event_id: u64 },
    /// Live transcript of the peer's utterance.
    UserTranscript(String),
    /// Live transcript of the AI agent's response.
    AgentResponse(String),
    /// Agent invoked a client tool (must be acknowledged rapidly).
    ToolCall {
        call_id: String,
        name: String,
        parameters: Value,
    },
    /// ElevenLabs ended the conversation cleanly (e.g. via `end_call`).
    EndedCleanly,
    /// The session encountered a fatal error or unexpected disconnect.
    Disconnected(String),
}

/// Mutable per-session protocol state for format tracking and stale-audio filtering.
#[derive(Clone, Debug)]
pub struct ProtocolState {
    pub agent_output_rate: u32,
    pub user_input_rate: u32,
    pub last_interruption_event_id: u64,
}

impl Default for ProtocolState {
    fn default() -> Self {
        Self {
            agent_output_rate: RATE,
            user_input_rate: RATE,
            last_interruption_event_id: 0,
        }
    }
}

/// Result of parsing a single JSON text message from ElevenLabs.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerAction {
    Event(AiSessionEvent),
    Pong(u64),
    Ignore,
}

/// Live handle to a background ElevenLabs Conversational AI WebSocket task.
///
/// Dropping this handle cancels the background task and closes the WebSocket.
pub struct ElevenLabsSession {
    /// Non-blocking bounded intake for peer 16 kHz mono `i16` frames.
    pub audio_tx: async_channel::Sender<Vec<i16>>,
    /// Channel for fast `<50 ms` client tool acknowledgements.
    pub tool_result_tx: async_channel::Sender<ToolResult>,
    /// Stream of audio, interruption, transcript, and lifecycle events.
    pub events_rx: async_channel::Receiver<AiSessionEvent>,
    cancel: watch::Sender<bool>,
}

impl ElevenLabsSession {
    /// Spawns a live ElevenLabs Conversational AI session in the background.
    pub fn spawn(api_key: Zeroizing<String>, config: AiCallPromptConfig) -> Self {
        let (audio_tx, audio_rx) = async_channel::bounded::<Vec<i16>>(16);
        let (tool_result_tx, tool_result_rx) = async_channel::bounded::<ToolResult>(8);
        let (events_tx, events_rx) = async_channel::bounded::<AiSessionEvent>(32);
        let (cancel, cancel_rx) = watch::channel(false);

        tokio::spawn(async move {
            match run_session(
                api_key,
                config,
                audio_rx,
                tool_result_rx,
                events_tx.clone(),
                cancel_rx.clone(),
            )
            .await
            {
                Ok(()) => {
                    // Only emit EndedCleanly when the server ended the call (not local cancel/Takeover).
                    if !*cancel_rx.borrow() {
                        let _ = events_tx.send(AiSessionEvent::EndedCleanly).await;
                    }
                }
                Err(error) => {
                    if !*cancel_rx.borrow() {
                        let _ = events_tx
                            .send(AiSessionEvent::Disconnected(error.to_string()))
                            .await;
                    }
                }
            }
        });
        Self {
            audio_tx,
            tool_result_tx,
            events_rx,
            cancel,
        }
    }

    /// Signals the background WebSocket task to close cleanly.
    pub fn stop(&self) {
        let _ = self.cancel.send(true);
    }
}

impl Drop for ElevenLabsSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Encodes `i16` little-endian PCM samples to Base64 without intermediate copy overhead.
pub fn pcm_to_base64(samples: &[i16]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

/// Decodes Base64 little-endian `i16` PCM bytes. Rejects odd-length payloads.
pub fn base64_to_pcm(encoded: &str) -> Result<Vec<i16>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .context("Invalid Base64 audio chunk from ElevenLabs")?;
    if !bytes.len().is_multiple_of(2) {
        bail!(
            "Odd PCM byte length ({}) from ElevenLabs; expected 16-bit samples",
            bytes.len()
        );
    }
    let mut samples = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        samples.push(i16::from_le_bytes([pair[0], pair[1]]));
    }
    Ok(samples)
}

/// Parses an ElevenLabs audio format string (e.g. `"pcm_16000"`, `"pcm_24000"`).
///
/// Non-PCM encodings (such as `"ulaw_8000"`) return an explicit error so calls
/// fail cleanly instead of producing garbled audio.
pub fn parse_pcm_sample_rate(format: &str) -> Result<u32> {
    let normalized = format.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "pcm_8000" => Ok(8_000),
        "pcm_16000" => Ok(16_000),
        "pcm_22050" => Ok(22_050),
        "pcm_24000" => Ok(24_000),
        "pcm_44100" => Ok(44_100),
        "pcm_48000" => Ok(48_000),
        other => bail!(
            "Unsupported ElevenLabs audio format '{other}'. Configure the Agent for pcm_16000 (or another PCM rate)."
        ),
    }
}

/// Resamples mono `i16` PCM between two sample rates using `crate::call_audio::resample`.
pub fn resample_i16(samples: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if from_rate == to_rate || samples.is_empty() || from_rate == 0 || to_rate == 0 {
        return samples.to_vec();
    }
    let floats: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32768.0).collect();
    let resampled = resample(&floats, from_rate, to_rate);
    resampled
        .into_iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect()
}

/// Builds the initial `conversation_initiation_client_data` JSON payload,
/// including `conversation_config_override` whenever per-call overrides are set.
pub fn build_initiation_payload(config: &AiCallPromptConfig) -> Value {
    let mut vars = serde_json::Map::new();
    let prospect = config.prospect_name.trim();
    if !prospect.is_empty() {
        vars.insert("prospect_name".into(), Value::String(prospect.to_owned()));
    }
    let company = config.company.trim();
    if !company.is_empty() {
        vars.insert("company".into(), Value::String(company.to_owned()));
    }
    let note = config.note.trim();
    if !note.is_empty() {
        vars.insert("note".into(), Value::String(note.to_owned()));
    }
    let cal = config.calendar_link.trim();
    if !cal.is_empty() {
        vars.insert("calendar_link".into(), Value::String(cal.to_owned()));
    }

    let mut agent_override = serde_json::Map::new();
    if let Some(prompt) = config
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        agent_override.insert("prompt".into(), json!({ "prompt": prompt }));
    }
    if let Some(first) = config
        .first_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        agent_override.insert("first_message".into(), Value::String(first.to_owned()));
    }
    if let Some(lang) = config
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        agent_override.insert("language".into(), Value::String(lang.to_owned()));
    }

    let mut config_override = serde_json::Map::new();
    if !agent_override.is_empty() {
        config_override.insert("agent".into(), Value::Object(agent_override));
    }
    if let Some(voice) = config
        .voice_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        config_override.insert("tts".into(), json!({ "voice_id": voice }));
    }
    if let Some(max_secs) = config.max_duration_secs.filter(|&s| s > 0) {
        config_override.insert(
            "conversation".into(),
            json!({ "max_duration_seconds": max_secs }),
        );
    }

    let mut payload = serde_json::Map::new();
    payload.insert(
        "type".into(),
        Value::String("conversation_initiation_client_data".into()),
    );
    payload.insert("dynamic_variables".into(), Value::Object(vars));
    if !config_override.is_empty() {
        payload.insert(
            "conversation_config_override".into(),
            Value::Object(config_override),
        );
    }
    Value::Object(payload)
}

/// Parses one JSON text frame from ElevenLabs and updates `ProtocolState`.
pub fn parse_server_message(raw: &str, state: &mut ProtocolState) -> Result<ServerAction> {
    let value: Value =
        serde_json::from_str(raw).context("Malformed JSON message from ElevenLabs")?;
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        return Ok(ServerAction::Ignore);
    };

    match kind {
        "conversation_initiation_metadata" => {
            let meta = value
                .get("conversation_initiation_metadata_event")
                .unwrap_or(&value);
            if let Some(fmt) = meta.get("agent_output_audio_format").and_then(Value::as_str) {
                state.agent_output_rate = parse_pcm_sample_rate(fmt)?;
            }
            if let Some(fmt) = meta.get("user_input_audio_format").and_then(Value::as_str) {
                state.user_input_rate = parse_pcm_sample_rate(fmt)?;
            }
            Ok(ServerAction::Event(AiSessionEvent::Connected {
                output_rate: state.agent_output_rate,
                input_rate: state.user_input_rate,
            }))
        }
        "audio" => {
            let event = value.get("audio_event").unwrap_or(&value);
            let event_id = event
                .get("event_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            // Gap #4: discard delayed audio packets belonging to an interrupted turn.
            if state.last_interruption_event_id > 0
                && event_id > 0
                && event_id <= state.last_interruption_event_id
            {
                return Ok(ServerAction::Ignore);
            }
            let Some(b64) = event.get("audio_base_64").and_then(Value::as_str) else {
                return Ok(ServerAction::Ignore);
            };
            if b64.is_empty() {
                return Ok(ServerAction::Ignore);
            }
            let decoded = base64_to_pcm(b64)?;
            let samples = if state.agent_output_rate == RATE {
                decoded
            } else {
                resample_i16(&decoded, state.agent_output_rate, RATE)
            };
            Ok(ServerAction::Event(AiSessionEvent::Audio(samples)))
        }
        "interruption" => {
            let event = value.get("interruption_event").unwrap_or(&value);
            let event_id = event
                .get("event_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if event_id > state.last_interruption_event_id {
                state.last_interruption_event_id = event_id;
            }
            Ok(ServerAction::Event(AiSessionEvent::Interrupt { event_id }))
        }
        "ping" => {
            let event_id = value
                .get("ping_event")
                .and_then(|e| e.get("event_id"))
                .or_else(|| value.get("event_id"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(ServerAction::Pong(event_id))
        }
        "user_transcript" => {
            let text = value
                .get("user_transcription_event")
                .and_then(|e| e.get("user_transcript"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                Ok(ServerAction::Ignore)
            } else {
                Ok(ServerAction::Event(AiSessionEvent::UserTranscript(
                    text.to_owned(),
                )))
            }
        }
        "agent_response" => {
            let text = value
                .get("agent_response_event")
                .and_then(|e| e.get("agent_response"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                Ok(ServerAction::Ignore)
            } else {
                Ok(ServerAction::Event(AiSessionEvent::AgentResponse(
                    text.to_owned(),
                )))
            }
        }
        "client_tool_call" => {
            let call = value.get("client_tool_call").unwrap_or(&value);
            let call_id = call
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let name = call
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let parameters = call.get("parameters").cloned().unwrap_or(Value::Null);
            if call_id.is_empty() || name.is_empty() {
                Ok(ServerAction::Ignore)
            } else {
                Ok(ServerAction::Event(AiSessionEvent::ToolCall {
                    call_id,
                    name,
                    parameters,
                }))
            }
        }
        _ => Ok(ServerAction::Ignore),
    }
}

async fn fetch_signed_url(api_key: Zeroizing<String>, agent_id: String) -> Result<Zeroizing<String>> {
    tokio::task::spawn_blocking(move || {
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            bail!("ElevenLabs Agent ID is empty. Configure it in Settings.");
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .context("Could not create HTTP client for ElevenLabs")?;
        let response = client
            .get(SIGNED_URL_ENDPOINT)
            .query(&[("agent_id", agent_id)])
            .header("xi-api-key", api_key.as_str())
            .send()
            .context("Could not reach ElevenLabs signed-URL endpoint")?;
        let status = response.status();
        if !status.is_success() {
            bail!("ElevenLabs rejected signed-URL request (HTTP {status})");
        }
        let raw = response
            .text()
            .context("Could not read ElevenLabs signed-URL response")?;
        let body: Value =
            serde_json::from_str(&raw).context("Invalid JSON from ElevenLabs signed-URL endpoint")?;
        let Some(url) = body.get("signed_url").and_then(Value::as_str) else {
            bail!("ElevenLabs response did not contain signed_url");
        };
        if !url.starts_with("wss://") {
            bail!("ElevenLabs returned a non-TLS WebSocket URL");
        }
        Ok(Zeroizing::new(url.to_owned()))
    })
    .await
    .context("Signed-URL task panicked")?
}

async fn run_session(
    api_key: Zeroizing<String>,
    config: AiCallPromptConfig,
    audio_rx: async_channel::Receiver<Vec<i16>>,
    tool_result_rx: async_channel::Receiver<ToolResult>,
    events_tx: async_channel::Sender<AiSessionEvent>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<()> {
    let signed_url = fetch_signed_url(api_key, config.agent_id.clone()).await?;
    if *cancel_rx.borrow() {
        return Ok(());
    }

    let uri: http::Uri = signed_url
        .as_str()
        .parse()
        .context("Invalid signed WebSocket URI from ElevenLabs")?;
    let host = uri
        .host()
        .context("Signed WebSocket URI missing host")?
        .to_owned();
    let port = uri.port_u16().unwrap_or(443);

    let tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((host.as_str(), port)))
        .await
        .context("Timed out connecting to ElevenLabs WebSocket")?
        .context("TCP connect to ElevenLabs failed")?;
    let _ = tcp.set_nodelay(true);

    let connector = whatsapp_rust::transport::default_tls_connector()
        .map_err(|error| anyhow::anyhow!("Could not create TLS connector: {error}"))?;
    let tls = connector
        .wrap(&host, tcp)
        .await
        .map_err(|error| anyhow::anyhow!("TLS handshake to ElevenLabs failed: {error}"))?;

    let (mut ws, _) = tokio_websockets::ClientBuilder::from_uri(uri)
        .connect_on(tls)
        .await
        .map_err(|error| anyhow::anyhow!("ElevenLabs WebSocket handshake failed: {error}"))?;

    log::info!("[AI-CALL] connected to ElevenLabs WebSocket");

    let init_payload = build_initiation_payload(&config);
    ws.send(Message::text(init_payload.to_string()))
        .await
        .map_err(|error| anyhow::anyhow!("Failed to send ElevenLabs initiation payload: {error}"))?;

    let mut state = ProtocolState::default();

    loop {
        tokio::select! {
            biased;
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    let _ = ws.send(Message::close(None, "")).await;
                    let _ = ws.close().await;
                    return Ok(());
                }
            }
            tool = tool_result_rx.recv() => {
                if let Ok(result) = tool {
                    let msg = json!({
                        "type": "client_tool_result",
                        "tool_call_id": result.tool_call_id,
                        "result": result.result,
                        "is_error": result.is_error,
                    });
                    ws.send(Message::text(msg.to_string()))
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed sending tool result to ElevenLabs: {e}"))?;
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(msg)) => {
                        if msg.is_close() {
                            let close_info = msg.as_close();
                            match close_info {
                                None => {
                                    log::info!("[AI-CALL] ElevenLabs closed WebSocket cleanly");
                                    return Ok(());
                                }
                                Some((code, reason)) => {
                                    let raw = u16::from(code);
                                    if raw == 1000 || raw == 1001 {
                                        log::info!(
                                            "[AI-CALL] ElevenLabs closed cleanly (code={raw} reason={reason})"
                                        );
                                        return Ok(());
                                    }
                                    bail!("ElevenLabs closed WebSocket (code {raw}: {reason})");
                                }
                            }
                        }
                        if msg.is_ping() {
                            let _ = ws.send(Message::pong(msg.into_payload())).await;
                            continue;
                        }
                        if let Some(text) = msg.as_text() {
                            match parse_server_message(text, &mut state)? {
                                ServerAction::Event(ev) => {
                                    if events_tx.send(ev).await.is_err() {
                                        return Ok(());
                                    }
                                }
                                ServerAction::Pong(event_id) => {
                                    let pong = json!({ "type": "pong", "event_id": event_id });
                                    ws.send(Message::text(pong.to_string()))
                                        .await
                                        .map_err(|e| anyhow::anyhow!("Failed sending pong to ElevenLabs: {e}"))?;
                                }
                                ServerAction::Ignore => {}
                            }
                        }
                    }
                    Some(Err(error)) => {
                        bail!("ElevenLabs WebSocket read error: {error}");
                    }
                    None => {
                        return Ok(());
                    }
                }
            }
            chunk = audio_rx.recv() => {
                match chunk {
                    Ok(samples) => {
                        if samples.is_empty() {
                            continue;
                        }
                        let prepared = if state.user_input_rate == RATE {
                            samples
                        } else {
                            resample_i16(&samples, RATE, state.user_input_rate)
                        };
                        let payload = json!({
                            "user_audio_chunk": pcm_to_base64(&prepared),
                        });
                        ws.send(Message::text(payload.to_string()))
                            .await
                            .map_err(|e| anyhow::anyhow!("Failed sending audio to ElevenLabs: {e}"))?;
                    }
                    Err(_) => {
                        let _ = ws.send(Message::close(None, "")).await;
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_base64_round_trip_and_odd_byte_rejection() {
        let samples = vec![0_i16, 1234, -32768, 32767, -1];
        let b64 = pcm_to_base64(&samples);
        let decoded = base64_to_pcm(&b64).unwrap();
        assert_eq!(decoded, samples);

        // 3 bytes in base64 -> odd byte count must fail cleanly.
        let odd = base64::engine::general_purpose::STANDARD.encode([1_u8, 2, 3]);
        assert!(base64_to_pcm(&odd).is_err());
    }

    #[test]
    fn metadata_validates_pcm_and_rejects_ulaw() {
        let mut state = ProtocolState::default();
        let ok_msg = r#"{
            "type": "conversation_initiation_metadata",
            "conversation_initiation_metadata_event": {
                "agent_output_audio_format": "pcm_24000",
                "user_input_audio_format": "pcm_16000"
            }
        }"#;
        let action = parse_server_message(ok_msg, &mut state).unwrap();
        assert_eq!(
            action,
            ServerAction::Event(AiSessionEvent::Connected {
                output_rate: 24_000,
                input_rate: 16_000
            })
        );
        assert_eq!(state.agent_output_rate, 24_000);

        let bad_msg = r#"{
            "type": "conversation_initiation_metadata",
            "conversation_initiation_metadata_event": {
                "agent_output_audio_format": "ulaw_8000"
            }
        }"#;
        assert!(parse_server_message(bad_msg, &mut state).is_err());
    }

    #[test]
    fn auto_resamples_24khz_audio_to_16khz() {
        let mut state = ProtocolState {
            agent_output_rate: 24_000,
            user_input_rate: 16_000,
            last_interruption_event_id: 0,
        };
        // 240 samples at 24 kHz (10 ms) -> 160 samples at 16 kHz.
        let samples = vec![10_000_i16; 240];
        let msg = json!({
            "type": "audio",
            "audio_event": {
                "event_id": 5,
                "audio_base_64": pcm_to_base64(&samples),
            }
        })
        .to_string();
        match parse_server_message(&msg, &mut state).unwrap() {
            ServerAction::Event(AiSessionEvent::Audio(out)) => {
                assert_eq!(out.len(), 160);
            }
            other => panic!("expected Audio event, got {other:?}"),
        }
    }

    #[test]
    fn stale_audio_after_interruption_is_discarded() {
        let mut state = ProtocolState::default();
        let intr = r#"{"type":"interruption","interruption_event":{"event_id":10}}"#;
        assert_eq!(
            parse_server_message(intr, &mut state).unwrap(),
            ServerAction::Event(AiSessionEvent::Interrupt { event_id: 10 })
        );

        // Stale chunk with event_id <= 10 must be ignored.
        let stale = json!({
            "type": "audio",
            "audio_event": {
                "event_id": 9,
                "audio_base_64": pcm_to_base64(&[500_i16; 10]),
            }
        })
        .to_string();
        assert_eq!(
            parse_server_message(&stale, &mut state).unwrap(),
            ServerAction::Ignore
        );

        // Newer chunk with event_id > 10 passes through.
        let fresh = json!({
            "type": "audio",
            "audio_event": {
                "event_id": 11,
                "audio_base_64": pcm_to_base64(&[500_i16; 10]),
            }
        })
        .to_string();
        assert!(matches!(
            parse_server_message(&fresh, &mut state).unwrap(),
            ServerAction::Event(AiSessionEvent::Audio(v)) if v.len() == 10
        ));
    }

    #[test]
    fn parses_ping_transcripts_and_tool_calls() {
        let mut state = ProtocolState::default();
        assert_eq!(
            parse_server_message(r#"{"type":"ping","ping_event":{"event_id":42}}"#, &mut state)
                .unwrap(),
            ServerAction::Pong(42)
        );
        assert_eq!(
            parse_server_message(
                r#"{"type":"user_transcript","user_transcription_event":{"user_transcript":"Halo"}}"#,
                &mut state
            )
            .unwrap(),
            ServerAction::Event(AiSessionEvent::UserTranscript("Halo".into()))
        );
        assert_eq!(
            parse_server_message(
                r#"{"type":"agent_response","agent_response_event":{"agent_response":"Selamat siang"}}"#,
                &mut state
            )
            .unwrap(),
            ServerAction::Event(AiSessionEvent::AgentResponse("Selamat siang".into()))
        );
        assert_eq!(
            parse_server_message(
                r#"{"type":"client_tool_call","client_tool_call":{"tool_call_id":"tc_1","tool_name":"record_meeting_outcome","parameters":{"outcome":"booked"}}}"#,
                &mut state
            )
            .unwrap(),
            ServerAction::Event(AiSessionEvent::ToolCall {
                call_id: "tc_1".into(),
                name: "record_meeting_outcome".into(),
                parameters: json!({"outcome": "booked"}),
            })
        );
    }

    #[test]
    fn initiation_payload_emits_conversation_config_override_when_present() {
        let cfg = AiCallPromptConfig {
            agent_id: "agent_x".into(),
            prospect_name: "Budi".into(),
            company: "PT Contoh".into(),
            note: "Konfirmasi paket".into(),
            calendar_link: "https://cal.com/test".into(),
            system_prompt: Some("Kamu asisten ramah untuk konfirmasi paket.".into()),
            first_message: Some("Halo Pak Budi, paketnya sudah di lobi ya.".into()),
            voice_id: Some("RbNgJzKAV7jpYJNtCBpj".into()),
            language: Some("id".into()),
            max_duration_secs: Some(120),
        };
        let payload = build_initiation_payload(&cfg);
        assert_eq!(payload["dynamic_variables"]["calendar_link"], "https://cal.com/test");
        assert_eq!(
            payload["conversation_config_override"]["agent"]["prompt"]["prompt"],
            "Kamu asisten ramah untuk konfirmasi paket."
        );
        assert_eq!(
            payload["conversation_config_override"]["agent"]["first_message"],
            "Halo Pak Budi, paketnya sudah di lobi ya."
        );
        assert_eq!(
            payload["conversation_config_override"]["tts"]["voice_id"],
            "RbNgJzKAV7jpYJNtCBpj"
        );
        assert_eq!(
            payload["conversation_config_override"]["conversation"]["max_duration_seconds"],
            120
        );
    }
}
