//! The bridges between the limits lane and the rest of the application.
//!
//! Two directions:
//!
//! * [`collector_source`] turns the real collector into a [`ProbeSource`], so
//!   the scheduler can run it without knowing about HTTP or the keyring.
//! * [`apply`] hands a published snapshot to the UI controller.
//!
//! Nothing here spawns or polls. `main.rs` owns the worker's lifetime.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use crate::credentials::CredentialService;

use super::collector::{CredentialTickets, LimitsCollector, ProbeTarget};
use super::provider::LimitSource;
use super::providers::{ProviderMeta, ProviderProbeSettings, ProviderRegistry};
use super::runtime::ProbeDeadline;
use super::scheduler::ProbeSource;
use super::store::Attempt;
use super::transport::HttpsTransport;

/// The providers this build can probe, as their catalog ids, in catalog order.
pub fn provider_ids() -> Vec<&'static str> {
    ProviderRegistry::registry().ids()
}

/// The real probe source.
///
/// Every probe goes through [`LimitsCollector`], which reads the credential from
/// the supplied service and nowhere else. A provider this build does not know is
/// refused here rather than at the network.
pub struct CollectorSource {
    collector: LimitsCollector<HttpsTransport>,
    /// The non-secret provider knobs a probe consults. Replaced wholesale when a
    /// settings save changes them, so the worker never probes with a stale region.
    settings: Arc<RwLock<ProviderProbeSettings>>,
    /// Set by the caller to abort an in-flight probe when the worker shuts down.
    cancel: Arc<AtomicBool>,
}

