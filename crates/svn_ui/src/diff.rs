use crate::{dialog::Form, *};
use anyhow::{Context as _, Result, ensure};
use editor::{
    EditorSettings, HiddenUnstagedDiffHunkRenderer, MultiBuffer, SelectionEffects,
    SplittableEditor, scroll::Autoscroll,
};
use git_ui_core::file_diff_view::build_buffer_diff;
use gpui::{EventEmitter, FocusHandle, Focusable, ObjectFit, RenderImage, img};
use language::{Buffer, Capability, OffsetRangeExt as _, Point};
use std::{
    collections::BTreeSet,
    io::{Cursor, Write},
    sync::Arc,
};
use svn::{Annotation, Document, Operation};
use ui::prelude::*;
use workspace::{Item, item::ItemEvent, searchable::SearchableItemHandle};

#[derive(Default)]
pub(super) struct Navigation {
    generation: u64,
    delay: Option<gpui::Task<()>>,
    pub pending: Option<svn::Comparison>,
    pub running: Option<(u64, svn::Comparison)>,
    pub open_after: Option<svn::Comparison>,
}

impl Navigation {
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
        self.open_after = None;
        self.delay = None;
    }
}

impl Browser {
    pub(super) fn preview_is_current(&self, token: u64, window: &Window, cx: &App) -> bool {
        self.active
            && self.preview.generation == token
            && workspace::PreviewTabsSettings::get_global(cx).enabled
            && self
                .workspace
                .upgrade()
                .and_then(|workspace| workspace.read(cx).panel::<SvnPanel>(cx))
                .is_some_and(|panel| panel.focus_handle(cx).is_focused(window))
    }

    pub(super) fn schedule_preview(
        &mut self,
        comparison: svn::Comparison,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview.cancel();
        let token = self.preview.generation;
        self.preview.delay = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(140))
                .await;
            this.update_in(cx, |browser, window, cx| {
                if browser.preview_is_current(token, window, cx) {
                    browser.preview.pending = Some(comparison);
                    browser.try_preview(window, cx);
                }
            })
            .log_err();
        }));
    }

    pub(super) fn try_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.repository.read(cx).job.is_some() || self.preview.running.is_some() {
            return;
        }
        let Some(comparison) = self.preview.pending.take() else {
            return;
        };
        let token = self.preview.generation;
        if !self.preview_is_current(token, window, cx) {
            return;
        }
        self.run(
            Operation::Diff {
                comparison: comparison.clone(),
                limit: self.settings.diff_limit,
            },
            Vec::new(),
            window,
            cx,
        );
        if self.repository.read(cx).job.is_some() {
            self.preview.running = Some((token, comparison));
        }
    }

    pub(super) fn promote_preview(
        &self,
        comparison: &svn::Comparison,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let pane = workspace.read(cx).active_pane().clone();
        let Some(item) = pane
            .read(cx)
            .preview_item()
            .and_then(|item| item.downcast::<DiffView>())
        else {
            return false;
        };
        let view = item.read(cx);
        if view.browser.entity_id() != cx.entity_id()
            || view.status_version != self.repository.read(cx).version
            || view.data.after_label == "Unsaved editor"
            || !matches!(&view.operation, Operation::Diff { comparison: current, .. } if current == comparison)
        {
            return false;
        }
        pane.update(cx, |pane, cx| {
            pane.unpreview_item_if_preview(item.entity_id());
            if let Some(index) = pane.index_for_item(&item) {
                pane.activate_item(index, true, true, window, cx);
            }
            cx.notify();
        });
        true
    }
}

struct Text {
    before: Option<String>,
    after: String,
}

struct Change {
    line: u32,
    hunk: svn::TextHunk,
}

struct Pictures {
    old: Option<Arc<RenderImage>>,
    new: Option<Arc<RenderImage>>,
    difference: Option<Arc<RenderImage>>,
}

enum Preview {
    Text(Text),
    Image(Pictures),
    File,
}

struct Prepared {
    preview: Preview,
    info: String,
    properties: String,
}

fn description(bytes: &[u8], file: &svn::TextFile) -> String {
    let ending = if file.text.contains("\r\n") {
        "CRLF"
    } else if file.text.contains('\n') {
        "LF"
    } else if file.text.contains('\r') {
        "CR"
    } else {
        "No line breaks"
    };
    format!(
        "{}{} · {ending} · {} B",
        file.encoding.name(),
        if file.bom.is_empty() { "" } else { " BOM" },
        bytes.len()
    )
}

fn picture(data: &[u8]) -> Result<image::RgbaImage> {
    let mut image = image::ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    image.limits(limits);
    let mut pixels = image.decode()?.into_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(pixels)
}

fn rendered(pixels: image::RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]))
}

