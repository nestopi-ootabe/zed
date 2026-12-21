use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[cfg(all(windows, target_pointer_width = "64"))]
mod client;
#[cfg(all(windows, target_pointer_width = "64"))]
mod ffi;
#[cfg(all(windows, target_pointer_width = "64"))]
pub use client::{Client, IgnoreMatcher, Runtime};

#[cfg(all(test, windows, target_pointer_width = "64"))]
mod tests;

pub type Properties = BTreeMap<String, Vec<u8>>;

#[derive(Debug)]
pub struct FileTooLarge;

impl std::fmt::Display for FileTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("File exceeds size limit")
    }
}

impl std::error::Error for FileTooLarge {}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Revision {
    #[default]
    Unspecified,
    Number(i32),
    Base,
    Working,
    Head,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[repr(i32)]
pub enum Depth {
    Existing = -2,
    Empty = 0,
    Files = 1,
    Children = 2,
    Infinity = 3,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ConflictKind {
    Text,
    Property,
    Tree,
    Multiple,
    Unknown,
}

impl ConflictKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Property => "Property",
            Self::Tree => "Tree",
            Self::Multiple => "Multiple",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[repr(i32)]
pub enum Resolution {
    Theirs = 2,
    Mine = 3,
    Working = 6,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    pub token: String,
    pub owner: String,
    pub comment: String,
    pub created_micros: i64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockState {
    Unknown,
    Free,
    Here,
    Elsewhere,
    Broken,
    Stolen,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    #[default]
    None,
    Unversioned,
    Normal,
    Added,
    Missing,
    Deleted,
    Replaced,
    Modified,
    Merged,
    Conflicted,
    Ignored,
    Obstructed,
    External,
    Incomplete,
}

impl State {
    pub fn changed(self) -> bool {
        !matches!(
            self,
            Self::None | Self::Normal | Self::Ignored | Self::External
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None | Self::Normal => "",
            Self::Unversioned => "?",
            Self::Added => "A",
            Self::Missing => "!",
            Self::Deleted => "D",
            Self::Replaced => "R",
            Self::Modified => "M",
            Self::Merged => "G",
            Self::Conflicted => "C",
            Self::Ignored => "I",
            Self::Obstructed => "~",
            Self::External => "X",
            Self::Incomplete => "!",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OmittedChildren {
    Limit(usize),
    Unreadable(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: PathBuf,
    pub directory: bool,
    pub versioned: bool,
    pub state: State,
    pub text: State,
    pub properties: State,
    pub conflict: Option<ConflictKind>,
    pub switched: bool,
    pub external: bool,
    pub copied: bool,
    pub copy_from: Option<(String, i32)>,
    pub sparse: bool,
    pub revision: i32,
    pub repository_path: String,
    pub repository_root: String,
    pub changelist: String,
    pub moved_from: Option<PathBuf>,
    pub moved_to: Option<PathBuf>,
    pub local_lock: Option<Lock>,
    pub remote_lock: Option<Lock>,
    pub remote_checked: bool,
    pub invalid_local_lock: bool,
    pub incoming: State,
    pub stamp: Option<(u64, u128)>,
    pub omitted_children: Option<OmittedChildren>,
    pub content_matches_base: Option<bool>,
}

impl Entry {
    pub fn can_resolve_side(&self) -> bool {
        !self.directory && self.conflict == Some(ConflictKind::Text)
    }

    fn can_pair_move(&self) -> bool {
        !self.directory
            && self.partner().is_none()
            && !self.copied
            && self.conflict.is_none()
            && !self.switched
            && !self.external
    }

    pub fn is_move_source(&self) -> bool {
        self.can_pair_move()
            && matches!(self.state, State::Missing | State::Deleted)
            && self.stamp.is_none()
    }

    pub fn is_move_destination(&self) -> bool {
        self.can_pair_move()
            && matches!(self.state, State::Added | State::Unversioned)
            && self.stamp.is_some()
    }

    pub fn can_unstage(&self) -> bool {
        self.versioned
            && !self.external
            && !self.switched
            && self.conflict.is_none()
            && matches!(self.state, State::Added | State::Deleted | State::Replaced)
    }

    pub fn identical_recreation(&self) -> bool {
        self.recreated() && self.content_matches_base == Some(true)
    }

    pub fn recreated(&self) -> bool {
        self.state == State::Deleted
            && !self.directory
            && !self.copied
            && self.conflict.is_none()
            && self.moved_to.is_none()
            && self.stamp.is_some()
    }

    pub fn invalidate_lock_check(&mut self) {
        self.invalid_local_lock =
            matches!(self.lock_state(), LockState::Broken | LockState::Stolen);
        self.remote_checked = false;
    }

    pub fn lock_state(&self) -> LockState {
        if !self.remote_checked && !self.invalid_local_lock {
            return LockState::Unknown;
        }
        match (&self.local_lock, &self.remote_lock) {
            (None, None) => LockState::Free,
            (Some(_), None) => LockState::Broken,
            (None, Some(_)) => LockState::Elsewhere,
            (Some(local), Some(remote)) if local.token == remote.token => LockState::Here,
            (Some(_), Some(_)) => LockState::Stolen,
        }
    }

    pub fn changed(&self) -> bool {
        self.state.changed() || self.properties.changed() || self.conflict.is_some()
    }

    pub fn partner(&self) -> Option<&PathBuf> {
        self.moved_from.as_ref().or(self.moved_to.as_ref())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub url: String,
    pub revision: i32,
    pub repository_root: String,
    pub repository_uuid: String,
    pub directory: bool,
    pub last_changed: i32,
    pub copy_from: Option<(String, i32)>,
    pub working_copy_root: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogPath {
    pub path: String,
    pub action: char,
    pub directory: bool,
    pub copy_from: Option<(String, i32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub revision: i32,
    pub author: String,
    pub date: String,
    pub message: String,
    pub paths: Vec<LogPath>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    pub line: i64,
    pub revision: i32,
    pub author: String,
    pub date: String,
    pub text: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Notification {
    pub path: PathBuf,
    pub action: i32,
    pub changed: bool,
    pub conflict: bool,
    pub error: Option<String>,
}

impl Notification {
    pub fn merge_change(&self) -> Option<State> {
        if !self.path.is_absolute() {
            return None;
        }
        // A directory update can be a traversal notification without any local edit.
        match self.action {
            8 => Some(State::Deleted),
            9 => Some(State::Added),
            31 => Some(State::Replaced),
            49 | 52 => Some(State::Modified),
            10 if self.changed => Some(State::Modified),
            _ if self.conflict => Some(State::Conflicted),
            _ => None,
        }
    }

    pub fn skipped(&self) -> bool {
        // svn_wc_notify_skip, update_skip_{obstruction,working_only,access_denied}, skip_conflicted.
        matches!(self.action, 7 | 42..=44 | 68)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthChallenge {
    pub realm: String,
    pub username: String,
    pub attempt: u8,
}

pub type AuthPrompt = Box<dyn Fn(AuthChallenge) -> Option<Credentials> + Send>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Progress {
    Transfer(i64, i64),
    Checkout {
        received: u64,
        path: PathBuf,
        completed: bool,
    },
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Drop for Credentials {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.password.zeroize();
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommitResult {
    pub revision: Option<i32>,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cleanup {
    pub break_locks: bool,
    pub repair_timestamps: bool,
    pub clear_cache: bool,
    pub vacuum: bool,
    pub include_externals: bool,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            break_locks: true,
            repair_timestamps: true,
            clear_cache: true,
            vacuum: true,
            include_externals: false,
        }
    }
}
