//! GitHub Copilot quota provider.
//!
//! Ports `fetchCopilotLimits` and `mapCopilotUsageToProvider`
//! (`providers/copilot/{account,limits}.js`): the Copilot internal usage API at
//! `https://api.github.com/copilot_internal/user`, read with the GitHub OAuth
//! token a device flow produces.
//!
//! Credential shape
//! ----------------
//! The token arrives one way only — `providers/copilot/apiToken` in the keyring
//! (spec §2.1.3: no credential file reading, and the reference's profile map is
//! a settings record, not a credential). The enterprise host is a separate
//! non-secret setting, `providers/copilot/enterpriseHost`, so a GitHub
//! Enterprise install can be probed without a second credential.
//!
//! Identity
//! --------
//! `GET /user` names the account. It is best effort: when it fails, the row
//! keeps the token-hash identity so the failure lands on the row the successful
//! probes used rather than on a fresh anonymous one. A `github.com` identity
//! keeps the plain `hash_key(["copilot", seed])` shape the reference preserves
//! for existing subscriptions and history; any other GitHub installation gets
//! its own namespace so a fork cannot collide with the main host.
//!
//! Windows
//! -------
//! `premium_interactions` and `chat` snapshots become `billing` windows labelled
//! "Premium" and "Chat"; when a snapshot is missing, the older
//! `monthly_quotas`/`limited_user_quotas` pair is combined into one. A
//! placeholder snapshot — all-zero counts with no percentage — is not a quota
//! and is dropped, so an untouched account reads `unavailable` rather than 0%.
//! `unlimited` is a real answer and reads 100% remaining.
//!
//! Platform note
//! --------------
//! The device/browser authorization that *issues* this token is the desktop
//! app's own flow (`deviceFlow.js`) and is deliberately not ported: it needs an
//! interactive browser and a polling loop, neither of which belongs in a quota
//! probe. What this lane proves is the read half, per platform, and nothing
//! here claims the sign-in half is verified.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta,
    credential_error_status, hash_key, number_or_null, secret_text, status_for_http,
    transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::Window;

const DEFAULT_HOST: &str = "github.com";
const USAGE_PATH: &str = "/copilot_internal/user";
const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.26.7";

const COPILOT_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "copilot",
    url: "https://api.github.com/copilot_internal/user",
    credential: "providers/copilot/apiToken",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"copilot_plan":"individual","quota_reset_date":"2026-12-01","quota_snapshots":{"premium_interactions":{"entitlement":300,"remaining":250,"percent_remaining":83,"quota_id":"premium"},"chat":{"entitlement":1000,"remaining":1000,"percent_remaining":100,"quota_id":"chat"}}}"#,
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
pub struct CopilotProvider;

pub static COPILOT: CopilotProvider = CopilotProvider;

/// One quota snapshot, once its counters are decoded.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Snapshot {
    entitlement: f64,
    remaining: f64,
    percent_remaining: f64,
    has_percent_remaining: bool,
    unlimited: bool,
    entitlement_was_decoded: bool,
    remaining_was_decoded: bool,
}

impl Snapshot {
    /// Whether this snapshot carries no reading at all.
    ///
    /// An unlimited snapshot is never a placeholder. Otherwise all-zero counts
    /// with no reported percentage is the untouched shape, not a real 0%.
    fn is_placeholder(&self) -> bool {
        if self.unlimited {
            return false;
        }
        if self.entitlement == 0.0
            && self.remaining == 0.0
            && self.percent_remaining == 0.0
            && !self.has_percent_remaining
        {
            return true;
        }
        self.entitlement_was_decoded
            && self.remaining_was_decoded
            && self.entitlement == 0.0
            && self.remaining == 0.0
    }

    /// Whether the snapshot is something a meter can be drawn from.
    fn is_usable(&self) -> bool {
        !self.is_placeholder() && self.has_percent_remaining
    }
}

