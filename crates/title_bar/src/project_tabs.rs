use gpui::{
    App, Context, Entity, EntityId, Focusable, MouseButton, Role, ScrollHandle, WeakEntity, Window,
};
use recent_projects::sidebar_recent_projects::SidebarRecentProjects;
use ui::{ButtonSize, IconButtonShape, PopoverMenu, Tooltip, prelude::*};
use workspace::{MultiWorkspace, OpenMode, ProjectGroupKey, notifications::NotifyTaskExt as _};

pub(super) struct ProjectTabs {
    multi_workspace: WeakEntity<MultiWorkspace>,
    scroll_handle: ScrollHandle,
    reveal_active: bool,
}

#[derive(Clone)]
struct DraggedProjectTab {
    multi_workspace_id: EntityId,
    key: ProjectGroupKey,
    index: usize,
    label: SharedString,
}

impl Render for DraggedProjectTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .max_w(rems(14.))
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(cx.theme().colors().elevated_surface_background)
            .shadow_sm()
            .child(
                Label::new(self.label.clone())
                    .size(LabelSize::Small)
                    .truncate(),
            )
    }
}

impl ProjectTabs {
    pub(super) fn new(
        multi_workspace: &Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(multi_workspace, |this, _, _, cx| {
            this.reveal_active = true;
            cx.notify();
        })
        .detach();
        cx.observe_window_bounds(window, |this, _, cx| {
            this.reveal_active = true;
            cx.notify();
        })
        .detach();
        Self {
            multi_workspace: multi_workspace.downgrade(),
            scroll_handle: ScrollHandle::new(),
            reveal_active: true,
        }
    }

    fn activate(&self, key: &ProjectGroupKey, window: &mut Window, cx: &mut App) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        multi_workspace.update(cx, |multi_workspace, cx| {
            if let Some(workspace) = multi_workspace.last_active_workspace_for_group(key, cx) {
                multi_workspace.activate(workspace, None, window, cx);
                return;
            }

            // Restored groups can exist before any of their workspaces have been loaded.
            let current = multi_workspace.workspace().clone();
            let modal_workspace = current.clone();
            let task = multi_workspace.find_or_create_workspace(
                key.path_list().clone(),
                key.host().cloned(),
                Some(key.clone()),
                move |options, window, cx| {
                    remote_connection::connect_with_modal(&modal_workspace, options, window, cx)
                },
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            );
            let workspace = current.downgrade();
            window
                .spawn(cx, async move |mut cx| {
                    let result = task.await;
                    remote_connection::dismiss_connection_modal(&current, &mut cx);
                    result
                })
                .detach_and_notify_err(workspace, window, cx);
        });
    }

    fn close(&self, key: &ProjectGroupKey, window: &mut Window, cx: &mut App) {
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().downgrade();
                multi_workspace
                    .remove_project_group(key, window, cx)
                    .detach_and_notify_err(workspace, window, cx);
            });
        }
    }

    fn move_tab(&self, dragged: &DraggedProjectTab, target: &ProjectGroupKey, cx: &mut App) {
        if dragged.multi_workspace_id != self.multi_workspace.entity_id() || dragged.key == *target
        {
            return;
        }
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.retain_active_workspace(cx);
                let keys = multi_workspace.project_group_keys();
                if let Some(from) = keys.iter().position(|key| *key == dragged.key)
                    && let Some(to) = keys.iter().position(|key| key == target)
                {
                    multi_workspace.move_project_group_to_index(from, to, cx);
                }
            });
        }
    }

    fn render_tab(
        &self,
        index: usize,
        key: &ProjectGroupKey,
        label: SharedString,
        active: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mut tooltip = key
            .path_list()
            .ordered_paths()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(host) = key.host() {
            tooltip = format!("{}\n{tooltip}", host.display_name());
        }
        let dragged = DraggedProjectTab {
            multi_workspace_id: self.multi_workspace.entity_id(),
            key: key.clone(),
            index,
            label: label.clone(),
        };
        let group = SharedString::from(format!("project-tab-{index}"));
        let colors = cx.theme().colors();
        let (background, hover_background) = if active {
            (
                colors.text_accent.opacity(0.13),
                colors.text_accent.opacity(0.18),
            )
        } else {
            (colors.text.opacity(0.04), colors.text.opacity(0.08))
        };
        h_flex()
            .id(("project-tab", index))
            .debug_selector(move || format!("project-tab-{index}"))
            .role(Role::Tab)
            .aria_label(label.clone())
            .aria_selected(active)
            .tab_index(0)
            .group(group.clone())
            .flex_none()
            .h_6()
            .min_w(rems(4.5))
            .max_w(rems(14.))
            .pl_5()
            .pr_0p5()
            .gap_0p5()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .bg(background)
            .hover(move |style| style.bg(hover_background))
            .tooltip(Tooltip::text(tooltip))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener({
                let key = key.clone();
                move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.activate(&key, window, cx);
                }
            }))
            .on_drag(dragged, |tab, _, _, cx| cx.new(|_| tab.clone()))
            .drag_over::<DraggedProjectTab>(move |style, tab, _, cx| {
                if index == tab.index {
                    return style;
                }
                let style = style
                    .bg(cx.theme().colors().drop_target_background)
                    .border_color(cx.theme().colors().drop_target_border);
                if index < tab.index {
                    style.border_l_2()
                } else {
                    style.border_r_2()
                }
            })
            .on_drop(cx.listener({
                let key = key.clone();
                move |this, tab: &DraggedProjectTab, _, cx| this.move_tab(tab, &key, cx)
            }))
            .child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .when(!active, |label| {
                        label.color(Color::Custom(colors.text.opacity(0.78)))
                    })
                    .truncate(),
            )
            .child(
                div()
                    .debug_selector(move || format!("close-project-tab-{index}"))
                    .flex_none()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        IconButton::new("close-project", IconName::Close)
                            .aria_label("Close Project")
                            .shape(IconButtonShape::Square)
                            .size(ButtonSize::Compact)
                            .icon_size(IconSize::XSmall)
                            .visible_on_hover(group)
                            .tooltip(Tooltip::text("Close Project"))
                            .on_click(cx.listener({
                                let key = key.clone();
                                move |this, _, window, cx| this.close(&key, window, cx)
                            })),
                    ),
            )
    }
}

