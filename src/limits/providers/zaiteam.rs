//! GLM Team quota provider.
//!
//! Ports `fetchZaiTeamLimits` (`providers/zaiteam/limits.js`). The team plan only
//! exists on the China (bigmodel.cn) side — z.ai global has no team tier — so the
//! origin is fixed and there is no region selector. The quota gateway and body
//! envelopes are the personal endpoints' own, so the parsing and the body-level
//! classification are shared with [`super::zai`].

use serde_json::Value;

use super::zai::{parse_zai_usage, read_zai_body};
use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, failure, hash_key,
    status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::Window;

/// The team plan lives only on BigModel; there is no global team tier.
const ZAI_TEAM_QUOTA_URL: &str = "https://open.bigmodel.cn/api/monitor/usage/quota/limit?type=2";
const ZAI_TEAM_REGION: &str = "bigmodel-cn";

const ZAI_TEAM_QUOTA_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "zaiteam",
    url: ZAI_TEAM_QUOTA_URL,
    credential: "providers/zaiTeam/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"code":200,"data":{"planName":"glm_team_plan","limits":[{"type":"TOKENS_LIMIT","unit":5,"number":1,"usage":1000,"remaining":400},{"type":"TOKENS_LIMIT","unit":6,"number":1,"usage":10000,"remaining":7000}]}}"#,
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
        body: "not json",
    },
];

#[derive(Clone, Copy, Debug, Default)]
pub struct ZaiTeamProvider;

pub static ZAI_TEAM: ZaiTeamProvider = ZaiTeamProvider;

impl LimitProvider for ZaiTeamProvider {
    fn id(&self) -> &'static str {
        "zaiteam"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/zaiTeam/apiKey")
    }

    fn credential_ids(&self) -> Vec<String> {
        [
            "providers/zaiTeam/apiKey",
            "providers/zaiTeam/organizationId",
            "providers/zaiTeam/projectId",
        ]
        .into_iter()
        .map(stable_id)
        .collect()
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ZAI_TEAM_QUOTA_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let usage = parse_zai_usage(payload, None);
        if usage.windows.is_empty() {
            return None;
        }
        Some(Attempt::new(row_for(
            LimitStatus::Ok,
            &usage.plan,
            usage.windows,
            meta,
        )))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            return vec![failure(
                "zaiteam",
                LimitStatus::Unavailable,
                LimitSource::Api,
                ctx.meta,
            )];
        }
        let mut rows: Vec<Attempt> = Vec::new();
        let mut unreadable = false;
        let read =
            ctx.credentials
                .with_secrets(&self.credential_ids(), &mut |secrets: &[Option<
                    &[u8],
                >]| {
                    let mut values: Vec<&str> = Vec::with_capacity(3);
                    for secret in secrets {
                        // Any one of the three missing means the compound credential
                        // is incomplete: no request (and no partial probe) is made.
                        let Some(secret) = secret.as_deref().filter(|secret| !secret.is_empty())
                        else {
                            return;
                        };
                        let Ok(value) = std::str::from_utf8(secret) else {
                            unreadable = true;
                            return;
                        };
                        values.push(value);
                    }
                    if values.len() != 3 {
                        return;
                    }
                    rows.push(probe_with_key(ctx, values[0], values[1], values[2]));
                });
        match read {
            Ok(()) if unreadable => vec![failure(
                "zaiteam",
                LimitStatus::Unavailable,
                LimitSource::Api,
                ctx.meta,
            )],
            Ok(()) if rows.is_empty() => vec![failure(
                "zaiteam",
                LimitStatus::NotConfigured,
                LimitSource::Api,
                ctx.meta,
            )],
            Ok(()) => rows,
            Err(error) => vec![failure(
                "zaiteam",
                super::credential_error_status(error),
                LimitSource::Api,
                ctx.meta,
            )],
        }
    }
}

/// The keyring id for a logical field name.
fn stable_id(logical: &str) -> String {
    crate::credentials::stable_credential_id(logical)
}

/// A row with the team identity, plan label and fixed region.
fn row_for(
    status: LimitStatus,
    plan: &str,
    windows: Vec<Window>,
    meta: &ProviderMeta,
) -> LimitsProvider {
    let mut row = LimitsProvider::new("zaiteam", status, LimitSource::Api);
    row.account_label = if plan.is_empty() {
        "Team".to_owned()
    } else {
        plan.to_owned()
    };
    row.region = ZAI_TEAM_REGION.to_owned();
    row.windows = windows;
    meta.apply(row)
}

