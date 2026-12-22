use crate::{dialog::Form, *};
use anyhow::{Context as _, Result, ensure};
use editor::{EditorSettings, MultiBuffer, SelectionEffects, SplittableEditor, scroll::Autoscroll};
use git_ui_core::file_diff_view::build_buffer_diff;
use gpui::{
    EventEmitter, FocusHandle, Focusable, ListHorizontalSizingBehavior, ObjectFit, RenderImage,
    img, uniform_list,
};
use language::{Buffer, Capability, OffsetRangeExt as _, Point};
use std::{collections::BTreeSet, io::Cursor, ops::Range, sync::Arc};
use svn::{Annotation, Document, Operation};
use ui::prelude::*;
use unicode_width::UnicodeWidthStr;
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
    pub(super) fn close_committed_diffs(
        &mut self,
        paths: BTreeSet<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        self.comparisons.retain(|weak| {
            let Some(item) = weak.upgrade() else {
                return false;
            };
            let diff = item.read(cx);
            let committed = matches!(&diff.operation, Operation::Diff {
                comparison: svn::Comparison::Working(path), ..
            } if paths.contains(path) || paths.contains(&diff.data.path));
            if committed {
                let id = item.entity_id();
                if let Some(pane) = workspace.read(cx).pane_for_item_id(id) {
                    window.defer(cx, move |window, cx| {
                        pane.update(cx, |pane, cx| {
                            pane.close_item_by_id(id, workspace::SaveIntent::Skip, window, cx)
                                .detach_and_log_err(cx);
                        });
                    });
                }
            }
            !committed
        });
    }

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

impl Pictures {
    fn maximum_size(&self) -> gpui::Size<f32> {
        let mut size = gpui::size(1.0_f32, 1.0_f32);
        for image in self.old.iter().chain(&self.new) {
            let pixels = image.size(0);
            size.width = size.width.max(pixels.width.0 as f32);
            size.height = size.height.max(pixels.height.0 as f32);
        }
        size
    }

    fn scaled_image(&self, image: &Arc<RenderImage>, scale: f32) -> gpui::Img {
        let maximum = self.maximum_size();
        let pixels = image.size(0);
        let width = pixels.width.0 as f32;
        let height = pixels.height.0 as f32;
        // Give both images the same fit factor even when their aspect ratios differ.
        img(image.clone())
            .w(gpui::relative(width / maximum.width))
            .h(gpui::relative(height / maximum.height))
            .max_w(px(width / scale))
            .max_h(px(height / scale))
            .object_fit(ObjectFit::Contain)
    }
}

enum Preview {
    Text(Text),
    Image(Pictures),
    File,
}

struct Prepared {
    preview: Preview,
    summary: DiffSummary,
    properties: PropertyDiff,
}

#[derive(Default)]
struct DiffSummary {
    added: usize,
    removed: usize,
    encoding_change: Option<SharedString>,
}

fn changed_lines(start: Point, end: Point) -> usize {
    if start == end {
        return 0;
    }
    (end.row - start.row) as usize + usize::from(end.column != 0)
}

fn encoding(file: &svn::TextFile) -> String {
    format!(
        "{}{}",
        file.encoding.name(),
        if file.bom.is_empty() { "" } else { " BOM" },
    )
}

fn binary_size(bytes: usize) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    for unit in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        value /= 1024.0;
        if value < 1023.5 {
            let rounded = (value * 10.0).round() / 10.0;
            return if rounded < 100.0 {
                format!("{rounded} {unit}")
            } else {
                format!("{value:.0} {unit}")
            };
        }
    }
    format!("{bytes} B")
}

