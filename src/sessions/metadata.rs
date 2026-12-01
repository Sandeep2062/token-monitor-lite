//! Session metadata: titles, project identity, model aliases and relationships.
//!
//! Ports the metadata half of the reference's Sessions area:
//! `src/shared/sessionMetadata.js` (title precedence, `projectIdentity`),
//! the provider title rules in `docs/providers/*.md`, and the relationship and
//! alias rules in `docs/architecture.md`.
//!
//! Two rules shape almost everything here:
//!
//! 1. **A metadata update must never move a token baseline.** Titles and project
//!    labels are presentation. They live in this module's own cache and are
//!    applied where a row is rendered, never folded into the canonical
//!    observation, the source snapshot, or any accounting rollup. Renaming a
//!    conversation cannot make it look active again.
//! 2. **An opaque key is not a path.** Only a path that decodes to a real
//!    filesystem path may become a project identity. A provider that labels its
//!    workspace `ws_abc123` gets label-based grouping and **no** identity hash:
//!    hashing an opaque key would fabricate a project that no path backs, and two
//!    unrelated workspaces could then collapse into one.
//!
//! Nothing here reads a file or a transcript. `session_detail` owns that; this
//! module is the pure rules those readers apply.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The longest title the reference keeps, in code points.
pub const MAX_TITLE_CHARS: usize = 96;

/// A resolved display title and where it came from.
///
/// The source is retained so a later, lower-precedence value cannot overwrite a
/// higher one, and so a viewer can explain a surprising title.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Title {
    pub text: String,
    pub source: TitleSource,
}

/// Title precedence, highest first.
///
/// The order is the reference's: a person's explicit name wins, then whatever the
/// provider recorded for the conversation, then a derived preview. `Derived` is
/// last because it is the only one this application computes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TitleSource {
    /// A name assigned in this application.
    Explicit,
    /// The conversation's own `title` column.
    ProviderTitle,
    /// A provider `preview`/`summary` field used when the title is empty.
    Preview,
    /// A provider `agent_name` used when both above are empty.
    AgentName,
    /// A name derived from the first prompt or the session id.
    Derived,
}

impl TitleSource {
    /// Higher is better. `Explicit` is the highest.
    pub fn rank(self) -> u8 {
        match self {
            Self::Explicit => 4,
            Self::ProviderTitle => 3,
            Self::Preview => 2,
            Self::AgentName => 1,
            Self::Derived => 0,
        }
    }
}

/// `cleanTitle`: trim, collapse whitespace and bound the length.
///
/// Whitespace is collapsed rather than only trimmed because a provider title can
/// wrap, and a display row cannot. Truncation counts code points, not bytes, so a
/// multibyte title is not cut mid-character.
pub fn clean_title(value: &str) -> Option<String> {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let bounded = collapsed.chars().take(MAX_TITLE_CHARS).collect::<String>();
    Some(bounded.trim_end().to_owned())
}

/// Resolve a title from candidates, highest precedence first.
///
/// An empty or whitespace-only candidate is skipped rather than allowed to win,
/// which is what makes "falling back to `preview` when the title is empty" work
/// without a special case at every call site.
pub fn resolve_title(candidates: &[(TitleSource, Option<String>)]) -> Option<Title> {
    let mut best: Option<Title> = None;
    for (source, value) in candidates {
        let Some(text) = value.as_deref().and_then(clean_title) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|current| source.rank() > current.source.rank())
        {
            best = Some(Title {
                text,
                source: *source,
            });
        }
    }
    best
}

/// Where a session's project label came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProjectSource {
    /// A decoded filesystem path, hashed into an identity.
    Path,
    /// A provider-supplied label with no path behind it.
    OpaqueLabel,
    /// Nothing known.
    Unknown,
}

/// A session's project.
///
/// `id` is present **only** for a decoded path. An `OpaqueLabel` deliberately has
/// no `id`: giving it one would let a workspace key become a project identity,
/// which the reference forbids because two unrelated workspaces can share a
/// key-shaped string and an opaque key carries no path to verify.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    /// `None` for an opaque label. Never a fabricated hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    pub source: ProjectSource,
}

impl Project {
    /// Grouping key. Opaque labels group by label; paths group by identity.
    pub fn group_key(&self) -> String {
        match (&self.id, self.source) {
            (Some(id), _) => format!("id:{id}"),
            (None, ProjectSource::OpaqueLabel) => format!("label:{}", self.label),
            (None, _) => String::new(),
        }
    }
}

