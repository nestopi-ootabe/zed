use crate::{
    commands::Command,
    tree::{Page, Row, Tree},
    *,
};
use anyhow::{Context as _, Result, ensure};
use editor::{Editor, EditorEvent};
use gpui::{AppContext, EntityId, Subscription, Task, UniformListScrollHandle};
use language::Buffer;
use project::ProjectItem;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use svn::{
    Backend, Comparison, Credentials, Entry, Job, LogEntry, Operation, Reply, Request, Revision,
    Snapshot, StashSummary, StatusOptions,
};
use ui::prelude::*;

pub struct Repository {
    pub(crate) backend: Option<Arc<Backend>>,
    pub snapshot: Snapshot,
    pub locks: BTreeMap<PathBuf, Entry>,
    // A single-path check can be newer than the last full server query.
    pub(super) unlocked_checks: BTreeMap<PathBuf, bool>,
    pub version: u64,
    pub generation: u64,
    changes: u64,
    pub job: Option<Arc<Job>>,
    pub writing: bool,
    pub refreshing: bool,
    pub background_refresh: bool,
    refresh_succeeded: bool,
    pub activity: String,
    pub last_remote: Option<u64>,
    pub remote_failure: bool,
    active: BTreeMap<EntityId, bool>,
    pub(crate) invalidated: bool,
}

impl Repository {
    fn shared(path: &Path, cx: &mut App) -> Entity<Self> {
        let key = svn::path_key(path);
        if let Some(entity) = cx
            .global::<Registry>()
            .repositories
            .get(&key)
            .and_then(WeakEntity::upgrade)
        {
            return entity;
        }
        let entity = cx.new(|_| Self {
            backend: None,
            snapshot: Snapshot::default(),
            locks: BTreeMap::new(),
            unlocked_checks: BTreeMap::new(),
            version: 0,
            generation: 0,
            changes: 0,
            job: None,
            writing: false,
            refreshing: false,
            background_refresh: false,
            refresh_succeeded: false,
            activity: String::new(),
            last_remote: None,
            remote_failure: false,
            active: BTreeMap::new(),
            invalidated: false,
        });
        let registry = cx.global_mut::<Registry>();
        registry
            .repositories
            .retain(|_, entry| entry.upgrade().is_some());
        registry.repositories.insert(key, entity.downgrade());
        entity
    }

    pub fn identity(&self) -> Option<(String, String)> {
        let info = &self.snapshot.info;
        (!info.repository_uuid.is_empty()).then(|| (info.repository_uuid.clone(), info.url.clone()))
    }

    fn status(&mut self, mut snapshot: Snapshot) {
        if let Some((uuid, url)) = self.identity()
            && (uuid != snapshot.info.repository_uuid || url != snapshot.info.url)
        {
            self.generation += 1;
            self.locks.clear();
            self.unlocked_checks.clear();
            self.snapshot = Snapshot::default();
            self.last_remote = None;
            self.remote_failure = false;
        }
        if let Some(checked) = snapshot.checked_millis {
            self.last_remote = Some(checked);
            self.unlocked_checks.clear();
            self.remote_failure = false;
            self.locks = snapshot
                .entries
                .iter()
                .filter(|entry| entry.remote_lock.is_some() || entry.local_lock.is_some())
                .map(|entry| (entry.path.clone(), entry.clone()))
                .collect();
        } else {
            snapshot.checked_millis = self.snapshot.checked_millis;
            snapshot.incoming = self.snapshot.incoming;
            let mut previous = std::mem::take(&mut self.locks);
            for entry in &mut snapshot.entries {
                if snapshot.incoming
                    && let Ok(index) = self
                        .snapshot
                        .entries
                        .binary_search_by(|old| old.path.cmp(&entry.path))
                    && let Some(old) = self.snapshot.entries.get(index)
                    && old.revision == entry.revision
                {
                    entry.incoming = old.incoming;
                }
                if let Some(lock) = previous.remove(&entry.path) {
                    if lock.local_lock == entry.local_lock {
                        entry.invalid_local_lock = lock.invalid_local_lock;
                        entry.remote_lock = lock.remote_lock;
                        entry.remote_checked = lock.remote_checked;
                    } else {
                        self.unlocked_checks.insert(entry.path.clone(), false);
                    }
                }
                if entry.local_lock.is_some() || entry.remote_lock.is_some() {
                    self.locks.insert(entry.path.clone(), entry.clone());
                }
            }
            // A local status omits unchanged files locked in other working copies.
            for (path, lock) in previous {
                if lock.local_lock.is_none() {
                    self.locks.insert(path, lock);
                } else {
                    self.unlocked_checks.insert(path, false);
                }
            }
        }
        if !self.background_refresh
            || self.version == 0
            || self.snapshot.checked_millis.is_some() != snapshot.checked_millis.is_some()
            || self.snapshot.info != snapshot.info
            || self.snapshot.incoming != snapshot.incoming
            || self.snapshot.entries != snapshot.entries
        {
            self.version += 1;
        }
        self.snapshot = snapshot;
    }

    pub(super) fn verified_unlocked(&self, path: &Path) -> bool {
        self.unlocked_checks
            .get(path)
            .copied()
            .unwrap_or(self.last_remote.is_some() && !self.remote_failure)
    }

    fn unverify_lock(&mut self, path: &Path) {
        self.unlocked_checks.insert(path.to_path_buf(), false);
        if let Some(entry) = self.locks.get_mut(path) {
            entry.invalidate_lock_check();
        }
        if let Ok(index) = self
            .snapshot
            .entries
            .binary_search_by(|entry| entry.path.as_path().cmp(path))
            && let Some(entry) = self.snapshot.entries.get_mut(index)
        {
            entry.invalidate_lock_check();
        }
        self.version += 1;
    }

    fn unverify_locks(&mut self) {
        self.last_remote = None;
        self.unlocked_checks.clear();
        for entry in self.locks.values_mut().chain(&mut self.snapshot.entries) {
            entry.invalidate_lock_check();
        }
        self.version += 1;
    }

    pub(crate) fn invalidate(&mut self) {
        self.invalidated = true;
        self.changes = self.changes.wrapping_add(1);
    }

    pub fn suspend(&mut self, id: EntityId) {
        self.active.remove(&id);
        if self.active.is_empty()
            && !self.writing
            && let Some(backend) = &self.backend
        {
            backend.suspend();
        }
    }
}

