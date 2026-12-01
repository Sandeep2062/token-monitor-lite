//! Antigravity quota provider.
//!
//! Ports the **OAuth** half of `fetchAntigravityLimits`
//! (`providers/antigravity/{limits,oauth}.js`): a managed Google account's
//! refresh token is exchanged for an access token, `loadCodeAssist` names the
//! plan and the Cloud project, and `retrieveUserQuotaSummary` reports the
//! grouped quota buckets.
//!
//! What is deliberately not ported
//! -------------------------------
//! The reference's other lane is a **local RPC** against the Antigravity
//! language server: it enumerates processes (`ps`, PowerShell's
//! `Get-CimInstance`), finds the listening port (`lsof`, `Get-NetTCPConnection`),
//! and posts JSON to `127.0.0.1`. That is a CLI subprocess probe over plain
//! HTTP to a loopback port, and this build does not spawn probes (spec §2.1.5)
//! nor speak HTTP. The reference's *managed account store* is likewise a
//! credential file, which this build does not read (spec §2.1.3), so the only
//! credential is the keyring entry.
//!
//! Bucket mapping
//! --------------
//! A quota summary carries `groups[].buckets[]`. Each bucket is classified by
//! `window`/`bucketId`/`displayName` into `session` (5-hour) or `weekly`, is
//! named `<group> 5-hour` / `<group> weekly`, and reports
//! `used = (1 - remainingFraction) * 100`. A disabled bucket keeps its name but
//! publishes no reading and no meter. Groups are ordered Gemini, Argon,
//! Claude/GPT so a stable response does not reorder the card.
//!
//! When no summary answers, the older `retrieveUserQuota` bucket list is
//! collapsed per model family into one `weekly` pool per family, which is what
//! the reference does with `collapsePools`. A `permissionDenied` on either call
//! is `unavailable`; Google's "verify your account" 403 keeps its own
//! `actionRequired` state upstream and is reported as `unauthorized` here, with
//! the reason visible in the row status rather than in a message.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    hash_key, number_or_null, percent_round3, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const API_BASE: &str = "https://cloudcode-pa.googleapis.com";
const API_DAILY_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";

const LOAD_PATH: &str = "/v1internal:loadCodeAssist";
const SUMMARY_PATH: &str = "/v1internal:retrieveUserQuotaSummary";
const QUOTA_PATH: &str = "/v1internal:retrieveUserQuota";

const USER_AGENT: &str = "antigravity/hub/2.23.1 darwin/arm64";

/// The official Antigravity desktop OAuth client, supplied at runtime.
///
/// Google treats an installed client's secret as non-confidential, but
/// committing the pair still leaks it into every clone and trips GitHub push
/// protection. Without both variables the quota probe reports
/// `not-configured` rather than sending a request that cannot succeed.
#[cfg(not(test))]
fn official_client() -> Option<(&'static str, &'static str)> {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<Option<(String, String)>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let id = std::env::var("TOKEN_MONITOR_ANTIGRAVITY_CLIENT_ID").ok()?;
            let secret = std::env::var("TOKEN_MONITOR_ANTIGRAVITY_CLIENT_SECRET").ok()?;
            (!id.trim().is_empty() && !secret.trim().is_empty()).then_some((id, secret))
        })
        .as_ref()
        .map(|(id, secret)| (id.as_str(), secret.as_str()))
}

/// The fake transport in the tests never reaches Google, so any well-formed
/// pair exercises the same request path without a real credential.
#[cfg(test)]
fn official_client() -> Option<(&'static str, &'static str)> {
    Some(("test-client-id", "test-client-secret"))
}

/// Refresh this long before the recorded expiry.
const REFRESH_SAFETY_MS: i64 = 60_000;

/// The placeholder model ids the reference refuses to read as pools.
const MODEL_BLACKLIST: [&str; 8] = [
    "MODEL_CHAT_20706",
    "MODEL_CHAT_23310",
    "MODEL_GOOGLE_GEMINI_2_5_FLASH",
    "MODEL_GOOGLE_GEMINI_2_5_FLASH_THINKING",
    "MODEL_GOOGLE_GEMINI_2_5_FLASH_LITE",
    "MODEL_GOOGLE_GEMINI_2_5_PRO",
    "MODEL_PLACEHOLDER_M19",
    "MODEL_PLACEHOLDER_M9",
];

