//! The provider registry: one self-contained module per quota provider.
//!
//! Ports `mapClaudeUsageToProvider` (`providers/claude/limits.js`), the Codex
//! rate-limit normalization (`providers/codex/limits.js`) and the first API-key
//! providers (`zai`, `zaiteam`, `deepseek`, `openrouter`). Only the providers in
//! `REGISTERED` are probed (spec §2.1.1); a module may exist ahead of its
//! registry entry, so adding one is a new module and one registry entry — no
//! `match` grows anywhere else.
//!
//! A mapper takes an already-fetched payload. It performs no IO, holds no
//! credentials and cannot start a probe, which is what keeps the mapping layer
//! testable against recorded fixtures.

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::provider::{LimitSource, LimitsProvider};
use super::runtime::ProbeDeadline;
use super::status::LimitStatus;
use super::store::Attempt;
use super::transport::{
    HttpRequest, LimitsTransport, ProbeEndpoint, ProbeResponse, TransportFailure,
};
use super::window::{Window, WindowMetric, parse_instant_ms};
use crate::credentials::{CredentialError, stable_credential_id};

pub mod alibaba;
pub mod antigravity;
pub mod claude;
pub mod cline;
pub mod codex;
pub mod commandcode;
pub mod copilot;
pub mod cursor;
pub mod deepseek;
pub mod devin;
pub mod factory;
pub mod grok;
pub mod hark;
pub mod kimi;
pub mod kiro;
pub mod manus;
pub mod mimo;
pub mod minimax;
pub mod mistral;
pub mod muse;
pub mod notion;
pub mod ollama;
pub mod opencode;
pub mod opendesign;
pub mod openrouter;
pub mod qoder;
pub mod stepfun;
pub mod thirdparty;
pub mod trae;
pub mod typesafe;
pub mod volcengine;
pub mod workbuddy;
pub mod zai;
pub mod zaiteam;
pub mod zed;

pub use alibaba::AlibabaProvider;
pub use antigravity::AntigravityProvider;
pub use claude::ClaudeProvider;
pub use cline::ClineProvider;
pub use codex::CodexProvider;
pub use commandcode::CommandcodeProvider;
pub use copilot::CopilotProvider;
pub use cursor::CursorProvider;
pub use deepseek::DeepSeekProvider;
pub use devin::DevinProvider;
pub use factory::FactoryProvider;
pub use grok::GrokProvider;
pub use hark::HarkProvider;
pub use kimi::KimiProvider;
pub use kiro::KiroProvider;
pub use manus::ManusProvider;
pub use mimo::MimoProvider;
pub use minimax::MinimaxProvider;
pub use mistral::MistralProvider;
pub use muse::MuseProvider;
pub use notion::NotionProvider;
pub use ollama::OllamaProvider;
pub use opencode::OpenCodeProvider;
pub use opendesign::OpendesignProvider;
pub use openrouter::OpenRouterProvider;
pub use qoder::QoderProvider;
pub use stepfun::StepfunProvider;
pub use thirdparty::ThirdPartyProvider;
pub use trae::TraeProvider;
pub use typesafe::TypesafeProvider;
pub use volcengine::VolcengineProvider;
pub use workbuddy::WorkbuddyProvider;
pub use zai::ZaiProvider;
pub use zaiteam::ZaiTeamProvider;
pub use zed::ZedProvider;

/// The credential surface a provider reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CredentialLane {
    /// Lane name. Namespaced by the provider id, it becomes the keyring
    /// credential id, derived exactly as [`ProbeEndpoint::credential_id`] does.
    pub id: &'static str,
    pub source: LimitSource,
    /// When set, the credential id is derived from this logical name alone,
    /// rather than from `{provider}-{id}`. Used by lanes whose keyring entry
    /// predates, or is shared across, a provider's own namespace.
    pub logical_id: Option<&'static str>,
}

impl CredentialLane {
    /// An OAuth lane: the credential id is derived from `{provider}-oauth`.
    pub const fn oauth(id: &'static str) -> Self {
        Self {
            id,
            source: LimitSource::Oauth,
            logical_id: None,
        }
    }

    /// A fixed lane whose credential id derives from `logical_id` alone.
    pub const fn fixed(id: &'static str, source: LimitSource, logical_id: &'static str) -> Self {
        Self {
            id,
            source,
            logical_id: Some(logical_id),
        }
    }

