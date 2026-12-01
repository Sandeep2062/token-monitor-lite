//! Outbound probe transport and the credential boundary.
//!
//! A probe is: read the credential from the keyring service, make one HTTP
//! request under a deadline, map the result to a [`LimitStatus`].
//!
//! There is no plaintext fallback and no credential file lane: the token comes
//! from [`crate::credentials::CredentialService`] or the probe does not happen.
//! Nothing here logs a credential, and [`ProbeRequest`]'s `Debug` is redacted so
//! an accidental log line cannot leak one either.
//!
//! Network behaviour is ASSUMED, not VERIFIED: see spec §5.

use std::collections::BTreeMap;
use std::time::Duration;

use super::status::LimitStatus;

/// What to fetch, and how the result should be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeEndpoint {
    /// Provider catalog id: `claude` or `codex`.
    pub provider: &'static str,
    pub url: &'static str,
    /// Logical credential name. The service derives the stored id from it with
    /// [`crate::credentials::stable_credential_id`]; an id is never hand-written,
    /// because the service only accepts its own derived form.
    pub credential: &'static str,
}

impl ProbeEndpoint {
    /// The credential id this endpoint reads.
    pub fn credential_id(&self) -> String {
        crate::credentials::stable_credential_id(self.credential)
    }
}

/// The two endpoints this build knows.
///
/// Recorded from the reference's provider modules (spec §2.4). The paths are
/// ASSUMED current: nothing here has been run against a live account.
pub const CLAUDE_USAGE: ProbeEndpoint = ProbeEndpoint {
    provider: "claude",
    url: "https://api.anthropic.com/api/oauth/usage",
    credential: "claude-oauth",
};

pub const CODEX_USAGE: ProbeEndpoint = ProbeEndpoint {
    provider: "codex",
    url: "https://chatgpt.com/backend-api/wham/usage",
    credential: "codex-oauth",
};

/// A transport failure that is not an HTTP status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportFailure {
    /// The deadline expired before a response arrived.
    Timeout,
    /// The connection failed, or the response was unusable.
    Unreachable,
    /// The caller cancelled the probe before a response arrived.
    Cancelled,
}

/// The HTTP verb a probe uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
}

/// One outbound probe request.
///
/// Header values and the body may carry credentials, so `Debug` never prints
/// them: header names only, and `"[redacted]"` for every value and the body.
#[derive(Clone)]
pub struct HttpRequest {
    pub provider: &'static str,
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    /// A binary payload, sent instead of `body` when present.
    ///
    /// One lane speaks gRPC-web, whose request is a five-byte frame rather than
    /// text. Keeping it separate means `body` stays a redactable string for
    /// every other provider.
    pub body_bytes: Option<Vec<u8>>,
    /// Hosts this request may be sent to.
    ///
    /// A probe carries a credential in a header, so where it can go must be
    /// fixed before dispatch rather than decided by the wire. When empty, the
    /// only permitted host is the one in `url` — a request can never be
    /// redirected or re-pointed at another origin. A lane whose flow legitimately
    /// spans hosts (an OAuth token service beside the API host) lists them with
    /// [`HttpRequest::allow_host`], and every request is checked against the
    /// list in the transport, not here.
    pub allowed_hosts: Vec<String>,
}

impl HttpRequest {
    pub fn get(provider: &'static str, url: impl Into<String>) -> Self {
        Self {
            provider,
            method: HttpMethod::Get,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            body_bytes: None,
            allowed_hosts: Vec::new(),
        }
    }