const ANTIGRAVITY_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "antigravity",
    url: "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
    credential: "providers/antigravity/credentials",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"response":{"groups":[{"displayName":"Gemini","buckets":[{"window":"session","remainingFraction":0.75,"resetTime":"2026-11-15T17:00:00Z"},{"window":"weekly","remainingFraction":0.5}]}]}}"#,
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
pub struct AntigravityProvider;

pub static ANTIGRAVITY: AntigravityProvider = AntigravityProvider;

/// The one credential document: a JSON object with the OAuth fields.
///
/// It is one keyring entry rather than four because a refresh rotates the token
/// and the expiry together; splitting them would let a half-written rotation
/// pair a new token with an old expiry.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Credential {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    pub project_id: String,
    pub account_email: String,
}

impl Credential {
    /// Parse the stored document. A value that is not a JSON object with an
    /// access or refresh token is not this lane's credential.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(raw).ok()?;
        if !value.is_object() {
            return None;
        }
        let text = |name: &str| {
            value[name]
                .as_str()
                .map(str::trim)
                .filter(|found| !found.is_empty())
                .map(str::to_owned)
        };
        let credential = Self {
            access_token: text("accessToken").unwrap_or_default(),
            refresh_token: text("refreshToken").unwrap_or_default(),
            expires_at: number_or_null(&value["expiresAt"]).unwrap_or(0.0) as i64,
            project_id: text("projectId").unwrap_or_default(),
            account_email: text("accountEmail")
                .unwrap_or_default()
                .to_ascii_lowercase(),
        };
        if credential.access_token.is_empty() && credential.refresh_token.is_empty() {
            return None;
        }
        Some(credential)
    }

    /// Serialize back for the single rotation write.
    fn to_document(&self) -> String {
        serde_json::json!({
            "accessToken": self.access_token,
            "refreshToken": self.refresh_token,
            "expiresAt": self.expires_at,
            "projectId": self.project_id,
            "accountEmail": self.account_email,
        })
        .to_string()
    }
}

/// The plan a `loadCodeAssist` answer names.
fn plan_from_load(response: &Value) -> String {
    // A `loadCodeAssist` answer wraps its payload in `response`.
    let response = if response.get("response").is_some() {
        &response["response"]
    } else {
        response
    };
    let direct = response["planInfo"]["planType"]
        .as_str()
        .map(str::trim)
        .filter(|found| !found.is_empty());
    if let Some(direct) = direct {
        return direct.to_owned();
    }
    if response["paidTier"]["id"].as_str().map(str::trim) == Some("g1-pro-tier") {
        return "Pro".to_owned();
    }
    let paid = response["paidTier"]["name"]
        .as_str()
        .map(str::trim)
        .filter(|found| !found.is_empty())
        .map(str::to_owned);
    if let Some(paid) = paid {
        return paid;
    }
    match response["currentTier"]["id"].as_str().map(str::trim) {
        Some("standard-tier") => "Paid".to_owned(),
        Some("legacy-tier") => "Legacy".to_owned(),
        Some("free-tier") => "Free".to_owned(),
        _ => response["currentTier"]["name"]
            .as_str()
            .map(str::trim)
            .unwrap_or("")
            .to_owned(),
    }
}

/// A Cloud project id, from either the flat or nested spelling.
fn project_id_from(value: &Value) -> String {
    for container in [value, &value["response"]] {
        for key in ["cloudaicompanionProject", "projectId", "project"] {
            let project = &container[key];
            let id = project
                .as_str()
                .map(str::trim)
                .filter(|found| !found.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    ["value", "id", "projectId"].iter().find_map(|name| {
                        project[name]
                            .as_str()
                            .map(str::trim)
                            .filter(|found| !found.is_empty())
                            .map(str::to_owned)
                    })
                });
            if let Some(id) = id {
                return id;
            }
        }
    }
    String::new()
}

