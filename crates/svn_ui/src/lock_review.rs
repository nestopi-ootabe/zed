use crate::{
    Browser, FocusFilter, Refresh,
    commands::Command,
    tree::{Page, format_time, lock_color},
};
use anyhow::{Context as _, Result};
use editor::{Editor, EditorEvent};
use gpui::{
    AbsoluteLength, DefiniteLength, Entity, EventEmitter, FocusHandle, Focusable, Global, Length,
    Task, WeakEntity,
};
use std::{
    collections::BTreeMap,
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};
use svn::{Entry, LockState};
use ui::{
    Checkbox, ColumnWidthConfig, ContextMenu, ResizableColumnsState, Table, TableInteractionState,
    TableResizeBehavior, prelude::*,
};
use util::ResultExt as _;
use workspace::{Item, item::ItemEvent};

const HEADERS: [&str; 5] = ["Path", "State", "Owner", "Created", "Comment"];
const INITIAL: [f32; 5] = [300., 150., 120., 158., 240.];

struct Layout {
    columns: Entity<ResizableColumnsState>,
    widths: [f32; 5],
    pending: Option<Task<()>>,
}
impl Global for Layout {}

fn columns(widths: [f32; 5]) -> ResizableColumnsState {
    ResizableColumnsState::new(
        HEADERS.len(),
        widths.map(px).to_vec(),
        [7., 5., 4., 6., 4.]
            .map(TableResizeBehavior::MinSize)
            .to_vec(),
    )
}

fn load_widths(file: &Path) -> Result<[f32; 5]> {
    let mut widths: [f32; 5] = match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(INITIAL),
        Err(error) => return Err(error.into()),
    };
    for (width, default) in widths.iter_mut().zip(INITIAL) {
        if !(32.0..=10000.0).contains(width) {
            *width = default;
        }
    }
    Ok(widths)
}

fn layout(file: PathBuf, cx: &mut App) -> Entity<ResizableColumnsState> {
    if let Some(layout) = cx.try_global::<Layout>() {
        return layout.columns.clone();
    }
    let state = cx.new(|_| columns(INITIAL));
    cx.set_global(Layout {
        columns: state.clone(),
        widths: INITIAL,
        pending: None,
    });
    let read = cx.background_spawn({
        let file = file.clone();
        async move { load_widths(&file) }
    });
    cx.spawn(async move |cx| {
        if let Some(widths) = read.await.log_err() {
            cx.update(|cx| {
                let layout = cx.global_mut::<Layout>();
                if layout.pending.is_none() && widths != layout.widths {
                    layout.widths = widths;
                    layout.columns.clone().update(cx, |state, cx| {
                        *state = columns(widths);
                        cx.notify();
                    });
                }
            });
        }
    })
    .detach();
    cx.observe(&state, move |state, cx| {
        let Some(lengths) = ColumnWidthConfig::Resizable(state).widths_to_render(cx) else {
            return;
        };
        let mut widths = INITIAL;
        for (destination, length) in widths.iter_mut().zip(lengths.as_slice()) {
            if let Length::Definite(DefiniteLength::Absolute(AbsoluteLength::Pixels(value))) =
                length
            {
                *destination = f32::from(*value);
            }
        }
        if cx.global::<Layout>().widths == widths {
            return;
        }
        let file = file.clone();
        let delay = cx.background_executor().timer(Duration::from_millis(240));
        let task = cx.background_spawn(async move {
            delay.await;
            let save = || -> Result<()> {
                let parent = file.parent().context("No lock review settings directory")?;
                std::fs::create_dir_all(parent)?;
                let mut temp = tempfile::NamedTempFile::new_in(parent)?;
                temp.write_all(&serde_json::to_vec(&widths)?)?;
                temp.persist(file)?;
                Ok(())
            };
            save().log_err();
        });
        let layout = cx.global_mut::<Layout>();
        layout.widths = widths;
        layout.pending = Some(task);
    })
    .detach();
    state
}

