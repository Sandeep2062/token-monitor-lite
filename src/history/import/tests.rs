//! Tests for legacy daily archive import.

use super::*;

fn import_str(json: &str) -> Result<Archive> {
    import(json.as_bytes())
}

const MINIMAL: &str = r#"{
  "version": 1,
  "days": {
    "2026-11-01": {
      "date": "2026-11-01",
      "observations": {
        "[\"claude\",\"opus\"]": {
          "client": "claude",
          "modelId": "opus",
          "tokens": 1000,
          "outputTokens": 400,
          "cacheReadTokens": 200,
          "messages": 4,
          "cost": 0.5
        }
      }
    }
  }
}"#;

#[test]
fn a_valid_document_imports_its_days() {
    let archive = import_str(MINIMAL).expect("import");
    assert_eq!(archive.records.len(), 1);
    let record = &archive.records[0];
    assert_eq!(record.day, "2026-11-01");
    assert_eq!(record.client, "claude");
    assert_eq!(record.model, "opus");
    assert_eq!(record.state, DayState::Observed);
    assert_eq!(record.provenance, Provenance::Imported);
}

#[test]
fn the_component_breakdown_fits_inside_the_total() {
    let archive = import_str(MINIMAL).expect("import");
    let record = &archive.records[0];
    // 1000 total, 400 output, 200 cache-read, so 400 unclassified input.
    assert_eq!(record.tokens.output, 400);
    assert_eq!(record.tokens.cache_read, 200);
    assert_eq!(record.tokens.input, 400);
    assert_eq!(record.total(), 1000);
}

#[test]
fn components_larger_than_the_total_are_zeroed_not_trusted() {
    let json = r#"{"version":1,"days":{"2026-11-01":{"observations":[{
      "client":"claude","modelId":"opus","tokens":100,
      "outputTokens":900,"cacheReadTokens":900,"messages":1
    }]}}}"#;
    let archive = import_str(json).expect("import");
    let record = &archive.records[0];
    assert_eq!(
        record.tokens.output, 0,
        "an impossible breakdown is discarded"
    );
    assert_eq!(record.tokens.cache_read, 0);
    assert_eq!(record.total(), 100, "the total stays exact");
}

#[test]
fn a_document_without_a_version_is_the_original_format() {
    let json = r#"{"days":{"2026-11-01":{"observations":[{
      "client":"claude","modelId":"opus","tokens":10,"messages":1
    }]}}}"#;
    let archive = import_str(json).expect("import");
    assert_eq!(archive.records.len(), 1);
}

#[test]
fn an_unknown_version_is_refused() {
    let json = r#"{"version":99,"days":{}}"#;
    assert!(matches!(import_str(json), Err(ImportError::Version(99))));
}

#[test]
fn a_non_integer_version_is_refused() {
    assert!(matches!(
        import_str(r#"{"version":"one","days":{}}"#),
        Err(ImportError::Schema("version"))
    ));
}

#[test]
fn a_non_object_root_is_refused() {
    assert!(matches!(import_str("[]"), Err(ImportError::NotJson)));
    assert!(matches!(import_str("not json"), Err(ImportError::NotJson)));
}

#[test]
fn a_wrongly_typed_section_is_refused() {
    for key in ["days", "liveDays", "calendars", "selectedCalendars"] {
        let json = format!(r#"{{"version":1,"{key}":[]}}"#);
        assert!(
            matches!(import_str(&json), Err(ImportError::Schema(_))),
            "{key} as an array must be refused"
        );
    }
}

#[test]
fn an_active_calendar_naming_a_missing_calendar_is_refused() {
    let json = r#"{"version":1,"activeCalendar":"UTC","calendars":{},"days":{}}"#;
    assert!(matches!(
        import_str(json),
        Err(ImportError::Inconsistent("activeCalendar"))
    ));
}

#[test]
fn a_selected_calendar_with_a_bad_day_key_is_refused() {
    let json = r#"{"version":1,"calendars":{"UTC":{"since":"2026-11-01","days":{}}},
      "selectedCalendars":{"not-a-day":"UTC"},"days":{}}"#;
    assert!(matches!(import_str(json), Err(ImportError::DayKey)));
}

#[test]
fn a_selected_calendar_naming_an_absent_calendar_is_refused() {
    let json = r#"{"version":1,"calendars":{"UTC":{"since":"2026-11-01","days":{}}},
      "selectedCalendars":{"2026-11-01":"Asia/Tokyo"},"days":{}}"#;
    assert!(matches!(
        import_str(json),
        Err(ImportError::Inconsistent("selectedCalendars"))
    ));
}