/// Decode one snapshot, or `None` when the value is not an object.
///
/// `unlimited` reads 100%; otherwise a reported percentage wins over a derived
/// one, and a pair with a positive entitlement derives it.
fn parse_snapshot(raw: &Value) -> Option<Snapshot> {
    if !raw.is_object() {
        return None;
    }
    let decoded_entitlement = number_or_null(&raw["entitlement"]);
    let decoded_remaining = number_or_null(&raw["remaining"]);
    let entitlement = decoded_entitlement.unwrap_or(0.0);
    let remaining = decoded_remaining.unwrap_or(0.0);
    let unlimited = raw["unlimited"].as_bool() == Some(true);
    let decoded_percent = number_or_null(&raw["percent_remaining"])
        .or_else(|| number_or_null(&raw["percentRemaining"]));
    let (percent_remaining, has_percent_remaining) = if unlimited {
        (100.0, true)
    } else if let Some(percent) = decoded_percent {
        (percent, true)
    } else if let (Some(entitlement), Some(remaining)) = (decoded_entitlement, decoded_remaining)
        && entitlement > 0.0
    {
        ((remaining / entitlement) * 100.0, true)
    } else {
        (0.0, false)
    };
    Some(Snapshot {
        entitlement,
        remaining,
        percent_remaining,
        has_percent_remaining,
        unlimited,
        entitlement_was_decoded: decoded_entitlement.is_some(),
        remaining_was_decoded: decoded_remaining.is_some(),
    })
}

/// The older counter pair, as a snapshot.
fn snapshot_from_counts(monthly: Option<f64>, limited: Option<f64>) -> Option<Snapshot> {
    let (monthly, limited) = (monthly?, limited?);
    let entitlement = monthly.max(0.0);
    if entitlement <= 0.0 {
        return None;
    }
    let remaining = limited.max(0.0);
    parse_snapshot(&serde_json::json!({
        "entitlement": entitlement,
        "remaining": remaining,
        "percent_remaining": ((remaining / entitlement) * 100.0).clamp(0.0, 100.0),
    }))
}

/// Which bucket a dynamically named quota belongs to.
fn classify_key(key: &str) -> &'static str {
    let name = key.to_ascii_lowercase();
    if name.contains("chat") {
        "chat"
    } else if name.contains("premium") || name.contains("completion") || name.contains("code") {
        "premium"
    } else {
        "other"
    }
}

/// The direct snapshots: the two known names, then a dynamic fallback.
fn direct_snapshots(raw: &Value) -> (Option<Snapshot>, Option<Snapshot>) {
    if !raw.is_object() {
        return (None, None);
    }
    let premium = parse_snapshot(&raw["premium_interactions"]).filter(Snapshot::is_usable);
    let chat = parse_snapshot(&raw["chat"]).filter(Snapshot::is_usable);
    if premium.is_some() || chat.is_some() {
        return (premium, chat);
    }
    let mut fallback_premium = None;
    let mut fallback_chat = None;
    let mut first_usable = None;
    for (key, value) in raw
        .as_object()
        .map(|object| object.iter())
        .into_iter()
        .flatten()
    {
        let Some(snapshot) = parse_snapshot(value).filter(Snapshot::is_usable) else {
            continue;
        };
        if first_usable.is_none() {
            first_usable = Some(snapshot.clone());
        }
        match classify_key(key) {
            "chat" if fallback_chat.is_none() => fallback_chat = Some(snapshot),
            "premium" if fallback_premium.is_none() => fallback_premium = Some(snapshot),
            _ => {}
        }
    }
    // A single unnamed pool becomes the Chat bucket, the reference's own choice.
    let had_named = premium.is_some() || fallback_premium.is_some() || fallback_chat.is_some();
    let chat = chat
        .or(fallback_chat)
        .or(if had_named { None } else { first_usable });
    (premium.or(fallback_premium), chat)
}

fn counts(raw: &Value) -> (Option<f64>, Option<f64>) {
    if !raw.is_object() {
        return (None, None);
    }
    (
        number_or_null(&raw["chat"]),
        number_or_null(&raw["completions"]),
    )
}

/// The usage payload, narrowed to what the windows are built from.
pub(crate) struct Usage {
    premium: Option<Snapshot>,
    chat: Option<Snapshot>,
    plan: String,
    token_based_billing: bool,
    reset_date: Option<String>,
}

