//! Fresh-install limits seeding and startup filtering.
//!
//! Ports `limitProvidersForDetectedClients` from
//! `src/shared/limits/providers.js`. The upstream rule is deliberately narrow:
//! only a provider mapped from a *currently detected* local source is seeded on
//! a fresh install, because usage-derived client status can stay active after a
//! source disappears. The order is the upstream catalog order, never the order
//! discovery happened to report.

use crate::catalog::Catalog;
use std::collections::BTreeSet;

/// The providers mapped from the detected client ids, in catalog order.
///
/// A client without a limits provider (for example `gemini`) contributes
/// nothing, and several clients that map to one provider (`droid` -> `factory`,
/// `qodercn` and `qoder` -> `qoder`) contribute one entry.
pub fn limit_providers_for_detected_clients<'a>(
    catalog: &'a Catalog,
    detected_clients: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
    let detected = detected_clients
        .into_iter()
        .filter_map(|client| catalog.provider_for_client(client))
        .map(|provider| provider.id.as_str())
        .collect::<BTreeSet<_>>();
    catalog
        .providers
        .iter()
        .map(|provider| provider.id.as_str())
        .filter(|id| detected.contains(*id))
        .collect()
}

/// The registered providers to probe, honouring a configured selection.
///
/// `None` keeps every registered provider, which is what an existing settings
/// file without `limitProviders` deserves. An explicit list filters the
/// registered set and preserves its order, so a saved order can never reorder
/// probes and an unknown id is simply ignored.
pub fn active_limit_providers(
    configured: Option<&[String]>,
    registered: &[&'static str],
) -> Vec<&'static str> {
    let Some(configured) = configured else {
        return registered.to_vec();
    };
    registered
        .iter()
        .copied()
        .filter(|provider| configured.iter().any(|id| id.as_str() == *provider))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detected_clients_collapse_to_their_providers_in_catalog_order() {
        let catalog = crate::catalog::catalog();
        let providers = limit_providers_for_detected_clients(
            catalog,
            ["qodercn", "droid", "gemini", "qoder", "codex", "claude"],
        );
        // Input order is scrambled; upstream catalog order wins, `gemini` has no
        // limits side, and each provider appears once.
        assert_eq!(providers, ["claude", "codex", "factory", "qoder"]);
    }

    #[test]
    fn a_client_without_a_limits_provider_is_excluded() {
        let catalog = crate::catalog::catalog();
        assert!(limit_providers_for_detected_clients(catalog, ["gemini"]).is_empty());
        assert!(limit_providers_for_detected_clients(catalog, Vec::<&str>::new()).is_empty());
    }

    #[test]
    fn absent_selection_keeps_every_registered_provider() {
        let registered = ["claude", "codex"];
        assert_eq!(
            active_limit_providers(None, &registered),
            vec!["claude", "codex"]
        );
    }

    #[test]
    fn an_explicit_selection_filters_in_registered_order() {
        let registered = ["claude", "codex"];
        let configured = vec!["codex".to_owned(), "unknown".to_owned()];
        assert_eq!(
            active_limit_providers(Some(&configured), &registered),
            ["codex"]
        );

        let empty: Vec<String> = Vec::new();
        assert!(active_limit_providers(Some(&empty), &registered).is_empty());
    }
}
