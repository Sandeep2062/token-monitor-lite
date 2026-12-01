//! Mistral quota provider.
//!
//! Ports `fetchMistralLimits` (`providers/mistral/limits.js`) for the web-session
//! lane: the subscription budget scraped from the Next.js Flight stream, the
//! billing credits balance, and the Vibe usage fallback. The cookie comes from
//! the keyring or not at all (spec §3); a configured cookie never falls back to
//! another account.
//!
//! These responses expose no verified cross-device account id, and a session
//! cookie rotates, so `account_key` is always empty: a cookie must never become a
//! stable account identity.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta,
    credential_error_status, percent_round3, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind, WindowMetric};

/// The admin origin that serves the subscription page and the credit balance.
const ADMIN: &str = "https://admin.mistral.ai";
/// The console Vibe usage endpoint, used only as a fallback.
const VIBE_URL: &str = "https://console.mistral.ai/api-ui/trpc/billing.vibeUsage?batch=1&input=%7B%220%22%3A%7B%22json%22%3Anull%2C%22meta%22%3A%7B%22values%22%3A%5B%22undefined%22%5D%2C%22v%22%3A1%7D%7D%7D";

/// The browser agent several web-session providers need; see
/// `shared/browserUserAgent.js`. Kept local so this module stands alone.
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

/// The subscription endpoint, used by the trait's single-request default.
const MISTRAL_SUBSCRIPTION_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "mistral",
    url: "https://admin.mistral.ai/subscription",
    credential: "providers/mistral/cookie",
};

/// The largest payload length a Flight record may declare (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"self.__next_f.push([1,"1:{\"budget\":{\"api_budget\":{\"usage_percentage\":25,\"initial_budget\":100,\"currency\":\"USD\",\"reset_at\":\"2026-12-01T00:00:00Z\"},\"vibe_budget\":{\"usage_percentage\":40,\"initial_budget\":50,\"currency\":\"USD\"}}}"])"#,
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "rate-limited",
        status: 429,
        body: "{}",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "not html",
    },
];

#[derive(Clone, Copy, Debug, Default)]
pub struct MistralProvider;

pub static MISTRAL: MistralProvider = MistralProvider;

impl LimitProvider for MistralProvider {
    fn id(&self) -> &'static str {
        "mistral"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/mistral/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        MISTRAL_SUBSCRIPTION_ENDPOINT
    }

    /// The subscription payload is HTML, not JSON, so the generic mapper only
    /// reads it when a caller hands the page in as a string.
    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let html = payload.as_str()?;
        let windows = parse_mistral_subscription(html).ok()?;
        let mut row = LimitsProvider::new("mistral", LimitStatus::Ok, LimitSource::Web);
        row.windows = windows;
        let row = meta.apply(row);
        Some(Attempt::new(with_empty_account_key(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            return vec![mistral_row(ctx, LimitStatus::Unavailable, Vec::new())];
        }
        let credential_id = self.credential_lane().credential_id(self.id());
        let mut attempt: Option<Attempt> = None;
        let read = ctx
            .credentials
            .with_secrets(&[credential_id], &mut |secrets: &[Option<&[u8]>]| {
                let Some(secret) = secrets
                    .first()
                    .copied()
                    .flatten()
                    .filter(|secret| !secret.is_empty())
                else {
                    return;
                };
                let Ok(text) = std::str::from_utf8(secret) else {
                    attempt = Some(mistral_row(ctx, LimitStatus::NotConfigured, Vec::new()));
                    return;
                };
                let cookie = mistral_cookie(text);
                if cookie.is_empty() {
                    attempt = Some(mistral_row(ctx, LimitStatus::NotConfigured, Vec::new()));
                    return;
                }
                attempt = Some(probe_with_cookie(ctx, &cookie));
            });
        match read {
            Ok(()) => match attempt {
                Some(attempt) => vec![attempt],
                None => vec![mistral_row(ctx, LimitStatus::NotConfigured, Vec::new())],
            },
            Err(error) => vec![mistral_row(ctx, credential_error_status(error), Vec::new())],
        }
    }
}