fn size_change(diff: &svn::Diff) -> String {
    let size = |file: Option<&[u8]>| {
        file.map(|bytes| binary_size(bytes.len()))
            .unwrap_or_else(|| "—".into())
    };
    format!(
        "{} → {}",
        size(diff.before.as_deref()),
        size(diff.after.as_deref())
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PropertyLine {
    Heading(&'static str),
    Context,
    Added,
    Removed,
}

#[derive(Default)]
struct PropertyDiff {
    count: usize,
    rows: Vec<(PropertyLine, SharedString)>,
    widest: usize,
}

impl PropertyDiff {
    fn new(diff: &svn::Diff) -> Self {
        let keys = diff
            .old_properties
            .keys()
            .chain(diff.new_properties.keys())
            .collect::<BTreeSet<_>>();
        let mut changes = Self::default();
        for name in keys {
            let old = diff.old_properties.get(name).map(Vec::as_slice);
            let new = diff.new_properties.get(name).map(Vec::as_slice);
            if old == new {
                continue;
            }
            let status = if old.is_none() {
                "Added"
            } else if new.is_none() {
                "Deleted"
            } else {
                "Modified"
            };
            changes.count += 1;
            changes
                .rows
                .push((PropertyLine::Heading(status), name.clone().into()));
            changes.append_value(old, new);
        }
        changes.widest = changes
            .rows
            .iter()
            .enumerate()
            .max_by_key(|(_, (kind, text))| {
                let prefix = match kind {
                    PropertyLine::Heading(status) => status.len() + 2,
                    _ => 2,
                };
                prefix + text.width()
            })
            .map_or(0, |(index, _)| index);
        changes
    }

    fn append_value(&mut self, old: Option<&[u8]>, new: Option<&[u8]>) {
        fn text(value: Option<&[u8]>) -> Option<&str> {
            std::str::from_utf8(value.unwrap_or_default())
                .ok()
                .filter(|text| !text.contains('\0'))
        }
        let (Some(before), Some(after)) = (text(old), text(new)) else {
            for (kind, value) in [(PropertyLine::Removed, old), (PropertyLine::Added, new)] {
                if let Some(bytes) = value {
                    self.rows
                        .push((kind, format!("Binary value · {} B", bytes.len()).into()));
                }
            }
            return;
        };
        if before.is_empty() && after.is_empty() {
            self.rows.push((
                if old.is_none() {
                    PropertyLine::Added
                } else {
                    PropertyLine::Removed
                },
                "(empty value)".into(),
            ));
            return;
        }
        let show_endings = !before.is_empty()
            && !after.is_empty()
            && (before.ends_with('\n') != after.ends_with('\n')
                || before.contains('\r')
                || after.contains('\r'));
        let mut left = before.split_inclusive('\n');
        let mut right = after.split_inclusive('\n');
        let mut previous_end = 0;
        let mut push = |kind, line: &str| {
            let (content, ending) = if let Some(content) = line.strip_suffix("\r\n") {
                (content, "CRLF")
            } else if let Some(content) = line.strip_suffix('\n') {
                (content, "LF")
            } else {
                (line, "No newline")
            };
            let mut content = content.replace('\r', "␍");
            if show_endings && kind != PropertyLine::Context {
                content.push_str(&format!("  [{ending}]"));
            }
            self.rows.push((kind, content.into()));
        };
        for (removed, added) in buffer_diff::changed_row_ranges(before, after) {
            let context = removed.start.saturating_sub(previous_end) as usize;
            for (line, _) in left.by_ref().take(context).zip(right.by_ref()) {
                push(PropertyLine::Context, line);
            }
            for line in left.by_ref().take(removed.len()) {
                push(PropertyLine::Removed, line);
            }
            for line in right.by_ref().take(added.len()) {
                push(PropertyLine::Added, line);
            }
            previous_end = removed.end;
        }
        for line in right {
            push(PropertyLine::Context, line);
        }
    }

    fn detail(&self) -> String {
        let mut text = String::new();
        for (kind, value) in &self.rows {
            match kind {
                PropertyLine::Heading(status) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("{value} · {status}"));
                }
                PropertyLine::Context => text.push_str(&format!("  {value}")),
                PropertyLine::Added => text.push_str(&format!("+ {value}")),
                PropertyLine::Removed => text.push_str(&format!("- {value}")),
            }
            text.push('\n');
        }
        text
    }
}

fn prepare(diff: &svn::Diff, options: ViewOptions) -> Prepared {
    let properties = PropertyDiff::new(diff);
    let mut summary = DiffSummary::default();
    let left = diff.before.as_deref();
    let right = diff.after.as_deref();
    let single = right.is_some()
        && (left == right || (left.is_none() && diff.before_label == "Replaced file"));
    let left = if single { None } else { left };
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
        let (old, new) = match left
            .map(picture)
            .transpose()
            .and_then(|old| Ok((old, right.map(picture).transpose()?)))
        {
            Ok(images) => images,
            Err(error) => {
                log::debug!("SVN image preview: {error:#}");
                return Prepared {
                    preview: Preview::File,
                    summary,
                    properties,
                };
            }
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
        return Prepared {
            preview: Preview::Image(Pictures {
                old: old.map(rendered),
                new: new.map(rendered),
                difference,
            }),
            summary,
            properties,
        };
    }
    if left.is_some() || right.is_some() {
        let left_bytes = left.unwrap_or_default();
        let right_bytes = right.unwrap_or_default();
        if let (Document::Text(before), Document::Text(after)) =
            (svn::decode(left_bytes), svn::decode(right_bytes))
        {
            let both_present = left.is_some() && right.is_some();
            if both_present && (before.encoding != after.encoding || before.bom != after.bom) {
                summary.encoding_change =
                    Some(format!("{} → {}", encoding(&before), encoding(&after)).into());
            }
            let display = |file: svn::TextFile| {
                let normalized = svn::normalize_endings(&file.text);
                if both_present && options.ignore_edges {
                    normalized
                        .split('\n')
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    normalized
                }
            };
            return Prepared {
                preview: Preview::Text(Text {
                    before: (!single).then(|| display(before)),
                    after: display(after),
                }),
                summary,
                properties,
            };
        }
    }
    if left.is_none() && right.is_none() {
        for (line, _) in &properties.rows {
            match line {
                PropertyLine::Added => summary.added += 1,
                PropertyLine::Removed => summary.removed += 1,
                _ => {}
            }
        }
    }
    Prepared {
        preview: Preview::File,
        summary,
        properties,
    }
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
    let target = browser.refresh_view.take().map(|item| {
        let options = item
            .read_with(cx, |item, _| item.options)
            .unwrap_or(browser.comparison);
        (item, options)
    });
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
                Some((item.clone(), comparison.options)),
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
    existing: Option<(WeakEntity<DiffView>, ViewOptions)>,
    preview: Option<u64>,
    window: &mut Window,
    cx: &mut Context<Browser>,
) {
    let handle = window.window_handle();
    let project = browser.project.clone();
    let (existing, options) = match existing {
        Some((item, options)) => (Some(item), options),
        None => (None, browser.comparison),
    };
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
            let mut prepared = pending.await;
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
                                    let base = hunk.diff_base_byte_range;
                                    prepared.summary.added +=
                                        changed_lines(hunk.range.start, hunk.range.end);
                                    prepared.summary.removed += changed_lines(
                                        diff.base_text().offset_to_point(base.start),
                                        diff.base_text().offset_to_point(base.end),
                                    );
                                    Change {
                                        line: hunk.range.start.row,
                                        hunk: svn::TextHunk { base, working },
                                    }
                                })
                                .collect()
                        });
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
                            let mut buffer = MultiBuffer::without_headers(Capability::ReadOnly);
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
                            item.summary = prepared.summary;
                            item.properties = prepared.properties;
                            let index = item.index.min(item.changes.len().saturating_sub(1));
                            item.install_controls(cx);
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
                    summary: prepared.summary,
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
                item.update(cx, |item, cx| {
                    item.install_controls(cx);
                    item.navigate_change(0, window, cx);
                });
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
    summary: DiffSummary,
    properties: PropertyDiff,
    options: ViewOptions,
    excerpt_source: Option<Entity<Buffer>>,
    single: bool,
    swipe: f32,
    opacity: f32,
}

