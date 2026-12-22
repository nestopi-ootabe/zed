use crate::{
    dialog::Form,
    tree::{Group, Kind, Page, Row, lock_label},
    *,
};
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{ClipboardItem, Div, Focusable as _, InteractiveElement, PromptLevel};
use project::ProjectItem as _;
use svn::{
    Backend, CommitOptions, Comparison, Credentials, Entry, Job, LockState, Operation, Properties,
    RenamePair, Reply, Request, Resolution, Revision, StashAction, State, UnlockMode,
};
use ui::{ContextMenu, ContextMenuSubmenu};

const REMEMBER_CHOICE: &str = "Remember this choice for this working copy";
const REMOVE_STASH: &str = "Move stash to Recycle Bin after successful application";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Refresh,
    Remote,
    Diff,
    CompareTo,
    CompareWorking,
    FileLog,
    Log,
    Blame,
    Commit,
    Update,
    UpdateOptions,
    UpdateTo,
    Restore,
    RestoreBefore,
    Stage,
    Unstage,
    UnstageAll,
    Rename,
    Delete,
    Discard,
    Lock,
    Unlock,
    ShowUnlocked,
    UnlockUnchanged,
    Break,
    Changelist,
    Properties,
    EditProperty,
    Ignore,
    IgnoreExtension,
    Resolve(Resolution),
    Cleanup,
    Branch,
    Merge,
    Stash,
    Stashes,
    StashApply,
    StashRename,
    StashDelete,
    StashExport,
    StashImport,
    StashCompare,
    StashCompareWith,
    StashMark,
    Undo,
    Open,
    JumpToSource(Option<u32>),
    OpenExternal,
    Reveal,
    CopyName,
    CopyUrl,
    CopyPath,
    CopyRelative,
    ShowChanges,
    Messages,
    History,
    ChangeName,
    ToggleScope,
    ToggleFlat,
    ToggleUnversioned,
    ToggleLocks,
    SelectVersioned,
    Auth,
    ForgetAuth,
    Cancel,
    Detail,
    CopyMessage,
    CheckForEdit,
    CheckLock,
    Checkout,
    GlobalIgnores,
    FolderIgnores,
}

pub fn actions(div: Div, cx: &mut Context<Workspace>) -> Div {
    macro_rules! bind {
        ($element:ident,$action:ident,$command:ident,$file:expr) => {
            let $element = $element.on_action(cx.listener(|workspace, _: &$action, window, cx| {
                let Some(panel) = workspace.panel::<SvnPanel>(cx) else {
                    return;
                };
                let path = if $file {
                    let Some((id, path)) = active_path(workspace, cx) else {
                        return;
                    };
                    let Some(index) = panel.read(cx).file_index(id, &path, cx) else {
                        return;
                    };
                    panel.update(cx, |panel, cx| panel.select(index, window, cx));
                    Some(svn::normalize(&path))
                } else {
                    None
                };
                if !$file {
                    workspace.focus_panel::<SvnPanel>(window, cx);
                }
                let browser = panel.update(cx, |panel, cx| panel.for_command(None, window, cx));
                if let Some(browser) = browser {
                    window.defer(cx, move |window, cx| {
                        browser.update(cx, |browser, cx| {
                            let row = path
                                .and_then(|path| browser.root.map(&path))
                                .map(|path| Row::path(path, None, false, 0, false));
                            browser.command(Command::$command, row, window, cx);
                        });
                    });
                }
            }));
        };
    }
    bind!(div, Refresh, Refresh, false);
    bind!(div, Diff, Diff, true);
    bind!(div, FileHistory, FileLog, true);
    bind!(div, Blame, Blame, true);
    bind!(div, Commit, Commit, false);
    bind!(div, Update, Update, false);
    bind!(div, CheckLocks, Remote, false);
    bind!(div, Lock, Lock, true);
    bind!(div, Unlock, Unlock, true);
    bind!(div, Stash, Stash, false);
    bind!(div, Log, Log, false);
    bind!(div, Stashes, Stashes, false);
    bind!(div, Cancel, Cancel, false);
    div
}