/// A row for one attempt, whose account key is always empty.
fn mistral_row(ctx: &ProbeContext<'_>, status: LimitStatus, windows: Vec<Window>) -> Attempt {
    let mut row = LimitsProvider::new("mistral", status, LimitSource::Web);
    row.updated_at = Some(ctx.updated_at_iso());
    row.windows = windows;
    let row = ctx.meta.apply(row);
    Attempt::new(with_empty_account_key(row))
}

/// A cookie rotates and neither response names a stable account, so the row
/// carries no account identity even when the caller supplied one.
fn with_empty_account_key(mut row: LimitsProvider) -> LimitsProvider {
    row.account_key = String::new();
    row
}

/// Validate and normalize a pasted Mistral cookie.
///
/// Rejects control characters, requires every pair to match the RFC 6265
/// grammar, and requires at least one Ory session pair. An empty result means
/// "not configured", which must make no request.
pub(crate) fn mistral_cookie(input: &str) -> String {
    if has_forbidden_control(input) {
        return String::new();
    }
    let trimmed = input.trim();
    let without_prefix = strip_cookie_prefix(trimmed);
    let pairs: Vec<&str> = without_prefix.split(';').map(str::trim).collect();
    if pairs.iter().any(|pair| !valid_cookie_pair(pair)) {
        return String::new();
    }
    if !pairs.iter().any(|pair| is_ory_session_pair(pair)) {
        return String::new();
    }
    pairs.join("; ")
}

fn has_forbidden_control(value: &str) -> bool {
    value
        .chars()
        .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'))
}

/// Strip one leading, case-insensitive `cookie:` prefix.
fn strip_cookie_prefix(value: &str) -> &str {
    let Some(rest) = strip_prefix_ignore_ascii_case(value, "cookie") else {
        return value;
    };
    let rest = rest.trim_start();
    let Some(rest) = rest.strip_prefix(':') else {
        return value;
    };
    rest.trim_start()
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

fn valid_cookie_pair(pair: &str) -> bool {
    let Some((name, value)) = pair.split_once('=') else {
        return false;
    };
    !name.is_empty() && name.bytes().all(cookie_name_byte) && value.bytes().all(cookie_value_byte)
}

fn cookie_name_byte(byte: u8) -> bool {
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
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
                | b'-'
        )
}

fn cookie_value_byte(byte: u8) -> bool {
    matches!(byte, 0x21)
        || (0x23..=0x2b).contains(&byte)
        || (0x2d..=0x3a).contains(&byte)
        || (0x3c..=0x5b).contains(&byte)
        || (0x5d..=0x7e).contains(&byte)
}

fn is_ory_session_pair(pair: &str) -> bool {
    let Some((name, value)) = pair.split_once('=') else {
        return false;
    };
    let Some(suffix) = name.strip_prefix("ory_session_") else {
        return false;
    };
    !suffix.is_empty() && !value.is_empty()
}

/// A pair that is part of the Ory session: the CSRF token and the session itself.
fn is_auth_cookie_pair(pair: &str) -> bool {
    if pair.starts_with("csrftoken=") {
        return true;
    }
    let Some(rest) = pair.strip_prefix("ory_session_") else {
        return false;
    };
    let Some((suffix, _)) = rest.split_once('=') else {
        return false;
    };
    !suffix.is_empty()
}

/// One authenticated request, classified.
fn fetch_mistral(
    ctx: &ProbeContext<'_>,
    url: &str,
    cookie: &str,
    csrf: Option<&str>,
) -> Result<ProbeResponse, LimitStatus> {
    let accept = if url.ends_with("/subscription") {
        "text/html"
    } else {
        "application/json"
    };
    let mut request = HttpRequest::get("mistral", url)
        .with_header("accept", accept)
        .with_header("accept-language", "en-US,en;q=0.9")
        .with_header("user-agent", BROWSER_USER_AGENT)
        .with_header("cookie", cookie);
    if let Some(csrf) = csrf {
        request = request.with_header("x-csrftoken", csrf);
    }
    match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) if response.is_success() => Ok(response),
        Ok(response) => Err(classify_failure(&response)),
        Err(failure) => Err(transport_status(failure)),
    }
}

