use crate::{Browser, Registry, Workspace};
use anyhow::Result;
use editor::Editor;
use futures::channel::oneshot;
use gpui::{AppContext as _, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable};
use std::collections::BTreeMap;
use ui::{Checkbox, prelude::*};
use util::ResultExt as _;
use workspace::ModalView;

pub(super) const DESTINATION: &str = "New or empty local folder";

pub(super) fn resume(workspace: &Entity<Workspace>, window: &mut Window, cx: &mut App) {
    // Workspace activation normally focuses a pane. Never leave keyboard input
    // routed to a buffer behind a visible SVN sign-in form.
    let workspace = workspace.read(cx);
    let focus = if let Some(progress) = workspace.active_modal::<TransferProgress>(cx) {
        let progress = progress.read(cx);
        if let Some(fields) = &progress.sign_in {
            if fields.username.read(cx).text(cx).is_empty() {
                fields.username.focus_handle(cx)
            } else {
                fields.password.focus_handle(cx)
            }
        } else {
            progress.focus.clone()
        }
    } else if let Some(dialog) = workspace.active_modal::<Dialog>(cx) {
        let dialog = dialog.read(cx);
        if let Some(password) = dialog.editor("Password")
            && dialog
                .editor("Username")
                .is_some_and(|username| !username.read(cx).text(cx).is_empty())
        {
            password.focus_handle(cx)
        } else {
            dialog.focus_handle(cx)
        }
    } else {
        return;
    };
    window.focus(&focus, cx);
}

#[derive(Default)]
pub struct Answers {
    text: BTreeMap<&'static str, String>,
    flags: BTreeMap<String, bool>,
}

impl Answers {
    pub fn text(&mut self, name: &str) -> String {
        self.text.remove(name).unwrap_or_default()
    }
    pub fn checked(&self, name: &str) -> bool {
        self.flags.get(name).copied().unwrap_or_default()
    }
}

pub struct Form {
    title: &'static str,
    confirm: &'static str,
    detail: String,
    fields: Vec<(&'static str, String, bool)>,
    advanced_after: Option<usize>,
    flags: Vec<(String, bool)>,
    moves: BTreeMap<usize, (String, String)>,
}

impl Form {
    pub fn new(title: &'static str, confirm: &'static str) -> Self {
        Self {
            title,
            confirm,
            detail: String::new(),
            fields: Vec::new(),
            flags: Vec::new(),
            advanced_after: None,
            moves: BTreeMap::new(),
        }
    }
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
    pub fn field(mut self, label: &'static str, value: impl Into<String>) -> Self {
        self.fields.push((label, value.into(), false));
        self
    }
    pub fn secret(mut self) -> Self {
        self.fields.push(("Password", String::new(), true));
        self
    }
    pub fn check(mut self, label: impl Into<String>, value: bool) -> Self {
        self.flags.push((label.into(), value));
        self
    }

    pub fn move_choice(mut self, label: &str, pair: &svn::RenamePair) -> Self {
        self.moves.insert(
            self.flags.len(),
            (
                svn::path_key(&pair.source),
                svn::path_key(&pair.destination),
            ),
        );
        self.check(label, pair.recommended)
    }

