pub use svn_native::*;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

mod content;
#[cfg(all(windows, target_pointer_width = "64"))]
mod history;
#[cfg(all(windows, target_pointer_width = "64"))]
mod ignores;
#[cfg(all(windows, target_pointer_width = "64"))]
mod operations;
mod paths;
#[cfg(all(windows, target_pointer_width = "64"))]
mod process;
#[cfg(all(windows, target_pointer_width = "64"))]
mod renames;
#[cfg(all(windows, target_pointer_width = "64"))]
mod stash;
#[cfg(all(windows, target_pointer_width = "64"))]
pub use history::{join_url as repository_url, local_log_path};
#[cfg(all(test, windows, target_pointer_width = "64"))]
mod tests;

pub use content::{Document, TextFile, TextHunk, decode, normalize_endings, replace_hunk};
pub use paths::{check_checkout_path, discover, normalize, path_key, relative_path, target_path};
#[cfg(all(windows, target_pointer_width = "64"))]
pub use process::{Backend, Job, run_worker};

pub const DEFAULT_DIFF_LIMIT: usize = 8 * 1024 * 1024;
pub const MAX_DIFF_LIMIT: usize = 64 * 1024 * 1024;

#[cfg(all(windows, target_pointer_width = "64"))]
pub fn history_url(value: &str) -> Option<String> {
    let url = operations::url(value).ok()?;
    url.username().is_empty().then(|| url.into())
}