/// How a rejected request is classified.
///
/// A Cloudflare challenge arrives as a 403 and is an outage, not a rejected
/// credential; a redirect is a credential problem the browser would have to
/// resolve by signing in again.
fn classify_failure(response: &ProbeResponse) -> LimitStatus {
    if response
        .header("cf-mitigated")
        .is_some_and(|value| value.eq_ignore_ascii_case("challenge"))
    {
        return LimitStatus::Unavailable;
    }
    if (300..400).contains(&response.status) {
        return LimitStatus::Unauthorized;
    }
    status_for_http(response.status)
}

/// Probe the subscription, the credits balance, and the optional Vibe fallback.
fn probe_with_cookie(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let pairs: Vec<&str> = cookie.split("; ").collect();
    let csrf = pairs.iter().find_map(|pair| {
        pair.strip_prefix("csrftoken=")
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    });
    let console_cookie = pairs
        .iter()
        .copied()
        .filter(|pair| is_auth_cookie_pair(pair))
        .collect::<Vec<_>>()
        .join("; ");

    let mut windows: Vec<Window> = Vec::new();
    let mut failures: Vec<LimitStatus> = Vec::new();

    let subscription_url = format!("{ADMIN}/subscription");
    match fetch_mistral(ctx, &subscription_url, cookie, csrf.as_deref()) {
        Ok(response) => match parse_mistral_subscription(&response.body) {
            Ok(mut found) => windows.append(&mut found),
            Err(status) => failures.push(status),
        },
        Err(status) => failures.push(status),
    }

    if ctx.is_cancelled() {
        return mistral_row(ctx, LimitStatus::Unavailable, Vec::new());
    }
    let credits_url = format!("{ADMIN}/api/billing/credits");
    match fetch_mistral(ctx, &credits_url, cookie, csrf.as_deref()) {
        Ok(response) => match serde_json::from_str::<Value>(&response.body) {
            Ok(value) => match parse_mistral_credits(&value) {
                Ok(window) => windows.push(window),
                Err(status) => failures.push(status),
            },
            Err(_) => failures.push(LimitStatus::Unavailable),
        },
        Err(status) => failures.push(status),
    }

    if ctx.is_cancelled() {
        return mistral_row(ctx, LimitStatus::Unavailable, Vec::new());
    }
    let vibe_present = windows
        .iter()
        .any(|window| window.label.as_deref() == Some("Included Vibe Code"));
    if csrf.is_some() && !vibe_present {
        // The console host must not see the unrelated cookies the admin host was
        // given; only the Ory session and the CSRF token travel with this one.
        match fetch_mistral(ctx, VIBE_URL, &console_cookie, csrf.as_deref()) {
            Ok(response) => match serde_json::from_str::<Value>(&response.body) {
                Ok(value) => match parse_mistral_vibe(&value) {
                    Ok(window) => windows.push(window),
                    Err(status) => failures.push(status),
                },
                Err(_) => failures.push(LimitStatus::Unavailable),
            },
            Err(status) => failures.push(status),
        }
    }

    if windows.is_empty() {
        let status = if failures.contains(&LimitStatus::Unauthorized) {
            LimitStatus::Unauthorized
        } else if failures.contains(&LimitStatus::SourceRateLimited) {
            LimitStatus::SourceRateLimited
        } else {
            LimitStatus::Unavailable
        };
        return mistral_row(ctx, status, Vec::new());
    }
    mistral_row(ctx, LimitStatus::Ok, windows)
}

/// A JSON timestamp to an RFC 3339 instant, matching `resetTime`.
pub(crate) fn reset_time(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|instant| {
            instant
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
}

/// One subscription budget, as a window.
fn budget_window(raw: &Value, label: &str) -> Option<Window> {
    let usage_percentage = raw
        .get("usage_percentage")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)?;
    let initial_budget = raw
        .get("initial_budget")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)?;
    // The currency is only a validity gate here; the window carries no currency
    // field of its own.
    let currency = raw
        .get("currency")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_uppercase())
        .unwrap_or_default();
    if currency.len() != 3
        || !currency
            .chars()
            .all(|character| character.is_ascii_uppercase())
    {
        return None;
    }
    let used = initial_budget * usage_percentage / 100.0;
    if !used.is_finite() {
        return None;
    }
    let mut window = Window::new(WindowKind::Billing);
    window.label = Some(label.to_owned());
    window.used = Some(used);
    window.limit = Some(initial_budget);
    window.remaining = Some((initial_budget - used).max(0.0));
    window.used_percent = Some(percent_round3(usage_percentage));
    window.resets_at = raw.get("reset_at").and_then(reset_time);
    window.show_meter = true;
    Some(window)
}