fn extension(path: &Path) -> String {
    path.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn spreadsheet(path: &Path) -> bool {
    matches!(extension(path).as_str(), "xls" | "xlsx" | "xlsb" | "xlsm")
}

fn property_changes(diff: &svn::Diff) -> String {
    let keys = diff
        .old_properties
        .keys()
        .chain(diff.new_properties.keys())
        .collect::<BTreeSet<_>>();
    let mut detail = String::new();
    for name in keys {
        let old = diff.old_properties.get(name);
        let new = diff.new_properties.get(name);
        if old == new {
            continue;
        }
        let display = |value: Option<&Vec<u8>>| {
            value.map_or_else(
                || "(absent)".into(),
                |bytes| String::from_utf8_lossy(bytes).into_owned(),
            )
        };
        detail.push_str(&format!(
            "{name}\n− {}\n+ {}\n\n",
            display(old),
            display(new)
        ));
    }
    detail
}

fn prepare(diff: &svn::Diff, options: ViewOptions) -> Result<Prepared> {
    let properties = property_changes(diff);
    let left = diff.before.as_deref();
    let right = diff.after.as_deref();
    let single = right.is_some()
        && (left == right
            || (left.is_none()
                && matches!(diff.after_label.as_str(), "Working copy" | "Unsaved editor")));
    let left = if single { None } else { left };
    let dimensions = |image: &Option<image::RgbaImage>| {
        image
            .as_ref()
            .map(|image| format!("{} × {}", image.width(), image.height()))
            .unwrap_or_else(|| "Absent".into())
    };
    if (left.is_some() || right.is_some())
        && matches!(
            extension(&diff.path).as_str(),
            "png"
                | "jpeg"
                | "jpg"
                | "webp"
                | "bmp"
                | "ico"
                | "gif"
                | "tiff"
                | "tif"
                | "tga"
                | "dds"
        )
    {
        let old = left.map(picture).transpose()?;
        let new = right.map(picture).transpose()?;
        let info = if single {
            dimensions(&new)
        } else {
            format!("{} → {}", dimensions(&old), dimensions(&new))
        };
        let difference = if let (Some(before), Some(after)) = (&old, &new)
            && before.dimensions() == after.dimensions()
        {
            let mut pixels = before.clone();
            for (pixel, other) in pixels.pixels_mut().zip(after.pixels()) {
                let [blue, green, red, alpha] = pixel.0;
                let [next_blue, next_green, next_red, next_alpha] = other.0;
                let opacity = alpha.abs_diff(next_alpha);
                pixel.0 = [
                    blue.abs_diff(next_blue).max(opacity),
                    green.abs_diff(next_green).max(opacity),
                    red.abs_diff(next_red).max(opacity),
                    255,
                ];
            }
            Some(rendered(pixels))
        } else {
            None
        };
        return Ok(Prepared {
            preview: Preview::Image(Pictures {
                old: old.map(rendered),
                new: new.map(rendered),
                difference,
            }),
            info,
            properties,
        });
    }
    if !spreadsheet(&diff.path) && (left.is_some() || right.is_some()) {
        let left_bytes = left.unwrap_or_default();
        let right_bytes = right.unwrap_or_default();
        if let (Document::Text(before), Document::Text(after)) =
            (svn::decode(left_bytes), svn::decode(right_bytes))
        {
            let info = if single {
                description(right_bytes, &after)
            } else {
                format!(
                    "{} → {}",
                    description(left_bytes, &before),
                    description(right_bytes, &after),
                )
            };
            let display = |file: svn::TextFile| {
                let normalized = svn::normalize_endings(&file.text);
                if !single && options.ignore_edges {
                    normalized
                        .split('\n')
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    normalized
                }
            };
            return Ok(Prepared {
                preview: Preview::Text(Text {
                    before: (!single).then(|| display(before)),
                    after: display(after),
                }),
                info,
                properties,
            });
        }
    }
    let left = diff.before.as_deref();
    let size = |file: Option<&[u8]>| {
        file.map(|bytes| format!("{} B", bytes.len()))
            .unwrap_or_else(|| "Absent".into())
    };
    let info = if left.is_none() && right.is_none() {
        "Folder properties".into()
    } else {
        format!(
            "Binary · {} → {} · {}",
            size(left),
            size(right),
            if left == right {
                "Unchanged"
            } else {
                "Changed"
            }
        )
    };
    Ok(Prepared {
        preview: Preview::File,
        info,
        properties,
    })
}

pub(super) fn include_unsaved(
    browser: &Browser,
    mut diff: svn::Diff,
    limit: usize,
    cx: &App,
) -> Result<svn::Reply> {
    if diff.after_label == "Working copy"
        && let Some((_, buffer, _)) =
            browser
                .dirty_buffers(cx)
                .into_iter()
                .find(|(project, _, path)| {
                    *project == browser.project
                        && browser
                            .root
                            .map(path)
                            .is_some_and(|path| svn::path_key(&path) == svn::path_key(&diff.path))
                })
    {
        if buffer.read(cx).len() > limit {
            ensure!(
                limit < svn::MAX_DIFF_LIMIT,
                "Unsaved file exceeds the 64 MiB comparison limit"
            );
            return Ok(svn::Reply::DiffTooLarge);
        }
        diff.after = Some(buffer.read(cx).text().into_bytes());
        diff.after_label = "Unsaved editor".into();
        diff.editable = false;
        diff.note = "Unsaved preview · Save before reverting changes".into();
    }
    Ok(svn::Reply::Diff(diff))
}

pub fn open(
    browser: &mut Browser,
    operation: Operation,
    diff: svn::Diff,
    window: &mut Window,
    cx: &mut Context<Browser>,
) {
    let target = browser.refresh_view.take();
    let preview = browser.preview.running.take().map(|(token, _)| token);
    load(browser, operation, diff, target, preview, window, cx);
}

pub fn refresh_hunks(
    browser: &mut Browser,
    path: &Path,
    previous: &[u8],
    current: &[u8],
    window: &mut Window,
    cx: &mut Context<Browser>,
) {
    browser.comparisons.retain(|item| item.upgrade().is_some());
    for item in &browser.comparisons {
        let Some(view) = item.upgrade() else { continue };
        let comparison = view.read(cx);
        let data = comparison.pending.as_ref().unwrap_or(&comparison.data);
        if data.editable && data.path == path && data.after.as_deref() == Some(previous) {
            let mut next = data.as_ref().clone();
            next.after = Some(current.to_vec());
            load(
                browser,
                comparison.operation.clone(),
                next,
                Some(item.clone()),
                None,
                window,
                cx,
            );
        }
    }
}

fn load(
    browser: &Browser,
    operation: Operation,
    diff: svn::Diff,
    existing: Option<WeakEntity<DiffView>>,
    preview: Option<u64>,
    window: &mut Window,
    cx: &mut Context<Browser>,
) {
    let handle = window.window_handle();
    let project = browser.project.clone();
    let options = browser.comparison;
    let status_version = browser.repository.read(cx).version;
    let workspace = browser.workspace.clone();
    let data = Arc::new(diff);
    let mut view_style = match options.split {
        Some(true) => settings::DiffViewStyle::Split,
        Some(false) => settings::DiffViewStyle::Unified,
        None => EditorSettings::get_global(cx).diff_view_style,
    };
    if let Some(item) = existing.as_ref().and_then(WeakEntity::upgrade) {
        item.update(cx, |item, cx| {
            if !item.single
                && let Some(view) = &item.view
            {
                view_style = view.read(cx).diff_view_style();
            }
            item.pending = Some(data.clone());
            cx.notify();
        });
    }
    let pending = cx.background_spawn({
        let data = data.clone();
        async move { prepare(&data, options) }
    });
    cx.spawn(async move |this, cx| {
        let request = data.clone();
        let updating = existing.clone();
        let result = async {
            let mut prepared = pending.await?;
            if let Some(token) = preview
                && !this.read_with(cx, |browser, _| {
                    browser.active && browser.preview.generation == token
                })?
            {
                return Ok(());
            }
            let workspace = workspace.upgrade().context("Workspace closed")?;
            let mut view = None;
            let mut changes = Vec::new();
            let mut pictures = None;
            let mut excerpt_source = None;
            let mut single = false;
            match prepared.preview {
                Preview::Text(text) => {
                    let languages = project.read_with(cx, |project, _| project.languages().clone());
                    let language = languages.load_language_for_file_path(&data.path).await.ok();
                    let mut make_buffer = |text: String| {
                        cx.new(|cx| {
                            let mut buffer = Buffer::local(text, cx);
                            buffer.set_capability(Capability::ReadOnly, cx);
                            if let Some(language) = language.clone() {
                                buffer.set_language_async(Some(language), cx);
                            }
                            buffer
                        })
                    };
                    let after = make_buffer(text.after);
                    single = text.before.is_none();
                    let delta = if let Some(before) = text.before {
                        let before = make_buffer(before);
                        let delta = build_buffer_diff(&before, &after, cx).await?;
                        changes = delta.read_with(cx, |delta, cx| {
                            let snapshot = after.read(cx).snapshot();
                            let diff = delta.snapshot(cx);
                            diff.hunks_in_row_range(0..u32::MAX, &snapshot)
                                .map(|hunk| {
                                    let working = hunk.buffer_range.to_offset(&snapshot);
                                    Change {
                                        line: snapshot.offset_to_point(working.start).row,
                                        hunk: svn::TextHunk {
                                            base: hunk.diff_base_byte_range,
                                            working,
                                        },
                                    }
                                })
                                .collect()
                        });
                        prepared
                            .info
                            .push_str(&format!(" · {} changes", changes.len()));
                        Some(delta)
                    } else {
                        None
                    };
                    let buffer = cx.new(|cx| {
                        let mut buffer = if options.context_only && !changes.is_empty() {
                            let snapshot = after.read(cx).snapshot();
                            let ranges = changes.iter().map(|change| {
                                let range = &change.hunk.working;
                                snapshot.offset_to_point(range.start)
                                    ..snapshot.offset_to_point(range.end)
                            });
                            let mut buffer = MultiBuffer::new(Capability::ReadOnly);
                            buffer.set_excerpts_for_buffer(after.clone(), ranges, 3, cx);
                            excerpt_source = Some(after);
                            buffer
                        } else {
                            MultiBuffer::singleton(after, cx)
                        };
                        if let Some(delta) = delta {
                            buffer.add_diff(delta, cx);
                        }
                        buffer
                    });
                    view = Some(handle.update(cx, |_, window, cx| {
                        cx.new(|cx| {
                            let editor = SplittableEditor::new(
                                if single {
                                    settings::DiffViewStyle::Unified
                                } else {
                                    view_style
                                },
                                buffer,
                                project,
                                workspace.clone(),
                                window,
                                cx,
                            );
                            editor.set_diff_hunk_renderer(
                                Some(Arc::new(HiddenUnstagedDiffHunkRenderer)),
                                cx,
                            );
                            editor
                                .rhs_editor()
                                .update(cx, |editor, _| editor.set_read_only(true));
                            editor
                        })
                    })?);
                }
                Preview::Image(images) => pictures = Some(images),
                Preview::File => {}
            }
            if let Some(existing) = existing {
                if let Some(item) = existing.upgrade() {
                    handle.update(cx, |_, window, cx| {
                        item.update(cx, |item, cx| {
                            if !item
                                .pending
                                .as_ref()
                                .is_some_and(|pending| Arc::ptr_eq(pending, &data))
                            {
                                return;
                            }
                            item.pending = None;
                            item.options = options;
                            item.status_version = status_version;
                            item.excerpt_source = excerpt_source;
                            let focused = item.focus_handle(cx).contains_focused(window, cx);
                            item.data = data;
                            item.view = view;
                            item.single = single;
                            item.pictures = pictures;
                            item.changes = changes;
                            item.info = prepared.info;
                            item.properties = prepared.properties;
                            let index = item.index.min(item.changes.len().saturating_sub(1));
                            item.navigate_change(index, window, cx);
                            if focused {
                                window.focus(&item.focus_handle(cx), cx);
                            }
                            cx.notify();
                        });
                    })?;
                }
                return Ok(());
            }
            if !this.read_with(cx, |browser, _| browser.active)? {
                return Ok(());
            }
            handle.update(cx, |_, window, cx| {
                if let Some(token) = preview
                    && !this
                        .read_with(cx, |browser, cx| {
                            browser.preview_is_current(token, window, cx)
                        })
                        .unwrap_or(false)
                {
                    return;
                }
                let item = cx.new(|cx| DiffView {
                    browser: this.clone(),
                    status_version,
                    operation,
                    focus: cx.focus_handle(),
                    data,
                    pending: None,
                    view,
                    pictures,
                    changes,
                    index: 0,
                    info: prepared.info,
                    properties: prepared.properties,
                    options,
                    excerpt_source,
                    single,
                    swipe: 0.5,
                    opacity: 0.5,
                });
                if matches!(
                    item.read(cx).operation,
                    Operation::Diff {
                        comparison: svn::Comparison::Working(_),
                        ..
                    }
                ) {
                    this.update(cx, |browser, _| {
                        browser
                            .comparisons
                            .retain(|entry| entry.upgrade().is_some());
                        browser.comparisons.push(item.downgrade());
                    })
                    .log_err();
                }
                workspace.update(cx, |workspace, cx| {
                    workspace.active_pane().update(cx, |pane, cx| {
                        let destination = preview.and_then(|_| {
                            pane.replace_preview_item_id(item.entity_id(), window, cx)
                        });
                        pane.add_item(
                            Box::new(item.clone()),
                            true,
                            preview.is_none(),
                            destination,
                            window,
                            cx,
                        );
                    });
                });
                item.update(cx, |item, cx| item.navigate_change(0, window, cx));
            })?;
            anyhow::Ok(())
        }
        .await;
        if let Err(error) = result {
            if let Some(item) = updating.and_then(|item| item.upgrade()) {
                item.update(cx, |item, cx| {
                    if item
                        .pending
                        .as_ref()
                        .is_some_and(|pending| Arc::ptr_eq(pending, &request))
                    {
                        item.pending = None;
                        cx.notify();
                    }
                });
            }
            this.update(cx, |this, cx| {
                this.message(true, format!("Comparison failed. {error:#}"), cx)
            })
            .log_err();
        }
    })
    .detach();
}

pub fn blame(
    browser: &mut Browser,
    path: PathBuf,
    annotations: Vec<Annotation>,
    window: &mut Window,
    cx: &mut Context<Browser>,
) {
    let mut text = String::new();
    for item in annotations {
        let content = match svn::decode(&item.text) {
            Document::Text(file) => file.text,
            Document::Binary => "(binary)".into(),
        };
        let date = item.date.get(..10).unwrap_or(&item.date);
        text.push_str(&format!(
            "r{:<8} {:<18} {} {:>6} │ {}\n",
            item.revision,
            item.author,
            date,
            item.line + 1,
            content
        ));
    }
    open(
        browser,
        Operation::Blame(path.clone()),
        svn::Diff {
            path,
            before_label: "Blame".into(),
            after_label: "BASE".into(),
            before: Some(text.as_bytes().to_owned()),
            after: Some(text.into_bytes()),
            ..Default::default()
        },
        window,
        cx,
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
enum ImageMode {
    #[default]
    Side,
    Swipe,
    Overlay,
    Difference,
    Before,
    After,
}

#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct ViewOptions {
    split: Option<bool>,
    context_only: bool,
    ignore_edges: bool,
    mode: ImageMode,
}

pub(crate) struct DiffView {
    browser: WeakEntity<Browser>,
    status_version: u64,
    operation: Operation,
    focus: FocusHandle,
    data: Arc<svn::Diff>,
    pending: Option<Arc<svn::Diff>>,
    view: Option<Entity<SplittableEditor>>,
    pictures: Option<Pictures>,
    changes: Vec<Change>,
    index: usize,
    info: String,
    properties: String,
    options: ViewOptions,
    excerpt_source: Option<Entity<Buffer>>,
    single: bool,
    swipe: f32,
    opacity: f32,
}

#[derive(Clone)]
struct SwipeDrag(gpui::EntityId);

impl Render for SwipeDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl EventEmitter<()> for DiffView {}

impl Focusable for DiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.view
            .as_ref()
            .map(|view| view.focus_handle(cx))
            .unwrap_or_else(|| self.focus.clone())
    }
}

