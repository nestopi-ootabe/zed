use crate::{commands::Command, *};
use gpui::{ScrollStrategy, UniformListScrollHandle, uniform_list};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};
use svn::{
    Comparison, Entry, LockState, LogEntry, Operation, Revision, StashAction, State, StatusOptions,
};
use ui::{Checkbox, ToggleState, prelude::*};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum Page {
    #[default]
    Changes,
    Files,
    Log,
    Stashes,
    Locks,
}

pub struct PageState {
    filter: String,
    selected: Option<Row>,
    scroll: UniformListScrollHandle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Path(PathBuf),
    Folder(Group, PathBuf),
    Revision(i32),
    Historical(i32, svn::LogPath),
    Stash(String),
    Stashed(String, PathBuf),
    More,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Revision(i32),
    Stash(String),
}

#[derive(Clone)]
struct DraggedPath {
    path: PathBuf,
    directory: bool,
    count: usize,
}

impl Render for DraggedPath {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = self
            .path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy()
            .into_owned();
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .elevation_2(cx)
            .child(
                Icon::new(if self.directory {
                    IconName::Folder
                } else {
                    IconName::File
                })
                .size(IconSize::Small),
            )
            .child(
                Label::new(if self.count > 1 {
                    format!("{} items", self.count)
                } else {
                    name
                })
                .size(LabelSize::Small),
            )
    }
}

#[derive(Clone)]
pub struct Row {
    pub kind: Kind,
    pub path: Option<PathBuf>,
    pub directory: bool,
    pub entry: Option<Entry>,
    pub title: String,
    pub detail: String,
    targets: Option<Rc<[PathBuf]>>,
    unversioned_targets: Option<Rc<[Entry]>>,
    pub visible_changes: Option<Rc<BTreeSet<PathBuf>>>,
    pub visible_lock_files: Option<Rc<[PathBuf]>>,
    badge: String,
    depth: usize,
    opened: bool,
    checkbox: Option<ToggleState>,
}

impl Row {
    fn new(kind: Kind, title: String) -> Self {
        Self {
            kind,
            title,
            path: None,
            directory: false,
            entry: None,
            detail: String::new(),
            targets: None,
            unversioned_targets: None,
            visible_changes: None,
            visible_lock_files: None,
            badge: String::new(),
            depth: 0,
            opened: false,
            checkbox: None,
        }
    }
    pub fn path(
        path: PathBuf,
        entry: Option<Entry>,
        directory: bool,
        depth: usize,
        opened: bool,
    ) -> Self {
        let title = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .to_string();
        let mut row = Self::new(Kind::Path(path.clone()), title);
        row.detail = path.display().to_string();
        row.depth = depth;
        row.path = Some(path);
        row.directory = directory;
        row.opened = opened;
        if let Some(entry) = entry {
            let mut status = entry.state.label().to_owned();
            if let Some(reason) = &entry.omitted_children {
                status.push_str(" · Contents hidden");
                row.opened = false;
                row.detail.push_str(&format!("\n{reason}. Open in Files to browse the folder. Review the full selection before applying changes."));
            }
            if entry.identical_recreation() {
                status = "D · Matches BASE".into();
                row.detail.push_str("\nThe file was recreated with the same contents as BASE. Use Unstage to cancel the scheduled deletion.");
            } else if entry.recreated() && entry.content_matches_base == Some(false) {
                status = "M · Recreated".into();
            }
            if entry.partner().is_some() {
                status = if entry.content_matches_base == Some(false) {
                    "R · Edited".into()
                } else {
                    "R".into()
                };
            }
            if entry.properties.changed() {
                status.push_str(" P");
            }
            if entry.incoming.changed() {
                status.push_str(" ↓");
            }
            if entry.switched {
                status.push_str(" S");
            }
            if !entry.changelist.is_empty() {
                status.push_str(&format!(" · {}", entry.changelist));
            }
            if let Some(lock) = entry.remote_lock.as_ref().or(entry.local_lock.as_ref()) {
                let label = lock_label(entry.lock_state());
                row.detail.push_str(&format!(
                    "\n{label} {} · {}\n{}",
                    lock.owner,
                    format_time(lock.created_micros / 1000),
                    lock.comment
                ));
            }
            if let Some(source) = &entry.moved_from {
                row.detail
                    .push_str(&format!("\nMoved from {}", source.display()));
            }
            if let Some(destination) = &entry.moved_to {
                row.detail
                    .push_str(&format!("\nMoved to {}", destination.display()));
            }
            row.badge = status;
            row.entry = Some(entry);
        }
        row
    }
    pub fn multiple(&self) -> bool {
        self.targets.is_some()
    }

    pub fn include_unversioned_targets(&self, selection: &mut Vec<Entry>) {
        if self.unversioned_targets.is_none()
            && !self
                .entry
                .as_ref()
                .is_some_and(|entry| entry.state == State::Unversioned)
        {
            return;
        }
        // Files can show entries intentionally omitted from the Changes snapshot.
        let mut existing = selection
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<BTreeSet<_>>();
        for entry in self
            .unversioned_targets
            .as_deref()
            .unwrap_or_default()
            .iter()
            .chain(self.entry.iter())
        {
            if entry.state == State::Unversioned && existing.insert(entry.path.clone()) {
                selection.push(entry.clone());
            }
        }
    }

    pub fn action_paths(&self) -> Vec<PathBuf> {
        if let Some(targets) = &self.targets {
            return targets.to_vec();
        }
        if let Kind::Path(path) = &self.kind {
            return vec![path.clone()];
        }
        Vec::new()
    }

    pub fn stash_id(&self) -> Option<&str> {
        match &self.kind {
            Kind::Stash(id) | Kind::Stashed(id, _) | Kind::Folder(Group::Stash(id), _) => Some(id),
            _ => None,
        }
    }
    pub fn revision(&self) -> Option<i32> {
        match self.kind {
            Kind::Revision(revision)
            | Kind::Historical(revision, _)
            | Kind::Folder(Group::Revision(revision), _) => Some(revision),
            _ => None,
        }
    }
    fn comparison(&self) -> Option<Comparison> {
        if self.directory
            || self
                .entry
                .as_ref()
                .is_some_and(|entry| entry.external || entry.directory)
        {
            return None;
        }
        match &self.kind {
            Kind::Path(path) => Some(Comparison::Working(path.clone())),
            Kind::Historical(revision, path) => Some(Comparison::Historical {
                path: path.clone(),
                revision: *revision,
            }),
            Kind::Stashed(id, path) => Some(Comparison::Stash {
                id: id.clone(),
                path: path.clone(),
                working: false,
                other_id: None,
            }),
            _ => None,
        }
    }

    fn branch(&self) -> Option<(Group, PathBuf)> {
        if !self.directory {
            return None;
        }
        match &self.kind {
            Kind::Folder(group, path) => Some((group.clone(), path.clone())),
            Kind::Historical(number, path) => Some((
                Group::Revision(*number),
                path.path.trim_start_matches('/').into(),
            )),
            Kind::Stashed(id, path) => Some((Group::Stash(id.clone()), path.clone())),
            _ => None,
        }
    }

    fn icon(&self, cx: &App) -> Icon {
        if self.directory || matches!(self.kind, Kind::More) {
            return Icon::new(if self.opened {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            });
        }
        let path = self
            .path
            .as_deref()
            .unwrap_or_else(|| Path::new(&self.title));
        file_icons::FileIcons::get_icon(path, cx)
            .map(Icon::from_path)
            .unwrap_or_else(|| Icon::new(IconName::File))
    }
}

pub fn lock_color(state: LockState) -> Color {
    match state {
        LockState::Here => Color::Success,
        LockState::Broken | LockState::Stolen => Color::Error,
        LockState::Elsewhere => Color::Warning,
        _ => Color::Muted,
    }
}

pub fn lock_label(state: LockState) -> &'static str {
    match state {
        LockState::Here => "Locked here by",
        LockState::Elsewhere => "Locked elsewhere by",
        LockState::Stolen => "Stolen by",
        LockState::Broken => "Broken lock for",
        LockState::Unknown => "Unverified lock for",
        LockState::Free => "Unlocked",
    }
}