pub(super) fn entries<'a>(
    files: Option<&'a [Entry]>,
    locks: &'a BTreeMap<PathBuf, Entry>,
) -> impl Iterator<Item = &'a Entry> {
    files
        .into_iter()
        .flatten()
        .chain(locks.values().filter(move |entry| {
            files.is_none_or(|files| {
                files
                    .binary_search_by(|file| file.path.cmp(&entry.path))
                    .is_err()
            })
        }))
}

pub(super) fn selectable(entry: &Entry) -> bool {
    entry.remote_checked
        && entry.remote_lock.is_some()
        && entry.versioned
        && !entry.directory
        && !entry.external
        && !entry.switched
}

fn row_targets(browser: &Browser, path: &Path, cx: &App) -> Vec<(Command, Vec<Entry>)> {
    let repo = browser.repository.read(cx);
    if !browser.active || repo.job.is_some() {
        return Vec::new();
    }
    let Some(entry) = repo.locks.get(path).filter(|entry| selectable(entry)) else {
        return Vec::new();
    };
    if browser.lock_selection.contains_key(path) {
        return [(Command::Unlock, false), (Command::Break, true)]
            .into_iter()
            .filter_map(|(command, force)| {
                let targets = browser.selected_locks(force, cx);
                (!targets.is_empty()).then_some((command, targets))
            })
            .collect();
    }
    let command = match entry.lock_state() {
        LockState::Here => Command::Unlock,
        LockState::Elsewhere | LockState::Stolen => Command::Break,
        _ => return Vec::new(),
    };
    vec![(command, vec![entry.clone()])]
}

pub(super) fn row_menu(
    mut menu: ContextMenu,
    browser: &WeakEntity<Browser>,
    path: &Path,
    cx: &App,
) -> ContextMenu {
    let Some(entity) = browser.upgrade() else {
        return menu;
    };
    for (command, entries) in row_targets(entity.read(cx), path, cx) {
        let label = if command == Command::Unlock {
            "Unlock"
        } else {
            "Break Other Locks"
        };
        let browser = browser.clone();
        menu = menu.entry(
            format!("{label} ({})…", entries.len()),
            None,
            move |window, cx| {
                let Some(entity) = browser.upgrade() else {
                    return;
                };
                entity.update(cx, |browser, cx| {
                    let repo = browser.repository.read(cx);
                    if !browser.active || repo.job.is_some() {
                        return;
                    }
                    if entries.iter().any(|entry| {
                        !repo.locks.get(&entry.path).is_some_and(|current| {
                            selectable(current)
                                && current.lock_state() == entry.lock_state()
                                && current.remote_lock == entry.remote_lock
                        })
                    }) {
                        browser.message(true, "Locks changed. Refresh and try again.".into(), cx);
                        return;
                    }
                    if let Err(error) = browser.lock_dialog(command, entries.clone(), window, cx) {
                        browser.message(true, format!("{error:#}"), cx);
                    }
                });
            },
        );
    }
    menu
}

fn label(state: LockState) -> &'static str {
    match state {
        LockState::Free => "Unlocked",
        LockState::Here => "Locked here",
        LockState::Elsewhere => "Locked elsewhere",
        LockState::Broken => "Broken",
        LockState::Stolen => "Stolen",
        LockState::Unknown => "Unverified",
    }
}

pub(super) fn open(browser: WeakEntity<Browser>, window: &mut Window, cx: &mut App) {
    let Some(browser) = browser.upgrade() else {
        return;
    };
    let Some(workspace) = browser.read(cx).workspace.upgrade() else {
        return;
    };
    let existing = browser
        .read(cx)
        .lock_review
        .as_ref()
        .and_then(WeakEntity::upgrade);
    workspace.update(cx, |workspace, cx| {
        if let Some(existing) = existing
            && workspace.activate_item(&existing, true, true, window, cx)
        {
            return;
        }
        let view = cx.new(|cx| LockReview::new(&browser, window, cx));
        browser.update(cx, |browser, _| {
            browser.lock_review = Some(view.downgrade())
        });
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    });
}

pub(super) struct LockReview {
    browser: WeakEntity<Browser>,
    root: PathBuf,
    filter: Entity<Editor>,
    table: Entity<TableInteractionState>,
    columns: Entity<ResizableColumnsState>,
    rows: Vec<PathBuf>,
    version: (u64, bool),
}