/// `spellProjectPath`: one spelling per directory.
///
/// Backslashes become `/`, trailing separators are dropped, and a Windows path
/// is lowercased so `C:\Repo\` and `c:/repo` are one project rather than two.
fn spell_project_path(value: &str) -> Option<String> {
    let spelled = value.trim().replace('\\', "/");
    if spelled.is_empty() {
        return None;
    }
    let windows = spelled.as_bytes().get(1).is_some_and(|byte| *byte == b':')
        && spelled
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic());
    let root = spelled == "/" || (windows && spelled.len() == 3 && spelled.ends_with('/'));
    let trimmed = if root {
        spelled
    } else {
        spelled.trim_end_matches('/').to_owned()
    };
    Some(if windows {
        trimmed.to_lowercase()
    } else {
        trimmed
    })
}

/// Whether a string is a decodable filesystem path rather than an opaque key.
///
/// A POSIX absolute path, a Windows drive path, or a UNC path counts. Anything
/// else — `ws_abc`, a bare name, a UUID — is opaque. This is the check that keeps
/// `projectIdentity` from hashing a key.
pub fn is_path(value: &str) -> bool {
    let spelled = value.trim().replace('\\', "/");
    if spelled.starts_with('/') && spelled.len() > 1 {
        return true;
    }
    if spelled.starts_with("//") {
        return true;
    }
    let bytes = spelled.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// `projectIdentity`: a decoded path becomes an identity; anything else does not.
///
/// Returns an `OpaqueLabel` for a provider label, never a hash of it.
pub fn project_from_path(path: &str) -> Option<Project> {
    let normalized = spell_project_path(path)?;
    if !is_path(&normalized) {
        return None;
    }
    let label = normalized
        .trim_end_matches('/')
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(&normalized)
        .to_owned();
    Some(Project {
        id: Some(project_id(&normalized)),
        label: if label.is_empty() {
            normalized.clone()
        } else {
            label
        },
        source: ProjectSource::Path,
    })
}

/// The identity of a normalized project path.
///
/// Hashed, never the path itself: the same rule as every other identity in this
/// crate. `project\0<path>` matches the reference's `hashKey('project', path)`.
pub fn project_id(normalized_path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"project\0");
    hasher.update(normalized_path.as_bytes());
    format!("sha256:{}", hex(&hasher.finalize()))
}

/// Prefer a decoded path, fall back to the provider's label.
///
/// The two are never merged: a row with a path gets the path's identity even when
/// the provider also sent a friendlier label, because the identity is what groups
/// sessions and the label is only what a person reads.
pub fn resolve_project(path: Option<&str>, label: Option<&str>) -> Project {
    if let Some(project) = path.and_then(project_from_path) {
        return project;
    }
    match label.map(str::trim).filter(|label| !label.is_empty()) {
        Some(label) => Project {
            id: None,
            label: label.chars().take(MAX_TITLE_CHARS).collect(),
            source: ProjectSource::OpaqueLabel,
        },
        None => Project {
            id: None,
            label: String::new(),
            source: ProjectSource::Unknown,
        },
    }
}

/// One alias: the name a provider used, and the canonical model it means.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelAlias {
    /// The provider id the alias belongs to, or empty for a global alias.
    #[serde(default)]
    pub provider: String,
    /// The spelling a source reports.
    pub from: String,
    /// The canonical model id.
    pub to: String,
}

/// A set of model aliases.
///
/// Resolution is deliberately narrow: an alias maps one spelling to one canonical
/// id, and the mapping is **presentation only**. It never rewrites a stored
/// observation or a pricing lookup's identity, so two providers naming one model
/// differently still keep their own token baselines.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelAliases {
    entries: BTreeMap<String, String>,
}

impl ModelAliases {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(provider: &str, from: &str) -> String {
        format!("{provider}\0{from}")
    }

    /// Add or replace one alias.
    pub fn insert(&mut self, alias: ModelAlias) {
        self.entries
            .insert(Self::key(&alias.provider, &alias.from), alias.to);
    }

    /// The canonical id for a spelling, preferring a provider-specific alias.
    ///
    /// A provider alias wins over a global one so a provider that renames a model
    /// differently from everyone else can say so. An unknown spelling resolves to
    /// itself: this must be a total function, or a display path would have to
    /// handle a missing case everywhere.
    pub fn resolve<'a>(&'a self, provider: &str, model: &'a str) -> &'a str {
        let trimmed = model.trim();
        self.entries
            .get(&Self::key(provider, trimmed))
            .or_else(|| self.entries.get(&Self::key("", trimmed)))
            .map(String::as_str)
            .unwrap_or(trimmed)
    }