/// `quotaBucketKind`: only a session or weekly cadence is a window here.
fn bucket_kind(bucket: &Value) -> Option<WindowKind> {
    let mut candidates = Vec::new();
    for value in [
        &bucket["window"],
        &bucket["bucketId"],
        &bucket["displayName"],
    ] {
        let Some(raw) = value.as_str() else {
            continue;
        };
        let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
        if normalized.is_empty() {
            continue;
        }
        candidates.push(normalized.clone());
        if let Some(stripped) = normalized.strip_suffix(" limit") {
            candidates.push(stripped.to_owned());
        }
    }
    let aliases = ["session", "5h", "5-hour", "five hour", "five-hour"];
    for candidate in candidates {
        if candidate == "weekly" || candidate.ends_with("-weekly") {
            return Some(WindowKind::Weekly);
        }
        if aliases.contains(&candidate.as_str())
            || aliases
                .iter()
                .any(|alias| candidate.ends_with(&format!("-{alias}")))
        {
            return Some(WindowKind::Session);
        }
    }
    None
}

/// A bucket's remaining fraction, from either spelling.
fn remaining_fraction(bucket: &Value) -> Option<f64> {
    number_or_null(&bucket["remainingFraction"])
        .or_else(|| number_or_null(&bucket["remaining"]["remainingFraction"]))
        .or_else(|| {
            (bucket["remaining"]["case"].as_str() == Some("remainingFraction"))
                .then(|| number_or_null(&bucket["remaining"]["value"]))
                .flatten()
        })
        .map(|fraction| fraction.clamp(0.0, 1.0))
}

/// A reset instant: RFC 3339, or an epoch in seconds or milliseconds.
fn reset_instant(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => super::normalise_instant(text),
        Value::Number(number) => {
            let raw = number.as_f64()?;
            let millis = if raw > 20_000_000_000.0 {
                raw
            } else {
                raw * 1000.0
            };
            chrono::DateTime::from_timestamp_millis(millis as i64)
                .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        }
        _ => None,
    }
}

fn quota_group_name(display_name: &str) -> String {
    let name = display_name.trim();
    let lower = name.to_ascii_lowercase();
    if lower == "gemini" || lower == "gemini models" {
        return "Gemini".to_owned();
    }
    if lower.contains("claude") || lower.contains("gpt") {
        return "Claude/GPT".to_owned();
    }
    if name.is_empty() {
        "Quota".to_owned()
    } else {
        name.to_owned()
    }
}

/// `quotaSummaryWindows`: the grouped buckets, ordered the way the card reads.
pub(crate) fn quota_summary_windows(payload: &Value) -> Vec<Window> {
    let summary = if payload.get("response").is_some() {
        &payload["response"]
    } else if payload.get("summary").is_some() {
        &payload["summary"]
    } else {
        payload
    };
    let mut windows = Vec::new();
    let Some(groups) = summary["groups"].as_array() else {
        return windows;
    };
    for group in groups {
        let group_name = quota_group_name(group["displayName"].as_str().unwrap_or(""));
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        for bucket in buckets {
            let Some(kind) = bucket_kind(bucket) else {
                continue;
            };
            let disabled = bucket["disabled"].as_bool() == Some(true);
            let fraction = remaining_fraction(bucket).filter(|_| !disabled);
            let mut window = Window::new(kind);
            window.label = Some(format!(
                "{group_name} {}",
                if kind == WindowKind::Session {
                    "5-hour"
                } else {
                    "weekly"
                }
            ));
            window.used_percent = fraction.map(|fraction| percent_round3((1.0 - fraction) * 100.0));
            window.resets_at = reset_instant(&bucket["resetTime"]);
            window.reset_description = bucket["description"]
                .as_str()
                .map(str::to_owned)
                .filter(|text| !text.is_empty());
            window.window_minutes = match kind {
                WindowKind::Session => Some(300),
                WindowKind::Weekly => Some(10_080),
                _ => None,
            };
            window.show_meter = fraction.is_some();
            windows.push(window);
        }
    }
    windows.sort_by(|left, right| {
        group_rank(left)
            .cmp(&group_rank(right))
            .then(kind_rank(left).cmp(&kind_rank(right)))
    });
    windows
}

fn group_rank(window: &Window) -> usize {
    let label = window.label.as_deref().unwrap_or("").to_ascii_lowercase();
    if label.contains("argon") {
        1
    } else if label.starts_with("gemini ") {
        0
    } else if label.starts_with("claude/gpt ") {
        2
    } else {
        3
    }
}

fn kind_rank(window: &Window) -> u8 {
    if window.kind == WindowKind::Session {
        0
    } else {
        1
    }
}