impl Render for ProjectTabs {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return div().into_any_element();
        };
        let multi_workspace = multi_workspace.read(cx);
        let workspace = multi_workspace.workspace();
        let active = multi_workspace.project_group_key_for_workspace(workspace, cx);
        let mut keys = multi_workspace.project_group_keys();
        // The sidebar prepends new groups. Mirror its order only in the title bar.
        keys.reverse();
        // The first project may be transient until another project is opened.
        if !active.path_list().is_empty() && !keys.contains(&active) {
            keys.push(active.clone());
        }
        let active_index = keys.iter().position(|key| *key == active);
        if std::mem::take(&mut self.reveal_active)
            && let Some(index) = active_index
        {
            self.scroll_handle.scroll_to_item(index);
        }

        let mut paths = keys
            .iter()
            .flat_map(|key| key.path_list().paths().iter().cloned())
            .collect::<Vec<_>>();
        paths.sort_unstable();
        paths.dedup();
        let details = util::disambiguate::compute_disambiguation_details(&paths, |path, detail| {
            project::path_suffix(path, detail)
        });
        let details = paths.into_iter().zip(details).collect();
        let focus_handle = workspace.read(cx).focus_handle(cx);
        let workspace = workspace.downgrade();
        let tabs = h_flex()
            .id("project-tabs")
            // Windows checks all hitboxes for caption drags, including those behind
            // block_mouse_except_scroll. Occlude at the scroll container itself.
            .occlude()
            .role(Role::TabList)
            .aria_label("Projects")
            .debug_selector(|| "project-tabs".into())
            .min_w_0()
            .h_full()
            .gap_1()
            .overflow_x_scroll()
            .track_scroll(&self.scroll_handle)
            .children(keys.iter().enumerate().map(|(index, key)| {
                self.render_tab(
                    index,
                    key,
                    key.display_name(&details),
                    active_index == Some(index),
                    cx,
                )
            }));
        let add = PopoverMenu::new("add-project-menu")
            .menu(move |window, cx| {
                Some(SidebarRecentProjects::popover(
                    workspace.clone(),
                    keys.clone(),
                    focus_handle.clone(),
                    window,
                    cx,
                ))
            })
            .trigger_with_tooltip(
                IconButton::new("add-project", IconName::Plus)
                    .aria_label("Add Project")
                    .icon_size(IconSize::Small),
                Tooltip::text("Add Project"),
            )
            .anchor(gpui::Anchor::TopLeft);

        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pr_8()
            .gap_1()
            .child(tabs)
            .child(
                div()
                    .debug_selector(|| "add-project".into())
                    .flex_none()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(add),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use settings::SettingsStore;
    use std::path::Path;
    use workspace::{AppState, Workspace};

    async fn init_project_tabs(
        cx: &mut TestAppContext,
    ) -> (Entity<MultiWorkspace>, &mut VisualTestContext) {
        let app_state = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let app_state = AppState::test(cx);
            command_palette_hooks::init(cx);
            call::init(app_state.client.clone(), app_state.user_store.clone(), cx);
            crate::init(cx);
            app_state
        });
        let path = Path::new(util::path!("/alpha"));
        app_state
            .fs
            .create_dir(path)
            .await
            .expect("create first project");
        let project = Project::test(app_state.fs.clone(), [path], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.run_until_parked();
        (multi_workspace, cx)
    }

    async fn add_project(
        multi_workspace: &Entity<MultiWorkspace>,
        path: &Path,
        cx: &mut VisualTestContext,
    ) -> Entity<Workspace> {
        let fs = multi_workspace.read_with(cx, |multi_workspace, cx| {
            multi_workspace.workspace().read(cx).app_state().fs.clone()
        });
        fs.create_dir(path).await.expect("create test project");
        let workspace = multi_workspace
            .update_in(cx, |multi_workspace, window, cx| {
                multi_workspace.open_project(
                    vec![path.to_path_buf()],
                    OpenMode::Activate,
                    window,
                    cx,
                )
            })
            .await
            .expect("open project");
        cx.run_until_parked();
        workspace
    }

    #[gpui::test]
    async fn test_project_tabs_without_sidebar(cx: &mut TestAppContext) {
        let (multi_workspace, cx) = init_project_tabs(cx).await;
        let initial = multi_workspace.read_with(cx, |multi_workspace, _| {
            assert!(!multi_workspace.sidebar_open());
            assert!(!multi_workspace.active_workspace_is_retained());
            multi_workspace.workspace().clone()
        });
        assert!(cx.debug_bounds("project-tab-0").is_some());
        assert!(cx.debug_bounds("project-tab-1").is_none());
        assert!(cx.debug_bounds("add-project").is_some());

        let second = add_project(&multi_workspace, Path::new(util::path!("/bravo")), cx).await;
        let third = add_project(&multi_workspace, Path::new(util::path!("/charlie")), cx).await;
        let tab = cx.debug_bounds("project-tab-0").expect("initial tab");
        let newest = cx.debug_bounds("project-tab-2").expect("newest tab");
        assert!(tab.right() < newest.left());
        cx.simulate_click(tab.center(), Default::default());
        cx.simulate_click(newest.center(), Default::default());
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &third);
        });
        cx.simulate_click(tab.center(), Default::default());
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &initial);
            assert!(!multi_workspace.sidebar_open());
        });

        let start = cx
            .debug_bounds("project-tab-2")
            .expect("third tab")
            .center();
        let end = cx
            .debug_bounds("project-tab-0")
            .expect("initial tab")
            .center();
        cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
        multi_workspace.read_with(cx, |multi_workspace, cx| {
            assert_eq!(
                multi_workspace.project_group_keys(),
                [&second, &initial, &third]
                    .map(|workspace| workspace.read(cx).project_group_key(cx))
            );
            assert_eq!(multi_workspace.workspace(), &initial);
        });

        let close = cx
            .debug_bounds("close-project-tab-2")
            .expect("close button");
        cx.simulate_mouse_move(close.center(), None, Default::default());
        cx.simulate_click(close.center(), Default::default());
        multi_workspace.read_with(cx, |multi_workspace, cx| {
            assert_eq!(multi_workspace.workspace(), &initial);
            assert_eq!(
                multi_workspace.project_group_keys(),
                [&initial, &third].map(|workspace| workspace.read(cx).project_group_key(cx))
            );
            assert!(!multi_workspace.sidebar_open());
        });
        assert!(cx.debug_bounds("project-tab-2").is_none());

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.title_bar.get_or_insert_default().show_project_tabs = Some(false);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("project-tabs").is_none());
        assert!(cx.debug_bounds("project-tabs-separator").is_none());
        assert!(cx.debug_bounds("add-project").is_none());
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.project_group_keys().len(), 2);
            assert!(!multi_workspace.sidebar_open());
        });

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                let title_bar = settings.title_bar.get_or_insert_default();
                title_bar.show_project_tabs = Some(true);
                title_bar.show_project_items = Some(false);
                title_bar.show_menus = Some(true);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("project-tabs-separator").is_none());
        assert!(cx.debug_bounds("project-tab-1").is_some());
        assert!(cx.debug_bounds("add-project").is_some());
    }

    #[gpui::test]
    async fn test_project_tabs_with_only_the_worktree_name(cx: &mut TestAppContext) {
        let (multi_workspace, cx) = init_project_tabs(cx).await;
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                let title_bar = settings.title_bar.get_or_insert_default();
                title_bar.show_menus = Some(false);
                title_bar.show_project_items = Some(false);
                title_bar.show_branch_name = Some(false);
                title_bar.show_worktree_name = Some(true);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("project-tabs-separator").is_none());

        let fs = multi_workspace.read_with(cx, |multi_workspace, cx| {
            multi_workspace.workspace().read(cx).app_state().fs.clone()
        });
        let path = Path::new(util::path!("/with-git"));
        fs.create_dir(&path.join(".git"))
            .await
            .expect("create repository");
        add_project(&multi_workspace, path, cx).await;
        assert!(cx.debug_bounds("project-tabs-separator").is_some());
        assert!(cx.debug_bounds("project-tab-1").is_some());
    }

    #[gpui::test]
    async fn test_cancel_closing_project_tab_with_unsaved_changes(cx: &mut TestAppContext) {
        let (multi_workspace, cx) = init_project_tabs(cx).await;
        let workspace = add_project(&multi_workspace, Path::new(util::path!("/a")), cx).await;
        let dirty = cx.new(|cx| workspace::item::test::TestItem::new(cx).with_dirty(true));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(dirty.clone()), None, true, window, cx);
        });
        cx.run_until_parked();
        let tab = cx
            .debug_bounds("project-tab-1")
            .expect("short project name");
        let close = cx
            .debug_bounds("close-project-tab-1")
            .expect("close button");
        assert!(close.left() > tab.center().x);
        cx.simulate_mouse_move(close.center(), None, Default::default());
        cx.simulate_click(close.center(), Default::default());
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        multi_workspace.read_with(cx, |multi_workspace, cx| {
            assert_eq!(multi_workspace.workspace(), &workspace);
            assert_eq!(multi_workspace.project_group_keys().len(), 2);
            assert_eq!(
                workspace
                    .read(cx)
                    .active_item(cx)
                    .map(|item| item.item_id()),
                Some(dirty.entity_id())
            );
            assert!(!multi_workspace.sidebar_open());
        });
    }

    #[gpui::test]
    async fn test_project_tabs_add_menu(cx: &mut TestAppContext) {
        let (multi_workspace, cx) = init_project_tabs(cx).await;
        cx.update(|_, cx| editor::init(cx));
        let add = cx.debug_bounds("add-project").expect("add button");
        cx.simulate_click(add.center(), Default::default());
        cx.update(|window, _| {
            assert!(
                window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("SidebarRecentProjects"))
            );
        });
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert!(!multi_workspace.sidebar_open());
            assert!(!multi_workspace.active_workspace_is_retained());
        });
    }

    #[gpui::test]
    async fn test_project_tabs_restore_and_close(cx: &mut TestAppContext) {
        let (multi_workspace, cx) = init_project_tabs(cx).await;
        let (initial, fs) = multi_workspace.read_with(cx, |multi_workspace, cx| {
            let initial = multi_workspace.workspace().clone();
            let fs = initial.read(cx).app_state().fs.clone();
            (initial, fs)
        });
        let path = Path::new(util::path!("/restored"));
        fs.create_dir(path).await.expect("create restored project");
        let key = workspace::ProjectGroupKey::new(None, util::path_list::PathList::new(&[path]));
        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.restore_project_groups(
                vec![
                    workspace::SerializedProjectGroupState {
                        key: key.clone(),
                        expanded: false,
                    },
                    workspace::SerializedProjectGroupState {
                        key: initial.read(cx).project_group_key(cx),
                        expanded: true,
                    },
                ],
                cx,
            );
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("project-tab-2").is_none());
        let tab = cx.debug_bounds("project-tab-1").expect("restored tab");
        cx.simulate_click(tab.center(), Default::default());
        multi_workspace.read_with(cx, |multi_workspace, cx| {
            assert_eq!(
                multi_workspace.workspace().read(cx).project_group_key(cx),
                key
            );
            assert_eq!(multi_workspace.project_group_keys().len(), 2);
            assert!(!multi_workspace.sidebar_open());
        });
        let close = cx
            .debug_bounds("close-project-tab-1")
            .expect("close button");
        cx.simulate_mouse_move(close.center(), None, Default::default());
        cx.simulate_click(close.center(), Default::default());
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &initial);
            assert_eq!(multi_workspace.project_group_keys().len(), 1);
            assert!(!multi_workspace.sidebar_open());
        });

        let close = cx
            .debug_bounds("close-project-tab-0")
            .expect("last tab close button");
        cx.simulate_mouse_move(close.center(), None, Default::default());
        cx.simulate_click(close.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("project-tab-0").is_none());
        assert!(cx.debug_bounds("add-project").is_some());
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert!(multi_workspace.project_group_keys().is_empty());
            assert!(!multi_workspace.sidebar_open());
        });
    }

    #[gpui::test]
    async fn test_project_tabs_overflow(cx: &mut TestAppContext) {
        let (multi_workspace, cx) = init_project_tabs(cx).await;
        let initial =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.simulate_resize(gpui::size(px(720.), px(600.)));
        let mut newest = initial.clone();
        for path in [
            util::path!("/bravo/long-project-name"),
            util::path!("/charlie/long-project-name"),
            util::path!("/delta/long-project-name"),
            util::path!("/echo/long-project-name"),
        ] {
            newest = add_project(&multi_workspace, Path::new(path), cx).await;
        }
        let tabs = cx.debug_bounds("project-tabs").expect("tabs");
        let separator = cx
            .debug_bounds("project-tabs-separator")
            .expect("separator");
        assert_eq!(separator.size, gpui::size(px(1.), px(18.)));
        assert_eq!(tabs.left() - separator.right(), px(12.));
        let first = cx.debug_bounds("project-tab-0").expect("first tab");
        let last = cx.debug_bounds("project-tab-4").expect("last tab");
        assert!(first.left() < tabs.left());
        assert!(last.left() >= tabs.left() && last.right() <= tabs.right());
        let add = cx.debug_bounds("add-project").expect("add button");
        assert!(tabs.right() <= add.left() && add.right() <= px(720.));
        cx.simulate_event(gpui::ScrollEvent {
            position: tabs.center(),
            delta: gpui::ScrollDelta::Lines(gpui::point(0., 3.)),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        let scrolled = cx.debug_bounds("project-tab-0").expect("scrolled tab");
        assert!(scrolled.left() > first.left());
        assert_eq!(cx.debug_bounds("project-tabs-separator"), Some(separator));
        assert_eq!(cx.debug_bounds("add-project"), Some(add));
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.activate(initial, None, window, cx);
        });
        cx.run_until_parked();
        let tabs = cx.debug_bounds("project-tabs").expect("tabs");
        let first = cx.debug_bounds("project-tab-0").expect("initial tab");
        assert!(first.left() >= tabs.left() && first.right() <= tabs.right());
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.activate(newest, None, window, cx);
        });
        cx.run_until_parked();
        let tabs = cx.debug_bounds("project-tabs").expect("tabs");
        let last = cx.debug_bounds("project-tab-4").expect("active tab");
        assert!(
            last.left() >= tabs.left() && last.right() <= tabs.right(),
            "{last:?} outside {tabs:?}"
        );
        cx.simulate_resize(gpui::size(px(540.), px(600.)));
        cx.run_until_parked();
        let tabs = cx.debug_bounds("project-tabs").expect("narrower tabs");
        let last = cx.debug_bounds("project-tab-4").expect("active tab");
        assert!(
            last.left() >= tabs.left() && last.right() <= tabs.right(),
            "{last:?} outside {tabs:?}"
        );

        add_project(
            &multi_workspace,
            Path::new(util::path!(
                "/project-with-a-long-name-that-would-fill-the-title-bar"
            )),
            cx,
        )
        .await;
        let tabs = cx
            .debug_bounds("project-tabs")
            .expect("tabs next to long name");
        let add = cx.debug_bounds("add-project").expect("add button");
        assert!(tabs.size.width >= last.size.width);
        assert!(tabs.right() <= add.left() && add.right() <= px(540.));
    }
}