    /// The credential id this lane reads.
    pub fn credential_id(&self, provider: &str) -> String {
        match self.logical_id {
            Some(logical) => stable_credential_id(logical),
            None => stable_credential_id(&format!("{provider}-{}", self.id)),
        }
    }
}

/// A borrowed visitor over a provider's credentials, in the order requested.
pub type SecretVisitor<'a> = &'a mut dyn FnMut(&[Option<&[u8]>]);

/// The credential reads a provider needs during a probe.
///
/// Object-safe on purpose: a [`ProbeContext`] holds it as a `&dyn`, so a
/// provider can be given a test reader without any generic pollution. Secrets
/// stay borrowed inside [`CredentialReader::with_secrets`] and are zeroed when
/// the callback returns; they are never collected into owned buffers here.
pub trait CredentialReader {
    /// Read `ids` and hand them to `f` in the same order.
    ///
    /// Both the slice and each element are borrowed only for the callback's
    /// duration. `None` marks a credential that is not configured. The reader
    /// must zero every secret as soon as `f` returns.
    fn with_secrets(&self, ids: &[String], f: SecretVisitor<'_>) -> Result<(), CredentialError>;

    /// Whether a credential is configured, without surfacing its bytes.
    fn has_credential(&self, id: &str) -> bool;

    /// Store a secret for `id`.
    fn update_secret(&self, id: &str, secret: &[u8]) -> Result<(), CredentialError>;
}

/// Provider-scoped settings a probe may consult.
///
/// These are non-secret by construction: a secret never reaches here, only the
/// region/billing knobs a provider needs and the clock a probe should stamp.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderProbeSettings {
    pub zai_api_region: String,
    pub minimax_api_region: String,
    pub minimax_billing_mode: String,
    pub volcengine_region: String,
    pub volcengine_agent_region: String,
    /// Qoder's console: `global` (`qoder.com`) or `cn` (`qoder.com.cn`). The two
    /// are separate quota pools, and a cookie belongs to exactly one.
    pub qoder_site: String,
    /// Alibaba's console variant: `cn`, `intl`, `cn-personal`, `intl-personal`.
    /// Each binds a host, a gateway action and a window shape together.
    pub alibaba_variant: String,
    /// The instant the probe is stamped with, in epoch milliseconds.
    pub now_ms: i64,
    /// Whether this probe is a developer's `--probe-live`, which may do more.
    pub is_live_probe: bool,
}

/// Everything a probe needs, passed by reference so nothing is owned twice.
pub struct ProbeContext<'a> {
    pub credentials: &'a dyn CredentialReader,
    pub transport: &'a dyn LimitsTransport,
    pub deadline: ProbeDeadline,
    pub cancel: &'a std::sync::atomic::AtomicBool,
    pub settings: &'a ProviderProbeSettings,
    pub meta: &'a ProviderMeta,
}

impl ProbeContext<'_> {
    /// Whether the caller has asked the probe to stop.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The instant to report: the provider's meta, else the settings clock.
    pub fn effective_now_ms(&self) -> i64 {
        match self.meta.updated_at.as_deref().and_then(parse_instant_ms) {
            Some(instant) => instant,
            None => self.settings.now_ms,
        }
    }

    /// An RFC 3339 instant for a fresh row: `meta.updated_at`, else `now_ms`.
    pub fn updated_at_iso(&self) -> String {
        if let Some(updated_at) = self.meta.updated_at.as_deref() {
            return updated_at.to_owned();
        }
        chrono::DateTime::from_timestamp_millis(self.settings.now_ms)
            .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_default()
    }
}

/// One recorded probe response, used to exercise a provider without a network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderFixture {
    pub name: &'static str,
    pub status: u16,
    pub body: &'static str,
}

/// A quota provider.
pub trait LimitProvider: Send + Sync {
    /// Catalog id, matching `assets/catalog.json`.
    fn id(&self) -> &'static str;

    /// The credential lane this provider reads.
    fn credential_lane(&self) -> CredentialLane;

    /// What to fetch.
    fn endpoint(&self) -> ProbeEndpoint;

    /// The one authenticated GET. The transport is injected so a test can prove
    /// no request is made.
    fn probe(
        &self,
        transport: &dyn LimitsTransport,
        token: &str,
        deadline: std::time::Duration,
    ) -> Result<ProbeResponse, TransportFailure> {
        transport.fetch(&self.endpoint(), token, deadline)
    }