/// `poolForModel`: which family a model id belongs to.
fn pool_for_model(label: &str, model_id: &str) -> &'static str {
    let combined = format!("{label} {model_id}").to_ascii_lowercase();
    if combined.contains("argon") {
        "Gemini 4 Argon"
    } else if combined.contains("gemini") && combined.contains("pro") {
        "Gemini Pro"
    } else if combined.contains("gemini") && combined.contains("flash") {
        "Gemini Flash"
    } else {
        "Claude"
    }
}

/// `modelsFromBuckets`: the older per-model bucket list, one entry per model.
fn models_from_buckets(payload: &Value) -> Vec<(String, Option<f64>, Option<String>)> {
    let mut best: Vec<(String, Option<f64>, Option<String>)> = Vec::new();
    let Some(buckets) = payload["buckets"].as_array() else {
        return best;
    };
    for bucket in buckets {
        let Some(model_id) = bucket["modelId"].as_str().map(str::trim) else {
            continue;
        };
        if model_id.is_empty() {
            continue;
        }
        let fraction = remaining_fraction(bucket);
        let reset = reset_instant(&bucket["resetTime"]);
        let existing = best.iter_mut().find(|(id, _, _)| id == model_id);
        match existing {
            Some(entry) => {
                // The smallest remaining fraction is the binding one, as the
                // reference picks it.
                let worse = match (fraction, entry.1) {
                    (Some(next), Some(current)) => next < current,
                    (Some(_), None) => true,
                    _ => false,
                };
                if worse {
                    entry.1 = fraction;
                    entry.2 = reset;
                }
            }
            None => best.push((model_id.to_owned(), fraction, reset)),
        }
    }
    best
}

/// `collapsePools`: one `weekly` window per family, in a fixed order.
pub(crate) fn collapse_pools(models: &[(String, Option<f64>, Option<String>)]) -> Vec<Window> {
    const ORDER: [&str; 4] = ["Gemini Pro", "Gemini Flash", "Claude", "Gemini 4 Argon"];
    let mut collapsed: Vec<(&'static str, Option<f64>, Option<String>)> = Vec::new();
    for (model_id, fraction, reset) in models {
        if MODEL_BLACKLIST.contains(&model_id.as_str()) {
            continue;
        }
        let pool = pool_for_model(model_id, model_id);
        match collapsed.iter_mut().find(|(name, _, _)| *name == pool) {
            Some(entry) => {
                let worse = match (fraction, entry.1) {
                    (Some(next), Some(current)) => *next < current,
                    (Some(_), None) => true,
                    _ => false,
                };
                if worse {
                    entry.1 = *fraction;
                    entry.2 = reset.clone();
                }
            }
            None => collapsed.push((pool, *fraction, reset.clone())),
        }
    }
    ORDER
        .into_iter()
        .filter_map(|name| {
            let (_, fraction, reset) = collapsed.iter().find(|(pool, _, _)| *pool == name)?;
            let mut window = Window::new(WindowKind::Weekly);
            window.label = Some(name.to_owned());
            window.used_percent = fraction.map(|fraction| percent_round3((1.0 - fraction) * 100.0));
            window.resets_at = reset.clone();
            window.show_meter = fraction.is_some();
            Some(window)
        })
        .collect()
}

/// One Cloud Code RPC, as a JSON payload.
fn cloud_code(
    ctx: &ProbeContext<'_>,
    base: &str,
    path: &str,
    access_token: &str,
    body: Value,
) -> Result<Value, LimitStatus> {
    let request = HttpRequest::post("antigravity", format!("{base}{path}"), body.to_string())
        .with_header("authorization", format!("Bearer {access_token}"))
        .with_header("accept", "*/*")
        .with_header("content-type", "application/json")
        .with_header("user-agent", USER_AGENT);
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(transport_status)?;
    if !response.is_success() {
        // A 400/401 is a rejected credential; a 403 is Google declining the
        // project or asking for verification, which is not an outage but is also
        // not something a retry fixes.
        return Err(match response.status {
            400 | 401 | 403 => LimitStatus::Unauthorized,
            429 => LimitStatus::SourceRateLimited,
            _ => LimitStatus::Unavailable,
        });
    }
    serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)
}