#[derive(Clone)]
struct SwipeDrag(gpui::EntityId);

struct HunkControls {
    item: WeakEntity<DiffView>,
    can_revert: bool,
}

#[derive(Clone, Copy)]
enum HunkAction {
    ExpandAbove,
    ExpandBelow,
    Revert,
}

impl HunkControls {
    fn button(
        &self,
        action: HunkAction,
        index: usize,
        row: u32,
        current: gpui::EntityId,
        pending: bool,
    ) -> impl IntoElement + use<> {
        let (id, icon, label) = match action {
            HunkAction::ExpandAbove => (
                "svn-expand-above",
                IconName::ExpandUp,
                "Show all unchanged lines above",
            ),
            HunkAction::ExpandBelow => (
                "svn-expand-below",
                IconName::ExpandDown,
                "Show all unchanged lines below",
            ),
            HunkAction::Revert => (
                "svn-revert-hunk",
                IconName::Undo,
                "Revert this change to BASE…",
            ),
        };
        let item = self.item.clone();
        div().debug_selector(move || format!("{id}-{index}")).child(
            IconButton::new((id, row as u64), icon)
                .icon_size(IconSize::Small)
                .shape(ui::IconButtonShape::Square)
                .aria_label(label)
                .tooltip(ui::Tooltip::text(label))
                .disabled(pending)
                .on_click(move |_, window, cx| {
                    item.update(cx, |item, cx| {
                        if item.view.as_ref().map(Entity::entity_id) == Some(current)
                            && item.pending.is_none()
                        {
                            item.hunk_action(index, action, window, cx);
                        }
                    })
                    .log_err();
                }),
        )
    }
}

impl editor::DiffHunkRenderer for HunkControls {
    fn has_gutter_control(&self, _: &App) -> bool {
        self.can_revert
    }

    fn render_gutter_control(
        &self,
        row: u32,
        hunk: Range<editor::Anchor>,
        editor: &Entity<editor::Editor>,
        cx: &mut App,
    ) -> Option<AnyElement> {
        if !self.can_revert {
            return None;
        }
        let item = self.item.upgrade()?;
        let comparison = item.read(cx);
        let index = comparison.hunk_index(editor, hunk, cx)?;
        Some(
            self.button(
                HunkAction::Revert,
                index,
                row,
                comparison.view.as_ref()?.entity_id(),
                comparison.pending.is_some(),
            )
            .into_any_element(),
        )
    }

    fn render_hunk_controls(
        &self,
        row: u32,
        _: &buffer_diff::DiffHunkStatus,
        hunk: Range<editor::Anchor>,
        _: bool,
        editor: &Entity<editor::Editor>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let item = self.item.upgrade()?;
        let comparison = item.read(cx);
        comparison.excerpt_source.as_ref()?;
        let index = comparison.hunk_index(editor, hunk, cx)?;
        let (above, below) = comparison.hidden_context(index, cx);
        if !above && !below {
            return None;
        }
        let current = comparison.view.as_ref()?.entity_id();
        let button =
            |action| self.button(action, index, row, current, comparison.pending.is_some());
        Some(
            h_flex()
                .gap_0p5()
                .when(above, |controls| {
                    controls.child(button(HunkAction::ExpandAbove))
                })
                .when(below, |controls| {
                    controls.child(button(HunkAction::ExpandBelow))
                })
                .into_any_element(),
        )
    }

