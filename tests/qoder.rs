//! International Qoder (`qoder`) transcript cases.
//!
//! The client was added in Token Monitor 0.95.0 next to `qodercn`. The two lanes
//! differ in one way that matters arithmetically: Qoder CN's `input_tokens`
//! *includes* the cached subset, while international transcripts report input and
//! cache as separate buckets. The tests below pin that difference so a future edit
//! cannot collapse the two readers into one subtraction.
//!
//! Every record here is synthetic: `docs/providers/qodercn.md` states the lane
//! shapes and `tests/shared/qoderIntegration.test.js` pins the totals, but the
//! reference ships no captured international transcript.

use serde_json::json;
use token_monitor_lite::accounting::TokenCounts;
use token_monitor_lite::parsers::qoder::{
    CLIENT, DEFAULT_MODEL, QoderReader, counters, parse_transcript_line, transcript_model,
};

fn line(value: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&value).unwrap()
}

fn assistant(usage: serde_json::Value, model: &str) -> serde_json::Value {
    json!({
        "type": "assistant",
        "sessionId": "sess_intl",
        "cwd": "/home/user/work/project",
        "timestamp": "2026-11-09T10:01:00Z",
        "message": { "id": "msg_1", "model": model, "usage": usage }
    })
}

#[test]
fn input_and_cache_are_separate_buckets_not_a_cached_inclusive_prompt() {
    // This is the whole reason `qoder` is not `qodercn`. If the CN subtraction
    // were applied here, input would become 20 and the row would lose 40 tokens.
    let usage = json!({
        "input_tokens": 60,
        "cache_read_input_tokens": 40,
        "output_tokens": 20
    });
    let (input, cache_read, output, reasoning) = counters(&usage).unwrap();
    assert_eq!((input, cache_read, output, reasoning), (60, 40, 20, 0));
    assert_eq!(input + cache_read, 100);
}

#[test]
fn a_transcript_line_becomes_one_row() {
    let mut reader = QoderReader::new("proj_1");
    let record = line(assistant(
        json!({"input_tokens": 60, "cache_read_input_tokens": 40, "output_tokens": 20}),
        "qoder-custom-default/gemini-2.5-pro",
    ));
    reader.ingest(&record).unwrap();

    let rows = reader.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key.client, CLIENT);
    assert_eq!(
        rows[0].tokens,
        TokenCounts {
            input: 60,
            output: 20,
            cache_read: 40,
            cache_write: 0,
            reasoning: 0,
        }
    );
    // The client-qualified prefix is stripped, the model itself is kept.
    assert_eq!(rows[0].model, "gemini-2.5-pro");
    assert_eq!(rows[0].workspace_label.as_deref(), Some("project"));
}

#[test]
fn reasoning_is_recorded_and_counted_in_the_total() {
    // 0.95.0 documents that reported reasoning contributes to generated output
    // and to the total. Lite keeps the buckets separate and sums them, which is
    // the same total without folding reasoning into `output` twice.
    let usage = json!({
        "input_tokens": 60,
        "cache_read_input_tokens": 40,
        "output_tokens": 20,
        "reasoning_tokens": 10
    });
    let (input, cache_read, output, reasoning) = counters(&usage).unwrap();
    assert_eq!((input, cache_read, output, reasoning), (60, 40, 20, 10));
    assert_eq!(input + cache_read + output + reasoning, 130);
}

#[test]
fn gemini_style_counts_are_split_once() {
    // The same shared parser emits camelCase Gemini counts. `promptTokenCount`
    // includes the cached part, so it is split rather than added.
    let usage = json!({
        "promptTokenCount": 100,
        "cachedContentTokenCount": 30,
        "candidatesTokenCount": 25,
        "thoughtsTokenCount": 5
    });
    let (input, cache_read, output, reasoning) = counters(&usage).unwrap();
    assert_eq!((input, cache_read, output, reasoning), (70, 30, 25, 5));
    assert_eq!(input + cache_read, 100);
}

#[test]
fn a_non_assistant_line_carries_no_usage() {
    let mut reader = QoderReader::new("proj_1");
    let record =
        line(json!({"type": "user", "sessionId": "s", "message": {"usage": {"input_tokens": 5}}}));
    reader.ingest(&record).unwrap();
    assert!(reader.snapshot().is_empty());
    assert!(!reader.has_supported_usage());
}

#[test]
fn an_assistant_line_without_usage_is_skipped() {
    let mut reader = QoderReader::new("proj_1");
    let record = line(json!({"type": "assistant", "message": {"id": "m"}}));
    reader.ingest(&record).unwrap();
    assert!(reader.snapshot().is_empty());
}

