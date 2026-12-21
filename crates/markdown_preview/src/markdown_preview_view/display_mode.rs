use super::*;
use ui::Tooltip;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DisplayMode {
    Raw,
    Split,
    Preview,
}

impl DisplayMode {
    pub(super) fn initial(cx: &App) -> Self {
        if MarkdownPreviewSettings::get_global(cx).open_markdown_files_in_preview {
            Self::Preview
        } else {
            Self::Raw
        }
    }
}

impl MarkdownPreviewView {
    pub(super) fn owned_editor(&self) -> Option<&Entity<Editor>> {
        self.display_mode?;
        Some(&self.active_editor.as_ref()?.editor)
    }

    pub(super) fn visible_editor(&self) -> Option<&Entity<Editor>> {
        if self.display_mode == Some(DisplayMode::Preview) {
            return None;
        }
        self.owned_editor()
    }

    pub fn has_display_modes(&self) -> bool {
        self.display_mode.is_some()
    }

    pub(super) fn switch_display_mode(
        &mut self,
        mode: DisplayMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.display_mode = Some(mode);
        self.focus_handle(cx).focus(window, cx);
        window.refresh();
        cx.notify();
    }

    pub(super) fn wrap_editor(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        mode: DisplayMode,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(pane) = workspace.pane_for_item_id(editor.entity_id()) else {
            return;
        };
        let Some(index) = pane.read(cx).index_for_item(&editor) else {
            return;
        };
        let view = Self::create_markdown_view(workspace, editor.clone(), window, cx);
        view.update(cx, |view, _| view.display_mode = Some(mode));
        pane.update(cx, |pane, cx| {
            let pinned = pane.pinned_count();
            let temporary = pane.is_active_preview_item(editor.entity_id());
            pane.remove_item(editor.entity_id(), false, false, window, cx);
            pane.add_item(Box::new(view.clone()), true, true, Some(index), window, cx);
            if index < pinned {
                pane.set_pinned_count(pinned);
            }
            if temporary {
                pane.replace_preview_item_id(view.entity_id(), window, cx);
            }
        });
        cx.notify();
    }

    pub fn display_buttons(
        workspace: WeakEntity<Workspace>,
        editor: Entity<Editor>,
        view: Option<Entity<Self>>,
        cx: &App,
    ) -> AnyElement {
        let current = view
            .as_ref()
            .and_then(|view| view.read(cx).display_mode)
            .unwrap_or(DisplayMode::Raw);
        let mut buttons = h_flex();
        for (mode, id, icon, label) in [
            (
                DisplayMode::Raw,
                "markdown-raw",
                IconName::Code,
                "Show Markdown Source",
            ),
            (
                DisplayMode::Split,
                "markdown-split",
                IconName::Split,
                "Show Source and Preview Side by Side",
            ),
            (
                DisplayMode::Preview,
                "toggle-markdown-preview",
                IconName::Eye,
                "Preview Markdown (Alt-click to open in a separate pane)",
            ),
        ] {
            let workspace = workspace.clone();
            let editor = editor.clone();
            let view = view.clone();
            buttons = buttons.child(
                IconButton::new(id, icon)
                    .icon_size(IconSize::Small)
                    .style(ButtonStyle::Subtle)
                    .toggle_state(mode == current)
                    .tooltip(Tooltip::text(label))
                    .on_click(move |_, window, cx| {
                        let Some(workspace) = workspace.upgrade() else {
                            return;
                        };
                        if mode == DisplayMode::Preview && window.modifiers().alt {
                            workspace.update(cx, |workspace, cx| {
                                let id = view
                                    .as_ref()
                                    .map_or(editor.entity_id(), |view| view.entity_id());
                                if let Some(pane) = workspace.pane_for_item_id(id) {
                                    Self::open_preview_to_the_side_of_pane(
                                        workspace,
                                        editor.clone(),
                                        pane,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        } else if let Some(view) = &view {
                            view.update(cx, |view, cx| view.switch_display_mode(mode, window, cx));
                        } else if mode != DisplayMode::Raw {
                            workspace.update(cx, |workspace, cx| {
                                Self::wrap_editor(workspace, editor.clone(), mode, window, cx)
                            });
                        } else {
                            editor.focus_handle(cx).focus(window, cx);
                        }
                    }),
            );
        }
        buttons.into_any_element()
    }
}
