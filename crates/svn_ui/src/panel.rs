use crate::{Browser, Root, SvnSettings, TogglePanel, active_path};
use gpui::{
    AppContext as _, Entity, EventEmitter, FocusHandle, Focusable, Subscription, WeakEntity,
};
use project::Project;
use settings::Settings as _;
use std::path::PathBuf;
use ui::prelude::*;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

pub(crate) struct SvnPanel {
    focus: FocusHandle,
    workspace: WeakEntity<Workspace>,
    scope: String,
    project: Entity<Project>,
    browsers: Vec<Entity<Browser>>,
    current: Option<Entity<Browser>>,
    displayed: bool,
    panel_open: bool,
    pub(super) session: Option<std::rc::Rc<crate::session::Session>>,
    pub(super) pending_parent: bool,
    outside_working_copy: bool,
    _subscriptions: Vec<Subscription>,
    project_panel_subscriptions: Vec<Subscription>,
    name_subscriptions: Vec<Subscription>,
}

impl SvnPanel {
    #[cfg(test)]
    pub fn current_browser(&self) -> Option<Entity<Browser>> {
        self.current.clone()
    }

    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        scope: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        if let Some(entity) = workspace.upgrade() {
            subscriptions.push(cx.subscribe_in(
                &entity,
                window,
                |this, workspace, event, window, cx| {
                    if matches!(event, workspace::Event::PanelAdded(_)) {
                        this.connect_project_panel(
                            workspace.read(cx).panel::<project_panel::ProjectPanel>(cx),
                            cx,
                        );
                    }
                    if matches!(event, workspace::Event::ActiveItemChanged) && this.displayed {
                        let path = active_path(workspace.read(cx), cx);
                        this.follow_file(path, window, cx);
                    }
                },
            ));
        }
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            this.update_activity(window, cx);
        }));
        Self {
            focus: cx.focus_handle(),
            workspace,
            scope,
            project,
            browsers: Vec::new(),
            current: None,
            displayed: false,
            panel_open: false,
            session: None,
            pending_parent: false,
            outside_working_copy: false,
            project_panel_subscriptions: Vec::new(),
            name_subscriptions: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    fn index_for(&self, path: &std::path::Path, cx: &App) -> Option<usize> {
        self.browsers
            .iter()
            .enumerate()
            .filter(|(_, browser)| browser.read(cx).root.map(path).is_some())
            .max_by_key(|(_, browser)| browser.read(cx).root.path.components().count())
            .map(|(index, _)| index)
    }

    pub fn file_index(
        &self,
        id: project::WorktreeId,
        path: &std::path::Path,
        cx: &App,
    ) -> Option<usize> {
        self.browsers
            .iter()
            .enumerate()
            .filter(|(_, browser)| browser.read(cx).root.contains_file(id, path))
            .max_by_key(|(_, browser)| browser.read(cx).root.path.components().count())
            .map(|(index, _)| index)
    }

    fn update_activity(&self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.displayed
            && window.is_window_active()
            && (self.panel_open || !self.outside_working_copy);
        if let Some(current) = &self.current {
            current.update(cx, |browser, cx| {
                browser.set_panel_open(self.panel_open, active, window, cx);
            });
        }
    }

    fn follow_file(
        &mut self,
        path: Option<(project::WorktreeId, PathBuf)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(browser) = &self.current {
            browser.update(cx, |browser, _| {
                browser.active_path = None;
                browser.lock_subscription = None;
                browser.gutter.pause();
            });
        }
        if path.is_some() {
            self.outside_working_copy = true;
        }
        if let Some((id, path)) = path
            && let Some(index) = self.file_index(id, &path, cx)
        {
            self.outside_working_copy = false;
            self.select(index, window, cx);
            if let Some(browser) = &self.current {
                browser.update(cx, |browser, cx| {
                    browser.active_file_changed(path, window, cx)
                });
            }
        }
        self.update_activity(window, cx);
    }

    pub fn set_roots(
        &mut self,
        roots: Vec<Root>,
        path: Option<(project::WorktreeId, PathBuf)>,
        displayed: bool,
        initial: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.displayed = displayed;
        let mut browsers = Vec::new();
        for root in roots {
            let existing = self
                .browsers
                .iter()
                .find(|browser| browser.read(cx).root.path == root.path);
            let browser = if let Some(browser) = existing {
                browser.update(cx, |browser, cx| browser.update_root(root, window, cx));
                browser.clone()
            } else {
                let workspace = self.workspace.clone();
                let project = self.project.clone();
                cx.new(|cx| Browser::new(root, &self.scope, workspace, project, window, cx))
            };
            browsers.push(browser);
        }
        if let Some(previous) = &self.current
            && !browsers.contains(previous)
        {
            previous.update(cx, |browser, cx| {
                browser.set_active(false, window, cx);
                browser.gutter.clear(cx);
                browser.credentials = None;
            });
            self.current = None;
        }
        self.browsers = browsers;
        cx.notify();
        self.name_subscriptions.clear();
        if self.browsers.len() > 1 {
            for browser in &self.browsers {
                let mut previous = browser.read(cx).display_name.clone();
                self.name_subscriptions
                    .push(cx.observe(browser, move |_, browser, cx| {
                        let name = &browser.read(cx).display_name;
                        if &previous != name {
                            previous.clone_from(name);
                            cx.notify();
                        }
                    }));
            }
        }
        let active = path
            .as_ref()
            .and_then(|(id, path)| self.file_index(*id, path, cx));
        if path.is_some() {
            self.outside_working_copy = active.is_none();
        }
        let restored = self
            .session
            .as_ref()
            .filter(|_| initial || self.current.is_none())
            .and_then(|state| state.saved.borrow().selected.clone())
            .and_then(|path| {
                self.browsers
                    .iter()
                    .position(|browser| browser.read(cx).root.path == path)
            });
        let index = restored
            .or(active)
            .or_else(|| {
                self.browsers
                    .iter()
                    .position(|browser| Some(browser) == self.current.as_ref())
            })
            .unwrap_or_default();
        self.select(index, window, cx);
        self.set_displayed(displayed, window, cx);
        if restored.is_none() || restored == active {
            self.follow_file(path, window, cx);
        }
    }

    pub fn connect_project_panel(
        &mut self,
        panel: Option<Entity<project_panel::ProjectPanel>>,
        cx: &mut Context<Self>,
    ) {
        self.project_panel_subscriptions.clear();
        let Some(panel) = panel else { return };
        let extension = EntryExtension(cx.weak_entity());
        panel.update(cx, |panel, cx| {
            panel.set_entry_extension(Some(Box::new(extension)), cx)
        });
        for browser in &self.browsers {
            let receiver = panel.downgrade();
            self.project_panel_subscriptions.push(cx.observe(
                &browser.read(cx).repository.clone(),
                move |this, _, cx| {
                    if this.displayed
                        && let Some(panel) = receiver.upgrade()
                    {
                        panel.update(cx, |_, cx| cx.notify());
                    }
                },
            ));
        }
    }

    pub fn for_command(
        &mut self,
        path: Option<&std::path::Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Browser>> {
        if let Some(path) = path {
            let index = self.index_for(path, cx)?;
            self.select(index, window, cx);
        }
        if self.displayed
            && window.is_window_active()
            && let Some(current) = &self.current
        {
            current.update(cx, |browser, cx| {
                if self.panel_open || !self.outside_working_copy {
                    browser.set_active(true, window, cx);
                } else {
                    browser.prepare_command(window, cx);
                }
            });
        }
        self.current.clone()
    }

    pub fn detach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.displayed = false;
        self.project_panel_subscriptions.clear();
        self.name_subscriptions.clear();
        self._subscriptions.clear();
        for browser in &self.browsers {
            browser.update(cx, |browser, cx| {
                browser.set_active(false, window, cx);
                browser.gutter.clear(cx);
                browser.lock_subscription = None;
                browser.credentials = None;
            });
        }
    }

    pub fn set_displayed(&mut self, displayed: bool, window: &mut Window, cx: &mut Context<Self>) {
        let resuming = displayed && !self.displayed;
        self.displayed = displayed;
        if resuming && let Some(workspace) = self.workspace.upgrade() {
            self.follow_file(active_path(workspace.read(cx), cx), window, cx);
        }
        self.update_activity(window, cx);
    }

    pub(crate) fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(next) = self.browsers.get(index).cloned() else {
            return;
        };
        if Some(&next) == self.current.as_ref() {
            return;
        }
        if let Some(state) = &self.session {
            let path = next.read(cx).root.path.clone();
            state.change(cx, |saved| saved.selected = Some(path));
        }
        if let Some(old) = self.current.replace(next) {
            old.update(cx, |browser, cx| {
                browser.set_active(false, window, cx);
                browser.active_path = None;
                browser.lock_subscription = None;
            });
        }
        self.update_activity(window, cx);
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for SvnPanel {}

impl Focusable for SvnPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Panel for SvnPanel {
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.panel_open = active;
        // A browser command can open its own panel during a GPUI entity update.
        cx.defer_in(window, |this, window, cx| this.update_activity(window, cx));
    }

    fn persistent_name() -> &'static str {
        "SvnPanel"
    }
    fn panel_key() -> &'static str {
        "SvnPanel"
    }
    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        SvnSettings::get_global(cx).dock
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }
    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let side = match position {
            DockPosition::Left => settings::DockSide::Left,
            DockPosition::Right => settings::DockSide::Right,
            DockPosition::Bottom => return,
        };
        settings::update_settings_file(
            self.project.read(cx).fs().clone(),
            cx,
            move |settings, _| {
                settings.svn.get_or_insert_default().dock = Some(side);
            },
        );
    }
    fn default_size(&self, _: &Window, cx: &App) -> Pixels {
        px(SvnSettings::get_global(cx).width as f32)
    }
    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        SvnSettings::get_global(cx)
            .button
            .then_some(IconName::Server)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("SVN Panel")
    }
    fn icon_label(&self, _: &Window, _: &App) -> Option<String> {
        Some("SVN".into())
    }
    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(TogglePanel)
    }
    fn activation_priority(&self) -> u32 {
        6
    }
    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.svn.get_or_insert_default().button = Some(false)
        }))
    }
}