pub(crate) fn menu_entries(
    mut menu: ContextMenu,
    browser: &WeakEntity<Browser>,
    row: &Option<Row>,
    entries: &[(&'static str, Command)],
) -> ContextMenu {
    for &(label, command) in entries {
        let browser = browser.clone();
        let row = row.clone();
        menu = menu.entry(label, None, move |window, cx| {
            if let Some(browser) = browser.upgrade() {
                if let Some(workspace) = browser.read(cx).workspace.upgrade() {
                    let panel = workspace.read(cx).panel::<SvnPanel>(cx);
                    if let Some(panel) = panel {
                        let path = browser.read(cx).root.path.clone();
                        panel.update(cx, |panel, cx| panel.for_command(Some(&path), window, cx));
                        if matches!(
                            command,
                            Command::ShowChanges | Command::FileLog | Command::Commit
                        ) {
                            workspace.update(cx, |workspace, cx| {
                                workspace.focus_panel::<SvnPanel>(window, cx);
                            });
                        }
                    }
                }
                browser.update(cx, |browser, cx| {
                    browser.command(command, row.clone(), window, cx)
                });
            }
        });
    }
    menu
}

fn submenu(
    menu: ContextMenu,
    label: &'static str,
    browser: &WeakEntity<Browser>,
    row: &Option<Row>,
    items: Vec<(&'static str, Command)>,
) -> ContextMenu {
    let browser = browser.clone();
    let row = row.clone();
    menu.item(ContextMenuSubmenu::new(label, move |menu, _, _| {
        menu_entries(menu, &browser, &row, &items)
    }))
}

pub fn context_menu(
    browser: WeakEntity<Browser>,
    row: Option<Row>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<ContextMenu>> {
    use Command::*;
    let entity = browser.upgrade()?;
    let page = entity.read(cx).page;
    let selected = row.clone();
    let undo = !entity.read(cx).undo.is_empty();
    let signed_in = entity.read(cx).credentials.is_some();
    let checked_stash = row.as_ref().and_then(Row::stash_id).is_some_and(|id| {
        let browser = entity.read(cx);
        browser.tree.stash_selection.as_deref() == Some(id) && !browser.stash_checked.is_empty()
    });
    let conflicts = row.as_ref().map(|item| {
        let mut any = false;
        let mut all_text = true;
        let mut include = |entry: &Entry| {
            if entry.conflict.is_some() {
                any = true;
                all_text &= entry.can_resolve_side();
            }
        };
        if let Some(paths) = &item.visible_changes {
            for entry in &entity.read(cx).repository.read(cx).snapshot.entries {
                if paths.contains(&entry.path) {
                    include(entry);
                }
            }
        } else if let Some(entry) = &item.entry {
            include(entry);
        }
        (any, all_text)
    });
    Some(ContextMenu::build(window, cx, move |mut menu, _, cx| {
        if let Some(item) = &row {
            match &item.kind {
                Kind::Path(_) => {
                    let multiple = item.multiple();
                    let versioned = item
                        .entry
                        .as_ref()
                        .is_none_or(|entry| entry.versioned && !entry.external);
                    if !multiple {
                        let mut comparisons = Vec::new();
                        if versioned {
                            comparisons.push(("Compare with BASE", Diff));
                            if !item.directory {
                                comparisons.push(("Compare Revisions…", CompareTo));
                            }
                            comparisons.push(("Show History", FileLog));
                            if !item.directory {
                                comparisons.push(("Blame", Blame));
                            }
                        } else if !item.directory {
                            comparisons.push(("Preview File", Diff));
                        }
                        menu = menu_entries(menu, &browser, &row, &comparisons);
                    }
                    if item.entry.is_some() || item.directory {
                        let mut changes = vec![("Schedule Changes…", Stage)];
                        if versioned || multiple {
                            changes.push(("Unstage…", Unstage));
                        }
                        changes.extend([("Stash…", Stash), ("Discard Changes…", Discard)]);
                        if !multiple && item.entry.is_some() {
                            changes.push(("Rename…", Rename));
                        }
                        if versioned && item.entry.is_some() {
                            changes.push(("Schedule Deletion…", Delete));
                            if !item.directory {
                                changes.push(("Changelist…", Changelist));
                            }
                        }
                        menu = submenu(menu, "Changes", &browser, &row, changes);
                        let has_lock_targets = item
                            .visible_lock_files
                            .as_ref()
                            .map_or(versioned || multiple, |files| !files.is_empty());
                        if page == Page::Locks
                            && let Some(path) = item.path.as_deref()
                        {
                            menu = lock_review::row_menu(menu, &browser, path, cx);
                            menu = menu_entries(
                                menu,
                                &browser,
                                &row,
                                &[("Check File Lock", CheckLock)],
                            );
                            if item.entry.as_ref().is_some_and(|entry| {
                                entry.lock_state() == LockState::Free
                                    && entry.versioned
                                    && !entry.switched
                                    && !entry.external
                            }) {
                                menu = menu_entries(menu, &browser, &row, &[("Lock…", Lock)]);
                            }
                        } else if has_lock_targets {
                            let mut locks = Vec::new();
                            if !item.directory && !multiple {
                                locks.push(("Check File Lock", CheckLock));
                            }
                            locks.extend([
                                ("Lock…", Lock),
                                ("Unlock…", Unlock),
                                ("Break Other Lock…", Break),
                            ]);
                            menu = submenu(menu, "Locks", &browser, &row, locks);
                        }
                        if !multiple {
                            let mut properties = Vec::new();
                            if versioned {
                                properties.extend([
                                    ("Show Properties", Properties),
                                    ("Edit Property…", EditProperty),
                                ]);
                            }
                            properties.push(("Add Ignore Pattern…", Ignore));
                            if !item.directory
                                && item
                                    .path
                                    .as_ref()
                                    .and_then(|path| path.extension())
                                    .is_some_and(|value| !value.is_empty())
                            {
                                properties.push(("Ignore by Extension…", IgnoreExtension));
                            }
                            if item.directory && versioned {
                                properties.push(("Edit svn:global-ignores…", FolderIgnores));
                            }
                            menu = submenu(menu, "Properties", &browser, &row, properties);
                        }
                        if let Some((true, text_only)) = conflicts {
                            let browser = browser.clone();
                            let selected = row.clone();
                            menu = menu.item(ContextMenuSubmenu::new(
                                "Resolve Conflict",
                                move |menu, _, _| {
                                    let menu = menu_entries(
                                        menu,
                                        &browser,
                                        &selected,
                                        &[("Use Working Copy…", Resolve(Resolution::Working))],
                                    );
                                    if text_only {
                                        menu_entries(
                                            menu,
                                            &browser,
                                            &selected,
                                            &[
                                                ("Use Mine…", Resolve(Resolution::Mine)),
                                                ("Use Theirs…", Resolve(Resolution::Theirs)),
                                            ],
                                        )
                                    } else {
                                        menu.item(
                                            ui::ContextMenuEntry::new("Use Mine…").disabled(true),
                                        )
                                        .item(
                                            ui::ContextMenuEntry::new("Use Theirs…").disabled(true),
                                        )
                                        .label("Mine and Theirs require text-only conflicts.")
                                    }
                                },
                            ));
                        }
                    }
                }
                Kind::Revision(_) => {
                    menu = menu_entries(
                        menu,
                        &browser,
                        &row,
                        &[
                            ("Revision Details", Detail),
                            ("Copy Commit Message", CopyMessage),
                            ("Update Working Copy to This Revision…", UpdateTo),
                        ],
                    );
                }
                Kind::Historical(number, path) => {
                    menu = menu_entries(
                        menu,
                        &browser,
                        &row,
                        &[("Show Changes", Diff), ("Copy Repository URL", CopyUrl)],
                    );
                    if item.path.is_some() {
                        if *number > i32::from(path.action == 'D') {
                            let label = match (path.action == 'D', path.directory) {
                                (true, true) => {
                                    "Compare Properties Before Deletion with Working Copy"
                                }
                                (true, false) => "Compare Before Deletion with Working Copy",
                                (_, true) => "Compare Properties with Working Copy",
                                _ => "Compare with Working Copy",
                            };
                            menu = menu_entries(menu, &browser, &row, &[(label, CompareWorking)]);
                        }
                        if *number >= 1 && matches!(path.action, 'A' | 'M' | 'R') {
                            menu = menu_entries(
                                menu,
                                &browser,
                                &row,
                                &[("Restore to This Revision…", Restore)],
                            );
                        }
                        if *number > 1 && matches!(path.action, 'M' | 'D') {
                            menu = menu_entries(
                                menu,
                                &browser,
                                &row,
                                &[("Restore Before This Revision…", RestoreBefore)],
                            );
                        }
                    }
                }
                Kind::Stash(_) | Kind::Stashed(..) => {
                    if matches!(item.kind, Kind::Stashed(..)) {
                        menu = menu_entries(
                            menu,
                            &browser,
                            &row,
                            &[
                                ("Show Stashed Change", Diff),
                                ("Compare with Working Copy", StashCompare),
                                ("Compare with Marked Stash", StashCompareWith),
                            ],
                        );
                    }
                    menu = menu_entries(
                        menu,
                        &browser,
                        &row,
                        &[
                            (
                                if checked_stash {
                                    "Apply Checked Paths…"
                                } else if matches!(item.kind, Kind::Stashed(..)) {
                                    "Apply Selected Path…"
                                } else {
                                    "Apply Stash…"
                                },
                                StashApply,
                            ),
                            ("Mark for Comparison", StashMark),
                            ("Rename Stash…", StashRename),
                            ("Export Stash…", StashExport),
                            ("Delete Stash…", StashDelete),
                        ],
                    );
                }
                Kind::Folder(Group::Stash(_), _) => {
                    menu = menu_entries(
                        menu,
                        &browser,
                        &row,
                        &[(
                            if checked_stash {
                                "Apply Checked Paths…"
                            } else {
                                "Apply Selected Paths…"
                            },
                            StashApply,
                        )],
                    );
                }
                Kind::Folder(Group::Revision(number), _) if item.path.is_some() => {
                    menu = menu_entries(
                        menu,
                        &browser,
                        &row,
                        &[("Restore Folder to This Revision…", Restore)],
                    );
                    if *number > 1 {
                        menu = menu_entries(
                            menu,
                            &browser,
                            &row,
                            &[("Restore Folder Before This Revision…", RestoreBefore)],
                        );
                    }
                }
                Kind::More | Kind::Folder(Group::Revision(_), _) => {}
            }
            if item.path.is_some() {
                menu = menu.separator();
                if !item.multiple() {
                    if !item.directory
                        && !matches!(&item.kind, Kind::Historical(_, path) if path.directory)
                    {
                        menu = menu_entries(
                            menu,
                            &browser,
                            &row,
                            &[
                                ("Open in Editor", Open),
                                ("Open with Default App…", OpenExternal),
                            ],
                        );
                    }
                    menu = menu_entries(menu, &browser, &row, &[("Reveal in Explorer", Reveal)]);
                }
                let mut copy = vec![
                    ("Copy Path", CopyPath),
                    ("Copy Relative Path", CopyRelative),
                    ("Copy File Name", CopyName),
                ];
                if !item.multiple()
                    && item
                        .entry
                        .as_ref()
                        .is_some_and(|entry| entry.versioned && !entry.external)
                {
                    copy.push(("Copy Repository URL", CopyUrl));
                }
                menu = submenu(menu, "Copy", &browser, &row, copy);
                if !item.multiple() && page != Page::Changes {
                    menu = menu_entries(menu, &browser, &row, &[("Show in Changes", ShowChanges)]);
                }
            }
            return menu;
        }
        menu = menu_entries(
            menu,
            &browser,
            &selected,
            &[
                ("Refresh", Refresh),
                ("Check Locks and Incoming Changes", Remote),
                ("Update Options…", UpdateOptions),
            ],
        );
        menu = submenu(
            menu,
            "Checked Changes",
            &browser,
            &selected,
            vec![
                ("Commit…", Commit),
                ("Schedule Changes…", Stage),
                ("Unstage…", Unstage),
                ("Set Changelist…", Changelist),
                ("Lock…", Lock),
                ("Unlock…", Unlock),
                ("Stash…", Stash),
                ("Discard…", Discard),
            ],
        );
        menu = submenu(
            menu,
            "Working Copy",
            &browser,
            &selected,
            vec![
                ("Create Branch…", Branch),
                ("Merge…", Merge),
                ("Unstage All…", UnstageAll),
                ("Cleanup…", Cleanup),
                ("Add Ignore Pattern…", Ignore),
                ("Edit svn:global-ignores on Root…", FolderIgnores),
                ("Import Stash…", StashImport),
                ("Checkout…", Checkout),
                ("Set Display Name…", ChangeName),
            ],
        );
        menu = menu_entries(
            menu,
            &browser,
            &selected,
            &[("Edit Global Ignores (User)…", GlobalIgnores)],
        );
        menu = submenu(
            menu,
            "View",
            &browser,
            &selected,
            vec![
                ("Toggle Tree / List", ToggleFlat),
                ("Toggle Project Scope", ToggleScope),
                ("Toggle Unversioned Contents", ToggleUnversioned),
                ("Toggle Lock-only Files", ToggleLocks),
                ("Check Versioned Changes", SelectVersioned),
            ],
        );
        if undo {
            menu = menu_entries(menu, &browser, &selected, &[("Undo Hunk Revert…", Undo)]);
        }
        menu = menu_entries(
            menu,
            &browser,
            &selected,
            &[
                ("Commit Message History…", History),
                ("Operation History", Messages),
                ("Sign In…", Auth),
            ],
        );
        if signed_in {
            menu = menu_entries(
                menu,
                &browser,
                &selected,
                &[("Forget Session Credentials", ForgetAuth)],
            );
        }
        menu
    }))
}

fn revision(value: String) -> Result<Revision> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("HEAD") || trimmed.is_empty() {
        return Ok(Revision::Head);
    }
    Ok(Revision::Number(revision_number(trimmed)?))
}

fn revision_number(text: &str) -> Result<i32> {
    let value = text
        .trim()
        .trim_start_matches('r')
        .parse::<i32>()
        .context("Enter a revision number")?;
    ensure!(value >= 0, "Invalid revision");
    Ok(value)
}

pub(super) fn count_label(count: usize, noun: &str) -> String {
    let suffix = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{suffix}")
}

fn selected_detail(root: &Path, entries: &[Entry]) -> String {
    let mut detail = format!(
        "{} · {}",
        root.display(),
        count_label(entries.len(), "item")
    );
    for entry in entries {
        let label = if entry.identical_recreation() {
            "D (matches BASE, cancels scheduled deletion)"
        } else if entry.recreated() && entry.content_matches_base.is_some() {
            "M (recreated, cancels scheduled deletion)"
        } else if entry.partner().is_some() && entry.content_matches_base == Some(false) {
            "R (moved and edited)"
        } else {
            entry.state.label()
        };
        detail.push_str(&format!(
            "\n{}  {}",
            label,
            entry
                .path
                .strip_prefix(root)
                .unwrap_or(&entry.path)
                .display()
        ));
        if let Some((url, revision)) = &entry.copy_from {
            let relative = url
                .strip_prefix(entry.repository_root.trim_end_matches('/'))
                .unwrap_or(url);
            detail.push_str(&format!("  (copied from ^{relative}@{revision})"));
        }
    }
    detail
}

fn merge_detail(root: &Path, plan: &svn::MergePlan) -> String {
    const LIMIT: usize = 100;
    let mut detail = format!(
        "From {} · r{}\nInto {} · r{}\n{} · {}",
        plan.source,
        plan.revision,
        plan.destination,
        plan.destination_revision,
        count_label(plan.changes.len(), "change"),
        count_label(plan.conflicts.len(), "potential conflict")
    );
    let conflicts = plan
        .conflicts
        .iter()
        .filter_map(|path| plan.changes.get(path).map(|state| (path, state)));
    let others = plan
        .changes
        .iter()
        .filter(|(path, _)| !plan.conflicts.contains(*path));
    for (path, state) in conflicts.chain(others).take(LIMIT) {
        let relative = path.strip_prefix(root).unwrap_or(path);
        let name = if relative.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            relative.display().to_string()
        };
        let warning = if plan.conflicts.contains(path) {
            " · Conflict"
        } else {
            ""
        };
        detail.push_str(&format!("\n{}  {name}{warning}", state.label()));
    }
    if plan.changes.len() > LIMIT {
        detail.push_str(&format!(
            "\n{} omitted",
            count_label(plan.changes.len() - LIMIT, "path")
        ));
    }
    detail
}

#[test]
fn merge_review_keeps_conflicts_visible_above_the_path_limit() {
    let root = Path::new(r"C:\wc");
    let plan = svn::MergePlan {
        source: "file:///repo/branches/work".into(),
        revision: 42,
        destination: "file:///repo/trunk".into(),
        destination_revision: 38,
        fingerprint: Vec::new(),
        changes: (0..=100)
            .map(|index| (root.join(format!("{index:03}")), State::Modified))
            .collect(),
        conflicts: [root.join("100")].into(),
    };
    let review = merge_detail(root, &plan);
    assert!(
        review.starts_with("From file:///repo/branches/work · r42\nInto file:///repo/trunk · r38")
    );
    assert!(review.contains("101 changes · 1 potential conflict\nM  100 · Conflict"));
    assert!(review.ends_with("1 path omitted"));
}

impl Browser {
    pub(super) fn confirm_unprotected_discard(
        &mut self,
        selection: Vec<Entry>,
        unlock: bool,
        fingerprint: String,
        error: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let identity = self.repository.read(cx).identity();
        let paths = selected_detail(&self.root.path, &selection);
        let release = if unlock {
            " Selected locks will also be released."
        } else {
            ""
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            "Backup stash failed. Discard changes anyway?",
            Some(&format!(
                "These changes cannot be restored from a stash.{release}\n\n{paths}\n\n{error}"
            )),
            &["Cancel", "Discard Without Backup"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(1) = answer.await {
                this.update_in(cx, |this, window, cx| {
                    if !this.active || identity != this.repository.read(cx).identity() {
                        this.message(
                            true,
                            "Working copy changed. Review the changes again.".into(),
                            cx,
                        );
                        return;
                    }
                    this.run(
                        Operation::DiscardWithoutBackup {
                            unlock,
                            fingerprint,
                        },
                        selection,
                        window,
                        cx,
                    );
                })
                .log_err();
            }
        })
        .detach();
    }

    pub fn command(
        &mut self,
        command: Command,
        row: Option<Row>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active
            && (self.repository.read(cx).refreshing || self.repository.read(cx).background_refresh)
            && !matches!(
                command,
                Command::Cancel
                    | Command::Messages
                    | Command::CopyName
                    | Command::CopyUrl
                    | Command::CopyPath
                    | Command::CopyRelative
                    | Command::Detail
                    | Command::Open
                    | Command::JumpToSource(_)
                    | Command::Reveal
                    | Command::GlobalIgnores
            )
        {
            if command == Command::Update
                && self
                    .pending_command
                    .as_ref()
                    .is_some_and(|pending| pending.command == Command::Update)
            {
                return;
            }
            if self.pending_command.is_some() {
                self.message(
                    true,
                    "A command is already waiting for the refresh.".into(),
                    cx,
                );
            } else if command != Command::Refresh || self.repository.read(cx).background_refresh {
                self.pending_command = Some(browser::PendingCommand {
                    commit_message: (command == Command::Commit)
                        .then(|| self.commit.read(cx).text(cx)),
                    command,
                    row,
                    checked: self.checked.clone(),
                    locks: self.lock_selection.clone(),
                    stash: self.stash_checked.clone(),
                    page: self.page,
                });
            }
            return;
        }
        if command == Command::Cancel {
            self.pending_command = None;
            self.pending_page = None;
            self.preview.cancel();
        }
        if let Err(error) = self.dispatch(command, row, None, window, cx) {
            self.message(true, format!("{error:#}"), cx);
        }
    }

    pub(super) fn dispatch(
        &mut self,
        command: Command,
        row: Option<Row>,
        queued_message: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        use Command::*;
        let path = || {
            row.as_ref()
                .and_then(|row| row.path.clone())
                .context("Select a local file in this working copy")
        };
        let number = || {
            row.as_ref()
                .and_then(Row::revision)
                .context("Select a revision")
        };
        let repo = self.repository.read(cx);
        ensure!(
            repo.job.is_none()
                || matches!(
                    command,
                    Cancel
                        | Messages
                        | CopyName
                        | CopyUrl
                        | CopyPath
                        | CopyRelative
                        | Detail
                        | Open
                        | JumpToSource(_)
                        | Reveal
                        | GlobalIgnores
                ),
            "Wait for the current operation or choose Cancel."
        );
        let mut selection = if let Some(row) = &row {
            row.entry.clone().into_iter().collect::<Vec<_>>()
        } else {
            repo.snapshot
                .entries
                .iter()
                .filter(|entry| {
                    if command == UnstageAll {
                        entry.can_unstage()
                    } else {
                        self.checked.contains(&entry.path)
                    }
                })
                .cloned()
                .collect()
        };
        let targets = row.as_ref().map(Row::action_paths).unwrap_or_default();
        let visible_changes = row.as_ref().and_then(|row| row.visible_changes.as_deref());
        let grouped = targets.len() > 1 || row.as_ref().is_some_and(|row| row.directory);
        if let Resolve(_) = command
            && let Some(paths) = visible_changes
        {
            selection = repo
                .snapshot
                .entries
                .iter()
                .filter(|entry| entry.conflict.is_some() && paths.contains(&entry.path))
                .cloned()
                .collect();
        } else if !targets.is_empty()
            && matches!(command, Unstage | Commit | Stage | Stash | Discard)
        {
            let paths = targets
                .iter()
                .map(PathBuf::as_path)
                .collect::<std::collections::BTreeSet<_>>();
            let selected = |path: &Path| {
                visible_changes.map_or_else(
                    || path.ancestors().any(|parent| paths.contains(parent)),
                    |visible| visible.contains(path),
                )
            };
            let mut partners = std::collections::BTreeSet::new();
            for entry in &repo.snapshot.entries {
                if selected(&entry.path)
                    && let Some(partner) = entry.partner()
                {
                    partners.insert(partner.as_path());
                }
            }
            selection = repo
                .snapshot
                .entries
                .iter()
                .filter(|entry| {
                    entry.changed()
                        && (selected(&entry.path) || partners.contains(entry.path.as_path()))
                })
                .cloned()
                .collect();
        } else if targets.len() > 1 && matches!(command, Delete | Changelist | Resolve(_)) {
            let targets = targets
                .iter()
                .map(PathBuf::as_path)
                .collect::<std::collections::BTreeSet<_>>();
            selection = self
                .tree
                .rows
                .iter()
                .filter(|row| {
                    row.path
                        .as_deref()
                        .is_some_and(|path| targets.contains(path))
                })
                .filter_map(|row| row.entry.clone())
                .collect();
            ensure!(
                selection.len() == targets.len(),
                "Choose versioned items in Changes for this operation"
            );
            if command == Delete {
                selection.retain(|entry| {
                    !entry
                        .path
                        .ancestors()
                        .skip(1)
                        .any(|path| targets.contains(path))
                });
            }
        }
        match command {
            Refresh => self.refresh_page(window, cx),
            Remote => self.change_page(Page::Locks, window, cx),
            Cancel => self.cancel(window, cx),
            Diff => {
                let comparison = match row.as_ref().map(|row| &row.kind) {
                    Some(Kind::Historical(revision, path)) => Comparison::Historical {
                        path: path.clone(),
                        revision: *revision,
                    },
                    Some(Kind::Stashed(id, path)) => Comparison::Stash {
                        id: id.clone(),
                        path: path.clone(),
                        working: false,
                        other_id: None,
                    },
                    _ => Comparison::Working(path()?),
                };
                self.compare(comparison, window, cx);
            }
            CompareTo => {
                let path = path()?;
                self.ask(
                    Form::new("Compare Revisions", "Compare")
                        .detail(path.display().to_string())
                        .field("From", repo.snapshot.info.revision.to_string())
                        .field("To (blank for working copy)", ""),
                    window,
                    cx,
                    move |this, mut answer, window, cx| {
                        let from = revision_number(&answer.text("From"))?;
                        let target = answer.text("To (blank for working copy)");
                        let to = (!target.trim().is_empty())
                            .then(|| revision_number(&target))
                            .transpose()?;
                        this.compare(
                            Comparison::Revisions {
                                path,
                                directory: false,
                                from,
                                to,
                            },
                            window,
                            cx,
                        );
                        Ok(())
                    },
                );
            }
            CompareWorking => {
                let Some(Kind::Historical(revision, item)) = row.as_ref().map(|row| &row.kind)
                else {
                    bail!("Select a path from a revision")
                };
                let from = *revision - i32::from(item.action == 'D');
                ensure!(from > 0, "No earlier revision");
                self.compare(
                    Comparison::Revisions {
                        path: path()?,
                        directory: item.directory,
                        from,
                        to: None,
                    },
                    window,
                    cx,
                );
            }
            Log => self.change_page(Page::Log, window, cx),
            FileLog => {
                let path = path()?;
                self.switch_page(Page::Log, true, window, cx);
                self.load_log(Some(path), Revision::Head, window, cx);
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace.focus_panel::<SvnPanel>(window, cx);
                    });
                }
            }
            Blame => self.run(Operation::Blame(path()?), vec![], window, cx),
            Detail => {
                let item = row.as_ref().context("Select a revision")?;
                self.show_details("Revision Details", item.detail.clone(), window, cx);
            }
            CopyMessage => {
                let revision = number()?;
                let entry = self
                    .log
                    .iter()
                    .find(|entry| entry.revision == revision)
                    .context("Revision no longer loaded")?;
                cx.write_to_clipboard(ClipboardItem::new_string(entry.message.clone()));
            }
            Commit | Stage | Unstage | UnstageAll | Delete | Discard | Stash | Changelist
            | Rename | Resolve(_) => {
                if command == Commit {
                    let message = self.commit.read(cx).text(cx);
                    if message.trim().is_empty() {
                        window.focus(&self.commit.focus_handle(cx), cx);
                        bail!("Enter a commit message");
                    }
                    ensure!(!selection.is_empty(), "Check changes first");
                    self.commit_intent = Some(browser::CommitIntent {
                        message: queued_message.unwrap_or(message),
                        paths: if row.is_some() {
                            targets.into_iter().collect()
                        } else {
                            self.checked.clone()
                        },
                        from_checks: row.is_none(),
                    });
                }
                if matches!(command, Commit | Stage | Stash | Discard)
                    && ((row.is_some() && visible_changes.is_none())
                        || !self.settings.unversioned
                        || selection
                            .iter()
                            .any(|entry| entry.omitted_children.is_some()))
                    && selection
                        .iter()
                        .any(|entry| entry.directory && entry.state == State::Unversioned)
                {
                    if !self.settings.unversioned || (row.is_some() && visible_changes.is_none()) {
                        for entry in &mut selection {
                            entry.omitted_children = None;
                        }
                    }
                    self.pending_action = Some(command);
                    self.rename_selection = selection.clone();
                    self.run(Operation::ExpandSelection, selection, window, cx);
                } else {
                    self.review_selection(command, selection, Vec::new(), window, cx)?;
                }
            }
            Update => self.run(
                Operation::Update {
                    revision: Revision::Head,
                    include_externals: false,
                    approved: None,
                },
                vec![],
                window,
                cx,
            ),
            UpdateTo => self.run(
                Operation::PreviewUpdate {
                    revision: number()?,
                },
                vec![],
                window,
                cx,
            ),
            UpdateOptions => {
                let form = Form::new("Update Working Copy", "Continue")
                    .detail(format!(
                        "{}\nHEAD keeps local edits. A number backs up and discards local versioned changes.\nExternals require HEAD and use separate sign-in prompts.",
                        self.root.path.display()
                    ))
                    .field("Revision", "HEAD")
                    .check("Include externals", false);
                self.ask(form, window, cx, move |this, mut answers, window, cx| {
                    let revision = revision(answers.text("Revision"))?;
                    let include_externals = answers.checked("Include externals");
                    ensure!(
                        !include_externals || revision == Revision::Head,
                        "Choose HEAD or clear Include externals."
                    );
                    let operation = match revision {
                        Revision::Number(revision) => Operation::PreviewUpdate { revision },
                        _ => Operation::Update {
                            revision,
                            include_externals,
                            approved: None,
                        },
                    };
                    this.run(operation, vec![], window, cx);
                    Ok(())
                });
            }
            Restore | RestoreBefore => {
                let path = path()?;
                let revision = number()? - i32::from(command == RestoreBefore);
                ensure!(revision >= 1, "No earlier revision");
                self.run(
                    Operation::PreviewRestore { path, revision },
                    vec![],
                    window,
                    cx,
                );
            }
            ShowUnlocked => {
                if self.lock_files.take().is_some() {
                    self.rebuild(cx);
                } else {
                    self.load_lock_files(window, cx);
                }
            }
            UnlockUnchanged => {
                let dirty = self
                    .dirty_buffers(cx)
                    .into_iter()
                    .filter_map(|(_, _, path)| self.root.map(&path))
                    .map(|path| svn::path_key(&path))
                    .collect::<std::collections::BTreeSet<_>>();
                let unchanged = repo
                    .locks
                    .values()
                    .filter(|entry| {
                        entry.lock_state() == LockState::Here
                            && entry.state == State::Normal
                            && !entry.changed()
                            && lock_review::selectable(entry)
                            && !dirty.contains(&svn::path_key(&entry.path))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                ensure!(
                    !unchanged.is_empty(),
                    "No unchanged files locked here. Files with unsaved edits are excluded."
                );
                self.lock_dialog(UnlockUnchanged, unchanged, window, cx)?;
            }
            Lock | Unlock | Break if grouped && !targets.is_empty() => {
                let visible = row
                    .as_ref()
                    .and_then(|row| row.visible_lock_files.as_deref());
                let paths = visible.map_or(targets, <[PathBuf]>::to_vec);
                ensure!(!paths.is_empty(), "No versioned files in this selection");
                self.pending_action = Some(command);
                self.run(
                    Operation::LockTargets {
                        paths,
                        changes_only: visible.is_some(),
                    },
                    vec![],
                    window,
                    cx,
                );
            }
            Lock | Unlock | Break | CheckLock | Properties | EditProperty | CheckForEdit => {
                if self.page == Page::Locks && matches!(command, Unlock | Break) && row.is_none() {
                    let entries = self.selected_locks(command == Break, cx);
                    self.lock_dialog(command, entries, window, cx)?;
                } else if matches!(command, Lock | Unlock) && row.is_none() {
                    let paths = selection
                        .into_iter()
                        .filter(|entry| entry.versioned && !entry.directory)
                        .map(|entry| entry.path)
                        .collect::<Vec<_>>();
                    ensure!(!paths.is_empty(), "Select versioned files first");
                    self.pending_action = Some(command);
                    self.run(
                        Operation::LockTargets {
                            paths,
                            changes_only: true,
                        },
                        vec![],
                        window,
                        cx,
                    );
                } else {
                    let path = path()?;
                    self.pending_action = Some(command);
                    self.run(
                        Operation::Inspect {
                            path,
                            remote: matches!(command, CheckLock | Unlock | Break),
                        },
                        vec![],
                        window,
                        cx,
                    );
                }
            }
            GlobalIgnores => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |_, cx| edit_global_ignores(window, cx));
                }
            }
            FolderIgnores => {
                let path = if row.is_some() {
                    path()?
                } else {
                    self.root.path.clone()
                };
                self.pending_action = Some(command);
                self.run(
                    Operation::Inspect {
                        path,
                        remote: false,
                    },
                    vec![],
                    window,
                    cx,
                );
            }
            Ignore | IgnoreExtension => {
                let item = row.as_ref();
                let directory = item
                    .and_then(|item| {
                        item.path.as_ref().and_then(|path| {
                            if item.directory
                                && item.entry.as_ref().is_none_or(|entry| entry.versioned)
                            {
                                Some(path.clone())
                            } else {
                                path.parent().map(Path::to_path_buf)
                            }
                        })
                    })
                    .unwrap_or_else(|| self.root.path.clone());
                let name = if command == IgnoreExtension {
                    let path = path()?;
                    let extension = path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .filter(|value| !value.is_empty())
                        .context("Select a file with an extension")?;
                    format!("*.{}", extension.replace('[', "[[]"))
                } else if item.is_some_and(|item| {
                    !item.directory || item.entry.as_ref().is_some_and(|entry| !entry.versioned)
                }) {
                    path()?
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .replace('[', "[[]")
                } else {
                    String::new()
                };
                self.ask(
                    Form::new("Add Ignore Pattern", "Preview")
                        .field("Folder", directory.display().to_string())
                        .field("Pattern", name)
                        .check(
                            "Include subfolders",
                            self.previous_options(cx).ignore_descendants,
                        ),
                    window,
                    cx,
                    |this, mut answer, window, cx| {
                        this.run(
                            Operation::Ignore {
                                directory: answer.text("Folder").into(),
                                pattern: answer.text("Pattern"),
                                recursive: answer.checked("Include subfolders"),
                                preview: true,
                            },
                            vec![],
                            window,
                            cx,
                        );
                        Ok(())
                    },
                );
            }
            Cleanup => {
                let path = paths::data_dir().join("svn/cleanup.json");
                let options =
                    cx.background_spawn(async move { load_preferences::<svn::Cleanup>(&path) });
                cx.spawn_in(window, async move |this, cx| {
                    let options = options.await;
                    this.update_in(cx, |this, window, cx| {
                        if !this.active {
                            return;
                        }
                        match options {
                            Ok(previous) => this.confirm_cleanup(previous, window, cx),
                            Err(error) => this.message(
                                true,
                                format!("Could not load cleanup options. {error:#}"),
                                cx,
                            ),
                        }
                    })
                    .log_err();
                })
                .detach();
            }
            Branch => {
                let info = &repo.snapshot.info;
                let previous = self.previous_options(cx);
                let source = info.url.clone();
                let form = Form::new("Create Branch", "Commit Branch")
                    .detail(format!(
                        "Source URL · {source}\nThis creates a commit on the server."
                    ))
                    .field(
                        "Destination URL",
                        previous
                            .branch_parent
                            .unwrap_or_else(|| format!("{}/branches/", info.repository_root)),
                    )
                    .field(
                        "Revision",
                        previous
                            .branch_revision
                            .map(|number| number.to_string())
                            .unwrap_or_else(|| "HEAD".into()),
                    )
                    .field("Message", "")
                    .check(
                        "Check out the new branch",
                        previous.checkout_branch.unwrap_or(true),
                    );
                self.ask(form, window, cx, move |this, mut answer, window, cx| {
                    let operation = Operation::Branch {
                        source,
                        destination: answer.text("Destination URL"),
                        revision: revision(answer.text("Revision"))?,
                        message: answer.text("Message"),
                    };
                    this.branch_checkout = answer.checked("Check out the new branch");
                    this.run(operation, vec![], window, cx);
                    Ok(())
                });
            }
            Merge => {
                self.ask(
                    Form::new("Merge into Working Copy", "Preview Merge")
                        .detail(repo.snapshot.info.url.clone())
                        .field(
                            "Source URL",
                            self.previous_options(cx).merge_source.unwrap_or_default(),
                        ),
                    window,
                    cx,
                    |this, mut answer, window, cx| {
                        this.run(
                            Operation::PreviewMerge {
                                source: answer.text("Source URL"),
                            },
                            vec![],
                            window,
                            cx,
                        );
                        Ok(())
                    },
                );
            }

            Stashes => self.change_page(Page::Stashes, window, cx),
            StashImport => {
                let form = Form::new("Import Stash", "Import")
                    .detail("Choose an exported SVN stash folder or a HareSVN folder containing stash.json.")
                    .field("Folder", "");
                self.ask(form, window, cx, |this, mut answer, window, cx| {
                    let action = StashAction::Import {
                        source: answer.text("Folder").into(),
                    };
                    this.run(Operation::Stash(action), vec![], window, cx);
                    Ok(())
                });
            }
            StashApply | StashRename | StashExport | StashDelete | StashCompare | StashMark
            | StashCompareWith => {
                let selected = row.as_ref().context("Select a stash")?;
                let id = selected.stash_id().context("Missing stash ID")?.to_owned();
                let summary = self
                    .stashes
                    .iter()
                    .find(|stash| stash.id == id)
                    .context("Refresh stashes")?;
                let detail = format!(
                    "{}\n{} paths · r{}\n{}",
                    summary.message,
                    summary.items.len(),
                    summary.revision,
                    id
                );
                match command {
                    StashMark => {
                        self.compare_stash = Some(id);
                        self.message(
                            false,
                            "Choose a file in another stash to compare.".into(),
                            cx,
                        );
                    }
                    StashCompare | StashCompareWith => {
                        let Kind::Stashed(_, path) = &selected.kind else {
                            bail!("Choose a stashed file")
                        };
                        let other_id = if command == StashCompareWith {
                            Some(
                                self.compare_stash
                                    .clone()
                                    .filter(|other| other != &id)
                                    .context("Mark another stash first")?,
                            )
                        } else {
                            None
                        };
                        self.compare(
                            Comparison::Stash {
                                id,
                                path: path.clone(),
                                working: command == StashCompare,
                                other_id,
                            },
                            window,
                            cx,
                        );
                    }
                    StashDelete => self.confirm(
                        "Move Stash to Recycle Bin?",
                        "Delete",
                        detail,
                        Operation::Stash(StashAction::Delete { id }),
                        vec![],
                        window,
                        cx,
                    ),
                    StashApply => {
                        let paths = if self.tree.stash_selection.as_ref() == Some(&id)
                            && !self.stash_checked.is_empty()
                        {
                            self.stash_checked.iter().cloned().collect::<Vec<_>>()
                        } else if let Kind::Stashed(_, path) | Kind::Folder(Group::Stash(_), path) =
                            &selected.kind
                        {
                            let targets = summary.selection_for(path, selected.directory);
                            ensure!(
                                !targets.is_empty(),
                                "Refresh stashes before applying changes"
                            );
                            targets.into_iter().collect()
                        } else {
                            vec![]
                        };
                        let mut copy_sources = summary.copy_sources.clone();
                        if !paths.is_empty() {
                            let selected = paths.iter().collect::<std::collections::BTreeSet<_>>();
                            copy_sources.retain(|path, _| selected.contains(path));
                        }
                        let mut detail = detail;
                        if !copy_sources.is_empty() {
                            detail.push_str("\n\nZed will contact this repository to restore copy history. Copied folders include all descendants.");
                            for (destination, source) in &copy_sources {
                                detail.push_str(&format!(
                                    "\n^/{}@{} → {}",
                                    source.repository_path,
                                    source.revision,
                                    destination.display()
                                ));
                            }
                        }
                        let mut form = if paths.is_empty() {
                            Form::new("Apply Entire Stash", "Apply").detail(detail)
                        } else {
                            Form::new("Apply Selected Paths", "Apply").detail(format!(
                                "{detail}\n\n{}",
                                paths
                                    .iter()
                                    .map(|path| if path.as_os_str().is_empty() {
                                        ".".to_owned()
                                    } else {
                                        path.display().to_string()
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            ))
                        };
                        let entire = summary.manual
                            && (paths.is_empty() || paths.len() == summary.items.len());
                        if entire {
                            let previous = self.previous_options(cx).remove_stash;
                            form = form
                                .check(REMOVE_STASH, previous.unwrap_or(true))
                                .check(REMEMBER_CHOICE, previous.is_some());
                        }
                        self.ask(form, window, cx, move |this, answers, window, cx| {
                            let remove_after = entire && answers.checked(REMOVE_STASH);
                            if entire {
                                this.remember_option(
                                    |previous| {
                                        previous.remove_stash = answers
                                            .checked(REMEMBER_CHOICE)
                                            .then_some(remove_after);
                                    },
                                    cx,
                                );
                            }
                            this.run(
                                Operation::Stash(StashAction::Apply {
                                    id,
                                    paths,
                                    copy_sources,
                                    remove_after,
                                }),
                                vec![],
                                window,
                                cx,
                            );
                            Ok(())
                        });
                    }
                    StashRename => self.ask(
                        Form::new("Rename Stash", "Rename")
                            .field("Message", summary.message.clone()),
                        window,
                        cx,
                        move |this, mut answer, window, cx| {
                            this.run(
                                Operation::Stash(StashAction::Rename {
                                    id,
                                    message: answer.text("Message"),
                                }),
                                vec![],
                                window,
                                cx,
                            );
                            Ok(())
                        },
                    ),
                    StashExport => self.ask(
                        Form::new("Export Stash", "Export")
                            .detail(detail)
                            .field("New folder", ""),
                        window,
                        cx,
                        move |this, mut answer, window, cx| {
                            this.run(
                                Operation::Stash(StashAction::Export {
                                    id,
                                    destination: answer.text("New folder").into(),
                                }),
                                vec![],
                                window,
                                cx,
                            );
                            Ok(())
                        },
                    ),
                    _ => bail!("Invalid stash action"),
                }
            }
            Open | JumpToSource(_) | Reveal | OpenExternal => {
                let path = path()?;
                let root = self.root.path.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let checked = cx
                        .background_spawn(async move {
                            let path = svn::target_path(&root, &path)?;
                            ensure!(path.try_exists()?, "The current local file is missing");
                            if matches!(command, JumpToSource(_)) {
                                ensure!(path.is_file(), "No local source file at this path");
                            }
                            anyhow::Ok((path.is_dir(), path))
                        })
                        .await;
                    let task = this
                        .update_in(cx, |this, window, cx| match checked {
                            Ok((directory, path)) if command == Reveal || directory => {
                                cx.reveal_path(&path);
                                None
                            }
                            Ok((_, path)) if command == OpenExternal => {
                                this.ask(
                                    Form::new("Open with Default App?", "Open")
                                        .detail(format!("{}\nWindows may run this file as a program or script. Open it only if you trust its contents.",path.display())),
                                    window, cx,
                                    move |this, _, _, cx| {
                                        let path = svn::target_path(&this.root.path, &path)?;
                                        ensure!(path.is_file(), "The file no longer exists");
                                        cx.open_with_system(&path);
                                        Ok(())
                                    }
                                );
                                None
                            }
                            Ok((_, path)) => this.workspace.upgrade().map(|workspace| {
                                workspace.update(cx, |workspace, cx| {
                                    workspace.open_abs_path(path, Default::default(), window, cx)
                                })
                            }),
                            Err(error) => {
                                this.message(true, format!("{error:#}"), cx);
                                None
                            }
                        })
                        .ok()
                        .flatten();
                    let Some(task) = task else { return };
                    match task.await {
                        Ok(item) => {
                            if let JumpToSource(Some(line)) = command
                                && let Some(editor) = item.downcast::<editor::Editor>()
                            {
                                editor.update_in(cx, |editor, window, cx| {
                                    editor.go_to_singleton_buffer_point(language::Point::new(line, 0), window, cx);
                                }).log_err();
                            }
                        }
                        Err(error) => {
                            this.update(cx, |this, cx| this.message(true, format!("{error:#}"), cx))
                                .log_err();
                        }
                    }
                })
                .detach();
            }
            CopyUrl => {
                let item = row.as_ref().context("Select a versioned file")?;
                let url = if let Kind::Historical(_, path) = &item.kind {
                    svn::repository_url(&repo.snapshot.info.repository_root, &path.path)?
                } else {
                    let entry = item
                        .entry
                        .as_ref()
                        .filter(|entry| entry.versioned && !entry.external)
                        .context("Select a versioned file")?;
                    svn::repository_url(&entry.repository_root, &entry.repository_path)?
                };
                cx.write_to_clipboard(ClipboardItem::new_string(url));
            }
            CopyName | CopyPath | CopyRelative => {
                let paths = if targets.is_empty() {
                    vec![path()?]
                } else {
                    targets
                };
                let text = paths
                    .into_iter()
                    .map(|path| {
                        let value = match command {
                            CopyName => PathBuf::from(path.file_name().unwrap_or(path.as_os_str())),
                            CopyRelative => svn::relative_path(&self.root.path, &path)?,
                            _ => path,
                        };
                        Ok(value.display().to_string())
                    })
                    .collect::<Result<Vec<_>>>()?
                    .join("\r\n");
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            ShowChanges => self.reveal_change(path()?, window, cx),
            Messages => {
                let detail = self
                    .messages
                    .iter()
                    .rev()
                    .map(|(error, message)| {
                        format!("{}{}", if *error { "Error · " } else { "" }, message)
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.show_details("SVN Operations", detail, window, cx);
            }
            History => {
                ensure!(
                    !self.message_history.is_empty(),
                    "No previous commit messages"
                );
                let history = self.message_history.clone();
                let detail = history
                    .iter()
                    .enumerate()
                    .map(|(index, message)| format!("{}. {}", index + 1, message))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.ask(
                    Form::new("Commit Message History", "Use Message")
                        .detail(detail)
                        .field("Message number", "1"),
                    window,
                    cx,
                    move |this, mut answer, window, cx| {
                        let number = answer.text("Message number").parse::<usize>()?;
                        let message = number
                            .checked_sub(1)
                            .and_then(|index| history.get(index))
                            .context("Enter a valid message number")?;
                        this.commit.update(cx, |editor, cx| {
                            editor.set_text(message.clone(), window, cx)
                        });
                        Ok(())
                    },
                );
            }
            ChangeName => self.ask(
                Form::new("Working Copy Display Name", "Save")
                    .field("Display name", self.display_name.clone()),
                window,
                cx,
                |this, mut answer, _, cx| {
                    this.display_name = answer.text("Display name").trim().to_owned();
                    this.persist_draft(cx);
                    cx.notify();
                    Ok(())
                },
            ),
            ToggleScope => {
                self.scoped = !self.scoped;
                if self.scoped {
                    self.checked.retain(|path| {
                        self.root.folders.iter().any(|folder| {
                            path.starts_with(
                                folder.canonical.as_deref().unwrap_or(&folder.directory),
                            )
                        })
                    });
                }
                self.persist_draft(cx);
                self.rebuild(cx);
            }
            ToggleFlat => {
                self.tree.flat = !self.tree.flat;
                self.persist_draft(cx);
                self.rebuild(cx);
            }
            ToggleLocks => {
                self.settings.show_locks = !self.settings.show_locks;
                self.persist_draft(cx);
                self.rebuild(cx);
            }
            ToggleUnversioned => {
                self.settings.unversioned = !self.settings.unversioned;
                self.persist_draft(cx);
                self.refresh(false, window, cx);
            }
            SelectVersioned => {
                self.checked.clear();
                self.select_all(true, cx);
            }
            Auth => {
                self.ask(
                    Form::new("SVN Sign In", "Use for Session")
                        .detail(format!(
                            "{}\nCredentials stay in memory for this working copy.",
                            repo.snapshot.info.url
                        ))
                        .field("Username", "")
                        .secret(),
                    window,
                    cx,
                    |this, mut answer, window, cx| {
                        let identity = this
                            .repository
                            .read(cx)
                            .identity()
                            .context("Refresh the working copy before signing in")?;
                        this.credentials = Some((
                            identity,
                            Credentials {
                                username: answer.text("Username"),
                                password: answer.text("Password"),
                            },
                        ));
                        this.refresh(true, window, cx);
                        Ok(())
                    },
                );
            }
            ForgetAuth => {
                self.credentials = None;
                self.message(false, "Session credentials removed".into(), cx);
            }
            Checkout => self
                .workspace
                .upgrade()
                .context("Workspace closed")?
                .update(cx, |workspace, cx| checkout(workspace, window, cx)),
            Undo => {
                let requested = row.as_ref().and_then(|row| row.path.as_deref());
                let change = self.undo_for(requested).context("No change to restore")?;
                self.confirm(
                    "Restore Reverted Hunk?",
                    "Restore",
                    change.path.display().to_string(),
                    Operation::UndoHunk {
                        path: change.path.clone(),
                        expected: change.expected.clone(),
                        restore: change.restore.clone(),
                    },
                    vec![],
                    window,
                    cx,
                );
            }
        }
        Ok(())
    }

    pub fn review_expanded(
        &mut self,
        command: Command,
        mut selection: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let original = std::mem::take(&mut self.rename_selection)
            .into_iter()
            .map(|entry| entry.path)
            .collect::<std::collections::BTreeSet<_>>();
        let excluded = self.exclusions()?;
        let mut skipped = Vec::new();
        selection.retain(|entry| {
            let keep = original.contains(&entry.path)
                || !excluded.is_match(
                    entry
                        .path
                        .strip_prefix(&self.root.path)
                        .unwrap_or(&entry.path),
                );
            if !keep && command == Command::Stash {
                skipped.push(entry.path.clone());
            }
            keep
        });
        self.review_selection(command, selection, skipped, window, cx)
    }

    fn review_selection(
        &mut self,
        command: Command,
        selection: Vec<Entry>,
        mut skipped: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        use Command::*;
        match command {
            Commit | Stage => {
                ensure!(!selection.is_empty(), "Check changes first");
                if command == Commit {
                    ensure!(
                        !self.commit.read(cx).text(cx).trim().is_empty(),
                        "Enter a commit message"
                    );
                    for entry in &selection {
                        ensure!(
                            entry.conflict.is_none()
                                && !matches!(
                                    entry.state,
                                    State::Conflicted
                                        | State::Obstructed
                                        | State::Incomplete
                                        | State::Ignored
                                        | State::External
                                )
                                && !entry.external
                                && !entry.switched,
                            "Resolve or exclude {}",
                            entry.path.display()
                        );
                        ensure!(
                            !entry.incoming.changed(),
                            "Update {} before committing.",
                            entry.path.display()
                        );
                        ensure!(
                            !matches!(
                                entry.lock_state(),
                                LockState::Elsewhere | LockState::Stolen | LockState::Broken
                            ),
                            "Check the lock on {} before committing.",
                            entry.path.display()
                        );
                    }
                }
                let from = selection.iter().any(Entry::is_move_source);
                let to = selection.iter().any(Entry::is_move_destination);
                let mut candidates = selection.clone();
                if command == Stage && (from || to) {
                    let excluded = self.exclusions()?;
                    let selected = selection
                        .iter()
                        .map(|entry| &entry.path)
                        .collect::<std::collections::BTreeSet<_>>();
                    candidates.extend(
                        self.repository
                            .read(cx)
                            .snapshot
                            .entries
                            .iter()
                            .filter(|entry| {
                                (entry.is_move_source() || entry.is_move_destination())
                                    && !selected.contains(&entry.path)
                                    && !excluded.is_match(
                                        entry
                                            .path
                                            .strip_prefix(&self.root.path)
                                            .unwrap_or(&entry.path),
                                    )
                            })
                            .cloned(),
                    );
                }
                self.pending_action = Some(command);
                if candidates.iter().any(Entry::is_move_source)
                    && candidates.iter().any(Entry::is_move_destination)
                {
                    self.rename_selection = selection;
                    self.run(
                        Operation::RenameCandidates {
                            staging: command == Stage,
                        },
                        candidates,
                        window,
                        cx,
                    );
                } else {
                    self.rename_selection = selection;
                    self.review_renames(vec![], window, cx);
                }
            }
            Unstage | UnstageAll | Delete | Discard | Stash | Changelist | Rename | Resolve(_) => {
                let mut selection = selection;
                let mut warning = String::new();
                if matches!(command, Unstage | UnstageAll) {
                    selection.retain(Entry::can_unstage);
                    ensure!(
                        !selection.is_empty(),
                        "No scheduled changes to unstage in this selection"
                    );
                    if command == UnstageAll {
                        warning.push_str("This includes scheduled changes outside the current filter and project scope.\n\n");
                    }
                }
                if command == Stash {
                    let conflicts = self
                        .repository
                        .read(cx)
                        .snapshot
                        .entries
                        .iter()
                        .chain(&selection)
                        .filter(|entry| {
                            entry.conflict.is_some() || entry.state == State::Conflicted
                        })
                        .map(|entry| entry.path.clone())
                        .collect::<std::collections::BTreeSet<_>>();
                    if !conflicts.is_empty() {
                        selection.retain(|entry| {
                            let skip = entry.path.ancestors().any(|path| conflicts.contains(path))
                                || entry.partner().is_some_and(|partner| {
                                    partner.ancestors().any(|path| conflicts.contains(path))
                                });
                            if skip {
                                skipped.push(entry.path.clone());
                            }
                            !skip
                        });
                    }
                    if !skipped.is_empty() {
                        warning.push_str(&format!(
                            "Excluded {}\n",
                            count_label(skipped.len(), "path")
                        ));
                        for path in skipped {
                            let relative = path.strip_prefix(&self.root.path).unwrap_or(&path);
                            warning.push_str(&format!(
                                "{}\n",
                                if relative.as_os_str().is_empty() {
                                    ".".into()
                                } else {
                                    relative.display().to_string()
                                }
                            ));
                        }
                        if selection.is_empty() {
                            self.show_details("No Changes to Stash", warning, window, cx);
                            return Ok(());
                        }
                        warning.push('\n');
                    }
                    if selection.iter().any(|entry| {
                        entry.copied || entry.partner().is_some() || entry.state == State::Replaced
                    }) {
                        self.pending_stash = Some((selection.clone(), warning));
                        self.run(
                            Operation::Stash(StashAction::Preview),
                            selection,
                            window,
                            cx,
                        );
                        return Ok(());
                    }
                }
                self.confirm_selection(command, selection, warning, window, cx)?;
            }
            _ => bail!("Unexpected selection"),
        }
        Ok(())
    }

    pub(super) fn confirm_selection(
        &mut self,
        command: Command,
        selection: Vec<Entry>,
        mut warning: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        use Command::*;
        ensure!(!selection.is_empty(), "Select one or more paths");
        if matches!(command, Stash | Discard)
            && selection.iter().any(|entry| entry.state == State::Replaced)
        {
            warning.push_str("Replacements are restored as file and property edits.\n\n");
        }
        let detail = format!("{warning}{}", selected_detail(&self.root.path, &selection));
        let mut form = match command {
            Unstage | UnstageAll => Form::new("Cancel SVN Scheduling", "Unstage")
                .detail(format!("Keep working files on disk.\n{detail}")),
            Delete => Form::new("Schedule Deletion", "Delete").detail(format!(
                "This removes the selected versioned paths from disk.\n{detail}"
            )),
            Discard => Form::new("Discard Changes", "Discard").detail(format!(
                "Save a backup stash before discarding these changes.\n{detail}"
            )),
            Stash => Form::new("Stash Changes", "Stash")
                .detail(detail)
                .field("Message", self.commit.read(cx).text(cx)),
            Rename => Form::new("Rename", "Rename").detail(detail).field(
                "Name",
                selection
                    .first()
                    .context("Select an item")?
                    .path
                    .file_name()
                    .context("Missing name")?
                    .to_string_lossy(),
            ),
            Changelist => Form::new("Set Changelist", "Apply")
                .detail(detail)
                .field("Name (blank to remove)", ""),
            Resolve(choice) => {
                ensure!(
                    choice == Resolution::Working || selection.iter().all(Entry::can_resolve_side),
                    "Mine and Theirs require text-only conflicts."
                );
                Form::new("Resolve Conflict", "Resolve").detail(format!(
                    "Resolve using {choice:?} after saving a backup.\n{detail}"
                ))
            }
            _ => bail!("Invalid selection"),
        };
        let count = selection
            .iter()
            .filter(|entry| entry.local_lock.is_some())
            .count();
        let release = format!(
            "Verify and release {} held by this working copy",
            count_label(count, "lock")
        );
        let offer_release = count > 0 && matches!(command, Stash | Discard);
        if offer_release {
            let options = self.previous_options(cx);
            let previous = if command == Stash {
                options.unlock_stash
            } else {
                options.unlock_discard
            };
            form = form
                .check(release.clone(), previous.unwrap_or(command == Discard))
                .check(REMEMBER_CHOICE, previous.is_some());
        }
        self.ask(form, window, cx, move |this, mut answers, window, cx| {
            let unlock = offer_release && answers.checked(&release);
            if offer_release {
                this.remember_option(
                    |previous| {
                        let preference = answers.checked(REMEMBER_CHOICE).then_some(unlock);
                        if command == Stash {
                            previous.unlock_stash = preference;
                        } else {
                            previous.unlock_discard = preference;
                        }
                    },
                    cx,
                );
            }
            let operation = match command {
                Unstage | UnstageAll => Operation::Unstage,
                Delete => Operation::Delete,
                Discard => Operation::Revert { unlock },
                Stash => Operation::Stash(StashAction::Create {
                    message: answers.text("Message"),
                    unlock,
                }),
                Changelist => {
                    let name = answers.text("Name (blank to remove)");
                    Operation::Changelist {
                        name: (!name.trim().is_empty()).then_some(name),
                    }
                }
                Rename => Operation::Rename {
                    name: answers.text("Name"),
                },
                Resolve(choice) => Operation::Resolve(choice),
                _ => bail!("Invalid operation"),
            };
            this.run(operation, selection, window, cx);
            Ok(())
        });
        Ok(())
    }

    fn show_details(
        &mut self,
        title: &'static str,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask(
            Form::new(title, "Close").detail(text),
            window,
            cx,
            |_, _, _, _| Ok(()),
        );
    }

    pub fn confirm(
        &mut self,
        title: &'static str,
        button: &'static str,
        detail: String,
        operation: Operation,
        selection: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask(
            Form::new(title, button).detail(detail),
            window,
            cx,
            move |this, _, window, cx| {
                this.run(operation, selection, window, cx);
                Ok(())
            },
        );
    }

    fn commit_review_reason(
        &self,
        intent: &browser::CommitIntent,
        selection: &[Entry],
        pairs: &[RenamePair],
        cx: &App,
    ) -> Option<&'static str> {
        if !pairs.is_empty() {
            return Some("Review possible moves before committing.");
        }
        if self.commit.read(cx).text(cx) != intent.message {
            return Some("The commit message changed while preparing the commit.");
        }
        if (intent.from_checks && intent.paths != self.checked)
            || selection.len() != intent.paths.len()
            || selection
                .iter()
                .any(|entry| !intent.paths.contains(&entry.path))
        {
            return Some("The commit targets differ from the original selection.");
        }
        let displayed = self
            .tree
            .rows
            .iter()
            .filter_map(|row| row.entry.as_ref().map(|entry| &entry.path))
            .collect::<std::collections::BTreeSet<_>>();
        if !self.panel_open
            || self.page != Page::Changes
            || selection
                .iter()
                .any(|entry| !displayed.contains(&entry.path))
        {
            return Some("Some commit targets are hidden in Changes.");
        }
        if self.repository.read(cx).remote_failure {
            return Some("The last server check failed.");
        }
        None
    }

    pub fn review_renames(
        &mut self,
        mut pairs: Vec<RenamePair>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let commit = self.pending_action.take() == Some(Command::Commit);
        let mut selection = std::mem::take(&mut self.rename_selection);
        let mut detail = selected_detail(&self.root.path, &selection);
        let mut form = if commit {
            let Some(intent) = self.commit_intent.take() else {
                self.message(
                    true,
                    "Commit selection expired. Retry the commit.".into(),
                    cx,
                );
                return;
            };
            if let Some(reason) = self.commit_review_reason(&intent, &selection, &pairs, cx) {
                detail = format!("{reason}\n\n{detail}");
            } else {
                self.run(
                    Operation::Commit(CommitOptions {
                        message: intent.message,
                        renames: Vec::new(),
                        keep_locks: self.settings.keep_locks,
                        update_after: self.settings.update_after_commit,
                    }),
                    selection,
                    window,
                    cx,
                );
                return;
            }
            Form::new("Commit Selected Changes", "Commit")
                .field("Message", self.commit.read(cx).text(cx))
                .check("Keep locks", self.settings.keep_locks)
                .check(
                    "Update after commit if safe",
                    self.settings.update_after_commit,
                )
        } else {
            Form::new("Schedule Selected Changes", "Schedule")
        };
        let mut additional = std::collections::BTreeMap::new();
        if !commit && !pairs.is_empty() {
            let selected = selection
                .iter()
                .map(|entry| &entry.path)
                .collect::<std::collections::BTreeSet<_>>();
            pairs.retain(|pair| {
                selected.contains(&pair.source) || selected.contains(&pair.destination)
            });
            let entries = &self.repository.read(cx).snapshot.entries;
            let excluded = match self.exclusions() {
                Ok(excluded) => excluded,
                Err(error) => {
                    self.message(true, error.to_string(), cx);
                    return;
                }
            };
            if entries.iter().any(|entry| {
                entry.omitted_children.is_some()
                    || (!self.settings.unversioned
                        && entry.directory
                        && entry.state == State::Unversioned)
                    || ((entry.is_move_source() || entry.is_move_destination())
                        && !selected.contains(&entry.path)
                        && excluded.is_match(
                            entry
                                .path
                                .strip_prefix(&self.root.path)
                                .unwrap_or(&entry.path),
                        ))
            }) {
                for pair in &mut pairs {
                    pair.recommended = false;
                }
            }
            for path in pairs
                .iter()
                .flat_map(|pair| [&pair.source, &pair.destination])
            {
                if !selected.contains(path)
                    && let Ok(index) = entries.binary_search_by(|entry| entry.path.cmp(path))
                    && let Some(entry) = entries.get(index)
                {
                    additional.insert(path.clone(), entry.clone());
                }
            }
            if !pairs.is_empty() && pairs.iter().all(|pair| pair.recommended && pair.exact()) {
                let endpoints = pairs
                    .iter()
                    .flat_map(|pair| [&pair.source, &pair.destination])
                    .collect::<std::collections::BTreeSet<_>>();
                if endpoints.len() == pairs.len() * 2
                    && selected.is_subset(&endpoints)
                    && endpoints.len() == selection.len() + additional.len()
                {
                    selection.extend(additional.into_values());
                    self.run(
                        Operation::StageExactMoves { renames: pairs },
                        selection,
                        window,
                        cx,
                    );
                    return;
                }
            }
            if !additional.is_empty() {
                detail.push_str("\n\nChecking a move also schedules its other path.");
            }
        }
        form = form.detail(detail);
        let options = pairs
            .into_iter()
            .map(|pair| {
                let from = pair
                    .source
                    .strip_prefix(&self.root.path)
                    .unwrap_or(&pair.source);
                let to = pair
                    .destination
                    .strip_prefix(&self.root.path)
                    .unwrap_or(&pair.destination);
                let reason = if pair.exact() {
                    "identical".to_string()
                } else if pair.similarity == 0 {
                    "same name only".to_string()
                } else if pair.same_name() {
                    format!("same name, {}% similar", pair.similarity)
                } else {
                    format!("{}% similar", pair.similarity)
                };
                (
                    format!(
                        "Record move {} → {} ({reason})",
                        from.display(),
                        to.display()
                    ),
                    pair,
                )
            })
            .collect::<Vec<_>>();
        for (label, pair) in &options {
            form = form.move_choice(label, pair);
        }
        self.ask(form, window, cx, move |this, mut answers, window, cx| {
            let renames = options
                .into_iter()
                .filter(|(label, _)| answers.checked(label))
                .map(|(_, pair)| pair)
                .collect::<Vec<_>>();
            for pair in &renames {
                for path in [&pair.source, &pair.destination] {
                    if let Some(entry) = additional.remove(path) {
                        selection.push(entry);
                    }
                }
            }
            let operation = if commit {
                let message = answers.text("Message");
                ensure!(!message.trim().is_empty(), "Enter a commit message");
                this.commit.update(cx, |editor, cx| {
                    editor.set_text(message.clone(), window, cx)
                });
                Operation::Commit(CommitOptions {
                    message,
                    renames,
                    keep_locks: answers.checked("Keep locks"),
                    update_after: answers.checked("Update after commit if safe"),
                })
            } else {
                Operation::Stage { renames }
            };
            this.run(operation, selection, window, cx);
            Ok(())
        });
    }

    pub fn review_ignore(
        &mut self,
        operation: Operation,
        preview: svn::IgnorePreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Operation::Ignore {
            directory,
            pattern,
            recursive,
            ..
        } = operation
        {
            let matches = preview
                .paths
                .iter()
                .map(|path| {
                    path.strip_prefix(&directory)
                        .unwrap_or(path)
                        .display()
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut detail = format!(
                "{}\n{}\nPattern “{pattern}”",
                directory.display(),
                if recursive {
                    "svn:global-ignores"
                } else {
                    "svn:ignore"
                }
            );
            if preview.truncated {
                detail.push_str(
                    "\nPartial preview. Stopped at 50 matches, 20,000 entries or 5 seconds.",
                );
            }
            if preview.skipped {
                detail.push_str(
                    "\nSome paths could not be inspected, or belong to a different working copy.",
                );
            }
            detail.push_str(&format!(
                "\nMatching unversioned paths ({})\n{matches}",
                preview.paths.len()
            ));
            self.confirm(
                "Add Ignore Pattern?",
                "Add",
                detail,
                Operation::Ignore {
                    directory,
                    pattern,
                    recursive,
                    preview: false,
                },
                vec![],
                window,
                cx,
            );
        }
    }

    pub fn review_merge(
        &mut self,
        plan: svn::MergePlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let detail = merge_detail(&self.root.path, &plan);
        self.confirm(
            "Apply Merge to Working Copy?",
            "Merge",
            detail,
            Operation::Merge(plan),
            vec![],
            window,
            cx,
        );
    }

    pub fn inspect_result(
        &mut self,
        entry: Entry,
        properties: Properties,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(command) = self.pending_action.take() else {
            return;
        };
        let state = entry.lock_state();
        let mut detail = entry.path.display().to_string();
        if entry.remote_checked {
            if let Some(lock) = entry.remote_lock.as_ref().or(entry.local_lock.as_ref()) {
                detail.push_str(&format!(
                    "\n{} {}\n{}\n{}",
                    lock_label(state),
                    lock.owner,
                    tree::format_time(lock.created_micros / 1000),
                    lock.comment
                ));
            } else {
                detail.push_str("\nUnlocked");
            }
            self.repository.update(cx, |repo, cx| {
                let locked = entry.local_lock.is_some() || entry.remote_lock.is_some();
                if locked {
                    repo.locks.insert(entry.path.clone(), entry.clone());
                    repo.unlocked_checks.remove(&entry.path);
                } else {
                    repo.locks.remove(&entry.path);
                    repo.unlocked_checks.insert(entry.path.clone(), true);
                }
                let entries = &mut repo.snapshot.entries;
                match entries.binary_search_by(|item| item.path.cmp(&entry.path)) {
                    Ok(index) => {
                        if let Some(item) = entries.get_mut(index) {
                            item.remote_lock = entry.remote_lock.clone();
                            item.local_lock = entry.local_lock.clone();
                            item.remote_checked = true;
                            item.invalid_local_lock = false;
                        }
                    }
                    Err(index) if locked => entries.insert(index, entry.clone()),
                    Err(_) => {}
                }
                repo.version += 1;
                cx.notify();
            });
        }
        match command {
            Command::FolderIgnores => {
                let expected = properties.get("svn:global-ignores").cloned();
                let Ok(value) = std::str::from_utf8(expected.as_deref().unwrap_or_default()) else {
                    self.message(
                        true,
                        "The svn:global-ignores property is not UTF-8.".into(),
                        cx,
                    );
                    return;
                };
                let patterns = value.lines().collect::<Vec<_>>().join("\n");
                let mut form = Form::new("Edit svn:global-ignores", "Apply")
                    .detail(format!(
                        "{detail}\nApplies to this folder and its descendants. \
                         Commit the folder to share these patterns. \
                         Enter one pattern per line. Spaces are part of the name. \
                         Press Ctrl+Enter to apply."
                    ))
                    .field("Patterns", patterns.clone());
                if expected.is_some() {
                    form = form.check("Remove this property", false);
                }
                self.ask(form, window, cx, move |this, mut answer, window, cx| {
                    let edited =
                        (!answer.checked("Remove this property")).then(|| answer.text("Patterns"));
                    if edited.as_deref() == Some(&patterns)
                        || (edited.is_none() && expected.is_none())
                    {
                        return Ok(());
                    }
                    let operation = Operation::EditFolderIgnores {
                        expected,
                        patterns: edited,
                    };
                    this.run(operation, vec![entry], window, cx);
                    Ok(())
                });
            }
            Command::Properties | Command::EditProperty => {
                for (name, value) in &properties {
                    detail.push_str(&format!("\n\n{name}\n{}", String::from_utf8_lossy(value)));
                }
                if command == Command::EditProperty {
                    self.ask(
                        Form::new("Edit SVN Property", "Apply")
                            .detail(detail)
                            .field("Property", "")
                            .field("Value", "")
                            .check("Remove this property", false),
                        window,
                        cx,
                        move |this, mut answer, window, cx| {
                            let name = answer.text("Property");
                            ensure!(!name.trim().is_empty(), "Enter a property name");
                            let value = (!answer.checked("Remove this property"))
                                .then(|| answer.text("Value").into_bytes());
                            let expected = properties.get(&name).cloned();
                            this.run(
                                Operation::SetProperty {
                                    name,
                                    expected,
                                    value,
                                },
                                vec![entry],
                                window,
                                cx,
                            );
                            Ok(())
                        },
                    );
                } else {
                    self.show_details("SVN Properties", detail, window, cx);
                }
            }
            Command::CheckLock => self.show_details("File Lock", detail, window, cx),
            Command::CheckForEdit => {
                if !self.active
                    || self.settings.lock_on_edit == settings::SvnLockOnEdit::Never
                    || entry.local_lock.is_some()
                    || !properties.contains_key("svn:needs-lock")
                    || self.active_path.as_ref() != Some(&entry.path)
                {
                    return;
                }
                if self.settings.lock_on_edit == settings::SvnLockOnEdit::Always {
                    self.run(
                        Operation::Lock {
                            comment: String::new(),
                        },
                        vec![entry],
                        window,
                        cx,
                    );
                } else if self.workspace.upgrade().is_some_and(|workspace| {
                    workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
                }) {
                    self.lock_prompted = false;
                } else if let Err(error) = self.lock_dialog(Command::Lock, vec![entry], window, cx)
                {
                    self.message(true, error.to_string(), cx);
                }
            }
            _ => {
                if let Err(error) = self.lock_dialog(command, vec![entry], window, cx) {
                    self.message(true, error.to_string(), cx);
                }
            }
        }
    }

    pub fn review_locks(
        &mut self,
        mut entries: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let command = self
            .pending_action
            .take()
            .context("Select a lock operation")?;
        if command == Command::ShowUnlocked {
            self.repository.update(cx, |repo, cx| {
                repo.unlocked_checks.clear();
                repo.locks = entries
                    .iter()
                    .filter(|entry| entry.remote_lock.is_some() || entry.local_lock.is_some())
                    .map(|entry| (entry.path.clone(), entry.clone()))
                    .collect();
                let mut new_locks = repo.locks.clone();
                for entry in &mut repo.snapshot.entries {
                    let lock = new_locks.remove(&entry.path);
                    entry.remote_lock = lock.as_ref().and_then(|item| item.remote_lock.clone());
                    entry.local_lock = lock.and_then(|item| item.local_lock);
                    entry.remote_checked = true;
                    entry.invalid_local_lock = false;
                }
                repo.snapshot.entries.extend(new_locks.into_values());
                repo.snapshot
                    .entries
                    .sort_by(|left, right| left.path.cmp(&right.path));
                repo.last_remote = Some(svn::now_millis());
                repo.remote_failure = false;
                repo.version += 1;
                cx.notify();
            });
            self.lock_files = Some(entries);
            self.rebuild(cx);
            return Ok(());
        }
        entries.retain(|entry| {
            entry.versioned
                && !entry.directory
                && entry.conflict.is_none()
                && !entry.external
                && !entry.switched
                && !entry.copied
                && matches!(entry.state, State::Normal | State::Modified | State::Merged)
                && match command {
                    Command::Lock => entry.lock_state() == LockState::Free,
                    Command::Unlock => entry.lock_state() == LockState::Here,
                    Command::Break => {
                        matches!(entry.lock_state(), LockState::Elsewhere | LockState::Stolen)
                    }
                    _ => false,
                }
        });
        ensure!(
            !entries.is_empty(),
            "No matching versioned files in this selection"
        );
        self.lock_dialog(command, entries, window, cx)
    }

    pub(super) fn lock_dialog(
        &mut self,
        command: Command,
        selection: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let mut detail = selected_detail(&self.root.path, &selection);
        ensure!(
            !selection.is_empty()
                && selection
                    .iter()
                    .all(|entry| entry.versioned && !entry.directory),
            "Select versioned files"
        );
        if command == Command::Lock {
            self.ask(
                Form::new("Lock Files", "Lock")
                    .detail(detail)
                    .field("Comment", ""),
                window,
                cx,
                move |this, mut answers, window, cx| {
                    this.run(
                        Operation::Lock {
                            comment: answers.text("Comment"),
                        },
                        selection,
                        window,
                        cx,
                    );
                    Ok(())
                },
            );
        } else {
            let mode = match command {
                Command::Unlock => UnlockMode::Here,
                Command::UnlockUnchanged => UnlockMode::Unchanged,
                Command::Break => UnlockMode::Break,
                _ => bail!("Select a lock operation"),
            };
            let force = mode == UnlockMode::Break;
            for entry in &selection {
                ensure!(
                    if force {
                        matches!(entry.lock_state(), LockState::Stolen | LockState::Elsewhere)
                    } else {
                        entry.lock_state() == LockState::Here
                    },
                    "Check locks and select {}.",
                    if force {
                        "a lock in another working copy"
                    } else {
                        "a lock held in this working copy"
                    }
                );
                let lock = entry.remote_lock.as_ref().context("Check locks first")?;
                detail.push_str(&format!(
                    "\n{} · {} · {} · {}",
                    entry
                        .path
                        .strip_prefix(&self.root.path)
                        .unwrap_or(&entry.path)
                        .display(),
                    lock.owner,
                    tree::format_time(lock.created_micros / 1000),
                    lock.comment
                ));
            }
            let form = if force {
                Form::new("Break Another Working Copy’s Lock?", "Break Lock").check(
                    "I understand this removes another working copy’s lock",
                    false,
                )
            } else if mode == UnlockMode::Unchanged {
                Form::new("Release Locks on Unchanged Files?", "Unlock")
            } else {
                Form::new("Release Locks?", "Unlock")
            };
            self.ask(
                form.detail(detail),
                window,
                cx,
                move |this, answer, window, cx| {
                    ensure!(
                        !force
                            || answer
                                .checked("I understand this removes another working copy’s lock"),
                        "Check the confirmation box to break a lock"
                    );
                    this.run(Operation::Unlock(mode), selection, window, cx);
                    Ok(())
                },
            );
        }
        Ok(())
    }

    pub fn check_edit_lock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active || self.repository.read(cx).job.is_some() || self.pending_command.is_some()
        {
            return;
        }
        if let Some(path) = self.pending_lock.take()
            && self.active_path.as_ref() == Some(&path)
            && self.settings.lock_on_edit != settings::SvnLockOnEdit::Never
        {
            self.lock_prompted = true;
            self.command(
                Command::CheckForEdit,
                Some(Row::path(path, None, false, 0, false)),
                window,
                cx,
            );
        }
    }

    pub fn watch_lock(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.project.read(cx);
        let buffer = project.buffer_store().read(cx).buffers().find(|buffer| {
            buffer
                .read(cx)
                .project_path(cx)
                .filter(|project_path| {
                    self.root
                        .folders
                        .iter()
                        .any(|folder| folder.id == project_path.worktree_id)
                })
                .and_then(|project_path| {
                    project
                        .worktree_store()
                        .read(cx)
                        .absolutize(&project_path, cx)
                })
                .and_then(|absolute| self.root.map(&absolute))
                .is_some_and(|mapped| mapped == path)
        });
        self.lock_subscription = buffer.map(|buffer| {
            cx.subscribe_in(&buffer, window, move |this, _, event, window, cx| {
                if this.active
                    && matches!(
                        event,
                        language::BufferEvent::Edited { .. } | language::BufferEvent::Reloaded
                    )
                {
                    this.schedule_gutter(false, window, cx);
                }
                if this.settings.lock_on_edit == settings::SvnLockOnEdit::Never {
                    return;
                }
                if matches!(
                    event,
                    language::BufferEvent::Edited {
                        source: language::BufferEditSource::User
                    }
                ) && this.active
                    && !this.lock_prompted
                    && this.active_path.as_ref() == Some(&path)
                {
                    this.pending_lock = Some(path.clone());
                    this.check_edit_lock(window, cx);
                }
            })
        });
    }
}