/// Exchange the refresh token for a fresh access token.
///
/// A rejected refresh is `unauthorized`: the account has to be added again.
fn refresh_token(
    ctx: &ProbeContext<'_>,
    credential: &Credential,
) -> Result<Credential, LimitStatus> {
    if credential.refresh_token.is_empty() {
        return Err(LimitStatus::Unauthorized);
    }
    let Some((client_id, client_secret)) = official_client() else {
        return Err(LimitStatus::NotConfigured);
    };
    let body = format!(
        "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
        form_encode(client_id),
        form_encode(client_secret),
        form_encode(&credential.refresh_token),
    );
    let request = HttpRequest::post("antigravity", TOKEN_URL, body)
        .with_header("content-type", "application/x-www-form-urlencoded")
        .with_header("accept", "application/json");
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(transport_status)?;
    if !response.is_success() {
        return Err(match response.status {
            400 | 401 | 403 => LimitStatus::Unauthorized,
            _ => LimitStatus::Unavailable,
        });
    }
    let payload: Value =
        serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)?;
    let access = payload["access_token"].as_str().unwrap_or("").trim();
    if access.is_empty() {
        return Err(LimitStatus::Unauthorized);
    }
    let expires_in = number_or_null(&payload["expires_in"]).unwrap_or(0.0);
    Ok(Credential {
        access_token: access.to_owned(),
        refresh_token: payload["refresh_token"]
            .as_str()
            .map(str::trim)
            .filter(|found| !found.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| credential.refresh_token.clone()),
        expires_at: ctx.effective_now_ms() + (expires_in.max(0.0) as i64) * 1000,
        project_id: credential.project_id.clone(),
        account_email: credential.account_email.clone(),
    })
}

/// `application/x-www-form-urlencoded` escaping.
fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The probe: refresh when needed, then the plan and the quota.
fn antigravity_row(ctx: &ProbeContext<'_>, credential: Credential) -> Attempt {
    let account_key = if credential.account_email.is_empty() {
        String::new()
    } else {
        hash_key(&["antigravity", credential.account_email.as_str()])
    };
    let mut row = LimitsProvider::new("antigravity", LimitStatus::Unavailable, LimitSource::Oauth);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());
    row.account_email = credential.account_email.clone();

    // Refresh when the access token is gone, when no expiry was recorded, or when
    // the expiry is within the safety window. A token with no recorded expiry is
    // unknown rather than eternal, so it is refreshed instead of trusted.
    let now_ms = ctx.effective_now_ms();
    let expired = credential.access_token.is_empty()
        || credential.expires_at <= 0
        || credential.expires_at - now_ms <= REFRESH_SAFETY_MS;
    let credential = if expired {
        match refresh_token(ctx, &credential) {
            Ok(refreshed) => {
                // Persist the rotation so the next poll does not spend another
                // refresh. Only the one document changes.
                if !ctx.settings.is_live_probe {
                    let id = self::credential_id();
                    ctx.credentials
                        .update_secret(&id, refreshed.to_document().as_bytes())
                        .ok();
                }
                refreshed
            }
            Err(status) => {
                row.status = status;
                return Attempt::new(ctx.meta.apply(row));
            }
        }
    } else {
        credential
    };
    if !credential.account_email.is_empty() {
        row.account_key = hash_key(&["antigravity", credential.account_email.as_str()]);
    }

    let metadata = serde_json::json!({ "ideType": "ANTIGRAVITY" });
    let load = match cloud_code(
        ctx,
        API_BASE,
        LOAD_PATH,
        &credential.access_token,
        serde_json::json!({ "metadata": metadata }),
    ) {
        Ok(load) => load,
        Err(status) => {
            row.status = status;
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    let plan = plan_from_load(&load);
    row.plan_label = plan.clone();
    row.account_label = plan;

    let mut project_id = credential.project_id.clone();
    if project_id.is_empty() {
        project_id = project_id_from(&load);
    }
    if project_id != credential.project_id && !project_id.is_empty() && !ctx.settings.is_live_probe
    {
        let rotated = Credential {
            project_id: project_id.clone(),
            ..credential.clone()
        };
        ctx.credentials
            .update_secret(&self::credential_id(), rotated.to_document().as_bytes())
            .ok();
    }
    let project_body = if project_id.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::json!({ "project": project_id })
    };

    // The quota summary is the CLI's own source, so the daily service is asked
    // first; production stays as the fallback for older deployments.
    let mut windows = Vec::new();
    for base in [API_DAILY_BASE, API_BASE] {
        if ctx.is_cancelled() {
            return Attempt::new(ctx.meta.apply(row));
        }
        match cloud_code(
            ctx,
            base,
            SUMMARY_PATH,
            &credential.access_token,
            project_body.clone(),
        ) {
            Ok(summary) => {
                windows = quota_summary_windows(&summary);
                if windows.iter().any(|window| window.used_percent.is_some()) {
                    break;
                }
                windows.clear();
            }
            Err(LimitStatus::Unauthorized | LimitStatus::SourceRateLimited) => {
                row.status = LimitStatus::Unavailable;
                return Attempt::new(ctx.meta.apply(row));
            }
            Err(_) => {}
        }
    }

    // The older per-model bucket list, collapsed into family pools.
    if windows.is_empty()
        && !ctx.is_cancelled()
        && let Ok(quota) = cloud_code(
            ctx,
            API_BASE,
            QUOTA_PATH,
            &credential.access_token,
            project_body,
        )
    {
        windows = collapse_pools(&models_from_buckets(&quota));
    }

    // An account can be identified and planned without Google releasing a quota;
    // that identity is kept, but an empty response is never a live zero.
    row.status = if windows.is_empty() {
        LimitStatus::Unavailable
    } else {
        LimitStatus::Ok
    };
    row.windows = windows;
    Attempt::new(ctx.meta.apply(row))
}

