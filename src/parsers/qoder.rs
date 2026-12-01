//! International Qoder CLI/IDE transcripts.
//!
//! This is the `qoder` client added in Token Monitor 0.95.0. It is deliberately
//! **not** `qodercn`: the two ids have separate catalog rows, separate source
//! roots and separate environment overrides, and enabling one never scans the
//! other. See `docs/migration/drift-0.88-to-0.95.md`.
//!
//! # Lane semantics differ from Qoder CN, so this is a separate reader
//!
//! Qoder CN's `input_tokens` *includes* `cache_read_input_tokens`, so that reader
//! subtracts the cached subset before emitting uncached input. International
//! transcripts instead report input and cache as **separate buckets**, so nothing
//! is subtracted here. Sharing one function between the two would silently
//! inflate or deflate every row by its cached share.
//!
//! Both lanes share the same *stream* parser upstream (fragment assembly, request
//! dedup, subagent labels), and one consequence is documented explicitly: a
//! reported reasoning count contributes to generated output and to the total.
//! This reader records `output` and `reasoning` as reported and relies on the
//! accounting layer, which already sums reasoning into its total, rather than
//! folding reasoning into `output` twice.
//!
//! # Not implemented, recorded rather than guessed
//!
//! - Character-count estimates. The reference disables them for both Qoder lanes,
//!   so a record with no token fields is uncountable, not measured zero.
//! - Reconstructing a model behind a dynamic slot (`dfmodel`, `gfmodel`,
//!   `qfmodel`). Those values change meaning per release, so they stay as
//!   recorded and carry no provider hint.
//! - The per-source last-complete-snapshot cache. A failed read is a visible
//!   failure that keeps the prior committed generation.
//! - Credits crossing into usage. Credits are quota units, not tokens.

use super::{CostStatus, ReaderError, ResponseUsage, jsonl::MAX_RECORD_BYTES};
use crate::accounting::{SessionKey, TokenCounts};
use serde_json::Value;

pub const MAX_RESPONSES: usize = 16_384;
const MAX_IDENTITY_BYTES: usize = 4_096;
const MAX_RETAINED_IDENTITY_BYTES: usize = 8 * 1024 * 1024;

pub const CLIENT: &str = "qoder";
pub const DEFAULT_MODEL: &str = "qoder-agent";

/// A routing tier names a tier, not the model behind it, so no catalog price may
/// attach to it.
const ROUTING_TIERS: &[&str] = &["auto", "ultimate", "performance", "efficient", "lite"];

/// One international Qoder transcript source.
pub struct QoderReader {
    source: String,
    fallback_timestamp_ms: i64,
    responses: Vec<ResponseUsage>,
    seen: std::collections::HashSet<String>,
    retained_identity_bytes: usize,
}