const RESET_IGNORES: &str = "Remove user override and use defaults";

pub(super) fn config_has_unsaved_edits(path: &Path, open: &[PathBuf]) -> Result<bool> {
    if open.is_empty() {
        return Ok(false);
    }
    let target = svn::path_key(&resolve_path(path)?);
    for file in open {
        if svn::path_key(file) == svn::path_key(path)
            || svn::path_key(&resolve_path(file)?) == target
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct GlobalIgnores {
    path: PathBuf,
    fingerprint: String,
    initial: String,
}

impl GlobalIgnores {
    fn form(reply: Reply) -> Result<(Self, Form)> {
        let Reply::GlobalIgnores {
            path,
            fingerprint,
            configured,
            effective,
        } = reply
        else {
            bail!("Missing SVN configuration")
        };
        let defaults = effective.join("\n");
        let initial = configured
            .as_deref()
            .map(|value| {
                value
                    .split_ascii_whitespace()
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|| defaults.clone());
        let origin = if configured.is_some() {
            "Editing your current override."
        } else {
            "Showing the effective defaults. Editing them creates a user override."
        };
        let mut details = format!(
            "{}\n\n{origin} Changes affect all working copies using this Subversion config. \
             Separate patterns with spaces or new lines. An empty override disables the default patterns.\n\n\
             Loaded {} patterns. Press Ctrl+Enter to save.",
            path.display(),
            initial.lines().count()
        );
        if configured.is_some() && initial != defaults {
            details.push_str(&format!(
                "\n\nEffective patterns in Subversion\n{}",
                effective.join(" ")
            ));
        }
        let mut form = Form::new("Edit Global Ignores (User)", "Save")
            .detail(details)
            .field("Patterns", initial.clone());
        if configured.is_some() {
            form = form.check(RESET_IGNORES, false);
        }
        Ok((
            Self {
                path,
                fingerprint,
                initial,
            },
            form,
        ))
    }

    fn dirty_paths(workspace: &Entity<Workspace>, cx: &App) -> Vec<PathBuf> {
        let mut paths = Browser::workspace_dirty_buffers(workspace, cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    fn saved(workspace: &Entity<Workspace>, cx: &mut App) {
        let repositories = cx
            .global::<Registry>()
            .repositories
            .values()
            .filter_map(WeakEntity::upgrade)
            .collect::<Vec<_>>();
        for repository in repositories {
            repository.update(cx, |repository, cx| {
                // A user config edit affects local status in every working copy,
                // but doesn't invalidate history, lock tokens or partial stashes.
                repository.invalidated = true;
                cx.notify();
            });
        }
        workspace.update(cx, |workspace, cx| {
            let id = workspace::notifications::NotificationId::unique::<Self>();
            workspace.show_toast(
                workspace::Toast::new(id, "Saved global-ignores").autohide(),
                cx,
            );
        });
    }
}

pub fn edit_global_ignores(window: &mut Window, cx: &mut Context<Workspace>) {
    let id = cx.entity_id();
    let storage = paths::data_dir().join("svn");
    let backend = match Backend::new(storage.clone()) {
        Ok(backend) => std::sync::Arc::new(backend),
        Err(error) => {
            drop(window.prompt(
                PromptLevel::Warning,
                "Cannot start SVN",
                Some(&format!("{error:#}")),
                &["Close"],
                cx,
            ));
            return;
        }
    };
    let read = execute(
        backend.clone(),
        Request::new(&storage, &storage, Operation::ReadGlobalIgnores),
        std::sync::Arc::default(),
        cx,
    );
    let handle = window.window_handle();
    cx.spawn(async move |workspace, cx| {
        let form = read.await.and_then(GlobalIgnores::form);
        let receiver = handle.update(cx, |_, window, cx| {
            match form {
                Ok((config, form)) => {
                    let receiver = workspace.update(cx, |workspace, cx| {
                        form.show(workspace, window, cx)
                    }).ok()?;
                    Some((config, receiver))
                }
                Err(error) => {
                    drop(window.prompt(
                        PromptLevel::Warning,
                        "Cannot read global-ignores",
                        Some(&format!("{error:#}")),
                        &["Close"],
                        cx,
                    ));
                    None
                }
            }
        });
        let Ok(Some((config, receiver))) = receiver else {
            return;
        };
        let Ok(mut answer) = receiver.await else {
            return;
        };
        let patterns = (!answer.checked(RESET_IGNORES)).then(|| answer.text("Patterns"));
        if patterns.as_deref() == Some(&config.initial) {
            return;
        }
        let Some(entity) = workspace.upgrade() else {
            return;
        };
        let open = cx.update(|cx| GlobalIgnores::dirty_paths(&entity, cx));
        let checked = cx.background_spawn(async move {
            ensure!(
                !config_has_unsaved_edits(&config.path, &open)?,
                "The Subversion config has unsaved edits. Save the file and reopen Edit Global Ignores."
            );
            anyhow::Ok(open)
        }).await;
        let write = cx.update(|cx| {
            ensure!(
                SvnSettings::get_global(cx).enabled
                    && checked? == GlobalIgnores::dirty_paths(&entity, cx),
                "Open files or settings changed. Review your edits and retry."
            );
            cx.global_mut::<Registry>().begin_write(id);
            let operation = Operation::WriteGlobalIgnores {
                fingerprint: config.fingerprint,
                patterns: patterns.clone(),
            };
            anyhow::Ok(execute(
                backend,
                Request::new(&storage, &storage, operation),
                std::sync::Arc::default(),
                cx,
            ))
        });
        let result = match write {
            Ok(write) => {
                let result = write.await;
                cx.update(|cx| cx.global_mut::<Registry>().end_write(id));
                result
            }
            Err(error) => Err(error),
        };
        let error = match result {
            Ok(Reply::Completed(_)) => {
                cx.update(|cx| GlobalIgnores::saved(&entity, cx));
                return;
            }
            Ok(_) => "Missing Subversion config save result".into(),
            Err(error) => format!("{error:#}"),
        };
        let prompt = handle.update(cx, |_, window, cx| {
            let buttons: &[&str] = if patterns.is_some() {
                &["Copy Patterns", "Close"]
            } else {
                &["Close"]
            };
            window.prompt(PromptLevel::Warning, "Cannot save global-ignores", Some(&error), buttons, cx)
        });
        if let Ok(prompt) = prompt
            && let Some(patterns) = patterns
            && matches!(prompt.await, Ok(0))
        {
            cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(patterns)));
        }
    })
    .detach();
}

pub(crate) fn checkout_destination(root: &Path, open: &[PathBuf]) -> Result<PathBuf> {
    svn::check_checkout_path(root)?;
    let destination = resolve_path(root).context("Cannot resolve checkout destination")?;
    let key = PathBuf::from(svn::path_key(&destination));
    for path in open {
        let actual = resolve_path(path).unwrap_or_else(|_| path.clone());
        ensure!(
            !Path::new(&svn::path_key(&actual)).starts_with(&key),
            "Save or close unsaved edits in {} before checking out here.",
            path.display()
        );
    }
    Ok(destination)
}

pub fn checkout(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    checkout_url(workspace, String::new(), window, cx);
}

fn load_preferences<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}

fn save_preferences(path: &Path, options: &impl serde::Serialize) -> Result<()> {
    use std::io::Write as _;
    let folder = path.parent().context("Missing SVN data directory")?;
    std::fs::create_dir_all(folder)?;
    let mut temporary = tempfile::NamedTempFile::new_in(folder)?;
    temporary.write_all(&serde_json::to_vec(options)?)?;
    temporary.persist(path)?;
    Ok(())
}

impl Browser {
    fn confirm_cleanup(
        &mut self,
        previous: svn::Cleanup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = Form::new("Clean Up Working Copy", "Clean Up")
            .detail(format!(
                "{}\nClose other SVN clients first. Server file locks are unaffected.",
                self.root.path.display()
            ))
            .check("Break working copy locks", previous.break_locks)
            .advanced()
            .check("Repair timestamps", previous.repair_timestamps)
            .check("Vacuum pristine copies", previous.vacuum)
            .check("Clear DAV cache", previous.clear_cache)
            .check("Include externals", previous.include_externals);
        self.ask(form, window, cx, |this, answers, window, cx| {
            let cleanup = svn::Cleanup {
                break_locks: answers.checked("Break working copy locks"),
                repair_timestamps: answers.checked("Repair timestamps"),
                clear_cache: answers.checked("Clear DAV cache"),
                vacuum: answers.checked("Vacuum pristine copies"),
                include_externals: answers.checked("Include externals"),
            };
            this.run(Operation::Cleanup(cleanup), vec![], window, cx);
            Ok(())
        });
    }

    pub(super) fn save_cleanup_options(&self, options: svn::Cleanup, cx: &mut Context<Self>) {
        let path = paths::data_dir().join("svn/cleanup.json");
        let save = cx.background_spawn(async move { save_preferences(&path, &options) });
        cx.spawn(async move |this, cx| {
            if let Err(error) = save.await {
                this.update(cx, |this, cx| {
                    this.message(
                        true,
                        format!("Cleanup complete. Could not save options. {error:#}"),
                        cx,
                    );
                })
                .log_err();
            }
        })
        .detach();
    }
}

#[test]
fn cleanup_preferences_are_shared_and_exclude_externals_initially() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("cleanup.json");
    let initial: svn::Cleanup = load_preferences(&file)?;
    assert!(
        initial.break_locks && initial.repair_timestamps && initial.vacuum && initial.clear_cache
    );
    assert!(!initial.include_externals);
    let previous = svn::Cleanup {
        break_locks: false,
        repair_timestamps: false,
        vacuum: false,
        clear_cache: false,
        include_externals: true,
    };
    save_preferences(&file, &previous)?;
    assert_eq!(load_preferences::<svn::Cleanup>(&file)?, previous);
    Ok(())
}

const REMEMBER_CHECKOUT: &str = "Remember URL, parent folder, revision and externals";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct CheckoutOptions {
    url: Option<String>,
    parent: String,
    revision: Option<i32>,
    include_externals: bool,
}

impl Default for CheckoutOptions {
    fn default() -> Self {
        Self {
            url: None,
            parent: String::new(),
            revision: None,
            include_externals: true,
        }
    }
}

impl CheckoutOptions {
    fn load(path: &Path) -> Result<Self> {
        let previous: Self = load_preferences(path)?;
        Ok(if previous.parent.is_empty() {
            Self::default()
        } else {
            previous
        })
    }

    fn destination_parent(&self) -> String {
        if self.parent.is_empty() {
            dirs::document_dir()
                .map(|folder| folder.display().to_string())
                .unwrap_or_default()
        } else {
            self.parent.clone()
        }
    }

    fn save(
        path: &Path,
        remembered: bool,
        url: &str,
        root: &Path,
        revision: Revision,
        include_externals: bool,
    ) -> Result<()> {
        let options = if remembered {
            Self {
                url: svn::history_url(url),
                revision: match revision {
                    Revision::Number(number) => Some(number),
                    _ => None,
                },
                include_externals,
                parent: root
                    .parent()
                    .context("Missing checkout parent")?
                    .join("")
                    .display()
                    .to_string(),
            }
        } else {
            Self::default()
        };
        save_preferences(path, &options)
    }
}

#[test]
fn checkout_preferences_are_optional_and_omit_credentials() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("checkout.json");
    let root = directory.path().join("copy");
    let url = "https://example.test/svn/repo";
    let initial = CheckoutOptions::load(&file)?;
    assert!(initial.include_externals);
    if let Some(documents) = dirs::document_dir() {
        assert_eq!(Path::new(&initial.destination_parent()), documents);
    }
    CheckoutOptions::save(&file, true, url, &root, Revision::Number(42), true)?;
    let stored = CheckoutOptions::load(&file)?;
    assert_eq!(stored.url.as_deref(), Some(url));
    assert_eq!(Path::new(&stored.parent), directory.path());
    assert_eq!(stored.revision, Some(42));
    assert!(stored.include_externals);
    for sensitive in [
        "https://user:secret@example.test/repo",
        "svn+ssh://user@example.test/repo",
        "https://example.test/repo?token=secret",
    ] {
        CheckoutOptions::save(&file, true, sensitive, &root, Revision::Head, false)?;
        assert!(CheckoutOptions::load(&file)?.url.is_none());
        assert!(!std::fs::read_to_string(&file)?.contains("secret"));
    }
    CheckoutOptions::save(&file, false, url, &root, Revision::Number(42), true)?;
    let cleared = CheckoutOptions::load(&file)?;
    assert!(
        cleared.url.is_none()
            && cleared.parent.is_empty()
            && cleared.revision.is_none()
            && cleared.include_externals
    );
    Ok(())
}

