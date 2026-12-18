use settings::{RegisterSetting, Settings, SettingsContent, SvnLockOnEdit};
use workspace::dock::DockPosition;

#[derive(Debug, Clone, PartialEq, RegisterSetting)]
pub struct SvnSettings {
    pub enabled: bool,
    pub auto_detect: bool,
    pub auto_refresh: bool,
    pub gutter: bool,
    pub auto_check_locks: bool,
    pub auto_check_incoming: bool,
    pub interval: u32,
    pub button: bool,
    pub dock: DockPosition,
    pub width: u32,
    pub diff_limit: usize,
    pub unversioned: bool,
    pub show_locks: bool,
    pub keep_locks: bool,
    pub update_after_commit: bool,
    pub template: String,
    pub exclusions: Vec<String>,
    pub lock_on_edit: SvnLockOnEdit,
    pub xl_compare: Option<String>,
}

impl Settings for SvnSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let settings = content.svn.clone().unwrap_or_default();
        Self {
            enabled: settings.enabled.unwrap_or(true),
            auto_detect: settings.auto_detect.unwrap_or(true),
            auto_refresh: settings.auto_refresh.unwrap_or(true),
            gutter: settings.gutter.unwrap_or(true),
            auto_check_locks: settings.auto_check_locks.unwrap_or(false),
            auto_check_incoming: settings.auto_check_incoming.unwrap_or(false),
            interval: settings
                .remote_interval_seconds
                .unwrap_or(300)
                .clamp(30, 86_400),
            button: settings.button.unwrap_or(true),
            dock: match settings.dock {
                Some(settings::DockPosition::Right) => DockPosition::Right,
                _ => DockPosition::Left,
            },
            width: settings.default_width.unwrap_or(340).clamp(220, 1200),
            diff_limit: settings.max_diff_size_mb.unwrap_or(8).clamp(1, 64) as usize * 1024 * 1024,
            unversioned: settings.show_unversioned_contents.unwrap_or(true),
            show_locks: settings.show_lock_only_files.unwrap_or(true),
            keep_locks: settings.keep_locks_after_commit.unwrap_or(false),
            update_after_commit: settings.update_after_commit.unwrap_or(false),
            template: settings.commit_template.unwrap_or_default(),
            exclusions: settings.commit_exclusions.unwrap_or_default(),
            lock_on_edit: settings.lock_on_edit.unwrap_or_default(),
            xl_compare: settings.xl_compare_path,
        }
    }
}
