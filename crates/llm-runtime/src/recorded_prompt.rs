//! Inline media is admitted by the host and bound to one user row. Only the
//! ordinary, non-secret caption is allowed through durable queues and JSONL.
use crate::{LlmError, LlmRequest};
use base64::{engine::general_purpose::STANDARD, Engine};
use lingxi_core::types::MessageId;
use lingxi_llm_client::protocol::{ContentBlock, MessageRole};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 44 + 48_000 * 20;
struct Clip {
    session: String,
    profile: String,
    model: String,
    wav: String,
    caption: String,
    created: Instant,
    row: Option<MessageId>,
}

static CLIPS: LazyLock<Mutex<HashMap<String, Clip>>> = LazyLock::new(Default::default);
fn clips() -> std::sync::MutexGuard<'static, HashMap<String, Clip>> {
    CLIPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn invalid() -> LlmError {
    LlmError::InvalidRequest {
        message: "Recording expired or its destination changed. Record again.".into(),
    }
}

fn wave(data: &str) -> Option<u32> {
    if data.len() > MAX_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let b = STANDARD.decode(data).ok()?;
    if b.len() < 46 || b.len() % 2 != 0 {
        return None;
    }
    let n = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    let rate = n(24);
    if &b[0..4] != b"RIFF"
        || &b[8..16] != b"WAVEfmt "
        || n(4) as usize != b.len() - 8
        || n(16) != 16
        || n(20) != 0x10001
        || !matches!(rate, 16000 | 24000)
        || n(28) != 2 * rate
        || n(32) != 0x100002
        || &b[36..40] != b"data"
        || n(40) as usize != b.len() - 44
        || n(40) > 40 * rate
    {
        return None;
    }
    Some(n(40) * 500 / rate)
}

/// A random caption prevents a queued or simultaneous message from acquiring
/// another submission's audio. A late source can never recover the recording.
pub fn stage(
    session: String,
    profile: String,
    model: String,
    text: String,
    wav: String,
) -> Result<String, LlmError> {
    let ms = wave(&wav).ok_or_else(invalid)?;
    if text.len() > 16384
        || [&session, &profile, &model]
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 512)
    {
        return Err(invalid());
    }
    let key = format!(
        "[Audio {}.{:01}s · {}]",
        ms / 1000,
        (ms / 100) % 10,
        uuid::Uuid::new_v4().simple()
    );
    let caption = if text.is_empty() {
        key.clone()
    } else {
        format!("{key}\n{text}")
    };
    let mut entries = clips();
    if entries.len() >= 8
        || entries
            .values()
            .any(|c| c.session == session && c.row.is_none())
    {
        return Err(invalid());
    }
    entries.insert(
        key.clone(),
        Clip {
            session,
            profile,
            model,
            wav,
            caption: caption.clone(),
            created: Instant::now(),
            row: None,
        },
    );
    drop(entries);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(120)).await;
        let mut entries = clips();
        if let Some(clip) = entries.get_mut(&key) {
            if clip.row.is_some() {
                // Retain the expired marker until the turn guard drops. A slow
                // preflight must fail instead of submitting a bare caption.
                clip.wav = String::new();
            } else {
                entries.remove(&key);
            }
        }
    });
    Ok(caption)
}

pub struct TurnRecording(String);
impl Drop for TurnRecording {
    fn drop(&mut self) {
        clips().remove(&self.0);
    }
}

/// A restored, already consumed recording cannot become a new text prompt.
pub fn is_recording_caption(text: &str) -> bool {
    let Some(header) = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("[Audio "))
        .and_then(|line| line.strip_suffix(']'))
    else {
        return false;
    };
    let Some((duration, nonce)) = header.split_once("s · ") else {
        return false;
    };
    nonce.len() == 32
        && nonce.bytes().all(|b| b.is_ascii_hexdigit())
        && duration.parse::<f32>().is_ok()
}

/// Hold this guard for the duration of the streaming driver, including aborts.
pub fn bind(session: &str, caption: &str, row: MessageId) -> Option<TurnRecording> {
    let mut entries = clips();
    let (key, clip) = entries.iter_mut().find(|(_, clip)| {
        clip.session == session && clip.caption == caption && clip.row.is_none()
    })?;
    clip.row = Some(row);
    Some(TurnRecording(key.clone()))
}

/// Called only for a main model request. Auxiliary queries and future turns
/// receive just the transcript. Never fall back to another model or account.
pub(crate) fn project(req: &mut LlmRequest) -> Result<(), LlmError> {
    let mut entries = clips();
    if entries.is_empty() {
        return Ok(());
    }
    let mut matches = entries.iter().filter_map(|(key, clip)| {
        let row = clip.row?;
        let i = req
            .execution
            .request_content_source_ids
            .iter()
            .position(|parts| parts.iter().any(|ids| ids.contains(&row)))?;
        Some((key.clone(), row, i))
    });
    let Some((key, row, i)) = matches.next() else {
        return Ok(());
    };
    if matches.next().is_some() {
        return Err(invalid());
    }
    let clip = entries.remove(&key).ok_or_else(invalid)?;
    drop(entries);
    let message = req.input.messages.get_mut(i).ok_or_else(invalid)?;
    if clip.wav.is_empty()
        || message.role != MessageRole::User
        || clip.created.elapsed() >= Duration::from_secs(120)
    {
        return Err(invalid());
    }
    let sources = &mut req.execution.request_content_source_ids[i];
    let j = message
        .content
        .iter()
        .enumerate()
        .position(|(j, b)| {
            sources.get(j).is_some_and(|ids| ids.contains(&row))
                && matches!(b,ContentBlock::Text{text,..} if text==&clip.caption)
        })
        .ok_or_else(invalid)?;
    let audio = ContentBlock::Audio {
        format: "wav".into(),
        data: clip.wav,
    };
    if clip.caption == key {
        message.content[j] = audio;
    } else {
        if let ContentBlock::Text { text, .. } = &mut message.content[j] {
            *text = clip.caption[key.len() + 1..].to_owned();
        }
        message.content.push(audio);
        sources.push(std::iter::once(row).collect());
    }
    // GLM-4-Voice accepts speech turns without function declarations.
    if clip.model == "glm-4-voice" {
        req.input.tools.clear();
        req.set_tool_choice(None);
    }
    req.execution.recorded_destination = Some((clip.session, clip.profile, clip.model));
    Ok(())
}

pub(crate) fn validate_attempt(
    req: &mut LlmRequest,
    runtime: &crate::ModelRuntime,
) -> Result<(), LlmError> {
    let Some((session, profile, model)) = &req.execution.recorded_destination else {
        return Ok(());
    };
    let route = runtime
        .resolve_media_route(&req.input.model, req.profile.as_deref())?
        .main;
    if req.execution.request_session_id.as_ref() != Some(session)
        || route.profile_name != *profile
        || route.request_model != *model
    {
        return Err(invalid());
    }
    let attempts = req
        .execution
        .api_attempts_left
        .take()
        .map_or_else(|| crate::ApiAttemptsLeft::new(1), |budget| budget.capped(1));
    req.execution.api_attempts_left = Some(attempts);
    Ok(())
}
