//! Session detail: a lazy, bounded transcript read.
//!
//! Reference: `docs/architecture.md` "Session Detail" and the provider transcript
//! readers under `src/shared/providers/*`.
//!
//! The three requirements this module exists to satisfy:
//!
//! - **Lazy.** Nothing here runs on a collection pass. A caller asks for one
//!   session's detail because a person opened it; the reader opens one file, not a
//!   tree.
//! - **Bounded.** A single record is capped at [`MAX_RECORD_BYTES`] (16 MiB, the
//!   same cap `parsers::jsonl` uses) and a whole read at [`MAX_READ_BYTES`]. A
//!   shorter tail is returned with `truncated` set rather than an error: a
//!   person would rather see the first messages of a huge transcript than
//!   nothing.
//! - **No caching.** This module holds no transcript. A read returns owned
//!   entries and drops its buffer; the UI may keep them while the panel is open,
//!   and nothing here retains them afterwards.
//!
//! Replay dedup is the fourth: a resumed or forked transcript repeats earlier
//! records, and showing them twice is the most visible failure a transcript view
//! can have. Dedup is by a record's own stable identity when it has one, and by
//! its normalized content otherwise — never by position, because a replay can
//! start at a different offset.

use std::collections::HashSet;
use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The cap on one record, matching `parsers::jsonl::MAX_RECORD_BYTES`.
pub const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// The most a single detail read returns.
///
/// Larger than one record on purpose — a transcript of many small turns is the
/// normal case — but still bounded, so opening a pathological session cannot
/// exhaust memory.
pub const MAX_READ_BYTES: u64 = 64 * 1024 * 1024;

/// The most entries one read returns.
pub const MAX_ENTRIES: usize = 4_096;

/// The most characters kept from one message.
///
/// A message is display text, so a very long one is elided rather than streamed:
/// the alternative is a row that takes a megabyte to lay out.
pub const MAX_MESSAGE_CHARS: usize = 32_768;

#[derive(Debug)]
pub enum DetailError {
    Io(std::io::ErrorKind),
    /// The file is compressed in a format this build cannot decode.
    UnsupportedCompression(&'static str),
    NotAFile,
}

impl fmt::Display for DetailError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(formatter, "transcript read failed ({kind:?})"),
            Self::UnsupportedCompression(kind) => {
                write!(formatter, "unsupported transcript compression: {kind}")
            }
            Self::NotAFile => formatter.write_str("transcript must be a regular file"),
        }
    }
}

impl std::error::Error for DetailError {}

impl From<std::io::Error> for DetailError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }
}

pub type Result<T> = std::result::Result<T, DetailError>;

/// One transcript entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    /// Who produced it, as the transcript records it.
    pub role: Role,
    pub text: String,
    /// The record's own timestamp, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
    /// True when `text` was cut at [`MAX_MESSAGE_CHARS`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub elided: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    User,
    Assistant,
    System,
    Tool,
    /// A record this build could read the shape of but not attribute.
    Other,
}

/// A bounded read of one transcript.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transcript {
    pub entries: Vec<Entry>,
    /// Records skipped as replays of one already shown.
    pub deduplicated: usize,
    /// True when the read stopped at a cap rather than at end of file.
    pub truncated: bool,
    /// The encoding the file was found in.
    pub encoding: Encoding,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Encoding {
    #[default]
    Plain,
    Zstd,
    Gzip,
}

/// Detect a transcript's encoding from its magic bytes.
///
/// By magic, not by extension: providers disagree about whether a compressed
/// transcript keeps its `.jsonl` name, and a file renamed on disk must still read.
pub fn detect_encoding(head: &[u8]) -> Result<Encoding> {
    if head.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Ok(Encoding::Zstd);
    }
    if head.starts_with(&[0x1f, 0x8b]) {
        return Ok(Encoding::Gzip);
    }
    // zstd also allows a skippable frame first; only the standard frame is read
    // here, which is what every provider this build supports writes.
    Ok(Encoding::Plain)
}

