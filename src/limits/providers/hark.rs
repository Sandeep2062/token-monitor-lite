//! Hark quota provider.
//!
//! Ports `fetchHarkLimits` (`providers/hark/limits.js`): one session cookie
//! against `https://hark.com/api/billing/summary`.
//!
//! Credential shape
//! ----------------
//! Hark's cookie is a better-auth session: `__Secure-hark.session_token` whose
//! value is two base64url halves joined by `.`, and WebKit percent-encodes the
//! signature half. The pasted value may be the bare token, the cookie pair, or a
//! whole `Cookie:` header. It is decoded for **validation and identity** while
//! the header keeps the accepted spelling — the reference draws exactly that
//! line, because the server rejects a re-encoded signature.
//!
//! The reference's other lane reads the Hark desktop app's own session store,
//! which is the app's credential file (spec §2.1.3), so only the pasted cookie
//! is a lane here.
//!
//! Windows
//! -------
//! The summary reports a plan and a `meters` object:
//!
//! * `harkTokens.daily*` → one `daily` window; `harkTokens.pool*` → one
//!   `billing` window labelled "Monthly".
//! * `perFeature[]` rows add a count window and a token window each, but only for
//!   the `day` and `month` periods — Hark's own client never treats any other
//!   period as an allowance — and never for the `instances` meter.
//! * An `autoTopup` that is enabled with money spent adds an uncapped `spend`
//!   window.
//!
//! An `unlimited` plan reports no token windows at all, which is a real answer
//! rather than an absent one. A summary that breaks its own shape is
//! `unavailable`, never a fabricated 0.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, percent_round3, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const SUMMARY_URL: &str = "https://hark.com/api/billing/summary";
const COOKIE_NAME: &str = "__Secure-hark.session_token";

const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

/// The summary's plan names, keyed by the stable plan id.
///
/// `plan.name` uses a superscript the shared label sanitizer drops, so the id is
/// the stable display name.
const PLAN_LABELS: [(&str, &str); 4] = [
    ("free", "Hark Pro"),
    ("pro", "Hark Pro 2"),
    ("scale", "Hark Pro 3"),
    ("pro4", "Hark Pro 4"),
];

const HARK_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "hark",
    url: SUMMARY_URL,
    credential: "providers/hark/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"plan":{"id":"pro","name":"Pro","unlimited":false},"meters":{"harkTokens":{"dailyUsed":100,"dailyLimit":1000,"dailyResetsAt":"2026-11-16T00:00:00Z","poolUsed":5000,"poolLimit":50000,"poolResetsAt":"2026-12-01T00:00:00Z"}}}"#,
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "not json",
    },
];

#[derive(Clone, Copy, Debug, Default)]
pub struct HarkProvider;

pub static HARK: HarkProvider = HarkProvider;

/// Accept one session token, keeping the spelling the server accepted.
///
/// The value is percent-decoded only to validate it: the cookie header must
/// carry the accepted spelling, because the signature half is what the server
/// checks. The control characters and `;` are refused so a pasted multi-cookie
/// header cannot smuggle a second pair.
fn accept_token(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || has_control(trimmed) || trimmed.contains(';') {
        return None;
    }
    let decoded = percent_decode(trimmed)?;
    let (left, right) = decoded.split_once('.')?;
    let plausible = (16..=128).contains(&left.len())
        && (16..=256).contains(&right.len())
        && left
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
        && right.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '/' | '-' | '_' | '=')
        });
    plausible.then(|| trimmed.to_owned())
}

fn has_control(value: &str) -> bool {
    value
        .chars()
        .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'))
}