    pub fn post(provider: &'static str, url: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            provider,
            method: HttpMethod::Post,
            url: url.into(),
            headers: Vec::new(),
            body: Some(body.into()),
            body_bytes: None,
            allowed_hosts: Vec::new(),
        }
    }

    /// A POST whose payload is binary rather than text.
    pub fn post_bytes(provider: &'static str, url: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            provider,
            method: HttpMethod::Post,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            body_bytes: Some(body),
            allowed_hosts: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Permit dispatch to `host` (case-insensitive, no port, no scheme).
    ///
    /// Call this for every host a lane legitimately talks to. Listing any host
    /// disables the implicit same-host rule, so the list must be complete.
    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        self.allowed_hosts.push(host.into());
        self
    }

    /// The host portion of `url`, lowercased, without a port or userinfo.
    ///
    /// Returns `None` for anything that is not an absolute `https://` URL, which
    /// is what keeps a malformed or scheme-relative URL from ever being dialled.
    pub fn host_of(url: &str) -> Option<String> {
        let rest = url.strip_prefix("https://")?;
        let authority = rest.split(['/', '?', '#']).next()?;
        // A URL with userinfo (`https://a@b/`) is never one of ours.
        if authority.contains('@') {
            return None;
        }
        let host = authority.split(':').next()?.trim();
        if host.is_empty() {
            return None;
        }
        Some(host.to_ascii_lowercase())
    }

    /// Whether `url`'s host is permitted by this request's origin policy.
    pub fn permits(&self, url: &str) -> bool {
        let Some(host) = Self::host_of(url) else {
            return false;
        };
        if self.allowed_hosts.is_empty() {
            return Self::host_of(&self.url).as_deref() == Some(host.as_str());
        }
        self.allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&host))
    }
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        // A query string can carry a token, so only the path is printed.
        let url = self.url.split('?').next().unwrap_or("");
        formatter
            .debug_struct("HttpRequest")
            .field("provider", &self.provider)
            .field("method", &self.method)
            .field("url", &url)
            .field("headers", &names)
            .field("body", &"[redacted]")
            .field("allowed_hosts", &self.allowed_hosts)
            .finish()
    }
}

/// One HTTP GET, authenticated.
///
/// `token` is borrowed for the duration of the call and must not be retained.
pub trait LimitsTransport {
    fn fetch(
        &self,
        endpoint: &ProbeEndpoint,
        token: &str,
        deadline: Duration,
    ) -> Result<ProbeResponse, TransportFailure>;

    /// One fully described request.
    ///
    /// The default refuses rather than silently doing something else: a
    /// transport that only speaks [`LimitsTransport::fetch`] must not pretend
    /// it can honour an arbitrary request.
    fn request(
        &self,
        _request: &HttpRequest,
        _deadline: Duration,
    ) -> Result<ProbeResponse, TransportFailure> {
        Err(TransportFailure::Unreachable)
    }
}

/// A 2xx body or a non-2xx status.
///
/// `body` is the payload as text; `body_bytes` is the same payload exactly as
/// it arrived. Both exist because one lane (Grok's gRPC-web billing) answers in
/// protobuf, where re-encoding a lossy string would corrupt the frames. A
/// provider that maps text reads `body`; nothing has to think about bytes
/// unless it needs them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResponse {
    pub status: u16,
    pub body: String,
    pub body_bytes: Vec<u8>,
    /// Response headers, keyed by lowercased name.
    pub headers: BTreeMap<String, String>,
}

impl ProbeResponse {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        let body = body.into();
        Self {
            status,
            body_bytes: body.as_bytes().to_vec(),
            body,
            headers: BTreeMap::new(),
        }
    }

    /// A response whose payload is not text (a protobuf frame).
    pub fn with_bytes(status: u16, bytes: Vec<u8>) -> Self {
        Self {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
            body_bytes: bytes,
            headers: BTreeMap::new(),
        }
    }

    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }

    /// A header value, matched case-insensitively on the lowercased key.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The status a non-2xx response maps to.
    ///
    /// Mirrors the reference's error mapping: a rejected credential is
    /// `unauthorized`, a throttle is `rateLimited`, and anything else is
    /// `unavailable`. It never guesses `ok`.
    pub fn failure_status(&self) -> LimitStatus {
        match self.status {
            401 | 403 => LimitStatus::Unauthorized,
            429 => LimitStatus::RateLimited,
            _ => LimitStatus::Unavailable,
        }
    }
}

/// The real transport, over the `ureq` client the updater already uses.
///
/// ASSUMED: this has never been run against a live account (spec §5).
pub struct HttpsTransport;