    /// Map a payload to a row, or `None` when it carries no recognizable window.
    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt>;

    /// Success and error recordings for this provider.
    fn fixtures(&self) -> &'static [ProviderFixture];

    /// The credential ids this provider reads.
    fn credential_ids(&self) -> Vec<String> {
        vec![self.credential_lane().credential_id(self.id())]
    }

    /// Probe every account this provider serves.
    ///
    /// The default handles the single-credential OAuth lane: read the one
    /// credential, request its endpoint, map a 2xx body, and otherwise report
    /// the failure the same way the collector always has. A provider with more
    /// accounts or other lanes overrides this.
    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let provider = self.id();
        let credential_id = lane.credential_id(provider);
        if ctx.is_cancelled() {
            return vec![failure(
                provider,
                LimitStatus::Unavailable,
                lane.source,
                ctx.meta,
            )];
        }
        let mut attempt: Option<Attempt> = None;
        let read = ctx
            .credentials
            .with_secrets(&[credential_id], &mut |secrets: &[Option<&[u8]>]| {
                let Some(secret) = secrets.first().and_then(|secret| *secret) else {
                    return;
                };
                if secret.is_empty() {
                    return;
                }
                // A token that is not UTF-8 is not a bearer token.
                let Ok(token) = std::str::from_utf8(secret) else {
                    attempt = Some(failure(
                        provider,
                        LimitStatus::Unavailable,
                        lane.source,
                        ctx.meta,
                    ));
                    return;
                };
                let endpoint = self.endpoint();
                let request = HttpRequest::get(provider, endpoint.url)
                    .with_header("authorization", format!("Bearer {token}"))
                    .with_header("accept", "application/json");
                attempt = Some(
                    match ctx.transport.request(&request, ctx.deadline.deadline()) {
                        Ok(response) if response.is_success() => {
                            let payload: Value =
                                serde_json::from_str(&response.body).unwrap_or(Value::Null);
                            self.normalize(&payload, ctx.meta).unwrap_or_else(|| {
                                failure(provider, LimitStatus::Unavailable, lane.source, ctx.meta)
                            })
                        }
                        Ok(response) => {
                            failure(provider, response.failure_status(), lane.source, ctx.meta)
                        }
                        Err(TransportFailure::Timeout) => {
                            failure(provider, LimitStatus::Timeout, lane.source, ctx.meta)
                        }
                        Err(TransportFailure::Unreachable | TransportFailure::Cancelled) => {
                            failure(provider, LimitStatus::Unavailable, lane.source, ctx.meta)
                        }
                    },
                );
            });
        let status = match read {
            Ok(()) => match attempt {
                Some(attempt) => return vec![attempt],
                // No error, no attempt: the credential is simply absent.
                None => LimitStatus::NotConfigured,
            },
            Err(CredentialError::Unavailable) => LimitStatus::Unavailable,
            Err(CredentialError::TimedOut | CredentialError::Busy) => LimitStatus::Timeout,
            Err(CredentialError::Closed | CredentialError::WorkerPanicked) => LimitStatus::Error,
            Err(_) => LimitStatus::NotConfigured,
        };
        vec![failure(provider, status, lane.source, ctx.meta)]
    }
}

/// The providers this build registers, in upstream catalog order.
pub struct ProviderRegistry {
    providers: &'static [&'static dyn LimitProvider],
}

static REGISTERED: [&'static dyn LimitProvider; 35] = [
    &claude::CLAUDE,
    &codex::CODEX,
    &opencode::OPENCODE,
    &cursor::CURSOR,
    &antigravity::ANTIGRAVITY,
    &cline::CLINE,
    &factory::FACTORY,
    &kimi::KIMI,
    &grok::GROK,
    &copilot::COPILOT,
    &zed::ZED,
    &commandcode::COMMANDCODE,
    &mimo::MIMO,
    &muse::MUSE,
    &zai::ZAI,
    &zaiteam::ZAI_TEAM,
    &kiro::KIRO,
    &workbuddy::WORKBUDDY,
    &qoder::QODER,
    &deepseek::DEEPSEEK,
    &devin::DEVIN,
    &minimax::MINIMAX,
    &mistral::MISTRAL,
    &typesafe::TYPESAFE,
    &openrouter::OPENROUTER,
    &volcengine::VOLCENGINE,
    &ollama::OLLAMA,
    &trae::TRAE,
    &alibaba::ALIBABA,
    &stepfun::STEPFUN,
    &notion::NOTION,
    &manus::MANUS,
    &hark::HARK,
    &opendesign::OPENDESIGN,
    &thirdparty::THIRDPARTY,
];
static REGISTRY: ProviderRegistry = ProviderRegistry {
    providers: &REGISTERED,
};

