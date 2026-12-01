//! The collector: credential → transport → mapped rows.
//!
//! Ports `collectLimitProviders` from `src/shared/limits/collector.js` and the
//! `probe` half of `providers/claude/limits.js` / `providers/codex/limits.js`.
//!
//! Two boundaries are absolute:
//!
//! * The credential comes from [`CredentialService`] and nowhere else. There is
//!   no plaintext fallback, no environment lookup and no file lane. When the
//!   keyring has no entry the outcome is `notConfigured`, not an attempt at a
//!   different source.
//! * A probe cannot be started by a UI event. [`LimitsCollector::probe`] is
//!   reached only from a [`super::runtime::Trigger`] path, and the transport is
//!   injected, so a test can prove no request is made.
//!
//! Nothing in this module formats, compares or stores a credential, and no error
//! carries one.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::credentials::{CredentialError, CredentialMaterial, CredentialService};

use super::providers::{
    self, CredentialReader, LimitProvider, ProbeContext, ProviderMeta, ProviderProbeSettings,
    ProviderRegistry, SecretVisitor,
};
use super::runtime::ProbeDeadline;
use super::status::LimitStatus;
use super::store::Attempt;
use super::transport::LimitsTransport;

/// The credential-service generation ticket.
///
/// The service treats a generation as a monotonic ticket: every request *raises*
/// the recorded generation and a lower one is refused as stale
/// (`check_generation`). A read is therefore not free — it consumes a ticket —
/// so the collector cannot invent a constant. It shares the application's
/// counter, which is what [`CredentialTickets::next`] does. Spec §3.2.
#[derive(Debug, Clone, Default)]
pub struct CredentialTickets {
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl CredentialTickets {
    pub fn new(start: u64) -> Self {
        Self {
            generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(start)),
        }
    }

    /// Allocate the next ticket. Monotonic, so it never regresses.
    pub fn next(&self) -> u64 {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .saturating_add(1)
    }

    /// The most recently allocated ticket.
    pub fn current(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// One provider the collector knows how to probe.
#[derive(Clone, Copy)]
pub struct ProbeTarget {
    pub provider: &'static dyn LimitProvider,
}

impl ProbeTarget {
    pub const CLAUDE: Self = Self {
        provider: &providers::claude::CLAUDE,
    };
    pub const CODEX: Self = Self {
        provider: &providers::codex::CODEX,
    };

    /// Every registered target, in catalog order.
    pub fn all() -> Vec<Self> {
        ProviderRegistry::registry()
            .all()
            .iter()
            .map(|provider| Self {
                provider: *provider,
            })
            .collect()
    }

    pub fn for_provider(provider: &str) -> Option<Self> {
        ProviderRegistry::registry()
            .get(provider)
            .map(|provider| Self { provider })
    }
}

impl std::fmt::Debug for ProbeTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProbeTarget")
            .field("provider", &self.provider.id())
            .finish()
    }
}

impl PartialEq for ProbeTarget {
    fn eq(&self, other: &Self) -> bool {
        self.provider.id() == other.provider.id()
    }
}

impl Eq for ProbeTarget {}

/// The collector. Owns no thread and runs no loop; a caller drives it.
#[derive(Debug)]
pub struct LimitsCollector<T: LimitsTransport> {
    credentials: Arc<CredentialService>,
    transport: Arc<T>,
    tickets: CredentialTickets,
}

/// A [`CredentialReader`] over the service and this collector's ticket counter.
///
/// Every read takes the next ticket and borrows the secret only for the nested
/// callback, so nothing is held or copied beyond the stack frame.
struct ServiceCredentialReader<'a> {
    credentials: &'a CredentialService,
    tickets: &'a CredentialTickets,
}