impl QoderReader {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            fallback_timestamp_ms: 0,
            responses: Vec::new(),
            seen: std::collections::HashSet::new(),
            retained_identity_bytes: 0,
        }
    }

    /// Timestamp used when a record carries none, normally the file mtime.
    pub fn with_fallback_timestamp(mut self, timestamp_ms: Option<i64>) -> Self {
        self.fallback_timestamp_ms = timestamp_ms.unwrap_or(0);
        self
    }

    /// Ingest one transcript line. Non-assistant lines carry no usage.
    pub fn ingest(&mut self, record: &[u8]) -> Result<(), ReaderError> {
        let Some(line) = parse_transcript_line(record)? else {
            return Ok(());
        };
        let source = self.source.clone();
        self.ingest_row(TranscriptRow {
            source: &source,
            session_id: line.session_id.as_deref(),
            message_id: line.message_id.as_deref(),
            input: line.input,
            cache_read: line.cache_read,
            output: line.output,
            reasoning: line.reasoning,
            model: line.model.as_deref(),
            workspace: line.workspace.as_deref(),
            created_at_ms: if line.created_at_ms != 0 {
                line.created_at_ms
            } else {
                self.fallback_timestamp_ms
            },
        })
    }

    fn ingest_row(&mut self, row: TranscriptRow<'_>) -> Result<(), ReaderError> {
        // A plan-billed first-party row records credits and a context ratio but no
        // tokens, so an all-zero row is uncountable, not measured zero usage.
        if row.input == 0 && row.cache_read == 0 && row.output == 0 && row.reasoning == 0 {
            return Ok(());
        }
        let model = row.model.unwrap_or(DEFAULT_MODEL).to_owned();
        if !valid_identity(&model) {
            return Err(ReaderError::InvalidRecord);
        }
        let session_tail = row
            .session_id
            .filter(|value| valid_identity(value))
            .unwrap_or("unknown");
        let session = format!("{CLIENT}:{}:{session_tail}", row.source);
        if session.len() > MAX_IDENTITY_BYTES {
            return Err(ReaderError::Declined("Qoder session identity"));
        }
        let message = row
            .message_id
            .filter(|value| valid_identity(value))
            .unwrap_or(session_tail);
        let identity = format!("{session}:{message}");
        if identity.len() > MAX_IDENTITY_BYTES {
            return Err(ReaderError::Declined("Qoder message identity"));
        }
        // A replayed transcript line must reproduce the same key and collapse.
        let dedup = row
            .created_at_ms
            .checked_abs()
            .map(|stamp| format!("{identity}:{stamp}"))
            .unwrap_or_else(|| identity.clone());
        if !self.seen.insert(dedup.clone()) {
            return Ok(());
        }
        let (workspace_key, workspace_label) = match row.workspace {
            Some(workspace) if !workspace.is_empty() => classify_workspace(workspace),
            _ => (None, None),
        };
        let usage = ResponseUsage {
            key: SessionKey::new(CLIENT, &session),
            model: model.clone(),
            tokens: TokenCounts {
                input: row.input,
                output: row.output,
                cache_read: row.cache_read,
                // Qoder never persists cache writes or a reasoning split we can
                // trust separately from output, so neither is inferred.
                cache_write: 0,
                reasoning: row.reasoning,
            },
            cache_write_1h: 0,
            timestamp_ms: row.created_at_ms,
            dedup_key: Some(dedup),
            billing_provider_hint: (!is_routing_tier(&model)).then(|| CLIENT.to_owned()),
            service_tier: None,
            agent: None,
            workspace_key,
            workspace_label,
            title: None,
            cost: CostStatus::Unavailable,
        };
        self.push(usage)
    }

    fn push(&mut self, usage: ResponseUsage) -> Result<(), ReaderError> {
        if self.responses.len() == MAX_RESPONSES {
            return Err(ReaderError::Capacity("Qoder responses"));
        }
        let identity_bytes = usage.dedup_key.as_ref().map_or(0, String::len);
        self.retained_identity_bytes = self
            .retained_identity_bytes
            .checked_add(identity_bytes)
            .filter(|bytes| *bytes <= MAX_RETAINED_IDENTITY_BYTES)
            .ok_or(ReaderError::Capacity("Qoder identities"))?;
        self.responses.push(usage);
        Ok(())
    }

    pub fn snapshot(&self) -> Vec<ResponseUsage> {
        self.responses.clone()
    }

    pub fn has_supported_usage(&self) -> bool {
        !self.responses.is_empty()
    }
}

/// One usage row, from a transcript line.
pub struct TranscriptRow<'a> {
    pub source: &'a str,
    pub session_id: Option<&'a str>,
    pub message_id: Option<&'a str>,
    pub input: u64,
    pub cache_read: u64,
    pub output: u64,
    pub reasoning: u64,
    pub model: Option<&'a str>,
    pub workspace: Option<&'a str>,
    pub created_at_ms: i64,
}

/// The usage subset of one transcript line.
pub struct TranscriptUsage {
    pub session_id: Option<String>,
    pub message_id: Option<String>,
    pub model: Option<String>,
    pub workspace: Option<String>,
    pub created_at_ms: i64,
    pub input: u64,
    pub cache_read: u64,
    pub output: u64,
    pub reasoning: u64,
}

fn is_routing_tier(model: &str) -> bool {
    ROUTING_TIERS.contains(&model.trim().to_ascii_lowercase().as_str())
}

/// Keep a real path as the workspace key and a bare project name as the label.
///
/// The runtime store rejects absolute-path text in identity columns, so a path is
/// reduced to its final component there.
fn classify_workspace(workspace: &str) -> (Option<String>, Option<String>) {
    let value = workspace.trim().trim_end_matches(['/', '\\']);
    if value.is_empty() || value == "." {
        return (None, None);
    }
    if value.contains(['/', '\\']) {
        let label = value
            .rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .filter(|part| valid_identity(part))
            .map(str::to_owned);
        return (None, label);
    }
    if !valid_identity(value) {
        return (None, None);
    }
    (None, Some(value.to_owned()))
}