pub fn format_time(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

#[derive(Default)]
pub struct Tree {
    pub rows: Vec<Row>,
    pub marked: BTreeSet<PathBuf>,
    anchor: Option<PathBuf>,
    collapsed: BTreeSet<PathBuf>,
    collapsed_groups: BTreeMap<Group, BTreeSet<PathBuf>>,
    pub expanded: BTreeSet<PathBuf>,
    recursive: BTreeSet<PathBuf>,
    expand_on_load: Option<PathBuf>,
    revisions: BTreeSet<i32>,
    hidden_log_selection: Option<Kind>,
    log_filter: String,
    stashes: BTreeSet<String>,
    pub eligible: BTreeSet<PathBuf>,
    lock_files: BTreeSet<PathBuf>,
    show_identical: bool,
    identical_count: usize,
    pub show_ignored: bool,
    pub flat: bool,
    pub reveal: Option<PathBuf>,
    pub stash_selection: Option<String>,
}

fn log_time(date: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(date)
        .map(|date| format_time(date.timestamp_millis()))
        .unwrap_or_else(|_| date.to_owned())
}

fn matches_log(entry: &LogEntry, filter: &str) -> bool {
    let phrase = filter
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'));
    if let Some(phrase) = phrase {
        return entry.message.to_lowercase().contains(phrase)
            || entry.author.to_lowercase().contains(phrase)
            || entry
                .paths
                .iter()
                .any(|item| item.path.to_lowercase().contains(phrase));
    }
    filter.split_whitespace().all(|term| {
        if let Some(user) = term.strip_prefix("author:") {
            entry.author.to_lowercase().contains(user)
        } else if let Some(path) = term.strip_prefix("path:") {
            entry
                .paths
                .iter()
                .any(|item| item.path.to_lowercase().contains(path))
        } else if let Some(after) = term.strip_prefix("after:") {
            log_time(&entry.date).as_str() >= after
        } else if let Some(before) = term.strip_prefix("before:") {
            log_time(&entry.date).as_str() < before
        } else if let Some(number) = term.strip_prefix("rev:") {
            entry.revision.to_string() == number
        } else if let Some(revision) = term
            .strip_prefix('r')
            .and_then(|text| text.parse::<i32>().ok())
        {
            entry.revision == revision
        } else {
            entry.author.to_lowercase().contains(term)
                || entry.message.to_lowercase().contains(term)
                || entry.revision.to_string() == term
                || entry.date.contains(term)
                || (term.contains('-') && log_time(&entry.date).contains(term))
                || entry
                    .paths
                    .iter()
                    .any(|item| item.path.to_lowercase().contains(term))
        }
    })
}

impl Tree {
    fn drag_files(&self, root: &Path, drag: &DraggedPath) -> Option<Vec<(PathBuf, bool)>> {
        let checked = |path: &Path, directory: bool| {
            if path == root {
                return None;
            }
            let path = svn::target_path(root, path).log_err()?;
            (path.exists() && path.is_dir() == directory).then_some((path, directory))
        };
        if drag.count <= 1 {
            return Some(vec![checked(&drag.path, drag.directory)?]);
        }
        if self.marked.len() != drag.count || !self.marked.contains(&drag.path) {
            return None;
        }
        let mut items = Vec::new();
        for row in &self.rows {
            let Some(path) = row.path.as_ref().filter(|path| self.marked.contains(*path)) else {
                continue;
            };
            if row.entry.as_ref().is_some_and(|entry| {
                entry.external
                    || entry.switched
                    || matches!(
                        entry.state,
                        State::Deleted | State::Missing | State::Obstructed
                    )
            }) {
                return None;
            }
            if !path
                .ancestors()
                .skip(1)
                .any(|parent| self.marked.contains(parent))
            {
                items.push(checked(path, row.directory)?);
            }
        }
        (!items.is_empty()).then_some(items)
    }

    pub(super) fn mark(&mut self, path: &Path, control: bool, shift: bool) {
        if !control {
            self.marked.clear();
        }
        if shift && let Some(anchor) = &self.anchor {
            let index = |path: &Path| {
                self.rows
                    .iter()
                    .position(|row| row.path.as_deref() == Some(path))
            };
            if let (Some(start), Some(end)) = (index(anchor), index(path))
                && let Some(range) = self.rows.get(start.min(end)..=start.max(end))
            {
                self.marked.extend(range.iter().filter_map(|row| {
                    let other = row.path.as_ref()?;
                    (!row.directory || other == path || other == anchor).then(|| other.clone())
                }));
                return;
            }
        }
        self.anchor = Some(path.to_owned());
        toggle(&mut self.marked, path.to_owned());
    }

    pub(super) fn for_action(&self, mut row: Row, page: Page) -> Row {
        if self.marked.len() > 1
            && let Kind::Path(path) = &row.kind
            && self.marked.contains(path)
        {
            row.targets = Some(self.marked.iter().cloned().collect());
            if page == Page::Files {
                row.unversioned_targets = Some(
                    self.rows
                        .iter()
                        .filter_map(|row| row.entry.as_ref())
                        .filter(|entry| {
                            entry.state == State::Unversioned && self.marked.contains(&entry.path)
                        })
                        .cloned()
                        .collect(),
                );
            }
        }
        if page == Page::Changes && (row.directory || row.targets.is_some()) {
            let paths = row.action_paths().into_iter().collect::<BTreeSet<_>>();
            let in_scope = |path: &&PathBuf| {
                if self.flat {
                    paths.contains(path.as_path())
                } else {
                    path.ancestors().any(|parent| paths.contains(parent))
                }
            };
            let visible = self.eligible.iter().filter(in_scope).cloned().collect();
            row.visible_changes = Some(Rc::new(visible));
            row.visible_lock_files =
                Some(self.lock_files.iter().filter(in_scope).cloned().collect());
        }
        row
    }

    fn append_group(&mut self, group: Group, items: impl IntoIterator<Item = (PathBuf, Row)>) {
        if self.flat {
            self.rows.extend(items.into_iter().map(|(_, mut row)| {
                row.depth = 1;
                row
            }));
            return;
        }
        let mut paths = BTreeMap::<PathBuf, (Option<Row>, bool, usize, usize)>::new();
        for (path, row) in items {
            for parent in path.ancestors() {
                if parent.as_os_str().is_empty() && parent != path {
                    break;
                }
                let (_, directory, total, selected) = paths.entry(parent.to_owned()).or_default();
                *directory |= parent != path;
                if let Some(state) = row.checkbox {
                    *total += 1;
                    *selected += usize::from(state == ToggleState::Selected);
                }
            }
            paths.entry(path).or_default().0 = Some(row);
        }
        let collapsed = self.collapsed_groups.get(&group);
        for (path, (item, directory, total, selected)) in paths {
            if collapsed.is_some_and(|folders| {
                path.ancestors()
                    .skip(1)
                    .any(|parent| folders.contains(parent))
            }) {
                continue;
            }
            let mut row = item.unwrap_or_else(|| {
                let mut row = Row::new(Kind::Folder(group.clone(), path.clone()), String::new());
                row.detail = path.display().to_string();
                row
            });
            row.title = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".into());
            row.depth = path.components().count().max(1);
            row.directory = directory;
            row.opened = directory && !collapsed.is_some_and(|folders| folders.contains(&path));
            if total > 0 {
                row.checkbox = Some(if selected == 0 {
                    ToggleState::Unselected
                } else if selected == total {
                    ToggleState::Selected
                } else {
                    ToggleState::Indeterminate
                });
            }
            self.rows.push(row);
        }
    }

    pub(crate) fn changes(
        &mut self,
        root: &Path,
        entries: &[Entry],
        filter: &str,
        checked: &BTreeSet<PathBuf>,
        show_locks: bool,
        scope: &[PathBuf],
        unversioned_contents: bool,
    ) {
        let mut paths = BTreeMap::<PathBuf, (Option<&Entry>, usize, usize)>::new();
        self.identical_count = 0;
        let mut hidden = None;
        for entry in entries {
            if !unversioned_contents {
                if hidden.is_some_and(|path: &Path| entry.path.starts_with(path)) {
                    continue;
                }
                hidden = (entry.directory && entry.state == State::Unversioned)
                    .then_some(entry.path.as_path());
            }
            if !entry.changed()
                && !entry.incoming.changed()
                && !(show_locks && (entry.local_lock.is_some() || entry.remote_lock.is_some()))
            {
                continue;
            }
            if !(scope.is_empty()
                || scope
                    .iter()
                    .any(|directory| entry.path.starts_with(directory)))
            {
                continue;
            }
            if !filter.is_empty()
                && !entry.path.to_string_lossy().to_lowercase().contains(filter)
                && !entry.changelist.to_lowercase().contains(filter)
            {
                continue;
            }
            if entry.identical_recreation()
                && !entry.incoming.changed()
                && !entry.properties.changed()
                && !(show_locks && (entry.local_lock.is_some() || entry.remote_lock.is_some()))
            {
                self.identical_count += 1;
                if !self.show_identical {
                    continue;
                }
            }
            let selectable = entry.changed()
                && !entry.external
                && !entry.switched
                && !entry.identical_recreation();
            if selectable {
                self.eligible.insert(entry.path.clone());
            }
            if entry.versioned && !entry.directory && !entry.switched && !entry.external {
                self.lock_files.insert(entry.path.clone());
            }
            for path in entry.path.ancestors() {
                if path == root && path != entry.path || !path.starts_with(root) {
                    break;
                }
                let counts = paths.entry(path.to_owned()).or_default();
                if path == entry.path {
                    counts.0 = Some(entry);
                }
                counts.1 += usize::from(selectable);
                counts.2 += usize::from(selectable && checked.contains(&entry.path));
                if self.flat {
                    break;
                }
            }
        }
        for (path, (entry, total, count)) in paths {
            if !self.flat
                && path
                    .ancestors()
                    .skip(1)
                    .any(|parent| self.collapsed.contains(parent))
            {
                continue;
            }
            let directory = entry.is_none_or(|entry| entry.directory);
            let depth = if self.flat {
                0
            } else {
                path.components()
                    .count()
                    .saturating_sub(root.components().count() + 1)
            };
            let mut row = Row::path(
                path.clone(),
                entry.cloned(),
                directory,
                depth,
                !self.collapsed.contains(&path),
            );
            if self.flat || path == root {
                row.title = if path == root {
                    ".".into()
                } else {
                    path.strip_prefix(root)
                        .unwrap_or(&path)
                        .display()
                        .to_string()
                };
            }
            if total > 0 {
                row.checkbox = Some(if count == 0 {
                    ToggleState::Unselected
                } else if count == total {
                    ToggleState::Selected
                } else {
                    ToggleState::Indeterminate
                });
            }
            self.rows.push(row);
        }
    }

    fn files(
        &mut self,
        root: &Path,
        files: &BTreeMap<PathBuf, Vec<Entry>>,
        filter: &str,
        locks: &BTreeMap<PathBuf, Entry>,
    ) {
        let mut stack = Vec::new();
        if let Some(entries) = files.get(root) {
            stack.extend(entries.iter().rev().map(|entry| (entry, 0)));
        }
        while let Some((entry, depth)) = stack.pop() {
            let path = &entry.path;
            let expanded = self.expanded.contains(path);
            if expanded && let Some(entries) = files.get(path) {
                stack.extend(entries.iter().rev().map(|entry| (entry, depth + 1)));
            }
            if !filter.is_empty() && !path.to_string_lossy().to_lowercase().contains(filter) {
                continue;
            }
            let mut entry = entry.clone();
            if let Some(lock) = locks
                .get(path)
                .filter(|lock| lock.local_lock == entry.local_lock)
            {
                entry.remote_lock = lock.remote_lock.clone();
                entry.remote_checked = lock.remote_checked;
            }
            let directory = entry.directory && !entry.external && !entry.switched;
            self.rows.push(Row::path(
                path.clone(),
                Some(entry),
                directory,
                depth,
                expanded,
            ));
        }
    }
}

impl Browser {
    pub fn selected_locks(&self, force: bool, cx: &App) -> Vec<Entry> {
        self.matching_locks(force, cx).cloned().collect()
    }

    pub(super) fn matching_locks<'a>(
        &'a self,
        force: bool,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a Entry> {
        let locks = &self.repository.read(cx).locks;
        self.lock_selection.iter().filter_map(move |(path, token)| {
            let entry = locks.get(path)?;
            let lock = entry.remote_lock.as_ref()?;
            let matching = if force {
                matches!(entry.lock_state(), LockState::Stolen | LockState::Elsewhere)
            } else {
                entry.lock_state() == LockState::Here
            };
            (matching && &lock.token == token).then_some(entry)
        })
    }

    pub(super) fn lock_selection_label<'a>(
        &self,
        filtered: bool,
        visible: impl Iterator<Item = &'a PathBuf>,
    ) -> Option<String> {
        let total = self.lock_selection.len();
        if !filtered || total == 0 {
            return None;
        }
        let shown = visible
            .filter(|path| self.lock_selection.contains_key(*path))
            .take(total)
            .count();
        let hidden = total - shown;
        (hidden > 0).then(|| format!("{total} selected · {hidden} hidden by filter"))
    }

    pub fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.rebuild_from(0, cx);
    }

    pub(super) fn rebuild_from(&mut self, log_start: usize, cx: &mut Context<Self>) {
        let repo = self.repository.read(cx);
        let filter = self.filters.read(cx).text(cx).trim().to_lowercase();
        let root = &self.root.path;
        let tree = &mut self.tree;
        // Continuing a history search must not re-filter the entire log for each page.
        let log_start = if log_start != 0
            && self.page == Page::Log
            && tree.log_filter == filter
            && tree.rows.last().is_some_and(|row| row.kind == Kind::More)
        {
            tree.rows.pop();
            log_start
        } else {
            tree.rows.clear();
            0
        };
        tree.eligible.clear();
        tree.lock_files.clear();
        match self.page {
            Page::Changes => {
                let scope = if self.scoped {
                    self.root
                        .folders
                        .iter()
                        .map(|folder| {
                            folder
                                .canonical
                                .clone()
                                .unwrap_or_else(|| svn::normalize(&folder.directory))
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                tree.changes(
                    root,
                    &repo.snapshot.entries,
                    &filter,
                    &self.checked,
                    self.settings.show_locks,
                    &scope,
                    self.settings.unversioned,
                );
            }
            Page::Files => tree.files(root, &self.files, &filter, &repo.locks),
            Page::Locks => {
                for entry in lock_review::entries(self.lock_files.as_deref(), &repo.locks) {
                    let mut row =
                        Row::path(entry.path.clone(), Some(entry.clone()), false, 0, false);
                    if entry.lock_state() == LockState::Free
                        && entry.versioned
                        && !entry.switched
                        && !entry.external
                    {
                        row.badge = "Unlocked".into();
                    }
                    row.title = entry
                        .path
                        .strip_prefix(root)
                        .unwrap_or(&entry.path)
                        .display()
                        .to_string();
                    if filter.is_empty() || row.detail.to_lowercase().contains(&filter) {
                        if lock_review::selectable(entry) {
                            row.checkbox =
                                Some(self.lock_selection.contains_key(&entry.path).into());
                        }
                        tree.rows.push(row);
                    }
                }
            }
            Page::Log => {
                tree.log_filter.clone_from(&filter);
                for entry in self.log.iter().skip(log_start) {
                    if !matches_log(entry, &filter) {
                        continue;
                    }
                    let revision = entry.revision;
                    let mut lines = entry.message.lines().filter(|line| !line.trim().is_empty());
                    let summary = lines.next().unwrap_or_default();
                    let suffix = if lines.next().is_some() { " …" } else { "" };
                    let marker = match self.log_revisions {
                        Some((base, _)) if revision == base => "BASE · ",
                        Some((_, last)) if revision == last => "Last changed · ",
                        _ => "",
                    };
                    let date = log_time(&entry.date);
                    let mut row = Row::new(
                        Kind::Revision(revision),
                        format!("{marker}r{revision}  {summary}{suffix}"),
                    );
                    row.directory = true;
                    row.opened = tree.revisions.contains(&revision);
                    row.detail = format!(
                        "r{} · {} · {}\n{}",
                        revision, entry.author, date, entry.message
                    );
                    let day = date.get(..10).unwrap_or(&date);
                    row.badge = if entry.author.is_empty() {
                        day.to_owned()
                    } else {
                        format!("{} · {day}", entry.author)
                    };
                    let expanded = row.opened;
                    tree.rows.push(row);
                    if expanded {
                        let start = tree.rows.len();
                        tree.append_group(
                            Group::Revision(revision),
                            entry.paths.iter().map(|path| {
                                let mut row = Row::new(
                                    Kind::Historical(revision, path.clone()),
                                    path.path.clone(),
                                );
                                row.badge = path.action.to_string();
                                row.path = svn::local_log_path(&repo.snapshot.info, &path.path);
                                row.detail = path.path.clone();
                                if let Some((from, number)) = &path.copy_from {
                                    row.detail
                                        .push_str(&format!("\nCopied from {from} at r{number}"));
                                }
                                (PathBuf::from(path.path.trim_start_matches('/')), row)
                            }),
                        );
                        for row in tree.rows.iter_mut().skip(start) {
                            if let Kind::Folder(Group::Revision(_), path) = &row.kind {
                                row.path = svn::local_log_path(
                                    &repo.snapshot.info,
                                    &path.to_string_lossy(),
                                );
                            }
                        }
                    }
                }
                if !self.log_exhausted && !self.log.is_empty() {
                    tree.rows
                        .push(Row::new(Kind::More, "Load more revisions…".into()));
                }
            }
            Page::Stashes => {
                for stash in &self.stashes {
                    if !filter.is_empty()
                        && !stash.message.to_lowercase().contains(&filter)
                        && !stash.items.iter().any(|item| {
                            item.path.to_string_lossy().to_lowercase().contains(&filter)
                        })
                    {
                        continue;
                    }
                    let mut row = Row::new(Kind::Stash(stash.id.clone()), stash.message.clone());
                    row.badge = format!("{} · r{}", stash.items.len(), stash.revision);
                    row.detail = format!(
                        "{} · {} bytes\n{}\n{}",
                        format_time(stash.created_millis as i64),
                        stash.size,
                        stash.message,
                        stash.id
                    );
                    row.directory = true;
                    row.opened = tree.stashes.contains(&stash.id);
                    let expanded = row.opened;
                    tree.rows.push(row);
                    if expanded {
                        let checking = tree.stash_selection.as_ref() == Some(&stash.id);
                        tree.append_group(
                            Group::Stash(stash.id.clone()),
                            stash.items.iter().map(|item| {
                                let mut row = Row::new(
                                    Kind::Stashed(stash.id.clone(), item.path.clone()),
                                    item.path.display().to_string(),
                                );
                                row.badge = item.state.label().into();
                                row.path = Some(root.join(&item.path));
                                row.detail = row.title.clone();
                                if let Some(partner) = stash.move_partners.get(&item.path) {
                                    let direction = if item.state == State::Added {
                                        "Moved from"
                                    } else {
                                        "Moved to"
                                    };
                                    row.detail
                                        .push_str(&format!("\n{direction} {}", partner.display()));
                                }
                                row.checkbox = Some(
                                    (checking && self.stash_checked.contains(&item.path)).into(),
                                );
                                (item.path.clone(), row)
                            }),
                        );
                    }
                }
            }
        }
        if log_start != 0 {
            if self.log_exhausted
                && self
                    .selected
                    .as_ref()
                    .is_some_and(|row| row.kind == Kind::More)
            {
                self.selected = None;
            }
            cx.notify();
            return;
        }
        if !tree.marked.is_empty() {
            let visible = tree
                .rows
                .iter()
                .filter_map(|row| row.path.as_ref())
                .collect::<BTreeSet<_>>();
            tree.marked.retain(|path| visible.contains(path));
        }
        if let Some(previous) = self.selected.take() {
            self.selected = tree
                .rows
                .iter()
                .find(|row| row.kind == previous.kind)
                .cloned();
            if self.page == Page::Log
                && !filter.is_empty()
                && self.selected.is_none()
                && !matches!(previous.kind, Kind::More)
            {
                tree.hidden_log_selection = Some(previous.kind);
            }
        }
        if self.page == Page::Log
            && filter.is_empty()
            && let Some(kind) = tree.hidden_log_selection.take()
            && self.selected.is_none()
            && let Some((index, row)) = tree
                .rows
                .iter()
                .enumerate()
                .find(|(_, row)| row.kind == kind)
        {
            self.selected = Some(row.clone());
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    pub fn select_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some((index, row)) = self
            .tree
            .rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.path.as_deref() == Some(path))
        {
            if !self.tree.marked.contains(path) {
                self.tree.marked.clear();
                self.tree.anchor = Some(path.to_owned());
            }
            self.selected = Some(row.clone());
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    pub(super) fn cache_files(&mut self, directory: PathBuf, entries: Vec<Entry>, recursive: bool) {
        if !recursive {
            self.files.insert(directory, entries);
            return;
        }
        let expand = self.tree.expand_on_load.as_ref() == Some(&directory);
        if expand {
            self.tree.expand_on_load = None;
        }
        self.files.retain(|path, _| !path.starts_with(&directory));
        self.files.entry(directory.clone()).or_default();
        for entry in entries {
            let Some(parent) = entry
                .path
                .parent()
                .filter(|parent| parent.starts_with(&directory))
            else {
                continue;
            };
            if entry.directory
                && !entry.switched
                && !entry.external
                && entry.state != State::Ignored
            {
                self.files.entry(entry.path.clone()).or_default();
                if expand {
                    self.tree.expanded.insert(entry.path.clone());
                }
            }
            self.files
                .entry(parent.to_path_buf())
                .or_default()
                .push(entry);
        }
    }

    pub fn load_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Files || self.repository.read(cx).job.is_some() {
            return;
        }
        let next = if !self.files.contains_key(&self.root.path) {
            Some(self.root.path.clone())
        } else {
            self.tree
                .expanded
                .iter()
                .find(|path| {
                    !self.files.contains_key(*path)
                        && path
                            .ancestors()
                            .skip(1)
                            .take_while(|parent| *parent != self.root.path)
                            .all(|parent| self.tree.expanded.contains(parent))
                        && path.parent().is_some_and(|parent| {
                            self.files.get(parent).is_some_and(|entries| {
                                entries.iter().any(|entry| {
                                    entry.directory
                                        && !entry.external
                                        && !entry.switched
                                        && entry.path == **path
                                })
                            })
                        })
                })
                .cloned()
        };
        if let Some(directory) = next {
            self.run(
                Operation::Status(StatusOptions {
                    recursive: self.tree.recursive.contains(&directory),
                    directory: Some(directory),
                    ignored: self.tree.show_ignored,
                    ..Default::default()
                }),
                vec![],
                window,
                cx,
            );
        } else if let Some(path) = self.tree.reveal.take() {
            self.select_path(&path, cx);
        }
    }

    pub fn load_stashes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.repository.read(cx).job.is_none() {
            self.run(Operation::Stash(StashAction::List), vec![], window, cx);
        }
    }

    pub fn load_log(
        &mut self,
        path: Option<PathBuf>,
        start: Revision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.log_path != path {
            self.log_path = path.clone();
            self.log_revisions = None;
            self.tree.hidden_log_selection = None;
            self.log.clear();
            self.log_exhausted = false;
            self.search_all = false;
            self.selected = None;
            self.tree.revisions.clear();
            self.scroll = UniformListScrollHandle::new();
            self.rebuild(cx);
        }
        self.run(
            Operation::Log {
                path,
                start,
                limit: if self.search_all { 500 } else { 100 },
            },
            vec![],
            window,
            cx,
        );
    }

    pub(super) fn check_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.log.is_empty() {
            self.load_log(self.log_path.clone(), Revision::Head, window, cx);
        } else {
            self.run(
                Operation::Log {
                    path: self.log_path.clone(),
                    start: Revision::Head,
                    limit: 1,
                },
                vec![],
                window,
                cx,
            );
        }
    }

    pub fn more_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(revision) = self
            .log
            .last()
            .map(|entry| entry.revision)
            .filter(|revision| *revision > 0)
        {
            self.load_log(
                self.log_path.clone(),
                Revision::Number(revision - 1),
                window,
                cx,
            );
        } else {
            self.log_exhausted = true;
            self.search_all = false;
            self.rebuild(cx);
        }
    }

    pub fn switch_page(
        &mut self,
        page: Page,
        clear: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if page == self.page && !clear {
            return;
        }
        self.search_all = false;
        self.preview.cancel();
        let previous = PageState {
            selected: self.selected.take(),
            filter: self.filters.read(cx).text(cx),
            scroll: std::mem::replace(&mut self.scroll, UniformListScrollHandle::new()),
        };
        self.page_states.insert(self.page, previous);
        self.tree.marked.clear();
        self.tree.anchor = None;
        if self
            .lock_review
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_none()
        {
            self.lock_files = None;
        }
        self.page = page;
        let filter = if let Some(state) = self.page_states.remove(&page).filter(|_| !clear) {
            self.selected = state.selected;
            self.scroll = state.scroll;
            state.filter
        } else {
            String::new()
        };
        self.filters.update(cx, |editor, cx| {
            editor.set_text(filter, window, cx);
            editor.set_placeholder_text(
                match page {
                    Page::Log => "Search loaded history, author:, path:, rev:…",
                    Page::Locks => "Filter path, owner or comment…",
                    _ => "Filter paths…",
                },
                window,
                cx,
            );
        });
        self.rebuild(cx);
    }

    pub fn change_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.preview.cancel();
        let repo = self.repository.read(cx);
        if repo.job.is_some() {
            if repo.refreshing || self.preview.running.is_some() {
                self.pending_page = Some(page);
            }
            return;
        }
        self.pending_page = None;
        self.error = false;
        self.last_message.clear();
        let previous = self.page;
        self.switch_page(page, false, window, cx);
        match page {
            Page::Changes => {}
            Page::Log if previous != Page::Log => self.check_log(window, cx),
            Page::Log => self.load_log(None, Revision::Head, window, cx),
            Page::Stashes => self.load_stashes(window, cx),
            Page::Files => self.load_files(window, cx),
            Page::Locks => self.refresh_locks(window, cx),
        }
    }

    pub fn reveal(
        &mut self,
        path: PathBuf,
        page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|parent| parent.starts_with(&self.root.path))
        {
            self.tree.collapsed.remove(parent);
            if page == Page::Files {
                self.tree.expanded.insert(parent.to_path_buf());
            }
        }
        if page == Page::Files {
            self.tree.reveal = Some(path.clone());
        }
        self.switch_page(page, true, window, cx);
        if page == Page::Files {
            self.load_files(window, cx);
        }
        if page == Page::Changes {
            self.select_path(&path, cx);
        }
    }

    fn activate(&mut self, row: Row, window: &mut Window, cx: &mut Context<Self>) {
        self.preview.cancel();
        self.selected = Some(row.clone());
        cx.notify();
        if let Some(comparison) = row.comparison() {
            if !self.promote_preview(&comparison, window, cx) {
                self.compare(comparison, window, cx);
            }
            return;
        }
        if let Some((group, path)) = row.branch() {
            toggle(self.tree.collapsed_groups.entry(group).or_default(), path);
            self.rebuild(cx);
            return;
        }
        match row.kind {
            Kind::Folder(..) => {}
            Kind::Path(path) if row.directory => {
                if self.page == Page::Files {
                    toggle(&mut self.tree.expanded, path);
                    self.load_files(window, cx);
                } else if self.page == Page::Changes
                    && row
                        .entry
                        .is_some_and(|entry| entry.omitted_children.is_some())
                {
                    self.tree.expanded.insert(path.clone());
                    self.reveal(path, Page::Files, window, cx);
                } else if self.page == Page::Changes && !self.tree.flat {
                    toggle(&mut self.tree.collapsed, path);
                }
                self.rebuild(cx);
            }
            Kind::Path(_) | Kind::Historical(..) | Kind::Stashed(..) => {}
            Kind::Revision(number) => {
                toggle(&mut self.tree.revisions, number);
                self.rebuild(cx);
            }
            Kind::Stash(id) => {
                toggle(&mut self.tree.stashes, id);
                self.rebuild(cx);
            }
            Kind::More => self.more_log(window, cx),
        }
    }

    pub fn exclusions(&self) -> anyhow::Result<globset::GlobSet> {
        let mut builder = globset::GlobSetBuilder::new();
        for pattern in &self.settings.exclusions {
            builder.add(globset::Glob::new(pattern)?);
        }
        Ok(builder.build()?)
    }

    pub fn select_all(&mut self, versioned_only: bool, cx: &mut Context<Self>) {
        let excluded = match self.exclusions() {
            Ok(excluded) => excluded,
            Err(error) => {
                self.message(true, error.to_string(), cx);
                return;
            }
        };
        let snapshot = &self.repository.read(cx).snapshot;
        for entry in &snapshot.entries {
            let path = &entry.path;
            if self.tree.eligible.contains(path)
                && (!versioned_only || entry.versioned)
                && !entry.conflicted
                && !excluded.is_match(path.strip_prefix(&self.root.path).unwrap_or(path))
            {
                if let Some(partner) = entry.partner() {
                    if excluded.is_match(partner.strip_prefix(&self.root.path).unwrap_or(partner)) {
                        continue;
                    }
                    self.checked.insert(partner.clone());
                }
                self.checked.insert(path.clone());
            }
        }
        self.rebuild(cx);
    }

    pub(super) fn check(&mut self, row: &Row, cx: &mut Context<Self>) {
        if !self
            .selected
            .as_ref()
            .is_some_and(|old| old.kind == row.kind)
        {
            self.preview.cancel();
            self.tree.marked.clear();
            self.tree.anchor = row.path.clone();
        }
        match &row.kind {
            Kind::Path(path) if self.page == Page::Locks => {
                if self.lock_selection.remove(path).is_none()
                    && let Some(entry) = self.repository.read(cx).locks.get(path)
                    && entry.remote_checked
                    && let Some(lock) = &entry.remote_lock
                {
                    self.lock_selection.insert(path.clone(), lock.token.clone());
                }
            }
            Kind::Path(path) => {
                let checked = row.checkbox != Some(ToggleState::Selected);
                for item in self
                    .tree
                    .eligible
                    .range(path.clone()..)
                    .take_while(|item| item.starts_with(path))
                {
                    if self.tree.flat && item != path {
                        break;
                    }
                    if checked {
                        self.checked.insert(item.clone());
                    } else {
                        self.checked.remove(item);
                    }
                }
                for entry in &self.repository.read(cx).snapshot.entries {
                    if let Some(partner) = entry.partner()
                        && entry.path.starts_with(path)
                        && self.tree.eligible.contains(&entry.path)
                    {
                        if checked {
                            self.checked.insert(partner.clone());
                        } else {
                            self.checked.remove(partner);
                        }
                    }
                    if checked
                        && path.starts_with(&entry.path)
                        && entry.directory
                        && matches!(entry.state, State::Added | State::Unversioned)
                    {
                        self.checked.insert(entry.path.clone());
                    }
                }
            }
            Kind::Stashed(id, path) | Kind::Folder(Group::Stash(id), path) => {
                if self.tree.stash_selection.as_ref() != Some(id) {
                    self.stash_checked.clear();
                    self.tree.stash_selection = Some(id.clone());
                }
                if let Some(stash) = self.stashes.iter().find(|stash| &stash.id == id) {
                    for target in stash.selection_for(path, row.directory) {
                        if row.checkbox == Some(ToggleState::Selected) {
                            self.stash_checked.remove(&target);
                        } else {
                            self.stash_checked.insert(target);
                        }
                    }
                }
            }
            _ => {}
        }
        self.selected = Some(row.clone());
        self.rebuild(cx);
    }

    pub(super) fn mark_row(&mut self, row: &Row, control: bool, shift: bool) {
        let Some(path) = &row.path else { return };
        if control
            && self.tree.marked.is_empty()
            && let Some(previous) = self.selected.as_ref().and_then(|row| row.path.clone())
        {
            self.tree.marked.insert(previous);
        }
        self.tree.mark(path, control, shift);
        if self.tree.marked.contains(path) {
            self.selected = Some(row.clone());
        } else {
            self.selected = self
                .tree
                .rows
                .iter()
                .rev()
                .find(|row| {
                    row.path
                        .as_ref()
                        .is_some_and(|path| self.tree.marked.contains(path))
                })
                .cloned();
            self.tree.anchor = self.selected.as_ref().and_then(|row| row.path.clone());
        }
    }

    fn focus_tree(&self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui::Focusable as _;
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(panel) = workspace.read(cx).panel::<SvnPanel>(cx)
        {
            window.focus(&panel.focus_handle(cx), cx);
        }
    }

    fn row(&self, index: usize, row: Row, cx: &mut Context<Self>) -> AnyElement {
        let selected = row
            .path
            .as_ref()
            .is_some_and(|path| self.tree.marked.contains(path))
            || self
                .selected
                .as_ref()
                .is_some_and(|selected| selected.kind == row.kind);
        let status = match row.entry.as_ref().map(|entry| entry.state) {
            Some(State::Added | State::Unversioned) => Color::Success,
            Some(State::Conflicted | State::Deleted | State::Missing) => Color::Error,
            Some(State::Modified | State::Replaced | State::Merged) => Color::Warning,
            _ if row.badge == "A" || row.badge == "?" => Color::Success,
            _ if row.badge == "D" || row.badge == "!" => Color::Error,
            _ if row.badge == "M" || row.badge == "R" => Color::Warning,
            _ => Color::Muted,
        };
        let lock = row.entry.as_ref().and_then(|entry| {
            let lock = entry.remote_lock.as_ref().or(entry.local_lock.as_ref())?;
            Some((entry.lock_state(), lock))
        });
        let colors = cx.theme().colors();
        let click = row.clone();
        let browser = cx.weak_entity();
        let drag = match &row.path {
            Some(path)
                if path != &self.root.path
                    && row.entry.as_ref().is_none_or(|entry| {
                        !entry.external
                            && !entry.switched
                            && !matches!(
                                entry.state,
                                State::Deleted | State::Missing | State::Obstructed
                            )
                    }) =>
            {
                Some(DraggedPath {
                    path: path.clone(),
                    count: if self.tree.marked.contains(path) {
                        self.tree.marked.len()
                    } else {
                        1
                    },
                    directory: match &row.kind {
                        Kind::Historical(_, path) => path.directory,
                        Kind::Stashed(id, path) => self
                            .stashes
                            .iter()
                            .find(|stash| &stash.id == id)
                            .and_then(|stash| stash.items.iter().find(|item| &item.path == path))
                            .is_some_and(|item| item.directory),
                        _ => row.directory,
                    },
                })
            }
            _ => None,
        };
        let body = h_flex()
            .id(("svn-item", index))
            .w_full()
            .when_else(self.page == Page::Locks, |row| row.h_10(), |row| row.h_6())
            .gap_1()
            .pr_2()
            .pl(px(8. + row.depth.min(12) as f32 * 12.))
            .cursor_pointer()
            .rounded_sm()
            .hover(|style| style.bg(colors.element_hover))
            .when(selected, |body| body.bg(colors.element_selected))
            .tooltip(ui::Tooltip::text(row.detail.clone()))
            .when_some(drag, |body, drag| {
                let browser = browser.clone();
                body.on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone()))
                    .external_drag_payload(move |drag: &DraggedPath, _, cx| {
                        let browser = browser.upgrade()?;
                        let browser = browser.read(cx);
                        let items = browser.tree.drag_files(&browser.root.path, drag)?;
                        Some(gpui::ExternalDragPayload::Files(gpui::FileDragPaths::new(
                            items,
                        )))
                    })
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    this.focus_tree(window, cx);
                    this.preview.cancel();
                    if matches!(this.page, Page::Changes | Page::Files) && click.path.is_some() {
                        let modifiers = event.modifiers();
                        this.mark_row(&click, modifiers.control, modifiers.shift);
                        if modifiers.control || modifiers.shift {
                            cx.notify();
                            return;
                        }
                    }
                    if event.click_count() == 1
                        && workspace::PreviewTabsSettings::get_global(cx).enabled
                        && let Some(comparison) = click.comparison()
                    {
                        this.selected = Some(click.clone());
                        this.schedule_preview(comparison, window, cx);
                        cx.notify();
                    } else {
                        this.activate(click.clone(), window, cx);
                    }
                }),
            )
            .when_some(row.checkbox, |body, state| {
                let row = row.clone();
                body.child(
                    Checkbox::new(("svn-check", index), state).on_click(cx.listener(
                        move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.check(&row, cx);
                        },
                    )),
                )
            })
            .child(
                div()
                    .w_4()
                    .flex_none()
                    .child(row.icon(cx).size(IconSize::Small).color(Color::Muted)),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .child(Label::new(row.title.clone())),
                    )
                    .when_some(
                        lock.filter(|_| self.page == Page::Locks),
                        |body, (state, lock)| {
                            let color = lock_color(state);
                            let date = format_time(lock.created_micros / 1000);
                            let comment = lock
                                .comment
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ");
                            body.child(
                                h_flex()
                                    .w_full()
                                    .gap_1()
                                    .overflow_hidden()
                                    .child(
                                        Icon::new(IconName::Lock)
                                            .size(IconSize::XSmall)
                                            .color(color),
                                    )
                                    .child(
                                        div().max_w_40().truncate().child(
                                            Label::new(format!(
                                                "{} {}",
                                                lock_label(state),
                                                lock.owner
                                            ))
                                            .size(LabelSize::XSmall)
                                            .color(color),
                                        ),
                                    )
                                    .child(
                                        div().flex_1().min_w_0().truncate().child(
                                            Label::new(if comment.is_empty() {
                                                date
                                            } else {
                                                format!("{comment} · {date}")
                                            })
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                        ),
                                    ),
                            )
                        },
                    ),
            )
            .when_some(
                lock.filter(|_| self.page != Page::Locks),
                |body, (state, lock)| {
                    let color = lock_color(state);
                    body.child(
                        Icon::new(IconName::Lock)
                            .size(IconSize::XSmall)
                            .color(color),
                    )
                    .child(
                        div().max_w_32().truncate().child(
                            Label::new(lock.owner.clone())
                                .size(LabelSize::Small)
                                .color(color),
                        ),
                    )
                },
            )
            .when(!row.badge.is_empty(), |body| {
                body.child(
                    div().max_w_40().truncate().child(
                        Label::new(row.badge.clone())
                            .size(if matches!(row.kind, Kind::Revision(_) | Kind::Stash(_)) {
                                LabelSize::XSmall
                            } else {
                                LabelSize::Small
                            })
                            .color(if self.page == Page::Locks {
                                Color::Muted
                            } else {
                                status
                            }),
                    ),
                )
            });
        ui::right_click_menu(("svn-row-context", index))
            .trigger(move |_, _, _| body)
            .maybe_menu(move |window, cx| {
                let entity = browser.upgrade()?;
                let state = entity.read(cx);
                let row = state.tree.for_action(row.clone(), state.page);
                commands::context_menu(browser.clone(), Some(row), window, cx)
            })
            .into_any_element()
    }

    fn expand_recursively(
        &mut self,
        row: Row,
        expand: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview.cancel();
        match &row.kind {
            Kind::Path(path) if self.page == Page::Files => {
                if expand {
                    if self.repository.read(cx).job.is_some() {
                        self.message(
                            true,
                            "Wait for the current SVN operation before expanding a folder.".into(),
                            cx,
                        );
                        return;
                    }
                    self.tree.recursive.insert(path.clone());
                    self.tree.expanded.insert(path.clone());
                    self.tree.expand_on_load = Some(path.clone());
                    self.files.remove(path);
                    self.load_files(window, cx);
                } else {
                    self.tree.expanded.retain(|child| !child.starts_with(path));
                    self.tree.recursive.retain(|child| !child.starts_with(path));
                    if self
                        .tree
                        .expand_on_load
                        .as_deref()
                        .is_some_and(|pending| pending.starts_with(path))
                    {
                        self.tree.expand_on_load = None;
                    }
                }
            }
            Kind::Path(path) if self.page == Page::Changes && !self.tree.flat => {
                if expand {
                    self.tree.collapsed.retain(|child| !child.starts_with(path));
                } else {
                    for item in &self.repository.read(cx).snapshot.entries {
                        for parent in item
                            .path
                            .ancestors()
                            .skip(1)
                            .take_while(|parent| parent.starts_with(path))
                        {
                            self.tree.collapsed.insert(parent.to_owned());
                        }
                    }
                    self.tree.collapsed.insert(path.clone());
                }
            }
            Kind::Revision(revision) => {
                if expand {
                    self.tree.revisions.insert(*revision);
                    self.tree
                        .collapsed_groups
                        .remove(&Group::Revision(*revision));
                } else {
                    self.tree.revisions.remove(revision);
                }
            }
            Kind::Stash(id) => {
                if expand {
                    self.tree.stashes.insert(id.clone());
                    self.tree.collapsed_groups.remove(&Group::Stash(id.clone()));
                } else {
                    self.tree.stashes.remove(id);
                }
            }
            _ => {
                if let Some((group, path)) = row.branch() {
                    let collapsed = self.tree.collapsed_groups.entry(group.clone()).or_default();
                    if expand {
                        collapsed.retain(|child| !child.starts_with(&path));
                    } else {
                        for (other, child) in self.tree.rows.iter().filter_map(Row::branch) {
                            if group == other && child.starts_with(&path) {
                                collapsed.insert(child);
                            }
                        }
                    }
                }
            }
        }
        self.rebuild(cx);
    }

    fn navigate_to(
        &mut self,
        index: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.tree.rows.get(index).cloned() else {
            return;
        };
        self.preview.cancel();
        if extend
            && matches!(self.page, Page::Changes | Page::Files)
            && let Some(path) = &row.path
        {
            self.tree.mark(path, false, true);
        } else {
            self.tree.marked.clear();
            self.tree.anchor = row.path.clone();
            if self.page != Page::Log
                && workspace::PreviewTabsSettings::get_global(cx).enabled
                && let Some(comparison) = row.comparison()
            {
                self.schedule_preview(comparison, window, cx);
            }
        }
        self.selected = Some(row);
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    pub fn key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui::Focusable as _;
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform
            || self.filters.focus_handle(cx).contains_focused(window, cx)
            || self.commit.focus_handle(cx).contains_focused(window, cx)
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        let index = self.selected.as_ref().and_then(|current| {
            self.tree
                .rows
                .iter()
                .position(|row| row.kind == current.kind)
        });
        match (key, modifiers.control, modifiers.shift, modifiers.alt) {
            ("c", true, true, false) => {
                if let Some(row) = self.selected.clone().filter(|row| row.path.is_some()) {
                    self.command(
                        Command::CopyPath,
                        Some(self.tree.for_action(row, self.page)),
                        window,
                        cx,
                    );
                }
            }
            ("delete", false, false, false) if matches!(self.page, Page::Changes | Page::Files) => {
                if let Some(row) = self.selected.clone() {
                    self.preview.cancel();
                    self.command(
                        Command::Discard,
                        Some(self.tree.for_action(row, self.page)),
                        window,
                        cx,
                    );
                }
            }
            ("up" | "down", false, shift, false) => {
                let next = if key == "up" {
                    index.unwrap_or_default().saturating_sub(1)
                } else {
                    index.map(|index| index + 1).unwrap_or_default()
                };
                self.navigate_to(next, shift, window, cx);
            }
            ("space", false, false, false) => {
                if let Some(row) = self.selected.clone().filter(|row| row.checkbox.is_some()) {
                    self.check(&row, cx);
                }
            }
            ("left" | "right", false, false, true) => {
                if let Some(row) = self.selected.clone().filter(|row| row.directory) {
                    self.expand_recursively(row, key == "right", window, cx);
                }
            }
            ("enter" | "left" | "right", false, false, false) => {
                if let Some(row) = self.selected.clone() {
                    if key == "enter" || (row.directory && row.opened == (key == "left")) {
                        self.activate(row, window, cx);
                    } else if let Some(index) = index {
                        let next = if key == "left" {
                            self.tree
                                .rows
                                .iter()
                                .take(index)
                                .rposition(|other| other.directory && other.depth < row.depth)
                        } else {
                            self.tree
                                .rows
                                .get(index + 1)
                                .filter(|child| child.depth > row.depth)
                                .map(|_| index + 1)
                        };
                        if let Some(next) = next {
                            self.navigate_to(next, false, window, cx);
                        }
                    }
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(crate) fn refresh_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = false;
        self.last_message.clear();
        self.search_all = false;
        match self.page {
            Page::Log => self.load_log(self.log_path.clone(), Revision::Head, window, cx),
            Page::Stashes => self.load_stashes(window, cx),
            Page::Locks => self.refresh_locks(window, cx),
            _ => self.refresh(false, window, cx),
        }
    }

    pub(super) fn refresh_locks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_files.is_some() && self.repository.read(cx).job.is_none() {
            self.load_lock_files(window, cx);
        } else {
            self.refresh(true, window, cx);
        }
    }

    pub(super) fn load_lock_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_action = Some(Command::ShowUnlocked);
        self.run(
            Operation::LockTargets {
                paths: vec![self.root.path.clone()],
                changes_only: false,
            },
            vec![],
            window,
            cx,
        );
    }
}