impl LimitsTransport for HttpsTransport {
    fn fetch(
        &self,
        endpoint: &ProbeEndpoint,
        token: &str,
        deadline: Duration,
    ) -> Result<ProbeResponse, TransportFailure> {
        // One request, one deadline, no redirect following: an API call that
        // answers with a redirect is not something to chase with a credential
        // attached.
        let mut response = shared_agent()
            .get(endpoint.url)
            .header("authorization", &format!("Bearer {token}"))
            .header("accept", "application/json")
            .config()
            .timeout_global(Some(deadline))
            .build()
            .call()
            .map_err(map_transport_error)?;
        collect_response(&mut response)
    }

    fn request(
        &self,
        request: &HttpRequest,
        deadline: Duration,
    ) -> Result<ProbeResponse, TransportFailure> {
        // `shared_agent()` is HTTPS-only, so a non-HTTPS URL can never reach the
        // network; refusing it here says so instead of relying on that.
        if !request.url.starts_with("https://") {
            return Err(TransportFailure::Unreachable);
        }
        // Restrict the origin before anything is dialled. The URL is only ever
        // the one the lane built, but this is what makes that a guarantee rather
        // than a convention: a lane that lists its hosts cannot reach a host it
        // did not list, and a lane that lists none may only reach its own.
        if !request.permits(&request.url) {
            return Err(TransportFailure::Unreachable);
        }
        let mut response = match request.method {
            HttpMethod::Get => {
                let mut builder = shared_agent().get(request.url.as_str());
                for (name, value) in &request.headers {
                    builder = builder.header(name.as_str(), value.as_str());
                }
                builder
                    .config()
                    .timeout_global(Some(deadline))
                    .build()
                    .call()
                    .map_err(map_transport_error)?
            }
            HttpMethod::Post => {
                let mut builder = shared_agent().post(request.url.as_str());
                for (name, value) in &request.headers {
                    builder = builder.header(name.as_str(), value.as_str());
                }
                builder
                    .config()
                    .timeout_global(Some(deadline))
                    .build()
                    .send(
                        request
                            .body_bytes
                            .as_deref()
                            .unwrap_or_else(|| request.body.as_deref().unwrap_or("").as_bytes()),
                    )
                    .map_err(map_transport_error)?
            }
        };
        collect_response(&mut response)
    }
}

/// Map a `ureq` error onto a transport failure.
fn map_transport_error(error: ureq::Error) -> TransportFailure {
    match error {
        ureq::Error::Timeout(_) => TransportFailure::Timeout,
        _ => TransportFailure::Unreachable,
    }
}

/// Read a status, headers (lowercased) and bounded body off a response.
///
/// The payload is read as bytes and decoded afterwards. A text body is
/// unaffected; a protobuf body keeps its exact bytes for the one lane that
/// parses frames instead of JSON.
fn collect_response(
    response: &mut ureq::http::Response<ureq::Body>,
) -> Result<ProbeResponse, TransportFailure> {
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
        })
        .collect::<BTreeMap<_, _>>();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_PROBE_BODY_BYTES)
        .read_to_vec()
        .map_err(|_| TransportFailure::Unreachable)?;
    Ok(ProbeResponse::with_bytes(status, bytes).with_headers(headers))
}

/// A quota payload is small; anything larger is not one.
const MAX_PROBE_BODY_BYTES: u64 = 1024 * 1024;

/// No redirects, HTTPS only, and a shared agent so repeated probes reuse the
/// pool rather than opening a connection each time.
fn shared_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .new_agent()
    })
}

/// A transport that replays recorded responses.
///
/// Tests use this and only this. A missing recording is `Unreachable` rather
/// than a silent pass, so a fixture that forgets a provider fails loudly.
#[derive(Debug, Default)]
pub struct RecordedTransport {
    responses: Vec<(u16, BTreeMap<String, String>, Vec<u8>)>,
    cursor: std::sync::Mutex<usize>,
    requests: std::sync::Mutex<Vec<(HttpMethod, String)>>,
}

impl RecordedTransport {
    pub fn new(responses: Vec<(u16, String)>) -> Self {
        Self::with_headers(
            responses
                .into_iter()
                .map(|(status, body)| (status, BTreeMap::new(), body))
                .collect(),
        )
    }