fn probe_with_key(ctx: &ProbeContext<'_>, key: &str, organization: &str, project: &str) -> Attempt {
    let account_key = hash_key(&["zaiteam", organization, project]);
    let mut row = LimitsProvider::new("zaiteam", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = account_key;
    row.account_label = "Team".to_owned();
    row.region = ZAI_TEAM_REGION.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    if ctx.is_cancelled() {
        return Attempt::new(ctx.meta.apply(row));
    }

    let request = HttpRequest::get("zaiteam", ZAI_TEAM_QUOTA_URL)
        .with_header("authorization", format!("Bearer {key}"))
        .with_header("bigmodel-organization", organization)
        .with_header("bigmodel-project", project)
        .with_header("accept", "application/json");
    let outcome = match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) if response.is_success() => read_zai_body(&response),
        Ok(response) => Err(status_for_http(response.status)),
        Err(failure) => Err(transport_status(failure)),
    };

    match outcome {
        Ok(payload) => {
            let usage = parse_zai_usage(&payload, None);
            row.status = if usage.windows.is_empty() {
                LimitStatus::Unavailable
            } else {
                LimitStatus::Ok
            };
            row.account_label = if usage.plan.is_empty() {
                "Team".to_owned()
            } else {
                usage.plan
            };
            row.windows = usage.windows;
        }
        Err(status) => row.status = status,
    }
    Attempt::new(ctx.meta.apply(row))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::limits::providers::testkit::Harness;

    const KEY: &str = "team-canary-key-0a1b2c";
    const ORG: &str = "org-canary-123";
    const PROJECT: &str = "project-canary-456";
    const QUOTA: &str = r#"{"code":200,"data":{"planName":"glm_team_plan","limits":[{"type":"TOKENS_LIMIT","unit":5,"number":1,"usage":1000,"remaining":400},{"type":"TOKENS_LIMIT","unit":6,"number":1,"usage":10000,"remaining":7000}]}}"#;

    fn all_credentials() -> Vec<(&'static str, &'static str)> {
        vec![
            ("providers/zaiTeam/apiKey", KEY),
            ("providers/zaiTeam/organizationId", ORG),
            ("providers/zaiTeam/projectId", PROJECT),
        ]
    }

    fn urls(harness: &Harness) -> Vec<String> {
        harness
            .transport
            .recorded_requests()
            .into_iter()
            .map(|(_, url)| url)
            .collect()
    }

    #[test]
    fn a_team_quota_maps_its_windows_with_the_org_identity() {
        let harness = Harness::new(&all_credentials(), vec![(200, QUOTA.to_owned())]);
        let attempts = ZAI_TEAM.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.region, "bigmodel-cn");
        assert_eq!(row.account_label, "GLM Team Plan");
        assert_eq!(row.account_key, hash_key(&["zaiteam", ORG, PROJECT]));
        assert_eq!(row.windows.len(), 2);
        assert_eq!(
            row.windows[0].kind,
            crate::limits::window::WindowKind::Session
        );
        assert_eq!(
            row.windows[1].kind,
            crate::limits::window::WindowKind::Weekly
        );
    }

    #[test]
    fn a_missing_org_or_project_makes_no_request() {
        for missing in [
            "providers/zaiTeam/organizationId",
            "providers/zaiTeam/projectId",
        ] {
            let credentials = all_credentials()
                .into_iter()
                .filter(|(id, _)| *id != missing)
                .collect::<Vec<_>>();
            let harness = Harness::new(&credentials, vec![(200, QUOTA.to_owned())]);
            let attempts = ZAI_TEAM.probe_accounts(&harness.context());
            assert_eq!(
                attempts[0].provider.status,
                LimitStatus::NotConfigured,
                "{missing}"
            );
            assert!(urls(&harness).is_empty(), "{missing} made a request");
        }
    }

    #[test]
    fn the_identity_survives_a_key_rotation() {
        let first = Harness::new(&all_credentials(), vec![(200, QUOTA.to_owned())]);
        let second = Harness::new(
            &[
                ("providers/zaiTeam/apiKey", "rotated-key-9f8e7d"),
                ("providers/zaiTeam/organizationId", ORG),
                ("providers/zaiTeam/projectId", PROJECT),
            ],
            vec![(200, QUOTA.to_owned())],
        );
        let a = ZAI_TEAM.probe_accounts(&first.context());
        let b = ZAI_TEAM.probe_accounts(&second.context());
        assert_eq!(a[0].provider.account_key, b[0].provider.account_key);
    }

    #[test]
    fn a_business_401_envelope_is_unauthorized() {
        let harness = Harness::new(
            &all_credentials(),
            vec![(200, r#"{"code":401,"message":"token expired"}"#.to_owned())],
        );
        let attempts = ZAI_TEAM.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
        assert!(attempts[0].provider.windows.is_empty());
    }

    #[test]
    fn the_origin_is_fixed_to_bigmodel_cn_with_the_team_query() {
        let harness = Harness::new(&all_credentials(), vec![(200, QUOTA.to_owned())]);
        ZAI_TEAM.probe_accounts(&harness.context());
        assert_eq!(
            urls(&harness),
            vec!["https://open.bigmodel.cn/api/monitor/usage/quota/limit?type=2".to_owned()]
        );
    }

    #[test]
    fn empty_windows_are_unavailable_not_ok() {
        let harness = Harness::new(
            &all_credentials(),
            vec![(200, r#"{"code":200,"data":{"limits":[]}}"#.to_owned())],
        );
        let attempts = ZAI_TEAM.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let harness = Harness::new(&all_credentials(), vec![(200, QUOTA.to_owned())]);
        harness.cancel.store(true, Ordering::SeqCst);
        let attempts = ZAI_TEAM.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_credentials() {
        let harness = Harness::new(&all_credentials(), vec![(200, QUOTA.to_owned())]);
        let attempts = ZAI_TEAM.probe_accounts(&harness.context());
        let json = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        for secret in [KEY, ORG, PROJECT] {
            assert!(!json.contains(secret), "row leaked {secret}");
            assert!(!debug.contains(secret), "debug leaked {secret}");
        }
    }

    #[test]
    fn the_three_stable_credential_ids_are_named() {
        let ids = ZAI_TEAM.credential_ids();
        assert_eq!(
            ids,
            vec![
                stable_id("providers/zaiTeam/apiKey"),
                stable_id("providers/zaiTeam/organizationId"),
                stable_id("providers/zaiTeam/projectId"),
            ]
        );
    }
}