impl Item for DiffView {
    type Event = ();
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let path = self
            .data
            .path
            .file_name()
            .unwrap_or(self.data.path.as_os_str())
            .to_string_lossy();
        format!(
            "SVN · {path} · {} ↔ {}",
            self.data.before_label, self.data.after_label
        )
        .into()
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.data.path.display().to_string().into())
    }
    fn to_item_events(_: &(), _: &mut dyn FnMut(ItemEvent)) {}
    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        self.view
            .as_ref()
            .map(|view| Box::new(view.clone()) as Box<dyn SearchableItemHandle>)
    }
}

impl DiffView {
    pub(super) fn location(&self, cx: &App) -> Option<(project::WorktreeId, PathBuf)> {
        let browser = self.browser.upgrade()?;
        let root = &browser.read(cx).root;
        let folder = root
            .folders
            .iter()
            .find(|folder| {
                self.data
                    .path
                    .starts_with(folder.canonical.as_deref().unwrap_or(&folder.directory))
            })
            .or_else(|| root.folders.first())?;
        Some((folder.id, self.data.path.clone()))
    }

    fn refresh(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let target = cx.weak_entity();
        self.browser
            .update(cx, |browser, cx| {
                if !browser.active || browser.repository.read(cx).job.is_some() {
                    browser.message(
                        true,
                        "Activate this working copy and wait for the current operation to finish."
                            .into(),
                        cx,
                    );
                    return;
                }
                let mut operation = self.operation.clone();
                if let Operation::Diff { limit, .. } = &mut operation {
                    *limit = browser.settings.diff_limit;
                }
                browser.run(operation, Vec::new(), window, cx);
                if browser.repository.read(cx).job.is_some() {
                    browser.refresh_view = Some(target);
                }
            })
            .log_err();
    }