fn toggle<T: Ord>(set: &mut BTreeSet<T>, item: T) {
    if !set.remove(&item) {
        set.insert(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context as _, Result};

    #[test]
    fn recreations_matching_base_are_hidden_and_excluded_from_bulk_selection() -> Result<()> {
        let root = Path::new(r"C:\project");
        let unchanged = Entry {
            path: root.join("same"),
            state: State::Deleted,
            stamp: Some((4, 0)),
            content_matches_base: Some(true),
            versioned: true,
            ..Entry::default()
        };
        let changed = Entry {
            path: root.join("edited"),
            content_matches_base: Some(false),
            ..unchanged.clone()
        };
        let paths = BTreeSet::from([changed.path.clone()]);
        let entries = [unchanged, changed];
        for show_identical in [false, true] {
            let mut tree = Tree {
                show_identical,
                ..Default::default()
            };
            tree.changes(root, &entries, "", &paths, false, &[], true);
            assert_eq!(tree.eligible, paths);
            assert_eq!(tree.identical_count, 1);
            assert_eq!(tree.rows.len(), 1 + usize::from(show_identical));
            assert_eq!(
                tree.rows.first().context("no edited row")?.badge,
                "M · Recreated"
            );
            if show_identical {
                let row = tree.rows.last().context("no scheduled row")?;
                assert!(row.checkbox.is_none());
                assert_eq!(row.badge, "D · Matches BASE");
            }
        }
        Ok(())
    }

    #[test]
    fn files_keeps_unversioned_multi_selection_outside_the_changes_snapshot() -> Result<()> {
        let root = Path::new(r"C:\project");
        let mut tree = Tree::default();
        let mut changes = Vec::new();
        for name in ["hidden/a", "hidden/b", "already-visible", "unselected"] {
            let path = root.join(name);
            let entry = Entry {
                path: path.clone(),
                state: State::Unversioned,
                ..Default::default()
            };
            if name == "already-visible" {
                changes.push(entry.clone());
            }
            if name != "unselected" {
                tree.marked.insert(path.clone());
            }
            tree.rows
                .push(Row::path(path, Some(entry), false, 0, false));
        }
        let item = tree.for_action(tree.rows.first().context("No row")?.clone(), Page::Files);
        tree.rows.clear();
        item.include_unversioned_targets(&mut changes);
        assert_eq!(changes.len(), 3);
        assert_eq!(
            changes
                .into_iter()
                .map(|entry| entry.path)
                .collect::<BTreeSet<_>>(),
            tree.marked
        );
        Ok(())
    }

    #[test]
    fn drag_uses_the_visible_selection_once_and_refuses_stale_paths() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let folder = root.join("src");
        std::fs::create_dir(&folder)?;
        let first = folder.join("a");
        let second = root.join("b");
        std::fs::write(&first, "a")?;
        std::fs::write(&second, "b")?;
        let mut tree = Tree::default();
        for path in [&folder, &first, &second] {
            tree.rows
                .push(Row::path(path.clone(), None, path.is_dir(), 0, false));
            tree.marked.insert(path.clone());
        }
        let drag = DraggedPath {
            path: second.clone(),
            directory: false,
            count: 3,
        };
        let paths = tree.drag_files(root, &drag).context("No drag payload")?;
        assert_eq!(paths, vec![(folder, true), (second.clone(), false)]);
        std::fs::remove_file(second)?;
        assert!(tree.drag_files(root, &drag).is_none());
        Ok(())
    }

    #[test]
    fn log_and_stash_folders_collapse_independently() -> Result<()> {
        let mut tree = Tree::default();
        let stash = Group::Stash("one".into());
        let revision = Group::Revision(3);
        let items = || {
            ["src/a.rs", "src/b.rs"]
                .into_iter()
                .enumerate()
                .map(|(index, path)| {
                    let mut row = Row::new(Kind::Stashed("one".into(), path.into()), path.into());
                    row.checkbox = Some((index == 0).into());
                    (PathBuf::from(path), row)
                })
        };
        tree.collapsed_groups
            .insert(stash.clone(), BTreeSet::from([PathBuf::from("src")]));
        tree.append_group(stash.clone(), items());
        assert_eq!(tree.rows.len(), 1);
        let folder = tree.rows.first().context("No folder")?;
        assert_eq!(folder.checkbox, Some(ToggleState::Indeterminate));
        assert_eq!(folder.stash_id(), Some("one"));
        assert!(!folder.opened);
        tree.rows.clear();
        tree.append_group(revision, items());
        assert_eq!(tree.rows.len(), 3);
        let folder = tree.rows.first().context("No revision folder")?;
        assert!(folder.opened);
        assert_eq!(folder.revision(), Some(3));
        tree.rows.clear();
        tree.flat = true;
        tree.append_group(stash, items());
        assert_eq!(tree.rows.len(), 2);
        assert!(tree.rows.iter().all(|row| row.depth == 1 && !row.directory));
        Ok(())
    }

    #[test]
    fn log_filter_combines_dates_paths_authors_and_quoted_phrases() {
        let entry = LogEntry {
            revision: 142,
            author: "Lee".into(),
            date: "2025-04-03T12:00:00.000Z".into(),
            message: "Fix display of large files".into(),
            paths: vec![svn::LogPath {
                path: "/trunk/src/View.rs".into(),
                action: 'M',
                directory: false,
                copy_from: None,
            }],
        };
        assert!(matches_log(
            &entry,
            "author:lee path:src/view after:2025-04-02 before:2025-04-05 rev:142"
        ));
        assert!(matches_log(&entry, "\"large files\""));
        assert!(!matches_log(&entry, "\"files large\""));
        assert!(!matches_log(&entry, "author:lee r42"));
        assert!(!matches_log(&entry, "before:2025-04-01"));
    }
}