/// The subscription budgets from the Next.js Flight stream.
///
/// The page is not JSON: it carries escaped chunks pushed into
/// `self.__next_f.push`. Each chunk is decoded and walked line by line, skipping
/// the length-prefixed Flight text/binary records whose bodies may look like
/// JSON, then any JSON line is searched for a `budget` object.
pub(crate) fn parse_mistral_subscription(html: &str) -> Result<Vec<Window>, LimitStatus> {
    let mut stream = String::new();
    let mut cursor = 0;
    while let Some(start) = find_marker(html, cursor) {
        let Some(end) = json_end(html, start) else {
            cursor = start + 1;
            continue;
        };
        if let Ok(Value::Array(chunk)) = serde_json::from_str::<Value>(&html[start..end])
            && chunk.first().and_then(Value::as_f64) == Some(1.0)
            && let Some(text) = chunk.get(1).and_then(Value::as_str)
        {
            stream.push_str(text);
        }
        cursor = end;
    }
    parse_flight_stream(&stream)
}

/// Walk the decoded Flight stream, collecting budget windows.
fn parse_flight_stream(stream: &str) -> Result<Vec<Window>, LimitStatus> {
    let bytes = stream.as_bytes();
    let mut matches: Vec<(String, Vec<Window>)> = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let end = bytes[cursor..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| cursor + offset)
            .unwrap_or(bytes.len());
        let line = String::from_utf8_lossy(&bytes[cursor..end]);
        let line = &*line;
        if let Some((_id, rest)) = split_flight_line(line) {
            if starts_with_flight_tag(rest) {
                // Flight text/binary payload lengths are UTF-8 bytes and may
                // contain apparent JSON records; skip the whole payload.
                let (prefix_len, size) =
                    flight_record_prefix(line).ok_or(LimitStatus::Unavailable)?;
                if size > MAX_SAFE_INTEGER {
                    return Err(LimitStatus::Unavailable);
                }
                let next = cursor as u128 + prefix_len as u128 + size as u128;
                if next > bytes.len() as u128 {
                    return Err(LimitStatus::Unavailable);
                }
                cursor = next as usize;
                continue;
            }
            if rest.starts_with('[') || rest.starts_with('{') {
                let value: Value =
                    serde_json::from_str(rest).map_err(|_| LimitStatus::Unavailable)?;
                collect_budgets(&value, &mut matches);
            }
        }
        cursor = end + 1;
    }
    if matches.len() != 1 {
        return Err(LimitStatus::Unavailable);
    }
    Ok(matches
        .into_iter()
        .next()
        .map(|(_, windows)| windows)
        .unwrap_or_default())
}

/// Locate the `self.__next_f.push(` marker and the `[` that follows it.
fn find_marker(html: &str, from: usize) -> Option<usize> {
    const MARKER: &str = "self.__next_f.push(";
    let mut search = from;
    while let Some(offset) = html.get(search..)?.find(MARKER) {
        let after = search + offset + MARKER.len();
        let mut index = after;
        while let Some(character) = html.get(index..).and_then(|rest| rest.chars().next()) {
            if character.is_whitespace() {
                index += character.len_utf8();
            } else {
                break;
            }
        }
        if html.get(index..).is_some_and(|rest| rest.starts_with('[')) {
            return Some(index);
        }
        search = after;
    }
    None
}