    fn command(
        &self,
        command: crate::commands::Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.browser
            .update(cx, |browser, cx| {
                browser.command(command, None, window, cx);
            })
            .log_err();
    }

    pub(super) fn toggle_display(
        &mut self,
        context: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() {
            return;
        }
        let item = cx.weak_entity();
        let data = self.data.clone();
        let operation = self.operation.clone();
        let mut options = self.options;
        if context {
            options.context_only = !options.context_only;
        } else {
            options.ignore_edges = !options.ignore_edges;
        }
        self.browser
            .update(cx, |browser, cx| {
                browser.comparison.context_only = options.context_only;
                browser.comparison.ignore_edges = options.ignore_edges;
                browser.persist_draft(cx);
                cx.defer_in(window, move |browser, window, cx| {
                    load(
                        browser,
                        operation,
                        data.as_ref().clone(),
                        Some(item),
                        None,
                        window,
                        cx,
                    );
                });
            })
            .log_err();
    }

    fn navigate_change(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = &self.view else { return };
        let Some(change) = self.changes.get(index) else {
            return;
        };
        self.index = index;
        let rhs = view.read(cx).rhs_editor().clone();
        rhs.update(cx, |editor, cx| {
            let target = Point::new(change.line, 0);
            if let Some(source) = &self.excerpt_source {
                if let Some(anchor) = editor
                    .buffer()
                    .read(cx)
                    .buffer_point_to_anchor(source, target, cx)
                {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::fit()),
                        window,
                        cx,
                        |selections| {
                            selections.select_anchor_ranges([anchor..anchor]);
                        },
                    );
                }
            } else {
                editor.go_to_singleton_buffer_point(target, window, cx);
            }
        });
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn test_snapshot(&self) -> (usize, &[u8]) {
        (
            self.changes.len(),
            self.data.after.as_deref().unwrap_or_default(),
        )
    }

    pub(super) fn revert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(change) = self.changes.get(self.index) else {
            return;
        };
        if !self.data.editable || self.options.ignore_edges || self.pending.is_some() {
            return;
        }
        let Some(base) = self.data.before.clone() else {
            return;
        };
        let Some(expected) = self.data.after.clone() else {
            return;
        };
        let path = self.data.path.clone();
        let detail = format!(
            "Remove change {} near line {} in {}?",
            self.index + 1,
            change.line + 1,
            path.display()
        );
        self.browser
            .update(cx, |browser, cx| {
                browser.confirm(
                    "Revert This Change?",
                    "Revert",
                    detail,
                    Operation::RevertHunk {
                        path,
                        expected,
                        base,
                        hunk: change.hunk.clone(),
                    },
                    vec![],
                    window,
                    cx,
                );
            })
            .log_err();
    }

    fn compare_spreadsheet(
        &mut self,
        configure: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let configured = SvnSettings::get_global(cx).xl_compare.clone();
        let data = self.data.clone();
        let browser = self.browser.clone();
        cx.spawn_in(window, async move |_, cx| {
            let existing = if configure {
                None
            } else {
                cx.background_spawn(async move {
                    let mut candidates = configured
                        .map(PathBuf::from)
                        .into_iter()
                        .collect::<Vec<_>>();
                    for (variable, relative) in [
                        ("LOCALAPPDATA", r"Spreadsheet Tools\xlCompare\xlCompare.exe"),
                        ("ProgramFiles", r"xlCompare\xlCompare.exe"),
                        ("ProgramFiles(x86)", r"xlCompare\xlCompare.exe"),
                    ] {
                        if let Some(base) = std::env::var_os(variable) {
                            candidates.push(PathBuf::from(base).join(relative));
                        }
                    }
                    candidates
                        .into_iter()
                        .find(|path| valid_xlcompare(path) && path.is_file())
                })
                .await
            };
            let persist = existing.is_none();
            let selected = if let Some(path) = existing {
                Some(path)
            } else {
                let result = cx
                    .update(|_, cx| {
                        cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: false,
                            prompt: Some("Select xlCompare.exe".into()),
                        })
                    })?
                    .await??;
                result.and_then(|mut paths| paths.pop())
            };
            if let Some(executable) = selected {
                browser.update_in(cx, |browser, window, cx| {
                    if !valid_xlcompare(&executable) {
                        browser.message(true, "Select xlCompare.exe".into(), cx);
                        return;
                    }
                    let save = |browser: &Browser, path: &Path, cx: &mut Context<Browser>| {
                        let path = path.display().to_string();
                        settings::update_settings_file(
                            browser.project.read(cx).fs().clone(),
                            cx,
                            move |settings, _| {
                                settings.svn.get_or_insert_default().xl_compare_path = Some(path);
                            },
                        );
                    };
                    if configure {
                        save(browser, &executable, cx);
                        return;
                    }
                    browser.ask(
                        Form::new("Compare in xlCompare", "Open Copies").detail(format!(
                            "Open temporary copies of {} with {}?",
                            data.path.display(),
                            executable.display()
                        )),
                        window,
                        cx,
                        move |browser, _, _, cx| {
                            if persist {
                                save(browser, &executable, cx);
                            }
                            cx.spawn(async move |this, cx| {
                                let result = cx
                                    .background_spawn(async move {
                                        launch_spreadsheet(&data, &executable).await
                                    })
                                    .await;
                                if let Err(error) = result {
                                    this.update(cx, |this, cx| {
                                        this.message(
                                            true,
                                            format!("xlCompare failed. {error:#}"),
                                            cx,
                                        )
                                    })
                                    .log_err();
                                }
                            })
                            .detach();
                            Ok(())
                        },
                    );
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn images(&self, pictures: &Pictures, cx: &mut Context<Self>) -> AnyElement {
        let show = |image: &Arc<RenderImage>| {
            img(image.clone())
                .size_full()
                .object_fit(ObjectFit::Contain)
        };
        let mut controls = h_flex().gap_1().flex_wrap();
        let mut body = h_flex()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .gap_1();
        match (&pictures.old, &pictures.new) {
            (Some(left), Some(right)) => {
                let current = if self.options.mode == ImageMode::Difference
                    && pictures.difference.is_none()
                {
                    ImageMode::Side
                } else {
                    self.options.mode
                };
                for (mode, label) in [
                    (ImageMode::Side, "Side by Side"),
                    (ImageMode::Swipe, "Swipe"),
                    (ImageMode::Overlay, "Overlay"),
                    (ImageMode::Difference, "Difference"),
                    (ImageMode::Before, "Before"),
                    (ImageMode::After, "After"),
                ] {
                    if mode == ImageMode::Difference && pictures.difference.is_none() {
                        continue;
                    }
                    controls = controls.child(
                        Button::new(label, label)
                            .toggle_state(current == mode)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.options.mode = mode;
                                this.browser
                                    .update(cx, |browser, cx| {
                                        browser.comparison.mode = mode;
                                        browser.persist_draft(cx);
                                    })
                                    .log_err();
                                cx.notify();
                            })),
                    );
                }
                match current {
                    ImageMode::Side => {
                        body = body
                            .child(div().flex_1().min_w_0().h_full().child(show(left)))
                            .child(div().flex_1().min_w_0().h_full().child(show(right)))
                    }
                    ImageMode::Before => body = body.child(show(left)),
                    ImageMode::After => body = body.child(show(right)),
                    ImageMode::Difference => {
                        if let Some(difference) = &pictures.difference {
                            body = body.child(show(difference));
                        }
                    }
                    ImageMode::Swipe => {
                        body = body.child(
                            div()
                                .id("svn-swipe")
                                .relative()
                                .size_full()
                                .overflow_hidden()
                                .cursor_col_resize()
                                .child(show(right))
                                .child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top_0()
                                        .h_full()
                                        .w(gpui::relative(self.swipe))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .flex_none()
                                                .h_full()
                                                .w(gpui::relative(self.swipe.recip()))
                                                .child(show(left)),
                                        ),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .bottom_0()
                                        .left(gpui::relative(self.swipe))
                                        .w(px(2.))
                                        .bg(cx.theme().colors().text_accent),
                                )
                                .on_drag(SwipeDrag(cx.entity_id()), |drag, _, _, cx| {
                                    cx.new(|_| drag.clone())
                                })
                                .on_drag_move::<SwipeDrag>(cx.listener(
                                    |this, event: &gpui::DragMoveEvent<SwipeDrag>, _, cx| {
                                        if event.drag(cx).0 == cx.entity_id()
                                            && event.bounds.size.width > px(0.)
                                        {
                                            this.swipe = ((event.event.position.x
                                                - event.bounds.left())
                                                / event.bounds.size.width)
                                                .clamp(0.001, 0.999);
                                            cx.notify();
                                        }
                                    },
                                )),
                        );
                    }
                    ImageMode::Overlay => {
                        for (label, amount) in [("−", -0.1), ("+", 0.1)] {
                            controls = controls.child(Button::new(label, label).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.opacity = (this.opacity + amount).clamp(0., 1.);
                                    cx.notify();
                                }),
                            ));
                        }
                        controls =
                            controls.child(Label::new(format!("{:.0}%", self.opacity * 100.)));
                        body = body.child(show(left)).child(
                            div()
                                .absolute()
                                .inset_0()
                                .opacity(self.opacity)
                                .child(show(right)),
                        );
                    }
                }
            }
            (Some(image), None) | (None, Some(image)) => {
                body = body.child(show(image));
            }
            _ => {}
        }
        v_flex()
            .size_full()
            .child(controls)
            .child(body)
            .into_any_element()
    }
}

