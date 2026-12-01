//! Trae CN quota provider.
//!
//! Ports the entitlement-pack half of `fetchTraeLimits`
//! (`providers/trae/limits.js`): a Cloud-IDE access token reads the current
//! entitlement list, whose packs sum to one credits window.
//!
//! **Deliberately reduced.** The reference also has a web-cookie lane that
//! exchanges a fresh JWT from the console and a token-exchange step before
//! reading credits. That is a multi-hop credential dance against an
//! undocumented endpoint; the access-token lane is the stable one and is what
//! this build ports. A cookie-only account reports `unsupported`.
//!
//! **Origin.** Every request is pinned to `api.trae.cn`.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    header_safe_secret, number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const HOST: &str = "api.trae.cn";
const ENT_USAGE_URL: &str = "https://api.trae.cn/trae/api/v2/pay/ide_user_ent_usage";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "trae",
    url: ENT_USAGE_URL,
    credential: "providers/trae/accessToken",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"user_entitlement_pack_list":[{"entitlement_base_info":{"quota":{"credits_limit":1000}},"usage":{"credits_amount":250}}]}"#,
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

/// `traeAccessToken`: a bare token, or one pasted with its header label.
pub fn trae_access_token(value: &str) -> String {
    let cleaned = header_safe_secret(value);
    let without_authorization = cleaned
        .strip_prefix("authorization:")
        .or_else(|| cleaned.strip_prefix("Authorization:"))
        .map(str::trim)
        .unwrap_or(cleaned.as_str());
    without_authorization
        .strip_prefix("Cloud-IDE-JWT ")
        .or_else(|| without_authorization.strip_prefix("cloud-ide-jwt "))
        .map(str::trim)
        .unwrap_or(without_authorization)
        .to_owned()
}

/// `numberOrNull`: a number or numeric string, non-negative.
fn count(value: &Value) -> Option<f64> {
    number_or_null(value).filter(|value| *value >= 0.0)
}

/// `parseTraeEntUsage`: sum the spendable packs into one credits window.
///
/// A pack whose quota carries no `credits_limit` is a feature entitlement and
/// contributes nothing; usage on such a pack, or a pack with no quota at all,
/// makes the aggregate unsafe to publish, so it yields `None`.
pub fn parse_ent_usage(body: &Value) -> Option<Window> {
    let packs = body
        .get("user_entitlement_pack_list")
        .or_else(|| body.get("userEntitlementPackList"))?
        .as_array()?;
    let mut limit = 0.0;
    let mut used = 0.0;
    let mut active = 0usize;
    for pack in packs {
        let quota = pack
            .get("entitlement_base_info")
            .or_else(|| pack.get("entitlementBaseInfo"))
            .and_then(|info| info.get("quota"));
        let pack_limit = quota
            .and_then(|quota| {
                quota
                    .get("credits_limit")
                    .or_else(|| quota.get("creditsLimit"))
            })
            .and_then(count);
        let pack_used = pack
            .get("usage")
            .and_then(|usage| {
                usage
                    .get("credits_amount")
                    .or_else(|| usage.get("creditsAmount"))
            })
            .and_then(count);
        let Some(pack_limit) = pack_limit else {
            // A feature entitlement is skipped, but spend on one is a shape we
            // cannot sum.
            if quota.is_some() && pack_used.is_none() {
                continue;
            }
            return None;
        };
        // An untouched pack reports an empty usage object: zero, not malformed.
        let consumed = pack_used.unwrap_or(0.0);
        if pack_limit == 0.0 && consumed == 0.0 {
            continue;
        }
        active += 1;
        if pack_limit <= 0.0 {
            return None;
        }
        limit += pack_limit;
        used += consumed;
    }
    if active == 0 {
        return None;
    }
    let remaining = (limit - used).max(0.0);
    let percent = (used / limit * 100.0).min(100.0);
    let mut window = Window::new(WindowKind::Billing);
    window.label = Some("Credits".to_owned());
    window.metric = Some(WindowMetric::Credits);
    window.currency = Some("CREDITS".to_owned());
    window.used = Some(used);
    window.limit = Some(limit);
    window.remaining = Some(remaining);
    window.used_percent = Some(super::percent_round3(percent));
    window.show_meter = true;
    Some(window)
}

fn request(token: &str) -> HttpRequest {
    HttpRequest::post("trae", ENT_USAGE_URL, "{}")
        .allow_host(HOST)
        .with_header("authorization", format!("Cloud-IDE-JWT {token}"))
        .with_header("x-user-region", "CN")
        .with_header("accept", "application/json")
        .with_header("content-type", "application/json")
}