impl ProviderRegistry {
    pub fn registry() -> &'static ProviderRegistry {
        &REGISTRY
    }

    pub fn all(&self) -> &[&'static dyn LimitProvider] {
        self.providers
    }

    pub fn ids(&self) -> Vec<&'static str> {
        self.providers
            .iter()
            .map(|provider| provider.id())
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<&'static dyn LimitProvider> {
        self.providers
            .iter()
            .copied()
            .find(|provider| provider.id() == id)
    }
}

/// Identity and provenance for one probe result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderMeta {
    pub account_key: String,
    pub account_label: String,
    pub account_name: String,
    pub account_email: String,
    pub plan_label: String,
    pub source: Option<LimitSource>,
    pub updated_at: Option<String>,
}

impl ProviderMeta {
    /// Merge this metadata into a row.
    ///
    /// An empty field in `self` means "not supplied", never "erase": a provider
    /// that filled an identity or label from its own payload keeps it when the
    /// caller passes `ProviderMeta::default()`. The source and the instant are
    /// applied only when the meta actually carries one.
    pub(crate) fn apply(&self, mut row: LimitsProvider) -> LimitsProvider {
        if !self.account_key.is_empty() {
            row.account_key = self.account_key.clone();
        }
        if !self.account_label.is_empty() {
            row.account_label = self.account_label.clone();
        }
        if !self.account_name.is_empty() {
            row.account_name = self.account_name.clone();
        }
        if !self.account_email.is_empty() {
            row.account_email = self.account_email.clone();
        }
        if !self.plan_label.is_empty() {
            row.plan_label = self.plan_label.clone();
        }
        if let Some(source) = self.source {
            row.source = source;
        }
        // The meta's instant wins when present; otherwise a provider-set stamp
        // is kept rather than blanked.
        if self.updated_at.is_some() {
            row.updated_at = self.updated_at.clone();
        }
        row
    }
}

// Shared helpers below are used by the provider modules rather than by the two
// OAuth lanes alone; `allow(dead_code)` keeps `-D warnings` green for the ones a
// future provider will need before it is wired.

/// A stable, non-reversible fingerprint of key parts.
///
/// Each part is hashed followed by a `\0`, so `["ab", "c"]` and `["a", "bc"]`
/// produce different digests. The result is safe to log or use as an account
/// key: it never exposes the input.
#[allow(dead_code)]
pub(crate) fn hash_key(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!("sha256:{}", hex(hasher.finalize()))
}

/// Lowercase hex SHA-256 of `bytes`.
#[allow(dead_code)]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(hasher.finalize())
}

/// Lowercase hex of a digest's bytes, taken by value so any `IntoIterator`
/// digest output works regardless of the `sha2` minor version's array type.
fn hex(bytes: impl IntoIterator<Item = u8>) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// HMAC-SHA256 (RFC 2104), keyed and message bytes in, 32 bytes out.
#[allow(dead_code)]
pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        let mut hasher = Sha256::new();
        hasher.update(key);
        block.copy_from_slice(&hasher.finalize());
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36_u8; BLOCK];
    let mut outer_pad = [0x5c_u8; BLOCK];
    for index in 0..BLOCK {
        inner_pad[index] ^= block[index];
        outer_pad[index] ^= block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(msg);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let mut out = [0_u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

/// HMAC-SHA256 as lowercase hex.
#[allow(dead_code)]
pub(crate) fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    hex(hmac_sha256(key, msg))
}

/// Decode unpadded, URL-safe base64 (`-`/`_` alphabet, `=` tolerated).
#[allow(dead_code)]
pub(crate) fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        Some(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        })
    }
    let trimmed = input.trim_end_matches('=');
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut buffer = 0_u32;
    let mut bits = 0_u32;
    for &byte in bytes {
        let sextet = value(byte)?;
        buffer = (buffer << 6) | u32::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// Trim surrounding space and one matching pair of quotes.
#[allow(dead_code)]
pub(crate) fn clean_secret(value: &str) -> String {
    let trimmed = value.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(trimmed);
    unquoted.trim().to_owned()
}

/// A JSON timestamp to an RFC 3339 UTC instant.
///
/// Numbers under 20_000_000_000 are seconds, otherwise milliseconds. Strings
/// are parsed as RFC 3339 and re-emitted in UTC so spelling differences vanish.
#[allow(dead_code)]
pub(crate) fn to_iso_timestamp(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => {
            let raw = number.as_f64()?;
            if !raw.is_finite() {
                return None;
            }
            let millis = if raw.abs() < 20_000_000_000.0 {
                raw * 1000.0
            } else {
                raw
            };
            chrono::DateTime::from_timestamp_millis(millis as i64)
                .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        }
        Value::String(text) => {
            chrono::DateTime::parse_from_rfc3339(text.trim())
                .ok()
                .map(|instant| {
                    instant
                        .with_timezone(&chrono::Utc)
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                })
        }
        _ => None,
    }
}