    pub fn advanced(mut self) -> Self {
        self.advanced_after = Some(self.flags.len());
        self
    }
    pub fn show(
        self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> oneshot::Receiver<Answers> {
        let (sender, receiver) = oneshot::channel();
        // Toggling a second Dialog closes the first one and loses the user's edits.
        if workspace.active_modal::<Dialog>(cx).is_some() {
            return receiver;
        }
        workspace.toggle_modal(window, cx, move |window, cx| {
            let fields: Vec<_> = self
                .fields
                .into_iter()
                .map(|(label, text, secret)| {
                    let editor = cx.new(|cx| {
                        let mut editor = match label {
                            "Patterns" => Editor::auto_height(5, 12, window, cx),
                            "Message" | "Value" => Editor::auto_height(2, 5, window, cx),
                            _ => Editor::single_line(window, cx),
                        };
                        editor.set_masked(secret, cx);
                        editor.set_use_autoclose(false);
                        editor.set_text(text, window, cx);
                        editor
                    });
                    (label, editor)
                })
                .collect();
            let field = |name| {
                fields
                    .iter()
                    .find(|(label, _)| *label == name)
                    .map(|(_, editor)| editor.clone())
            };
            let mut suggestion = None;
            if let (Some(url), Some(destination)) = (field("Repository URL"), field(DESTINATION)) {
                let parent = destination.read(cx).text(cx);
                if !parent.is_empty() {
                    let suggest = move |url: &str| {
                        svn::checkout_folder_name(url)
                            .map(|name| {
                                std::path::Path::new(&parent)
                                    .join(name)
                                    .display()
                                    .to_string()
                            })
                            .unwrap_or_else(|| parent.clone())
                    };
                    let mut previous = suggest(&url.read(cx).text(cx));
                    destination.update(cx, |destination, cx| {
                        destination.set_text(previous.clone(), window, cx)
                    });
                    suggestion = Some(cx.subscribe_in(
                        &url,
                        window,
                        move |this: &mut Dialog, url, event, window, cx| {
                            if matches!(event, editor::EditorEvent::Edited { .. }) {
                                if destination.read(cx).text(cx) != previous {
                                    this.suggestion = None;
                                    return;
                                }
                                previous = suggest(&url.read(cx).text(cx));
                                destination.update(cx, |destination, cx| {
                                    destination.set_text(previous.clone(), window, cx)
                                });
                            }
                        },
                    ));
                }
            }
            Dialog {
                focus: cx.focus_handle(),
                sender: Some(sender),
                title: self.title,
                confirm: self.confirm,
                detail: self.detail,
                fields,
                flags: self.flags,
                moves: self.moves,
                advanced_after: self.advanced_after,
                expanded: false,
                suggestion,
                picker_error: None,
            }
        });
        receiver
    }
}

pub(super) fn confirm_stop(
    job: std::sync::Arc<svn::Job>,
    destination: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let answer = window.prompt(
        gpui::PromptLevel::Warning,
        "Force stop the SVN worker?",
        Some(&format!("{destination}\n\nAn interrupted write can leave partial changes or a locked working copy. Check SVN status and history before retrying. Cleanup may be necessary.")),
        &["Force Stop", "Keep Waiting"],
        cx,
    );
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        if matches!(answer.await, Ok(0))
            && let Err(error) = job.force_stop()
        {
            handle
                .update(cx, |_, window, cx| {
                    drop(window.prompt(
                        gpui::PromptLevel::Warning,
                        "Could not stop SVN",
                        Some(&format!("{error:#}")),
                        &["Close"],
                        cx,
                    ));
                })
                .log_err();
        }
    })
    .detach();
}

#[derive(Clone, Copy)]
pub(super) enum Transfer {
    Checkout,
    Update,
}

pub(super) struct TransferHandle {
    workspace: gpui::WeakEntity<Workspace>,
    progress: gpui::WeakEntity<TransferProgress>,
}

impl TransferHandle {
    pub(super) fn finish(self, cx: &mut App) {
        cx.global_mut::<Registry>()
            .transfers
            .remove(&self.workspace.entity_id());
        if let Some(progress) = self.progress.upgrade() {
            progress.update(cx, |progress, cx| {
                progress.complete = true;
                cx.emit(DismissEvent);
            });
        }
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |_, cx| cx.notify());
        }
    }
}

struct TransferSignIn {
    request: svn::AuthChallenge,
    username: Entity<Editor>,
    password: Entity<Editor>,
}

pub struct TransferProgress {
    focus: FocusHandle,
    job: std::sync::Arc<svn::Job>,
    transfer: Transfer,
    destination: String,
    sign_in: Option<TransferSignIn>,
    message: Option<String>,
    complete: bool,
    _tick: gpui::Task<()>,
}

impl EventEmitter<DismissEvent> for TransferProgress {}
impl Drop for TransferProgress {
    fn drop(&mut self) {
        if !self.complete && !self.job.cancelled() {
            self.job.cancel().log_err();
        }
    }
}