/// The credential id this lane reads.
fn credential_id() -> String {
    crate::credentials::stable_credential_id("providers/antigravity/credentials")
}

impl LimitProvider for AntigravityProvider {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed(
            "oauth",
            LimitSource::Oauth,
            "providers/antigravity/credentials",
        )
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ANTIGRAVITY_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = quota_summary_windows(payload);
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("antigravity", LimitStatus::Ok, LimitSource::Oauth);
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
            let Some(raw) = secrets
                .first()
                .copied()
                .flatten()
                .filter(|bytes| !bytes.is_empty())
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map(clean_secret)
            else {
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            let Some(credential) = Credential::parse(&raw) else {
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            antigravity_row(ctx, credential)
        });
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    fn document(access: &str, refresh: &str, expires_at: i64) -> String {
        serde_json::json!({
            "accessToken": access,
            "refreshToken": refresh,
            "expiresAt": expires_at,
            "accountEmail": "user@example.com",
        })
        .to_string()
    }

    fn success_summary() -> String {
        r#"{"groups":[{"displayName":"Gemini","buckets":[{"window":"session","remainingFraction":0.75,"resetTime":"2026-11-15T17:00:00Z"},{"window":"weekly","remainingFraction":0.5}]}]}"#
            .to_owned()
    }

    fn refresh_body() -> String {
        r#"{"access_token":"access-2","refresh_token":"refresh-2","expires_in":3600}"#.to_owned()
    }

    fn load_body() -> String {
        r#"{"response":{"cloudaicompanionProject":"proj-1","currentTier":{"id":"standard-tier"},"paidTier":{"name":"Gemini Pro"}}}"#
            .to_owned()
    }