impl Render for DiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.changes.len();
        let sides = format!("{} → {}", self.data.before_label, self.data.after_label);
        let undo = self.data.editable && self.browser.upgrade().is_some_and(|browser| {
            matches!(browser.read(cx).undo.iter().rev().find(|operation| matches!(operation, Operation::UndoHunk { path, .. } if path == &self.data.path)), Some(Operation::UndoHunk { path, expected, .. })
                if path == &self.data.path && Some(expected) == self.data.after.as_ref())
        });
        let content = if let Some(view) = &self.view {
            view.clone().into_any_element()
        } else if let Some(pictures) = &self.pictures {
            self.images(pictures, cx)
        } else {
            v_flex()
                .id("svn-properties-view")
                .size_full()
                .overflow_y_scroll()
                .p_4()
                .gap_3()
                .child(Label::new(self.data.path.display().to_string()))
                .child(Label::new(self.info.clone()).color(Color::Muted))
                .child(self.properties.clone())
                .when(spreadsheet(&self.data.path), |body| {
                    body.child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(
                                    "excel",
                                    if self.data.before == self.data.after {
                                        "Open in xlCompare…"
                                    } else {
                                        "Compare in xlCompare…"
                                    },
                                )
                                .style(ButtonStyle::Filled)
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.compare_spreadsheet(false, window, cx)
                                    },
                                )),
                            )
                            .child(
                                Button::new("configure-excel", "Choose xlCompare…").on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.compare_spreadsheet(true, window, cx)
                                    }),
                                ),
                            ),
                    )
                })
                .into_any_element()
        };
        v_flex()
            .size_full()
            .key_context("SvnDiff")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &crate::Refresh, window, cx| this.refresh(window, cx)))
            .on_action(cx.listener(|this, _: &crate::Update, window, cx| this.command(crate::commands::Command::Update, window, cx)))
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .id("svn-diff-details")
                            .flex_1()
                            .min_w(px(104.))
                            .gap_2()
                            .overflow_hidden()
                            .tooltip(ui::Tooltip::text(format!("{sides}\n{}", self.info)))
                            .child(div().max_w_48().truncate().child(
                                Label::new(sides).size(LabelSize::Small)
                            ))
                            .child(div().min_w_0().flex_1().truncate().child(
                                Label::new(self.info.clone()).size(LabelSize::Small).color(Color::Muted)
                            )),
                    )
                    .child(
                        IconButton::new("refresh-diff", IconName::RotateCw)
                            .aria_label("Refresh comparison")
                            .disabled(self.pending.is_some())
                            .tooltip(ui::Tooltip::text("Refresh comparison"))
                            .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
                    )
                    .when_some(self.view.as_ref().filter(|_| !self.single), |bar, view| {
                        let editor = view.read(cx);
                        let (icon, label) = match editor.diff_view_style() {
                            settings::DiffViewStyle::Unified => (IconName::DiffSplit, "Switch to split diff"),
                            settings::DiffViewStyle::Split if editor.is_split() => (IconName::DiffUnified, "Switch to unified diff"),
                            settings::DiffViewStyle::Split => (IconName::DiffSplitAuto, "Split when wider. Click for unified diff."),
                        };
                        bar.child(Button::new("diff-context", "Changes Only")
                            .label_size(LabelSize::Small)
                            .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .disabled(self.pending.is_some())
                            .toggle_state(self.options.context_only)
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_display(true, window, cx))))
                        .child(Button::new("diff-space", "Ignore Edge Whitespace")
                            .label_size(LabelSize::Small)
                            .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .tooltip(ui::Tooltip::text("Ignore leading and trailing whitespace. Turn off to revert individual changes."))
                            .disabled(self.pending.is_some())
                            .toggle_state(self.options.ignore_edges)
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_display(false, window, cx))))
                        .child(IconButton::new("toggle-split", icon)
                            .disabled(self.pending.is_some())
                            .aria_label(label)
                            .tooltip(ui::Tooltip::text(label)).on_click(
                            cx.listener(|this, _, window, cx| {
                                if let Some(view) = &this.view {
                                    let split = view.update(cx, |editor, cx| {
                                        editor.toggle_split(&editor::ToggleSplitDiff, window, cx);
                                        editor.diff_view_style() == settings::DiffViewStyle::Split
                                    });
                                    this.options.split = Some(split);
                                    this.browser.update(cx, |browser, cx| {
                                        browser.comparison.split = Some(split);
                                        browser.persist_draft(cx);
                                    }).log_err();
                                    cx.notify();
                                }
                            }),
                        ))
                    })
                    .when(count > 0, |bar| {
                        bar.child(IconButton::new("previous", IconName::ChevronUp)
                            .aria_label("Previous change")
                            .tooltip(ui::Tooltip::text("Previous change")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.navigate_change((this.index + count - 1) % count, window, cx)
                            }),
                        ))
                        .child(
                            Label::new(format!("{} / {count}", self.index + 1))
                                .size(LabelSize::Small),
                        )
                        .child(IconButton::new("next", IconName::ChevronDown)
                            .aria_label("Next change")
                            .tooltip(ui::Tooltip::text("Next change")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.navigate_change((this.index + 1) % count, window, cx)
                            }),
                        ))
                        .when(self.data.editable && !self.options.ignore_edges, |bar| {
                            bar.child(
                                Button::new("revert", "Revert Change…")
                                    .style(ButtonStyle::Outlined)
                                    .label_size(LabelSize::Small)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.revert(window, cx)),
                                    )
                                    .disabled(self.pending.is_some()),
                            )
                        })
                    })
                    .when(undo, |bar| {
                        bar.child(
                            IconButton::new("undo-hunk", IconName::Undo)
                                .aria_label("Undo hunk revert")
                                .tooltip(ui::Tooltip::text("Undo hunk revert…"))
                                .disabled(self.pending.is_some())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let row = crate::tree::Row::path(this.data.path.clone(), None, false, 0, false);
                                    this.browser.update(cx, |browser, cx| browser.command(crate::commands::Command::Undo, Some(row), window, cx)).log_err();
                                })),
                        )
                    })
                    .when(!self.properties.is_empty(), |bar| {
                        bar.child(
                            Button::new("properties", "Properties…").label_size(LabelSize::Small).on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.browser
                                        .update(cx, |browser, cx| {
                                            browser.ask(
                                                Form::new("Property Changes", "Close")
                                                    .detail(this.properties.clone()),
                                                window,
                                                cx,
                                                |_, _, _, _| Ok(()),
                                            )
                                        })
                                        .log_err();
                                },
                            )),
                        )
                    }),
            )
            .when(!self.data.note.is_empty(), |body| {
                body.child(
                    div().px_2().child(
                        Label::new(self.data.note.clone())
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
                )
            })
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(content),
            )
    }
}