impl Focusable for TransferProgress {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ModalView for TransferProgress {
    fn on_before_dismiss(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        workspace::DismissDecision::Dismiss(self.complete || self.job.cancelled())
    }
}

impl TransferProgress {
    pub(super) fn show(
        workspace: &mut Workspace,
        job: std::sync::Arc<svn::Job>,
        transfer: Transfer,
        destination: String,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<TransferHandle> {
        let id = cx.entity_id();
        if !crate::displayed(workspace, cx)
            || cx.global::<Registry>().transfers.contains_key(&id)
            || workspace.active_modal::<Self>(cx).is_some()
        {
            return None;
        }
        let owner = cx.weak_entity();
        workspace.toggle_modal(window, cx, |window, cx| {
            Self::new(
                job.clone(),
                owner.clone(),
                transfer,
                destination.clone(),
                window,
                cx,
            )
        });
        let progress = workspace.active_modal::<Self>(cx)?.downgrade();
        // A cancelled modal can be hidden while the server is still blocking.
        // Keep Cancel routed to this job even if the panel switches working copies.
        cx.global_mut::<Registry>()
            .transfers
            .insert(id, (job, destination));
        cx.notify();
        Some(TransferHandle {
            workspace: owner,
            progress,
        })
    }

    pub(super) fn new(
        job: std::sync::Arc<svn::Job>,
        workspace: gpui::WeakEntity<Workspace>,
        transfer: Transfer,
        destination: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tick = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| {
                        if this.complete {
                            return true;
                        }
                        let Some(workspace) = workspace.upgrade() else {
                            this.job.cancel().log_err();
                            return true;
                        };
                        this.refresh(&workspace, this.job.auth_challenge(), window, cx);
                        false
                    })
                    .unwrap_or(true)
                {
                    break;
                }
            }
        });
        Self {
            focus: cx.focus_handle(),
            job,
            transfer,
            destination,
            sign_in: None,
            message: None,
            complete: false,
            _tick: tick,
        }
    }

    pub(super) fn refresh(
        &mut self,
        workspace: &Entity<Workspace>,
        challenge: Option<svn::AuthChallenge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let visible = crate::displayed(workspace.read(cx), cx);
        if self.job.cancelled() {
            self.clear_sign_in(visible, window, cx);
            self.message.get_or_insert_with(|| "Cancelling…".into());
        } else if visible
            && self.sign_in.is_none()
            && let Some(request) = challenge
        {
            self.ask_for_credentials(request, window, cx);
        }
        if visible {
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(super) fn has_sign_in(&self) -> bool {
        self.sign_in.is_some()
    }

    #[cfg(test)]
    pub(super) fn password_focused(&self, window: &Window, cx: &App) -> bool {
        self.sign_in.as_ref().is_some_and(|fields| {
            fields
                .password
                .focus_handle(cx)
                .contains_focused(window, cx)
        })
    }

    fn ask_for_credentials(
        &mut self,
        request: svn::AuthChallenge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let username = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(request.username.clone(), window, cx);
            editor.set_placeholder_text("Username", window, cx);
            editor.set_use_autoclose(false);
            editor
        });
        let password = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_masked(true, cx);
            editor.set_placeholder_text("Password", window, cx);
            editor.set_use_autoclose(false);
            editor
        });
        let first = if request.username.is_empty() {
            &username
        } else {
            &password
        };
        window.focus(&first.focus_handle(cx), cx);
        self.message = None;
        self.sign_in = Some(TransferSignIn {
            request,
            username,
            password,
        });
        cx.notify();
    }

    fn authenticate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(fields) = self.sign_in.as_ref() else {
            return;
        };
        let credentials = svn::Credentials {
            username: fields.username.read(cx).text(cx),
            password: fields.password.read(cx).text(cx),
        };
        match self.job.sign_in(&fields.request, credentials) {
            Ok(()) => {
                self.sign_in = None;
                self.message = None;
                window.focus(&self.focus, cx);
            }
            Err(error) => self.message = Some(format!("{error:#}")),
        }
        cx.notify();
    }

    fn clear_sign_in(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(fields) = self.sign_in.take()
            && visible
            && (fields
                .username
                .focus_handle(cx)
                .contains_focused(window, cx)
                || fields
                    .password
                    .focus_handle(cx)
                    .contains_focused(window, cx))
        {
            window.focus(&self.focus, cx);
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_sign_in(true, window, cx);
        self.message = Some(match self.job.cancel() {
            Ok(()) => "Cancelling…".into(),
            Err(error) => format!("Cancellation failed. {error:#}"),
        });
        cx.notify();
    }
}