fn trae_row(ctx: &ProbeContext<'_>, token: &str) -> Attempt {
    let mut row = LimitsProvider::new("trae", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = hash_key(&["trae", token]);
    row.region = "cn".to_owned();
    row.updated_at = Some(ctx.updated_at_iso());

    let response = match ctx
        .transport
        .request(&request(token), ctx.deadline.deadline())
    {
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
    let Some(window) = parse_ent_usage(&body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    row.balance = Some(crate::limits::provider::ProviderBalance {
        amount: window.remaining,
        currency: Some("CREDITS".to_owned()),
        ..Default::default()
    });
    row.windows = vec![window];
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for TraeProvider {
    fn id(&self) -> &'static str {
        "trae"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/trae/accessToken")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let window = parse_ent_usage(payload)?;
        let mut row = LimitsProvider::new("trae", LimitStatus::Unverified, LimitSource::Api);
        row.region = "cn".to_owned();
        row.windows = vec![window];
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn credential_ids(&self) -> Vec<String> {
        vec![
            self.credential_lane().credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/trae/cookie"),
        ]
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![
            lane.credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/trae/cookie"),
        ];
        vec![super::probe_with_credentials(
            ctx,
            self.id(),
            lane,
            &ids,
            |secrets| {
                if let Some(raw) = secret_text(secrets.first().copied().flatten()) {
                    let token = trae_access_token(&raw);
                    if !token.is_empty() {
                        return trae_row(ctx, &token);
                    }
                }
                if secret_text(secrets.get(1).copied().flatten()).is_some() {
                    // The web-cookie lane's token exchange is deliberately not
                    // ported; the access token covers the same quota.
                    return super::failure(
                        self.id(),
                        LimitStatus::Unsupported,
                        LimitSource::Web,
                        ctx.meta,
                    );
                }
                super::failure(self.id(), LimitStatus::NotConfigured, lane.source, ctx.meta)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TraeProvider;

pub static TRAE: TraeProvider = TraeProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const TOKEN: &str = "trae-jwt";
    const PACKS: &str = r#"{"user_entitlement_pack_list":[{"entitlement_base_info":{"quota":{"credits_limit":1000}},"usage":{"credits_amount":250}}]}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/trae/accessToken", TOKEN)], responses)
    }

    #[test]
    fn the_token_drops_its_label() {
        assert_eq!(trae_access_token("Cloud-IDE-JWT abc"), "abc");
        assert_eq!(trae_access_token("abc"), "abc");
        assert_eq!(trae_access_token("abc\r\nX: 1"), "");
    }

    #[test]
    fn the_packs_sum_into_one_window() {
        let body: Value = serde_json::from_str(PACKS).expect("json");
        let window = parse_ent_usage(&body).expect("window");
        assert_eq!(window.used, Some(250.0));
        assert_eq!(window.limit, Some(1000.0));
        assert_eq!(window.remaining, Some(750.0));
        assert_eq!(window.used_percent, Some(25.0));
        assert_eq!(window.currency.as_deref(), Some("CREDITS"));
    }

    #[test]
    fn a_feature_entitlement_is_skipped_but_spend_on_one_is_refused() {
        // A pack with no credits_limit but no usage is a toggle: skipped.
        let feature: Value = serde_json::from_str(
            r#"{"user_entitlement_pack_list":[{"entitlement_base_info":{"quota":{}}}],"usage":{}}"#,
        )
        .expect("json");
        assert!(parse_ent_usage(&feature).is_none());
        // Spend on a pack whose quota has no limit cannot be summed.
        let spent: Value = serde_json::from_str(
            r#"{"user_entitlement_pack_list":[{"entitlement_base_info":{"quota":{}},"usage":{"credits_amount":5}}]}"#,
        )
        .expect("json");
        assert!(parse_ent_usage(&spent).is_none());
    }

    #[test]
    fn usage_past_the_limit_reads_as_exhausted_not_unavailable() {
        let body: Value = serde_json::from_str(
            r#"{"user_entitlement_pack_list":[{"entitlement_base_info":{"quota":{"credits_limit":100}},"usage":{"credits_amount":150}}]}"#,
        )
        .expect("json");
        let window = parse_ent_usage(&body).expect("window");
        assert_eq!(window.remaining, Some(0.0));
        assert_eq!(window.used_percent, Some(100.0));
    }

    #[test]
    fn a_zero_pack_is_not_a_window() {
        let body: Value = serde_json::from_str(
            r#"{"user_entitlement_pack_list":[{"entitlement_base_info":{"quota":{"credits_limit":0}},"usage":{"credits_amount":0}}]}"#,
        )
        .expect("json");
        assert!(parse_ent_usage(&body).is_none());
    }

    #[test]
    fn the_token_lane_reads_the_entitlements() {
        let context = harness(vec![(200, PACKS.to_owned())]);
        let attempts = TRAE.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.region, "cn");
        assert_eq!(row.windows.len(), 1);
    }

    #[test]
    fn a_cookie_only_account_is_unsupported_and_makes_no_request() {
        let context = Harness::new(
            &[("providers/trae/cookie", "sessionid=x")],
            vec![(200, PACKS.to_owned())],
        );
        let attempts = TRAE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unsupported);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_rejected_token_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = TRAE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn the_only_request_goes_to_the_api_origin() {
        let context = harness(vec![(200, PACKS.to_owned())]);
        TRAE.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert_eq!(url, ENT_USAGE_URL);
        }
    }

    #[test]
    fn no_credential_makes_no_request() {
        let context = Harness::new(&[], vec![(200, PACKS.to_owned())]);
        let attempts = TRAE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_token() {
        let context = harness(vec![(200, PACKS.to_owned())]);
        let attempts = TRAE.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains(TOKEN)
        );
        assert!(!format!("{:?}", attempts[0]).contains(TOKEN));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(TRAE.endpoint().provider, "trae");
        assert_eq!(
            TRAE.credential_lane().credential_id("trae"),
            TRAE.endpoint().credential_id()
        );
    }
}