/// Decode `%XX` escapes; anything malformed is refused.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Normalize a pasted value to a bare session token.
///
/// Accepts the bare token, a `__Secure-hark.session_token=…` cookie pair, or a
/// whole `Cookie:` header carrying that pair. Any other cookie in the paste is
/// not a Hark session, so it is refused rather than guessed at.
pub(crate) fn normalize_token(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || has_control(trimmed) {
        return None;
    }
    let without_header = strip_prefix_ignore_case(trimmed, "cookie")
        .and_then(|rest| rest.trim_start().strip_prefix(':').map(str::trim_start))
        .unwrap_or(trimmed);
    // A `name=value` pair, possibly one of several in a cookie header.
    if without_header.contains('=') && without_header.contains(';')
        || without_header.trim_start().starts_with(COOKIE_NAME)
    {
        for part in without_header.split(';') {
            let Some((name, value)) = part.split_once('=') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case(COOKIE_NAME) {
                return accept_token(value);
            }
        }
        return None;
    }
    if without_header.contains(';') {
        return None;
    }
    accept_token(without_header)
}

fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// The plan label: the stable id's name, else the reported name.
fn plan_label(plan: &Value) -> String {
    let id = plan["id"].as_str().unwrap_or("").trim();
    if let Some((_, label)) = PLAN_LABELS.iter().find(|(known, _)| *known == id) {
        return (*label).to_owned();
    }
    plan["name"].as_str().unwrap_or("").trim().to_owned()
}

/// `tokenWindow`: a metered window, or `None` when the ceiling is unusable.
fn token_window(
    kind: WindowKind,
    label: &str,
    used: &Value,
    limit: &Value,
    resets_at: &Value,
) -> Result<Option<Window>, ()> {
    let Some(ceiling) = number_or_null(limit) else {
        return Ok(None);
    };
    if ceiling <= 0.0 {
        return Ok(None);
    }
    let Some(spent) = number_or_null(used) else {
        // A ceiling with no consumption is a changed contract, not an empty one.
        return Err(());
    };
    if spent < 0.0 {
        return Err(());
    }
    let mut window = Window::new(kind);
    window.label = Some(label.to_owned());
    window.used = Some(spent);
    window.limit = Some(ceiling);
    window.remaining = Some((ceiling - spent).max(0.0));
    window.used_percent = Some(percent_round3((spent / ceiling) * 100.0));
    window.resets_at = resets_at.as_str().and_then(super::normalise_instant);
    Ok(Some(window))
}