impl Render for TransferProgress {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, action) = match self.transfer {
            Transfer::Checkout => ("SVN Checkout", "Checking out"),
            Transfer::Update => ("SVN Update", "Updating"),
        };
        let (current, total) = self.job.progress();
        let status = self.message.clone().unwrap_or_else(|| {
            if self.sign_in.is_some() {
                "Waiting for sign-in".into()
            } else if total > 0 {
                format!("{action} · {}%", current.saturating_mul(100) / total)
            } else {
                format!("{action} · {current} bytes received")
            }
        });
        v_flex()
            .key_context("SvnDialog")
            .w(px(440.))
            .gap_2()
            .p_3()
            .elevation_2(cx)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.authenticate(window, cx)))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if this.job.cancelled() {
                    cx.emit(DismissEvent);
                } else {
                    this.cancel(window, cx);
                }
            }))
            .child(Headline::new(title).size(HeadlineSize::Small))
            .child(Label::new(self.destination.clone()).color(Color::Muted))
            .when_some(self.job.checkout_progress(), |body, (received, path)| {
                let path = path.strip_prefix(&self.destination).unwrap_or(&path);
                body.child(Label::new(format!("{received} items received · {}", path.display()))
                    .size(LabelSize::Small).truncate().color(Color::Muted))
            })
            .when_some(self.sign_in.as_ref(), |body, fields| {
                let colors = cx.theme().colors();
                let realm: String = fields.request.realm.chars().map(|character| {
                    if character.is_control() || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                        ' '
                    } else { character }
                }).collect();
                body.child(Label::new(format!("Sign in to this realm · Attempt {} of 3", fields.request.attempt)))
                    .child(div().id("svn-transfer-realm").max_h(px(90.)).overflow_y_scroll().text_ui_sm(cx).child(realm))
                    .children([&fields.username, &fields.password].into_iter().map(|editor| {
                        div().w_full().border_1().border_color(colors.border).rounded_md().p_2()
                            .bg(colors.editor_background).child(editor.clone())
                    }))
                    .child(Label::new("Used for this operation only").size(LabelSize::Small).color(Color::Muted))
                    .child(Button::new("svn-authenticate-transfer", "Sign In")
                        .on_click(cx.listener(|this, _, window, cx| this.authenticate(window, cx))))
            })
            .child(
                h_flex()
                    .justify_between()
                    .gap_1()
                    .child(Label::new(status))
                    .when(self.job.cancelled(), |row| {
                        row.child(
                            Button::new("svn-hide-transfer", "Hide")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                        )
                    })
                    .child(
                        Button::new(
                            "svn-cancel-transfer",
                            if self.job.cancelled() {
                                "Force Stop…"
                            } else {
                                "Cancel"
                            },
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.job.cancelled() {
                                confirm_stop(this.job.clone(), &this.destination, window, cx);
                            } else {
                                this.cancel(window, cx);
                            }
                        })),
                    ),
            )
    }
}

impl Browser {
    pub fn ask(
        &mut self,
        form: Form,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut Self, Answers, &mut Window, &mut Context<Self>) -> Result<()> + 'static,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let identity = self.repository.read(cx).identity();
        let receiver = workspace.update(cx, |workspace, cx| form.show(workspace, window, cx));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = receiver.await else { return };
            this.update_in(cx, |this, window, cx| {
                if !this.active || identity != this.repository.read(cx).identity() {
                    this.message(
                        true,
                        "Working copy changed. Review the operation again.".into(),
                        cx,
                    );
                    return;
                }
                if let Err(error) = action(this, answer, window, cx) {
                    this.message(true, format!("{error:#}"), cx);
                }
            })
            .log_err();
        })
        .detach();
    }
}

pub(super) struct Dialog {
    focus: FocusHandle,
    sender: Option<oneshot::Sender<Answers>>,
    title: &'static str,
    confirm: &'static str,
    detail: String,
    fields: Vec<(&'static str, Entity<Editor>)>,
    flags: Vec<(String, bool)>,
    moves: BTreeMap<usize, (String, String)>,
    advanced_after: Option<usize>,
    expanded: bool,
    suggestion: Option<gpui::Subscription>,
    picker_error: Option<String>,
}

impl EventEmitter<DismissEvent> for Dialog {}
impl ModalView for Dialog {}
impl Focusable for Dialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.fields
            .first()
            .map(|(_, field)| field.focus_handle(cx))
            .unwrap_or_else(|| self.focus.clone())
    }
}

impl Dialog {
    fn toggle_option(&mut self, index: usize) {
        let Some((_, value)) = self.flags.get_mut(index) else {
            return;
        };
        *value = !*value;
        if *value && let Some((source, destination)) = self.moves.get(&index) {
            for (&other, (from, to)) in &self.moves {
                if other != index
                    && (from == source || to == destination)
                    && let Some((_, selected)) = self.flags.get_mut(other)
                {
                    *selected = false;
                }
            }
        }
    }