impl CredentialReader for ServiceCredentialReader<'_> {
    fn with_secrets(&self, ids: &[String], f: SecretVisitor<'_>) -> Result<(), CredentialError> {
        // Read one credential and recurse inside `authorize`'s callback, so each
        // secret stays borrowed only while its own callback is on the stack and
        // is zeroed the moment that callback returns. The buffer holds references
        // (never copies of the bytes) and is built inside the callback, so it can
        // never outlive the secret it points into.
        fn read(
            reader: &ServiceCredentialReader<'_>,
            ids: &[String],
            parent: &[Option<&[u8]>],
            f: SecretVisitor<'_>,
        ) -> Result<(), CredentialError> {
            let Some((id, rest)) = ids.split_first() else {
                f(parent);
                return Ok(());
            };
            let found = reader.credentials.authorize(
                reader.tickets.next(),
                id,
                |secret| -> Result<(), CredentialError> {
                    let mut buffer: Vec<Option<&[u8]>> = Vec::with_capacity(parent.len() + 1);
                    for item in parent {
                        buffer.push(*item);
                    }
                    buffer.push((!secret.is_empty()).then_some(secret));
                    read(reader, rest, &buffer, &mut *f)
                },
            )?;
            match found {
                Some(outcome) => outcome,
                // A missing entry is an absent credential, not an error.
                None => {
                    let mut buffer: Vec<Option<&[u8]>> = Vec::with_capacity(parent.len() + 1);
                    for item in parent {
                        buffer.push(*item);
                    }
                    buffer.push(None);
                    read(reader, rest, &buffer, &mut *f)
                }
            }
        }
        let empty: [Option<&[u8]>; 0] = [];
        read(self, ids, &empty, f)
    }

    fn has_credential(&self, id: &str) -> bool {
        self.credentials
            .authorize(self.tickets.next(), id, |secret| !secret.is_empty())
            .is_ok_and(|present| present == Some(true))
    }

    fn update_secret(&self, id: &str, secret: &[u8]) -> Result<(), CredentialError> {
        let material = CredentialMaterial::from_secret_bytes(secret.to_vec())?;
        self.credentials
            .set(self.tickets.next(), id, material)
            .map(drop)
    }
}

impl<T: LimitsTransport> LimitsCollector<T> {
    pub fn new(
        credentials: Arc<CredentialService>,
        transport: Arc<T>,
        tickets: CredentialTickets,
    ) -> Self {
        Self {
            credentials,
            transport,
            tickets,
        }
    }

    /// Probe every account `target` serves.
    ///
    /// Never panics, never retries and never sleeps: the caller schedules it. A
    /// probe that cannot read a credential makes no request at all, so a missing
    /// keyring entry cannot look like a network failure.
    pub fn probe_all(
        &self,
        target: ProbeTarget,
        deadline: ProbeDeadline,
        meta: &ProviderMeta,
        settings: &ProviderProbeSettings,
        cancel: &AtomicBool,
    ) -> Vec<Attempt> {
        let reader = ServiceCredentialReader {
            credentials: self.credentials.as_ref(),
            tickets: &self.tickets,
        };
        let ctx = ProbeContext {
            credentials: &reader,
            transport: self.transport.as_ref(),
            deadline,
            cancel,
            settings,
            meta,
        };
        target.provider.probe_accounts(&ctx)
    }

    /// Probe one provider and return its first attempt.
    ///
    /// A thin wrapper over [`Self::probe_all`] for callers that want a single
    /// row; a provider with no attempts yields an `unavailable` row.
    pub fn probe(
        &self,
        target: ProbeTarget,
        deadline: ProbeDeadline,
        meta: &ProviderMeta,
    ) -> Attempt {
        let settings = ProviderProbeSettings::default();
        let cancel = AtomicBool::new(false);
        self.probe_all(target, deadline, meta, &settings, &cancel)
            .into_iter()
            .next()
            .unwrap_or_else(|| {
                providers::failure(
                    target.provider.id(),
                    LimitStatus::Unavailable,
                    target.provider.credential_lane().source,
                    meta,
                )
            })
    }

    /// The targets this build can probe, in catalog order.
    pub fn targets() -> Vec<ProbeTarget> {
        ProbeTarget::all()
    }
}

#[cfg(test)]
mod tests;