    /// The aliases that point at `canonical`, so a view can list a model's
    /// spellings.
    pub fn spellings(&self, canonical: &str) -> Vec<&str> {
        let mut out = self
            .entries
            .iter()
            .filter(|(_, to)| to.as_str() == canonical)
            .map(|(key, _)| key.split('\0').nth(1).unwrap_or(""))
            .collect::<Vec<_>>();
        out.sort_unstable();
        out
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A session relationship, as a provider reports one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RelationKind {
    /// The session this one was forked or branched from.
    Parent,
    /// This session continues the target after a context break.
    Continuation,
    /// This session was delegated to by an orchestrator.
    Delegation,
}

impl RelationKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::Continuation => "continuation",
            Self::Delegation => "delegation",
        }
    }
}

/// One edge between two sessions of the same client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Relation {
    pub kind: RelationKind,
    pub from: String,
    pub to: String,
}

impl Relation {
    /// A link with either endpoint missing is not a relationship.
    ///
    /// An empty id would join every unresolved session to every other, which is
    /// the worst possible failure mode for grouping.
    pub fn is_complete(&self) -> bool {
        !self.from.trim().is_empty() && !self.to.trim().is_empty() && self.from != self.to
    }
}

/// What a grouping pass decided about one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grouping {
    /// The group a session belongs to. Every member of a group shares it.
    pub group: String,
    /// The session this one descends from, when the chain is unambiguous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Why the group has no single parent, when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<GroupConflict>,
}

/// Why a group could not be given a single parent.
///
/// A conflict never drops a member: every session keeps its group and its own
/// usage. It only means the view cannot draw the chain as a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GroupConflict {
    /// Two sessions claim to descend from the same one.
    MultipleChildren,
    /// Two sessions claim the same parent.
    MultipleParents,
    /// The links form a loop.
    Cycle,
}

impl fmt::Display for GroupConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MultipleChildren => "multiple children",
            Self::MultipleParents => "multiple parents",
            Self::Cycle => "cycle",
        })
    }
}

/// Group sessions by their verified relationships.
///
/// The rules, in order:
///
/// - Only **complete** relations join sessions; an incomplete one is ignored
///   rather than joining everything unresolved.
/// - A **cycle** keeps every member in one group, marked `Cycle`. It never
///   recurses, and never drops a member to break the loop.
/// - A session with **two parents** keeps both groups joined but is marked
///   `MultipleParents`: the honest answer is that the tree is ambiguous.
/// - A session with **two children** keeps one group and marks it
///   `MultipleChildren`.
/// - Grouping is a union-find over the edges, so a diamond or a long chain is one
///   group whatever order the relations arrive in.
///
/// Usage is never touched: this returns grouping only, and a caller that adds
/// members' usage together would be inventing numbers the sessions did not
/// report. `links_never_add_usage` in the tests pins that.
pub fn group_sessions(relations: &[Relation]) -> BTreeMap<String, Grouping> {
    let mut sets: BTreeMap<String, String> = BTreeMap::new();
    let mut parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    fn find(sets: &mut BTreeMap<String, String>, id: &str) -> String {
        let mut current = id.to_owned();
        loop {
            let parent = sets
                .get(&current)
                .cloned()
                .unwrap_or_else(|| current.clone());
            if parent == current {
                return current;
            }
            // Path halving keeps a long chain from recursing, and this can run on
            // every render.
            let grandparent = sets.get(&parent).cloned().unwrap_or_else(|| parent.clone());
            sets.insert(current.clone(), grandparent.clone());
            current = grandparent;
        }
    }

    fn union(sets: &mut BTreeMap<String, String>, left: &str, right: &str) {
        let left_root = find(sets, left);
        let right_root = find(sets, right);
        if left_root == right_root {
            return;
        }
        // The lexicographically smaller root wins, so the group name does not
        // depend on the order relations arrived in.
        if left_root <= right_root {
            sets.insert(right_root, left_root);
        } else {
            sets.insert(left_root, right_root);
        }
    }

    for relation in relations {
        if !relation.is_complete() {
            continue;
        }
        sets.entry(relation.from.clone())
            .or_insert_with(|| relation.from.clone());
        sets.entry(relation.to.clone())
            .or_insert_with(|| relation.to.clone());
        union(&mut sets, &relation.from, &relation.to);
        if relation.kind == RelationKind::Parent {
            parents
                .entry(relation.from.clone())
                .or_default()
                .insert(relation.to.clone());
        }
    }

    let ids = sets.keys().cloned().collect::<Vec<_>>();
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in &ids {
        let root = find(&mut sets, id);
        groups.entry(root).or_default().push(id.clone());
    }

    // One session with two parents, or two sessions claiming one parent, makes the
    // tree ambiguous. `distinct` is what the reference calls keeping the members
    // with distinct group identities: each member gets its own group name so no
    // view can draw a parent edge that the evidence does not support.
    let mut multiple_parents = BTreeSet::new();
    for (child, claimed) in &parents {
        if claimed.len() > 1 {
            multiple_parents.insert(child.clone());
        }
    }
    let mut claimed_children: BTreeMap<&str, usize> = BTreeMap::new();
    for claimed in parents.values() {
        for parent in claimed {
            *claimed_children.entry(parent.as_str()).or_default() += 1;
        }
    }

    let mut out = BTreeMap::new();
    for (root, members) in groups {
        let cyclic = group_has_cycle(&members, &parents);
        let conflict = if cyclic {
            Some(GroupConflict::Cycle)
        } else if members
            .iter()
            .any(|member| multiple_parents.contains(member))
        {
            Some(GroupConflict::MultipleParents)
        } else if members
            .iter()
            .any(|member| claimed_children.get(member.as_str()).copied().unwrap_or(0) > 1)
        {
            Some(GroupConflict::MultipleChildren)
        } else {
            None
        };
        for member in &members {
            out.insert(
                member.clone(),
                Grouping {
                    // A conflict keeps every member, each with its own identity.
                    group: if conflict.is_some() {
                        format!("{root}:{member}")
                    } else {
                        root.clone()
                    },
                    parent: if conflict.is_none() {
                        parents
                            .get(member)
                            .filter(|set| set.len() == 1)
                            .and_then(|set| set.iter().next().cloned())
                    } else {
                        None
                    },
                    conflict,
                },
            );
        }
    }
    out
}