impl EventEmitter<()> for LockReview {}
impl Focusable for LockReview {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.filter.focus_handle(cx)
    }
}

impl Item for LockReview {
    type Event = ();
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Lock).color(Color::Muted))
    }
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let name = self
            .root
            .file_name()
            .unwrap_or(self.root.as_os_str())
            .to_string_lossy();
        format!("SVN Locks · {name}").into()
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.root.display().to_string().into())
    }
    fn to_item_events(_: &(), _: &mut dyn FnMut(ItemEvent)) {}
}

impl LockReview {
    pub(super) fn location(&self, cx: &App) -> Option<(project::WorktreeId, PathBuf)> {
        let browser = self.browser.upgrade()?;
        Some((browser.read(cx).root.folders.first()?.id, self.root.clone()))
    }

    fn new(browser: &Entity<Browser>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| {
            let mut filter = Editor::single_line(window, cx);
            filter.set_placeholder_text("Filter by path, state, owner or comment…", window, cx);
            filter.set_use_autoclose(false);
            filter
        });
        let table = cx.new(|cx| {
            TableInteractionState::new(cx).with_custom_scrollbar(ui::Scrollbars::for_settings::<
                editor::EditorSettingsScrollbarProxy,
            >())
        });
        let file = browser
            .read(cx)
            .drafts_path
            .with_file_name("lock-columns.json");
        let columns = layout(file, cx);
        cx.observe(&columns, |_, _, cx| cx.notify()).detach();
        cx.observe(browser, |this, browser, cx| {
            let browser = browser.read(cx);
            if this.version
                != (
                    browser.repository.read(cx).version,
                    browser.lock_files.is_some(),
                )
            {
                this.rebuild(cx);
            }
            cx.notify();
        })
        .detach();
        cx.subscribe(&filter, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited { .. }) {
                this.rebuild(cx);
                this.table
                    .read(cx)
                    .set_scroll_offset(gpui::point(px(0.), px(0.)));
                cx.notify();
            }
        })
        .detach();
        cx.on_release(|this, cx| {
            if let Some(browser) = this.browser.upgrade() {
                browser.update(cx, |browser, _| {
                    if browser.page != Page::Locks {
                        browser.lock_files = None;
                    }
                });
            }
        })
        .detach();
        let mut view = Self {
            browser: browser.downgrade(),
            root: browser.read(cx).root.path.clone(),
            filter,
            table,
            columns,
            rows: Vec::new(),
            version: (0, false),
        };
        view.rebuild(cx);
        view
    }

    fn rebuild(&mut self, cx: &App) {
        self.rows.clear();
        let Some(browser) = self.browser.upgrade() else {
            return;
        };
        let browser = browser.read(cx);
        let repo = browser.repository.read(cx);
        self.version = (repo.version, browser.lock_files.is_some());
        let filter = self.filter.read(cx).text(cx).trim().to_lowercase();
        for entry in entries(browser.lock_files.as_deref(), &repo.locks) {
            let matches = |value: &str| value.to_lowercase().contains(&filter);
            if filter.is_empty()
                || matches(
                    &entry
                        .path
                        .strip_prefix(&self.root)
                        .unwrap_or(&entry.path)
                        .to_string_lossy(),
                )
                || matches(label(entry.lock_state()))
                || entry
                    .remote_lock
                    .as_ref()
                    .or(entry.local_lock.as_ref())
                    .is_some_and(|lock| matches(&lock.owner) || matches(&lock.comment))
            {
                self.rows.push(entry.path.clone());
            }
        }
    }

    fn command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browser) = self.browser.upgrade() else {
            return;
        };
        browser.update(cx, |browser, cx| {
            if !browser.active
                || (command != Command::Refresh && browser.repository.read(cx).job.is_some())
            {
                return;
            }
            match command {
                Command::Refresh => browser.refresh_locks(window, cx),
                Command::Unlock | Command::Break => {
                    let selected = browser.selected_locks(command == Command::Break, cx);
                    if let Err(error) = browser.lock_dialog(command, selected, window, cx) {
                        browser.message(true, format!("{error:#}"), cx);
                    }
                }
                _ => browser.command(command, None, window, cx),
            }
        });
    }

    fn select(&mut self, all: bool, cx: &mut Context<Self>) {
        let Some(browser) = self.browser.upgrade() else {
            return;
        };
        browser.update(cx, |browser, cx| {
            if all {
                let locks = &browser.repository.read(cx).locks;
                for path in &self.rows {
                    if let Some(entry) = locks.get(path).filter(|entry| selectable(entry))
                        && let Some(lock) = &entry.remote_lock
                    {
                        browser
                            .lock_selection
                            .insert(path.clone(), lock.token.clone());
                    }
                }
            } else {
                browser.lock_selection.clear();
            }
            browser.rebuild(cx);
        });
    }

    fn render_rows(
        &self,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<Vec<gpui::AnyElement>> {
        let Some(browser) = self.browser.upgrade() else {
            return vec![];
        };
        let browser = browser.read(cx);
        let repository = browser.repository.read(cx);
        range
            .filter_map(|index| {
                let path = self.rows.get(index)?;
                let relative = path
                    .strip_prefix(&self.root)
                    .unwrap_or(path)
                    .display()
                    .to_string();
                let entry = repository.locks.get(path);
                let state = match entry {
                    Some(entry) => entry.lock_state(),
                    None if repository.verified_unlocked(path) => LockState::Free,
                    None => LockState::Unknown,
                };
                let lock = entry
                    .and_then(|entry| entry.remote_lock.as_ref().or(entry.local_lock.as_ref()));
                let checkbox = entry.filter(|entry| selectable(entry)).and_then(|entry| {
                    let path = path.clone();
                    let token = entry.remote_lock.as_ref()?.token.clone();
                    let checked = browser.lock_selection.get(&path) == Some(&token);
                    Some(
                        Checkbox::new(("review-lock", index), checked.into()).on_click(
                            cx.listener(move |this, _, _, cx| {
                                let Some(browser) = this.browser.upgrade() else {
                                    return;
                                };
                                browser.update(cx, |browser, cx| {
                                    if !browser.active {
                                        return;
                                    }
                                    if checked {
                                        if browser.lock_selection.get(&path) == Some(&token) {
                                            browser.lock_selection.remove(&path);
                                        }
                                    } else if browser
                                        .repository
                                        .read(cx)
                                        .locks
                                        .get(&path)
                                        .is_some_and(|entry| {
                                            selectable(entry)
                                                && entry
                                                    .remote_lock
                                                    .as_ref()
                                                    .is_some_and(|lock| lock.token == token)
                                        })
                                    {
                                        browser.lock_selection.insert(path.clone(), token.clone());
                                    }
                                    browser.rebuild(cx);
                                });
                            }),
                        ),
                    )
                });
                let text = |id: &'static str, value: String, color: Color| {
                    div()
                        .id((id, index))
                        .w_full()
                        .overflow_hidden()
                        .tooltip(ui::Tooltip::text(value.clone()))
                        .child(
                            Label::new(value.replace(['\r', '\n'], " "))
                                .truncate()
                                .size(LabelSize::Small)
                                .color(color),
                        )
                        .into_any_element()
                };
                let cells = [
                    h_flex()
                        .w_full()
                        .gap_1()
                        .child(div().w_4().flex_none().children(checkbox))
                        .child(text("review-path", relative, Color::Default))
                        .into_any_element(),
                    text("review-state", label(state).into(), lock_color(state)),
                    text(
                        "review-owner",
                        lock.map(|lock| lock.owner.clone()).unwrap_or_default(),
                        Color::Default,
                    ),
                    text(
                        "review-date",
                        lock.map(|lock| format_time(lock.created_micros / 1000))
                            .unwrap_or_default(),
                        Color::Muted,
                    ),
                    text(
                        "review-comment",
                        lock.map(|lock| lock.comment.clone()).unwrap_or_default(),
                        Color::Default,
                    ),
                ];
                Some(
                    cells
                        .into_iter()
                        .enumerate()
                        .map(|(column, cell)| {
                            let path = path.clone();
                            let browser = self.browser.clone();
                            ui::right_click_menu((
                                "svn-lock-context",
                                index * HEADERS.len() + column,
                            ))
                            .trigger(move |_, _, _| div().size_full().child(cell))
                            .menu(move |window, cx| {
                                ContextMenu::build(window, cx, |menu, _, cx| {
                                    let menu = row_menu(menu, &browser, &path, cx);
                                    let Some(entity) = browser.upgrade() else {
                                        return menu;
                                    };
                                    let repo = entity.read(cx).repository.read(cx);
                                    let entry = repo.locks.get(&path).cloned().or_else(|| {
                                        let files = entity.read(cx).lock_files.as_ref()?;
                                        files
                                            .binary_search_by(|entry| entry.path.cmp(&path))
                                            .ok()
                                            .and_then(|index| files.get(index))
                                            .cloned()
                                    });
                                    let mut actions = vec![("Check File Lock", Command::CheckLock)];
                                    if entry.as_ref().is_some_and(|item| {
                                        item.lock_state() == LockState::Free
                                            && item.versioned
                                            && !item.switched
                                            && !item.external
                                    }) {
                                        actions.push(("Lock…", Command::Lock));
                                    }
                                    let row = crate::tree::Row::path(
                                        path.clone(),
                                        entry,
                                        false,
                                        0,
                                        false,
                                    );
                                    crate::commands::menu_entries(
                                        menu,
                                        &browser,
                                        &Some(row),
                                        &actions,
                                    )
                                })
                            })
                            .into_any_element()
                        })
                        .collect(),
                )
            })
            .collect()
    }
}