/// Find the matching close of a JSON container without evaluating JavaScript.
fn json_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
        } else if byte == b'[' {
            stack.push(b']');
        } else if byte == b'{' {
            stack.push(b'}');
        } else if byte == b']' || byte == b'}' {
            if stack.pop() != Some(byte) {
                return None;
            }
            if stack.is_empty() {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

/// Split a `<hex_id>:<rest>` line, matching `^[0-9a-f]+:([\s\S]*)$`.
fn split_flight_line(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
        index += 1;
    }
    if index == 0 || bytes.get(index) != Some(&b':') {
        return None;
    }
    Some((&line[..index], &line[index + 1..]))
}

/// Whether the body of a Flight row begins a text or binary record.
fn starts_with_flight_tag(rest: &str) -> bool {
    matches!(
        rest.as_bytes().first().copied(),
        Some(
            b'T' | b'A'
                | b'O'
                | b'o'
                | b'U'
                | b'S'
                | b's'
                | b'L'
                | b'l'
                | b'G'
                | b'g'
                | b'M'
                | b'm'
                | b'V'
        )
    )
}

/// Read `<hex>:<tag><hex_len>,` and return the prefix length and payload size.
fn flight_record_prefix(line: &str) -> Option<(usize, u64)> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
        index += 1;
    }
    if index == 0 || bytes.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    let tag = *bytes.get(index)?;
    if !matches!(
        tag,
        b'T' | b'A'
            | b'O'
            | b'o'
            | b'U'
            | b'S'
            | b's'
            | b'L'
            | b'l'
            | b'G'
            | b'g'
            | b'M'
            | b'm'
            | b'V'
    ) {
        return None;
    }
    index += 1;
    let digits_start = index;
    while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
        index += 1;
    }
    if index == digits_start || bytes.get(index) != Some(&b',') {
        return None;
    }
    let size = u64::from_str_radix(&line[digits_start..index], 16).ok()?;
    Some((index + 1, size))
}

/// Walk every nested object for a `budget`, deduplicating identical windows.
fn collect_budgets(root: &Value, matches: &mut Vec<(String, Vec<Window>)>) {
    let mut pending: Vec<&Value> = vec![root];
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(map) => {
                if let Some(budget) = map.get("budget").filter(|budget| is_truthy(budget)) {
                    let found: Vec<Window> = [
                        budget
                            .get("api_budget")
                            .and_then(|raw| budget_window(raw, "Included API")),
                        budget
                            .get("vibe_budget")
                            .and_then(|raw| budget_window(raw, "Included Vibe Code")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    if !found.is_empty()
                        && let Ok(key) = serde_json::to_string(&found)
                        && !matches.iter().any(|(existing, _)| existing == &key)
                    {
                        matches.push((key, found));
                    }
                }
                pending.extend(map.values());
            }
            Value::Array(items) => pending.extend(items.iter()),
            _ => {}
        }
    }
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64().is_some_and(|parsed| parsed != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// The Vibe usage fallback payload, as a window.
pub(crate) fn parse_mistral_vibe(data: &Value) -> Result<Window, LimitStatus> {
    let usage = data
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("result"))
        .and_then(|result| result.get("data"))
        .and_then(|inner| inner.get("json"))
        .ok_or(LimitStatus::Unavailable)?;
    let percentage = usage
        .get("usage_percentage")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
        .ok_or(LimitStatus::Unavailable)?;
    let mut window = Window::new(WindowKind::Billing);
    window.label = Some("Included Vibe Code".to_owned());
    window.used_percent = Some(percent_round3(percentage));
    window.resets_at = usage.get("reset_at").and_then(reset_time);
    window.show_meter = true;
    Ok(window)
}

/// The billing credits balance, as an uncapped credits window.
pub(crate) fn parse_mistral_credits(data: &Value) -> Result<Window, LimitStatus> {
    let wallet = finite_number(data.get("wallet_amount")).ok_or(LimitStatus::Unavailable)?;
    let credit_notes = optional_number(data.get("credit_notes_amount"))?;
    let ongoing_usage = optional_number(data.get("ongoing_usage_balance"))?;
    let currency = data
        .get("currency")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| value.len() == 3 && value.chars().all(|c| c.is_ascii_alphabetic()))
        .ok_or(LimitStatus::Unavailable)?;
    let remaining = wallet + credit_notes - ongoing_usage;
    if !remaining.is_finite() {
        return Err(LimitStatus::Unavailable);
    }
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Balance".to_owned());
    window.remaining = Some(remaining);
    window.currency = Some(currency.to_uppercase());
    window.show_meter = false;
    Ok(window)
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
}