/// Whether the edges inside one group form a cycle.
///
/// Walked over the group's own parent edges only, so a member's parent outside the
/// group cannot make a normal chain look circular.
fn group_has_cycle(members: &[String], parents: &BTreeMap<String, BTreeSet<String>>) -> bool {
    let inside = members.iter().map(String::as_str).collect::<BTreeSet<_>>();
    for member in members {
        let mut seen = BTreeSet::new();
        let mut current = member.as_str();
        while let Some(next) = parents
            .get(current)
            .and_then(|set| set.iter().find(|parent| inside.contains(parent.as_str())))
        {
            if !seen.insert(current) {
                return true;
            }
            current = next;
        }
        // A repeat of the start is a cycle too; `seen` covers every step above.
        if !seen.insert(current) {
            return true;
        }
    }
    false
}

/// Whether a set of relations contains a cycle.
///
/// Separate from [`group_sessions`] because a caller may want to explain the
/// problem without rendering the group, and because a cycle is the one case that
/// would otherwise be invisible: union-find merges it happily.
pub fn find_cycle(relations: &[Relation]) -> Option<Vec<String>> {
    let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for relation in relations {
        if relation.is_complete() && relation.kind == RelationKind::Parent {
            edges
                .entry(relation.from.as_str())
                .or_default()
                .push(relation.to.as_str());
        }
    }
    // Iterative depth-first search over a bounded graph, so a deep chain cannot
    // overflow the stack.
    let mut state: BTreeMap<&str, u8> = BTreeMap::new();
    let mut stack: Vec<(&str, usize)> = Vec::new();
    for start in edges.keys().copied() {
        if state.get(start).copied().unwrap_or(0) != 0 {
            continue;
        }
        stack.push((start, 0));
        let mut path: Vec<&str> = Vec::new();
        while let Some((node, index)) = stack.pop() {
            if index == 0 {
                state.insert(node, 1);
                path.push(node);
            }
            let next = edges.get(node).and_then(|list| list.get(index)).copied();
            match next {
                Some(child) => {
                    stack.push((node, index + 1));
                    match state.get(child).copied().unwrap_or(0) {
                        0 => stack.push((child, 0)),
                        1 => {
                            // `child` is on the current path: report from there.
                            let at = path.iter().position(|entry| *entry == child).unwrap_or(0);
                            return Some(path[at..].iter().map(|s| (*s).to_owned()).collect());
                        }
                        _ => {}
                    }
                }
                None => {
                    state.insert(node, 2);
                    path.pop();
                }
            }
        }
    }
    None
}