impl Render for LockReview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(browser) = self.browser.upgrade() else {
            return v_flex()
                .p_4()
                .child(Label::new("This working copy is no longer available."))
                .into_any_element();
        };
        let browser = browser.read(cx);
        let repository = browser.repository.read(cx);
        let busy = !browser.active || repository.job.is_some();
        let here = browser.matching_locks(false, cx).count();
        let others = browser.matching_locks(true, cx).count();
        let hidden =
            browser.lock_selection_label(!self.filter.read(cx).is_empty(cx), self.rows.iter());
        let status = if !browser.active {
            "Select this working copy in the SVN panel.".into()
        } else if repository.job.is_some() {
            repository.activity.clone()
        } else if repository.remote_failure {
            "Could not check the server. Refresh to verify locks.".into()
        } else if let Some(millis) = repository.last_remote {
            format!("Last checked {}", format_time(millis as i64))
        } else {
            "Refresh to check the server.".into()
        };
        let action = |id: &'static str, title: String, command: Command, disabled: bool| {
            Button::new(id, title)
                .label_size(LabelSize::Small)
                .disabled(busy || disabled)
                .on_click(cx.listener(move |this, _, window, cx| this.command(command, window, cx)))
        };
        let toolbar = h_flex()
            .w_full()
            .gap_1()
            .flex_wrap()
            .child(action(
                "lock-refresh",
                "Refresh".into(),
                Command::Refresh,
                false,
            ))
            .child(
                action(
                    "all-files",
                    "Show Unlocked".into(),
                    Command::ShowUnlocked,
                    false,
                )
                .toggle_state(browser.lock_files.is_some())
                .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent)),
            )
            .child(
                Button::new("select-all", "Select Visible")
                    .label_size(LabelSize::Small)
                    .disabled(busy || repository.remote_failure)
                    .on_click(cx.listener(|this, _, _, cx| this.select(true, cx))),
            )
            .child(
                Button::new("select-none", "None")
                    .label_size(LabelSize::Small)
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.select(false, cx))),
            )
            .child(action(
                "unlock-local",
                format!("Unlock ({here})…"),
                Command::Unlock,
                here == 0,
            ))
            .child(action(
                "unlock-other",
                format!("Break Other Locks ({others})…"),
                Command::Break,
                others == 0,
            ))
            .child(action(
                "unlock-unchanged",
                "Unlock Unchanged…".into(),
                Command::UnlockUnchanged,
                repository.remote_failure,
            ))
            .child(
                Button::new("reset-columns", "Reset Columns")
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.columns.update(cx, |state, cx| {
                            *state = columns(INITIAL);
                            cx.notify();
                        });
                    })),
            );
        let table = Table::new(HEADERS.len())
            .interactable(&self.table)
            .width_config(ColumnWidthConfig::Resizable(self.columns.clone()))
            .header(
                HEADERS
                    .iter()
                    .map(|header| {
                        Label::new(*header)
                            .size(LabelSize::Small)
                            .into_any_element()
                    })
                    .collect(),
            )
            .uniform_list(
                "svn-lock-table",
                self.rows.len(),
                cx.processor(|this, range: Range<usize>, _, cx| this.render_rows(range, cx)),
            );
        v_flex()
            .size_full()
            .key_context("SvnLockReview")
            .on_action(cx.listener(|this, _: &Refresh, window, cx| {
                this.command(Command::Refresh, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| {
                window.focus(&this.filter.focus_handle(cx), cx)
            }))
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(Label::new(self.root.display().to_string()).truncate())
                            .child(
                                Label::new(format!("{} files · {status}", self.rows.len()))
                                    .size(LabelSize::Small)
                                    .color(if repository.remote_failure {
                                        Color::Warning
                                    } else {
                                        Color::Muted
                                    }),
                            )
                            .when_some(hidden, |header, hidden| {
                                header.child(
                                    Label::new(hidden)
                                        .size(LabelSize::Small)
                                        .color(Color::Warning),
                                )
                            }),
                    )
                    .child(
                        div()
                            .p_1()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .rounded_md()
                            .child(self.filter.clone()),
                    )
                    .child(toolbar),
            )
            .child(div().flex_1().min_h_0().w_full().child(table))
            .into_any_element()
    }
}