fn empty_book() -> Result<Vec<u8>> {
    let mut book = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let content = "http://schemas.openxmlformats.org/package/2006/content-types";
    let package = "http://schemas.openxmlformats.org/package/2006/relationships";
    let relationships = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let sheet = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    for (name, body) in [
        (
            "[Content_Types].xml",
            format!(
                r#"<Types xmlns="{content}"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#
            ),
        ),
        (
            "_rels/.rels",
            format!(
                r#"<Relationships xmlns="{package}"><Relationship Id="rId1" Type="{relationships}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
            ),
        ),
        (
            "xl/workbook.xml",
            format!(
                r#"<workbook xmlns="{sheet}" xmlns:r="{relationships}"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            format!(
                r#"<Relationships xmlns="{package}"><Relationship Id="rId1" Type="{relationships}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#
            ),
        ),
        (
            "xl/worksheets/sheet1.xml",
            format!(r#"<worksheet xmlns="{sheet}"><sheetData/></worksheet>"#),
        ),
    ] {
        book.start_file(
            name,
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )?;
        book.write_all(body.as_bytes())?;
    }
    Ok(book.finish()?.into_inner())
}

fn valid_xlcompare(path: &Path) -> bool {
    path.is_absolute()
        && path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("xlCompare.exe"))
}

