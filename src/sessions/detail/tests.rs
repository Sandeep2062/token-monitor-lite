//! Tests for the bounded transcript reader.

use super::*;
use std::io::Write;
use std::path::PathBuf;

fn scratch(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "tm-detail-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&directory).expect("directory");
    directory.join("transcript.jsonl")
}

fn write(path: &PathBuf, bytes: &[u8]) {
    let mut file = std::fs::File::create(path).expect("create");
    file.write_all(bytes).expect("write");
}

#[test]
fn a_plain_transcript_reads_roles_and_timestamps() {
    let path = scratch("plain");
    write(
        &path,
        br#"{"role":"user","content":"hello","timestamp":1765000000000}
{"role":"assistant","content":[{"type":"text","text":"hi there"}],"timestamp":1765000001000}
{"role":"system","content":"ignored later"}
"#,
    );
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.entries.len(), 3);
    assert_eq!(transcript.entries[0].role, Role::User);
    assert_eq!(transcript.entries[0].text, "hello");
    assert_eq!(transcript.entries[0].at_ms, Some(1765000000000));
    assert_eq!(transcript.entries[1].text, "hi there");
    assert_eq!(transcript.encoding, Encoding::Plain);
    assert!(!transcript.truncated);
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_codex_payload_wrapper_is_read() {
    let path = scratch("payload");
    write(
        &path,
        br#"{"timestamp":"2026-01-01T00:00:00Z","payload":{"role":"user","content":"wrapped"}}
"#,
    );
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.entries[0].text, "wrapped");
    assert_eq!(transcript.entries[0].at_ms, Some(1767225600000));
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_replayed_record_is_shown_once() {
    let path = scratch("replay");
    write(
        &path,
        br#"{"uuid":"u1","role":"user","content":"first"}
{"uuid":"u2","role":"assistant","content":"reply"}
{"uuid":"u1","role":"user","content":"first"}
"#,
    );
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.entries.len(), 2);
    assert_eq!(transcript.deduplicated, 1);
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn identical_text_without_ids_is_also_deduplicated() {
    let path = scratch("content");
    write(
        &path,
        br#"{"role":"user","content":"same"}
{"role":"user","content":"same"}
"#,
    );
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.entries.len(), 1);
    assert_eq!(transcript.deduplicated, 1);
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_read_stops_at_the_byte_bound_and_says_so() {
    let path = scratch("bound");
    let mut body = Vec::new();
    for index in 0..200 {
        body.extend_from_slice(
            format!("{{\"role\":\"user\",\"content\":\"message {index}\"}}\n").as_bytes(),
        );
    }
    write(&path, &body);
    let transcript = read_transcript(&path, 200).expect("read");
    assert!(transcript.truncated, "a bounded read reports its cut");
    assert!(!transcript.entries.is_empty());
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_record_over_the_cap_ends_the_read_instead_of_reordering_it() {
    let path = scratch("record-cap");
    let mut body = Vec::new();
    body.extend_from_slice(b"{\"role\":\"user\",\"content\":\"before\"}\n");
    // A record larger than MAX_RECORD_BYTES.
    body.extend_from_slice(b"{\"role\":\"user\",\"content\":\"");
    body.resize(body.len() + MAX_RECORD_BYTES + 1024, b'x');
    body.extend_from_slice(b"\"}\n");
    write(&path, &body);
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.entries.len(), 1, "the sane prefix is kept");
    assert!(transcript.truncated, "the oversized record stopped the read");
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_long_message_is_elided_rather_than_unbounded() {
    let path = scratch("elide");
    let long = "a".repeat(MAX_MESSAGE_CHARS + 500);
    write(
        &path,
        format!("{{\"role\":\"assistant\",\"content\":\"{long}\"}}\n").as_bytes(),
    );
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.entries[0].text.chars().count(), MAX_MESSAGE_CHARS);
    assert!(transcript.entries[0].elided);
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_directory_is_not_a_transcript() {
    let path = scratch("dir");
    std::fs::create_dir_all(&path).expect("dir");
    let error = read_transcript(&path, MAX_READ_BYTES).expect_err("a directory is not a transcript");
    assert!(matches!(error, DetailError::NotAFile));
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_missing_file_is_an_io_error_not_a_panic() {
    let path = scratch("missing");
    let error = read_transcript(&path, MAX_READ_BYTES).expect_err("missing");
    assert!(matches!(error, DetailError::Io(std::io::ErrorKind::NotFound)));
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn malformed_lines_are_skipped_without_losing_the_rest() {
    let path = scratch("malformed");
    write(
        &path,
        br#"not json
{"role":"user","content":"kept"}
{"role":}
{"role":"assistant","content":"also kept"}
"#,
    );
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.entries.len(), 2);
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn a_gzip_transcript_is_refused_by_name() {
    // No supported provider writes gzip; refusing is honest where decoding an
    // unused format would be untested.
    let path = scratch("gzip");
    write(&path, &[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0]);
    let error = read_transcript(&path, MAX_READ_BYTES).expect_err("gzip");
    assert!(matches!(
        error,
        DetailError::UnsupportedCompression("gzip")
    ));
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn encoding_is_detected_by_magic_not_extension() {
    assert_eq!(detect_encoding(&[0x1f, 0x8b, 0x08]).expect("gzip"), Encoding::Gzip);
    assert_eq!(
        detect_encoding(&[0x28, 0xB5, 0x2F, 0xFD]).expect("zstd"),
        Encoding::Zstd
    );
    assert_eq!(detect_encoding(b"{").expect("plain"), Encoding::Plain);
}

#[test]
fn a_zstd_transcript_round_trips() {
    // Built with the same encoder family the source reader uses, so the test does
    // not depend on an external tool being installed.
    let path = scratch("zstd");
    let body = b"{\"role\":\"user\",\"content\":\"compressed hello\"}\n";
    let mut encoder = ruzstd::encoding::FrameCompressor::new(Vec::new());
    encoder.set_checksum(false);
    encoder.compress(body).expect("first chunk");
    encoder.finish().expect("finish");
    let compressed = encoder.into_inner().expect("encoder");
    write(&path, &compressed);
    let transcript = read_transcript(&path, MAX_READ_BYTES).expect("read");
    assert_eq!(transcript.encoding, Encoding::Zstd);
    assert_eq!(transcript.entries.len(), 1);
    assert_eq!(transcript.entries[0].text, "compressed hello");
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}