/// A present, non-null optional amount; absent or null means zero.
fn optional_number(value: Option<&Value>) -> Result<f64, LimitStatus> {
    match value {
        None | Some(Value::Null) => Ok(0.0),
        Some(value) => finite_number(Some(value)).ok_or(LimitStatus::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::*;
    use crate::limits::providers::ProviderProbeSettings;
    use crate::limits::providers::testkit::StaticCredentials;
    use crate::limits::runtime::ProbeDeadline;
    use crate::limits::transport::{
        HttpRequest, LimitsTransport, ProbeEndpoint, ProbeResponse, RecordedTransport,
        TransportFailure,
    };

    const COOKIE: &str = "ory_session_abc=xyz";
    const FLIGHT: &str = r#"self.__next_f.push([1,"1:{\"budget\":{\"api_budget\":{\"usage_percentage\":25,\"initial_budget\":100,\"currency\":\"USD\",\"reset_at\":\"2026-12-01T00:00:00Z\"},\"vibe_budget\":{\"usage_percentage\":40,\"initial_budget\":50,\"currency\":\"USD\"}}}"])"#;
    const API_ONLY_FLIGHT: &str = r#"self.__next_f.push([1,"1:{\"budget\":{\"api_budget\":{\"usage_percentage\":30,\"initial_budget\":100,\"currency\":\"USD\"}}}"])"#;
    const CREDITS: &str = r#"{"wallet_amount":12.5,"credit_notes_amount":2.5,"ongoing_usage_balance":1.0,"currency":"usd"}"#;
    const VIBE: &str = r#"[{"result":{"data":{"json":{"usage_percentage":55,"reset_at":"2026-12-05T00:00:00Z"}}}}]"#;

    fn run(transport: &dyn LimitsTransport, cookie: &str, cancelled: bool) -> Vec<Attempt> {
        let credentials = StaticCredentials::new(&[("providers/mistral/cookie", cookie)]);
        let cancel = AtomicBool::new(cancelled);
        let settings = ProviderProbeSettings::default();
        let meta = ProviderMeta::default();
        let deadline = ProbeDeadline::new(5_000).expect("deadline");
        let ctx = ProbeContext {
            credentials: &credentials,
            transport,
            deadline,
            cancel: &cancel,
            settings: &settings,
            meta: &meta,
        };
        MISTRAL.probe_accounts(&ctx)
    }

    fn urls(transport: &RecordedTransport) -> Vec<String> {
        transport
            .recorded_requests()
            .into_iter()
            .map(|(_, url)| url)
            .collect()
    }

    /// A transport that keeps every request so a test can read its headers.
    struct CapturingTransport {
        inner: RecordedTransport,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl CapturingTransport {
        fn new(responses: Vec<(u16, String)>) -> Self {
            Self {
                inner: RecordedTransport::new(responses),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn cookie_header(&self, index: usize) -> Option<String> {
            let requests = self.requests.lock().ok()?;
            let request = requests.get(index)?;
            request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                .map(|(_, value)| value.clone())
        }

        fn debug_requests(&self) -> Vec<String> {
            self.requests
                .lock()
                .map(|requests| {
                    requests
                        .iter()
                        .map(|request| format!("{request:?}"))
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    impl LimitsTransport for CapturingTransport {
        fn fetch(
            &self,
            endpoint: &ProbeEndpoint,
            token: &str,
            deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            self.inner.fetch(endpoint, token, deadline)
        }

        fn request(
            &self,
            request: &HttpRequest,
            deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            if let Ok(mut requests) = self.requests.lock() {
                requests.push(request.clone());
            }
            self.inner.request(request, deadline)
        }
    }

    #[test]
    fn a_valid_page_and_credits_map_every_window() {
        let transport =
            RecordedTransport::new(vec![(200, FLIGHT.to_owned()), (200, CREDITS.to_owned())]);
        let attempts = run(&transport, COOKIE, false);
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Web);
        assert_eq!(row.account_key, "");
        assert_eq!(row.windows.len(), 3);

        let api = &row.windows[0];
        assert_eq!(api.kind, WindowKind::Billing);
        assert_eq!(api.label.as_deref(), Some("Included API"));
        assert_eq!(api.used, Some(25.0));
        assert_eq!(api.limit, Some(100.0));
        assert_eq!(api.remaining, Some(75.0));
        assert_eq!(api.used_percent, Some(25.0));
        assert_eq!(api.resets_at.as_deref(), Some("2026-12-01T00:00:00.000Z"));
        assert!(api.show_meter);

        let vibe = &row.windows[1];
        assert_eq!(vibe.label.as_deref(), Some("Included Vibe Code"));
        assert_eq!(vibe.used_percent, Some(40.0));
        assert_eq!(vibe.remaining, Some(30.0));

        let balance = &row.windows[2];
        assert_eq!(balance.kind, WindowKind::Billing);
        assert_eq!(balance.metric, Some(WindowMetric::Credits));
        assert_eq!(balance.label.as_deref(), Some("Balance"));
        assert_eq!(balance.remaining, Some(14.0));
        assert_eq!(balance.currency.as_deref(), Some("USD"));
        assert!(!balance.show_meter);
    }

    #[test]
    fn a_flight_text_record_is_skipped_by_its_declared_length() {
        let payload = r#"{"budget":{"api_budget":{"usage_percentage":10,"initial_budget":100,"currency":"USD"}}}"#;
        let real = r#"{"budget":{"api_budget":{"usage_percentage":25,"initial_budget":100,"currency":"USD"}}}"#;
        let stream = format!("0:T{:x},{payload}\n1:{real}\n", payload.len());
        let windows = parse_flight_stream(&stream).expect("windows");
        assert_eq!(windows.len(), 1);
        // The skipped payload would have produced a 10% window; the parsed one is 25%.
        assert_eq!(windows[0].used_percent, Some(25.0));
    }

    #[test]
    fn a_truncated_flight_record_is_unavailable() {
        assert_eq!(
            parse_flight_stream("1:Tff,short"),
            Err(LimitStatus::Unavailable)
        );
        assert_eq!(parse_flight_stream("1:Tab"), Err(LimitStatus::Unavailable));
    }

    #[test]
    fn a_cloudflare_challenge_is_unavailable_not_unauthorized() {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("cf-mitigated".to_owned(), "challenge".to_owned());
        let transport = RecordedTransport::with_headers(vec![
            (403, headers, String::new()),
            (500, std::collections::BTreeMap::new(), String::new()),
        ]);
        let attempts = run(&transport, COOKIE, false);
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
    }

    #[test]
    fn a_redirect_is_unauthorized() {
        let transport =
            RecordedTransport::new(vec![(302, "redirect".to_owned()), (500, String::new())]);
        let attempts = run(&transport, COOKIE, false);
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn the_vibe_fallback_is_bounded_and_strips_unrelated_cookies() {
        let cookie = "ory_session_abc=xyz; csrftoken=csrf-123; other=secret-value";
        let transport = CapturingTransport::new(vec![
            (200, API_ONLY_FLIGHT.to_owned()),
            (200, r#"{"wallet_amount":5,"currency":"usd"}"#.to_owned()),
            (200, VIBE.to_owned()),
        ]);
        let attempts = run(&transport, cookie, false);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 3);
        let vibe = row
            .windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Included Vibe Code"))
            .expect("vibe window");
        assert_eq!(vibe.used_percent, Some(55.0));
        assert_eq!(vibe.resets_at.as_deref(), Some("2026-12-05T00:00:00.000Z"));

        // The admin host sees the whole normalized cookie.
        assert_eq!(
            transport.cookie_header(0).as_deref(),
            Some("ory_session_abc=xyz; csrftoken=csrf-123; other=secret-value")
        );
        // The console host sees only the Ory session and the CSRF token.
        let console = transport.cookie_header(2).expect("console cookie");
        assert_eq!(console, "ory_session_abc=xyz; csrftoken=csrf-123");
        assert!(!console.contains("other=secret-value"));
    }

    #[test]
    fn a_partial_success_is_ok() {
        let transport =
            RecordedTransport::new(vec![(500, String::new()), (200, CREDITS.to_owned())]);
        let attempts = run(&transport, COOKIE, false);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].label.as_deref(), Some("Balance"));
    }

    #[test]
    fn a_cookie_without_an_ory_session_makes_no_request() {
        let transport = RecordedTransport::new(vec![(200, FLIGHT.to_owned())]);
        let attempts = run(&transport, "session=abc", false);
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&transport).is_empty());

        let transport = RecordedTransport::new(vec![(200, FLIGHT.to_owned())]);
        let attempts = run(&transport, "not a cookie", false);
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&transport).is_empty());
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let transport = RecordedTransport::new(vec![(200, FLIGHT.to_owned())]);
        let attempts = run(&transport, "", false);
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&transport).is_empty());
    }

    #[test]
    fn the_account_key_is_always_empty() {
        let transport =
            RecordedTransport::new(vec![(200, FLIGHT.to_owned()), (200, CREDITS.to_owned())]);
        let attempts = run(&transport, COOKIE, false);
        assert_eq!(attempts[0].provider.account_key, "");
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let transport = RecordedTransport::new(vec![(200, FLIGHT.to_owned())]);
        let attempts = run(&transport, COOKIE, true);
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(urls(&transport).is_empty());
    }

    #[test]
    fn no_row_debug_or_request_debug_carries_the_cookie() {
        let cookie = "ory_session_abc=xyz; csrftoken=csrf-123; other=secret-value";
        let transport =
            CapturingTransport::new(vec![(200, FLIGHT.to_owned()), (200, CREDITS.to_owned())]);
        let attempts = run(&transport, cookie, false);
        let json = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        for secret in ["ory_session_abc", "csrf-123", "secret-value"] {
            assert!(!json.contains(secret), "row leaked {secret}");
            assert!(!debug.contains(secret), "debug leaked {secret}");
        }
        for request_debug in transport.debug_requests() {
            for secret in ["ory_session_abc", "csrf-123", "secret-value"] {
                assert!(
                    !request_debug.contains(secret),
                    "request debug leaked {secret}"
                );
            }
        }
    }

    #[test]
    fn the_cookie_normalizer_strips_a_prefix_and_rejects_bad_pairs() {
        assert_eq!(
            mistral_cookie("Cookie: ory_session_abc=xyz"),
            "ory_session_abc=xyz"
        );
        assert_eq!(
            mistral_cookie(" ory_session_abc=xyz ;  csrftoken=t "),
            "ory_session_abc=xyz; csrftoken=t"
        );
        // Control characters, an empty value and a malformed pair are all refused.
        assert_eq!(mistral_cookie("ory_session_abc=xyz\n"), "");
        assert_eq!(mistral_cookie("ory_session_abc="), "");
        assert_eq!(mistral_cookie("ory_session_abc=xyz; bad pair"), "");
        assert_eq!(mistral_cookie(""), "");
    }

    #[test]
    fn the_identity_is_never_derived_from_the_cookie() {
        // A distinct cookie still yields the empty account key the invariant
        // requires, proving the secret is not hashed into it.
        let transport =
            RecordedTransport::new(vec![(200, FLIGHT.to_owned()), (200, CREDITS.to_owned())]);
        let attempts = run(&transport, "ory_session_other=zzz", false);
        assert_eq!(attempts[0].provider.account_key, "");
        assert!(!attempts[0].provider.account_key.contains("other"));
    }

    #[test]
    fn an_unregistered_provider_still_names_its_lane() {
        let lane = MISTRAL.credential_lane();
        assert_eq!(lane.id, "web");
        assert_eq!(lane.source, LimitSource::Web);
        assert_eq!(
            lane.credential_id("mistral"),
            crate::credentials::stable_credential_id("providers/mistral/cookie")
        );
        assert_eq!(MISTRAL.id(), "mistral");
    }

    #[test]
    fn the_credits_parser_rejects_a_malformed_currency() {
        let data: Value =
            serde_json::from_str(r#"{"wallet_amount":1,"currency":"us"}"#).expect("json");
        assert_eq!(parse_mistral_credits(&data), Err(LimitStatus::Unavailable));
        let data: Value =
            serde_json::from_str(r#"{"wallet_amount":"1","currency":"usd"}"#).expect("json");
        assert_eq!(parse_mistral_credits(&data), Err(LimitStatus::Unavailable));
    }
}