/// `parseCopilotUsageResponse`.
pub(crate) fn parse_usage_response(data: &Value) -> Usage {
    let (premium, chat) = match data
        .get("quota_snapshots")
        .or_else(|| data.get("quotaSnapshots"))
    {
        Some(snapshots) => direct_snapshots(snapshots),
        None => (None, None),
    };
    let monthly = data
        .get("monthly_quotas")
        .or_else(|| data.get("monthlyQuotas"))
        .map(counts)
        .unwrap_or((None, None));
    let limited = data
        .get("limited_user_quotas")
        .or_else(|| data.get("limitedUserQuotas"))
        .map(counts)
        .unwrap_or((None, None));
    let plan = text(data, "copilot_plan")
        .or_else(|| text(data, "copilotPlan"))
        .unwrap_or_else(|| "unknown".to_owned());
    Usage {
        premium: premium
            .or_else(|| snapshot_from_counts(monthly.1, limited.1).filter(Snapshot::is_usable)),
        chat: chat
            .or_else(|| snapshot_from_counts(monthly.0, limited.0).filter(Snapshot::is_usable)),
        plan: if plan.is_empty() {
            "unknown".to_owned()
        } else {
            plan
        },
        token_based_billing: data["token_based_billing"].as_bool() == Some(true)
            || data["tokenBasedBilling"].as_bool() == Some(true),
        reset_date: data
            .get("quota_reset_date")
            .or_else(|| data.get("quotaResetDate"))
            .cloned()
            .and_then(|value| value.as_str().map(str::to_owned)),
    }
}

fn text(value: &Value, name: &str) -> Option<String> {
    value[name]
        .as_str()
        .map(str::trim)
        .filter(|found| !found.is_empty())
        .map(str::to_owned)
}

/// A quota reset date: an instant, or a bare date at midnight UTC.
fn parse_reset_date(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    super::date_or_instant(raw)
}

/// The plan label: the plan name, title-cased, with `unknown` dropped.
fn plan_label(plan: &str) -> String {
    let lower = plan.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "unknown" {
        return String::new();
    }
    let mut characters = lower.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
        None => String::new(),
    }
}

/// `makeRateWindow`: one billing window from a snapshot.
fn rate_window(snapshot: &Snapshot, label: &str, resets_at: Option<&str>) -> Window {
    let used_percent = (100.0 - snapshot.percent_remaining).max(0.0);
    let mut window = Window::new(crate::limits::window::WindowKind::Billing);
    window.label = Some(label.to_owned());
    window.used_percent = Some((used_percent * 1000.0).round() / 1000.0);
    window.remaining = Some(snapshot.percent_remaining.clamp(0.0, 100.0));
    // An unlimited allowance has nothing to reset.
    window.resets_at = if snapshot.unlimited {
        None
    } else {
        resets_at.map(str::to_owned)
    };
    if used_percent > 100.0 {
        window.reset_description = Some(format!("{}% used", used_percent.round()));
    }
    window.show_meter = true;
    window
}

/// The windows a usage payload produces.
pub(crate) fn windows(usage: &Usage) -> Vec<Window> {
    let resets_at = parse_reset_date(usage.reset_date.as_deref());
    let mut windows = Vec::new();
    if let Some(premium) = &usage.premium {
        windows.push(rate_window(premium, "Premium", resets_at.as_deref()));
    }
    if let Some(chat) = &usage.chat {
        windows.push(rate_window(chat, "Chat", resets_at.as_deref()));
    }
    windows
}

/// The normalized host, or `github.com`.
fn normalized_host(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DEFAULT_HOST.to_owned();
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    if let Ok(url) = url_host(&with_scheme) {
        return url;
    }
    let host = trimmed
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .trim_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        DEFAULT_HOST.to_owned()
    } else {
        host
    }
}

/// Just the host (and port) of a URL.
fn url_host(url: &str) -> Result<String, ()> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or(())?;
    let authority = rest.split(['/', '?', '#']).next().ok_or(())?;
    if authority.is_empty() || authority.contains('@') {
        return Err(());
    }
    Ok(authority.to_ascii_lowercase())
}

/// `api.<host>` for anything that is not github.com.
fn api_host(enterprise_host: &str) -> String {
    let host = normalized_host(enterprise_host);
    if host == DEFAULT_HOST {
        return "api.github.com".to_owned();
    }
    if host.starts_with("api.") {
        return host;
    }
    format!("api.{host}")
}