/// The status a non-success HTTP response maps to.
#[allow(dead_code)]
pub(crate) fn status_for_http(status: u16) -> LimitStatus {
    match status {
        401 | 403 => LimitStatus::Unauthorized,
        429 => LimitStatus::SourceRateLimited,
        _ => LimitStatus::Unavailable,
    }
}

/// The status a transport failure maps to, for providers that build their own
/// requests rather than going through [`LimitProvider::probe`].
pub(crate) fn transport_status(failure: TransportFailure) -> LimitStatus {
    match failure {
        TransportFailure::Timeout => LimitStatus::Timeout,
        TransportFailure::Unreachable | TransportFailure::Cancelled => LimitStatus::Unavailable,
    }
}

/// The status a credential read failure maps to.
///
/// A missing entry is reported by the provider as `notConfigured` before this is
/// reached; every other failure is a real problem and must not be reported as
/// one.
pub(crate) fn credential_error_status(error: CredentialError) -> LimitStatus {
    match error {
        CredentialError::Unavailable => LimitStatus::Unavailable,
        CredentialError::TimedOut | CredentialError::Busy => LimitStatus::Timeout,
        CredentialError::Closed | CredentialError::WorkerPanicked => LimitStatus::Error,
        _ => LimitStatus::NotConfigured,
    }
}

/// Round a percentage to three decimals and clamp to 0..100.
#[allow(dead_code)]
pub(crate) fn percent_round3(value: f64) -> f64 {
    (value.clamp(0.0, 100.0) * 1000.0).round() / 1000.0
}

/// A finite JSON number, or a finite non-empty numeric string.
#[allow(dead_code)]
pub(crate) fn number_or_null(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|found| found.is_finite()),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|found| found.is_finite())
        }
        _ => None,
    }
}

/// Read the first present alias. An explicit `null` is skipped, matching
/// `valueFromAliases`.
pub(crate) fn alias<'a>(value: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let object = value.as_object()?;
    names
        .iter()
        .find_map(|name| object.get(*name).filter(|found| !found.is_null()))
}

pub(crate) fn number(value: &Value, names: &[&str]) -> Option<f64> {
    match alias(value, names)? {
        Value::Number(number) => number.as_f64(),
        // The reference accepts numeric strings only where it calls `Number()`;
        // the wire sends numbers, so a string here is not coerced.
        _ => None,
    }
}

pub(crate) fn text(value: &Value, names: &[&str]) -> Option<String> {
    alias(value, names)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|found| !found.trim().is_empty())
}

/// `percentFromWindow`: an explicit percentage wins, else derive it from
/// `used`/`limit`, and clamp to 0..100 either way.
pub(crate) fn percent_from(value: &Value, used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    if let Some(explicit) = number(
        value,
        &["usedPercent", "used_percent", "utilization", "percent"],
    ) {
        return explicit.is_finite().then(|| explicit.clamp(0.0, 100.0));
    }
    match (used, limit) {
        (Some(used), Some(limit)) if limit > 0.0 && used.is_finite() && limit.is_finite() => {
            Some((used / limit * 100.0).clamp(0.0, 100.0))
        }
        _ => None,
    }
}

