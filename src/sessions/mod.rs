//! The Sessions area: metadata, project identity, relationships, detail and
//! live activity.
//!
//! This module adds presentation and evidence to sessions the accounting layer
//! already recorded. The boundary is deliberate and load-bearing:
//!
//! - **Nothing here changes usage.** No function in this module writes a token
//!   count, a rollup or a canonical observation. `metadata` and `live` are pure
//!   rules over values the caller supplies; `detail` reads a file and returns
//!   text. A title, a project label, a relationship or a live flag can therefore
//!   never move a baseline, which is what "metadata updates without advancing
//!   token/activity baselines" requires.
//! - **Nothing here caches a transcript.** `detail::read_transcript` owns its
//!   buffer and drops it on return; the only long-lived structures are the title
//!   and project cache (bounded) and the live lane (bounded, expiring leases).
//! - **Opaque stays opaque.** Only a decoded filesystem path becomes a project
//!   identity. A provider workspace key groups by its label and never by a
//!   fabricated hash.
//!
//! See `docs/migration/sessions-spec.md` for what is implemented, what is
//! deliberately narrowed, and which claims are VERIFIED versus ASSUMED.

pub mod detail;
pub mod live;
pub mod metadata;

pub use detail::{DetailError, Encoding, Entry, Role, Transcript, read_transcript};
pub use live::{Activity, FenceError, LiveProvider, LiveSession, Liveness, Report};
pub use metadata::{
    GroupConflict, Grouping, MetadataCache, ModelAlias, ModelAliases, Project, ProjectSource,
    Relation, RelationKind, Title, TitleSource, TitleVisibility, group_sessions, resolve_project,
    resolve_title,
};