/// The identity hash: the main host keeps the plain spelling, any other
/// installation is namespaced so a fork cannot collide.
fn account_key(seed: &str, host: &str) -> String {
    let host = normalized_host(host);
    if host == DEFAULT_HOST {
        hash_key(&["copilot", seed])
    } else {
        hash_key(&["copilot", host.as_str(), seed])
    }
}

/// One authenticated GitHub JSON GET.
fn github_get(
    ctx: &ProbeContext<'_>,
    url: &str,
    token: &str,
    api_versioned: bool,
) -> Result<Value, LimitStatus> {
    let mut request = HttpRequest::get("copilot", url)
        .with_header("accept", "application/json")
        .with_header("authorization", format!("token {token}"))
        .with_header("editor-version", "vscode/1.96.2")
        .with_header("editor-plugin-version", "copilot-chat/0.26.7")
        .with_header("user-agent", COPILOT_USER_AGENT);
    if api_versioned {
        request = request.with_header("x-github-api-version", "2025-04-01");
    }
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(transport_status)?;
    if !response.is_success() {
        return Err(status_for_http(response.status));
    }
    serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)
}

/// The probe: usage first, identity best effort.
fn copilot_row(ctx: &ProbeContext<'_>, token: &str, enterprise_host: &str) -> Attempt {
    let host = normalized_host(enterprise_host);
    // The token hash is the identity until `/user` names the account, so a 401
    // lands on the same row a successful probe would have used.
    let fallback_key = account_key(token, &host);
    let mut row = LimitsProvider::new("copilot", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = fallback_key.clone();
    row.updated_at = Some(ctx.updated_at_iso());

    let usage_url = format!("https://{}{USAGE_PATH}", api_host(&host));
    let usage_body = match github_get(ctx, &usage_url, token, true) {
        Ok(body) => body,
        Err(status) => {
            row.status = status;
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    let usage = parse_usage_response(&usage_body);
    let read = windows(&usage);
    if read.is_empty() && !usage.token_based_billing {
        // A response with no usable quota is not a zero-usage account.
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    }

    // The identity read is best effort, and follows the enterprise host.
    let mut login = String::new();
    let mut user_id: Option<f64> = None;
    if !ctx.is_cancelled() {
        let user_url = if host == DEFAULT_HOST {
            "https://api.github.com/user".to_owned()
        } else {
            format!("https://{}/user", api_host(&host))
        };
        if let Ok(user) = github_get(ctx, &user_url, token, false) {
            login = text(&user, "login").unwrap_or_default();
            user_id = number_or_null(&user["id"]);
        }
    }
    let seed = if !login.is_empty() {
        Some(login.clone())
    } else {
        user_id.map(|id| format!("{}", id as i64))
    };
    row.account_key = seed
        .as_deref()
        .map(|seed| account_key(seed, &host))
        .unwrap_or(fallback_key);
    row.account_name = login;
    row.account_label = plan_label(&usage.plan);
    row.plan_label = plan_label(&usage.plan);
    row.status = LimitStatus::Ok;
    row.windows = read;
    Attempt::new(ctx.meta.apply(row))
}

/// The enterprise host the caller configured, if any.
///
/// It is a non-secret setting beside the token, so it travels through the same
/// credential map rather than a second settings surface.
fn enterprise_host(secrets: &[Option<&[u8]>]) -> String {
    secrets
        .get(1)
        .copied()
        .flatten()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

impl LimitProvider for CopilotProvider {
    fn id(&self) -> &'static str {
        "copilot"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/copilot/apiToken")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        COPILOT_ENDPOINT
    }

    fn credential_ids(&self) -> Vec<String> {
        vec![
            self.credential_lane().credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/copilot/enterpriseHost"),
        ]
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let usage = parse_usage_response(payload);
        let windows = windows(&usage);
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("copilot", LimitStatus::Ok, LimitSource::Api);
        row.windows = windows;
        row.account_label = plan_label(&usage.plan);
        row.plan_label = plan_label(&usage.plan);
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = self.credential_ids();
        if ctx.is_cancelled() {
            return vec![super::failure(
                self.id(),
                LimitStatus::Unavailable,
                lane.source,
                ctx.meta,
            )];
        }
        let mut attempt: Option<Attempt> = None;
        let read = ctx
            .credentials
            .with_secrets(&ids, &mut |secrets: &[Option<&[u8]>]| {
                let Some(token) = secret_text(secrets.first().copied().flatten()) else {
                    return;
                };
                let host = enterprise_host(secrets);
                attempt = Some(copilot_row(ctx, &token, &host));
            });
        let attempt = match read {
            Err(error) => super::failure(
                self.id(),
                credential_error_status(error),
                lane.source,
                ctx.meta,
            ),
            Ok(()) => attempt.unwrap_or_else(|| {
                super::failure(self.id(), LimitStatus::NotConfigured, lane.source, ctx.meta)
            }),
        };
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const TOKEN: &str = "gho_test_token";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/copilot/apiToken", TOKEN)], responses)
    }

    const USAGE: &str = r#"{"copilot_plan":"individual","quota_reset_date":"2026-12-01","quota_snapshots":{"premium_interactions":{"entitlement":300,"remaining":250,"percent_remaining":83.33},"chat":{"entitlement":1000,"remaining":1000,"percent_remaining":100}}}"#;

    #[test]
    fn the_two_snapshots_become_premium_and_chat_windows() {
        let usage = parse_usage_response(&serde_json::from_str(USAGE).expect("json"));
        let windows = windows(&usage);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("Premium"));
        assert_eq!(windows[0].used_percent, Some(16.67));
        assert_eq!(windows[0].remaining, Some(83.33));
        assert_eq!(windows[1].label.as_deref(), Some("Chat"));
        assert_eq!(windows[1].used_percent, Some(0.0));
        // A bare date becomes midnight UTC.
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn the_older_counter_pair_is_combined_when_snapshots_are_absent() {
        let usage = parse_usage_response(&serde_json::from_str(
            r#"{"monthly_quotas":{"chat":500,"completions":100},"limited_user_quotas":{"chat":400,"completions":25}}"#,
        )
        .expect("json"));
        let windows = windows(&usage);
        assert_eq!(windows.len(), 2);
        // Premium is the `completions` pair; chat is the `chat` pair.
        assert_eq!(windows[0].label.as_deref(), Some("Premium"));
        assert_eq!(windows[0].used_percent, Some(75.0));
        assert_eq!(windows[1].label.as_deref(), Some("Chat"));
        assert_eq!(windows[1].used_percent, Some(20.0));
    }

    #[test]
    fn an_untouched_placeholder_is_not_a_zero_usage_account() {
        let body: Value = serde_json::from_str(
            r#"{"quota_snapshots":{"premium_interactions":{"entitlement":0,"remaining":0}}}"#,
        )
        .expect("json");
        let usage = parse_usage_response(&body);
        assert!(windows(&usage).is_empty());
    }

    #[test]
    fn all_zero_decoded_counts_are_a_placeholder_even_with_a_percentage() {
        // The reference's second rule: decoded zero counts with no allowance are
        // the untouched shape, whatever percentage came beside them.
        let snapshot = parse_snapshot(&serde_json::json!({
            "entitlement": 0,
            "remaining": 0,
            "percent_remaining": 40
        }))
        .expect("snapshot");
        assert!(snapshot.is_placeholder());
        assert!(!snapshot.is_usable());
    }

    #[test]
    fn an_unlimited_allowance_reads_full_and_has_no_reset() {
        let body: Value = serde_json::from_str(
            r#"{"quota_reset_date":"2026-12-01","quota_snapshots":{"chat":{"unlimited":true}}}"#,
        )
        .expect("json");
        let usage = parse_usage_response(&body);
        let windows = windows(&usage);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(0.0));
        assert_eq!(windows[0].resets_at, None);
    }

    #[test]
    fn a_dynamic_quota_key_is_classified_by_name() {
        let body: Value = serde_json::from_str(
            r#"{"quota_snapshots":{"chat_quota":{"entitlement":100,"remaining":50},"premium_requests":{"entitlement":10,"remaining":5}}}"#,
        )
        .expect("json");
        let usage = parse_usage_response(&body);
        let windows = windows(&usage);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("Premium"));
        assert_eq!(windows[0].used_percent, Some(50.0));
        assert_eq!(windows[1].label.as_deref(), Some("Chat"));
    }

    #[test]
    fn the_plan_label_is_title_cased_and_unknown_is_dropped() {
        assert_eq!(plan_label("individual"), "Individual");
        assert_eq!(plan_label("BUSINESS"), "Business");
        assert_eq!(plan_label("unknown"), "");
        assert_eq!(plan_label(""), "");
    }

    #[test]
    fn the_enterprise_host_controls_the_api_origin_and_namespace() {
        assert_eq!(api_host(""), "api.github.com");
        assert_eq!(api_host("github.com"), "api.github.com");
        assert_eq!(api_host("github.example.com"), "api.github.example.com");
        assert_eq!(api_host("api.github.example.com"), "api.github.example.com");
        assert_eq!(
            normalized_host("https://github.example.com/path"),
            "github.example.com"
        );
        // A fork cannot collide with the main host's identity.
        assert_ne!(
            account_key("alice", "github.com"),
            account_key("alice", "github.example.com")
        );
        assert_eq!(
            account_key("alice", "github.com"),
            hash_key(&["copilot", "alice"])
        );
        assert_eq!(
            account_key("alice", "github.example.com"),
            hash_key(&["copilot", "github.example.com", "alice"])
        );
    }

    #[test]
    fn the_identity_from_user_replaces_the_token_hash() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (200, r#"{"login":"octocat","id":583231}"#.to_owned()),
        ]);
        let attempts = COPILOT.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.account_key, account_key("octocat", "github.com"));
        assert_eq!(row.account_name, "octocat");
        assert_eq!(row.plan_label, "Individual");
    }

    #[test]
    fn a_failed_identity_read_keeps_the_token_hash() {
        let context = harness(vec![(200, USAGE.to_owned()), (500, "{}".to_owned())]);
        let attempts = COPILOT.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.account_key, account_key(TOKEN, "github.com"));
    }

    #[test]
    fn a_rejected_token_is_unauthorized_and_lands_on_the_token_row() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = COPILOT.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unauthorized);
        assert_eq!(row.account_key, account_key(TOKEN, "github.com"));
        assert_eq!(context.transport.recorded_requests().len(), 1);
    }

    #[test]
    fn a_token_based_billing_account_with_no_snapshot_is_still_surfaced() {
        let context = harness(vec![
            (
                200,
                r#"{"copilot_plan":"business","token_based_billing":true}"#.to_owned(),
            ),
            (200, r#"{"login":"octocat"}"#.to_owned()),
        ]);
        let attempts = COPILOT.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert!(row.windows.is_empty());
    }

    #[test]
    fn the_enterprise_setting_moves_the_request_origin() {
        let context = Harness::new(
            &[
                ("providers/copilot/apiToken", TOKEN),
                ("providers/copilot/enterpriseHost", "ghe.example.com"),
            ],
            vec![
                (200, USAGE.to_owned()),
                (200, r#"{"login":"octocat"}"#.to_owned()),
            ],
        );
        let attempts = COPILOT.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        let urls = context
            .transport
            .recorded_requests()
            .into_iter()
            .map(|(_, url)| url)
            .collect::<Vec<_>>();
        assert_eq!(urls[0], "https://api.ghe.example.com/copilot_internal/user");
        assert_eq!(urls[1], "https://api.ghe.example.com/user");
        assert_eq!(
            attempts[0].provider.account_key,
            account_key("octocat", "ghe.example.com")
        );
    }

    #[test]
    fn a_missing_token_makes_no_request() {
        let context = Harness::new(&[], vec![(200, USAGE.to_owned())]);
        let attempts = COPILOT.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_token() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (200, r#"{"login":"octocat"}"#.to_owned()),
        ]);
        let attempts = COPILOT.probe_accounts(&context.context());
        let rendered = serde_json::to_string(&attempts[0].provider).expect("json");
        assert!(!rendered.contains(TOKEN), "row leaked the token");
        assert!(!format!("{:?}", attempts[0]).contains(TOKEN));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(COPILOT.endpoint().provider, "copilot");
        assert_eq!(
            COPILOT.credential_lane().credential_id("copilot"),
            COPILOT.endpoint().credential_id()
        );
    }
}