    fn checkbox(&self, index: usize, label: &str, checked: bool, cx: &Context<Self>) -> Checkbox {
        Checkbox::new(("svn-option", index), checked.into())
            .label(label.to_owned())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_option(index);
                cx.notify();
            }))
    }

    pub(super) fn editor(&self, label: &str) -> Option<Entity<Editor>> {
        self.fields
            .iter()
            .find(|(name, _)| *name == label)
            .map(|(_, field)| field.clone())
    }

    fn browse(&mut self, label: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose Folder".into()),
        });
        self.picker_error = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = picker
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Some(paths)) => {
                        if let Some(path) = paths.first()
                            && let Some(editor) = this.editor(label)
                        {
                            this.suggestion = None;
                            let path = if label == "New folder" {
                                path.join("stash")
                            } else {
                                path.to_owned()
                            };
                            editor.update(cx, |editor, cx| {
                                editor.set_text(path.display().to_string(), window, cx)
                            });
                            window.focus(&editor.focus_handle(cx), cx);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        this.picker_error = Some(format!("Could not choose a folder. {error:#}"))
                    }
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    #[cfg(test)]
    pub(super) fn details(&self) -> &str {
        &self.detail
    }

    #[cfg(test)]
    pub(super) fn accept_move(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        if !self.moves.contains_key(&index) {
            return false;
        }
        if self.flags.get(index).is_some_and(|(_, checked)| !checked) {
            self.toggle_option(index);
        }
        self.submit(cx);
        true
    }

    #[cfg(test)]
    pub(super) fn edit_patterns(
        &mut self,
        value: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<String> {
        use anyhow::Context as _;
        let field = self.editor("Patterns").context("Missing Patterns editor")?;
        let initial = field.read(cx).text(cx);
        if let Some(value) = value {
            field.update(cx, |field, cx| field.set_text(value, window, cx));
        } else {
            let (_, reset) = self.flags.first_mut().context("Missing reset option")?;
            *reset = true;
        }
        self.submit(cx);
        Ok(initial)
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take() {
            let text = self
                .fields
                .iter()
                .map(|(label, field)| (*label, field.read(cx).text(cx)))
                .collect();
            let flags = self.flags.iter().cloned().collect();
            sender.send(Answers { text, flags }).ok();
        }
        cx.emit(DismissEvent);
    }
}

impl Render for Dialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        v_flex()
            .key_context("SvnDialog")
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.submit(cx)))
            .elevation_2(cx)
            .w(px(520.).min(window.viewport_size().width * 0.9))
            .p_3()
            .gap_3()
            .child(Headline::new(self.title).size(HeadlineSize::Small))
            .child(
                v_flex()
                    .id("svn-form")
                    .max_h(window.viewport_size().height * 0.58)
                    .overflow_y_scroll()
                    .gap_2()
                    .when(!self.detail.is_empty(), |body| {
                        body.child(
                            div()
                                .text_ui_sm(cx)
                                .text_color(colors.text_muted)
                                .child(self.detail.clone()),
                        )
                    })
                    .children(self.fields.iter().map(|&(label, ref editor)| {
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .child(Label::new(label).size(LabelSize::Small))
                                    .when(
                                        matches!(label, DESTINATION | "Folder" | "New folder"),
                                        |header| {
                                            header.child(
                                                Button::new(
                                                    "browse-folder",
                                                    if label == "New folder" {
                                                        "Choose Parent…"
                                                    } else {
                                                        "Browse…"
                                                    },
                                                )
                                                .label_size(LabelSize::Small)
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.browse(label, window, cx)
                                                    },
                                                )),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .border_1()
                                    .border_color(colors.border)
                                    .rounded_md()
                                    .p_2()
                                    .bg(colors.editor_background)
                                    .child(editor.clone()),
                            )
                    }))
                    .when_some(self.picker_error.clone(), |body, error| {
                        body.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                    })
                    .children(
                        self.flags
                            .iter()
                            .enumerate()
                            .take(self.advanced_after.unwrap_or(self.flags.len()))
                            .map(|(index, (label, checked))| {
                                self.checkbox(index, label, *checked, cx)
                            }),
                    )
                    .when_some(self.advanced_after, |body, first| {
                        body.child(
                            h_flex().child(
                                Button::new("advanced-options", "Advanced")
                                    .start_icon(Icon::new(if self.expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    }))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.expanded = !this.expanded;
                                        cx.notify();
                                    })),
                            ),
                        )
                        .when(self.expanded, |body| {
                            body.children(self.flags.iter().enumerate().skip(first).map(
                                |(index, (label, checked))| {
                                    self.checkbox(index, label, *checked, cx)
                                },
                            ))
                        })
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .when(!self.detail.is_empty(), |footer| {
                        let text = self.detail.clone();
                        footer.child(Button::new("copy", "Copy Details").on_click(
                            move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()))
                            },
                        ))
                    })
                    .when(self.confirm != "Close", |footer| {
                        footer.child(
                            Button::new("cancel", "Cancel")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                        )
                    })
                    .child(
                        Button::new("confirm", self.confirm)
                            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}