/// Keep only instants the reference would accept: RFC 3339, and nothing else.
pub(crate) fn normalise_instant(value: &str) -> Option<String> {
    parse_instant_ms(value).map(|_| value.trim().to_owned())
}

/// Claude's usage payload, mapped.
pub fn claude_from_usage(usage: &Value, meta: &ProviderMeta) -> Option<Attempt> {
    claude::from_usage(usage, meta)
}

/// Codex's rate-limit payload, mapped.
pub fn codex_from_rate_limits(payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
    codex::from_rate_limits(payload, meta)
}

/// A row that carries no windows, for a probe that failed before mapping.
pub(crate) fn failure(
    provider: &str,
    status: LimitStatus,
    source: LimitSource,
    meta: &ProviderMeta,
) -> Attempt {
    let row = LimitsProvider::new(provider, status, source);
    Attempt::new(meta.apply(row))
}

/// The UTF-8 text of one borrowed secret, trimmed, or `None`.
///
/// A secret that is not UTF-8 is not a token; an empty one was never configured.
/// Nothing is copied out of the borrow beyond this owned string, and no caller
/// logs it.
#[allow(dead_code)]
pub(crate) fn secret_text(secret: Option<&[u8]>) -> Option<String> {
    let secret = secret.filter(|bytes| !bytes.is_empty())?;
    std::str::from_utf8(secret)
        .ok()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Read a provider's credentials and run `probe` with them in the same order.
///
/// This is the shape every lane overrides `probe_accounts` with: it keeps the
/// secret borrowed for the duration of `probe`, maps a read failure onto the
/// shared status vocabulary, and reports `notConfigured` when the provider
/// produced no row at all — never a request with an empty token.
#[allow(dead_code)]
pub(crate) fn probe_with_credentials(
    ctx: &ProbeContext<'_>,
    provider: &'static str,
    lane: CredentialLane,
    ids: &[String],
    mut probe: impl FnMut(&[Option<&[u8]>]) -> Attempt,
) -> Attempt {
    if ctx.is_cancelled() {
        return failure(provider, LimitStatus::Unavailable, lane.source, ctx.meta);
    }
    let mut attempt: Option<Attempt> = None;
    let read = ctx
        .credentials
        .with_secrets(ids, &mut |secrets: &[Option<&[u8]>]| {
            attempt = Some(probe(secrets));
        });
    match read {
        Ok(()) => attempt.unwrap_or_else(|| {
            failure(provider, LimitStatus::NotConfigured, lane.source, ctx.meta)
        }),
        Err(error) => failure(
            provider,
            credential_error_status(error),
            lane.source,
            ctx.meta,
        ),
    }
}

/// Whether a JSON value names a frozen empty object rather than a payload.
#[allow(dead_code)]
pub(crate) fn is_empty_object(value: &Value) -> bool {
    value.as_object().is_some_and(|object| object.is_empty())
}

/// `(1 - remaining) * 100`, clamped, from a 0..=1 fraction.
#[allow(dead_code)]
pub(crate) fn percent_used_from_remaining(remaining: Option<f64>) -> Option<f64> {
    remaining.map(|fraction| percent_round3((1.0 - fraction.clamp(0.0, 1.0)) * 100.0))
}

/// A JSON number or a numeric string, as `f64`.
///
/// The reference's `numberOrNull` accepts both; several of the new lanes send
/// counters as decimal strings.
#[allow(dead_code)]
pub(crate) fn number_or_text(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|found| found.is_finite()),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|found| found.is_finite())
        }
        _ => None,
    }
}

/// A date-only or RFC 3339 string as an RFC 3339 instant.
///
/// `2026-12-01` is midnight UTC. Anything else must already parse as RFC 3339.
#[allow(dead_code)]
pub(crate) fn date_or_instant(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let midnight = date.and_hms_opt(0, 0, 0)?;
        return Some(
            chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(midnight, chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        );
    }
    normalise_instant(trimmed)
}

/// Money windows are not produced for either provider, but the metric field is
/// part of the wire contract and is exercised by tests.
pub fn is_spend(window: &Window) -> bool {
    window.metric == Some(WindowMetric::Spend)
}

/// One `name=value` pair from a pasted cookie header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookiePair {
    pub name: String,
    pub value: String,
}