/// A per-feature row's label.
fn feature_label(feature: &str, period: &str, suffix: Option<&str>) -> String {
    let name = if feature == "message" {
        "Messages".to_owned()
    } else {
        feature.trim().to_owned()
    };
    let when = match period {
        "day" => "Daily",
        "month" => "Monthly",
        _ => "",
    };
    [Some(when), Some(name.as_str()), suffix]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `windowsFromSummary`: the plan label and every window it reports.
pub(crate) fn windows_from_summary(body: &Value) -> Result<(String, Vec<Window>), ()> {
    let plan = body.get("plan").filter(|plan| plan.is_object()).ok_or(())?;
    let meters = body
        .get("meters")
        .filter(|meters| meters.is_object())
        .ok_or(())?;
    let mut windows = Vec::new();
    let unlimited = plan["unlimited"].as_bool() == Some(true);

    if !unlimited {
        let tokens = meters
            .get("harkTokens")
            .filter(|tokens| tokens.is_object())
            .ok_or(())?;
        if number_or_null(&tokens["dailyLimit"]).is_none()
            || number_or_null(&tokens["poolLimit"]).is_none()
        {
            return Err(());
        }
        if let Some(window) = token_window(
            WindowKind::Daily,
            "Daily",
            &tokens["dailyUsed"],
            &tokens["dailyLimit"],
            &tokens["dailyResetsAt"],
        )? {
            windows.push(window);
        }
        if let Some(window) = token_window(
            WindowKind::Billing,
            "Monthly",
            &tokens["poolUsed"],
            &tokens["poolLimit"],
            &tokens["poolResetsAt"],
        )? {
            windows.push(window);
        }
    }

    if !unlimited && let Some(features) = meters["perFeature"].as_array() {
        for row in features {
            if !row.is_object() {
                continue;
            }
            // Hark's own client never treats the instances meter as an allowance.
            if row["meter"].as_str() == Some("instances") {
                continue;
            }
            // Only a day or a month is an allowance.
            let period = match row["period"].as_str() {
                Some("day") => "day",
                Some("month") => "month",
                _ => continue,
            };
            let feature = row["feature"].as_str().unwrap_or("");
            let kind = if period == "day" {
                WindowKind::Daily
            } else {
                WindowKind::Billing
            };
            if let Some(window) = token_window(
                kind,
                &feature_label(feature, period, None),
                &row["countUsed"],
                &row["countLimit"],
                &row["resetsAt"],
            )? {
                windows.push(window);
            }
            if let Some(window) = token_window(
                kind,
                &feature_label(feature, period, Some("tokens")),
                &row["harkUsed"],
                &row["harkLimit"],
                &row["resetsAt"],
            )? {
                windows.push(window);
            }
        }
    }

    // An enabled top-up that has spent money is an uncapped spend window.
    let topup = &body["autoTopup"];
    if topup["enabled"].as_bool() == Some(true)
        && let Some(spent) =
            number_or_null(&topup["spentThisPeriodMinor"]).filter(|spent| *spent > 0.0)
    {
        let mut window = Window::new(WindowKind::Billing);
        window.metric = Some(WindowMetric::Spend);
        window.label = Some("Top-up".to_owned());
        window.used = Some((spent / 100.0 * 1000.0).round() / 1000.0);
        window.currency = Some("USD".to_owned());
        window.show_meter = false;
        windows.push(window);
    }

    Ok((plan_label(plan), windows))
}

/// One authenticated GET against the billing summary.
fn hark_row(ctx: &ProbeContext<'_>, token: &str) -> Attempt {
    // The decoded identity is what names the account; the encoded spelling is
    // what the header carries.
    let decoded = percent_decode(token).unwrap_or_else(|| token.to_owned());
    let mut row = LimitsProvider::new("hark", LimitStatus::Unavailable, LimitSource::Web);
    row.account_key = hash_key(&["hark", decoded.as_str()]);
    row.updated_at = Some(ctx.updated_at_iso());

    let request = HttpRequest::get("hark", SUMMARY_URL)
        .with_header("accept", "application/json")
        .with_header("cookie", format!("{COOKIE_NAME}={token}"))
        .with_header("user-agent", BROWSER_USER_AGENT);
    let response: ProbeResponse = match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !response.is_success() {
        row.status = status_for_http(response.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(body) = serde_json::from_str::<Value>(&response.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    match windows_from_summary(&body) {
        Ok((plan, windows)) => {
            row.plan_label = plan;
            row.windows = windows;
            row.status = LimitStatus::Ok;
        }
        // A summary that breaks its own shape is not a zero-usage account.
        Err(()) => row.status = LimitStatus::Unavailable,
    }
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for HarkProvider {
    fn id(&self) -> &'static str {
        "hark"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/hark/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        HARK_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let (plan, windows) = windows_from_summary(payload).ok()?;
        let mut row = LimitsProvider::new("hark", LimitStatus::Ok, LimitSource::Web);
        row.plan_label = plan;
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        let attempt = super::probe_with_credentials(ctx, self.id(), lane, &ids, |secrets| {
            let Some(raw) = secret_text(secrets.first().copied().flatten()) else {
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            let Some(token) = normalize_token(&raw) else {
                // A value that is not a Hark session is not a credential, so no
                // request is made that could only be refused.
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            hark_row(ctx, &token)
        });
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    /// A plausible better-auth token: two base64url halves.
    const TOKEN: &str = "AbCdEfGhIjKlMnOpQrStUv.0pQrStUvWxYzAbCdEfGhIjKlMnOpQrStUvWxYz";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/hark/cookie", TOKEN)], responses)
    }

    const SUMMARY: &str = r#"{"plan":{"id":"pro","name":"Pro","unlimited":false},"meters":{"harkTokens":{"dailyUsed":100,"dailyLimit":1000,"dailyResetsAt":"2026-11-16T00:00:00Z","poolUsed":5000,"poolLimit":50000,"poolResetsAt":"2026-12-01T00:00:00Z"}}}"#;

    #[test]
    fn the_token_normalizer_accepts_the_bare_pair_and_header_forms() {
        assert_eq!(normalize_token(TOKEN).as_deref(), Some(TOKEN));
        assert_eq!(
            normalize_token(&format!("{COOKIE_NAME}={TOKEN}")).as_deref(),
            Some(TOKEN)
        );
        assert_eq!(
            normalize_token(&format!("Cookie: other=1; {COOKIE_NAME}={TOKEN}")).as_deref(),
            Some(TOKEN)
        );
    }

    #[test]
    fn a_foreign_cookie_pair_is_refused() {
        assert!(normalize_token("session=abc; other=def").is_none());
        assert!(normalize_token("just-a-string").is_none());
        assert!(normalize_token("a.b").is_none());
        assert!(normalize_token("").is_none());
        assert!(normalize_token("bad\nvalue").is_none());
    }

    #[test]
    fn a_percent_encoded_signature_is_validated_and_kept_as_written() {
        // WebKit encodes `/` and `+` in the signature half.
        let encoded = "AbCdEfGhIjKlMnOpQrStUv.0pQrStUv%2BWxYzAbCdEfGhIjKlMnOpQrStUv%2FxYz";
        let accepted = normalize_token(encoded).expect("accepted");
        // The header keeps the accepted spelling, not the decoded one.
        assert_eq!(accepted, encoded);
    }

    #[test]
    fn the_daily_and_monthly_windows_are_mapped() {
        let (plan, windows) =
            windows_from_summary(&serde_json::from_str(SUMMARY).expect("json")).expect("summary");
        assert_eq!(plan, "Hark Pro 2");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Daily);
        assert_eq!(windows[0].label.as_deref(), Some("Daily"));
        assert_eq!(windows[0].used_percent, Some(10.0));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-11-16T00:00:00Z")
        );
        assert_eq!(windows[1].kind, WindowKind::Billing);
        assert_eq!(windows[1].label.as_deref(), Some("Monthly"));
        assert_eq!(windows[1].used_percent, Some(10.0));
    }

    #[test]
    fn an_unlimited_plan_reports_no_token_windows() {
        let (plan, windows) = windows_from_summary(
            &serde_json::from_str(
                r#"{"plan":{"id":"scale","unlimited":true},"meters":{"harkTokens":{"dailyLimit":null,"poolLimit":null}}}"#,
            )
            .expect("json"),
        )
        .expect("summary");
        assert_eq!(plan, "Hark Pro 3");
        assert!(windows.is_empty());
    }

    #[test]
    fn a_changed_token_contract_is_not_an_empty_account() {
        // A ceiling with no consumption is a shape break.
        let broken = serde_json::from_str(
            r#"{"plan":{"unlimited":false},"meters":{"harkTokens":{"dailyLimit":100,"poolLimit":10}}}"#,
        )
        .expect("json");
        assert!(windows_from_summary(&broken).is_err());
        // A missing meters block is too.
        assert!(
            windows_from_summary(&serde_json::from_str(r#"{"plan":{}}"#).expect("json")).is_err()
        );
    }

    #[test]
    fn a_per_feature_row_adds_a_count_and_a_token_window() {
        let body: Value = serde_json::from_str(
            r#"{"plan":{"id":"pro","unlimited":false},"meters":{"harkTokens":{"dailyUsed":0,"dailyLimit":10,"poolUsed":0,"poolLimit":10},"perFeature":[{"feature":"message","period":"day","countUsed":5,"countLimit":20,"harkUsed":50,"harkLimit":100,"resetsAt":"2026-11-16T00:00:00Z"}]}}"#,
        )
        .expect("json");
        let (_, windows) = windows_from_summary(&body).expect("summary");
        let messages = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Daily Messages"))
            .expect("count window");
        assert_eq!(messages.used_percent, Some(25.0));
        let tokens = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Daily Messages tokens"))
            .expect("token window");
        assert_eq!(tokens.used_percent, Some(50.0));
    }

    #[test]
    fn the_instances_meter_is_never_an_allowance() {
        let body: Value = serde_json::from_str(
            r#"{"plan":{"unlimited":false},"meters":{"harkTokens":{"dailyUsed":0,"dailyLimit":10,"poolUsed":0,"poolLimit":10},"perFeature":[{"meter":"instances","feature":"message","period":"day","countUsed":5,"countLimit":20}]}}"#,
        )
        .expect("json");
        let (_, windows) = windows_from_summary(&body).expect("summary");
        assert_eq!(windows.len(), 2);
    }

    #[test]
    fn an_unsupported_feature_period_is_skipped() {
        let body: Value = serde_json::from_str(
            r#"{"plan":{"unlimited":false},"meters":{"harkTokens":{"dailyUsed":0,"dailyLimit":10,"poolUsed":0,"poolLimit":10},"perFeature":[{"feature":"message","period":"year","countUsed":5,"countLimit":20}]}}"#,
        )
        .expect("json");
        let (_, windows) = windows_from_summary(&body).expect("summary");
        assert_eq!(windows.len(), 2);
    }

    #[test]
    fn an_enabled_topup_becomes_an_uncapped_spend_window() {
        let body: Value = serde_json::from_str(
            r#"{"plan":{"unlimited":false},"meters":{"harkTokens":{"dailyUsed":0,"dailyLimit":1,"poolUsed":0,"poolLimit":1}},"autoTopup":{"enabled":true,"spentThisPeriodMinor":250}}"#,
        )
        .expect("json");
        let (_, windows) = windows_from_summary(&body).expect("summary");
        let topup = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Top-up"))
            .expect("topup");
        assert_eq!(topup.metric, Some(WindowMetric::Spend));
        assert_eq!(topup.used, Some(2.5));
        assert!(!topup.show_meter);
    }

    #[test]
    fn a_disabled_or_unspent_topup_is_not_a_window() {
        for topup in [
            r#"{"enabled":false,"spentThisPeriodMinor":250}"#,
            r#"{"enabled":true,"spentThisPeriodMinor":0}"#,
        ] {
            let body: Value = serde_json::from_str(&format!(
                r#"{{"plan":{{"unlimited":false}},"meters":{{"harkTokens":{{"dailyUsed":0,"dailyLimit":1,"poolUsed":0,"poolLimit":1}}}},"autoTopup":{topup}}}"#
            ))
            .expect("json");
            let (_, windows) = windows_from_summary(&body).expect("summary");
            assert_eq!(windows.len(), 2, "{topup}");
        }
    }

    #[test]
    fn a_probe_maps_the_summary() {
        let context = harness(vec![(200, SUMMARY.to_owned())]);
        let attempts = HARK.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.plan_label, "Hark Pro 2");
        assert_eq!(row.windows.len(), 2);
        assert_eq!(row.account_key, hash_key(&["hark", TOKEN]));
    }

    #[test]
    fn a_rejected_cookie_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = HARK.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, SUMMARY.to_owned())]);
        let attempts = HARK.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn an_unrecognised_paste_makes_no_request() {
        let context = Harness::new(
            &[("providers/hark/cookie", "not-a-session")],
            vec![(200, SUMMARY.to_owned())],
        );
        let attempts = HARK.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![(200, SUMMARY.to_owned())]);
        let attempts = HARK.probe_accounts(&context.context());
        let rendered = serde_json::to_string(&attempts[0].provider).expect("json");
        assert!(!rendered.contains(TOKEN));
        assert!(!format!("{:?}", attempts[0]).contains(TOKEN));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(HARK.endpoint().provider, "hark");
        assert_eq!(
            HARK.credential_lane().credential_id("hark"),
            HARK.endpoint().credential_id()
        );
        assert_eq!(HARK.endpoint().url, "https://hark.com/api/billing/summary");
    }
}