impl Render for SvnPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::tree::Page;
        macro_rules! page {
            ($action:ident, $page:ident) => {
                cx.listener(|this, _: &crate::$action, window, cx| {
                    if let Some(browser) = &this.current {
                        window.focus(&this.focus, cx);
                        browser.update(cx, |browser, cx| {
                            browser.change_page(Page::$page, window, cx)
                        });
                    }
                })
            };
        }
        v_flex()
            .size_full()
            .key_context("SvnPanel")
            .track_focus(&self.focus)
            .on_action(page!(ShowChanges, Changes))
            .on_action(page!(Log, Log))
            .on_action(page!(Stashes, Stashes))
            .on_action(page!(CheckLocks, Locks))
            .on_action(cx.listener(|this, _: &crate::FocusFilter, window, cx| {
                if let Some(browser) = &this.current {
                    window.focus(&browser.read(cx).filters.focus_handle(cx), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::Commit, window, cx| {
                if let Some(browser) = &this.current
                    && browser.read(cx).page == Page::Changes
                {
                    browser.update(cx, |browser, cx| {
                        browser.command(crate::commands::Command::Commit, None, window, cx)
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &crate::Refresh, window, cx| {
                if let Some(browser) = &this.current {
                    browser.update(cx, |browser, cx| browser.refresh_page(window, cx));
                }
            }))
            .on_key_down(cx.listener(|this, event, window, cx| {
                if let Some(browser) = &this.current {
                    browser.update(cx, |browser, cx| browser.key_down(event, window, cx));
                }
            }))
            .when(self.pending_parent, |panel| {
                panel.child(
                    v_flex()
                        .p_2()
                        .gap_1()
                        .child(
                            Label::new("Parent working copy requires approval")
                                .size(LabelSize::Small),
                        )
                        .child(
                            Button::new("enable-parent", "Review Parent Access…")
                                .style(ButtonStyle::Outlined)
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(crate::DetectWorkingCopy), cx)
                                }),
                        ),
                )
            })
            .when(self.browsers.len() > 1, |panel| {
                panel.child(h_flex().flex_wrap().gap_1().p_1().children(
                    self.browsers.iter().enumerate().map(|(index, browser)| {
                        let name = browser.read(cx).name();
                        let path = browser.read(cx).root.path.display().to_string();
                        let active = Some(browser) == self.current.as_ref();
                        Button::new(("svn-root", index), name)
                            .toggle_state(active)
                            .tooltip(ui::Tooltip::text(path))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select(index, window, cx)
                            }))
                    }),
                ))
            })
            .children(self.current.clone())
    }
}