    fn render_hunk_as_staged(&self, _: &buffer_diff::DiffHunkStatus, _: &App) -> bool {
        false
    }
}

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
        "Changes".into()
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
                        Some((item, options)),
                        None,
                        window,
                        cx,
                    );
                });
            })
            .log_err();
    }

    pub(super) fn jump_to_source(&self, window: &mut Window, cx: &mut Context<Self>) {
        let line = self
            .changes
            .get(self.index)
            .filter(|_| self.data.editable)
            .map(|change| change.line);
        let row = crate::tree::Row::path(self.data.path.clone(), None, false, 0, false);
        self.browser
            .update(cx, |browser, cx| {
                browser.command(
                    crate::commands::Command::JumpToSource(line),
                    Some(row),
                    window,
                    cx,
                );
            })
            .log_err();
    }

    fn install_controls(&self, cx: &mut Context<Self>) {
        if let Some(view) = &self.view {
            let controls = HunkControls {
                item: cx.weak_entity(),
                can_revert: self.data.editable
                    && !self.options.ignore_edges
                    && !self.changes.is_empty(),
            };
            view.update(cx, |view, cx| {
                view.set_diff_hunk_renderer(Some(Arc::new(controls)), cx);
            });
        }
    }

    fn hunk_index(
        &self,
        editor: &Entity<editor::Editor>,
        hunk: Range<editor::Anchor>,
        cx: &App,
    ) -> Option<usize> {
        let view = self.view.as_ref()?.read(cx);
        let left = view.lhs_editor() == Some(editor);
        if !left && view.rhs_editor() != editor {
            return None;
        }
        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let (start, buffer) = snapshot.anchor_to_buffer_anchor(hunk.start)?;
        let (end, _) = snapshot.anchor_to_buffer_anchor(hunk.end)?;
        let offsets = (start..end).to_offset(buffer);
        self.changes
            .binary_search_by(|change| {
                let range = if left {
                    &change.hunk.base
                } else {
                    &change.hunk.working
                };
                (range.start, range.end).cmp(&(offsets.start, offsets.end))
            })
            .ok()
    }

    fn hidden_context(&self, index: usize, cx: &App) -> (bool, bool) {
        let (Some(source), Some(view), Some(change)) =
            (&self.excerpt_source, &self.view, self.changes.get(index))
        else {
            return (false, false);
        };
        let buffer = view.read(cx).rhs_editor().read(cx).buffer().read(cx);
        let Some(anchor) = buffer.buffer_point_to_anchor(source, Point::new(change.line, 0), cx)
        else {
            return (false, false);
        };
        let snapshot = buffer.snapshot(cx);
        let Some((text, excerpt)) = snapshot.excerpt_containing(anchor..anchor) else {
            return (false, false);
        };
        let range = excerpt.context.to_point(text);
        let above = range.start.row > 0
            && index
                .checked_sub(1)
                .and_then(|index| self.changes.get(index))
                .is_none_or(|previous| previous.line < range.start.row);
        let below = range.end.row < text.max_point().row
            && self
                .changes
                .get(index + 1)
                .is_none_or(|next| next.line > range.end.row);
        (above, below)
    }

    fn hunk_action(
        &mut self,
        index: usize,
        action: HunkAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(change) = self.changes.get(index) else {
            return;
        };
        if matches!(action, HunkAction::Revert) {
            self.revert_at(index, window, cx);
            return;
        }
        let (Some(source), Some(view)) = (&self.excerpt_source, &self.view) else {
            return;
        };
        let text = source.read(cx).snapshot();
        let buffer = view.read(cx).rhs_editor().read(cx).buffer().read(cx);
        let Some(diff) = buffer.diff_for(text.remote_id()) else {
            return;
        };
        let mut ranges = buffer
            .snapshot(cx)
            .excerpts_for_buffer(text.remote_id())
            .map(|excerpt| excerpt.context.to_point(&text))
            .collect::<Vec<_>>();
        let Some(position) = ranges
            .iter()
            .position(|range| (range.start.row..=range.end.row).contains(&change.line))
        else {
            return;
        };
        if matches!(action, HunkAction::ExpandAbove) {
            let start = position
                .checked_sub(1)
                .and_then(|index| ranges.get(index))
                .map_or(Point::new(0, 0), |previous| previous.end);
            if let Some(range) = ranges.get_mut(position) {
                range.start = start;
            }
        } else {
            let end = ranges
                .get(position + 1)
                .map_or(text.max_point(), |next| next.start);
            if let Some(range) = ranges.get_mut(position) {
                range.end = end;
            }
        }
        let path = editor::PathKey::for_buffer(source, cx);
        view.update(cx, |editor, cx| {
            editor.update_excerpts_for_path(path, source.clone(), ranges, 0, diff, cx);
        });
        cx.notify();
    }

    pub(super) fn navigate_change(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    #[cfg(test)]
    pub(super) fn revert(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.revert_at(self.index, window, cx);
    }

    fn revert_at(&self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(change) = self.changes.get(index) else {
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
            index + 1,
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

    fn images(&self, pictures: &Pictures, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let scale = window.scale_factor();
        let show = |image: &Arc<RenderImage>| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(pictures.scaled_image(image, scale))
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

impl DiffView {
    fn property_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = theme::theme_settings(cx);
        let size = settings.buffer_font_size(cx);
        v_flex()
            .id("svn-property-changes")
            .debug_selector(|| "svn-property-changes".into())
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .py_2()
            .gap_2()
            .child(
                div().px_4().child(
                    Label::new(if self.properties.count == 0 {
                        "No property changes".to_owned()
                    } else {
                        format!("Property changes ({})", self.properties.count)
                    })
                    .weight(gpui::FontWeight::SEMIBOLD),
                ),
            )
            .when(!self.properties.rows.is_empty(), |body| {
                body.child(
                    uniform_list(
                        "svn-property-lines",
                        self.properties.rows.len(),
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            let colors = cx.theme().colors();
                            let font = theme::theme_settings(cx).buffer_font(cx);
                            range
                                .filter_map(|index| {
                                    let (kind, text) = this.properties.rows.get(index)?;
                                    let row = h_flex()
                                        .h(size * 1.6)
                                        .min_w_full()
                                        .px_4()
                                        .text_size(size)
                                        .font(font.clone())
                                        .text_color(colors.editor_foreground)
                                        .whitespace_nowrap();
                                    if let PropertyLine::Heading(status) = kind {
                                        return Some(
                                            row.gap_2()
                                                .child(
                                                    div()
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .child(text.clone()),
                                                )
                                                .child(
                                                    Label::new(*status)
                                                        .size(LabelSize::XSmall)
                                                        .color(Color::Muted),
                                                ),
                                        );
                                    }
                                    let (marker, color) = match kind {
                                        PropertyLine::Added => ("+", Color::Success),
                                        PropertyLine::Removed => ("−", Color::Error),
                                        _ => (" ", Color::Muted),
                                    };
                                    Some(
                                        row.when(*kind == PropertyLine::Added, |row| {
                                            row.bg(colors.editor_diff_hunk_added_background)
                                        })
                                        .when(*kind == PropertyLine::Removed, |row| {
                                            row.bg(colors.editor_diff_hunk_deleted_background)
                                        })
                                        .child(
                                            div()
                                                .w(size * 1.5)
                                                .flex_none()
                                                .text_color(color.color(cx))
                                                .child(marker),
                                        )
                                        .child(text.clone()),
                                    )
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                    .with_width_from_item(Some(self.properties.widest))
                    .min_h_0()
                    .w_full()
                    .flex_1(),
                )
            })
            .into_any_element()
    }
}

impl DiffView {
    fn options_menu(&self, folder: bool, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let undo = self
            .browser
            .upgrade()
            .filter(|_| self.data.editable)
            .and_then(|browser| {
                browser
                    .read(cx)
                    .undo_for(Some(&self.data.path))
                    .filter(|change| Some(&change.expected) == self.data.after.as_ref())
                    .map(Arc::downgrade)
            });
        let show_options = self.view.is_some() && !self.single;
        let properties = !folder && self.properties.count > 0;
        if !show_options && undo.is_none() && !properties {
            return None;
        }
        let item = cx.weak_entity();
        let options = self.options;
        Some(
            div().debug_selector(|| "svn-diff-menu".into()).child(
                ui::PopoverMenu::new("svn-diff-menu")
                    .trigger_with_tooltip(
                        IconButton::new("more", IconName::Ellipsis)
                            .disabled(self.pending.is_some())
                            .aria_label("Diff options"),
                        ui::Tooltip::text("Diff options"),
                    )
                    .anchor(gpui::Anchor::TopRight)
                    .menu(move |window, cx| {
                        let item = item.upgrade()?;
                        Some(ui::ContextMenu::build(window, cx, |mut menu, _, _| {
                            if show_options {
                                for (label, selected, context) in [
                                    ("Changes Only", options.context_only, true),
                                    ("Ignore Edge Whitespace", options.ignore_edges, false),
                                ] {
                                    let item = item.clone();
                                    menu = menu.toggleable_entry(
                                        label,
                                        selected,
                                        ui::IconPosition::End,
                                        None,
                                        move |window, cx| {
                                            item.update(cx, |item, cx| {
                                                item.toggle_display(context, window, cx)
                                            });
                                        },
                                    );
                                }
                                if undo.is_some() || properties {
                                    menu = menu.separator();
                                }
                            }
                            if let Some(change) = undo.clone() {
                                let item = item.clone();
                                menu =
                                    menu.entry("Undo Hunk Revert…", None, move |window, cx| {
                                        item.update(cx, |item, cx| {
                                            if item.pending.is_none() {
                                                item.browser
                                                    .update(cx, |browser, cx| {
                                                        browser.undo_change(&change, window, cx);
                                                    })
                                                    .log_err();
                                            }
                                        });
                                    });
                            }
                            if properties {
                                menu = menu.entry("Properties…", None, move |window, cx| {
                                    item.update(cx, |item, cx| {
                                        item.browser
                                            .update(cx, |browser, cx| {
                                                browser.ask(
                                                    Form::new("Property Changes", "Close")
                                                        .detail(item.properties.detail()),
                                                    window,
                                                    cx,
                                                    |_, _, _, _| Ok(()),
                                                )
                                            })
                                            .log_err();
                                    });
                                });
                            }
                            menu
                        }))
                    }),
            ),
        )
    }
}

impl Render for DiffView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.changes.len();
        let name = self
            .data
            .path
            .file_name()
            .unwrap_or(self.data.path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let mut tooltip = format!(
            "{}\n{} → {}",
            self.data.path.display(),
            self.data.before_label,
            self.data.after_label
        );
        if !self.data.note.is_empty() {
            tooltip.push('\n');
            tooltip.push_str(&self.data.note);
        }
        let folder = self.data.before.is_none() && self.data.after.is_none();
        let content = if folder {
            self.property_view(cx)
        } else if let Some(view) = &self.view {
            view.clone().into_any_element()
        } else if let Some(pictures) = &self.pictures {
            self.images(pictures, window, cx)
        } else {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .bg(cx.theme().colors().editor_background)
                .child(
                    v_flex()
                        .debug_selector(|| "svn-binary-summary".into())
                        .items_center()
                        .gap_1()
                        .child(Label::new("Binary file"))
                        .child(Label::new(size_change(&self.data)).color(Color::Muted)),
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .key_context("SvnDiff")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &crate::Refresh, window, cx| this.refresh(window, cx)))
            .on_action(cx.listener(|this, _: &crate::Update, window, cx| {
                this.command(crate::commands::Command::Update, window, cx)
            }))
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .w_full()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .id("svn-diff-details")
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .overflow_hidden()
                            .tooltip(ui::Tooltip::text(tooltip))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(Label::new(name).size(LabelSize::Small)),
                            )
                            .when(
                                self.summary.added > 0 || self.summary.removed > 0,
                                |details| {
                                    details.child(ui::DiffStat::new(
                                        "svn-diff-stat",
                                        self.summary.added,
                                        self.summary.removed,
                                    ))
                                },
                            )
                            .when_some(
                                self.summary.encoding_change.clone(),
                                |details, encoding| {
                                    details.child(
                                        Label::new(encoding)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                },
                            ),
                    )
                    .when(count > 0, |bar| {
                        bar.child(
                            IconButton::new("previous", IconName::ChevronUp)
                                .aria_label("Previous change")
                                .tooltip(ui::Tooltip::text("Previous change"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.navigate_change(
                                        (this.index + count - 1) % count,
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Label::new(format!("{} / {count}", self.index + 1))
                                .size(LabelSize::Small),
                        )
                        .child(
                            IconButton::new("next", IconName::ChevronDown)
                                .aria_label("Next change")
                                .tooltip(ui::Tooltip::text("Next change"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.navigate_change((this.index + 1) % count, window, cx)
                                })),
                        )
                    })
                    .when_some(self.view.as_ref().filter(|_| !self.single), |bar, view| {
                        let editor = view.read(cx);
                        let (icon, label) = match editor.diff_view_style() {
                            settings::DiffViewStyle::Unified => {
                                (IconName::DiffSplit, "Switch to split diff")
                            }
                            settings::DiffViewStyle::Split if editor.is_split() => {
                                (IconName::DiffUnified, "Switch to unified diff")
                            }
                            settings::DiffViewStyle::Split => (
                                IconName::DiffSplitAuto,
                                "Split when wider. Click for unified diff.",
                            ),
                        };
                        bar.child(
                            IconButton::new("toggle-split", icon)
                                .disabled(self.pending.is_some())
                                .aria_label(label)
                                .tooltip(ui::Tooltip::text(label))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(view) = &this.view {
                                        let split = view.update(cx, |editor, cx| {
                                            editor.toggle_split(
                                                &editor::ToggleSplitDiff,
                                                window,
                                                cx,
                                            );
                                            editor.diff_view_style()
                                                == settings::DiffViewStyle::Split
                                        });
                                        this.options.split = Some(split);
                                        this.browser
                                            .update(cx, |browser, cx| {
                                                browser.comparison.split = Some(split);
                                                browser.persist_draft(cx);
                                            })
                                            .log_err();
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .when(!folder, |bar| {
                        bar.child(
                            IconButton::new("jump-to-source", IconName::ArrowUpRight)
                                .aria_label("Jump to source")
                                .tooltip(ui::Tooltip::text("Jump to source"))
                                .disabled(
                                    self.pending.is_some() || self.browser.upgrade().is_none(),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.jump_to_source(window, cx)
                                })),
                        )
                    })
                    .child(
                        IconButton::new("refresh-diff", IconName::RotateCw)
                            .aria_label("Refresh comparison")
                            .disabled(self.pending.is_some())
                            .tooltip(ui::Tooltip::text("Refresh comparison"))
                            .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
                    )
                    .children(self.options_menu(folder, cx)),
            )
            .child(
                div()
                    .debug_selector(|| "svn-diff-body".into())
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(content),
            )
    }
}

#[test]
fn property_diff_keeps_context_and_highlights_only_changed_lines() {
    let mut data = svn::Diff::default();
    for (name, before, after) in [
        (
            "svn:ignore",
            "*.sln\nIntermediate\nSaved\nobj\nBinaries\n.cache\n",
            "*.sln\nBinaries\nIntermediate\nSaved\nobj\n.cache\n",
        ),
        ("unchanged", "original", "original"),
        ("custom", "one\ntwo\nthree", "one\n二\nthree"),
    ] {
        data.old_properties
            .insert(name.into(), before.as_bytes().to_vec());
        data.new_properties
            .insert(name.into(), after.as_bytes().to_vec());
    }
    let changes = PropertyDiff::new(&data);
    assert_eq!(changes.count, 2);
    assert_eq!(
        changes.detail(),
        "custom · Modified\n  one\n- two\n+ 二\n  three\n\nsvn:ignore · Modified\n  *.sln\n+ Binaries\n  Intermediate\n  Saved\n  obj\n- Binaries\n  .cache\n"
    );
}

#[test]
fn property_diff_distinguishes_line_endings_and_measures_display_columns() {
    let mut data = svn::Diff::default();
    data.old_properties
        .insert("eol".into(), b"value\r\nsecond\n".to_vec());
    data.new_properties
        .insert("eol".into(), b"value\nsecond".to_vec());
    let changes = PropertyDiff::new(&data);
    assert_eq!(
        changes.detail(),
        "eol · Modified\n- value  [CRLF]\n- second  [LF]\n+ value  [LF]\n+ second  [No newline]\n"
    );
    data.old_properties.clear();
    data.new_properties.insert(
        "eol".into(),
        "日本語の設定変更\nlonger_ASCII_setting\n"
            .as_bytes()
            .to_vec(),
    );
    let changes = PropertyDiff::new(&data);
    assert_eq!(
        changes
            .rows
            .get(changes.widest)
            .map(|(_, text)| text.as_ref()),
        Some("longer_ASCII_setting")
    );
}

#[test]
fn property_diff_preserves_missing_empty_and_binary_values() {
    let mut data = svn::Diff::default();
    data.new_properties.insert("empty".into(), Vec::new());
    data.old_properties
        .insert("removed".into(), b"old\nvalue".to_vec());
    data.new_properties.insert("binary".into(), vec![0, 255]);
    let changes = PropertyDiff::new(&data);
    assert_eq!(changes.count, 3);
    assert_eq!(
        changes.detail(),
        "binary · Added\n+ Binary value · 2 B\n\nempty · Added\n+ (empty value)\n\nremoved · Deleted\n- old\n- value\n"
    );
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
        let Preview::Text(text) = prepare(&data, options).preview else {
            anyhow::bail!("Expected plain text")
        };
        assert_eq!(text.before.as_deref(), data.before.is_none().then_some(""));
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
    let Preview::Image(images) = prepare(&data, options).preview else {
        anyhow::bail!("Expected one image")
    };
    assert!(images.new.is_some() && images.old.is_none() && images.difference.is_none());
    data.before = Some(png(80)?);
    let Preview::Image(images) = prepare(&data, options).preview else {
        anyhow::bail!("Expected both images")
    };
    assert!(images.new.is_some() && images.old.is_some() && images.difference.is_some());
    Ok(())
}

#[test]
fn image_dimensions_and_unavailable_previews() {
    let pictures = Pictures {
        old: Some(rendered(image::RgbaImage::new(160, 32))),
        new: Some(rendered(image::RgbaImage::new(40, 80))),
        difference: None,
    };
    assert_eq!(pictures.maximum_size(), gpui::size(160., 80.));

    let mut data = svn::Diff {
        path: "broken.png".into(),
        before: Some(vec![0, 1]),
        after: Some(vec![0, 1]),
        ..Default::default()
    };
    let image = prepare(&data, ViewOptions::default());
    assert!(matches!(image.preview, Preview::File));
    assert_eq!(size_change(&data), "2 B → 2 B");
    data.path = "asset.bin".into();
    data.after = Some(vec![0, 2, 3]);
    let asset = prepare(&data, ViewOptions::default());
    assert!(matches!(asset.preview, Preview::File));
    assert_eq!(size_change(&data), "2 B → 3 B");
    data.before = None;
    data.after = Some(vec![0; 1234]);
    assert_eq!(size_change(&data), "— → 1.2 KB");
    assert_eq!(binary_size(11_950), "11.7 KB");
    assert_eq!(binary_size(1024 * 1024), "1 MB");
    assert_eq!(binary_size(3 * 1024 * 1024 * 1024), "3 GB");
}

#[test]
fn only_changes_in_encoding_are_reported() {
    let mut data = svn::Diff {
        path: "preview.txt".into(),
        before: Some(b"one\r\n".to_vec()),
        after: Some(b"two\n".to_vec()),
        ..Default::default()
    };
    let encoding = |diff: &svn::Diff| {
        prepare(diff, ViewOptions::default())
            .summary
            .encoding_change
    };
    assert_eq!(encoding(&data), None);
    data.after = Some(b"\xef\xbb\xbftwo\n".to_vec());
    assert_eq!(encoding(&data).as_deref(), Some("UTF-8 → UTF-8 BOM"));
    data.before = None;
    assert_eq!(encoding(&data), None);
    data.before = data.after.take();
    assert_eq!(encoding(&data), None);
}

#[cfg(test)]
#[gpui::test]
fn images_share_the_same_scale_and_never_exceed_native_pixels(cx: &mut gpui::TestAppContext) {
    struct ImageLayout {
        pictures: Pictures,
        width: f32,
        height: f32,
        scale: f32,
    }
    impl Render for ImageLayout {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let mut body = h_flex()
                .id("image-panes")
                .debug_selector(|| "image-panes".into())
                .w(px(self.width * 2.))
                .h(px(self.height));
            for (name, image) in [("old", &self.pictures.old), ("new", &self.pictures.new)] {
                if let Some(image) = image {
                    body = body.child(
                        div().flex_1().min_w_0().h_full().child(
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    self.pictures
                                        .scaled_image(image, self.scale)
                                        .debug_selector(|| name.into()),
                                ),
                        ),
                    );
                }
            }
            div().size_full().child(body)
        }
    }
    let (view, cx) = cx.add_window_view(|_, _| ImageLayout {
        pictures: Pictures {
            old: Some(rendered(image::RgbaImage::new(160, 32))),
            new: Some(rendered(image::RgbaImage::new(40, 80))),
            difference: None,
        },
        width: 240.,
        height: 200.,
        scale: 1.,
    });
    let mut failures = Vec::new();
    for (width, height, scale, expected) in [
        (240., 200., 1., 1.),
        (80., 100., 1., 0.5),
        (240., 20., 1., 0.25),
        (240., 200., 2., 0.5),
    ] {
        view.update(cx, |view, cx| {
            view.width = width;
            view.height = height;
            view.scale = scale;
            cx.notify();
        });
        cx.run_until_parked();
        let panes = cx.debug_bounds("image-panes");
        for (name, original_width, original_height) in [("old", 160_f32, 32_f32), ("new", 40., 80.)]
        {
            let bounds = cx.debug_bounds(name);
            if !bounds.is_some_and(|bounds| {
                let fit =
                    (bounds.size.width / original_width).min(bounds.size.height / original_height);
                (fit - px(expected)).abs() < px(0.01)
            }) {
                failures.push(format!(
                    "{name} {bounds:?}, panes {panes:?} at scale {scale}, expected {expected}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[cfg(test)]
#[gpui::test]
async fn new_file_lines_and_binary_summary(cx: &mut gpui::TestAppContext) {
    let result = exercise_file_previews(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

#[cfg(test)]
async fn exercise_file_previews(cx: &mut gpui::TestAppContext) -> Result<()> {
    crate::tests::init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("previews");
    crate::tests::create_wc(&root)?;
    let fs = fs::FakeFs::new(cx.executor());
    fs.insert_tree(
        &root,
        serde_json::json!({"new.txt":"new", "asset.bin":"binary"}),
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
        .context("Missing SVN browser")?;
    let compare = |data: svn::Diff, options: ViewOptions, cx: &mut gpui::VisualTestContext| {
        browser.update_in(cx, |browser, window, cx| {
            browser.comparison = options;
            open(
                browser,
                Operation::Diff {
                    comparison: svn::Comparison::Working(data.path.clone()),
                    limit: svn::MAX_DIFF_LIMIT,
                },
                data,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<DiffView>(cx))
            .context("Missing comparison")
    };
    for (text, label, lines, context) in [
        ("  first  \r\n\r\n最終行", "Working copy", 3, false),
        ("  one  \ntwo\n", "Unsaved editor", 2, true),
        ("", "Working copy", 0, false),
    ] {
        let item = compare(
            svn::Diff {
                path: root.join("new.txt"),
                before_label: "New file".into(),
                after_label: label.into(),
                after: Some(text.as_bytes().to_vec()),
                ..Default::default()
            },
            ViewOptions {
                split: Some(false),
                context_only: context,
                ignore_edges: context,
                ..Default::default()
            },
            cx,
        )?;
        item.read_with(cx, |item, cx| -> Result<()> {
            assert!(!item.single);
            assert_eq!((item.summary.added, item.summary.removed), (lines, 0));
            let view = item.view.as_ref().context("Missing text editor")?.read(cx);
            let snapshot = view.rhs_editor().read(cx).buffer().read(cx).snapshot(cx);
            let added = snapshot
                .row_infos(Default::default())
                .filter(|row| {
                    row.diff_status
                        .is_some_and(|status| status.kind == buffer_diff::DiffHunkStatusKind::Added)
                })
                .count();
            assert_eq!(added, lines);
            Ok(())
        })?;
        assert!(cx.debug_bounds("svn-revert-hunk-0").is_none());
    }
    compare(
        svn::Diff {
            path: root.join("asset.bin"),
            before: Some(vec![0, 1]),
            after: Some(vec![0, 2, 3]),
            ..Default::default()
        },
        ViewOptions::default(),
        cx,
    )?;
    for (width, height) in [(960., 540.), (451., 737.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        cx.run_until_parked();
        let body = cx
            .debug_bounds("svn-diff-body")
            .context("Missing comparison area")?;
        let summary = cx
            .debug_bounds("svn-binary-summary")
            .context("Missing binary summary")?;
        assert!((summary.center().x - body.center().x).abs() <= px(1.));
        assert!((summary.center().y - body.center().y).abs() <= px(1.));
        assert!(cx.debug_bounds("svn-diff-menu").is_none());
    }
    Ok(())
}

#[cfg(test)]
#[gpui::test]
async fn compare_selective_context_and_inline_revert(cx: &mut gpui::TestAppContext) {
    let result = exercise_inline_changes(cx).await;
    assert!(result.is_ok(), "{result:?}");
}

#[cfg(test)]
async fn exercise_inline_changes(cx: &mut gpui::TestAppContext) -> Result<()> {
    crate::tests::init_test(cx);
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("inline");
    let path = root.join("changed.txt");
    crate::tests::create_wc(&root)?;
    let fs = fs::FakeFs::new(cx.executor());
    fs.insert_tree(&root, serde_json::json!({"changed.txt":"local"}))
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
        .context("Missing SVN browser")?;
    let original = (0..110)
        .map(|row| format!("row {row:03}\n"))
        .collect::<String>();
    let after = original
        .replace("row 015", "one\nmore")
        .replace("row 055", "変更")
        .replace("row 090\n", "");
    browser.update_in(cx, |browser, window, cx| {
        browser.comparison.context_only = true;
        browser.comparison.split = Some(false);
        open(
            browser,
            Operation::Diff {
                comparison: svn::Comparison::Working(path.clone()),
                limit: svn::MAX_DIFF_LIMIT,
            },
            svn::Diff {
                path,
                before: Some(original.into_bytes()),
                after: Some(after.clone().into_bytes()),
                before_label: "BASE".into(),
                after_label: "Working copy".into(),
                editable: true,
                ..Default::default()
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();
    let item = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<DiffView>(cx))
        .context("Missing comparison")?;
    let view = item
        .read_with(cx, |item, _| item.view.clone())
        .context("Missing editor")?;
    item.read_with(cx, |item, cx| {
        assert_eq!(item.tab_content_text(0, cx), "Changes");
        assert_eq!(item.tab_content_text(2, cx), "Changes");
        assert_eq!((item.summary.added, item.summary.removed), (3, 3));
    });
    let verify_ranges = |cx: &mut gpui::VisualTestContext| -> Result<()> {
        item.read_with(cx, |item, cx| {
            let view = view.read(cx);
            for side in std::iter::once(view.rhs_editor()).chain(view.lhs_editor()) {
                let snapshot = side.read(cx).buffer().read(cx).snapshot(cx);
                assert!(!snapshot.show_headers());
                let indices = snapshot
                    .diff_hunks()
                    .map(|hunk| item.hunk_index(side, hunk.multi_buffer_range, cx))
                    .collect::<Vec<_>>();
                assert_eq!(indices, vec![Some(0), Some(1), Some(2)]);
            }
        });
        Ok(())
    };
    verify_ranges(cx)?;
    item.update_in(cx, |item, window, cx| {
        item.hunk_action(1, HunkAction::Revert, window, cx)
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    assert_eq!(item.read_with(cx, |item, _| item.index), 0);
    item.read_with(cx, |item, cx| {
        assert_eq!(item.hidden_context(0, cx), (true, true));
        assert_eq!(item.hidden_context(1, cx), (true, true));
    });
    let click = |name: &'static str, cx: &mut gpui::VisualTestContext| -> Result<()> {
        let center = cx
            .debug_bounds(name)
            .with_context(|| format!("Missing {name}"))?
            .center();
        cx.simulate_click(center, gpui::Modifiers::default());
        cx.run_until_parked();
        Ok(())
    };
    let body = cx
        .debug_bounds("svn-diff-body")
        .context("Missing editor bounds")?;
    let revert = cx
        .debug_bounds("svn-revert-hunk-0")
        .context("Missing gutter button")?;
    assert!(revert.left() >= body.left() && revert.right() < body.left() + px(48.));
    click("svn-expand-below-0", cx)?;
    item.read_with(cx, |item, cx| {
        assert_eq!(item.hidden_context(0, cx), (true, false));
        assert_eq!(item.hidden_context(1, cx), (false, true));
        assert_eq!(item.hidden_context(2, cx), (true, true));
    });
    view.update_in(cx, |view, window, cx| view.split(window, cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.is_split()));
    verify_ranges(cx)?;
    item.update_in(cx, |item, window, cx| {
        item.hunk_action(2, HunkAction::ExpandAbove, window, cx)
    });
    cx.run_until_parked();
    verify_ranges(cx)?;
    item.update_in(cx, |item, window, cx| {
        assert_eq!(item.hidden_context(1, cx), (false, false));
        assert_eq!(item.hidden_context(2, cx), (false, true));
        item.navigate_change(1, window, cx);
    });
    cx.run_until_parked();
    click("svn-revert-hunk-1", cx)?;
    assert!(workspace.read_with(cx, |workspace, cx| {
        workspace.active_modal::<dialog::Dialog>(cx).is_some()
    }));
    browser.update(cx, |browser, _| {
        browser.comparison.context_only = false;
        browser.comparison.ignore_edges = true;
    });
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    item.read_with(cx, |item, _| {
        assert!(item.options.context_only && !item.options.ignore_edges);
        assert_eq!((item.summary.added, item.summary.removed), (2, 2));
        assert_eq!(
            item.test_snapshot(),
            (2, after.replace("変更", "row 055").as_bytes())
        );
    });
    click("svn-diff-menu", cx)?;
    browser.update(cx, |browser, _| -> Result<()> {
        let change = browser.undo.last().context("Missing undo entry")?;
        browser.undo.push(Arc::new(crate::browser::UndoChange {
            path: change.path.clone(),
            expected: change.expected.clone(),
            restore: b"different change".to_vec(),
        }));
        Ok(())
    })?;
    click("MENU_ITEM-Undo Hunk Revert…", cx)?;
    assert!(workspace.read_with(cx, |workspace, cx| {
        workspace.active_modal::<dialog::Dialog>(cx).is_none()
    }));
    assert_eq!(
        browser.read_with(cx, |browser, _| browser.last_message.clone()),
        "This undo is no longer available."
    );
    click("svn-diff-menu", cx)?;
    click("MENU_ITEM-Changes Only", cx)?;
    assert!(!item.read_with(cx, |item, _| item.options.context_only));
    click("svn-diff-menu", cx)?;
    click("MENU_ITEM-Ignore Edge Whitespace", cx)?;
    assert!(item.read_with(cx, |item, _| item.options.ignore_edges));
    assert!(cx.debug_bounds("svn-revert-hunk-0").is_none());
    Ok(())
}
