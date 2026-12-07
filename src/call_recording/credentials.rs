//! Secure storage and validation for ElevenLabs Transcription (Scribe) API credentials.
//!
//! The API key is stored in the platform OS keyring via `keyring_core`, with a
//! fallback to the `ELEVENLABS_TRANSCRIPTION_API_KEY` environment variable. It is
//! never written to `settings.json` or emitted to application logs.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use keyring_core::api::CredentialStoreApi;
use serde::Deserialize;
use zeroize::Zeroizing;

pub const KEYRING_SERVICE: &str = "rocks.zapfast.ZapFast";
pub const KEYRING_USER: &str = "elevenlabs_transcription_api_key";
pub const ENV_VAR: &str = "ELEVENLABS_TRANSCRIPTION_API_KEY";
const USER_ENDPOINT: &str = "https://api.elevenlabs.io/v1/user";

/// Where the active ElevenLabs Transcription API key was loaded from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptionKeySource {
    Keyring,
    EnvVar,
}

fn platform_store() -> Result<Arc<dyn CredentialStoreApi>> {
    #[cfg(target_os = "linux")]
    let store = zbus_secret_service_keyring_store::Store::new();
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new();
    #[cfg(windows)]
    let store = windows_native_keyring_store::Store::new();
    Ok(store
        .map_err(|error| anyhow::anyhow!("{error}"))
        .context("Could not open the OS keyring")? as Arc<dyn CredentialStoreApi>)
}

fn normalize_key(raw: &str) -> Option<Zeroizing<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(Zeroizing::new(trimmed.to_owned()))
    }
}

fn load_transcription_api_key_with(
    store: &dyn CredentialStoreApi,
    env_fallback: Option<&str>,
) -> Result<Option<(Zeroizing<String>, TranscriptionKeySource)>> {
    let entry = store
        .build(KEYRING_SERVICE, KEYRING_USER, None)
        .map_err(|error| anyhow::anyhow!("{error}"))
        .context("Could not open ZapFast's ElevenLabs transcription keyring entry")?;
    match entry.get_secret() {
        Ok(bytes) => {
            let text = Zeroizing::new(
                String::from_utf8(bytes).context(
                    "Stored ElevenLabs transcription API key in OS keyring is not valid UTF-8",
                )?,
            );
            if let Some(key) = normalize_key(&text) {
                return Ok(Some((key, TranscriptionKeySource::Keyring)));
            }
        }
        Err(keyring_core::Error::NoEntry) => {}
        Err(error) => {
            return Err(anyhow::anyhow!("{error}"))
                .context("Could not read ElevenLabs transcription API key from OS keyring");
        }
    }

    Ok(env_fallback
        .and_then(normalize_key)
        .map(|key| (key, TranscriptionKeySource::EnvVar)))
}

/// Loads the ElevenLabs Transcription API key from the OS keyring, falling back to
/// `ELEVENLABS_TRANSCRIPTION_API_KEY`.
pub fn load_transcription_api_key() -> Result<Option<(Zeroizing<String>, TranscriptionKeySource)>> {
    let env_val = std::env::var(ENV_VAR).ok();
    match platform_store() {
        Ok(store) => load_transcription_api_key_with(&*store, env_val.as_deref()),
        Err(_) => Ok(env_val
            .as_deref()
            .and_then(normalize_key)
            .map(|key| (key, TranscriptionKeySource::EnvVar))),
    }
}

/// Saves the ElevenLabs Transcription API key to the OS keyring. An empty/whitespace
/// key clears any stored entry.
pub fn save_transcription_api_key(key: &str) -> Result<()> {
    let Some(trimmed) = normalize_key(key) else {
        return clear_transcription_api_key();
    };
    let store = platform_store()?;
    let entry = store
        .build(KEYRING_SERVICE, KEYRING_USER, None)
        .map_err(|error| anyhow::anyhow!("{error}"))
        .context("Could not open ZapFast's ElevenLabs transcription keyring entry")?;
    entry
        .set_secret(trimmed.as_bytes())
        .map_err(|error| anyhow::anyhow!("{error}"))
        .context("Could not save ElevenLabs transcription API key in OS keyring")?;
    Ok(())
}

/// Removes any stored ElevenLabs Transcription API key from the OS keyring.
pub fn clear_transcription_api_key() -> Result<()> {
    let store = platform_store()?;
    let entry = store
        .build(KEYRING_SERVICE, KEYRING_USER, None)
        .map_err(|error| anyhow::anyhow!("{error}"))
        .context("Could not open ZapFast's ElevenLabs transcription keyring entry")?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(error) => Err(anyhow::anyhow!("{error}"))
            .context("Could not remove ElevenLabs transcription API key from OS keyring"),
    }
}

#[derive(Deserialize)]
struct UserResponse {
    subscription: Option<UserSubscription>,
}

#[derive(Deserialize)]
struct UserSubscription {
    tier: Option<String>,
}

/// Validates an ElevenLabs Transcription API key by calling `GET /v1/user`.
/// Never logs the API key.
pub fn test_transcription_api_key(key: &str) -> Result<String> {
    let Some(api_key) = normalize_key(key) else {
        bail!("ElevenLabs transcription API key is required");
    };

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("Could not initialize HTTP client")?;

    let response = client
        .get(USER_ENDPOINT)
        .header("xi-api-key", api_key.as_str())
        .send()
        .context("Could not reach ElevenLabs API")?;

    let status = response.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        bail!("ElevenLabs rejected the transcription API key ({status})");
    }
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        let truncated: String = body.chars().take(200).collect();
        bail!("ElevenLabs API returned {status}: {truncated}");
    }

    let body = response
        .text()
        .context("Could not read ElevenLabs user response")?;
    if let Ok(parsed) = serde_json::from_str::<UserResponse>(&body)
        && let Some(tier) = parsed.subscription.and_then(|s| s.tier)
    {
        let tier = tier.trim();
        if !tier.is_empty() {
            return Ok(format!("Connected (tier: {tier})"));
        }
    }

    Ok("Connected (OK)".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyring_core::mock::Store as MockStore;

    #[test]
    fn load_prefers_keyring_and_falls_back_to_env() {
        let store = MockStore::new().expect("mock store");
        let entry = store
            .build(KEYRING_SERVICE, KEYRING_USER, None)
            .expect("mock entry");

        let loaded = load_transcription_api_key_with(&*store, Some("  env-key  "))
            .expect("env fallback");
        assert_eq!(
            loaded,
            Some((
                Zeroizing::new("env-key".to_owned()),
                TranscriptionKeySource::EnvVar
            ))
        );

        entry.set_secret(b"keyring-key").expect("save secret");
        let loaded = load_transcription_api_key_with(&*store, Some("env-key"))
            .expect("keyring priority");
        assert_eq!(
            loaded,
            Some((
                Zeroizing::new("keyring-key".to_owned()),
                TranscriptionKeySource::Keyring
            ))
        );
    }
}