struct EntryExtension(WeakEntity<SvnPanel>);

impl EntryExtension {
    fn lookup(
        &self,
        id: project::WorktreeId,
        path: &util::rel_path::RelPath,
        cx: &App,
    ) -> Option<(Entity<Browser>, PathBuf)> {
        let panel = self.0.upgrade()?;
        panel
            .read(cx)
            .browsers
            .iter()
            .filter_map(|browser| {
                let root = &browser.read(cx).root;
                let folder = root.folders.iter().find(|folder| folder.id == id)?;
                let absolute = folder
                    .canonical
                    .as_ref()
                    .unwrap_or(&folder.directory)
                    .join(path.as_std_path());
                absolute
                    .starts_with(&root.path)
                    .then_some((browser.clone(), absolute))
            })
            .max_by_key(|(browser, _)| browser.read(cx).root.path.components().count())
    }
}

impl project_panel::ProjectEntryExtension for EntryExtension {
    fn indicator(
        &self,
        id: project::WorktreeId,
        path: &util::rel_path::RelPath,
        cx: &App,
    ) -> Option<AnyElement> {
        use svn::State;
        let (browser, path) = self.lookup(id, path, cx)?;
        let repository = browser.read(cx).repository.read(cx);
        let entries = &repository.snapshot.entries;
        let position = entries.partition_point(|entry| entry.path < path);
        let change = entries
            .get(position)
            .filter(|entry| entry.path.starts_with(&path));
        let lock = repository.locks.get(&path);
        let entry = change.filter(|entry| entry.path == path).or(lock);
        let Some(entry) = entry else {
            return change.map(|_| ui::Indicator::dot().color(Color::Accent).into_any_element());
        };
        let label = if entry.conflict.is_some() {
            "C"
        } else if entry.partner().is_some() {
            if entry.content_matches_base == Some(false) {
                "R+M"
            } else {
                "R"
            }
        } else if entry.recreated() && entry.content_matches_base == Some(false) {
            "M"
        } else if entry.properties.changed() && entry.state.label().is_empty() {
            "P"
        } else {
            entry.state.label()
        };
        let color = match entry.state {
            _ if entry.conflict.is_some() => Color::Error,
            _ if entry.partner().is_some() || label == "M" => Color::Warning,
            State::Modified | State::Merged | State::Replaced => Color::Warning,
            State::Added | State::Unversioned => Color::Success,
            State::Conflicted | State::Deleted | State::Missing => Color::Error,
            _ => Color::Muted,
        };
        let lock = lock
            .or(Some(entry))
            .filter(|entry| entry.local_lock.is_some() || entry.remote_lock.is_some());
        let title = if let Some(lock) = lock {
            let owner = lock
                .remote_lock
                .as_ref()
                .or(lock.local_lock.as_ref())
                .map(|lock| lock.owner.as_str())
                .unwrap_or_default();
            format!(
                "SVN · {} {owner}",
                crate::tree::lock_label(lock.lock_state())
            )
        } else {
            match label {
                "R+M" => "SVN · Moved and edited".into(),
                "R" if entry.partner().is_some() => "SVN · Moved".into(),
                "M" if entry.recreated() => "SVN · Recreated".into(),
                _ => format!("SVN · {:?}", entry.state),
            }
        };
        Some(
            h_flex()
                .id("svn-state")
                .gap_0p5()
                .tooltip(ui::Tooltip::text(title))
                .when(!label.is_empty(), |body| {
                    body.child(Label::new(label).size(LabelSize::XSmall).color(color))
                })
                .when(entry.incoming.changed(), |body| {
                    body.child(Label::new("↓").size(LabelSize::XSmall).color(Color::Accent))
                })
                .when_some(lock, |body, lock| {
                    body.child(
                        Icon::new(IconName::Lock)
                            .size(IconSize::XSmall)
                            .color(crate::tree::lock_color(lock.lock_state())),
                    )
                })
                .into_any_element(),
        )
    }