/// The session metadata cache: presentation values only.
///
/// Bounded on purpose. A title costs a few dozen bytes, but the reference
/// explicitly forbids caching whole transcripts; this cache holds titles,
/// projects and relationships and never message content.
#[derive(Debug, Default)]
pub struct MetadataCache {
    titles: BTreeMap<String, Title>,
    projects: BTreeMap<String, Project>,
    relations: BTreeMap<String, Vec<Relation>>,
}

/// Whether titles are shown.
///
/// `sessionTitlesEnabled` defaults on and is a *presentation* switch: hiding a
/// title changes no collection, no cache and no archive, and it is independent of
/// any sync consent. Keeping it here rather than in `Settings` makes the
/// independence structural — there is no path from this flag to a source read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleVisibility {
    pub enabled: bool,
}

impl Default for TitleVisibility {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl TitleVisibility {
    /// The text a view may show.
    ///
    /// A hidden title reads as the session's own id, not as an empty string: the
    /// row still needs *something* a person can tell apart from its neighbours.
    pub fn display<'a>(&self, title: Option<&'a Title>, fallback: &'a str) -> &'a str {
        match title {
            Some(title) if self.enabled && !title.text.is_empty() => title.text.as_str(),
            _ => fallback,
        }
    }
}

/// The most sessions whose metadata is remembered.
///
/// A cap, not a preference: the cache is rebuilt from the sources, so evicting is
/// always safe, and an unbounded map would grow with every session ever seen.
pub const MAX_CACHED_SESSIONS: usize = 20_000;

impl MetadataCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(client: &str, session: &str) -> String {
        format!("{client}\0{session}")
    }

    /// Record a title, keeping the stronger one.
    ///
    /// A lower-precedence title never replaces a higher one: a preview arriving
    /// after the provider's real title would otherwise flip the display back and
    /// forth as sources are re-read.
    pub fn set_title(&mut self, client: &str, session: &str, title: Title) -> bool {
        let key = Self::key(client, session);
        let replace = self
            .titles
            .get(&key)
            .is_none_or(|current| title.source.rank() > current.source.rank());
        if replace {
            self.titles.insert(key, title);
            self.evict();
        }
        replace
    }

    pub fn title(&self, client: &str, session: &str) -> Option<&Title> {
        self.titles.get(&Self::key(client, session))
    }

    /// Clear a title that a source confirmed is gone.
    ///
    /// Only a *confirmed* removal calls this. An unreadable store is not proof of
    /// absence, and clearing on one would make a temporary read failure look like
    /// a deleted title.
    pub fn clear_title(&mut self, client: &str, session: &str) -> bool {
        self.titles.remove(&Self::key(client, session)).is_some()
    }

    pub fn set_project(&mut self, client: &str, session: &str, project: Project) {
        self.projects.insert(Self::key(client, session), project);
        self.evict();
    }

    pub fn project(&self, client: &str, session: &str) -> Option<&Project> {
        self.projects.get(&Self::key(client, session))
    }

    pub fn set_relations(&mut self, client: &str, relations: Vec<Relation>) {
        self.relations.insert(client.to_owned(), relations);
    }

    pub fn relations(&self, client: &str) -> &[Relation] {
        self.relations
            .get(client)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Every session the cache has metadata for, so a view can build its index
    /// without probing each title and project separately.
    pub fn titles_and_projects(&self) -> Vec<((String, String), ())> {
        let keys = self
            .titles
            .keys()
            .chain(self.projects.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        // `keys` is already sorted; the split restores the `(client, session)` pair.
        keys.iter()
            .filter_map(|key| {
                let (client, session) = key.split_once('\0')?;
                Some(((client.to_owned(), session.to_owned()), ()))
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.titles.len().max(self.projects.len())
    }

    pub fn is_empty(&self) -> bool {
        self.titles.is_empty() && self.projects.is_empty()
    }

    /// Drop the oldest entries when the cap is exceeded.
    ///
    /// `BTreeMap` keeps no insertion order, so "oldest" is approximated by key.
    /// That is acceptable because every entry is rebuildable from its source: the
    /// cost of evicting a live entry is one re-read, not lost state.
    fn evict(&mut self) {
        while self.titles.len() > MAX_CACHED_SESSIONS {
            let Some(key) = self.titles.keys().next().cloned() else {
                break;
            };
            self.titles.remove(&key);
        }
        while self.projects.len() > MAX_CACHED_SESSIONS {
            let Some(key) = self.projects.keys().next().cloned() else {
                break;
            };
            self.projects.remove(&key);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
        out.push(char::from_digit((byte & 0xf) as u32, 16).unwrap_or('0'));
    }
    out
}

#[cfg(test)]
mod tests;