    /// Recordings whose bodies are bytes rather than text.
    pub fn with_bytes(responses: Vec<(u16, Vec<u8>)>) -> Self {
        Self::with_headers_and_bytes(
            responses
                .into_iter()
                .map(|(status, body)| (status, BTreeMap::new(), body))
                .collect(),
        )
    }

    /// Recordings that also carry response headers.
    pub fn with_headers(responses: Vec<(u16, BTreeMap<String, String>, String)>) -> Self {
        Self::with_headers_and_bytes(
            responses
                .into_iter()
                .map(|(status, headers, body)| (status, headers, body.into_bytes()))
                .collect(),
        )
    }

    /// Recordings with both headers and byte bodies.
    pub fn with_headers_and_bytes(
        responses: Vec<(u16, BTreeMap<String, String>, Vec<u8>)>,
    ) -> Self {
        Self {
            responses,
            cursor: std::sync::Mutex::new(0),
            requests: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The `(method, url)` pairs requested so far, in order.
    pub fn recorded_requests(&self) -> Vec<(HttpMethod, String)> {
        self.requests
            .lock()
            .map(|requests| requests.clone())
            .unwrap_or_default()
    }

    /// Record the request and replay the next response.
    fn pop(&self, method: HttpMethod, url: &str) -> Result<ProbeResponse, TransportFailure> {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push((method, url.to_owned()));
        }
        let mut cursor = self
            .cursor
            .lock()
            .map_err(|_| TransportFailure::Unreachable)?;
        let recorded = self.responses.get(*cursor).cloned();
        *cursor += 1;
        let (status, headers, body) = recorded.ok_or(TransportFailure::Unreachable)?;
        Ok(ProbeResponse::with_bytes(status, body).with_headers(headers))
    }

    /// One recording from a fixture file.
    pub fn from_json(body: &str) -> Result<Self, serde_json::Error> {
        let parsed: serde_json::Value = serde_json::from_str(body)?;
        let mut responses = Vec::new();
        if let Some(entries) = parsed.get("responses").and_then(|value| value.as_array()) {
            for entry in entries {
                let status = entry
                    .get("status")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(200) as u16;
                let body = entry
                    .get("body")
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "{}".to_owned());
                responses.push((status, body));
            }
        }
        Ok(Self::new(responses))
    }
}

impl LimitsTransport for RecordedTransport {
    fn fetch(
        &self,
        endpoint: &ProbeEndpoint,
        _token: &str,
        _deadline: Duration,
    ) -> Result<ProbeResponse, TransportFailure> {
        self.pop(HttpMethod::Get, endpoint.url)
    }