#[test]
fn single_views_preserve_spaces_and_skip_unused_images() -> Result<()> {
    use image::ImageEncoder as _;
    let mut data = svn::Diff {
        path: "preview.txt".into(),
        after_label: "Working copy".into(),
        after: Some(b"  unchanged  \r\n".to_vec()),
        ..Default::default()
    };
    let options = ViewOptions {
        ignore_edges: true,
        ..Default::default()
    };
    for before in [None, data.after.clone()] {
        data.before = before;
        let Preview::Text(text) = prepare(&data, options)?.preview else {
            anyhow::bail!("Expected plain text")
        };
        assert!(text.before.is_none());
        assert_eq!(text.after, "  unchanged  \n");
    }
    let png = |value| -> Result<Vec<u8>> {
        let mut result = Vec::new();
        image::codecs::png::PngEncoder::new(&mut result).write_image(
            &[value, 20, 50, 255],
            1,
            1,
            image::ExtendedColorType::Rgba8,
        )?;
        Ok(result)
    };
    data.path = "image.png".into();
    data.after = Some(png(10)?);
    data.before = data.after.clone();
    let Preview::Image(images) = prepare(&data, options)?.preview else {
        anyhow::bail!("Expected one image")
    };
    assert!(images.new.is_some() && images.old.is_none() && images.difference.is_none());
    data.before = Some(png(80)?);
    let Preview::Image(images) = prepare(&data, options)?.preview else {
        anyhow::bail!("Expected both images")
    };
    assert!(images.new.is_some() && images.old.is_some() && images.difference.is_some());
    Ok(())
}

async fn launch_spreadsheet(diff: &svn::Diff, executable: &Path) -> Result<()> {
    ensure!(spreadsheet(&diff.path), "Not a spreadsheet");
    let folder = tempfile::tempdir()?;
    let mut command = smol::process::Command::new(executable);
    command.current_dir(folder.path());
    for (name, data) in [("before", &diff.before), ("after", &diff.after)] {
        let ext = if data.is_some() {
            extension(&diff.path)
        } else {
            "xlsx".to_owned()
        };
        let path = folder.path().join(format!("{name}.{ext}"));
        if let Some(contents) = data {
            std::fs::write(&path, contents)?;
        } else {
            std::fs::write(&path, empty_book()?)?;
        }
        command.arg(path);
    }
    if diff.before == diff.after {
        command.arg("-one_panel");
    }
    let status = command
        .arg(format!(
            "-title1:{} ({})",
            diff.path.display(),
            diff.before_label
        ))
        .arg(format!(
            "-title2:{} ({})",
            diff.path.display(),
            diff.after_label
        ))
        .args(["-quit_on_close", "-skip-wizard"])
        .status()
        .await?;
    ensure!(status.success(), "Process exited with {status}");
    Ok(())
}