#[cfg(test)]
#[gpui::test]
async fn review_reuses_status_and_revalidates_selected_tokens(cx: &mut gpui::TestAppContext) {
    let result = exercise_review(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

#[cfg(test)]
async fn exercise_review(cx: &mut gpui::TestAppContext) -> Result<()> {
    use crate::{MultiWorkspace, Project, Registry, SvnPanel, tests};
    tests::init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("locks");
    tests::create_wc(&root)?;
    let fs = fs::FakeFs::new(cx.executor());
    fs.insert_tree(
        &root,
        serde_json::json!({"changed.txt":"abc", "own.txt":"saved"}),
    )
    .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing SVN panel")?;
    browser.update_in(cx, |browser, window, cx| {
        browser.set_active(true, window, cx);
        browser.change_page(Page::Locks, window, cx);
    });
    cx.run_until_parked();
    let requests = cx.update(|_, cx| cx.global::<Registry>().test_requests.len());
    for _ in 0..2 {
        cx.update(|window, cx| open(browser.downgrade(), window, cx));
        cx.run_until_parked();
    }
    let view = workspace
        .read_with(cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<LockReview>(cx).count(), 1);
            assert!(
                cx.global::<Registry>()
                    .test_requests
                    .iter()
                    .skip(requests)
                    .all(|request| !request.operation.uses_network())
            );
            workspace.active_item_as::<LockReview>(cx)
        })
        .context("Missing lock review")?;
    view.update_in(cx, |view, window, cx| {
        assert_eq!(view.rows.len(), 2);
        view.filter
            .update(cx, |filter, cx| filter.set_text("elsewhere", window, cx));
        view.columns.update(cx, |columns, cx| {
            columns.set_column_configuration(1, px(224.), TableResizeBehavior::MinSize(5.));
            cx.notify();
        });
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert_eq!(view.rows.len(), 1);
        view.select(true, cx);
    });
    let file = browser.update(cx, |browser, cx| {
        assert!(browser.selected_locks(false, cx).is_empty());
        assert_eq!(browser.selected_locks(true, cx).len(), 1);
        let here = row_targets(browser, &root.join("own.txt"), cx);
        assert!(matches!(here.as_slice(), [(Command::Unlock, files)] if files.len() == 1));
        let other = row_targets(browser, &root.join("elsewhere.txt"), cx);
        assert!(matches!(other.as_slice(), [(Command::Break, files)] if files.len() == 1));
        browser.repository.update(cx, |repo, cx| {
            let entry = repo
                .locks
                .get_mut(&browser.root.path.join("elsewhere.txt"))
                .context("Missing lock")?;
            entry.remote_lock.as_mut().context("Missing token")?.token = "changed-token".into();
            repo.version += 1;
            cx.notify();
            Ok::<_, anyhow::Error>(())
        })?;
        Ok::<_, anyhow::Error>(browser.drafts_path.with_file_name("lock-columns.json"))
    })?;
    cx.run_until_parked();
    let [_, width, ..] = load_widths(&file)?;
    assert_eq!(width, 224.);
    assert!(browser.read_with(cx, |browser, _| browser.lock_selection.is_empty()));
    view.update_in(cx, |view, window, cx| {
        view.filter
            .update(cx, |filter, cx| filter.clear(window, cx));
        view.command(Command::ShowUnlocked, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.rows.len()), 3);
    browser.update_in(cx, |browser, window, cx| {
        browser.switch_page(Page::Log, false, window, cx)
    });
    cx.run_until_parked();
    let start = cx.update(|_, cx| cx.global::<Registry>().test_requests.len());
    view.update_in(cx, |view, window, cx| {
        view.command(Command::Refresh, window, cx)
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let requests = &cx.global::<Registry>().test_requests;
        let mut operations = requests
            .iter()
            .skip(start)
            .map(|request| &request.operation);
        assert!(
            matches!(operations.next(), Some(svn::Operation::Status(options)) if options.remote)
        );
        assert!(operations.any(|operation| matches!(
            operation,
            svn::Operation::LockTargets {
                changes_only: false,
                ..
            }
        )));
    });
    let start = cx.update(|_, cx| cx.global::<Registry>().test_requests.len());
    view.update_in(cx, |view, window, cx| {
        browser.update(cx, |browser, cx| browser.refresh(false, window, cx));
        view.command(Command::Refresh, window, cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let mut operations = cx
            .global::<Registry>()
            .test_requests
            .iter()
            .skip(start)
            .map(|request| &request.operation);
        assert!(
            matches!(operations.next(), Some(svn::Operation::Status(options)) if !options.remote)
        );
        assert!(
            matches!(operations.next(), Some(svn::Operation::Status(options)) if options.remote)
        );
        assert!(
            operations.any(|operation| matches!(operation, svn::Operation::LockTargets { .. }))
        );
    });
    browser.update_in(cx, |browser, window, cx| {
        browser.switch_page(Page::Changes, false, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.rows.len()), 3);
    view.update_in(cx, |view, window, cx| {
        view.select(true, cx);
        view.filter
            .update(cx, |filter, cx| filter.set_text("own.txt", window, cx));
    });
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert_eq!(view.rows.len(), 1);
        let groups = row_targets(browser.read(cx), &root.join("own.txt"), cx);
        assert!(matches!(groups.as_slice(), [(Command::Unlock, here), (Command::Break, other)] if here.len() == 1 && other.len() == 1));
        assert_eq!(
            browser
                .read(cx)
                .lock_selection_label(true, view.rows.iter())
                .as_deref(),
            Some("2 selected · 1 hidden by filter")
        );
    });
    let check_own = |fail, cx: &mut gpui::VisualTestContext| {
        browser.update_in(cx, |browser, window, cx| {
            cx.global_mut::<Registry>().test_lock_failure = fail;
            let row = crate::tree::Row::path(root.join("own.txt"), None, false, 0, false);
            browser.command(Command::CheckLock, Some(row), window, cx);
        });
        cx.run_until_parked();
    };
    check_own(true, cx);
    browser.read_with(cx, |browser, cx| {
        assert!(row_targets(browser, &root.join("own.txt"), cx).is_empty());
        assert!(browser.selected_locks(false, cx).is_empty());
        assert_eq!(browser.selected_locks(true, cx).len(), 1);
    });
    view.update_in(cx, |view, window, cx| {
        view.filter
            .update(cx, |filter, cx| filter.clear(window, cx));
        cx.global_mut::<Registry>().test_lock_failure = true;
        view.command(Command::Refresh, window, cx);
    });
    cx.run_until_parked();
    browser.read_with(cx, |browser, cx| {
        let repo = browser.repository.read(cx);
        assert!(repo.remote_failure);
        assert!(browser.lock_selection.is_empty());
        assert!(
            repo.locks
                .values()
                .all(|entry| entry.lock_state() == LockState::Unknown)
        );
        assert!(browser.lock_files.as_ref().is_some_and(|files| {
            files.len() == 3
                && files
                    .iter()
                    .all(|entry| entry.lock_state() == LockState::Unknown)
        }));
    });
    check_own(false, cx);
    browser.read_with(cx, |browser, cx| {
        assert!(matches!(
            row_targets(browser, &root.join("own.txt"), cx).as_slice(),
            [(Command::Unlock, _)]
        ));
        assert!(row_targets(browser, &root.join("elsewhere.txt"), cx).is_empty());
    });
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        cx.global_mut::<Registry>().test_lock_failure = false;
        view.command(Command::Refresh, window, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        assert!(!browser.read(cx).repository.read(cx).remote_failure);
        view.select(true, cx);
        view.command(Command::Unlock, window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    browser.read_with(cx, |browser, cx| {
        assert!(browser.lock_files.is_some());
        assert!(cx.global::<Registry>().test_requests.iter().any(|request| {
            matches!(
                request.operation,
                svn::Operation::Unlock(svn::UnlockMode::Here)
            ) && request.selection.len() == 1
                && request
                    .selection
                    .iter()
                    .all(|entry| entry.path.ends_with("own.txt"))
        }));
    });
    Ok(())
}

#[cfg(test)]
#[gpui::test]
async fn unsaved_edits_block_unlock_even_after_opening_confirmation(cx: &mut gpui::TestAppContext) {
    let result = exercise_dirty_unlock(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

#[cfg(test)]
async fn exercise_dirty_unlock(cx: &mut gpui::TestAppContext) -> Result<()> {
    use crate::{MultiWorkspace, Project, Registry, SvnPanel, dialog::Dialog, tests};
    tests::init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("locks");
    tests::create_wc(&root)?;
    let fs = fs::FakeFs::new(cx.executor());
    fs.insert_tree(&root, serde_json::json!({"own.txt":"saved"}))
        .await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    let (multi, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        MultiWorkspace::test_new(project, window, cx)
    });
    cx.run_until_parked();
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(root.join("own.txt"), Default::default(), window, cx)
        })
        .await?;
    cx.run_until_parked();
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("Missing file editor")?;
    let browser = workspace
        .read_with(cx, |workspace, cx| {
            workspace.panel::<SvnPanel>(cx)?.read(cx).current_browser()
        })
        .context("Missing SVN panel")?;
    browser.update_in(cx, |browser, window, cx| {
        browser.set_active(true, window, cx);
        browser.change_page(Page::Locks, window, cx);
    });
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        browser.command(Command::UnlockUnchanged, None, window, cx);
    });
    cx.run_until_parked();
    let modal = workspace
        .read_with(cx, |workspace, cx| workspace.active_modal::<Dialog>(cx))
        .context("Missing confirmation")?;
    editor.update_in(cx, |editor, window, cx| {
        editor.set_text("unsaved", window, cx)
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    let review = workspace
        .read_with(cx, |workspace, cx| workspace.active_modal::<Dialog>(cx))
        .context("Missing review of unsaved buffers")?;
    assert_ne!(modal, review);
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    browser.update_in(cx, |browser, window, cx| {
        browser.command(Command::UnlockUnchanged, None, window, cx);
        assert!(browser.error);
    });
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<Dialog>(cx).is_none());
        assert!(
            cx.global::<Registry>()
                .test_requests
                .iter()
                .all(|request| !matches!(request.operation, svn::Operation::Unlock(_)))
        );
    });
    Ok(())
}