impl CollectorSource {
    pub fn new(credentials: Arc<CredentialService>, tickets: CredentialTickets) -> Self {
        Self {
            collector: LimitsCollector::new(credentials, Arc::new(HttpsTransport), tickets),
            settings: Arc::new(RwLock::new(ProviderProbeSettings::default())),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn known(provider: &str) -> bool {
        ProviderRegistry::registry().get(provider).is_some()
    }

    /// Replace the probe settings the next probe reads.
    ///
    /// A poisoned lock is ignored rather than propagated: the previous settings
    /// stay in force, which is the same as a save that has not landed yet.
    pub fn update_settings(&self, settings: ProviderProbeSettings) {
        if let Ok(mut current) = self.settings.write() {
            *current = settings;
        }
    }
}

/// The current wall-clock instant in epoch milliseconds.
fn current_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

impl ProbeSource for CollectorSource {
    fn probe(&self, provider: &str, deadline: ProbeDeadline) -> Vec<Attempt> {
        let Some(target) = ProbeTarget::for_provider(provider) else {
            return Vec::new();
        };
        let meta = ProviderMeta::default();
        // Stamp the probe with the wall clock, keeping whatever region/billing
        // knobs the settings carry and clearing the one-off live flag.
        let mut settings = self
            .settings
            .read()
            .map(|settings| settings.clone())
            .unwrap_or_default();
        settings.now_ms = current_now_ms();
        settings.is_live_probe = false;
        // A row that could not even identify a source is still a row: its status
        // is what tells a reader whether to sign in or wait.
        self.collector
            .probe_all(target, deadline, &meta, &settings, &self.cancel)
    }
}

/// Merge a published limits snapshot into a controller.
///
/// The controller decides whether anything changed, so this is safe to call on
/// every delivery.
pub fn apply(
    controller: &mut crate::ui::UiController,
    limits: &super::scheduler::LimitsSnapshot,
    now_ms: i64,
) -> bool {
    let notice = match (&limits.rows, &limits.notice) {
        (rows, Some(notice)) if rows.is_empty() => Some(notice.clone()),
        _ => None,
    };
    controller.accept_limits(limits.rows.clone(), notice, now_ms)
}

/// The status a provider row carries when it was never probed.
pub fn never_probed(provider: &str) -> Attempt {
    let mut row = super::provider::LimitsProvider::new(
        provider,
        super::status::LimitStatus::NotConfigured,
        LimitSource::Oauth,
    );
    row.account_label = String::new();
    Attempt::new(row)
}

/// Whether any of a provider's credentials are configured, without reading one.
///
/// Every provider reads one or more keyring entries, and only the lane's first
/// one is named by `credential_lane`: a secondary field (`profiles`, an
/// organization id) can be the only thing a user stored. The check therefore
/// walks every id the provider names, not just the primary lane.
///
/// `authorize` raises the service's recorded generation on every call, so the
/// ticket allocator is shared and advanced for each read rather than handed a
/// fixed value.
pub fn should_probe(
    credentials: &CredentialService,
    provider: &str,
    tickets: &CredentialTickets,
) -> bool {
    let Some(target) = ProbeTarget::for_provider(provider) else {
        return false;
    };
    target.provider.credential_ids().iter().any(|id| {
        credentials
            .authorize(tickets.next(), id, |secret| !secret.is_empty())
            .is_ok_and(|present| present == Some(true))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::TestCredentialStore;

    /// The providers this build registers, in catalog order.
    const KNOWN: [&str; 35] = [
        "claude",
        "codex",
        "opencode",
        "cursor",
        "antigravity",
        "cline",
        "factory",
        "kimi",
        "grok",
        "copilot",
        "zed",
        "commandcode",
        "mimo",
        "muse",
        "zai",
        "zaiteam",
        "kiro",
        "workbuddy",
        "qoder",
        "deepseek",
        "devin",
        "minimax",
        "mistral",
        "typesafe",
        "openrouter",
        "volcengine",
        "ollama",
        "trae",
        "alibaba",
        "stepfun",
        "notion",
        "manus",
        "hark",
        "opendesign",
        "thirdparty",
    ];

    #[test]
    fn every_registered_provider_is_known() {
        for provider in KNOWN {
            assert!(CollectorSource::known(provider), "{provider} is not known");
        }
        // Every other catalog client is a usage source, not a quota source.
        for other in ["gemini", "roocode", "qodercn", ""] {
            assert!(
                !CollectorSource::known(other),
                "{other} claimed a quota lane"
            );
        }
    }

    #[test]
    fn an_unknown_provider_probes_nothing() {
        let store = TestCredentialStore::default();
        let credentials = Arc::new(CredentialService::start_test(store).expect("service"));
        let tickets = CredentialTickets::default();
        let source = CollectorSource::new(credentials, tickets);
        let rows = source.probe("gemini", ProbeDeadline::for_accounts(1));
        assert!(rows.is_empty());
    }

    #[test]
    fn a_provider_without_a_credential_is_not_enabled() {
        let store = TestCredentialStore::default();
        let credentials = CredentialService::start_test(store).expect("service");
        let tickets = CredentialTickets::default();
        for provider in KNOWN {
            assert!(
                !should_probe(&credentials, provider, &tickets),
                "{provider} was enabled without a credential"
            );
        }
        // An unknown provider is never enabled, whatever the store holds.
        assert!(!should_probe(&credentials, "gemini", &tickets));
    }

    #[test]
    fn a_provider_with_a_credential_is_enabled() {
        let store = TestCredentialStore::default();
        let credentials = CredentialService::start_test(store).expect("service");
        let tickets = CredentialTickets::default();
        credentials
            .set(
                1,
                &crate::credentials::stable_credential_id("claude-oauth"),
                crate::credentials::CredentialMaterial::from_secret_bytes(b"token".to_vec())
                    .expect("material"),
            )
            .expect("store");
        assert!(should_probe(&credentials, "claude", &tickets));
        // The codex credential was never stored.
        assert!(!should_probe(&credentials, "codex", &tickets));
    }

    #[test]
    fn a_secondary_credential_id_alone_enables_a_provider() {
        // OpenRouter reads a fixed key *and* a profiles map; a user who stored
        // only the map is still configured. The same holds for Volcengine's
        // separate key fields.
        for logical in [
            "providers/openrouter/profiles",
            "providers/volcengine/apiKey",
            "providers/minimax/profiles",
        ] {
            let store = TestCredentialStore::default();
            let credentials = CredentialService::start_test(store).expect("service");
            let tickets = CredentialTickets::default();
            credentials
                .set(
                    1,
                    &crate::credentials::stable_credential_id(logical),
                    crate::credentials::CredentialMaterial::from_secret_bytes(
                        b"secondary".to_vec(),
                    )
                    .expect("material"),
                )
                .expect("store");
            let provider = logical
                .strip_prefix("providers/")
                .and_then(|rest| rest.split('/').next())
                .expect("provider");
            // The team key's namespace spells the provider `zaiTeam`.
            let provider = match provider {
                "zaiTeam" => "zaiteam",
                other => other,
            };
            assert!(
                should_probe(&credentials, provider, &tickets),
                "{logical} did not enable {provider}"
            );
        }
    }

    #[test]
    fn a_never_probed_row_is_not_configured() {
        let attempt = never_probed("claude");
        assert_eq!(
            attempt.provider.status,
            crate::limits::status::LimitStatus::NotConfigured
        );
        assert!(attempt.provider.windows.is_empty());
    }
}