    #[test]
    fn a_summary_maps_grouped_session_and_weekly_buckets() {
        let windows =
            quota_summary_windows(&serde_json::from_str(&success_summary()).expect("json"));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].label.as_deref(), Some("Gemini 5-hour"));
        assert_eq!(windows[0].used_percent, Some(25.0));
        assert_eq!(windows[0].window_minutes, Some(300));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-11-15T17:00:00Z")
        );
        assert_eq!(windows[1].kind, WindowKind::Weekly);
        assert_eq!(windows[1].used_percent, Some(50.0));
        assert_eq!(windows[1].window_minutes, Some(10_080));
    }

    #[test]
    fn groups_keep_their_documented_order() {
        let body: Value = serde_json::from_str(
            r#"{"groups":[{"displayName":"Claude","buckets":[{"window":"weekly","remainingFraction":0.9}]},{"displayName":"Gemini","buckets":[{"window":"weekly","remainingFraction":0.1}]},{"displayName":"Gemini 4 Argon","buckets":[{"window":"weekly","remainingFraction":0.5}]}]}"#,
        )
        .expect("json");
        let labels = quota_summary_windows(&body)
            .into_iter()
            .map(|window| window.label.unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            vec![
                "Gemini weekly",
                "Gemini 4 Argon weekly",
                "Claude/GPT weekly"
            ]
        );
    }

    #[test]
    fn a_disabled_bucket_publishes_no_reading_and_no_meter() {
        let body: Value = serde_json::from_str(
            r#"{"groups":[{"displayName":"Gemini","buckets":[{"window":"session","remainingFraction":0.5,"disabled":true}]}]}"#,
        )
        .expect("json");
        let windows = quota_summary_windows(&body);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, None);
        assert!(!windows[0].show_meter);
    }

    #[test]
    fn a_bucket_without_a_recognised_cadence_is_skipped() {
        let body: Value = serde_json::from_str(
            r#"{"groups":[{"displayName":"Gemini","buckets":[{"window":"monthly","remainingFraction":0.5}]}]}"#,
        )
        .expect("json");
        assert!(quota_summary_windows(&body).is_empty());
    }

    #[test]
    fn the_older_bucket_list_collapses_into_family_pools() {
        let body: Value = serde_json::from_str(
            r#"{"buckets":[{"modelId":"gemini-2.5-pro","remainingFraction":0.4},{"modelId":"gemini-2.5-pro","remainingFraction":0.2},{"modelId":"gemini-2.5-flash","remainingFraction":0.9},{"modelId":"MODEL_PLACEHOLDER_M19","remainingFraction":0.1}]}"#,
        )
        .expect("json");
        let pools = collapse_pools(&models_from_buckets(&body));
        assert_eq!(pools.len(), 2);
        assert_eq!(pools[0].label.as_deref(), Some("Gemini Pro"));
        // The binding (smallest) fraction wins.
        assert_eq!(pools[0].used_percent, Some(80.0));
        assert_eq!(pools[1].label.as_deref(), Some("Gemini Flash"));
        assert_eq!(pools[1].used_percent, Some(10.0));
    }

    #[test]
    fn a_blacklisted_model_id_is_never_a_pool() {
        let models = models_from_buckets(
            &serde_json::from_str(
                r#"{"buckets":[{"modelId":"MODEL_CHAT_20706","remainingFraction":0.1}]}"#,
            )
            .expect("json"),
        );
        assert!(collapse_pools(&models).is_empty());
    }

    #[test]
    fn a_response_wrapped_load_body_is_unwrapped_before_the_plan() {
        let load: Value = serde_json::from_str(
            r#"{"response":{"paidTier":{"name":"Gemini Pro"},"currentTier":{"id":"standard-tier"}}}"#,
        )
        .expect("json");
        let inner = if load.get("response").is_some() {
            &load["response"]
        } else {
            &load
        };
        assert_eq!(plan_from_load(inner), "Gemini Pro");
    }

    #[test]
    fn a_free_tier_plan_is_read_from_the_tier_id() {
        assert_eq!(
            plan_from_load(
                &serde_json::from_str(r#"{"currentTier":{"id":"free-tier"}}"#).expect("json")
            ),
            "Free"
        );
        assert_eq!(
            plan_from_load(
                &serde_json::from_str(r#"{"paidTier":{"id":"g1-pro-tier"}}"#).expect("json")
            ),
            "Pro"
        );
        assert_eq!(
            plan_from_load(
                &serde_json::from_str(r#"{"planInfo":{"planType":"Ultra"}}"#).expect("json")
            ),
            "Ultra"
        );
    }

    #[test]
    fn the_project_id_is_read_from_either_container() {
        assert_eq!(
            project_id_from(
                &serde_json::from_str(r#"{"cloudaicompanionProject":"p-1"}"#).expect("json")
            ),
            "p-1"
        );
        assert_eq!(
            project_id_from(
                &serde_json::from_str(r#"{"response":{"project":{"id":"p-2"}}}"#).expect("json")
            ),
            "p-2"
        );
        assert_eq!(project_id_from(&serde_json::json!({})), "");
    }

    #[test]
    fn the_credential_document_round_trips() {
        let credential = Credential::parse(&document("a", "r", 1234)).expect("credential");
        assert_eq!(credential.access_token, "a");
        assert_eq!(credential.refresh_token, "r");
        assert_eq!(credential.expires_at, 1234);
        assert_eq!(credential.account_email, "user@example.com");
        let reparsed = Credential::parse(&credential.to_document()).expect("reparsed");
        assert_eq!(reparsed, credential);
    }

    #[test]
    fn a_document_with_no_token_is_not_a_credential() {
        assert!(Credential::parse(r#"{"accessToken":"","refreshToken":""}"#).is_none());
        assert!(Credential::parse("not json").is_none());
        assert!(Credential::parse("[]").is_none());
    }

    #[test]
    fn a_legacy_plan_refreshes_then_reads_the_summary() {
        let context = Harness::owned(
            vec![(
                "providers/antigravity/credentials",
                document("access-1", "refresh-1", 0).as_str(),
            )],
            vec![
                (200, refresh_body()),
                (200, load_body()),
                (200, success_summary()),
            ],
        );
        let attempts = ANTIGRAVITY.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        let urls = context
            .transport
            .recorded_requests()
            .into_iter()
            .map(|(_, url)| url)
            .collect::<Vec<_>>();
        assert_eq!(row.status, LimitStatus::Ok, "urls {urls:?}");
        assert_eq!(row.windows.len(), 2, "urls {urls:?}");
        assert_eq!(row.plan_label, "Gemini Pro", "urls {urls:?}");
        assert_eq!(
            row.account_key,
            hash_key(&["antigravity", "user@example.com"])
        );
        let urls = context
            .transport
            .recorded_requests()
            .into_iter()
            .map(|(_, url)| url)
            .collect::<Vec<_>>();
        assert_eq!(urls[0], TOKEN_URL);
        assert_eq!(urls[1], format!("{API_BASE}{LOAD_PATH}"));
        assert_eq!(urls[2], format!("{API_DAILY_BASE}{SUMMARY_PATH}"));
    }

    #[test]
    fn a_live_token_is_not_refreshed() {
        let future = 4_000_000_000_000_i64;
        let context = Harness::owned(
            vec![(
                "providers/antigravity/credentials",
                document("access-1", "refresh-1", future).as_str(),
            )],
            vec![(200, load_body()), (200, success_summary())],
        );
        let attempts = ANTIGRAVITY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        assert_eq!(context.transport.recorded_requests().len(), 2);
    }

    #[test]
    fn a_rejected_refresh_is_unauthorized() {
        let context = Harness::owned(
            vec![(
                "providers/antigravity/credentials",
                document("", "refresh-1", 0).as_str(),
            )],
            vec![(400, "{}".to_owned())],
        );
        let attempts = ANTIGRAVITY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn an_empty_summary_with_no_buckets_is_unavailable_not_zero() {
        let future = 4_000_000_000_000_i64;
        let context = Harness::owned(
            vec![(
                "providers/antigravity/credentials",
                document("access-1", "refresh-1", future).as_str(),
            )],
            vec![
                (200, load_body()),
                (200, r#"{"groups":[]}"#.to_owned()),
                (200, r#"{"groups":[]}"#.to_owned()),
                (200, r#"{"buckets":[]}"#.to_owned()),
            ],
        );
        let attempts = ANTIGRAVITY.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unavailable);
        assert!(row.windows.is_empty());
        // The identity and plan still land, which is the reference's rule.
        assert_eq!(row.plan_label, "Gemini Pro");
    }

    #[test]
    fn a_missing_document_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "{}".to_owned())]);
        let attempts = ANTIGRAVITY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn an_unparseable_document_makes_no_request() {
        let context = Harness::new(
            &[("providers/antigravity/credentials", "not json")],
            vec![(200, "{}".to_owned())],
        );
        let attempts = ANTIGRAVITY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_a_token() {
        let future = 4_000_000_000_000_i64;
        let context = Harness::owned(
            vec![(
                "providers/antigravity/credentials",
                document("secret-access", "secret-refresh", future).as_str(),
            )],
            vec![(200, load_body()), (200, success_summary())],
        );
        let attempts = ANTIGRAVITY.probe_accounts(&context.context());
        let rendered = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        for secret in ["secret-access", "secret-refresh"] {
            assert!(!rendered.contains(secret), "row leaked {secret}");
            assert!(!debug.contains(secret), "debug leaked {secret}");
        }
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(ANTIGRAVITY.endpoint().provider, "antigravity");
        assert_eq!(
            ANTIGRAVITY.credential_lane().credential_id("antigravity"),
            ANTIGRAVITY.endpoint().credential_id()
        );
        assert_eq!(ANTIGRAVITY.credential_lane().source, LimitSource::Oauth);
    }
}