/// `Number(value)` truncated, rejecting negatives and non-finite values.
fn numeric(value: Option<&Value>) -> Result<Option<u64>, ReaderError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let number = match value {
        Value::Null => 0.0,
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Number(number) => number.as_f64().ok_or(ReaderError::InvalidRecord)?,
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed
                    .parse::<f64>()
                    .map_err(|_| ReaderError::InvalidRecord)?
            }
        }
        _ => return Err(ReaderError::InvalidRecord),
    };
    if !number.is_finite() || number < 0.0 || number > MAX_SAFE_INTEGER as f64 {
        return Err(ReaderError::InvalidRecord);
    }
    Ok(Some(number.trunc() as u64))
}

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_IDENTITY_BYTES && !value.chars().any(char::is_control)
}

/// A transcript line's parseable subset, so the reader stays byte-slice only.
pub fn parse_transcript_line(line: &[u8]) -> Result<Option<TranscriptUsage>, ReaderError> {
    if line.len() > MAX_RECORD_BYTES {
        return Err(ReaderError::Capacity("Qoder line"));
    }
    let value: Value = serde_json::from_slice(line).map_err(|_| ReaderError::InvalidRecord)?;
    let Some(object) = value.as_object() else {
        return Err(ReaderError::InvalidRecord);
    };
    let kind = object.get("type").and_then(Value::as_str);
    if kind != Some("assistant") {
        return Ok(None);
    }
    let message = object.get("message");
    let Some(usage) = message
        .and_then(|message| message.get("usage"))
        .filter(|usage| usage.is_object())
    else {
        return Ok(None);
    };
    let (input, cache_read, output, reasoning) = counters(usage)?;
    Ok(Some(TranscriptUsage {
        session_id: object
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        message_id: message
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
            .or_else(|| object.get("uuid").and_then(Value::as_str))
            .map(str::to_owned),
        model: message
            .and_then(|message| message.get("model"))
            .and_then(Value::as_str)
            .map(transcript_model)
            .filter(|model| !model.is_empty()),
        workspace: object.get("cwd").and_then(Value::as_str).map(str::to_owned),
        created_at_ms: object
            .get("timestamp")
            .and_then(crate::parsers::timestamps::parse_timestamp_value)
            .unwrap_or(0),
        input,
        cache_read,
        output,
        reasoning,
    }))
}

/// Independent input, cache, output and reasoning counters.
///
/// International transcripts report input and cache **separately**, so nothing is
/// subtracted. Two spellings are accepted because the same stream parser emits
/// both: the Claude-compatible snake_case keys, and Gemini-style camelCase counts.
/// Gemini's `promptTokenCount` is cache-inclusive and is split once here, which is
/// the documented exception in this lane.
pub fn counters(usage: &Value) -> Result<(u64, u64, u64, u64), ReaderError> {
    let Some(object) = usage.as_object() else {
        return Err(ReaderError::InvalidRecord);
    };
    let reasoning = numeric(object.get("reasoning_tokens"))?
        .or(numeric(object.get("thoughtsTokenCount"))?)
        .unwrap_or(0);

    if let Some(prompt_total) = numeric(object.get("promptTokenCount"))? {
        // Gemini-style: the prompt count already contains the cached part.
        let cached = numeric(object.get("cachedContentTokenCount"))?.unwrap_or(0);
        let input = prompt_total.saturating_sub(cached);
        let cache_read = prompt_total.min(cached);
        let output = numeric(object.get("candidatesTokenCount"))?.unwrap_or(0);
        return Ok((input, cache_read, output, reasoning));
    }

    let input = numeric(object.get("input_tokens"))?.ok_or(ReaderError::InvalidRecord)?;
    let cache_read = numeric(object.get("cache_read_input_tokens"))?.unwrap_or(0);
    let output = numeric(object.get("output_tokens"))?.ok_or(ReaderError::InvalidRecord)?;
    Ok((input, cache_read, output, reasoning))
}

/// A transcript model string, with only a `qoder-custom-<profile>/` prefix
/// stripped: the real model may itself be provider-qualified.
pub fn transcript_model(raw: &str) -> String {
    let model = raw.trim();
    if model.is_empty() {
        return String::new();
    }
    let key = match model.find('/') {
        Some(slash) if model.starts_with("qoder-custom-") && slash > 0 => &model[slash + 1..],
        _ => model,
    };
    key.to_owned()
}