#[cfg(test)]
#[gpui::test]
fn local_status_tracks_lock_tokens_without_losing_remote_locks(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        cx.set_global(Registry::default());
        let root = Path::new(r"C:\wc");
        let repository = Repository::shared(root, cx);
        repository.update(cx, |repo, _| {
            let lock = |token: &str| svn::Lock {
                token: token.into(),
                owner: "same owner".into(),
                created_micros: 1,
                comment: String::new(),
            };
            let file =
                |path: &str, local: Option<&str>, remote: Option<&str>, remote_checked| Entry {
                    path: root.join(path),
                    local_lock: local.map(lock),
                    remote_lock: remote.map(lock),
                    remote_checked,
                    versioned: true,
                    state: svn::State::Normal,
                    ..Default::default()
                };
            repo.status(Snapshot {
                checked_millis: Some(10),
                entries: vec![
                    file("broken", Some("old"), None, true),
                    file("elsewhere", None, Some("other"), true),
                    file("released", Some("token"), Some("token"), true),
                    file("replaced", Some("local"), Some("stolen"), true),
                ],
                ..Default::default()
            });
            repo.unverify_locks();
            repo.status(Snapshot {
                entries: vec![
                    file("broken", Some("old"), None, false),
                    file("new", Some("new"), None, false),
                    file("replaced", Some("local"), None, false),
                ],
                ..Default::default()
            });
            assert!(!repo.locks.contains_key(&root.join("released")));
            let state = |name: &str| repo.locks.get(&root.join(name)).map(Entry::lock_state);
            assert_eq!(state("broken"), Some(svn::LockState::Broken));
            assert_eq!(state("elsewhere"), Some(svn::LockState::Unknown));
            assert_eq!(state("new"), Some(svn::LockState::Unknown));
            assert_eq!(state("replaced"), Some(svn::LockState::Stolen));
            repo.status(Snapshot {
                entries: vec![file("replaced", Some("replacement"), None, false)],
                ..Default::default()
            });
            assert!(repo.locks.get(&root.join("replaced")).is_some_and(|entry| {
                entry.lock_state() == svn::LockState::Unknown && !entry.invalid_local_lock
            }));
        });
    });
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct LastOptions {
    pub repository: String,
    pub branch_parent: Option<String>,
    pub branch_revision: Option<i32>,
    pub checkout_branch: Option<bool>,
    pub merge_source: Option<String>,
    pub ignore_descendants: bool,
    pub unlock_stash: Option<bool>,
    pub unlock_discard: Option<bool>,
    pub remove_stash: Option<bool>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct PanelState {
    previous: LastOptions,
    message: String,
    history: Vec<String>,
    name: String,
    flat: bool,
    scoped: bool,
    show_locks: Option<bool>,
    unversioned: Option<bool>,
    comparison: diff::ViewOptions,
    log_split: Option<f32>,
    stash_split: Option<f32>,
}

pub struct Browser {
    pub root: Root,
    pub settings: SvnSettings,
    pub repository: Entity<Repository>,
    pub project: Entity<Project>,
    pub workspace: WeakEntity<Workspace>,
    pub page: Page,
    pub page_states: BTreeMap<Page, tree::PageState>,
    pub selected: Option<Row>,
    pub checked: BTreeSet<PathBuf>,
    pub lock_selection: BTreeMap<PathBuf, String>,
    pub lock_files: Option<Vec<Entry>>,
    pub lock_review: Option<WeakEntity<lock_review::LockReview>>,
    pub stash_checked: BTreeSet<PathBuf>,
    pub tree: Tree,
    pub scroll: UniformListScrollHandle,
    pub filters: Entity<Editor>,
    pub commit: Entity<Editor>,
    pub log: Vec<LogEntry>,
    pub log_revisions: Option<(i32, i32)>,
    pub(super) log_split: f32,
    pub(super) stash_split: f32,
    save_log_split: Task<()>,
    pub log_path: Option<PathBuf>,
    pub stashes: Vec<StashSummary>,
    pub messages: Vec<(bool, String)>,
    pub credentials: Option<((String, String), Credentials)>,
    generation: u64,
    pub undo: Vec<Arc<UndoChange>>,
    pub comparisons: Vec<WeakEntity<diff::DiffView>>,
    pub preview: diff::Navigation,
    pub refresh_view: Option<WeakEntity<diff::DiffView>>,
    pub comparison: diff::ViewOptions,
    previous: LastOptions,
    pub active: bool,
    one_shot: bool,
    pub(super) panel_open: bool,
    pub active_path: Option<PathBuf>,
    pub lock_subscription: Option<Subscription>,
    pub lock_prompted: bool,
    pub pending_lock: Option<PathBuf>,
    pub(crate) gutter: gutter::Gutter,
    pub scoped: bool,
    pub message_history: Vec<String>,
    pub compare_stash: Option<String>,
    pub pending_action: Option<Command>,
    pub(super) pending_stash: Option<(Vec<Entry>, String)>,
    pub pending_command: Option<PendingCommand>,
    pub pending_page: Option<Page>,
    pub rename_selection: Vec<Entry>,
    pub commit_intent: Option<CommitIntent>,
    validation: Task<()>,
    pub deferred: Option<(Operation, Reply)>,
    pub display_name: String,
    pub branch_checkout: bool,
    pub log_exhausted: bool,
    pub search_all: bool,
    merge_selection: Option<BTreeSet<PathBuf>>,
    pub draft_counter: Arc<std::sync::Mutex<u64>>,
    pub draft_id: u64,
    pub error: bool,
    pub last_message: String,
    hide_message: Task<()>,
    pub drafts_path: PathBuf,
    pub last_version: u64,
    last_changes: u64,
    pub(super) reload_page: Option<Page>,
    pub schedule: Task<()>,
    periodic: Task<()>,
    tick: Task<()>,
    pending_refresh: bool,
    pending_manual_refresh: bool,
    background_refresh: bool,
    last_refresh_error: Option<String>,
    pending_remote: bool,
    _subscriptions: Vec<Subscription>,
}

pub(super) struct UndoChange {
    pub path: PathBuf,
    pub expected: Vec<u8>,
    pub restore: Vec<u8>,
}

pub(super) struct CommitIntent {
    pub message: String,
    pub paths: BTreeSet<PathBuf>,
    pub from_checks: bool,
}

pub(super) struct PendingCommand {
    pub commit_message: Option<String>,
    pub command: Command,
    pub row: Option<Row>,
    pub checked: BTreeSet<PathBuf>,
    pub locks: BTreeMap<PathBuf, String>,
    pub stash: BTreeSet<PathBuf>,
    pub page: Page,
}

impl Browser {
    pub fn new(
        root: Root,
        scope: &str,
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let repository = Repository::shared(&root.path, cx);
        let settings = root
            .folders
            .first()
            .map(|folder| folder.settings.clone())
            .unwrap_or_else(|| SvnSettings::get_global(cx).clone());
        let draft_key = svn::data_key(&root.path, &[PathBuf::from(scope)]);
        #[cfg(not(test))]
        let drafts_path = paths::data_dir().join("svn").join("drafts").join(draft_key);
        #[cfg(test)]
        let drafts_path = root.path.join(".test-drafts").join(draft_key);
        let filters = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter paths…", window, cx);
            editor
        });
        let commit = cx.new(|cx| {
            let mut editor = Editor::auto_height(2, 4, window, cx);
            editor.set_placeholder_text("Commit message", window, cx);
            editor.set_use_autoclose(false);
            if !settings.template.is_empty() {
                editor.set_text(settings.template.clone(), window, cx);
            }
            editor
        });
        let id = cx.entity_id();
        let subscriptions = vec![
            cx.observe_in(&repository, window, |this, repository, window, cx| {
                let repo = repository.read(cx);
                let changes = repo.changes;
                if this.generation != repo.generation {
                    this.generation = repo.generation;
                    this.credentials = None;
                    this.previous = LastOptions::default();
                    this.pending_action = None;
                    this.pending_stash = None;
                    this.pending_command = None;
                    this.merge_selection = None;
                    this.reload_page = None;
                    this.pending_page = None;
                    this.pending_lock = None;
                    this.deferred = None;
                    this.rename_selection.clear();
                    this.commit_intent = None;
                    this.checked.clear();
                    this.lock_selection.clear();
                    this.lock_files = None;
                    this.page_states.clear();
                    this.search_all = false;
                    this.stash_checked.clear();
                    this.log.clear();
                    this.log_path = None;
                    this.log_revisions = None;
                    this.stashes.clear();
                    this.undo.clear();
                    this.comparisons.clear();
                    this.preview.cancel();
                    this.refresh_view = None;
                    this.selected = None;
                    this.tree = Tree::default();
                    this.page = Page::Changes;
                    this.filters
                        .update(cx, |editor, cx| editor.clear(window, cx));
                    this.message_history.clear();
                    this.commit
                        .update(cx, |editor, cx| editor.clear(window, cx));
                    this.message(
                        true,
                        "Working copy changed. Review this repository before continuing.".into(),
                        cx,
                    );
                }
                if this.last_changes != changes {
                    this.last_changes = changes;
                    this.preview.cancel();
                    this.deferred = None;
                    this.refresh_view = None;
                    this.stashes.clear();
                    this.log.clear();
                    this.log_exhausted = false;
                    this.log_revisions = None;
                    this.lock_files = None;
                    this.search_all = false;
                    this.reload_page =
                        matches!(this.page, Page::Stashes | Page::Log).then_some(this.page);
                }
                if !this.active || (this.one_shot && this.pending_command.is_none()) {
                    return;
                }
                this.sync_snapshot(window, cx);
                if repository.read(cx).job.is_none()
                    && let Some(pending) = this.pending_command.take()
                {
                    if pending.command != Command::Update
                        && pending.row.is_none()
                        && (pending.checked != this.checked
                            || pending.locks != this.lock_selection
                            || pending.stash != this.stash_checked
                            || pending.page != this.page)
                    {
                        this.message(
                            true,
                            "Selection changed during refresh. Review it and retry.".into(),
                            cx,
                        );
                    } else if repository.read(cx).refresh_succeeded {
                        if let Err(error) = this.dispatch(
                            pending.command,
                            pending.row,
                            pending.commit_message,
                            window,
                            cx,
                        ) {
                            this.message(true, format!("{error:#}"), cx);
                        }
                    } else {
                        this.message(
                            true,
                            "Refresh failed. Review this working copy before retrying.".into(),
                            cx,
                        );
                    }
                }
                if this.pending_lock.is_some() && repository.read(cx).job.is_none() {
                    cx.defer_in(window, |this, window, cx| this.check_edit_lock(window, cx));
                }
                if this.pending_page.is_some() && repository.read(cx).job.is_none() {
                    cx.defer_in(window, |this, window, cx| {
                        if this.active
                            && this.repository.read(cx).job.is_none()
                            && let Some(page) = this.pending_page.take()
                        {
                            this.change_page(page, window, cx);
                        }
                    });
                }
                if this.preview.pending.is_some() && repository.read(cx).job.is_none() {
                    cx.defer_in(window, |this, window, cx| this.try_preview(window, cx));
                }
                if (this.pending_refresh || repository.read(cx).invalidated)
                    && this.monitoring()
                    && repository.read(cx).job.is_none()
                {
                    this.pending_refresh = false;
                    this.debounce(window, cx);
                }
                cx.notify();
            }),
            cx.subscribe(&filters, |this, _, event, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    this.search_all = false;
                    this.rebuild(cx);
                }
            }),
            cx.subscribe(&commit, |this, _, event, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    this.persist_draft(cx);
                }
            }),
            cx.subscribe_in(&project, window, |this, _, event, window, cx| {
                if this.monitoring()
                    && this.settings.auto_refresh
                    && let project::Event::WorktreeUpdatedEntries(id, entries) = event
                    && this.root.folders.iter().any(|folder| {
                        folder.id == *id
                            && entries.iter().any(|(path, _, _)| {
                                let path = folder.directory.join(path.as_std_path());
                                this.root.map(&path).is_some_and(|path| {
                                    !path.starts_with(this.root.path.join(".svn"))
                                })
                            })
                    })
                {
                    this.debounce(window, cx);
                }
            }),
            cx.on_release(move |this, cx| {
                this.gutter.clear(cx);
                this.repository.update(cx, |repo, _| repo.suspend(id));
            }),
        ];
        let read_path = drafts_path.clone();
        let original = commit.read(cx).text(cx);
        cx.spawn_in(window, async move |this, cx| {
            let draft = cx
                .background_spawn(async move {
                    match std::fs::read(&read_path) {
                        Ok(bytes) => Ok(Some(serde_json::from_slice::<PanelState>(&bytes)?)),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                        Err(error) => Err(anyhow::Error::from(error)),
                    }
                })
                .await;
            this.update_in(cx, |this, window, cx| match draft {
                Ok(Some(state)) if this.draft_id == 0 && this.generation == 0 => {
                    this.message_history = state.history;
                    this.previous = state.previous;
                    this.comparison = state.comparison;
                    if let Some(split) = state.log_split {
                        this.log_split = split.clamp(0.15, 0.85);
                    }
                    if let Some(split) = state.stash_split {
                        this.stash_split = split.clamp(0.15, 0.85);
                    }
                    this.display_name = state.name;
                    this.tree.flat = state.flat;
                    this.scoped = state.scoped;
                    if let Some(value) = state.show_locks {
                        this.settings.show_locks = value;
                    }
                    if let Some(value) = state.unversioned
                        && this.settings.unversioned != value
                    {
                        this.settings.unversioned = value;
                        if this.monitoring() {
                            this.debounce(window, cx);
                        }
                    }
                    this.rebuild(cx);
                    cx.notify();
                    if this.commit.read(cx).text(cx) == original {
                        this.commit
                            .update(cx, |editor, cx| editor.set_text(state.message, window, cx));
                    }
                }
                Err(error) => this.message(true, format!("Cannot load draft. {error:#}"), cx),
                _ => {}
            })
            .ok();
        })
        .detach();
        let generation = repository.read(cx).generation;
        let last_changes = repository.read(cx).changes;
        Self {
            root,
            settings,
            workspace,
            project,
            repository,
            generation,
            page: Page::Changes,
            page_states: BTreeMap::new(),
            selected: None,
            checked: BTreeSet::new(),
            lock_selection: BTreeMap::new(),
            lock_files: None,
            lock_review: None,
            stash_checked: BTreeSet::new(),
            tree: Tree::default(),
            scroll: UniformListScrollHandle::new(),
            filters,
            commit,
            log: Vec::new(),
            log_revisions: None,
            log_split: 0.5,
            stash_split: 0.5,
            save_log_split: Task::ready(()),
            log_path: None,
            stashes: Vec::new(),
            messages: Vec::new(),
            credentials: None,
            undo: Vec::new(),
            comparisons: Vec::new(),
            preview: diff::Navigation::default(),
            refresh_view: None,
            comparison: diff::ViewOptions::default(),
            previous: LastOptions::default(),
            active: false,
            one_shot: false,
            panel_open: false,
            active_path: None,
            lock_subscription: None,
            lock_prompted: false,
            pending_lock: None,
            gutter: gutter::Gutter::default(),
            scoped: false,
            message_history: Vec::new(),
            compare_stash: None,
            pending_action: None,
            pending_stash: None,
            pending_command: None,
            pending_page: None,
            rename_selection: vec![],
            commit_intent: None,
            validation: Task::ready(()),
            deferred: None,
            display_name: String::new(),
            branch_checkout: false,
            log_exhausted: false,
            search_all: false,
            merge_selection: None,
            draft_counter: Arc::new(std::sync::Mutex::new(0)),
            draft_id: 0,
            error: false,
            last_message: String::new(),
            hide_message: Task::ready(()),
            drafts_path,
            last_version: 0,
            last_changes,
            reload_page: None,
            schedule: Task::ready(()),
            periodic: Task::ready(()),
            tick: Task::ready(()),
            pending_refresh: false,
            pending_manual_refresh: false,
            background_refresh: false,
            last_refresh_error: None,
            pending_remote: false,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn resize_log(&mut self, split: f32, cx: &mut Context<Self>) {
        let split = split.clamp(0.15, 0.85);
        let current = if self.page == Page::Stashes {
            &mut self.stash_split
        } else {
            &mut self.log_split
        };
        if *current == split {
            return;
        }
        *current = split;
        cx.notify();
        self.save_log_split = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            if let Some(browser) = this.upgrade() {
                browser.update(cx, |browser, cx| browser.persist_draft(cx));
            }
        });
    }

    pub fn persist_draft(&mut self, cx: &mut Context<Self>) {
        let file = self.drafts_path.clone();
        let message = self.commit.read(cx).text(cx);
        let history = self.message_history.clone();
        self.draft_id += 1;
        let id = self.draft_id;
        let guard = self.draft_counter.clone();
        let name = self.display_name.clone();
        let settings = self.root.folders.first().map(|folder| &folder.settings);
        let state = PanelState {
            previous: self.previous.clone(),
            comparison: self.comparison,
            log_split: Some(self.log_split),
            stash_split: Some(self.stash_split),
            message,
            history,
            name,
            flat: self.tree.flat,
            scoped: self.scoped,
            show_locks: settings
                .filter(|default| self.settings.show_locks != default.show_locks)
                .map(|_| self.settings.show_locks),
            unversioned: settings
                .filter(|default| self.settings.unversioned != default.unversioned)
                .map(|_| self.settings.unversioned),
        };
        cx.background_spawn(async move {
            use std::io::Write;
            let mut current = guard
                .lock()
                .map_err(|_| anyhow::anyhow!("Draft lock failed"))?;
            if id < *current {
                return Ok(());
            }
            let parent = file.parent().context("No draft directory")?;
            std::fs::create_dir_all(parent)?;
            let mut pending = tempfile::NamedTempFile::new_in(parent)?;
            pending.write_all(&serde_json::to_vec(&state)?)?;
            pending.persist(file)?;
            *current = id;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub(super) fn previous_options(&self, cx: &App) -> LastOptions {
        let repository = &self.repository.read(cx).snapshot.info.repository_uuid;
        if !repository.is_empty() && &self.previous.repository == repository {
            self.previous.clone()
        } else {
            LastOptions {
                repository: repository.clone(),
                ..Default::default()
            }
        }
    }

    pub(super) fn remember_option(
        &mut self,
        update: impl FnOnce(&mut LastOptions),
        cx: &mut Context<Self>,
    ) {
        self.previous = self.previous_options(cx);
        update(&mut self.previous);
        self.persist_draft(cx);
    }

    pub fn name(&self) -> String {
        if !self.display_name.is_empty() {
            return self.display_name.clone();
        }
        self.root
            .path
            .file_name()
            .unwrap_or(self.root.path.as_os_str())
            .to_string_lossy()
            .into_owned()
    }

    pub(super) fn undo_for(&self, path: Option<&Path>) -> Option<&Arc<UndoChange>> {
        self.undo
            .iter()
            .rev()
            .find(|change| path.is_none_or(|path| change.path == path))
    }

    pub(super) fn undo_change(
        &mut self,
        change: &std::sync::Weak<UndoChange>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(change) = change.upgrade().filter(|change| {
            self.active
                && self
                    .undo_for(Some(&change.path))
                    .is_some_and(|latest| Arc::ptr_eq(change, latest))
        }) else {
            self.message(true, "This undo is no longer available.".into(), cx);
            return;
        };
        let row = Row::path(change.path.clone(), None, false, 0, false);
        self.command(Command::Undo, Some(row), window, cx);
    }

    fn show_undo(&self, change: &Arc<UndoChange>, cx: &mut Context<Self>) {
        let name = change
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let text = format!("SVN · Reverted a change in {name}");
        let workspace = self.workspace.clone();
        let browser = cx.weak_entity();
        let change = Arc::downgrade(change);
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    let id = workspace::notifications::NotificationId::unique::<UndoChange>();
                    let toast = workspace::Toast::new(id, text).autohide().on_click(
                        "Undo",
                        move |window, cx| {
                            browser
                                .update(cx, |browser, cx| browser.undo_change(&change, window, cx))
                                .log_err();
                        },
                    );
                    workspace.show_toast(toast, cx);
                });
            }
        });
    }

    pub fn message(&mut self, error: bool, message: String, cx: &mut Context<Self>) {
        if self.background_refresh && error {
            if self.last_refresh_error.as_ref() == Some(&message) {
                return;
            }
            self.last_refresh_error = Some(message.clone());
        }
        if self.active && error && self.last_message != message {
            let first_line = message.lines().next().unwrap_or_default();
            let text = format!(
                "SVN · {} · {}",
                self.name(),
                first_line.chars().take(200).collect::<String>()
            );
            let workspace = self.workspace.clone();
            cx.defer(move |cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        struct OperationError;
                        let id =
                            workspace::notifications::NotificationId::unique::<OperationError>();
                        workspace.show_toast(workspace::Toast::new(id, text).autohide(), cx);
                    });
                }
            });
        }
        self.error = error;
        self.last_message = message.clone();
        self.messages.push((error, message));
        if self.messages.len() > 100 {
            self.messages.remove(0);
        }
        self.hide_message = if error {
            Task::ready(())
        } else {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(8)).await;
                this.update(cx, |this, cx| {
                    this.last_message.clear();
                    cx.notify();
                })
                .ok();
            })
        };
        cx.notify();
    }

    pub fn update_root(&mut self, root: Root, window: &mut Window, cx: &mut Context<Self>) {
        let old_settings = self.settings.clone();
        if let Some(folder) = root.folders.first() {
            self.settings = folder.settings.clone();
            if let Some(previous) = self.root.folders.first() {
                if previous.settings.unversioned == folder.settings.unversioned {
                    self.settings.unversioned = old_settings.unversioned;
                }
                if previous.settings.show_locks == folder.settings.show_locks {
                    self.settings.show_locks = old_settings.show_locks;
                }
            }
        }
        if !self.settings.gutter {
            self.gutter.clear(cx);
        }
        if self.monitoring() {
            let id = cx.entity_id();
            self.repository.update(cx, |repo, _| {
                repo.active.insert(id, self.settings.unversioned);
            });
        }
        self.root = root;
        self.rebuild(cx);
        if self.monitoring() {
            self.start_periodic(window, cx);
            if old_settings.unversioned != self.settings.unversioned {
                self.debounce(window, cx);
            }
        }
    }

    fn sync_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo = self.repository.read(cx);
        if self.last_version == repo.version {
            return;
        }
        self.last_version = repo.version;
        if let Some(files) = &mut self.lock_files {
            for entry in files {
                if let Some(lock) = repo.locks.get(&entry.path) {
                    entry.clone_from(lock);
                } else {
                    entry.local_lock = None;
                    entry.remote_lock = None;
                    entry.invalid_local_lock = false;
                    entry.remote_checked = repo.verified_unlocked(&entry.path);
                }
            }
        }
        self.lock_selection.retain(|path, token| {
            repo.locks.get(path).is_some_and(|entry| {
                entry.remote_checked
                    && entry
                        .remote_lock
                        .as_ref()
                        .is_some_and(|lock| lock.token == *token)
            })
        });
        self.checked.retain(|path| {
            repo.snapshot
                .entries
                .binary_search_by(|entry| entry.path.cmp(path))
                .ok()
                .and_then(|index| repo.snapshot.entries.get(index))
                .is_some_and(|entry| {
                    entry.changed()
                        && !entry.identical_recreation()
                        && !entry.switched
                        && !entry.external
                })
        });
        if let Some(paths) = self.merge_selection.take() {
            self.checked = repo
                .snapshot
                .entries
                .iter()
                .filter(|entry| entry.changed() && entry.versioned && paths.contains(&entry.path))
                .map(|entry| entry.path.clone())
                .collect();
        }
        if self.reload_page != Some(self.page) || !matches!(self.page, Page::Stashes | Page::Log) {
            self.rebuild_from(0, true, cx);
        }
        self.schedule_gutter(true, window, cx);
    }

    pub(crate) fn monitoring(&self) -> bool {
        self.active && !self.one_shot
    }

    pub fn prepare_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.monitoring() {
            return;
        }
        // A Project Panel command can show a dialog while the foreground file
        // is outside SVN. Let it finish without subscribing the worker to updates.
        self.active = true;
        self.one_shot = true;
        self.sync_snapshot(window, cx);
        if self.repository.read(cx).job.is_none() {
            self.scheduled_refresh(false, window, cx);
        }
    }

    pub fn set_panel_open(
        &mut self,
        open: bool,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.panel_open != open;
        self.panel_open = open;
        if changed && active && self.monitoring() {
            self.start_periodic(window, cx);
        }
        self.set_active(active, window, cx);
    }

    pub fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.active == active && !self.one_shot {
            return;
        }
        self.one_shot = false;
        self.active = active;
        let id = cx.entity_id();
        if !active {
            self.preview.cancel();
            self.gutter.pause();
            self.search_all = false;
            self.pending_lock = None;
            self.pending_command = None;
            self.pending_page = None;
            self.periodic = Task::ready(());
            self.schedule = Task::ready(());
            self.validation = Task::ready(());
            self.tick = Task::ready(());
            self.repository.update(cx, |repo, _| repo.suspend(id));
            return;
        }
        self.repository.update(cx, |repo, _| {
            repo.active.insert(id, self.settings.unversioned);
        });
        if self.repository.read(cx).job.is_some() {
            self.start_progress(cx);
        }
        if self.last_version == self.repository.read(cx).version {
            self.schedule_gutter(true, window, cx);
            self.rebuild(cx);
        } else {
            self.sync_snapshot(window, cx);
        }
        if self.deferred.is_some() {
            let browser = cx.weak_entity();
            let generation = self.generation;
            window.defer(cx, move |window, cx| {
                if let Some(browser) = browser.upgrade() {
                    browser.update(cx, |this, cx| {
                        if this.active
                            && this.repository.read(cx).generation == generation
                            && let Some((operation, reply)) = this.deferred.take()
                        {
                            this.finish(operation, Ok(reply), window, cx);
                            this.refresh_on_activation(window, cx);
                        }
                    });
                }
            });
        } else {
            self.refresh_on_activation(window, cx);
        }
        self.start_periodic(window, cx);
    }

    fn refresh_on_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.auto_refresh
            || self.repository.read(cx).version == 0
            || self.repository.read(cx).invalidated
            || self.pending_refresh
        {
            self.pending_refresh = false;
            let remote = std::mem::take(&mut self.pending_remote);
            self.scheduled_refresh(remote, window, cx);
        } else {
            self.reload_visible_page(window, cx);
        }
    }

    fn reload_visible_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active
            && !self.pending_remote
            && self.repository.read(cx).job.is_none()
            && let Some(page) = self.reload_page.take()
        {
            match page {
                Page::Log if self.page == Page::Log => {
                    self.load_log(self.log_path.clone(), Revision::Head, window, cx)
                }
                Page::Stashes if self.page == Page::Stashes => self.load_stashes(window, cx),
                Page::Locks
                    if self.lock_files.is_some() && !self.repository.read(cx).remote_failure =>
                {
                    self.load_lock_files(window, cx)
                }
                _ => {}
            }
        }
    }

    pub(super) fn check_incoming(&self) -> bool {
        self.settings.auto_check_incoming.unwrap_or(self.panel_open)
    }

    fn last_periodic_check(&self, cx: &App) -> Option<u64> {
        let repo = self.repository.read(cx);
        if self.check_incoming() {
            repo.snapshot.checked_millis
        } else {
            repo.last_remote
        }
    }

    fn start_periodic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.periodic = Task::ready(());
        if self.settings.auto_check_locks || self.check_incoming() {
            let interval = Duration::from_secs(self.settings.interval.into());
            // Give the first local status a head start, including when offline.
            let mut delay = if self.panel_open && self.last_periodic_check(cx).is_some() {
                Duration::ZERO
            } else {
                Duration::from_secs(1)
            };
            self.periodic = cx.spawn_in(window, async move |this, cx| {
                loop {
                    if !delay.is_zero() {
                        cx.background_executor().timer(delay).await;
                    }
                    let Ok(Some(next)) = this.update_in(cx, |this, window, cx| {
                        if !this.monitoring()
                            || !(this.settings.auto_check_locks || this.check_incoming())
                        {
                            return None;
                        }
                        if let Some(last) = this.last_periodic_check(cx) {
                            let elapsed =
                                Duration::from_millis(svn::now_millis().saturating_sub(last));
                            if elapsed < interval {
                                return Some(interval - elapsed);
                            }
                        }
                        this.scheduled_refresh(true, window, cx);
                        Some(interval)
                    }) else {
                        return;
                    };
                    delay = next;
                }
            });
        }
    }

    pub fn debounce(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.schedule = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.active {
                    let remote = std::mem::take(&mut this.pending_remote);
                    this.scheduled_refresh(remote, window, cx);
                }
            })
            .ok();
        });
    }

    fn scheduled_refresh(&mut self, remote: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_command.is_some() || self.repository.read(cx).job.is_some() {
            self.pending_refresh = true;
            self.pending_remote |= remote;
            return;
        }
        self.background_refresh = !std::mem::take(&mut self.pending_manual_refresh);
        self.refresh(remote, window, cx);
        self.background_refresh = false;
    }

    pub fn refresh(&mut self, remote: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.repository.read(cx).job.is_some() {
            self.pending_manual_refresh |= !self.background_refresh;
            self.pending_refresh = true;
            self.pending_remote |= remote;
            return;
        }
        let id = cx.entity_id();
        let children = self.repository.update(cx, |repo, _| {
            if self.monitoring() {
                repo.active.insert(id, self.settings.unversioned);
            }
            self.settings.unversioned || repo.active.values().any(|value| *value)
        });
        self.run(
            Operation::Status(StatusOptions {
                remote,
                include_unversioned_children: children,
                ..Default::default()
            }),
            Vec::new(),
            window,
            cx,
        );
    }

    pub fn dirty_buffers(&self, cx: &App) -> Vec<(Entity<Project>, Entity<Buffer>, PathBuf)> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };
        Self::workspace_dirty_buffers(&workspace, cx)
    }

    pub(crate) fn workspace_dirty_buffers(
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> Vec<(Entity<Project>, Entity<Buffer>, PathBuf)> {
        let mut projects = vec![workspace.read(cx).project().clone()];
        for item in workspace
            .read(cx)
            .app_state()
            .workspace_store
            .read(cx)
            .workspaces()
            .filter_map(WeakEntity::upgrade)
        {
            let other = item.read(cx).project().clone();
            if other.read(cx).is_local() && !projects.contains(&other) {
                projects.push(other);
            }
        }
        for handle in cx
            .windows()
            .into_iter()
            .filter_map(|handle| handle.downcast::<MultiWorkspace>())
        {
            if let Ok(multi) = handle.read(cx) {
                for workspace in multi.workspaces() {
                    let other = workspace.read(cx).project().clone();
                    if other.read(cx).is_local() && !projects.contains(&other) {
                        projects.push(other);
                    }
                }
            }
        }
        let mut dirty = Vec::new();
        for project in projects {
            let store = project.read(cx).worktree_store();
            for buffer in project.read(cx).buffer_store().read(cx).buffers() {
                let content = buffer.read(cx);
                if content.is_dirty()
                    && let Some(path) = content.project_path(cx)
                    && let Some(absolute) = store.read(cx).absolutize(&path, cx)
                {
                    dirty.push((project.clone(), buffer, absolute));
                }
            }
        }
        dirty
    }

    fn review_buffers(
        &mut self,
        buffers: Vec<(Entity<Project>, Entity<Buffer>, PathBuf, PathBuf)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut paths = BTreeSet::new();
        let duplicate = buffers
            .iter()
            .any(|(_, _, _, actual)| !paths.insert(svn::path_key(actual)));
        let text = buffers
            .iter()
            .map(|(_, _, path, _)| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        if duplicate
            || buffers
                .iter()
                .any(|(_, buffer, _, _)| buffer.read(cx).has_conflict())
        {
            self.message(
                true,
                "Resolve unsaved or conflicting versions in other editors before continuing."
                    .into(),
                cx,
            );
            self.ask(
                dialog::Form::new("Review Conflicting Buffers", "Close").detail(text),
                window,
                cx,
                |_, _, _, _| Ok(()),
            );
            return;
        }
        let form = dialog::Form::new("Save Unsaved Files Before Continuing?", "Save & Review")
            .detail(format!(
                "Save these {} files, then review your changes before retrying.\n{text}",
                buffers.len()
            ));
        let reviewed = self.dirty_buffers(cx);
        self.ask(form, window, cx, move |this, _, window, cx| {
            let dirty = this.dirty_buffers(cx);
            ensure!(
                this.active
                    && this.authorized(cx)
                    && dirty == reviewed
                    && this.repository.read(cx).job.is_none(),
                "Open buffers, trust or SVN activity changed. Review the files again before saving."
            );
            for (project, buffer, path, _) in &buffers {
                ensure!(
                    !buffer.read(cx).has_conflict()
                        && dirty
                            .iter()
                            .any(|(current, item, actual)| current == project
                                && item == buffer
                                && actual == path),
                    "File changed or closed. Review {} before saving.",
                    path.display()
                );
            }
            let root = this.root.path.clone();
            let id = this.workspace.entity_id();
            let registry = cx.global_mut::<Registry>();
            registry.reserve(&root, true)?;
            registry.begin_write(id);
            let repository = this.repository.clone();
            let tasks = buffers
                .into_iter()
                .map(|(project, buffer, _, _)| {
                    project.update(cx, |project, cx| project.save_buffer(buffer, cx))
                })
                .collect::<Vec<_>>();
            cx.spawn_in(window, async move |this, cx| {
                let result = futures::future::join_all(tasks)
                    .await
                    .into_iter()
                    .collect::<Result<Vec<_>>>();
                cx.update(|_, cx| {
                    let registry = cx.global_mut::<Registry>();
                    registry.release(&root);
                    registry.end_write(id);
                    repository.update(cx, |repository, cx| {
                        repository.invalidate();
                        cx.notify();
                    });
                })
                .log_err();
                this.update_in(cx, |this, window, cx| {
                    match result {
                        Ok(_) => this.message(
                            false,
                            "Saved. Review changes before retrying the operation.".into(),
                            cx,
                        ),
                        Err(error) => this.message(true, format!("Save failed. {error:#}"), cx),
                    }
                    if this.active {
                        this.scheduled_refresh(false, window, cx);
                    }
                })
                .log_err();
            })
            .detach();
            Ok(())
        });
    }

    pub fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_all = false;
        if let Some(job) = self.repository.read(cx).job.as_ref().cloned() {
            if job.cancelled() {
                dialog::confirm_stop(job, &self.root.path.display().to_string(), window, cx);
                return;
            }
            match job.cancel() {
                Ok(()) => self.message(false, "Cancellation requested".into(), cx),
                Err(error) => self.message(true, format!("Cannot cancel. {error:#}"), cx),
            }
        }
    }

    pub fn run(
        &mut self,
        operation: Operation,
        selection: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.repository.read(cx).job.is_some() {
            self.message(
                true,
                "Another SVN operation is running in this working copy.".into(),
                cx,
            );
            return;
        }
        if operation.modifies_files() || matches!(operation, Operation::PreviewUpdate { .. }) {
            let buffers = self.dirty_buffers(cx);
            if !buffers.is_empty() {
                let root = self.root.clone();
                let identity = self.repository.read(cx).identity();
                let paths = buffers
                    .iter()
                    .map(|(_, _, path)| path.clone())
                    .collect::<Vec<_>>();
                let resolve = cx.background_spawn(async move {
                    paths
                        .into_iter()
                        .map(|path| {
                            resolve_path(&path)
                                .ok()
                                .and_then(|actual| root.map(&actual))
                                .or_else(|| root.map(&path))
                        })
                        .collect::<Vec<_>>()
                });
                self.validation = cx.spawn_in(window, async move |this, cx| {
                    let actual = resolve.await;
                    this.update_in(cx, |this, window, cx| {
                        if !this.active
                            || this.repository.read(cx).job.is_some()
                            || identity != this.repository.read(cx).identity()
                            || this.dirty_buffers(cx) != buffers
                        {
                            this.message(
                                true,
                                "Open buffers or SVN status changed. Retry after reviewing them."
                                    .into(),
                                cx,
                            );
                            return;
                        }
                        let affected = buffers
                            .into_iter()
                            .zip(actual)
                            .filter_map(|((project, buffer, path), absolute)| {
                                let absolute = absolute?;
                                this.affects_buffer(&operation, &selection, &absolute)
                                    .then_some((project, buffer, path, absolute))
                            })
                            .collect::<Vec<_>>();
                        if affected.is_empty() {
                            this.start(operation, selection, window, cx);
                        } else {
                            this.review_buffers(affected, window, cx);
                        }
                    })
                    .log_err();
                });
                return;
            }
        }
        self.start(operation, selection, window, cx);
    }

    fn affects_buffer(&self, operation: &Operation, selection: &[Entry], path: &Path) -> bool {
        let key = svn::path_key(path);
        let under = |parent: &Path| Path::new(&key).starts_with(svn::path_key(parent));
        match operation {
            Operation::RevertHunk { path, .. } | Operation::UndoHunk { path, .. } => {
                key == svn::path_key(path)
            }
            Operation::Restore(plan) => under(&plan.path),
            Operation::Update { .. }
            | Operation::PreviewUpdate { .. }
            | Operation::Merge(_)
            | Operation::Commit(svn::CommitOptions {
                update_after: true, ..
            }) => true,
            Operation::Stash(svn::StashAction::Apply { id, paths, .. }) => self
                .stashes
                .iter()
                .find(|stash| &stash.id == id)
                .is_none_or(|stash| {
                    stash.items.iter().any(|item| {
                        (paths.is_empty() || paths.contains(&item.path))
                            && under(&self.root.path.join(&item.path))
                    })
                }),
            _ => selection.iter().any(|entry| {
                under(&entry.path)
                    || matches!(operation, Operation::Rename { name }
                    if under(&entry.path.with_file_name(name)))
            }),
        }
    }

    fn authorized(&self, cx: &mut App) -> bool {
        let available = folders(&self.project, cx);
        self.root.folders.iter().all(|folder| {
            available
                .iter()
                .any(|current| current.id == folder.id && current.directory == folder.directory)
        }) && self.root.trusted(&self.project, cx)
    }

    fn start(
        &mut self,
        operation: Operation,
        selection: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.authorized(cx) {
            self.message(
                true,
                "This working copy is no longer enabled or trusted.".into(),
                cx,
            );
            return;
        }
        let root = self.root.path.clone();
        let writing = operation.mutates();
        let interactive = matches!(
            operation,
            Operation::Update {
                include_externals: true,
                ..
            }
        );
        let recursive = interactive
            || matches!(
                operation,
                Operation::Cleanup(svn::Cleanup {
                    include_externals: true,
                    ..
                })
            );
        if let Err(error) = cx.global_mut::<Registry>().reserve(&root, recursive) {
            self.message(true, format!("{error:#}"), cx);
            return;
        }
        let (job, progress) = if interactive {
            let job = Arc::new(Job::interactive_transfer());
            let modal = self.workspace.update(cx, |workspace, cx| {
                dialog::TransferProgress::show(
                    workspace,
                    job.clone(),
                    dialog::Transfer::Update,
                    root.display().to_string(),
                    window,
                    cx,
                )
            });
            let Ok(Some(progress)) = modal else {
                cx.global_mut::<Registry>().release(&root);
                self.message(
                    true,
                    "Cannot start this update. Wait for other transfers in this workspace to finish, then retry.".into(),
                    cx,
                );
                return;
            };
            (job, Some(progress))
        } else {
            (Arc::new(Job::default()), None)
        };
        let backend = self.repository.update(cx, |repo, cx| -> Result<_> {
            if repo.backend.is_none() {
                repo.backend = Some(Arc::new(Backend::new(root.clone())?));
            }
            let backend = repo.backend.clone().context("SVN backend unavailable")?;
            repo.job = Some(job.clone());
            repo.background_refresh = self.background_refresh;
            repo.refreshing = matches!(
                operation,
                Operation::Status(StatusOptions {
                    directory: None,
                    ..
                })
            );
            if repo.refreshing {
                repo.invalidated = false;
                repo.refresh_succeeded = false;
            }
            repo.writing = writing;
            repo.activity = activity(&operation).into();
            cx.notify();
            Ok(backend)
        });
        let backend = match backend {
            Ok(backend) => backend,
            Err(error) => {
                if let Some(progress) = progress {
                    progress.finish(cx);
                }
                cx.global_mut::<Registry>().release(&root);
                self.message(true, format!("{error:#}"), cx);
                return;
            }
        };
        let mut request = Request::new(&root, &paths::data_dir().join("svn"), operation.clone());
        if !matches!(
            operation,
            Operation::Status(StatusOptions {
                remote: false,
                directory: None,
                ..
            })
        ) {
            request.identity = self.repository.read(cx).identity();
        }
        if !interactive
            && operation.uses_network()
            && let Some((identity, credentials)) = &self.credentials
            && request.identity.as_ref() == Some(identity)
        {
            request.credentials = Some(credentials.clone());
        }
        let committing = matches!(operation, Operation::Commit(_)).then(|| {
            selection
                .iter()
                .map(|entry| entry.path.clone())
                .collect::<BTreeSet<_>>()
        });
        request.selection = selection;
        let repository = self.repository.clone();
        let workspace_id = self.workspace.entity_id();
        if writing {
            cx.global_mut::<Registry>().begin_write(workspace_id);
        }
        let background = execute(backend, request, job, cx);
        let background_refresh = self.background_refresh;
        if !background_refresh {
            self.start_progress(cx);
        }
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let mut result = background.await;
            cx.update(|cx| {
                if let Some(progress) = progress {
                    progress.finish(cx);
                }
                let registry = cx.global_mut::<Registry>();
                registry.release(&root);
                if writing {
                    registry.end_write(workspace_id);
                }
            });
            repository.update(cx, |repo, cx| {
                if let Operation::Status(StatusOptions {
                    directory: None,
                    remote,
                    ..
                }) = &operation
                {
                    repo.refreshing = false;
                    if let Ok(Reply::Status(snapshot)) = &mut result {
                        repo.refresh_succeeded = true;
                        repo.status(std::mem::take(snapshot));
                    } else if *remote {
                        repo.remote_failure = true;
                        repo.unverify_locks();
                    }
                } else if matches!(operation, Operation::LockTargets { .. }) && result.is_err() {
                    repo.remote_failure = true;
                    repo.unverify_locks();
                } else if let Operation::Inspect { path, remote: true } = &operation
                    && result.is_err()
                {
                    repo.unverify_lock(path);
                }
                if matches!(operation, Operation::Lock { .. } | Operation::Unlock(_)) {
                    repo.invalidated = true;
                    repo.unverify_locks();
                } else if writing {
                    repo.invalidate();
                }
                if repo.background_refresh && !matches!(operation, Operation::Status(_)) {
                    repo.refresh_succeeded = result.is_ok();
                }
                repo.background_refresh = false;
                repo.job = None;
                repo.writing = false;
                repo.activity.clear();
                if repo.active.is_empty()
                    && let Some(backend) = &repo.backend
                {
                    backend.suspend();
                }
                cx.notify();
            });
            if this.upgrade().is_some() {
                handle
                    .update(cx, |_, window, cx| {
                        this.update(cx, |this, cx| {
                            if let Some(paths) = committing
                                && matches!(&result, Ok(Reply::Completed(_)))
                            {
                                this.close_committed_diffs(paths, window, cx);
                            }
                            this.background_refresh = background_refresh;
                            this.finish(operation, result, window, cx);
                            this.background_refresh = false;
                        })
                        .log_err();
                    })
                    .log_err();
            } else if let Err(error) = result {
                log::error!("SVN operation ended after closing a view: {error:#}");
            }
        })
        .detach();
        cx.notify();
    }

    fn start_progress(&mut self, cx: &mut Context<Self>) {
        self.tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(180))
                    .await;
                let running = this.update(cx, |this, cx| {
                    let running = this.active && this.repository.read(cx).job.is_some();
                    if running {
                        cx.notify();
                    }
                    running
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        });
    }

    fn finish(
        &mut self,
        operation: Operation,
        result: Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = match (&operation, result) {
            (Operation::Diff { limit, .. }, Ok(Reply::Diff(diff))) if self.active => {
                diff::include_unsaved(self, diff, *limit, cx)
            }
            (_, result) => result,
        };
        if matches!(operation, Operation::Diff { .. })
            && let Some((token, _)) = &self.preview.running
        {
            if !self.preview_is_current(*token, window, cx) {
                self.preview.running = None;
                if self.active
                    && let Some(comparison) = self.preview.open_after.take()
                {
                    self.compare(comparison, window, cx);
                }
                return;
            }
            if !matches!(&result, Ok(Reply::Diff(_))) {
                self.preview.running = None;
                if matches!(&result, Ok(Reply::DiffTooLarge)) {
                    self.message(
                        false,
                        "File exceeds preview limit. Press Enter to load a larger comparison."
                            .into(),
                        cx,
                    );
                    return;
                }
            }
        }
        let writing = operation.mutates();
        if !self.active
            && matches!(
                &operation,
                Operation::Status(StatusOptions {
                    directory: None,
                    ..
                })
            )
            && result.is_ok()
        {
            return;
        }
        if !self.active
            && !writing
            && let Ok(reply) = result
        {
            self.deferred = Some((operation, reply));
            return;
        }
        let mut refresh_remote = matches!(
            operation,
            Operation::Lock { .. }
                | Operation::Unlock(_)
                | Operation::Revert { unlock: true }
                | Operation::DiscardWithoutBackup { unlock: true, .. }
                | Operation::Stash(svn::StashAction::Create { unlock: true, .. })
        );
        match result {
            Err(error) => {
                self.search_all = false;
                self.refresh_view = None;
                self.pending_action = None;
                self.pending_stash = None;
                self.deferred = None;
                self.rename_selection.clear();
                self.commit_intent = None;
                self.message(true, format!("{error:#}"), cx);
                if self.monitoring()
                    && matches!(
                        operation,
                        Operation::Status(StatusOptions {
                            remote: true,
                            directory: None,
                            ..
                        })
                    )
                {
                    if self.pending_command.is_some() {
                        self.pending_refresh = true;
                    } else {
                        self.refresh(false, window, cx);
                    }
                }
            }
            Ok(Reply::DiscardBackupFailed {
                error,
                selection,
                fingerprint,
            }) => {
                self.message(true, error.clone(), cx);
                if self.active
                    && let Operation::Revert { unlock } = operation
                {
                    self.confirm_unprotected_discard(
                        selection,
                        unlock,
                        fingerprint,
                        error,
                        window,
                        cx,
                    );
                }
                return;
            }
            Ok(Reply::Status(_)) => {
                if let Operation::Status(options) = operation {
                    if options.remote {
                        self.last_refresh_error = None;
                    }
                    if options.remote && !self.error && !self.background_refresh {
                        let count = self.repository.read(cx).locks.len();
                        self.message(
                            false,
                            format!("Checked server · {}", commands::count_label(count, "lock")),
                            cx,
                        );
                    }
                    if self.one_shot
                        || self.pending_command.is_some()
                        || self.repository.read(cx).job.is_some()
                    {
                        return;
                    }
                    if self.reload_page.is_some() {
                        self.reload_visible_page(window, cx);
                    } else if self.page == Page::Stashes {
                        self.load_stashes(window, cx);
                    } else if self.page == Page::Log && options.remote && self.check_incoming() {
                        self.check_log(window, cx);
                    }
                }
            }
            Ok(Reply::Base(_) | Reply::GlobalIgnores { .. }) => {}
            Ok(Reply::Inspect { entry, properties }) => {
                self.inspect_result(entry, properties, window, cx);
            }
            Ok(Reply::Diff(diff)) => {
                crate::diff::open(self, operation, diff, window, cx);
            }
            Ok(Reply::DiffTooLarge) => {
                let target = self.refresh_view.take();
                if let Operation::Diff { comparison, limit } = operation {
                    let detail = format!(
                        "Over {} MiB per side. Load up to 64 MiB per side for this comparison?",
                        limit / (1024 * 1024)
                    );
                    self.ask(
                        dialog::Form::new("Preview Limit Exceeded", "Load Once").detail(detail),
                        window,
                        cx,
                        move |this, _, window, cx| {
                            ensure!(
                                this.repository.read(cx).job.is_none(),
                                "Wait for the current SVN operation"
                            );
                            this.run(
                                Operation::Diff {
                                    comparison,
                                    limit: svn::MAX_DIFF_LIMIT,
                                },
                                Vec::new(),
                                window,
                                cx,
                            );
                            if this.repository.read(cx).job.is_some() {
                                this.refresh_view = target;
                            }
                            Ok(())
                        },
                    );
                }
            }
            Ok(Reply::Blame(lines)) => {
                if let Operation::Blame(path) = operation {
                    crate::diff::blame(self, path, lines, window, cx);
                }
            }
            Ok(Reply::LockTargets(entries)) => {
                if let Err(error) = self.review_locks(entries, window, cx) {
                    self.message(true, format!("{error:#}"), cx);
                }
            }
            Ok(Reply::Candidates(pairs)) => self.review_renames(pairs, window, cx),
            Ok(Reply::Expanded(entries)) => {
                if let Some(command) = self.pending_action.take()
                    && let Err(error) = self.review_expanded(command, entries, window, cx)
                {
                    self.message(true, format!("{error:#}"), cx);
                }
            }
            Ok(Reply::Preview(preview)) => self.review_ignore(operation, preview, window, cx),
            Ok(Reply::Merge(plan)) => self.review_merge(plan, window, cx),
            Ok(Reply::Merged { message, paths }) => {
                self.message(false, message, cx);
                if let Operation::Merge(plan) = &operation {
                    self.previous = self.previous_options(cx);
                    self.previous.merge_source = svn::history_url(&plan.source);
                    self.persist_draft(cx);
                }
                self.merge_selection = Some(paths);
                self.switch_page(Page::Changes, true, window, cx);
            }
            Ok(Reply::UpdatePreview {
                revision,
                changes,
                fingerprint,
            }) => {
                let (detail, confirmation) = if changes == 0 {
                    (
                        "No local versioned changes.".into(),
                        format!("Update to r{revision}"),
                    )
                } else {
                    (
                        format!(
                            "Back up and discard {} before updating.",
                            commands::count_label(changes, "local versioned change")
                        ),
                        format!("Discard changes and update to r{revision}"),
                    )
                };
                let form = dialog::Form::new("Update Working Copy", "Update")
                    .detail(format!("{}\n{detail}", self.root.path.display()))
                    .check(&confirmation, false);
                self.ask(form, window, cx, move |this, answers, window, cx| {
                    anyhow::ensure!(
                        answers.checked(&confirmation),
                        "Confirm the update to r{revision} first"
                    );
                    this.run(
                        Operation::Update {
                            revision: Revision::Number(revision),
                            include_externals: false,
                            approved: Some(fingerprint),
                        },
                        vec![],
                        window,
                        cx,
                    );
                    Ok(())
                });
            }
            Ok(Reply::Restore(plan)) => {
                let mut details = format!(
                    "Restore {} to r{} without changing BASE.",
                    plan.path.display(),
                    plan.revision
                );
                for (label, paths) in [
                    ("Delete", &plan.removals),
                    ("Add", &plan.additions),
                    ("Change", &plan.changes),
                ] {
                    for path in paths {
                        details.push_str(&format!("\n{label} · {}", path.display()));
                    }
                }
                if plan.removals.is_empty() && plan.changes.is_empty() && plan.additions.is_empty()
                {
                    self.message(false, "Already at the requested revision.".into(), cx);
                } else {
                    self.confirm(
                        "Restore as Local Changes",
                        "Restore",
                        details,
                        Operation::Restore(plan),
                        vec![],
                        window,
                        cx,
                    );
                }
            }
            Ok(Reply::Log {
                entries,
                base_revision,
                last_changed,
            }) => {
                if let Operation::Log { path, start, limit } = operation {
                    if path != self.log_path {
                        self.search_all = false;
                        return;
                    }
                    let mut exhausted = entries.len() < limit as usize
                        || entries.last().is_none_or(|entry| entry.revision <= 0);
                    let mut tail = Vec::new();
                    if start == Revision::Head {
                        let revisions = Some((base_revision, last_changed));
                        let changed = self.log_revisions != revisions;
                        self.log_revisions = revisions;
                        if limit == 1 {
                            if entries.first() == self.log.first() {
                                if changed || !self.background_refresh {
                                    self.rebuild_from(0, true, cx);
                                }
                            } else if self.pending_command.is_none() {
                                self.load_log(self.log_path.clone(), Revision::Head, window, cx);
                            }
                            return;
                        }
                        if !exhausted
                            && let Some(last) = entries.last()
                            && let Some(index) = self
                                .log
                                .iter()
                                .position(|entry| entry.revision == last.revision)
                        {
                            tail = self.log.split_off(index + 1);
                            exhausted = self.log_exhausted;
                        }
                        self.log.clear();
                    }
                    self.log_exhausted = exhausted;
                    let log_start = self.log.len();
                    self.log.extend(entries);
                    self.log.append(&mut tail);
                    self.rebuild_from(log_start, true, cx);
                    if self.search_all
                        && self.active
                        && self.page == Page::Log
                        && !self.log_exhausted
                    {
                        self.more_log(window, cx);
                    } else {
                        self.search_all = false;
                    }
                }
            }
            Ok(Reply::StashReady) => {
                if let Some((selection, warning)) = self.pending_stash.take()
                    && let Err(error) =
                        self.confirm_selection(Command::Stash, selection, warning, window, cx)
                {
                    self.message(true, format!("{error:#}"), cx);
                }
            }
            Ok(Reply::Stashes { stashes, warnings }) => {
                self.stashes = stashes;
                if let Some(id) = &self.tree.stash_selection {
                    if let Some(stash) = self.stashes.iter().find(|stash| stash.id == *id) {
                        let available = stash
                            .items
                            .iter()
                            .map(|item| &item.path)
                            .collect::<BTreeSet<_>>();
                        self.stash_checked.retain(|path| available.contains(path));
                    } else {
                        self.tree.stash_selection = None;
                        self.stash_checked.clear();
                    }
                }
                if !warnings.is_empty() {
                    self.message(true, warnings.join("\n"), cx);
                }
                self.rebuild_from(0, true, cx);
            }
            Ok(Reply::Undo {
                path,
                expected,
                restore,
            }) => {
                diff::refresh_hunks(self, &path, &restore, &expected, window, cx);
                let change = Arc::new(UndoChange {
                    path,
                    expected,
                    restore,
                });
                if self.active {
                    self.show_undo(&change, cx);
                }
                self.undo.push(change);
                let mut size = 0;
                let keep = self
                    .undo
                    .iter()
                    .rev()
                    .take(20)
                    .take_while(|change| {
                        size += change.expected.len() + change.restore.len();
                        size <= 32 * 1024 * 1024
                    })
                    .count()
                    .max(1);
                self.undo.drain(..self.undo.len().saturating_sub(keep));
                self.message(false, "Change reverted".into(), cx);
            }
            Ok(Reply::Completed(message)) => {
                self.message(false, message, cx);
                let mut previous = self.previous_options(cx);
                let remember = match &operation {
                    Operation::Branch {
                        destination,
                        revision,
                        ..
                    } => {
                        previous.branch_revision = match revision {
                            Revision::Number(number) => Some(*number),
                            _ => None,
                        };
                        previous.branch_parent = svn::history_url(destination).and_then(|url| {
                            let parent = url.trim_end_matches('/').rsplit_once('/')?.0;
                            svn::history_url(&format!("{parent}/"))
                        });
                        previous.checkout_branch = Some(self.branch_checkout);
                        true
                    }
                    Operation::Ignore {
                        recursive,
                        preview: false,
                        ..
                    } => {
                        previous.ignore_descendants = *recursive;
                        true
                    }
                    Operation::Cleanup(options) => {
                        self.save_cleanup_options(options.clone(), cx);
                        false
                    }
                    _ => false,
                };
                if remember {
                    self.previous = previous;
                    self.persist_draft(cx);
                }
                match operation {
                    Operation::Commit(options) => {
                        self.message_history
                            .retain(|value| value != &options.message);
                        self.message_history.insert(0, options.message.clone());
                        self.message_history.truncate(30);
                        if self.commit.read(cx).text(cx) == options.message {
                            self.commit.update(cx, |editor, cx| {
                                editor.set_text(self.settings.template.clone(), window, cx)
                            });
                        }
                        self.persist_draft(cx);
                        self.checked.clear();
                        self.log.clear();
                        self.switch_page(Page::Changes, false, window, cx);
                        refresh_remote |= self.repository.read(cx).last_remote.is_some();
                    }
                    Operation::Update { .. } => {
                        self.log.clear();
                        refresh_remote |= self.repository.read(cx).last_remote.is_some();
                    }
                    Operation::Branch { destination, .. } if self.branch_checkout => {
                        if let Some(workspace) = self.workspace.upgrade() {
                            workspace.update(cx, |workspace, cx| {
                                commands::checkout_url(workspace, destination, window, cx)
                            });
                        }
                    }
                    Operation::Stash(_) => {
                        self.stash_checked.clear();
                    }
                    Operation::UndoHunk {
                        path,
                        expected,
                        restore,
                    } => {
                        diff::refresh_hunks(self, &path, &expected, &restore, window, cx);
                        if let Some(index) = self.undo.iter().rposition(|change| {
                            change.path == path
                                && change.expected == expected
                                && change.restore == restore
                        }) {
                            self.undo.remove(index);
                        }
                    }
                    _ => {}
                }
            }
        }
        if writing {
            if self.monitoring() {
                self.scheduled_refresh(refresh_remote, window, cx);
            } else {
                self.pending_refresh = true;
                self.pending_remote |= refresh_remote;
            }
        }
        cx.notify();
    }

    pub fn active_file_changed(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.root.map(&path) else {
            return;
        };
        if self.active_path.as_ref() != Some(&path) {
            self.lock_prompted = false;
            self.pending_lock = None;
        }
        self.active_path = Some(path.clone());
        if self.page == Page::Changes {
            self.select_path(&path, cx);
        }
        self.watch_lock(path, window, cx);
        self.schedule_gutter(true, window, cx);
    }

    pub fn compare(&mut self, comparison: Comparison, window: &mut Window, cx: &mut Context<Self>) {
        self.preview.cancel();
        if let Some((_, running)) = &self.preview.running {
            if running == &comparison {
                // Promote the in-flight preview to a normal open, without a second request.
                self.preview.running = None;
            } else {
                self.preview.open_after = Some(comparison);
            }
            return;
        }
        self.run(
            Operation::Diff {
                comparison,
                limit: self.settings.diff_limit,
            },
            vec![],
            window,
            cx,
        );
    }
}

fn activity(operation: &Operation) -> &'static str {
    match operation {
        Operation::LockTargets { .. } => "Checking locks",
        Operation::Status(options) if options.remote => "Checking server",
        Operation::Status(_) | Operation::Inspect { .. } => "Reading status",
        Operation::Diff { .. } => "Comparing",
        Operation::Log { .. } | Operation::Blame(_) => "Loading history",
        Operation::Commit(_) => "Committing",
        Operation::PreviewUpdate { .. } => "Checking update",
        Operation::Update { .. } => "Updating",
        Operation::Stash(_) => "Stashes",
        Operation::Merge(_) | Operation::PreviewMerge { .. } => "Merging",
        Operation::Lock { .. } | Operation::Unlock(_) => "Updating locks",
        _ => "Working",
    }
}