pub fn checkout_url(
    _: &mut Workspace,
    url: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if cx
        .global::<Registry>()
        .transfers
        .contains_key(&cx.entity_id())
    {
        drop(window.prompt(
            PromptLevel::Info,
            "An SVN transfer is still running.",
            Some("Wait for it to finish or use SVN: Cancel."),
            &["OK"],
            cx,
        ));
        return;
    }
    cx.spawn_in(window, async move |workspace, cx| {
        let file = paths::data_dir().join("svn/checkout.json");
        let previous = cx
            .background_spawn({
                let file = file.clone();
                async move { CheckoutOptions::load(&file) }
            })
            .await
            .log_err()
            .unwrap_or_default();
        let remembered = !previous.parent.is_empty();
        let new_branch = !url.is_empty();
        let url = if url.is_empty() {
            previous
                .url
                .as_deref()
                .and_then(svn::history_url)
                .unwrap_or_default()
        } else {
            url
        };
        let Ok(Some(receiver)) = workspace.update_in(cx, |workspace, window, cx| {
            if !displayed(workspace, cx) {
                return None;
            }
            Some(
                Form::new("SVN Checkout", "Check Out")
                    .detail(
                        "If a repository needs credentials, Zed will ask during checkout."
                            .to_owned(),
                    )
                    .field("Repository URL", url)
                    .field(dialog::DESTINATION, previous.destination_parent())
                    .field(
                        "Revision",
                        previous
                            .revision
                            .filter(|_| !new_branch)
                            .map(|revision| revision.to_string())
                            .unwrap_or_else(|| "HEAD".into()),
                    )
                    .check("Include externals", previous.include_externals)
                    .check(REMEMBER_CHECKOUT, remembered)
                    .show(workspace, window, cx),
            )
        }) else {
            return;
        };
        let Ok(mut answer) = receiver.await else {
            return;
        };
        let destination = answer.text(dialog::DESTINATION);
        let root = svn::normalize(Path::new(&destination));
        let Some(entity) = workspace.upgrade() else {
            return;
        };
        let dirty = entity.read_with(cx, |_, cx| Browser::workspace_dirty_buffers(&entity, cx));
        let checked = cx
            .background_spawn({
                let root = root.clone();
                let open = dirty
                    .iter()
                    .map(|(_, _, path)| path.clone())
                    .collect::<Vec<_>>();
                async move { checkout_destination(&root, &open) }
            })
            .await;
        let destination_valid = entity.read_with(cx, |_, cx| {
            SvnSettings::get_global(cx).enabled
                && dirty == Browser::workspace_dirty_buffers(&entity, cx)
        });
        let job = std::sync::Arc::new(Job::interactive_transfer());
        let reserved = workspace.update_in(cx, |workspace, window, cx| {
            if !displayed(workspace, cx) {
                workspace.show_toast(
                    workspace::Toast::new(
                        workspace::notifications::NotificationId::unique::<CheckoutOptions>(),
                        "Workspace switched. Run SVN Checkout again to review the destination.",
                    ),
                    cx,
                );
                return None;
            }
            let reserved = match checked.and_then(|destination| {
                ensure!(
                    destination_valid,
                    "Open files or settings changed. Review the checkout again."
                );
                cx.global_mut::<Registry>().reserve(&destination, true)?;
                Ok(destination)
            }) {
                Ok(path) => path,
                Err(error) => {
                    drop(window.prompt(
                        PromptLevel::Warning,
                        "Cannot check out here",
                        Some(&format!("{error:#}")),
                        &["Close"],
                        cx,
                    ));
                    return None;
                }
            };
            let Some(modal) = dialog::TransferProgress::show(
                workspace,
                job.clone(),
                dialog::Transfer::Checkout,
                destination,
                window,
                cx,
            ) else {
                cx.global_mut::<Registry>().release(&reserved);
                return None;
            };
            Some((reserved, modal))
        });
        let Ok(Some((reserved, modal))) = reserved else {
            return;
        };
        let result = cx
            .background_spawn(async move {
                let url = answer.text("Repository URL").trim().to_owned();
                let remember = answer.checked(REMEMBER_CHECKOUT);
                let revision = revision(answer.text("Revision"))?;
                let include_externals = answer.checked("Include externals");
                let request = Request::new(
                    &root,
                    &paths::data_dir().join("svn"),
                    Operation::Checkout {
                        url: url.clone(),
                        revision,
                        include_externals,
                    },
                );
                let Reply::Completed(mut message) =
                    Backend::new(root.clone())?.execute(request, &job)?
                else {
                    bail!("Missing checkout result")
                };
                if (remember || remembered)
                    && let Err(error) = CheckoutOptions::save(
                        &file,
                        remember,
                        &url,
                        &root,
                        revision,
                        include_externals,
                    )
                {
                    message.push_str(&format!("\nCould not save checkout preferences. {error:#}"));
                }
                anyhow::Ok((root, message))
            })
            .await;
        cx.update(|_, cx| {
            cx.global_mut::<Registry>().release(&reserved);
            modal.finish(cx);
        })
        .log_err();
        let prompt = workspace
            .update_in(cx, |workspace, window, cx| {
                if !displayed(workspace, cx) {
                    let message = match result {
                        Ok((root, message)) => format!("{message} · {}", root.display()),
                        Err(error) => format!("SVN checkout failed. {error:#}"),
                    };
                    workspace.show_toast(
                        workspace::Toast::new(
                            workspace::notifications::NotificationId::unique::<CheckoutOptions>(),
                            message,
                        ),
                        cx,
                    );
                    return None;
                }
                match result {
                    Ok((root, message)) => Some((
                        root,
                        window.prompt(
                            PromptLevel::Info,
                            "Checkout complete",
                            Some(&message),
                            &["Open Folder", "Close"],
                            cx,
                        ),
                    )),
                    Err(error) => {
                        drop(window.prompt(
                            PromptLevel::Warning,
                            "Checkout failed",
                            Some(&format!("{error:#}")),
                            &["Close"],
                            cx,
                        ));
                        None
                    }
                }
            })
            .ok()
            .flatten();
        if let Some((root, receiver)) = prompt
            && matches!(receiver.await, Ok(0))
        {
            if let Ok(task) = workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_paths(vec![root], Default::default(), None, window, cx)
            }) {
                for result in task.await.into_iter().flatten() {
                    if let Err(error) = result {
                        workspace
                            .update_in(cx, |_, window, cx| {
                                drop(window.prompt(
                                    PromptLevel::Warning,
                                    "Could not open working copy",
                                    Some(&format!("{error:#}")),
                                    &["Close"],
                                    cx,
                                ));
                            })
                            .log_err();
                    }
                }
            }
        }
    })
    .detach();
}