#[cfg(all(windows, target_pointer_width = "64"))]
pub fn checkout_folder_name(value: &str) -> Option<String> {
    let url = operations::url(value.trim()).ok()?;
    let last = url.path().trim_end_matches('/').rsplit('/').next()?;
    let name = percent_encoding::percent_decode_str(last)
        .decode_utf8()
        .ok()?;
    if name.is_empty()
        || name.contains(['/', '\\', '"', '<', '>', '|', '?', '*'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    relative_path(Path::new(""), Path::new(name.as_ref())).ok()?;
    Some(name.into_owned())
}

pub fn data_key(root: &Path, folders: &[PathBuf]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut key = Sha256::new();
    for path in std::iter::once(root).chain(folders.iter().map(PathBuf::as_path)) {
        key.update(path_key(path));
        key.update([0]);
    }
    format!("{:x}", key.finalize())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub info: Info,
    pub entries: Vec<Entry>,
    pub checked_millis: Option<u64>,
    pub incoming: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusOptions {
    pub directory: Option<PathBuf>,
    pub recursive: bool,
    pub include_unversioned_children: bool,
    pub remote: bool,
    pub ignored: bool,
}

impl Default for StatusOptions {
    fn default() -> Self {
        Self {
            directory: None,
            recursive: false,
            include_unversioned_children: true,
            remote: false,
            ignored: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub path: PathBuf,
    pub before_label: String,
    pub after_label: String,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
    pub old_properties: Properties,
    pub new_properties: Properties,
    pub note: String,
    pub editable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Comparison {
    Working(PathBuf),
    Historical {
        path: LogPath,
        revision: i32,
    },
    Revisions {
        path: PathBuf,
        directory: bool,
        from: i32,
        to: Option<i32>,
    },
    Stash {
        id: String,
        path: PathBuf,
        working: bool,
        other_id: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RenamePair {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub source_hash: [u8; 32],
    pub destination_hash: [u8; 32],
    pub similarity: u8,
    pub recommended: bool,
    pub source_properties: [u8; 32],
    pub destination_properties: [u8; 32],
}

impl RenamePair {
    pub fn exact(&self) -> bool {
        self.source_hash == self.destination_hash
    }

    pub fn same_name(&self) -> bool {
        self.source
            .file_name()
            .zip(self.destination.file_name())
            .is_some_and(|(from, to)| {
                from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase()
            })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommitOptions {
    pub message: String,
    pub keep_locks: bool,
    pub update_after: bool,
    pub renames: Vec<RenamePair>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StashCopy {
    pub repository_path: String,
    pub revision: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StashSummary {
    pub id: String,
    pub manual: bool,
    pub message: String,
    pub created_millis: u64,
    pub revision: i32,
    pub items: Vec<StashItem>,
    pub move_partners: BTreeMap<PathBuf, PathBuf>,
    pub copy_sources: BTreeMap<PathBuf, StashCopy>,
    pub size: u64,
}

impl StashSummary {
    pub fn selection_for(&self, path: &Path, recursive: bool) -> BTreeSet<PathBuf> {
        let mut selected = self
            .items
            .iter()
            .filter(|item| item.path == path || (recursive && item.path.starts_with(path)))
            .flat_map(|item| std::iter::once(&item.path).chain(self.move_partners.get(&item.path)))
            .cloned()
            .collect::<BTreeSet<_>>();
        if let Some(root) = path
            .ancestors()
            .find(|parent| self.copy_sources.contains_key(*parent))
        {
            selected.extend(
                self.items
                    .iter()
                    .filter(|item| item.path.starts_with(root))
                    .map(|item| item.path.clone()),
            );
        }
        selected
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StashItem {
    pub path: PathBuf,
    pub state: State,
    pub directory: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum StashAction {
    List,
    Preview,
    Create {
        message: String,
        unlock: bool,
    },
    Apply {
        id: String,
        paths: Vec<PathBuf>,
        copy_sources: BTreeMap<PathBuf, StashCopy>,
        remove_after: bool,
    },
    Delete {
        id: String,
    },
    Rename {
        id: String,
        message: String,
    },
    Export {
        id: String,
        destination: PathBuf,
    },
    Import {
        source: PathBuf,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePlan {
    pub source: String,
    pub revision: i32,
    pub destination: String,
    pub destination_revision: i32,
    pub fingerprint: Vec<u8>,
    pub changes: BTreeMap<PathBuf, State>,
    pub conflicts: BTreeSet<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestorePlan {
    pub path: PathBuf,
    pub revision: i32,
    pub fingerprint: Vec<u8>,
    pub additions: Vec<PathBuf>,
    pub removals: Vec<PathBuf>,
    pub changes: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnlockMode {
    Here,
    Unchanged,
    Break,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Operation {
    ReadGlobalIgnores,
    WriteGlobalIgnores {
        fingerprint: String,
        patterns: Option<String>,
    },
    EditFolderIgnores {
        expected: Option<Vec<u8>>,
        patterns: Option<String>,
    },
    Status(StatusOptions),
    Inspect {
        path: PathBuf,
        remote: bool,
    },
    Base {
        path: PathBuf,
        limit: usize,
    },
    Log {
        path: Option<PathBuf>,
        start: Revision,
        limit: i32,
    },
    Diff {
        comparison: Comparison,
        limit: usize,
    },
    Blame(PathBuf),
    LockTargets {
        paths: Vec<PathBuf>,
        changes_only: bool,
    },
    ExpandSelection,
    RenameCandidates {
        staging: bool,
    },
    Commit(CommitOptions),
    PreviewUpdate {
        revision: i32,
    },
    Update {
        revision: Revision,
        include_externals: bool,
        approved: Option<[u8; 32]>,
    },
    Stage {
        renames: Vec<RenamePair>,
    },
    StageExactMoves {
        renames: Vec<RenamePair>,
    },
    Unstage,
    Rename {
        name: String,
    },
    Delete,
    Revert {
        unlock: bool,
    },
    DiscardWithoutBackup {
        unlock: bool,
        fingerprint: String,
    },
    RevertHunk {
        path: PathBuf,
        expected: Vec<u8>,
        base: Vec<u8>,
        hunk: TextHunk,
    },
    UndoHunk {
        path: PathBuf,
        expected: Vec<u8>,
        restore: Vec<u8>,
    },
    Lock {
        comment: String,
    },
    Unlock(UnlockMode),
    Changelist {
        name: Option<String>,
    },
    SetProperty {
        name: String,
        expected: Option<Vec<u8>>,
        value: Option<Vec<u8>>,
    },
    Ignore {
        directory: PathBuf,
        pattern: String,
        recursive: bool,
        preview: bool,
    },
    Resolve(Resolution),
    Cleanup(Cleanup),
    Checkout {
        url: String,
        revision: Revision,
        include_externals: bool,
    },
    Branch {
        source: String,
        destination: String,
        revision: Revision,
        message: String,
    },
    PreviewMerge {
        source: String,
    },
    Merge(MergePlan),
    PreviewRestore {
        path: PathBuf,
        revision: i32,
    },
    Restore(RestorePlan),
    Stash(StashAction),
}

impl Operation {
    pub fn uses_network(&self) -> bool {
        matches!(
            self,
            Self::Status(StatusOptions { remote: true, .. })
                | Self::Inspect { remote: true, .. }
                | Self::LockTargets { .. }
                | Self::Log { .. }
                | Self::Blame(_)
                | Self::Diff {
                    comparison: Comparison::Historical { .. } | Comparison::Revisions { .. },
                    ..
                }
                | Self::Commit(_)
                | Self::PreviewUpdate { .. }
                | Self::Update { .. }
                | Self::Lock { .. }
                | Self::Unlock(_)
                | Self::Revert { unlock: true }
                | Self::DiscardWithoutBackup { unlock: true, .. }
                | Self::Stash(StashAction::Create { unlock: true, .. })
                | Self::Checkout { .. }
                | Self::Branch { .. }
                | Self::PreviewMerge { .. }
                | Self::Merge(_)
                | Self::PreviewRestore { .. }
                | Self::Restore(_)
        ) || matches!(self, Self::Stash(StashAction::Apply { copy_sources, .. }) if !copy_sources.is_empty())
    }

    pub fn mutates(&self) -> bool {
        !matches!(
            self,
            Self::ReadGlobalIgnores
                | Self::Status(_)
                | Self::Inspect { .. }
                | Self::LockTargets { .. }
                | Self::Base { .. }
                | Self::Log { .. }
                | Self::Diff { .. }
                | Self::Blame(_)
                | Self::ExpandSelection
                | Self::RenameCandidates { .. }
                | Self::PreviewMerge { .. }
                | Self::PreviewUpdate { .. }
                | Self::PreviewRestore { .. }
                | Self::Ignore { preview: true, .. }
                | Self::Stash(StashAction::List | StashAction::Preview)
        )
    }

    pub fn modifies_files(&self) -> bool {
        matches!(
            self,
            Self::Commit(_)
                | Self::Update { .. }
                | Self::Unlock(UnlockMode::Here | UnlockMode::Unchanged)
                | Self::Unstage
                | Self::Delete
                | Self::Revert { .. }
                | Self::DiscardWithoutBackup { .. }
                | Self::Rename { .. }
                | Self::RevertHunk { .. }
                | Self::UndoHunk { .. }
                | Self::Resolve(_)
                | Self::Merge(_)
                | Self::Restore(_)
                | Self::Stash(StashAction::Create { .. } | StashAction::Apply { .. })
                | Self::Checkout { .. }
        ) || matches!(self, Self::Stage { renames } | Self::StageExactMoves { renames } if !renames.is_empty())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IgnorePreview {
    pub paths: Vec<PathBuf>,
    pub truncated: bool,
    pub skipped: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Reply {
    DiscardBackupFailed {
        error: String,
        selection: Vec<Entry>,
        fingerprint: String,
    },
    GlobalIgnores {
        path: PathBuf,
        fingerprint: String,
        configured: Option<String>,
        effective: Vec<String>,
    },
    Status(Snapshot),
    Inspect {
        entry: Entry,
        properties: Properties,
    },
    Base(Option<String>),
    Log {
        entries: Vec<LogEntry>,
        base_revision: i32,
        last_changed: i32,
    },
    Diff(Diff),
    DiffTooLarge,
    Blame(Vec<Annotation>),
    LockTargets(Vec<Entry>),
    Candidates(Vec<RenamePair>),
    Expanded(Vec<Entry>),
    Preview(IgnorePreview),
    Merge(MergePlan),
    Merged {
        message: String,
        paths: BTreeSet<PathBuf>,
    },
    Restore(RestorePlan),
    UpdatePreview {
        revision: i32,
        changes: usize,
        fingerprint: [u8; 32],
    },
    StashReady,
    Stashes {
        stashes: Vec<StashSummary>,
        warnings: Vec<String>,
    },
    Undo {
        path: PathBuf,
        expected: Vec<u8>,
        restore: Vec<u8>,
    },
    Completed(String),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub root: PathBuf,
    pub selection: Vec<Entry>,
    pub operation: Operation,
    pub credentials: Option<Credentials>,
    pub storage: PathBuf,
    pub config: Option<PathBuf>,
    pub identity: Option<(String, String)>,
}

impl Request {
    pub fn new(root: &Path, storage: &Path, operation: Operation) -> Self {
        Self {
            root: root.to_path_buf(),
            selection: Vec::new(),
            operation,
            credentials: None,
            storage: storage.to_path_buf(),
            config: None,
            identity: None,
        }
    }
}

pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