    fn context_menu(
        &self,
        menu: ui::ContextMenu,
        id: project::WorktreeId,
        path: &util::rel_path::RelPath,
        directory: bool,
        cx: &App,
    ) -> ui::ContextMenu {
        use crate::commands::Command;
        let Some((browser, path)) = self.lookup(id, path, cx) else {
            return menu;
        };
        let repo = browser.read(cx).repository.read(cx);
        let entry = repo
            .snapshot
            .entries
            .binary_search_by(|entry| entry.path.cmp(&path))
            .ok()
            .and_then(|index| repo.snapshot.entries.get(index))
            .or_else(|| repo.locks.get(&path))
            .cloned();
        let changed = entry.as_ref().is_some_and(|entry| entry.changed());
        let versioned = entry
            .as_ref()
            .is_none_or(|entry| entry.versioned && !entry.external);
        let row = Some(crate::tree::Row::path(path, entry, directory, 0, false));
        let browser = browser.downgrade();
        menu.submenu("SVN", move |menu, _, _| {
            let mut entries = Vec::new();
            if versioned {
                entries.extend([
                    ("Compare with BASE", Command::Diff),
                    ("Show History", Command::FileLog),
                ]);
            }
            if versioned && !directory {
                entries.extend([
                    ("Blame", Command::Blame),
                    ("Check Lock", Command::CheckLock),
                    ("Lock…", Command::Lock),
                    ("Unlock…", Command::Unlock),
                ]);
            } else if directory && versioned {
                entries.push(("Edit svn:global-ignores…", Command::FolderIgnores));
            }
            if changed {
                entries.extend([
                    ("Show in Changes", Command::ShowChanges),
                    ("Stash…", Command::Stash),
                    ("Discard Changes…", Command::Discard),
                ]);
            }
            if versioned {
                entries.push(("Properties", Command::Properties));
            }
            entries.push(("Add Ignore Pattern…", Command::Ignore));
            crate::commands::menu_entries(menu, &browser, &row, &entries)
        })
    }
}