#[test]
fn an_all_zero_row_is_uncountable_not_measured_zero() {
    // Plan-billed first-party rows carry credits and a context ratio but no
    // tokens; the reference states such rows are uncountable.
    let mut reader = QoderReader::new("proj_1");
    let record = line(assistant(
        json!({"input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 0}),
        "qmodel",
    ));
    reader.ingest(&record).unwrap();
    assert!(reader.snapshot().is_empty());
}

#[test]
fn an_output_only_row_is_kept() {
    let mut reader = QoderReader::new("proj_1");
    let record = line(assistant(
        json!({"input_tokens": 0, "output_tokens": 25}),
        "qmodel",
    ));
    reader.ingest(&record).unwrap();
    assert_eq!(reader.snapshot().len(), 1);
}

#[test]
fn a_replayed_line_collapses() {
    let mut reader = QoderReader::new("proj_1");
    let record = line(assistant(
        json!({"input_tokens": 10, "output_tokens": 5}),
        "qmodel",
    ));
    reader.ingest(&record).unwrap();
    reader.ingest(&record).unwrap();
    assert_eq!(reader.snapshot().len(), 1);
}

#[test]
fn a_missing_model_falls_back_to_the_documented_default() {
    let mut reader = QoderReader::new("proj_1");
    let mut value = assistant(json!({"input_tokens": 10, "output_tokens": 5}), "x");
    value["message"].as_object_mut().unwrap().remove("model");
    reader.ingest(&line(value)).unwrap();
    assert_eq!(reader.snapshot()[0].model, DEFAULT_MODEL);
}

#[test]
fn a_routing_tier_carries_no_provider_hint() {
    // A tier names a tier, not a model; a provider hint would let catalog pricing
    // resolve it to some other vendor's model.
    for tier in ["auto", "ultimate", "performance", "efficient", "lite"] {
        let mut reader = QoderReader::new("proj_1");
        let record = line(assistant(
            json!({"input_tokens": 10, "output_tokens": 5}),
            tier,
        ));
        reader.ingest(&record).unwrap();
        assert_eq!(
            reader.snapshot()[0].billing_provider_hint,
            None,
            "tier {tier}"
        );
    }
}

#[test]
fn a_real_model_carries_the_client_as_its_provider_hint() {
    let mut reader = QoderReader::new("proj_1");
    let record = line(assistant(
        json!({"input_tokens": 10, "output_tokens": 5}),
        "qmodel",
    ));
    reader.ingest(&record).unwrap();
    assert_eq!(
        reader.snapshot()[0].billing_provider_hint.as_deref(),
        Some(CLIENT)
    );
}

#[test]
fn a_dynamic_slot_is_not_mapped_to_a_model() {
    // 0.95.0 states dynamic slots keep their recorded name rather than guessing
    // the model behind a slot that changes per release.
    for slot in ["dfmodel", "gfmodel", "qfmodel"] {
        assert_eq!(transcript_model(slot), slot);
    }
    assert_eq!(
        transcript_model("qoder-custom-x/claude-sonnet-4"),
        "claude-sonnet-4"
    );
    assert_eq!(transcript_model("  "), "");
}

#[test]
fn a_line_without_a_timestamp_uses_the_fallback() {
    let mut reader = QoderReader::new("proj_1").with_fallback_timestamp(Some(1_700_000_000_000));
    let mut value = assistant(json!({"input_tokens": 10, "output_tokens": 5}), "qmodel");
    value.as_object_mut().unwrap().remove("timestamp");
    reader.ingest(&line(value)).unwrap();
    assert_eq!(reader.snapshot()[0].timestamp_ms, 1_700_000_000_000);
}

#[test]
fn a_relative_workspace_stays_a_label_and_a_path_is_reduced_to_one() {
    let mut reader = QoderReader::new("proj_1");
    let mut value = assistant(json!({"input_tokens": 10, "output_tokens": 5}), "qmodel");
    value["cwd"] = json!("bare-project");
    reader.ingest(&line(value)).unwrap();
    let row = &reader.snapshot()[0];
    assert_eq!(row.workspace_label.as_deref(), Some("bare-project"));
    // An absolute path must never reach an identity column.
    assert_eq!(row.workspace_key, None);
}

#[test]
fn an_invalid_record_is_rejected_rather_than_silently_skipped() {
    assert!(parse_transcript_line(b"not json").is_err());
    assert!(parse_transcript_line(b"[]").is_err());
}
