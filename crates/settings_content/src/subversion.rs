use crate::DockPosition;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

#[with_fallible_options]
#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct SvnSettingsContent {
    /// Enable SVN in local Windows projects. Default is true.
    pub enabled: Option<bool>,
    /// Check the project folder and its ancestors for a working copy. Default is true.
    pub auto_detect: Option<bool>,
    /// Refresh changes when files change or the project gains focus. Default is true.
    pub auto_refresh: Option<bool>,
    /// Show local SVN changes in the active editor gutter when Git is absent.
    pub gutter: Option<bool>,
    /// Include remote locks in automatic checks. Default is false.
    pub auto_check_locks: Option<bool>,
    /// Check for incoming revisions automatically. Default is false.
    pub auto_check_incoming: Option<bool>,
    /// Delay between remote checks while the project is active.
    pub remote_interval_seconds: Option<u32>,
    /// Display the panel button in the status bar.
    pub button: Option<bool>,
    /// The default location of the SVN panel.
    pub dock: Option<DockPosition>,
    /// The initial width of the SVN panel in pixels.
    pub default_width: Option<u32>,
    /// Limit the size of each side of a comparison in megabytes.
    pub max_diff_size_mb: Option<u32>,
    /// Display unversioned folder contents in the changes tree.
    pub show_unversioned_contents: Option<bool>,
    /// Show locked files even when their contents are unchanged.
    pub show_lock_only_files: Option<bool>,
    /// Keep local locks after a commit.
    pub keep_locks_after_commit: Option<bool>,
    /// Attempt a safe update to the committed revision after a commit.
    pub update_after_commit: Option<bool>,
    /// Seed new commit messages with this text.
    pub commit_template: Option<String>,
    /// Path patterns relative to the working copy to exclude from Select All.
    pub commit_exclusions: Option<Vec<String>>,
    /// What to do before editing a file marked svn:needs-lock.
    pub lock_on_edit: Option<SvnLockOnEdit>,
    /// Absolute path to xlCompare.exe for spreadsheet comparisons.
    pub xl_compare_path: Option<String>,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom,
)]
#[serde(rename_all = "snake_case")]
pub enum SvnLockOnEdit {
    Never,
    #[default]
    Prompt,
    Always,
}