/// Read one transcript, lazily and within bounds.
///
/// The file is opened only here. `max_bytes` bounds the *decoded* size; a
/// compressed transcript that expands past it is cut at a record boundary, with
/// `truncated` set, rather than failing.
pub fn read_transcript(path: &Path, max_bytes: u64) -> Result<Transcript> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(DetailError::NotAFile);
    }
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut head = [0_u8; 4];
    let filled = read_up_to(&mut reader, &mut head)?;
    let encoding = detect_encoding(&head[..filled])?;
    let bound = max_bytes.min(MAX_READ_BYTES);
    let decoded: Box<dyn Read> = match encoding {
        Encoding::Plain => Box::new(reader),
        Encoding::Zstd => Box::new(zstd_reader(reader)?),
        Encoding::Gzip => {
            // No supported provider writes a gzip transcript; only zstd is in
            // use. Refusing by name is honest, where decoding a format nothing
            // produces would be untested code pretending to be a feature.
            return Err(DetailError::UnsupportedCompression("gzip"));
        }
    };
    let mut transcript = Transcript {
        encoding,
        ..Transcript::default()
    };
    let mut seen = HashSet::new();
    let mut limited = BufReader::with_capacity(
        64 * 1024,
        BoundedReader {
            inner: decoded,
            remaining: bound,
        },
    );
    let mut line = Vec::new();
    let mut total = 0_u64;
    loop {
        line.clear();
        match read_line_bounded(&mut limited, &mut line) {
            Ok(0) => break,
            Ok(read) => total += read as u64,
            Err(_) => {
                transcript.truncated = true;
                break;
            }
        }
        if total >= bound || transcript.entries.len() >= MAX_ENTRIES {
            transcript.truncated = true;
            break;
        }
        let text = match std::str::from_utf8(&line) {
            Ok(text) => text.trim(),
            // A partial multibyte character at a truncation boundary is expected;
            // the record is skipped rather than reported as corrupt.
            Err(_) => continue,
        };
        if text.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            continue;
        };
        let Some(entry) = parse_entry(&value) else {
            continue;
        };
        if !seen.insert(dedup_key(&value, &entry)) {
            transcript.deduplicated += 1;
            continue;
        }
        transcript.entries.push(entry);
    }
    Ok(transcript)
}

fn read_up_to<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..])? {
            0 => break,
            count => filled += count,
        }
    }
    Ok(filled)
}

/// `read_line` with the record cap applied.
///
/// Returns `Ok(0)` at end of file. A record longer than the cap is an error so the
/// caller can stop the whole read: skipping it would silently reorder the
/// transcript around a gap.
fn read_line_bounded<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> Result<usize> {
    let mut total = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let (chunk, consumed, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (&available[..=index], index + 1, true),
            None => (available, available.len(), false),
        };
        if out.len() + chunk.len() > MAX_RECORD_BYTES {
            return Err(DetailError::UnsupportedCompression("record exceeds cap"));
        }
        out.extend_from_slice(chunk);
        total += consumed;
        reader.consume(consumed);
        if done {
            return Ok(total);
        }
    }
}

fn zstd_reader<R: Read + 'static>(reader: R) -> Result<Box<dyn Read>> {
    use ruzstd::decoding::StreamingDecoder;
    // The same window cap the ZED reader uses: a frame may not demand an
    // unbounded buffer before it has produced a byte.
    let decoder = StreamingDecoder::new_with_max_window_size(reader, MAX_ZSTD_WINDOW)
        .map_err(|_| DetailError::UnsupportedCompression("zstd"))?;
    Ok(Box::new(decoder))
}

/// The most zstd window a transcript may declare.
const MAX_ZSTD_WINDOW: u64 = 128 * 1024 * 1024;

/// A reader that stops after `remaining` bytes.
struct BoundedReader<R: Read> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let want = buffer.len().min(self.remaining as usize);
        let read = self.inner.read(&mut buffer[..want])?;
        self.remaining -= read as u64;
        Ok(read)
    }
}

/// Parse one transcript record.
///
/// Shapes differ by provider, so the parser accepts the common ones rather than
/// one schema: a `role`+`content` pair, a nested `message`, or a Codex
/// `payload` wrapper. An unrecognized record is skipped, not shown as garbage.
fn parse_entry(value: &serde_json::Value) -> Option<Entry> {
    let payload = value.get("payload").unwrap_or(value);
    let role_text = payload
        .get("role")
        .or_else(|| payload.get("type"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let role = match role_text {
        "user" | "human" => Role::User,
        "assistant" | "ai" | "model" => Role::Assistant,
        "system" => Role::System,
        "tool" | "tool_use" | "tool_result" => Role::Tool,
        _ => Role::Other,
    };
    let content = payload
        .get("content")
        .or_else(|| payload.get("text"))
        .or_else(|| payload.get("message"))
        .or_else(|| payload.get("summary"));
    let mut text = match content {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                serde_json::Value::String(text) => Some(text.as_str()),
                _ => part.get("text").and_then(serde_json::Value::as_str),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    text = text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    let elided = text.chars().count() > MAX_MESSAGE_CHARS;
    if elided {
        text = text.chars().take(MAX_MESSAGE_CHARS).collect();
    }
    let at_ms = value
        .get("timestamp")
        .or_else(|| payload.get("timestamp"))
        .or_else(|| value.get("at"))
        .and_then(|stamp| match stamp {
            serde_json::Value::Number(number) => number.as_i64(),
            serde_json::Value::String(text) => crate::limits::window::parse_instant_ms(text),
            _ => None,
        });
    Some(Entry {
        role,
        text,
        at_ms,
        elided,
    })
}

/// The key a record is deduplicated by.
///
/// A stable record id wins because a replay keeps it; otherwise the role and text
/// identify the message. Position is deliberately not part of the key.
fn dedup_key(value: &serde_json::Value, entry: &Entry) -> String {
    for field in ["uuid", "id", "messageId", "requestId"] {
        if let Some(id) = value.get(field).and_then(serde_json::Value::as_str)
            && !id.is_empty()
        {
            return format!("id:{id}");
        }
    }
    format!("text:{:?}:{}", entry.role, entry.text)
}