/// Whether `text` contains a control character.
///
/// A cookie value may not; a pasted header that does is a mangled copy rather
/// than a session, and forwarding it would build an invalid request header.
pub(crate) fn has_control_characters(text: &str) -> bool {
    text.chars().any(|character| {
        let code = character as u32;
        code < 0x20 || code == 0x7f
    })
}

/// Whether `name` is an RFC 6265 cookie name token.
fn is_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Whether `value` is an RFC 6265 cookie-octet string.
fn is_cookie_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e))
}

/// Split a pasted header into validated cookie pairs.
///
/// Accepts a bare `name=value; name=value` header or a leading `Cookie:` label.
/// A pair that is not a valid name/value, or a value carrying control
/// characters, rejects the whole header: a partially-parsed cookie jar would
/// forward a session the user did not paste. An empty header yields no pairs.
pub(crate) fn cookie_pairs(value: &str) -> Vec<CookiePair> {
    let cleaned = clean_secret(value);
    let header = cleaned
        .strip_prefix("Cookie:")
        .or_else(|| cleaned.strip_prefix("cookie:"))
        .map(str::trim)
        .unwrap_or(cleaned.as_str());
    if header.is_empty() || has_control_characters(header) {
        return Vec::new();
    }
    let mut pairs = Vec::new();
    for part in header.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((name, value)) = part.split_once('=') else {
            return Vec::new();
        };
        let (name, value) = (name.trim(), value.trim());
        if !is_cookie_name(name) || !is_cookie_value(value) {
            return Vec::new();
        }
        pairs.push(CookiePair {
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }
    pairs
}

/// Rebuild a header from only the named cookies, preserving their spelling.
///
/// The names are matched case-insensitively (browsers differ), and a header that
/// carries none of them yields an empty string — which a lane reads as "this is
/// not a session for me", never as a partial one.
pub(crate) fn filter_cookie_header(
    value: &str,
    names: &[&str],
    require_any: &[&str],
) -> Vec<CookiePair> {
    let pairs = cookie_pairs(value);
    let keep = pairs
        .iter()
        .filter(|pair| {
            names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&pair.name))
        })
        .cloned()
        .collect::<Vec<_>>();
    if !require_any.is_empty()
        && !pairs.iter().any(|pair| {
            require_any
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&pair.name))
        })
    {
        return Vec::new();
    }
    keep
}

/// Join cookie pairs into a header value.
pub(crate) fn cookie_header(pairs: &[CookiePair]) -> String {
    pairs
        .iter()
        .map(|pair| format!("{}={}", pair.name, pair.value))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The value of the first cookie named `name`, matched case-insensitively.
pub(crate) fn cookie_value<'a>(pairs: &'a [CookiePair], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|pair| pair.name.eq_ignore_ascii_case(name))
        .map(|pair| pair.value.as_str())
}

/// Trim surrounding space and one matching pair of quotes, then reject CR/LF.
///
/// A value that goes into a request header must not carry a line break: a bare
/// CR/LF in a header value is a header-injection primitive, so a credential with
/// one is refused outright rather than cleaned.
pub(crate) fn header_safe_secret(value: &str) -> String {
    // Check the raw text before trimming: a trailing newline would otherwise be
    // stripped by `clean_secret` and slip through as a clean token.
    if value.contains(['\r', '\n']) {
        return String::new();
    }
    clean_secret(value)
}

/// The RFC 3339 form of a provider timestamp, or `None`.
///
/// Accepts an epoch number (seconds or milliseconds, by magnitude), an epoch
/// numeric string, or an RFC 3339 string. This is the shape several of the new
/// web lanes send, and it differs from [`to_iso_timestamp`] only in accepting a
/// numeric string, which those lanes use.
pub(crate) fn instant_from_value(value: &Value) -> Option<String> {
    // A non-positive epoch is not a date: it is the wire's "no reset".
    if let Some(seconds) = value.as_f64()
        && seconds <= 0.0
    {
        return None;
    }
    match value {
        Value::Number(_) => to_iso_timestamp(value),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(seconds) = trimmed.parse::<f64>()
                && seconds.is_finite()
            {
                return to_iso_timestamp(&serde_json::json!(seconds));
            }
            to_iso_timestamp(value)
        }
        _ => None,
    }
}

