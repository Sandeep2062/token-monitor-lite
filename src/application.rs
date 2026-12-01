//! Validated, secret-free application settings boundary. Filesystem paths stay
//! in discovery-owned candidates and never enter settings views or diagnostics.

use crate::aggregation::BucketTimezone;
use crate::config::{Preferences, ProviderLimitsSettings};
use crate::credentials::{
    CredentialError, CredentialMaterial, CredentialService, stable_credential_id,
    stable_operation_id,
};
use crate::discovery::{DiscoveryReport, HostPaths, discover};
use crate::migration::{
    StagedCredentialImport, prepare_staged_credentials, recover_staged_credentials,
    stage_and_validate,
};
use crate::runtime::{Monitor, MonitorSettings, MonitorSnapshot};
use crate::sources::SourceFormat;
use crate::storage::{
    ActivationState, CredentialOperation, CredentialOperationKind, CredentialOperationState,
    ImportState, NativeSettings, PreserveState, StoreError, StoreHandle, StoreSnapshot,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use thiserror::Error;

const COMMAND_CAPACITY: usize = 8;

/// The logical keyring ids the eight non-OAuth limits providers read.
///
/// The two OAuth providers (`claude`, `codex`) keep their own sign-in flows; this
/// list is the credential surface the Settings view can write directly. The ids
/// match what each provider's `credential_ids` names, and are the only ids the
/// save command accepts, so a typo can never write an unrelated keyring entry.
pub const LIMIT_CREDENTIAL_LOGICAL_IDS: &[&str] = &[
    "providers/cline/apiKey",
    "providers/copilot/apiToken",
    "providers/copilot/enterpriseHost",
    "providers/cursor/cookie",
    "providers/factory/apiKey",
    "providers/hark/cookie",
    "providers/kimi/apiKey",
    "providers/kimi/webAccessToken",
    "providers/mimo/cookie",
    "providers/opencode/apiKey",
    "providers/antigravity/credentials",
    "providers/grok/bearerToken",
    "providers/workbuddy/accessToken",
    "providers/workbuddy/userId",
    "providers/workbuddy/enterpriseId",
    "providers/workbuddy/realm",
    "providers/workbuddy/domain",
    "providers/zai/apiKey",
    "providers/zaiTeam/apiKey",
    "providers/zaiTeam/organizationId",
    "providers/zaiTeam/projectId",
    "providers/deepseek/apiKey",
    "providers/deepseek/webToken",
    "providers/minimax/apiKey",
    "providers/minimax/profiles",
    "providers/mistral/cookie",
    "providers/openrouter/apiKey",
    "providers/openrouter/profiles",
    "providers/volcengine/accessKeyId",
    "providers/volcengine/secretAccessKey",
    "providers/volcengine/apiKey",
    "providers/volcengine/agentAccessKeyId",
    "providers/volcengine/agentSecretAccessKey",
    "providers/stepfun/token",
];

/// The providers this build can save a credential for, keyed by catalog id.
const SAVEABLE_PROVIDERS: &[&str] = &[
    "antigravity",
    "cline",
    "copilot",
    "cursor",
    "factory",
    "grok",
    "hark",
    "kimi",
    "mimo",
    "opencode",
    "workbuddy",
    "zai",
    "zaiteam",
    "deepseek",
    "minimax",
    "mistral",
    "openrouter",
    "volcengine",
    "stepfun",
];

/// One credential field a save command writes.
///
/// The value is a [`CredentialMaterial`], which prints `[redacted]`, so this
/// struct is safe in a `Debug` log or a snapshot. `None` means "clear this
/// field": the keyring entry is deleted rather than stored empty.
#[derive(Debug)]
pub struct ProviderCredentialEntry {
    pub logical_id: String,
    pub value: Option<CredentialMaterial>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsField {
    Revision,
    EnabledClients,
    Timezone,
    Sources,
    ExportFolder,
    Appearance,
    Currency,
    Language,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsReason {
    Stale,
    Duplicate,
    Unsupported,
    InvalidTimezone,
    Unavailable,
    /// The export folder does not exist or is not a directory.
    InvalidFolder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsIssue {
    pub field: SettingsField,
    pub reason: SettingsReason,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SettingsValidationError {
    issues: Vec<SettingsIssue>,
}

impl SettingsValidationError {
    pub fn issues(&self) -> &[SettingsIssue] {
        &self.issues
    }

    pub fn has(&self, field: SettingsField, reason: SettingsReason) -> bool {
        self.issues.contains(&SettingsIssue { field, reason })
    }
}

impl fmt::Debug for SettingsValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SettingsValidationError")
            .field("issues", &self.issues)
            .finish()
    }
}

impl fmt::Display for SettingsValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "settings validation failed ({} issues)",
            self.issues.len()
        )
    }
}