impl Render for Browser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repo = self.repository.read(cx);
        let busy = repo.job.is_some();
        let block_navigation = busy && !repo.refreshing && self.preview.running.is_none();
        let cancelling = repo.job.as_ref().is_some_and(|job| job.cancelled());
        let revision = repo.snapshot.info.revision;
        let title = format!("SVN · {}", self.name());
        let detail = format!("{}\n{}", self.root.path.display(), repo.snapshot.info.url);
        let incoming = repo.snapshot.incoming;
        let progress = repo.job.as_ref().map(|job| {
            let (done, total) = job.progress();
            if total > 0 {
                format!("{} · {}%", repo.activity, done.saturating_mul(100) / total)
            } else {
                format!("{}…", repo.activity)
            }
        });
        let lock_time = repo
            .last_remote
            .map(|timestamp| format!("Last checked {}", format_time(timestamp as i64)))
            .unwrap_or_else(|| "Server locks not checked".into());
        let remote_failure = repo.remote_failure;
        let browser = cx.weak_entity();
        let empty = match self.page {
            _ if busy => "Loading…",
            Page::Changes if self.filters.read(cx).is_empty(cx) => "No local changes to show",
            Page::Changes => "No matching local changes",
            Page::Files => "No matching files",
            Page::Log => "No matching revisions",
            Page::Locks => "No matching locks",
            Page::Stashes if self.stashes.is_empty() => {
                "No local stashes. Check files in Changes and choose Stash."
            }
            Page::Stashes => "No matching stashes",
        };
        let colors = cx.theme().colors();
        let selection = self.checked.len();
        v_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                h_flex()
                    .p_1()
                    .pl_2()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .id("svn-name")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .tooltip(ui::Tooltip::text(detail))
                            .child(Label::new(title).weight(gpui::FontWeight::MEDIUM)),
                    )
                    .when(revision > 0, |row| row.child(
                        Label::new(format!("r{revision}")).size(LabelSize::Small).color(Color::Muted)
                    ))
                    .child(
                        IconButton::new("refresh", IconName::RotateCw)
                            .aria_label("Refresh SVN")
                            .tooltip(ui::Tooltip::text("Refresh"))
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.refresh_page(window, cx)),
                            ),
                    )
                    .child(
                        IconButton::new("check-server", IconName::Server)
                            .aria_label("Check locks and incoming revisions")
                            .tooltip(ui::Tooltip::text("Check locks and incoming revisions"))
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.refresh(true, window, cx)),
                            ),
                    )
                    .child(
                        ui::PopoverMenu::new("svn-menu")
                            .trigger_with_tooltip(
                                IconButton::new("more", IconName::Ellipsis).aria_label("SVN actions"),
                                ui::Tooltip::text("SVN actions"),
                            )
                            .menu(move |window, cx| {
                                commands::context_menu(browser.clone(), None, window, cx)
                            }),
                    ),
            )
            .child(
                h_flex().px_2().py_1().gap_1().w_full().justify_between().flex_wrap().children(
                    [
                        (Page::Changes, "Changes"),
                        (Page::Files, "Files"),
                        (Page::Log, "Log"),
                        (Page::Stashes, "Stashes"),
                        (Page::Locks, "Locks"),
                    ]
                    .into_iter()
                    .map(|(page, name)| {
                        Button::new(name, name)
                            .label_size(LabelSize::Small)
                            .toggle_state(page == self.page)
                            .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .disabled(block_navigation)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.focus_tree(window, cx);
                                this.change_page(page, window, cx)
                            }))
                    }),
                ),
            )
            .child(
                h_flex()
                    .mx_2()
                    .my_1()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .rounded_md()
                    .bg(colors.editor_background)
                    .border_1()
                    .border_color(colors.border_variant)
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().min_w_0().flex_1().child(self.filters.clone()))
                    .when(self.page == Page::Changes, |body| {
                        body.child(
                            Button::new("check-all", "All")
                                .label_size(LabelSize::Small)
                                .tooltip(ui::Tooltip::text("Check matching changes"))
                                .on_click(cx.listener(|this, _, _, cx| this.select_all(false, cx))),
                        )
                        .child(
                            Button::new("clear", "None")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.checked.clear();
                                    this.rebuild(cx);
                                })),
                        )
                    })
                    .when(self.page == Page::Log && self.log_path.is_some(), |body| {
                        body.child(
                            Button::new("all-log", "All revisions").on_click(cx.listener(
                                |this, _, window, cx| this.change_page(Page::Log, window, cx),
                            )),
                        )
                    }),
            )
            .when(self.page == Page::Changes && self.tree.identical_count > 0, |body| {
                body.child(div().px_2().child(
                    Button::new("same-as-base", format!("{} scheduled deletions matching BASE ({})",
                        if self.tree.show_identical { "Hide" } else { "Show" }, self.tree.identical_count))
                        .label_size(LabelSize::Small)
                        .tooltip(ui::Tooltip::text("These files were recreated with their original contents. Review them or use Unstage."))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tree.show_identical = !this.tree.show_identical;
                            this.rebuild(cx);
                        }))
                ))
            })
            .when(self.page == Page::Stashes, |body| {
                let count = self.stash_checked.len();
                let selected = self.tree.stash_selection.as_ref().map(|id| {
                    Row::new(Kind::Stash(id.clone()), String::new())
                });
                body.child(h_flex().px_2().gap_1().justify_between().flex_wrap()
                    .child(Button::new("import-stash", "Import Stash…")
                        .label_size(LabelSize::Small)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.command(Command::StashImport, None, window, cx)
                        })))
                    .when(count > 0, |bar| bar.child(
                        Button::new("apply-stash", format!("Apply Checked ({count})…"))
                            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .label_size(LabelSize::Small)
                            .disabled(busy || selected.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.command(Command::StashApply, selected.clone(), window, cx);
                            }))
                    )))
            })
            .when(self.page == Page::Log, |body| {
                let count = self.tree.rows.iter().filter(|row| matches!(row.kind, Kind::Revision(_))).count();
                let mut summary = format!("{count} of {} revisions", self.log.len());
                if let Some((base, _)) = self.log_revisions && base > 0 {
                    summary.push_str(&format!(" · BASE r{base}"));
                }
                body.when_some(self.log_path.as_ref(), |body, path| {
                    let name = path.strip_prefix(&self.root.path).unwrap_or(path);
                    body.child(div().id("log-path").px_2().truncate()
                        .tooltip(ui::Tooltip::text(path.display().to_string()))
                        .child(Label::new(name.display().to_string()).size(LabelSize::Small)))
                })
                .child(h_flex().px_2().flex_wrap().gap_1().justify_between()
                    .child(Label::new(summary).size(LabelSize::Small).color(Color::Muted))
                    .when(!self.log_exhausted && !self.log.is_empty(), |bar| {
                        if self.search_all {
                            bar.child(Button::new("stop-search", "Stop Search")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))))
                        } else {
                            bar.child(Button::new("search-older", "Search All History")
                                .label_size(LabelSize::Small)
                                .disabled(busy)
                                .tooltip(ui::Tooltip::text("Load older revisions until the end of history. You can stop at any time."))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.search_all = true;
                                    this.more_log(window, cx);
                                })))
                        }
                    }))
            })
            .when(self.page == Page::Locks, |body| {
                let own = self.matching_locks(false, cx).count();
                let others = self.matching_locks(true, cx).count();
                let hidden = self.lock_selection_label(
                    !self.filters.read(cx).is_empty(cx),
                    self.tree.rows.iter().filter_map(|row| row.entry.as_ref().map(|entry| &entry.path)),
                );
                body.child(
                    div().px_2().child(
                        Label::new(if remote_failure {
                            "Server unavailable · entries unverified".into()
                        } else {
                            lock_time
                        })
                        .size(LabelSize::Small)
                        .color(if remote_failure {
                            Color::Warning
                        } else {
                            Color::Muted
                        }),
                    ),
                ).when_some(hidden, |body, hidden| {
                    body.child(div().px_2().child(Label::new(hidden).size(LabelSize::Small).color(Color::Warning)))
                }).child(h_flex().px_1().gap_1().flex_wrap()
                    .child(Button::new("open-lock-review", "Open in Tab")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|_, _, window, cx| {
                            let browser = cx.weak_entity();
                            window.defer(cx, move |window, cx| lock_review::open(browser, window, cx));
                        })))
                    .child(Button::new("show-unlocked", "Show Unlocked")
                        .label_size(LabelSize::Small)
                        .toggle_state(self.lock_files.is_some())
                        .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.command(Command::ShowUnlocked, None, window, cx);
                        })))
                    .child(Button::new("unlock-unchanged", "Unlock Unchanged…")
                        .label_size(LabelSize::Small)
                        .disabled(busy || remote_failure)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.command(Command::UnlockUnchanged, None, window, cx);
                        })))
                    .child(Button::new("select-locks", "Select Visible")
                        .label_size(LabelSize::Small)
                        .disabled(busy || remote_failure)
                        .on_click(cx.listener(|this, _, _, cx| {
                            for row in &this.tree.rows {
                                if row.checkbox.is_some() && let Some(entry) = &row.entry
                                    && let Some(lock) = &entry.remote_lock
                                {
                                    this.lock_selection.insert(entry.path.clone(), lock.token.clone());
                                }
                            }
                            this.rebuild(cx);
                        })))
                    .child(Button::new("clear-locks", "None")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.lock_selection.clear();
                            this.rebuild(cx);
                        })))
                    .child(Button::new("unlock-here", format!("Unlock ({own})"))
                        .label_size(LabelSize::Small)
                        .disabled(busy || own == 0)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.command(Command::Unlock, None, window, cx);
                        })))
                    .child(Button::new("break-others", format!("Break Other Locks ({others})"))
                        .label_size(LabelSize::Small)
                        .disabled(busy || others == 0)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.command(Command::Break, None, window, cx);
                        }))))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .when(self.tree.rows.is_empty(), |body| {
                        body.child(
                            div().p_3().text_ui_sm(cx).text_color(colors.text_muted).child(empty),
                        )
                    })
                    .when(!self.tree.rows.is_empty(), |body| {
                        body.child(
                            uniform_list(
                                "svn-rows",
                                self.tree.rows.len(),
                                cx.processor(|this, range: Range<usize>, _, cx| {
                                    range
                                        .filter_map(|index| {
                                            let row = this.tree.rows.get(index)?.clone();
                                            Some(this.row(index, row, cx))
                                        })
                                        .collect::<Vec<_>>()
                                }),
                            )
                            .track_scroll(&self.scroll)
                            .size_full(),
                        )
                    }),
            )
            .when_some(progress, |body, progress| {
                body.child(
                    h_flex()
                        .px_2()
                        .justify_between()
                        .child(Label::new(progress).size(LabelSize::Small))
                        .child(
                            Button::new("stop", if cancelling { "Force Stop…" } else { "Cancel" })
                                .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))),
                        ),
                )
            })
            .when(!self.last_message.is_empty(), |body| {
                body.child(
                    h_flex()
                        .w_full()
                        .gap_1()
                        .p_1()
                        .child(
                            div()
                                .id("details")
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .cursor_pointer()
                                .tooltip(ui::Tooltip::text(self.last_message.clone()))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.command(Command::Messages, None, window, cx)
                                }))
                                .child(
                                    Label::new(
                                        self.last_message
                                            .lines()
                                            .next()
                                            .unwrap_or_default()
                                            .to_string(),
                                    )
                                    .size(LabelSize::Small)
                                    .color(if self.error {
                                        Color::Error
                                    } else {
                                        Color::Muted
                                    }),
                                ),
                        )
                        .child(
                            IconButton::new("hide", IconName::Close).aria_label("Dismiss message").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.last_message.clear();
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
            .when(self.page == Page::Changes, |body| {
                body.child(
                    div()
                        .m_2()
                        .p_2()
                        .border_1()
                        .border_color(colors.border_variant)
                        .bg(colors.editor_background)
                        .rounded_md()
                        .child(self.commit.clone()),
                )
                .child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .px_2()
                        .pb_2()
                        .gap_2()
                        .child(
                            Button::new("commit", format!("Commit ({selection})"))
                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                .start_icon(Icon::new(IconName::GitCommit).size(IconSize::Small))
                                .tooltip(ui::Tooltip::text("Review checked changes before committing"))
                                .disabled(busy || selection == 0)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.command(Command::Commit, None, window, cx)
                                })),
                        )
                        .child(
                            Button::new("stash", "Stash")
                                .style(ButtonStyle::Outlined)
                                .tooltip(ui::Tooltip::text("Save the checked changes locally"))
                                .disabled(busy || selection == 0)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.command(Command::Stash, None, window, cx)
                                })),
                        )
                        .child(
                            Button::new("update", "Update")
                                .start_icon(Icon::new(IconName::ArrowDown).size(IconSize::Small))
                                .when(incoming, |button| button.style(ButtonStyle::Tinted(ui::TintColor::Accent)))
                                .tooltip(ui::Tooltip::text("Update the working copy to HEAD"))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.command(Command::Update, None, window, cx)
                                })),
                        ),
                )
            })
    }
}