#[test]
fn a_nested_calendar_scope_is_refused() {
    let json = r#"{"version":1,"calendars":{"UTC":{"since":"2026-11-01","days":{},"calendars":{}}},"days":{}}"#;
    assert!(matches!(
        import_str(json),
        Err(ImportError::Schema("calendars"))
    ));
}

#[test]
fn an_invalid_calendar_timezone_is_refused() {
    let json =
        r#"{"version":1,"calendars":{"Not/AZone":{"since":"2026-11-01","days":{}}},"days":{}}"#;
    assert!(matches!(import_str(json), Err(ImportError::Timezone)));
}

#[test]
fn a_calendar_scope_without_since_is_refused() {
    let json = r#"{"version":1,"calendars":{"UTC":{"days":{}}},"days":{}}"#;
    assert!(matches!(
        import_str(json),
        Err(ImportError::Schema("calendars"))
    ));
}

#[test]
fn a_valid_calendar_document_imports_its_top_level_days_only() {
    let json = r#"{"version":1,
      "calendars":{"UTC":{"since":"2026-11-01","days":{
        "2026-11-01":{"observations":[{"client":"claude","modelId":"opus","tokens":900,"messages":1}]}
      }}},
      "days":{"2026-11-01":{"observations":[{"client":"claude","modelId":"opus","tokens":100,"messages":1}]}}
    }"#;
    let archive = import_str(json).expect("import");
    assert_eq!(archive.calendars, ["UTC"]);
    // The calendar scope duplicates the same day for a zone; importing both would
    // double-count, so only the legacy top-level section is adopted.
    assert_eq!(archive.records.len(), 1);
    assert_eq!(archive.records[0].tokens.input, 100);
}

#[test]
fn an_all_zero_observation_is_skipped() {
    let json = r#"{"version":1,"days":{"2026-11-01":{"observations":[
      {"client":"claude","modelId":"opus","tokens":0,"messages":0,"cost":0}
    ]}}}"#;
    let archive = import_str(json).expect("import");
    assert!(
        archive.records.is_empty(),
        "a bookkeeping-only row is not usage"
    );
}

#[test]
fn a_day_with_no_observations_produces_no_record() {
    let json = r#"{"version":1,"days":{"2026-11-01":{"observations":[]}}}"#;
    let archive = import_str(json).expect("import");
    assert!(
        archive.records.is_empty(),
        "an absent day must stay unknown, not become zero"
    );
}

#[test]
fn observations_as_an_array_are_read() {
    let json = r#"{"version":1,"days":{"2026-11-01":{"observations":[
      {"client":"claude","modelId":"opus","tokens":5,"messages":1},
      {"client":"codex","modelId":"gpt-5","tokens":7,"messages":1}
    ]}}}"#;
    let archive = import_str(json).expect("import");
    assert_eq!(archive.records.len(), 2);
}

#[test]
fn a_bad_day_key_is_refused() {
    let json = r#"{"version":1,"days":{"11-01-2026":{"observations":[{"client":"claude","modelId":"opus","tokens":1}]}}}"#;
    assert!(matches!(import_str(json), Err(ImportError::DayKey)));
}

#[test]
fn live_days_are_imported_too() {
    let json = r#"{"version":1,
      "days":{"2026-11-01":{"observations":[{"client":"claude","modelId":"opus","tokens":1,"messages":1}]}},
      "liveDays":{"2026-11-02":{"observations":[{"client":"claude","modelId":"opus","tokens":2,"messages":1}]}}
    }"#;
    let archive = import_str(json).expect("import");
    assert_eq!(archive.records.len(), 2);
    assert_eq!(archive.live_days, 1);
}

#[test]
fn an_imported_record_has_no_speed_reading() {
    let archive = import_str(MINIMAL).expect("import");
    assert_eq!(
        archive.records[0].timed,
        TimedCounts::ZERO,
        "the legacy archive has no timed counters, so a speed is unknown"
    );
    assert!(!archive.records[0].timed.has_reading());
}

#[test]
fn a_reasoning_count_cannot_exceed_the_total() {
    let json = r#"{"version":1,"days":{"2026-11-01":{"observations":[{
      "client":"claude","modelId":"opus","tokens":10,"reasoningTokens":999,"messages":1
    }]}}}"#;
    let archive = import_str(json).expect("import");
    let record = &archive.records[0];
    assert!(record.tokens.reasoning <= 10);
    assert_eq!(record.total(), 10);
}