impl std::error::Error for SettingsValidationError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceChoice {
    pub id: String,
    pub client: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsView {
    pub revision: u64,
    pub enabled_clients: Vec<String>,
    pub timezone: String,
    pub selected_source_ids: Vec<String>,
    pub sources: Vec<SourceChoice>,
    pub close_to_tray: bool,
    /// `None` means auto-export is off.
    pub export_folder: Option<String>,
    pub export_interval_seconds: u64,
    /// Every appearance, currency, language and collection value.
    pub appearance: crate::settings::SettingsValues,
    /// Home modules the user hid.
    pub hidden_home_modules: Vec<crate::settings::HomeModule>,
    /// The limits providers the user or a fresh install selected, if tracked.
    pub limit_providers: Option<Vec<String>>,
    /// The non-secret per-provider region/billing knobs, as saved.
    pub provider_settings: ProviderLimitsSettings,
}

impl SettingsView {
    pub fn open_draft(&self) -> SettingsDraft {
        SettingsDraft {
            base_revision: self.revision,
            enabled_clients: self.enabled_clients.clone(),
            timezone: self.timezone.clone(),
            selected_source_ids: self.selected_source_ids.clone(),
            close_to_tray: self.close_to_tray,
            export_folder: self.export_folder.clone(),
            export_interval_seconds: self.export_interval_seconds,
            appearance: self.appearance.clone(),
            hidden_home_modules: self.hidden_home_modules.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsDraft {
    pub base_revision: u64,
    pub enabled_clients: Vec<String>,
    pub timezone: String,
    pub selected_source_ids: Vec<String>,
    pub close_to_tray: bool,
    pub export_folder: Option<String>,
    pub export_interval_seconds: u64,
    pub appearance: crate::settings::SettingsValues,
    /// Modules the user hid. Kept apart from `appearance.home_modules`, which is
    /// the *shown* order, so hiding does not renumber what a reader sees.
    pub hidden_home_modules: Vec<crate::settings::HomeModule>,
}

/// Home modules the user hid, from the stored CSV.
///
/// Unknown ids drop out of the *view* but stay in the document: a save rewrites
/// this field from what the UI knows, so an id from a newer version is only lost
/// once the user opts to save a module list that cannot represent it.
pub fn read_hidden_modules(
    preferences: &crate::config::Preferences,
) -> Vec<crate::settings::HomeModule> {
    let Some(raw) = preferences.get_str(crate::settings::HIDDEN_HOME_MODULES_FIELD) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for id in raw.split(',') {
        if let Some(module) = crate::settings::HomeModule::parse(id)
            && !out.contains(&module)
        {
            out.push(module);
        }
    }
    out
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SettingsEditorError {
    #[error("native settings document is invalid")]
    InvalidDocument,
}

pub struct SettingsEditor {
    preferences: Preferences,
    view: SettingsView,
    candidate_ids: BTreeSet<String>,
    candidate_clients: BTreeMap<String, String>,
}

impl SettingsEditor {
    pub fn new(
        discovery: &DiscoveryReport,
        snapshot: &StoreSnapshot,
    ) -> Result<Self, SettingsEditorError> {
        let preferences: Preferences = match &snapshot.settings {
            Some(settings) => serde_json::from_slice(settings.json_bytes())
                .map_err(|_| SettingsEditorError::InvalidDocument)?,
            None => {
                serde_json::from_slice(b"{}").map_err(|_| SettingsEditorError::InvalidDocument)?
            }
        };
        let sources = discovery
            .sources
            .iter()
            .map(|source| SourceChoice {
                id: source.source_id.as_storage_key(),
                client: source_client(source.format).to_owned(),
            })
            .collect::<Vec<_>>();
        let candidate_ids: BTreeSet<String> =
            sources.iter().map(|source| source.id.clone()).collect();
        if candidate_ids.len() != sources.len() {
            return Err(SettingsEditorError::InvalidDocument);
        }
        let candidate_clients = sources
            .iter()
            .map(|source| (source.id.clone(), source.client.clone()))
            .collect();
        let enabled_clients = preferences.clients().map(parse_clients).unwrap_or_default();
        let timezone = preferences.timezone().unwrap_or("UTC").to_owned();
        let selected_source_ids = preferences
            .native_source_ids()
            .unwrap_or_default()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let view = SettingsView {
            revision: snapshot.settings_revision,
            enabled_clients,
            timezone,
            selected_source_ids,
            sources,
            close_to_tray: preferences.close_to_tray(),
            export_folder: preferences.export_folder().map(str::to_owned),
            export_interval_seconds: preferences.export_interval_seconds(),
            appearance: crate::settings::SettingsValues::read(&preferences),
            hidden_home_modules: read_hidden_modules(&preferences),
            limit_providers: preferences
                .limit_providers()
                .map(|providers| providers.into_iter().map(str::to_owned).collect()),
            provider_settings: preferences.provider_limits_settings(),
        };
        Ok(Self {
            preferences,
            view,
            candidate_ids,
            candidate_clients,
        })
    }

    pub fn view(&self) -> &SettingsView {
        &self.view
    }

    pub fn open_draft(&self) -> SettingsDraft {
        self.view.open_draft()
    }

    pub fn validate(
        &self,
        draft: &SettingsDraft,
    ) -> Result<NativeSettings, SettingsValidationError> {
        if draft.base_revision != self.view.revision {
            return Err(SettingsValidationError {
                issues: vec![SettingsIssue {
                    field: SettingsField::Revision,
                    reason: SettingsReason::Stale,
                }],
            });
        }

        let mut issues = Vec::new();
        let mut clients = BTreeSet::new();
        for client in &draft.enabled_clients {
            if !clients.insert(client.as_str()) {
                push_issue(
                    &mut issues,
                    SettingsField::EnabledClients,
                    SettingsReason::Duplicate,
                );
            }
            if !crate::catalog::tracks_client(client) {
                push_issue(
                    &mut issues,
                    SettingsField::EnabledClients,
                    SettingsReason::Unsupported,
                );
            }
        }
        if BucketTimezone::from_str(&draft.timezone).is_err() {
            push_issue(
                &mut issues,
                SettingsField::Timezone,
                SettingsReason::InvalidTimezone,
            );
        }
        let mut selected = BTreeSet::new();
        for source in &draft.selected_source_ids {
            if !selected.insert(source.as_str()) {
                push_issue(
                    &mut issues,
                    SettingsField::Sources,
                    SettingsReason::Duplicate,
                );
            }
            let unavailable = !self.candidate_ids.contains(source)
                || self
                    .candidate_clients
                    .get(source)
                    .is_some_and(|client| client != "mixed" && !clients.contains(client.as_str()));
            if unavailable {
                push_issue(
                    &mut issues,
                    SettingsField::Sources,
                    SettingsReason::Unavailable,
                );
            }
        }
        // An export folder that is set must exist: a typo would otherwise turn
        // auto-export into a permanent, silent failure. `None` (off) is always
        // valid, which is what makes turning it off a way out of a bad path.
        if let Some(folder) = draft.export_folder.as_deref()
            && !folder.trim().is_empty()
        {
            let path = std::path::Path::new(folder.trim());
            if !path.is_dir() {
                push_issue(
                    &mut issues,
                    SettingsField::ExportFolder,
                    SettingsReason::InvalidFolder,
                );
            }
        }
        if !issues.is_empty() {
            return Err(SettingsValidationError { issues });
        }

        let export = crate::config::ExportEdits {
            folder: draft
                .export_folder
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
            interval_seconds: draft.export_interval_seconds,
        };
        let sections = crate::config::SectionEdits {
            home_modules: &draft.appearance.home_modules,
            hidden_home_modules: &draft.hidden_home_modules,
            theme_colors: &draft.appearance.theme_colors,
            currency_rates: &draft.appearance.currency_rates,
            model_aliases: &draft.appearance.model_aliases,
            custom_pricing: &draft.appearance.custom_pricing,
            subscriptions: &draft.appearance.subscriptions,
        };
        let bytes = self
            .preferences
            .with_native_edits(
                &draft.enabled_clients,
                &draft.timezone,
                &draft.selected_source_ids,
                draft.close_to_tray,
                &export,
                &crate::settings::SettingsEdits {
                    theme: draft.appearance.theme,
                    density: draft.appearance.density,
                    motion: draft.appearance.motion,
                    language: draft.appearance.language,
                    currency: draft.appearance.currency,
                    units: draft.appearance.units,
                    rate_mode: draft.appearance.rate_mode,
                    window_behavior: draft.appearance.window_behavior,
                    tray_mode: draft.appearance.tray_mode,
                    tray_content: draft.appearance.tray_content,
                    background_opacity: draft.appearance.background_opacity,
                    limits_enabled: draft.appearance.limits_enabled,
                    limits_refresh_mode: draft.appearance.limits_refresh_mode,
                    limits_refresh_ms: draft.appearance.limits_refresh_ms,
                    show_limit_used: draft.appearance.show_limit_used,
                    mask_limit_emails: draft.appearance.mask_limit_emails,
                    alias_grouping: draft.appearance.alias_grouping,
                    start_at_login: draft.appearance.start_at_login,
                    window_shortcut: draft.appearance.window_shortcut.clone(),
                },
            )
            .and_then(|scalars| {
                // Apply the collection sections on top of the scalar write, so a
                // single save is one document rather than two racing ones.
                let merged = crate::config::Preferences::from_bytes(&scalars)?;
                merged.with_section_edits(&sections)
            })
            .map_err(|_| SettingsValidationError {
                issues: vec![SettingsIssue {
                    field: SettingsField::Revision,
                    reason: SettingsReason::Stale,
                }],
            })?;
        NativeSettings::from_json_bytes(&bytes).map_err(|_| SettingsValidationError {
            issues: vec![SettingsIssue {
                field: SettingsField::EnabledClients,
                reason: SettingsReason::Unsupported,
            }],
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportReportItemView {
    pub artifact_kind: String,
    pub preservation: PreserveState,
    pub import: ImportState,
    pub activation: ActivationState,
    pub records: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReportView {
    pub items: Vec<ImportReportItemView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceAvailability {
    Monitoring,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialAvailability {
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CredentialStatus {
    pub availability: CredentialAvailability,
    pub pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplicationNotice {
    InvalidSettings(SettingsValidationError),
    Conflict,
    StorageUnavailable,
    MonitorUnavailable,
    DiscoveryUnavailable,
}

#[derive(Clone)]
pub struct ApplicationSnapshot {
    pub revision: u64,
    pub settings: SettingsView,
    pub draft: Option<SettingsDraft>,
    pub import_report: ImportReportView,
    pub monitor: Option<Arc<MonitorSnapshot>>,
    pub source_availability: SourceAvailability,
    pub credential_status: CredentialStatus,
    pub notice: Option<ApplicationNotice>,
    /// Provider quota as the limits lane last published it.
    pub limits: crate::limits::scheduler::LimitsSnapshot,
    /// The non-secret provider knobs, so Settings can show and edit them.
    pub provider_settings: ProviderLimitsSettings,
    /// Persisted daily history, so Trends reads the ~370-day record rather than
    /// only what the current scan happens to see.
    pub daily_history: Vec<crate::history::DailyRecord>,
    /// The logical ids that currently hold a non-empty secret in the keyring.
    ///
    /// Only the ids, never the bytes: this is what lets Settings mark a field as
    /// configured without a secret crossing into the UI.
    pub configured_limit_credentials: BTreeSet<String>,
    /// A short, redacted status or error message for the Settings surface.
    pub limit_credential_notice: Option<String>,
    /// A monotonic `(sequence, provider)` stamped when a credential save or clear
    /// landed, so `main.rs` can trigger a probe or clear that exact provider.
    pub credential_probe_event: Option<(u64, String)>,
}

/// Persisted daily history for the current local day.
///
/// A read failure yields an empty history rather than failing the snapshot: Trend
/// history is presentation, and losing it must not take the window down.
fn initial_daily_history(store: &StoreHandle) -> Vec<crate::history::DailyRecord> {
    use chrono::Datelike;
    let today = chrono::Local::now().date_naive();
    let _ = (today.year(), today.month(), today.day());
    store
        .daily_history(chrono::Local::now().date_naive())
        .unwrap_or_default()
}

impl fmt::Debug for ApplicationSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApplicationSnapshot")
            .field("revision", &self.revision)
            .field("settings", &self.settings)
            .field("draft", &self.draft)
            .field("import_report", &self.import_report)
            .field("monitor", &self.monitor.as_ref().map(|_| "[redacted]"))
            .field("source_availability", &self.source_availability)
            .field("credential_status", &self.credential_status)
            .field("notice", &self.notice)
            .field("provider_settings", &self.provider_settings)
            .field(
                "configured_limit_credentials",
                &self.configured_limit_credentials,
            )
            .field("limit_credential_notice", &self.limit_credential_notice)
            .field("credential_probe_event", &self.credential_probe_event)
            .finish()
    }
}

/// Only `Debug` is derived: a credential save carries [`CredentialMaterial`],
/// which has no `PartialEq` and prints `[redacted]` in `Debug`. Every other
/// variant stays constructible and comparable by its own fields.
#[derive(Debug)]
pub enum ApplicationCommand {
    /// Boxed: the draft now carries every settings collection, so it is much
    /// larger than the other variants.
    SaveSettings(Box<SettingsDraft>),
    CancelSettings {
        base_revision: u64,
    },
    Refresh,
    /// Write the export file set to this folder now.
    ExportNow {
        folder: std::path::PathBuf,
    },
    /// Run one automatic export if the cadence is due.
    AutoExport,
    /// Write or clear a provider's credentials, and optionally its non-secret
    /// settings, in one command.
    SaveProviderCredentials {
        provider: String,
        entries: Vec<ProviderCredentialEntry>,
        settings: Option<ProviderLimitsSettings>,
    },
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ApplicationError {
    #[error("application discovery failed")]
    Discovery,
    #[error("application migration failed")]
    Migration,
    #[error("application storage could not open")]
    StorageOpen,
    #[error("application settings are unavailable")]
    InvalidSettings,
    #[error("application worker could not start")]
    WorkerStart,
    #[error("application credential worker could not start")]
    CredentialWorkerStart,
    #[error("application worker is unavailable")]
    WorkerPanicked,
    #[error("application storage shutdown failed")]
    StorageShutdown,
    #[error("application credential shutdown failed")]
    CredentialShutdown,
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ApplicationSubmitError {
    #[error("application command queue is busy")]
    Busy,
    #[error("application service is closed")]
    Closed,
}

enum WorkerCommand {
    User(ApplicationCommand),
    MonitorPublished,
    Shutdown(SyncSender<Result<(), ApplicationError>>),
}

struct ApplicationInner {
    sender: SyncSender<WorkerCommand>,
    latest: Arc<RwLock<Arc<ApplicationSnapshot>>>,
    /// Bumped every time a snapshot is published.
    ///
    /// Read by callers that want to know whether anything new exists without
    /// taking a lock.
    published: Arc<AtomicU64>,
    /// Called after each publish, from the application worker thread.
    ///
    /// This is what makes the UI event-driven: the desktop registers a callback
    /// that posts to Slint's event loop, so a tick exists only when there is
    /// something to draw. The application crate stays free of Slint — the callback
    /// is an opaque `Fn()` — which is also why the headless agent, which never
    /// sets one, is unaffected.
    observer: ObserverSlot,
    stopped: Mutex<bool>,
    join: Mutex<Option<JoinHandle<()>>>,
    /// A second handle to the one credential worker, so the limits lane can read
    /// a credential without starting a keyring thread of its own.
    credentials: CredentialService,
}

impl ApplicationInner {
    fn stop_and_join(&self) -> Result<(), ApplicationError> {
        let response = {
            let mut stopped = self
                .stopped
                .lock()
                .map_err(|_| ApplicationError::WorkerPanicked)?;
            if *stopped {
                None
            } else {
                *stopped = true;
                let (sender, receiver) = mpsc::sync_channel(1);
                self.sender
                    .send(WorkerCommand::Shutdown(sender))
                    .map_err(|_| ApplicationError::WorkerPanicked)?;
                Some(receiver)
            }
        };
        let worker_result = response
            .map(|receiver| {
                receiver
                    .recv()
                    .map_err(|_| ApplicationError::WorkerPanicked)
            })
            .transpose()?
            .unwrap_or(Ok(()));
        if let Some(join) = self
            .join
            .lock()
            .map_err(|_| ApplicationError::WorkerPanicked)?
            .take()
        {
            join.join().map_err(|_| ApplicationError::WorkerPanicked)?;
        }
        worker_result
    }
}

impl Drop for ApplicationInner {
    fn drop(&mut self) {
        if let Ok(stopped) = self.stopped.get_mut()
            && !*stopped
        {
            *stopped = true;
            let (sender, _) = mpsc::sync_channel(1);
            let _ = self.sender.send(WorkerCommand::Shutdown(sender));
        }
        if let Ok(join) = self.join.get_mut()
            && let Some(join) = join.take()
        {
            let _ = join.join();
        }
    }
}

/// A publish observer: cheap, `Send`, and never blocking on a lock it does not own.
///
/// Aliased because the type appears in three places and the raw form trips
/// `clippy::type_complexity` — and, more usefully, because a reader should see one
/// name for "the thing that is told a snapshot exists".
pub type PublishObserver = Arc<dyn Fn() + Send + Sync>;
type ObserverSlot = Arc<Mutex<Option<PublishObserver>>>;

#[derive(Clone)]
pub struct ApplicationService {
    inner: Arc<ApplicationInner>,
}

impl fmt::Debug for ApplicationService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApplicationService { state: [redacted] }")
    }
}

impl ApplicationService {
    /// Resolve current inputs, stage/adopt a first-run legacy installation once,
    /// then start the bounded application lane.
    pub fn bootstrap(inputs: HostPaths) -> Result<Self, ApplicationError> {
        let discovery = discover(&inputs).map_err(|_| ApplicationError::Discovery)?;
        let (store, stored) = StoreHandle::open(discovery.native.clone())
            .map_err(|_| ApplicationError::StorageOpen)?;
        let credentials =
            CredentialService::start().map_err(|_| ApplicationError::CredentialWorkerStart)?;
        let mut credential_generation = 0;
        let credential_status = bootstrap_credentials(
            &discovery,
            &store,
            &credentials,
            &mut credential_generation,
            &stored,
        )?;
        // A fresh install seeds only the limits providers whose local source was
        // detected, in upstream catalog order. An existing settings row is never
        // overwritten, even one with an explicit empty selection, and an empty
        // detection writes nothing so first-run tests keep revision 0.
        let post_migration = store
            .snapshot()
            .map_err(|_| ApplicationError::StorageOpen)?;
        if post_migration.settings.is_none()
            && post_migration.import_runs.is_empty()
            && post_migration.pending_credential_imports.is_empty()
        {
            let seeded = crate::limits::seeding::limit_providers_for_detected_clients(
                crate::catalog::catalog(),
                discovery
                    .sources
                    .iter()
                    .map(|source| source_client(source.format)),
            );
            if !seeded.is_empty() {
                let preferences: Preferences =
                    serde_json::from_slice(b"{}").map_err(|_| ApplicationError::InvalidSettings)?;
                let bytes = preferences
                    .with_limit_providers_seeded(&seeded)
                    .map_err(|_| ApplicationError::InvalidSettings)?;
                let settings = NativeSettings::from_json_bytes(&bytes)
                    .map_err(|_| ApplicationError::InvalidSettings)?;
                store
                    .save_settings(0, settings)
                    .map_err(|_| ApplicationError::StorageOpen)?;
            }
        }
        Self::start_with_inputs(
            discovery,
            store,
            credentials,
            credential_status,
            credential_generation,
            Some(inputs),
        )
    }

    pub fn start(discovery: DiscoveryReport, store: StoreHandle) -> Result<Self, ApplicationError> {
        let credentials =
            CredentialService::start().map_err(|_| ApplicationError::CredentialWorkerStart)?;
        let stored = store
            .snapshot()
            .map_err(|_| ApplicationError::InvalidSettings)?;
        let credential_status = credential_status(&stored, CredentialAvailability::Available);
        Self::start_with_inputs(discovery, store, credentials, credential_status, 0, None)
    }

    fn start_with_inputs(
        discovery: DiscoveryReport,
        store: StoreHandle,
        credentials: CredentialService,
        credential_status: CredentialStatus,
        mut credential_generation: u64,
        inputs: Option<HostPaths>,
    ) -> Result<Self, ApplicationError> {
        let stored = store
            .snapshot()
            .map_err(|_| ApplicationError::InvalidSettings)?;
        let editor = SettingsEditor::new(&discovery, &stored)
            .map_err(|_| ApplicationError::InvalidSettings)?;
        // Populate the configured set from the keyring without reading a secret
        // into this snapshot: only the presence of each logical id is recorded.
        let configured_limit_credentials =
            scan_configured_limit_credentials(&credentials, &mut credential_generation);
        let initial = Arc::new(ApplicationSnapshot {
            revision: 1,
            settings: editor.view().clone(),
            draft: None,
            import_report: import_report(&stored),
            monitor: None,
            source_availability: SourceAvailability::Unavailable,
            credential_status,
            notice: None,
            limits: crate::limits::scheduler::LimitsSnapshot::default(),
            provider_settings: editor.view().provider_settings.clone(),
            daily_history: initial_daily_history(&store),
            configured_limit_credentials,
            limit_credential_notice: None,
            credential_probe_event: None,
        });
        let configured_limit_credentials = initial.configured_limit_credentials.clone();
        let latest = Arc::new(RwLock::new(initial));
        let published = Arc::new(AtomicU64::new(1));
        let observer: ObserverSlot = Arc::new(Mutex::new(None));
        let (sender, receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
        let pending_monitor = Arc::new(Mutex::new(None));
        let state = ApplicationState {
            inputs,
            discovery,
            store,
            credentials: Some(credentials.clone()),
            credential_status,
            credential_generation,
            editor,
            monitor: None,
            limits: None,
            pending_monitor: pending_monitor.clone(),
            latest: latest.clone(),
            published: published.clone(),
            observer: observer.clone(),
            export_memory: crate::export::writer::ExportMemory::new(),
            last_export_attempt_ms: None,
            pricing: crate::pricing::PricingCatalog::bundled(),
            configured_limit_credentials,
            limit_credential_notice: None,
            credential_probe_seq: 0,
            last_credential_probe: None,
        };
        let worker_sender = sender.clone();
        let join = thread::Builder::new()
            .name("token-monitor-application".to_owned())
            .spawn(move || worker_main(receiver, worker_sender, state))
            .map_err(|_| ApplicationError::WorkerStart)?;
        Ok(Self {
            inner: Arc::new(ApplicationInner {
                sender,
                latest,
                published,
                observer,
                stopped: Mutex::new(false),
                join: Mutex::new(Some(join)),
                credentials,
            }),
        })
    }

    /// Register a callback invoked after every publish, from the worker thread.
    ///
    /// The desktop points this at Slint's event loop, so the UI is woken by a
    /// publish instead of polling on a timer. It must be cheap and must not block:
    /// it runs on the application worker, before the next command is handled.
    pub fn set_observer(&self, observer: PublishObserver) {
        if let Ok(mut slot) = self.inner.observer.lock() {
            *slot = Some(observer);
        }
    }

    /// A monotonically increasing token that changes on every publish.
    ///
    /// The UI polls this instead of rebuilding a presentation on a fixed cadence.
    /// Reading it is one atomic load: the cost of an idle tick drops to a load and
    /// a comparison, and stays there whether the machine has ten sources or a
    /// thousand.
    pub fn published(&self) -> u64 {
        self.inner.published.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> Result<Arc<ApplicationSnapshot>, ApplicationSubmitError> {
        self.inner
            .latest
            .read()
            .map(|snapshot| snapshot.clone())
            .map_err(|_| ApplicationSubmitError::Closed)
    }

    /// A handle on the credential worker, for the limits lane.
    ///
    /// It is the same worker the application uses, so there is no second keyring
    /// thread and no competing read of the same secret.
    pub fn credentials(&self) -> CredentialService {
        self.inner.credentials.clone()
    }

    /// Enqueues without waiting for discovery, SQLite, monitor, or filesystem work.
    pub fn submit(&self, command: ApplicationCommand) -> Result<(), ApplicationSubmitError> {
        let stopped = self
            .inner
            .stopped
            .lock()
            .map_err(|_| ApplicationSubmitError::Closed)?;
        if *stopped {
            return Err(ApplicationSubmitError::Closed);
        }
        self.inner
            .sender
            .try_send(WorkerCommand::User(command))
            .map_err(|error| match error {
                TrySendError::Full(_) => ApplicationSubmitError::Busy,
                TrySendError::Disconnected(_) => ApplicationSubmitError::Closed,
            })
    }

    pub fn shutdown(self) -> Result<(), ApplicationError> {
        self.inner.stop_and_join()
    }
}

struct ApplicationState {
    inputs: Option<HostPaths>,
    discovery: DiscoveryReport,
    store: StoreHandle,
    credentials: Option<CredentialService>,
    credential_status: CredentialStatus,
    credential_generation: u64,
    editor: SettingsEditor,
    monitor: Option<Monitor>,
    /// The limits lane, present only while a credential exists for a provider it
    /// knows. It owns the only thread that may make a quota request.
    limits: Option<crate::limits::scheduler::LimitsWorker>,
    pending_monitor: Arc<Mutex<Option<Arc<MonitorSnapshot>>>>,
    latest: Arc<RwLock<Arc<ApplicationSnapshot>>>,
    /// Bumped on every publish, so a caller can tell whether anything is new.
    published: Arc<AtomicU64>,
    /// Notified after each publish; the desktop points this at the event loop.
    observer: ObserverSlot,
    /// What was last written, so an unchanged auto-export is a no-op.
    export_memory: crate::export::writer::ExportMemory,
    /// The last time an auto-export *attempted*, whether or not it wrote.
    last_export_attempt_ms: Option<i64>,
    /// The pricing catalog the export costs with. The same catalog the UI shows.
    pricing: std::sync::Arc<crate::pricing::PricingCatalog>,
    /// The logical ids that hold a non-empty secret, never the bytes.
    configured_limit_credentials: BTreeSet<String>,
    /// A short, redacted status/error for the Settings surface.
    limit_credential_notice: Option<String>,
    /// A monotonic sequence for credential-probe events.
    credential_probe_seq: u64,
    /// The last `(seq, provider)` event, so it is published exactly once.
    last_credential_probe: Option<(u64, String)>,
}

fn worker_main(
    receiver: mpsc::Receiver<WorkerCommand>,
    sender: SyncSender<WorkerCommand>,
    mut state: ApplicationState,
) {
    state.apply_monitor_settings(&sender);
    state.publish(None, None, state.current_notice());
    while let Ok(command) = receiver.recv() {
        match command {
            WorkerCommand::User(command) => state.handle(command, &sender),
            WorkerCommand::MonitorPublished => state.publish_pending_monitor(),
            WorkerCommand::Shutdown(response) => {
                drop(state.monitor.take());
                let credential_result = state
                    .credentials
                    .take()
                    .map(CredentialService::shutdown)
                    .transpose()
                    .map_err(|_| ApplicationError::CredentialShutdown);
                let storage_result = state
                    .store
                    .shutdown()
                    .map_err(|_| ApplicationError::StorageShutdown);
                let result = credential_result.and(storage_result);
                let _ = response.send(result);
                return;
            }
        }
        state.publish_pending_monitor();
    }
}

impl ApplicationState {
    fn handle(&mut self, command: ApplicationCommand, sender: &SyncSender<WorkerCommand>) {
        match command {
            ApplicationCommand::SaveSettings(draft) => self.save(*draft, sender),
            ApplicationCommand::CancelSettings { .. } => self.publish(None, None, None),
            ApplicationCommand::Refresh => self.refresh(sender),
            ApplicationCommand::ExportNow { folder } => {
                self.export(&folder, true);
                self.publish(None, None, self.current_notice());
            }
            ApplicationCommand::AutoExport => {
                let folder = self
                    .editor
                    .view()
                    .export_folder
                    .clone()
                    .map(std::path::PathBuf::from);
                let interval = self.editor.view().export_interval_seconds;
                let now = export_now_ms();
                if let Some(folder) = folder
                    && crate::export::schedule::is_due(interval, self.last_export_attempt_ms, now)
                {
                    self.last_export_attempt_ms = Some(now);
                    self.export(&folder, false);
                    self.publish(None, None, self.current_notice());
                }
            }
            ApplicationCommand::SaveProviderCredentials {
                provider,
                entries,
                settings,
            } => self.save_provider_credentials(&provider, entries, settings),
        }
    }

    /// Write or clear one provider's credentials, and optionally persist its
    /// non-secret settings, in a single worker pass.
    ///
    /// Every write goes through [`CredentialService`]; nothing is stored in the
    /// settings document. A value that fails validation is refused before the
    /// keyring is touched, and the resulting notice never carries secret text.
    fn save_provider_credentials(
        &mut self,
        provider: &str,
        entries: Vec<ProviderCredentialEntry>,
        settings: Option<ProviderLimitsSettings>,
    ) {
        if !SAVEABLE_PROVIDERS.contains(&provider) {
            self.limit_credential_notice =
                Some("That provider does not take entered credentials.".to_owned());
            self.publish(None, None, None);
            return;
        }
        let Some(credentials) = self.credentials.clone() else {
            self.limit_credential_notice = Some("Credential storage is unavailable.".to_owned());
            self.publish(None, None, None);
            return;
        };

        // Validate every entry before writing any, so a bad field cannot leave a
        // half-saved provider in the keyring.
        let entries = match normalize_provider_entries(entries) {
            Ok(entries) => entries,
            Err(notice) => {
                self.limit_credential_notice = Some(notice);
                self.publish(None, None, None);
                return;
            }
        };

        for entry in entries {
            let credential_id = stable_credential_id(&entry.logical_id);
            let stored = match entry.value {
                Some(value) => {
                    let generation = match self.next_credential_generation() {
                        Ok(generation) => generation,
                        Err(notice) => {
                            self.limit_credential_notice = Some(notice);
                            self.publish(None, None, None);
                            return;
                        }
                    };
                    // Set, then read back, so a backend that silently dropped the
                    // write is reported rather than assumed.
                    let expected = match credentials.set(generation, &credential_id, value) {
                        Ok(expected) => expected,
                        Err(_) => {
                            self.limit_credential_notice =
                                Some("Credential storage is unavailable.".to_owned());
                            self.publish(None, None, None);
                            return;
                        }
                    };
                    let generation = match self.next_credential_generation() {
                        Ok(generation) => generation,
                        Err(notice) => {
                            self.limit_credential_notice = Some(notice);
                            self.publish(None, None, None);
                            return;
                        }
                    };
                    match credentials.get(generation, &credential_id) {
                        Ok(actual) if actual.matches(&expected) => true,
                        _ => {
                            self.limit_credential_notice =
                                Some("The credential could not be verified.".to_owned());
                            self.publish(None, None, None);
                            return;
                        }
                    }
                }
                None => {
                    let generation = match self.next_credential_generation() {
                        Ok(generation) => generation,
                        Err(notice) => {
                            self.limit_credential_notice = Some(notice);
                            self.publish(None, None, None);
                            return;
                        }
                    };
                    // A field that was never set is already clear; only a real
                    // delete failure is worth reporting.
                    match credentials.delete(generation, &credential_id) {
                        Ok(()) | Err(CredentialError::NotFound) => false,
                        Err(_) => {
                            self.limit_credential_notice =
                                Some("Credential storage is unavailable.".to_owned());
                            self.publish(None, None, None);
                            return;
                        }
                    }
                }
            };
            if stored {
                self.configured_limit_credentials
                    .insert(entry.logical_id.clone());
            } else {
                self.configured_limit_credentials.remove(&entry.logical_id);
            }
        }

        self.limit_credential_notice = Some(format!("Credentials saved for {provider}."));

        if let Some(patch) = settings
            && let Err(notice) = self.persist_provider_settings(&patch)
        {
            self.limit_credential_notice = Some(notice);
            self.publish(None, None, None);
            return;
        }

        // Stamp the event so `main.rs` probes (or clears) this exact provider.
        self.credential_probe_seq = self.credential_probe_seq.saturating_add(1);
        self.last_credential_probe = Some((self.credential_probe_seq, provider.to_owned()));
        self.publish(None, None, None);
    }

    /// Persist the non-secret per-provider settings, keeping every other key.
    fn persist_provider_settings(&mut self, patch: &ProviderLimitsSettings) -> Result<(), String> {
        let Ok(stored) = self.store.snapshot() else {
            return Err("Storage is unavailable.".to_owned());
        };
        let revision = stored.settings_revision;
        let preferences: Preferences = match &stored.settings {
            Some(settings) => serde_json::from_slice(settings.json_bytes())
                .map_err(|_| "The settings document is invalid.".to_owned())?,
            None => serde_json::from_slice(b"{}")
                .map_err(|_| "The settings document is invalid.".to_owned())?,
        };
        let bytes = preferences
            .with_provider_limits_settings(patch)
            .map_err(|_| "The settings could not be encoded.".to_owned())?;
        let next = NativeSettings::from_json_bytes(&bytes)
            .map_err(|_| "The settings document is invalid.".to_owned())?;
        let stored = self
            .store
            .save_settings(revision, next)
            .map_err(|_| "Storage is unavailable.".to_owned())?;
        self.editor = SettingsEditor::new(&self.discovery, &stored)
            .map_err(|_| "The settings document is invalid.".to_owned())?;
        Ok(())
    }

    fn next_credential_generation(&mut self) -> Result<u64, String> {
        self.credential_generation = self
            .credential_generation
            .checked_add(1)
            .ok_or_else(|| "The credential counter is exhausted.".to_owned())?;
        Ok(self.credential_generation)
    }

    /// Build and write the export file set.
    ///
    /// `force` is a manual export. Either way the writer skips files whose bytes
    /// already match, so a synced folder never sees a pointless modification.
    fn export(
        &mut self,
        folder: &std::path::Path,
        force: bool,
    ) -> Option<crate::export::writer::ExportOutcome> {
        // The latest published monitor snapshot, which is exactly what the UI is
        // showing; exporting anything else would make the files disagree with it.
        let monitor = self.latest.read().ok()?.monitor.clone()?;
        let now_ms = export_now_ms();
        let generated_at = chrono::DateTime::from_timestamp_millis(now_ms)
            .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_default();
        let input = crate::export::builder::build(
            &monitor.canonical,
            now_ms,
            self.pricing.as_ref(),
            generated_at,
        )
        .ok()?;
        let files = crate::export::file_set(
            &input.document,
            &input.snapshot_rows,
            &input.daily_rows,
            &input.daily_model_rows,
        );
        let signature = crate::export::signature(&input.document);
        crate::export::write_file_set(folder, &files, &signature, &mut self.export_memory, force)
            .ok()
    }

    fn refresh(&mut self, sender: &SyncSender<WorkerCommand>) {
        if let Some(credentials) = &self.credentials {
            match resume_pending_credentials(
                &self.discovery,
                &self.store,
                credentials,
                &mut self.credential_generation,
            ) {
                Ok(status) => self.credential_status = status,
                Err(_) => {
                    self.publish(None, None, Some(ApplicationNotice::StorageUnavailable));
                    return;
                }
            }
        }
        if let Some(inputs) = &self.inputs {
            let Ok(discovery) = discover(inputs) else {
                self.publish(None, None, Some(ApplicationNotice::DiscoveryUnavailable));
                return;
            };
            let Ok(stored) = self.store.snapshot() else {
                self.publish(None, None, Some(ApplicationNotice::StorageUnavailable));
                return;
            };
            let Ok(editor) = SettingsEditor::new(&discovery, &stored) else {
                self.publish(None, None, Some(ApplicationNotice::StorageUnavailable));
                return;
            };
            self.discovery = discovery;
            self.editor = editor;
            if let Some(notice) = self.apply_monitor_settings(sender) {
                self.publish(None, None, Some(notice));
                return;
            }
        }
        if let Some(monitor) = &self.monitor {
            monitor.request_refresh();
        }
        self.publish(None, None, None);
    }

    fn save(&mut self, draft: SettingsDraft, sender: &SyncSender<WorkerCommand>) {
        let next = match self.editor.validate(&draft) {
            Ok(next) => next,
            Err(error) => {
                let notice = if error.has(SettingsField::Revision, SettingsReason::Stale) {
                    ApplicationNotice::Conflict
                } else {
                    ApplicationNotice::InvalidSettings(error)
                };
                self.publish(Some(draft), None, Some(notice));
                return;
            }
        };
        match self.store.save_settings(draft.base_revision, next) {
            Ok(stored) => {
                let Ok(editor) = SettingsEditor::new(&self.discovery, &stored) else {
                    self.publish(
                        Some(draft),
                        None,
                        Some(ApplicationNotice::StorageUnavailable),
                    );
                    return;
                };
                self.editor = editor;
                let monitor_notice = self.apply_monitor_settings(sender);
                self.publish(None, None, monitor_notice);
            }
            Err(StoreError::Conflict { .. }) => {
                if let Ok(stored) = self.store.snapshot()
                    && let Ok(editor) = SettingsEditor::new(&self.discovery, &stored)
                {
                    self.editor = editor;
                }
                self.publish(Some(draft), None, Some(ApplicationNotice::Conflict));
            }
            Err(_) => self.publish(
                Some(draft),
                None,
                Some(ApplicationNotice::StorageUnavailable),
            ),
        }
    }

    fn apply_monitor_settings(
        &mut self,
        sender: &SyncSender<WorkerCommand>,
    ) -> Option<ApplicationNotice> {
        let Some(settings) = self.monitor_settings() else {
            drop(self.monitor.take());
            if let Ok(mut pending) = self.pending_monitor.lock() {
                *pending = None;
            }
            return None;
        };
        if let Some(monitor) = &self.monitor {
            return match monitor.replace_settings(settings) {
                Ok(_) => None,
                Err(_) => Some(ApplicationNotice::MonitorUnavailable),
            };
        }
        let pending = self.pending_monitor.clone();
        let sender = sender.clone();
        match Monitor::start(settings, self.store.clone(), move |snapshot| {
            if let Ok(mut latest) = pending.lock() {
                *latest = Some(snapshot);
            }
            let _ = sender.try_send(WorkerCommand::MonitorPublished);
        }) {
            Ok(monitor) => {
                self.monitor = Some(monitor);
                None
            }
            Err(_) => Some(ApplicationNotice::MonitorUnavailable),
        }
    }

    fn monitor_settings(&self) -> Option<MonitorSettings> {
        if self.editor.view.selected_source_ids.is_empty() {
            return None;
        }
        let timezone = BucketTimezone::from_str(&self.editor.view.timezone).ok()?;
        let selected = self
            .editor
            .view
            .selected_source_ids
            .iter()
            .filter_map(|id| {
                self.editor
                    .view
                    .sources
                    .iter()
                    .position(|source| &source.id == id)
            })
            .collect::<Vec<_>>();
        let stored = self.store.snapshot().ok()?;
        Some(MonitorSettings {
            generation: stored.settings_generation,
            day_generation: stored.day_generation,
            pricing_generation: stored.pricing_generation,
            timezone,
            sources: selected
                .into_iter()
                .map(|index| self.discovery.sources[index].monitored_source())
                .collect(),
        })
    }

    fn current_notice(&self) -> Option<ApplicationNotice> {
        if self.editor.validate(&self.editor.open_draft()).is_ok() {
            None
        } else {
            Some(ApplicationNotice::InvalidSettings(
                self.editor
                    .validate(&self.editor.open_draft())
                    .expect_err("invalid settings were checked"),
            ))
        }
    }

    fn publish_pending_monitor(&mut self) {
        let pending = self
            .pending_monitor
            .lock()
            .ok()
            .and_then(|mut pending| pending.take());
        let Some(monitor) = pending else {
            return;
        };
        let Ok(stored) = self.store.snapshot() else {
            return;
        };
        if monitor.settings_generation == stored.settings_generation {
            self.publish(None, Some(Some(monitor)), None);
        }
    }

    fn publish(
        &self,
        draft: Option<SettingsDraft>,
        monitor: Option<Option<Arc<MonitorSnapshot>>>,
        notice: Option<ApplicationNotice>,
    ) {
        let previous = match self.latest.read() {
            Ok(previous) => previous.clone(),
            Err(_) => return,
        };
        let stored = self.store.snapshot().ok();
        let next = Arc::new(ApplicationSnapshot {
            revision: previous.revision.saturating_add(1),
            settings: self.editor.view().clone(),
            draft,
            import_report: stored
                .as_deref()
                .map(import_report)
                .unwrap_or_else(|| previous.import_report.clone()),
            monitor: if self.monitor.is_some() {
                monitor.unwrap_or_else(|| previous.monitor.clone())
            } else {
                None
            },
            source_availability: if self.monitor.is_some() {
                SourceAvailability::Monitoring
            } else {
                SourceAvailability::Unavailable
            },
            credential_status: self.credential_status,
            notice,
            daily_history: initial_daily_history(&self.store),
            limits: self
                .limits
                .as_ref()
                .map(|limits| limits.snapshot())
                .unwrap_or_else(|| previous.limits.clone()),
            provider_settings: self.editor.view().provider_settings.clone(),
            configured_limit_credentials: self.configured_limit_credentials.clone(),
            limit_credential_notice: self.limit_credential_notice.clone(),
            // Published only when a new event exists, so a stale value is not
            // re-emitted on every snapshot and retriggered downstream.
            credential_probe_event: self
                .last_credential_probe
                .clone()
                .filter(|event| previous.credential_probe_event.as_ref() != Some(event)),
        });
        if let Ok(mut latest) = self.latest.write() {
            *latest = next;
        }
        self.published.fetch_add(1, Ordering::Release);
        // Wake whoever is waiting on a new snapshot. Taken out of the lock first,
        // so a slow observer cannot stall the worker's next publish, and called at
        // all only when one is registered (the headless agent registers none).
        let observer = self
            .observer
            .lock()
            .ok()
            .and_then(|observer| observer.clone());
        if let Some(observer) = observer {
            observer();
        }
    }
}

fn export_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// The logical ids that currently hold a non-empty secret, read without surfacing
/// one.
///
/// Each `authorize` call raises the service's generation, so the shared counter is
/// advanced for every read rather than handed a fixed value. A backend that is
/// unavailable yields the empty set rather than an error: the Settings view will
/// simply show nothing as configured and the next save can retry.
fn scan_configured_limit_credentials(
    credentials: &CredentialService,
    generation: &mut u64,
) -> BTreeSet<String> {
    let mut configured = BTreeSet::new();
    for logical_id in LIMIT_CREDENTIAL_LOGICAL_IDS {
        let Some(next) = generation.checked_add(1) else {
            break;
        };
        *generation = next;
        let present = credentials
            .authorize(next, &stable_credential_id(logical_id), |secret| {
                !secret.is_empty()
            })
            .is_ok_and(|present| present == Some(true));
        if present {
            configured.insert((*logical_id).to_owned());
        }
    }
    configured
}

/// Validate and clean a credential's entries before any write.
///
/// An unknown logical id is refused rather than written, so a typo cannot claim
/// an unrelated keyring entry. A value that this provider's own normalizer
/// rejects is refused too, and `None` (clear) is always accepted.
fn normalize_provider_entries(
    entries: Vec<ProviderCredentialEntry>,
) -> Result<Vec<ProviderCredentialEntry>, String> {
    let mut normalised = Vec::with_capacity(entries.len());
    for entry in entries {
        if !LIMIT_CREDENTIAL_LOGICAL_IDS.contains(&entry.logical_id.as_str()) {
            return Err(format!(
                "Unexpected credential field `{}`.",
                entry.logical_id
            ));
        }
        let value = match entry.value {
            None => None,
            Some(material) => normalize_entry_value(&entry.logical_id, material)?,
        };
        normalised.push(ProviderCredentialEntry {
            logical_id: entry.logical_id,
            value,
        });
    }
    Ok(normalised)
}

/// The provider-specific validation for one secret, returning `None` when the
/// value cleans down to "nothing to store" (delete the entry).
fn normalize_entry_value(
    logical_id: &str,
    material: CredentialMaterial,
) -> Result<Option<CredentialMaterial>, String> {
    // The secret is borrowed only for the normalizing call, so it is never
    // copied into an owned buffer that could outlive this function.
    material.with_secret_bytes(|bytes| match logical_id {
        "providers/mistral/cookie" => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Err("Enter a valid Mistral cookie with an ory_session_ value.".to_owned());
            };
            let cookie = crate::limits::providers::mistral::mistral_cookie(text);
            if cookie.is_empty() {
                return Err("Enter a valid Mistral cookie with an ory_session_ value.".to_owned());
            }
            Ok(material_from(cookie))
        }
        "providers/stepfun/token" => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Err("Enter a valid StepFun Oasis token.".to_owned());
            };
            crate::limits::providers::stepfun::stepfun_token(text)
                .and_then(material_from)
                .map(Some)
                .ok_or_else(|| "Enter a valid StepFun Oasis token.".to_owned())
        }
        "providers/deepseek/webToken" => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Err("Enter a valid DeepSeek console token.".to_owned());
            };
            let token = crate::limits::providers::deepseek::normalize_deepseek_web_token(text);
            if token.is_empty() {
                return Err("Enter a valid DeepSeek console token.".to_owned());
            }
            Ok(material_from(token))
        }
        _ => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Ok(None);
            };
            let cleaned = crate::limits::providers::clean_secret(text);
            Ok(material_from(cleaned))
        }
    })
}

/// Rebuild a material from the cleaned text, or `None` when it is empty.
fn material_from(cleaned: String) -> Option<CredentialMaterial> {
    if cleaned.is_empty() {
        return None;
    }
    CredentialMaterial::from_secret_bytes(cleaned.into_bytes()).ok()
}

fn bootstrap_credentials(
    discovery: &DiscoveryReport,
    store: &StoreHandle,
    credentials: &CredentialService,
    generation: &mut u64,
    initial: &StoreSnapshot,
) -> Result<CredentialStatus, ApplicationError> {
    let mut availability = CredentialAvailability::Available;
    if !initial.pending_credential_imports.is_empty() {
        let status = resume_pending_credentials(discovery, store, credentials, generation)?;
        availability = status.availability;
        if status.pending {
            return Ok(status);
        }
    }

    let current = store
        .snapshot()
        .map_err(|_| ApplicationError::StorageOpen)?;
    if current.settings_revision == 0
        && current.import_runs.is_empty()
        && current.pending_credential_imports.is_empty()
        && let Some(legacy) = &discovery.legacy
    {
        let import = stage_and_validate(legacy, &discovery.native)
            .map_err(|_| ApplicationError::Migration)?;
        let needs_credential_planning = !import.credential_references.is_empty()
            || import
                .staged_artifacts
                .iter()
                .any(|artifact| artifact.artifact_kind == "credentials");
        if !needs_credential_planning {
            store
                .adopt_import(import)
                .map_err(|_| ApplicationError::StorageOpen)?;
            let stored = store
                .snapshot()
                .map_err(|_| ApplicationError::StorageOpen)?;
            return Ok(credential_status(&stored, availability));
        }
        let import = prepare_staged_credentials(import, &discovery.native)
            .map_err(|_| ApplicationError::Migration)?;
        if import.credentials.transfers.is_empty() {
            store
                .adopt_import(import.import)
                .map_err(|_| ApplicationError::StorageOpen)?;
        } else {
            prepare_credential_journal(store, &import)?;
            if let Err(error) = run_staged_credentials(store, credentials, generation, import) {
                match error {
                    CredentialRunError::Credential => {
                        availability = CredentialAvailability::Unavailable;
                    }
                    CredentialRunError::Storage => return Err(ApplicationError::StorageOpen),
                    CredentialRunError::Invalid => return Err(ApplicationError::Migration),
                }
            }
        }
    }
    let stored = store
        .snapshot()
        .map_err(|_| ApplicationError::StorageOpen)?;
    Ok(credential_status(&stored, availability))
}

fn resume_pending_credentials(
    discovery: &DiscoveryReport,
    store: &StoreHandle,
    credentials: &CredentialService,
    generation: &mut u64,
) -> Result<CredentialStatus, ApplicationError> {
    let snapshot = store
        .snapshot()
        .map_err(|_| ApplicationError::StorageOpen)?;
    let run_ids = snapshot
        .pending_credential_imports
        .iter()
        .map(|pending| pending.run_id.clone())
        .collect::<Vec<_>>();
    let mut availability = CredentialAvailability::Available;
    for run_id in run_ids {
        let import = recover_staged_credentials(&discovery.native, &run_id)
            .map_err(|_| ApplicationError::Migration)?;
        if let Err(error) = run_staged_credentials(store, credentials, generation, import) {
            match error {
                CredentialRunError::Credential => {
                    availability = CredentialAvailability::Unavailable;
                    break;
                }
                CredentialRunError::Storage => return Err(ApplicationError::StorageOpen),
                CredentialRunError::Invalid => return Err(ApplicationError::Migration),
            }
        }
    }
    let stored = store
        .snapshot()
        .map_err(|_| ApplicationError::StorageOpen)?;
    Ok(credential_status(&stored, availability))
}

fn prepare_credential_journal(
    store: &StoreHandle,
    staged: &StagedCredentialImport,
) -> Result<(), ApplicationError> {
    let operations = staged
        .import
        .credential_references
        .iter()
        .map(|reference| CredentialOperation {
            operation_id: stable_operation_id(&staged.import.run_id, &reference.credential_id),
            credential_id: reference.credential_id.clone(),
            operation: CredentialOperationKind::Set,
            state: CredentialOperationState::Prepared,
        })
        .collect();
    store
        .prepare_credential_import(
            &staged.import.run_id,
            staged.import.expected_settings_revision,
            operations,
        )
        .map(|_| ())
        .map_err(|_| ApplicationError::StorageOpen)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialRunError {
    Credential,
    Storage,
    Invalid,
}

fn run_staged_credentials(
    store: &StoreHandle,
    credentials: &CredentialService,
    generation: &mut u64,
    staged: StagedCredentialImport,
) -> Result<(), CredentialRunError> {
    let snapshot = store.snapshot().map_err(|_| CredentialRunError::Storage)?;
    let operations = snapshot
        .credential_operations
        .iter()
        .filter(|stored| stored.run_id == staged.import.run_id)
        .map(|stored| (stored.operation.credential_id.as_str(), &stored.operation))
        .collect::<BTreeMap<_, _>>();
    if operations.len() != staged.credentials.transfers.len() {
        return Err(CredentialRunError::Invalid);
    }

    for transfer in staged.credentials.transfers {
        let credential_id = transfer.credential_id.clone();
        let operation = operations
            .get(credential_id.as_str())
            .copied()
            .ok_or(CredentialRunError::Invalid)?;
        if operation.operation != CredentialOperationKind::Set
            || operation.operation_id != stable_operation_id(&staged.import.run_id, &credential_id)
        {
            return Err(CredentialRunError::Invalid);
        }
        let request_generation = next_credential_generation(generation)?;
        match operation.state {
            CredentialOperationState::Prepared => {
                let expected = credentials
                    .set(request_generation, &credential_id, transfer.into_material())
                    .map_err(|_| CredentialRunError::Credential)?;
                store
                    .advance_credential_operation(
                        &operation.operation_id,
                        CredentialOperationState::Prepared,
                        CredentialOperationState::SecretWritten,
                    )
                    .map_err(|_| CredentialRunError::Storage)?;
                let actual = credentials
                    .get(request_generation, &operation.credential_id)
                    .map_err(|_| CredentialRunError::Credential)?;
                if !actual.matches(&expected) {
                    return Err(CredentialRunError::Credential);
                }
                store
                    .advance_credential_operation(
                        &operation.operation_id,
                        CredentialOperationState::SecretWritten,
                        CredentialOperationState::Verified,
                    )
                    .map_err(|_| CredentialRunError::Storage)?;
            }
            CredentialOperationState::SecretWritten => {
                credentials
                    .verify(request_generation, &credential_id, transfer.into_material())
                    .map_err(|_| CredentialRunError::Credential)?;
                store
                    .advance_credential_operation(
                        &operation.operation_id,
                        CredentialOperationState::SecretWritten,
                        CredentialOperationState::Verified,
                    )
                    .map_err(|_| CredentialRunError::Storage)?;
            }
            CredentialOperationState::Verified => {}
            CredentialOperationState::MetadataCommitted => {
                return Err(CredentialRunError::Invalid);
            }
        }
    }
    store
        .adopt_import(staged.import)
        .map(|_| ())
        .map_err(|_| CredentialRunError::Storage)
}

fn next_credential_generation(generation: &mut u64) -> Result<u64, CredentialRunError> {
    *generation = generation
        .checked_add(1)
        .ok_or(CredentialRunError::Credential)?;
    Ok(*generation)
}

fn credential_status(
    snapshot: &StoreSnapshot,
    availability: CredentialAvailability,
) -> CredentialStatus {
    CredentialStatus {
        availability,
        pending: !snapshot.pending_credential_imports.is_empty(),
    }
}

fn import_report(snapshot: &StoreSnapshot) -> ImportReportView {
    let mut items = snapshot
        .report_items
        .iter()
        .map(|stored| ImportReportItemView {
            artifact_kind: stored.item.artifact_kind.clone(),
            preservation: stored.item.preservation,
            import: stored.item.import,
            activation: stored.item.activation,
            records: stored.item.records,
        })
        .collect::<Vec<_>>();
    if !snapshot.pending_credential_imports.is_empty() {
        items.push(ImportReportItemView {
            artifact_kind: "credentials".to_owned(),
            preservation: PreserveState::Preserved,
            import: ImportState::NotAttempted,
            activation: ActivationState::Inactive,
            records: snapshot
                .credential_operations
                .iter()
                .filter(|operation| {
                    operation.operation.state != CredentialOperationState::MetadataCommitted
                })
                .count() as u64,
        });
    }
    ImportReportView { items }
}

fn parse_clients(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|client| !client.is_empty())
        .map(str::to_owned)
        .collect()
}

fn push_issue(issues: &mut Vec<SettingsIssue>, field: SettingsField, reason: SettingsReason) {
    let issue = SettingsIssue { field, reason };
    if !issues.contains(&issue) {
        issues.push(issue);
    }
}

pub fn source_client(format: SourceFormat) -> &'static str {
    match format {
        SourceFormat::ClaudeCli => "claude",
        SourceFormat::AmpJson => "amp",
        SourceFormat::DroidJson => "droid",
        SourceFormat::KimiJsonl => "kimi",
        SourceFormat::CommandCodeJsonl => "commandcode",
        SourceFormat::GrokJsonl => "grok",
        SourceFormat::CodexCli | SourceFormat::CodexLocalUsageSqlite => "codex",
        SourceFormat::ClineJson => "cline",
        SourceFormat::CopilotJsonl => "copilot",
        SourceFormat::CodeBuddyJsonl => "codebuddy",
        SourceFormat::WorkBuddyJsonl => "workbuddy",
        SourceFormat::PiJsonl => "pi",
        SourceFormat::OmpJsonl => "omp",
        SourceFormat::SenpiJsonl => "senpi",
        SourceFormat::KimchiJsonl => "kimchi",
        SourceFormat::MuxJson => "mux",
        SourceFormat::JunieJsonl => "junie",
        SourceFormat::AugmentJson => "augment",
        SourceFormat::GjcJsonl => "gjc",
        SourceFormat::OpenCodeReviewJsonl => "opencodereview",
        SourceFormat::CodebuffJson => "codebuff",
        SourceFormat::FreebuffJson => "freebuff",
        SourceFormat::TraeJson => "trae",
        SourceFormat::RooCodeJson => "roocode",
        SourceFormat::ClineTaskJson => "cline",
        SourceFormat::KiloTaskJson => "kilo",
        SourceFormat::CopilotChatSessionJsonl => "copilot",
        SourceFormat::CopilotCliJsonl => "copilot",
        SourceFormat::KiroSqlite => "kiro",
        SourceFormat::AntigravityJsonl => "antigravity",
        SourceFormat::QwenJsonl => "qwen",
        SourceFormat::ReasonixJsonl => "reasonix",
        SourceFormat::MuseJsonl => "muse",
        SourceFormat::McodeJsonl => "mcode",
        SourceFormat::MimoSqlite => "mimo",
        SourceFormat::ZcodeJsonl | SourceFormat::ZcodeSqlite => "zcode",
        SourceFormat::KiroJson => "kiro",
        SourceFormat::PromaJsonl => "proma",
        SourceFormat::CatpawSqlite => "catpaw",
        SourceFormat::BbSqlite => "bb",
        SourceFormat::CherrystudioSqlite => "cherrystudio",
        SourceFormat::UnslothSqlite => "unsloth",
        SourceFormat::DevinSqlite => "devin",
        SourceFormat::FxUsageJson => "fx",
        SourceFormat::VibeJson => "mistral",
        SourceFormat::PrimeAgentJsonl => "prime-agent",
        SourceFormat::JcodeJson => "jcode",
        SourceFormat::QoderJsonl => "qoder",
        SourceFormat::QodercnJsonl | SourceFormat::QodercnSqlite => "qodercn",
        SourceFormat::DshJsonl => "dsh",
        SourceFormat::LmstudioLog => "lmstudio",
        SourceFormat::OpenClawJsonl | SourceFormat::OpenClawSqlite => "openclaw",
        SourceFormat::ZedSqlite => "zed",
        SourceFormat::WorkBuddySqlite => "workbuddy",
        SourceFormat::AntigravitySqlite => "antigravity",
        SourceFormat::CursorCacheJson => "cursor",
        SourceFormat::GeminiTranscript => "gemini",
        SourceFormat::GooseSqlite => "goose",
        SourceFormat::HermesSqlite => "hermes",
        SourceFormat::KiloSqlite => "kilo",
        SourceFormat::SessionArchiveSqlite => "mixed",
        SourceFormat::OpenCodeSqlite => "opencode",
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    use crate::credentials::TestCredentialStore;
    use crate::discovery::{HostPlatform, discover};
    use std::fs;
    use std::path::PathBuf;

    static NEXT_TREE: AtomicU64 = AtomicU64::new(0);

    struct TestTree(PathBuf);

    impl TestTree {
        fn credential_fixture(secret: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "token-monitor-credential-application-{}-{}",
                std::process::id(),
                NEXT_TREE.fetch_add(1, Ordering::Relaxed)
            ));
            let settings = root.join(".config/Token Monitor/settings.json");
            fs::create_dir_all(settings.parent().expect("settings parent"))
                .expect("create fixture");
            fs::write(
                settings,
                format!(r#"{{"clients":"claude","clineApiKey":"{secret}"}}"#),
            )
            .expect("write fixture");
            Self(root)
        }

        fn paths(&self) -> HostPaths {
            HostPaths {
                platform: HostPlatform::Linux,
                home: self.0.clone(),
                app_data: None,
                local_app_data: None,
                xdg_config_home: None,
                xdg_data_home: None,
                xdg_state_home: None,
                legacy_shared_override: Some(self.0.join("legacy-shared")),
                native_data_override: Some(self.0.join("native-private")),
                enabled_clients: BTreeSet::from(["claude".to_owned()]),
                env_paths: BTreeMap::new(),
            }
        }
    }

    impl Drop for TestTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unavailable_store_stays_pending_then_recovers_without_plaintext_metadata() {
        let secret = "PRIVATE_APPLICATION_CREDENTIAL_SENTINEL";
        let tree = TestTree::credential_fixture(secret);
        let discovery = discover(&tree.paths()).expect("discover fixture");
        let (store, initial) = StoreHandle::open(discovery.native.clone()).expect("open store");
        let backend = TestCredentialStore::default();
        backend.set_unavailable(true);
        let credentials =
            CredentialService::start_test(backend.clone()).expect("start credentials");
        let mut generation = 0;

        let status =
            bootstrap_credentials(&discovery, &store, &credentials, &mut generation, &initial)
                .expect("bootstrap pending credentials");
        assert_eq!(status.availability, CredentialAvailability::Unavailable);
        assert!(status.pending);
        let pending = store.snapshot().expect("pending snapshot");
        assert!(pending.settings.is_none());
        assert_eq!(pending.pending_credential_imports.len(), 1);
        assert!(
            pending.credential_operations.iter().all(|operation| {
                operation.operation.state == CredentialOperationState::Prepared
            })
        );
        assert!(!format!("{pending:?}").contains(secret));
        assert!(
            !fs::read(
                discovery
                    .native
                    .root()
                    .join(crate::storage::DATABASE_FILE_NAME)
            )
            .expect("read database")
            .windows(secret.len())
            .any(|window| window == secret.as_bytes())
        );

        backend.set_unavailable(false);
        let recovered =
            resume_pending_credentials(&discovery, &store, &credentials, &mut generation)
                .expect("recover credentials");
        assert_eq!(recovered.availability, CredentialAvailability::Available);
        assert!(!recovered.pending);
        let committed = store.snapshot().expect("committed snapshot");
        assert_eq!(committed.settings_revision, 1);
        assert_eq!(committed.credential_references.len(), 1);
        assert!(committed.credential_operations.iter().all(|operation| {
            operation.operation.state == CredentialOperationState::MetadataCommitted
        }));
        assert!(
            !committed
                .settings
                .as_ref()
                .expect("settings")
                .json_bytes()
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
        );

        let probe = credentials.clone();
        let application = ApplicationService::start_with_inputs(
            discovery,
            store,
            credentials,
            recovered,
            generation,
            None,
        )
        .expect("start application");
        application.shutdown().expect("joined shutdown");
        assert_eq!(
            probe.get(generation, "credential-0000000000000000"),
            Err(crate::credentials::CredentialError::Closed)
        );
    }

    #[test]
    fn restart_after_secret_written_verifies_existing_secret_before_adoption() {
        let tree = TestTree::credential_fixture("PRIVATE_RECOVERY_SENTINEL");
        let discovery = discover(&tree.paths()).expect("discover fixture");
        let (store, initial) = StoreHandle::open(discovery.native.clone()).expect("open store");
        let backend = TestCredentialStore::default();
        backend.fail_next_get();
        let credentials =
            CredentialService::start_test(backend.clone()).expect("start credentials");
        let mut generation = 0;

        let interrupted =
            bootstrap_credentials(&discovery, &store, &credentials, &mut generation, &initial)
                .expect("leave secret-written journal");
        assert_eq!(
            interrupted.availability,
            CredentialAvailability::Unavailable
        );
        assert!(
            store
                .snapshot()
                .expect("snapshot")
                .credential_operations
                .iter()
                .all(|operation| operation.operation.state
                    == CredentialOperationState::SecretWritten)
        );
        credentials.shutdown().expect("stop first worker");

        let credentials = CredentialService::start_test(backend).expect("restart credentials");
        let mut generation = 0;
        let recovered =
            resume_pending_credentials(&discovery, &store, &credentials, &mut generation)
                .expect("resume secret-written journal");
        assert_eq!(recovered.availability, CredentialAvailability::Available);
        assert!(!recovered.pending);
        assert!(
            store
                .snapshot()
                .expect("snapshot")
                .credential_operations
                .iter()
                .all(|operation| operation.operation.state
                    == CredentialOperationState::MetadataCommitted)
        );
        credentials.shutdown().expect("stop credentials");
        store.shutdown().expect("stop store");
    }

    fn save_entries(provider: &str, entries: &[(&str, &str)]) -> ApplicationCommand {
        ApplicationCommand::SaveProviderCredentials {
            provider: provider.to_owned(),
            entries: entries
                .iter()
                .map(|(logical, value)| ProviderCredentialEntry {
                    logical_id: (*logical).to_owned(),
                    value: Some(
                        CredentialMaterial::from_secret_bytes(value.as_bytes().to_vec())
                            .expect("material"),
                    ),
                })
                .collect(),
            settings: None,
        }
    }

    #[test]
    fn saving_a_provider_credential_writes_the_keyring_and_emits_a_probe_event() {
        let tree = TestTree::credential_fixture("PRIVATE_APPLICATION_CREDENTIAL_SENTINEL");
        let discovery = discover(&tree.paths()).expect("discover fixture");
        let (store, _) = StoreHandle::open(discovery.native.clone()).expect("open store");
        let backend = TestCredentialStore::default();
        let credentials = CredentialService::start_test(backend).expect("credentials");
        let application = ApplicationService::start_with_inputs(
            discovery,
            store,
            credentials,
            CredentialStatus {
                availability: CredentialAvailability::Available,
                pending: false,
            },
            0,
            None,
        )
        .expect("start application");

        let secret = "zai-canary-key-0a1b2c";
        application
            .submit(save_entries("zai", &[("providers/zai/apiKey", secret)]))
            .unwrap();
        let saved = wait_until(&application, |snapshot| {
            snapshot
                .configured_limit_credentials
                .contains("providers/zai/apiKey")
        });
        assert_eq!(saved.credential_probe_event, Some((1, "zai".to_owned())));
        assert!(
            saved
                .limit_credential_notice
                .as_deref()
                .is_some_and(|notice| !notice.contains(secret)),
            "the notice leaked a secret"
        );

        // The snapshot and its Debug never carry the secret.
        let debug = format!("{saved:?}");
        assert!(!debug.contains(secret), "snapshot Debug leaked a secret");
        assert!(
            !saved
                .configured_limit_credentials
                .iter()
                .any(|id| id.contains(secret)),
            "the configured set became a secret"
        );

        application.shutdown().expect("join");
    }

    #[test]
    fn an_invalid_mistral_cookie_is_refused_before_touching_the_keyring() {
        let tree = TestTree::credential_fixture("PRIVATE_APPLICATION_CREDENTIAL_SENTINEL");
        let discovery = discover(&tree.paths()).expect("discover fixture");
        let (store, _) = StoreHandle::open(discovery.native.clone()).expect("open store");
        let backend = TestCredentialStore::default();
        let credentials = CredentialService::start_test(backend.clone()).expect("credentials");
        let application = ApplicationService::start_with_inputs(
            discovery,
            store,
            credentials,
            CredentialStatus {
                availability: CredentialAvailability::Available,
                pending: false,
            },
            0,
            None,
        )
        .expect("start application");

        // "not a cookie" has no `ory_session_` pair, so `mistral_cookie` refuses
        // it and nothing is written. The startup scan already read the keyring,
        // so the baseline is taken after the application has started.
        let baseline = backend.reads();
        application
            .submit(save_entries(
                "mistral",
                &[("providers/mistral/cookie", "not a cookie")],
            ))
            .unwrap();
        let refused = wait_until(&application, |snapshot| {
            snapshot.limit_credential_notice.is_some()
        });
        assert_eq!(
            refused.limit_credential_notice.as_deref(),
            Some("Enter a valid Mistral cookie with an ory_session_ value.")
        );
        assert!(
            !refused
                .configured_limit_credentials
                .contains("providers/mistral/cookie")
        );
        assert_eq!(backend.reads(), baseline, "a refused save read the keyring");
        assert!(refused.credential_probe_event.is_none());

        application.shutdown().expect("join");
    }

    #[test]
    fn saving_provider_settings_preserves_unknown_keys_in_sqlite() {
        let tree = TestTree::credential_fixture("PRIVATE_APPLICATION_CREDENTIAL_SENTINEL");
        let discovery = discover(&tree.paths()).expect("discover fixture");
        let (store, _) = StoreHandle::open(discovery.native.clone()).expect("open store");
        // Seed a settings row carrying an unknown key and an explicit null.
        let seeded = NativeSettings::from_json_bytes(
            br#"{"future":{"enabled":true,"value":null},"pluginState":[1,2]}"#,
        )
        .unwrap();
        // The fixture's bootstrap seeded a settings row; start at its revision.
        let revision = store.snapshot().expect("snapshot").settings_revision;
        store
            .save_settings(revision, seeded)
            .expect("seed settings");
        let backend = TestCredentialStore::default();
        let credentials = CredentialService::start_test(backend).expect("credentials");
        let application = ApplicationService::start_with_inputs(
            discovery,
            store.clone(),
            credentials,
            CredentialStatus {
                availability: CredentialAvailability::Available,
                pending: false,
            },
            0,
            None,
        )
        .expect("start application");

        let patch = ProviderLimitsSettings {
            zai_api_region: "bigmodel-cn".to_owned(),
            ..ProviderLimitsSettings::default()
        };
        application
            .submit(ApplicationCommand::SaveProviderCredentials {
                provider: "zai".to_owned(),
                entries: vec![ProviderCredentialEntry {
                    logical_id: "providers/zai/apiKey".to_owned(),
                    value: Some(
                        CredentialMaterial::from_secret_bytes(b"zai-canary-key".to_vec())
                            .expect("material"),
                    ),
                }],
                settings: Some(patch.clone()),
            })
            .unwrap();
        let saved = wait_until(&application, |snapshot| snapshot.provider_settings == patch);
        assert_eq!(saved.provider_settings.zai_api_region, "bigmodel-cn");

        let stored = store.snapshot().expect("snapshot");
        let value: serde_json::Value =
            serde_json::from_slice(stored.settings.as_ref().expect("settings").json_bytes())
                .expect("json");
        assert_eq!(value["zaiApiRegion"], "bigmodel-cn");
        assert_eq!(
            value["future"],
            serde_json::json!({"enabled": true, "value": null})
        );
        assert_eq!(value["pluginState"], serde_json::json!([1, 2]));

        application.shutdown().expect("join");
    }

    #[test]
    fn an_unknown_logical_id_is_refused_without_writing() {
        let tree = TestTree::credential_fixture("PRIVATE_APPLICATION_CREDENTIAL_SENTINEL");
        let discovery = discover(&tree.paths()).expect("discover fixture");
        let (store, _) = StoreHandle::open(discovery.native.clone()).expect("open store");
        let backend = TestCredentialStore::default();
        let credentials = CredentialService::start_test(backend.clone()).expect("credentials");
        let application = ApplicationService::start_with_inputs(
            discovery,
            store,
            credentials,
            CredentialStatus {
                availability: CredentialAvailability::Available,
                pending: false,
            },
            0,
            None,
        )
        .expect("start application");

        let baseline = backend.reads();
        application
            .submit(save_entries(
                "zai",
                &[("providers/unrelated/secret", "value")],
            ))
            .unwrap();
        let refused = wait_until(&application, |snapshot| {
            snapshot.limit_credential_notice.is_some()
        });
        assert!(
            refused
                .limit_credential_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("Unexpected credential field")),
            "{:?}",
            refused.limit_credential_notice
        );
        assert_eq!(backend.reads(), baseline);
        application.shutdown().expect("join");
    }

    /// Poll the published snapshot until `ready` holds, with a bounded wait.
    fn wait_until(
        application: &ApplicationService,
        ready: impl Fn(&ApplicationSnapshot) -> bool,
    ) -> Arc<ApplicationSnapshot> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Ok(snapshot) = application.snapshot()
                && ready(&snapshot)
            {
                return snapshot;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "snapshot never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