/// A row for a lane this build cannot run, with the reason in `detail` free
/// text is deliberately *not* used for that; the status alone says it.
///
/// Kept as a helper so every new lane reports the same way: `Unsupported` with
/// no windows, and no request made.
#[allow(dead_code)]
pub(crate) fn unsupported(provider: &str, source: LimitSource, meta: &ProviderMeta) -> Attempt {
    failure(provider, LimitStatus::Unsupported, source, meta)
}

#[cfg(test)]
pub(crate) mod testkit {
    //! Shared test doubles for the API-key provider unit tests.
    //!
    //! No test here reaches a network or a keyring: secrets live in memory and
    //! responses are replayed from a [`RecordedTransport`].

    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;

    use crate::credentials::{CredentialError, stable_credential_id};
    use crate::limits::runtime::ProbeDeadline;
    use crate::limits::transport::RecordedTransport;

    use super::{
        CredentialReader, ProbeContext, ProviderMeta, ProviderProbeSettings, SecretVisitor,
    };

    /// An in-memory [`CredentialReader`] keyed by logical credential id.
    #[derive(Default)]
    pub(crate) struct StaticCredentials {
        secrets: BTreeMap<String, Vec<u8>>,
    }

    impl StaticCredentials {
        pub(crate) fn new(entries: &[(&str, &str)]) -> Self {
            let owned = entries
                .iter()
                .map(|(id, value)| ((*id).to_owned(), (*value).to_owned()))
                .collect();
            Self::from_owned(owned)
        }

        /// The same store built from owned strings, so a test can build a value
        /// at run time (a serialized profile map, say).
        pub(crate) fn from_owned(entries: Vec<(String, String)>) -> Self {
            let mut secrets = BTreeMap::new();
            for (id, value) in entries {
                secrets.insert(stable_credential_id(&id), value.into_bytes());
            }
            Self { secrets }
        }
    }

    impl CredentialReader for StaticCredentials {
        fn with_secrets(
            &self,
            ids: &[String],
            f: SecretVisitor<'_>,
        ) -> Result<(), CredentialError> {
            let mut buffer: Vec<Option<&[u8]>> = Vec::with_capacity(ids.len());
            for id in ids {
                buffer.push(self.secrets.get(id).map(Vec::as_slice));
            }
            f(&buffer);
            Ok(())
        }

        fn has_credential(&self, id: &str) -> bool {
            self.secrets
                .get(id)
                .is_some_and(|secret| !secret.is_empty())
        }

        fn update_secret(&self, _id: &str, _secret: &[u8]) -> Result<(), CredentialError> {
            Ok(())
        }
    }

    /// A probe context assembled from an in-memory credential store and a
    /// recorded transport.
    pub(crate) struct Harness {
        pub(crate) credentials: StaticCredentials,
        pub(crate) transport: RecordedTransport,
        pub(crate) settings: ProviderProbeSettings,
        pub(crate) cancel: AtomicBool,
        pub(crate) meta: ProviderMeta,
        pub(crate) deadline: ProbeDeadline,
    }

    impl Harness {
        pub(crate) fn new(entries: &[(&str, &str)], responses: Vec<(u16, String)>) -> Self {
            Self {
                credentials: StaticCredentials::new(entries),
                transport: RecordedTransport::new(responses),
                settings: ProviderProbeSettings::default(),
                cancel: AtomicBool::new(false),
                meta: ProviderMeta::default(),
                deadline: ProbeDeadline::new(5_000).expect("deadline"),
            }
        }

        /// A harness whose secrets are built at run time.
        pub(crate) fn owned(entries: Vec<(&str, &str)>, responses: Vec<(u16, String)>) -> Self {
            Self {
                credentials: StaticCredentials::from_owned(
                    entries
                        .into_iter()
                        .map(|(id, value)| (id.to_owned(), value.to_owned()))
                        .collect(),
                ),
                transport: RecordedTransport::new(responses),
                settings: ProviderProbeSettings::default(),
                cancel: AtomicBool::new(false),
                meta: ProviderMeta::default(),
                deadline: ProbeDeadline::new(5_000).expect("deadline"),
            }
        }

        pub(crate) fn context(&self) -> ProbeContext<'_> {
            ProbeContext {
                credentials: &self.credentials,
                transport: &self.transport,
                deadline: self.deadline,
                cancel: &self.cancel,
                settings: &self.settings,
                meta: &self.meta,
            }
        }
    }
}

#[cfg(test)]
mod tests;