    fn request(
        &self,
        request: &HttpRequest,
        _deadline: Duration,
    ) -> Result<ProbeResponse, TransportFailure> {
        // The recorded transport is where most providers are exercised, so it
        // enforces the same origin policy the real one does: a lane that builds
        // a URL it did not allowlist fails here, in a test, rather than only in
        // production.
        if !request.permits(&request.url) {
            return Err(TransportFailure::Unreachable);
        }
        self.pop(request.method, &request.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_credential_is_unauthorized() {
        assert_eq!(
            ProbeResponse::new(401, String::new()).failure_status(),
            LimitStatus::Unauthorized
        );
        assert_eq!(
            ProbeResponse::new(403, String::new()).failure_status(),
            LimitStatus::Unauthorized
        );
    }

    #[test]
    fn a_throttle_is_rate_limited_not_unavailable() {
        assert_eq!(
            ProbeResponse::new(429, String::new()).failure_status(),
            LimitStatus::RateLimited
        );
    }

    #[test]
    fn an_unknown_status_never_becomes_ok() {
        for status in [0_u16, 400, 404, 418, 500, 503] {
            let mapped = ProbeResponse::new(status, String::new()).failure_status();
            assert!(!mapped.is_ok(), "{status} mapped to {mapped:?}");
            assert_eq!(mapped, LimitStatus::Unavailable);
        }
    }

    #[test]
    fn a_recorded_transport_replays_in_order_and_then_fails() {
        let transport =
            RecordedTransport::new(vec![(200, "{\"a\":1}".to_owned()), (429, "{}".to_owned())]);
        let first = transport
            .fetch(&CLAUDE_USAGE, "token", Duration::from_secs(1))
            .unwrap();
        assert_eq!(first.status, 200);
        assert!(first.is_success());
        let second = transport
            .fetch(&CLAUDE_USAGE, "token", Duration::from_secs(1))
            .unwrap();
        assert_eq!(second.failure_status(), LimitStatus::RateLimited);
        assert_eq!(
            transport.fetch(&CLAUDE_USAGE, "token", Duration::from_secs(1)),
            Err(TransportFailure::Unreachable)
        );
    }

    #[test]
    fn a_recording_with_no_entries_is_not_a_pass() {
        let transport = RecordedTransport::from_json("{}").expect("parse");
        assert_eq!(
            transport.fetch(&CODEX_USAGE, "token", Duration::from_secs(1)),
            Err(TransportFailure::Unreachable)
        );
    }

    #[test]
    fn a_request_may_only_reach_its_own_host_by_default() {
        let request = HttpRequest::get("zed", "https://cloud.zed.dev/frontend/billing/usage");
        assert!(request.permits("https://cloud.zed.dev/frontend/billing/usage"));
        // Same host, different path, is the same origin.
        assert!(request.permits("https://cloud.zed.dev/anything"));
        // A different host is refused even with a matching path.
        assert!(!request.permits("https://evil.example/frontend/billing/usage"));
        assert!(!request.permits("https://cloud.zed.dev.evil.example/x"));
        // Plain HTTP is never permitted, whatever the host.
        assert!(!request.permits("http://cloud.zed.dev/frontend/billing/usage"));
        // Scheme-relative and userinfo forms are not URLs this can dial.
        assert!(!HttpRequest::host_of("//cloud.zed.dev/x").is_some());
        assert!(!HttpRequest::host_of("https://a@cloud.zed.dev/x").is_some());
        assert_eq!(
            HttpRequest::host_of("https://Cloud.Zed.Dev:443/x"),
            Some("cloud.zed.dev".to_owned())
        );
    }

    #[test]
    fn an_allowlisted_host_is_the_only_other_host_permitted() {
        // Antigravity legitimately spans the Google token service and the Code
        // Assist host; the list is exhaustive once set.
        let request = HttpRequest::get(
            "antigravity",
            "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
        )
        .allow_host("oauth2.googleapis.com")
        .allow_host("cloudcode-pa.googleapis.com");
        assert!(request.permits("https://cloudcode-pa.googleapis.com/v1internal:x"));
        assert!(request.permits("https://oauth2.googleapis.com/token"));
        assert!(!request.permits("https://accounts.google.com/x"));
        // A request that names no URL host but lists hosts is still bounded by
        // the list, not by the URL.
        let only = HttpRequest::post("x", "https://a.example/x", "{}").allow_host("b.example");
        assert!(only.permits("https://b.example/x"));
        assert!(!only.permits("https://a.example/x"));
    }

    #[test]
    fn a_redirect_is_a_response_not_a_follow() {
        // The agent is built with `max_redirects(0)`, so a 3xx arrives as a
        // response. Nothing here treats one as a success, so a redirect can never
        // hand a credential to wherever it pointed: the origin guard would also
        // refuse the new host, but the status check comes first and classifies it
        // as a failure either way.
        let response = ProbeResponse::new(302, String::new());
        assert!(!response.is_success());
        assert_eq!(response.failure_status(), LimitStatus::Unavailable);
        let response = ProbeResponse::new(307, String::new());
        assert!(!response.is_success());
    }

    #[test]
    fn endpoints_name_their_credential_and_never_a_path() {
        for endpoint in [CLAUDE_USAGE, CODEX_USAGE] {
            assert!(
                endpoint.url.starts_with("https://"),
                "{} is not https",
                endpoint.url
            );
            assert!(
                !endpoint.credential.contains('/'),
                "credential looks like a path"
            );
            let id = endpoint.credential_id();
            assert!(id.starts_with("credential-"), "{id} is not a service id");
            assert_eq!(id.len(), 27, "{id} is not the service's id shape");
            assert_eq!(id, endpoint.credential_id(), "the id must be stable");
        }
    }
}
