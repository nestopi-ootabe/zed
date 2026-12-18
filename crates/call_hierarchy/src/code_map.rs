mod analysis;
mod graph;
mod syntax;
#[cfg(test)]
mod tests;

use collections::HashSet;
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use gpui::{
    Bounds, ClickEvent, CursorStyle, Entity, EventEmitter, FocusHandle, Focusable, Hsla, IsZero,
    MouseButton, MouseDownEvent, MouseMoveEvent, PathBuilder, Point, ScrollDelta, ScrollEvent,
    Task, WeakEntity, canvas, point,
};
use language::{Anchor, Buffer, Location, ToPoint};
use ui::{Tooltip, prelude::*};
use util::ResultExt;
use workspace::{Workspace, item::Item};

use crate::CallHierarchyMode as Direction;
use graph::{CARD_WIDTH, COLUMN, Card, Graph, HEADER, NodeId, ROW, Relation, Selection};

pub(super) fn open(editor: Entity<Editor>, window: &mut Window, cx: &mut App) {
    let editor = editor.read(cx);
    let Some(workspace) = editor.workspace() else {
        return;
    };
    let Some((buffer, position)) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
    else {
        return;
    };

    let map = cx.new(|cx| {
        let mut map = CodeMap {
            workspace: workspace.downgrade(),
            buffer,
            position,
            focus: cx.focus_handle(),
            root_task: None,
            error: None,
            graph: Graph::default(),
            filter: None,
            follow: false,
            pan: Point::default(),
            zoom: 1.,
            viewport: Bounds::default(),
            drag: None,
            dragged: false,
        };
        map.refresh(cx);
        map
    });
    workspace.update(cx, |workspace, cx| {
        workspace.add_item_to_active_pane(Box::new(map), None, true, window, cx);
    });
}

struct CodeMap {
    workspace: WeakEntity<Workspace>,
    buffer: Entity<Buffer>,
    position: Anchor,
    focus: FocusHandle,
    root_task: Option<Task<()>>,
    error: Option<SharedString>,
    graph: Graph,
    filter: Option<Relation>,
    follow: bool,
    pan: Point<Pixels>,
    zoom: f32,
    viewport: Bounds<Pixels>,
    drag: Option<Point<Pixels>>,
    dragged: bool,
}

impl EventEmitter<()> for CodeMap {}

impl Item for CodeMap {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.graph.nodes.first().map_or_else(
            || "Code Map".into(),
            |card| format!("Code Map · {}", card.title()).into(),
        )
    }

    fn to_item_events(_: &(), f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        f(workspace::item::ItemEvent::UpdateTab)
    }
}

impl Focusable for CodeMap {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl CodeMap {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let buffer = self.buffer.clone();
        let position = self.position;
        self.graph = Graph::default();
        self.filter = None;
        self.follow = false;
        self.error = None;
        self.pan = Point::default();
        self.zoom = 1.;
        self.root_task = Some(cx.spawn(async move |this, cx| {
            let result = analysis::root(&project, buffer, position, cx).await;
            this.update(cx, |this, cx| {
                this.root_task = None;
                match result {
                    Ok(members) => {
                        this.graph = Graph::new(members);
                        for direction in [Direction::Incoming, Direction::Outgoing] {
                            this.toggle(0, direction, cx);
                        }
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.emit(());
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn toggle(&mut self, id: NodeId, direction: Direction, cx: &mut Context<Self>) {
        let Some(card) = self.graph.nodes.get(id) else {
            return;
        };
        let branch = card.branch(direction);
        if branch.open {
            self.graph.collapse(id, direction);
            cx.notify();
            return;
        }
        if branch.loaded {
            if let Some(card) = self.graph.nodes.get_mut(id) {
                card.branch_mut(direction).open = true;
            }
            self.reveal_branch(id, direction);
            cx.notify();
            return;
        }
        let members = card
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| self.graph.repeated_at(id, member).is_none())
            .map(|(row, member)| (row, member.clone()))
            .collect::<Vec<_>>();
        if members.is_empty() {
            if let Some(ancestor) = card
                .members
                .first()
                .and_then(|member| self.graph.repeated_at(id, member))
            {
                self.focus_card(ancestor, cx);
            }
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let Some(card) = self.graph.nodes.get_mut(id) else {
            return;
        };
        let branch = card.branch_mut(direction);
        branch.open = true;
        branch.message = None;
        branch.loading = Some(cx.spawn(async move |this, cx| {
            let result = analysis::neighbors(&project, members, direction, id == 0, cx).await;
            this.update(cx, |this, cx| {
                let Some(card) = this.graph.nodes.get_mut(id) else {
                    return;
                };
                let branch = card.branch_mut(direction);
                branch.loading = None;
                branch.message = result.warning;
                if result.entries.is_empty() && branch.message.is_some() {
                    branch.open = false;
                } else {
                    this.graph.insert(id, direction, result.entries);
                    if id == 0 && this.graph.selection.is_none() {
                        this.fit();
                    } else if this
                        .graph
                        .selection
                        .is_some_and(|selection| selection.node == id)
                    {
                        this.reveal_branch(id, direction);
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn select(&mut self, id: NodeId, row: Option<usize>, double: bool, cx: &mut Context<Self>) {
        let selection = Selection { node: id, row };
        self.graph.selection = Some(selection);
        if double && let Some(direction) = self.graph.nodes.get(id).and_then(Card::direction) {
            self.toggle(id, direction, cx);
        }
        cx.notify();
    }

    fn focus_card(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if let Some(card) = self.graph.nodes.get(id) {
            self.graph.selection = (id != 0).then_some(Selection {
                node: id,
                row: None,
            });
            self.pan = point(
                px(-COLUMN * card.depth as f32),
                px(-card.top - card.height() / 2.),
            ) * self.zoom;
            cx.notify();
        }
    }

    fn reveal_branch(&mut self, id: NodeId, direction: Direction) {
        let Some(card) = self.graph.nodes.get(id) else {
            return;
        };
        let children = &card.branch(direction).children;
        let Some(child) = children
            .iter()
            .filter_map(|id| self.graph.nodes.get(*id))
            .min_by(|a, b| {
                let distance = |child: &Card| {
                    (child.top + child.height() / 2. - card.top - card.height() / 2.).abs()
                };
                distance(a).total_cmp(&distance(b))
            })
        else {
            return;
        };
        let half = self.viewport.size.width / 2.;
        let left = px(card.left().min(child.left()) - 16.) * self.zoom;
        let right = px(card.left().max(child.left()) + CARD_WIDTH + 16.) * self.zoom;
        if direction == Direction::Incoming {
            self.pan.x = self.pan.x.max(-half - left);
        } else {
            self.pan.x = self.pan.x.min(half - right);
        }
        let half = self.viewport.size.height / 2.;
        let top = px(child.top - 16.) * self.zoom;
        let bottom = px(child.top + child.height() + 16.) * self.zoom;
        if bottom - top <= self.viewport.size.height {
            self.pan.y = self.pan.y.clamp(-half - top, half - bottom);
        }
    }

    fn fit(&mut self) {
        if self.viewport.size.is_zero() {
            return;
        }
        let mut horizontal = 0.0f32..0.0f32;
        let mut vertical = 0.0f32..0.0f32;
        for card in self
            .graph
            .visible()
            .into_iter()
            .filter_map(|id| self.graph.nodes.get(id))
        {
            horizontal.start = horizontal.start.min(card.left());
            horizontal.end = horizontal.end.max(card.left() + CARD_WIDTH);
            vertical.start = vertical.start.min(card.top);
            vertical.end = vertical.end.max(card.top + card.height());
        }
        let width = self.viewport.size.width.as_f32() / (horizontal.end - horizontal.start + 48.);
        let height = self.viewport.size.height.as_f32() / (vertical.end - vertical.start + 48.);
        self.zoom = width.min(height).clamp(0.6, 1.);
        self.pan = point(
            px(horizontal.start + horizontal.end),
            px(vertical.start + vertical.end),
        ) * (-self.zoom / 2.);
    }

    fn zoom(&mut self, factor: f32, center: Point<Pixels>, cx: &mut Context<Self>) {
        let zoom = (self.zoom * factor).clamp(0.4, 2.);
        self.pan += (center - self.pan) * (1. - zoom / self.zoom);
        self.zoom = zoom;
        cx.notify();
    }

    fn scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.delta {
            ScrollDelta::Pixels(pixels) => pixels,
            ScrollDelta::Lines(lines) => lines.map(|amount| px(32. * amount)),
        };
        if event.modifiers.control || event.modifiers.platform {
            self.zoom(
                (delta.y.as_f32() * 0.008).exp(),
                event.position - self.viewport.center(),
                cx,
            );
        } else {
            self.pan += if event.modifiers.shift && delta.x == px(0.) {
                point(delta.y, px(0.))
            } else {
                delta
            };
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn open_source(&self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                let position = location.range.start.to_point(location.buffer.read(cx));
                let editor = workspace.open_project_item::<Editor>(
                    Some(workspace.active_pane().clone()),
                    location.buffer,
                    true,
                    true,
                    true,
                    true,
                    window,
                    cx,
                );
                editor.update(cx, |editor, cx| {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |selections| {
                            selections.select_ranges([position..position]);
                        },
                    );
                });
            })
            .log_err();
    }
}

impl Relation {
    fn color(self) -> Color {
        match self {
            Self::Call => Color::Accent,
            Self::Read => Color::Success,
            Self::Write | Self::ReadWrite => Color::Warning,
            Self::Event => Color::Debugger,
            Self::Reference => Color::Muted,
        }
    }
}

struct Connector {
    start: Point<Pixels>,
    end: Point<Pixels>,
    color: Hsla,
    selected: bool,
}

impl Connector {
    fn paint(&self, origin: Point<Pixels>, zoom: f32, window: &mut Window) {
        let start = origin + self.start;
        let end = origin + self.end;
        let middle = (start + end) * 0.5;
        let mut line = PathBuilder::stroke(px(if self.selected { 2.2 } else { 1.5 }) * zoom);
        line.move_to(start);
        line.curve_to(middle, point(middle.x, start.y));
        line.curve_to(end, point(middle.x, end.y));
        let tip = px(6.) * zoom;
        line.move_to(end - point(tip, tip * 0.6));
        line.line_to(end);
        line.line_to(end - point(tip, -tip * 0.6));
        if let Some(path) = line.build().log_err() {
            window.paint_path(path, self.color);
        }
    }
}

impl CodeMap {
    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let filters = [
            (None, "All"),
            (Some(Relation::Call), "→ Calls"),
            (Some(Relation::Read), "R Reads"),
            (Some(Relation::Write), "W Writes"),
            (Some(Relation::Reference), "References"),
            (Some(Relation::Event), "⚡ Events"),
        ];
        h_flex()
            .flex_wrap()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Button::new("structure", "Structure")
                    .toggle_state(!self.follow)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.follow = false;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("path", "Path")
                    .toggle_state(self.follow)
                    .tooltip(Tooltip::text(
                        "Show only connected paths through the selection",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.follow = true;
                        cx.notify();
                    })),
            )
            .child(div().mx_1().h_4().w_px().bg(cx.theme().colors().border))
            .children(
                filters
                    .into_iter()
                    .enumerate()
                    .map(|(index, (filter, label))| {
                        Button::new(("relation", index), label)
                            .size(ButtonSize::Compact)
                            .color(filter.map_or(Color::Default, Relation::color))
                            .toggle_state(self.filter == filter)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.filter = filter;
                                cx.notify();
                            }))
                    }),
            )
            .child(div().flex_1())
            .child(
                IconButton::new("zoom-out", IconName::Dash)
                    .tooltip(Tooltip::text("Zoom out"))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.zoom(1. / 1.2, Point::default(), cx)),
                    ),
            )
            .child(
                Button::new("zoom-reset", format!("{:.0}%", self.zoom * 100.))
                    .size(ButtonSize::Compact)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.zoom(1. / this.zoom, Point::default(), cx)
                    })),
            )
            .child(
                IconButton::new("zoom-in", IconName::Plus)
                    .tooltip(Tooltip::text("Zoom in"))
                    .on_click(cx.listener(|this, _, _, cx| this.zoom(1.2, Point::default(), cx))),
            )
            .child(
                IconButton::new("origin", IconName::GitBranch)
                    .tooltip(Tooltip::text("Center the original symbol"))
                    .on_click(cx.listener(|this, _, _, cx| this.focus_card(0, cx))),
            )
            .child(
                IconButton::new("fit", IconName::Maximize)
                    .tooltip(Tooltip::text("Fit expanded branches"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.fit();
                        cx.notify();
                    })),
            )
            .child(
                IconButton::new("refresh", IconName::RotateCw)
                    .tooltip(Tooltip::text("Refresh from the original symbol"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    fn breadcrumbs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.graph.selection.map_or(0, |s| s.node);
        let mut path = self.graph.path(selected);
        if self
            .graph
            .nodes
            .get(selected)
            .is_some_and(|card| card.depth > 0)
        {
            path.reverse();
        }
        let active = self.graph.highlighted(&path);
        let mut row = h_flex()
            .id("code-map-path")
            .flex_1()
            .min_w_0()
            .overflow_x_scroll()
            .gap_1();
        for (index, id) in path.into_iter().enumerate() {
            let Some(card) = self.graph.nodes.get(id) else {
                continue;
            };
            let mut members = card
                .members
                .iter()
                .enumerate()
                .filter(|(row, member)| !member.is_type() && active.contains(&(id, *row)));
            let title = match (members.next(), members.next()) {
                (Some((_, member)), None) if member.owner.is_some() => {
                    format!("{}.{}", card.title(), member.label()).into()
                }
                (Some((_, member)), None) => member.label(),
                _ => card.title(),
            };
            row = row
                .when(index != 0, |row| {
                    row.child(
                        Icon::new(IconName::ArrowRight)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                })
                .child(
                    Button::new(("path", id), title)
                        .when(id == 0, |button| {
                            button.start_icon(Icon::new(IconName::GitBranch))
                        })
                        .color(if id == 0 {
                            Color::Accent
                        } else {
                            Color::Default
                        })
                        .size(ButtonSize::Compact)
                        .toggle_state(selected == id)
                        .on_click(cx.listener(move |this, _, _, cx| this.focus_card(id, cx))),
                );
        }
        h_flex()
            .px_2()
            .py_1()
            .bg(cx.theme().colors().panel_background)
            .child(row)
            .child(
                Button::new("collapse", "Collapse branches")
                    .size(ButtonSize::Compact)
                    .on_click(cx.listener(|this, _, _, cx| {
                        for card in this.graph.nodes.iter_mut().skip(1) {
                            for branch in [&mut card.callers, &mut card.dependencies] {
                                branch.open = false;
                                branch.loading = None;
                            }
                        }
                        this.graph.selection = None;
                        this.fit();
                        cx.notify();
                    })),
            )
    }

    fn render_card(
        &self,
        id: NodeId,
        card: &Card,
        origin: Point<Pixels>,
        active: &HashSet<(NodeId, usize)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zoom = self.zoom;
        let position = origin + point(px(card.left()), px(card.top)) * zoom;
        let colors = cx.theme().colors();
        let selected = self.graph.selection.filter(|selected| selected.node == id);
        let emphasized = id == 0
            || (self.graph.selection.is_none() && self.filter.is_none())
            || card
                .members
                .iter()
                .enumerate()
                .any(|(row, _)| active.contains(&(id, row)));
        let mut header = h_flex()
            .id("header")
            .h(px(HEADER * zoom))
            .w_full()
            .px(px(8. * zoom))
            .gap(px(5. * zoom))
            .cursor_pointer()
            .bg(if id == 0 || selected.is_some() {
                colors.element_selected
            } else {
                colors.element_background
            })
            .hover(|style| style.bg(colors.element_hover))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.select(id, None, event.click_count() == 2, cx);
            }));
        let direction = card.direction();
        let cyclic = card
            .members
            .iter()
            .all(|member| self.graph.repeated_at(id, member).is_some());
        let toggle = direction.map(|direction| {
            let branch = card.branch(direction);
            let (label, tip) = if cyclic {
                ("↩", "Return to the earlier occurrence")
            } else if branch.loading.is_some() {
                ("…", "Cancel loading")
            } else if branch.message.is_some() && !branch.loaded {
                ("!", "Retry")
            } else if branch.loaded && branch.children.is_empty() {
                ("·", "No further results")
            } else if branch.open {
                ("−", "Collapse this branch")
            } else if direction == Direction::Incoming {
                ("+", "Expand callers to the left")
            } else {
                ("+", "Expand dependencies to the right")
            };
            div()
                .id("expand")
                .flex()
                .justify_center()
                .items_center()
                .size(px(23. * zoom))
                .rounded_sm()
                .text_size(px(16. * zoom))
                .text_color(colors.text_accent)
                .bg(colors.ghost_element_hover)
                .hover(|style| style.bg(colors.element_selected))
                .child(label)
                .tooltip(Tooltip::text(tip))
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    if event.click_count() == 1 {
                        this.select(id, None, true, cx);
                    }
                }))
        });
        let title = card.title();
        let type_link = card.links.iter().find(|link| {
            card.members
                .get(link.row)
                .is_some_and(analysis::Member::is_type)
        });
        let mut title_element = div()
            .flex_1()
            .truncate()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(title.clone());
        if id == 0 {
            title_element = title_element.text_color(colors.text_accent);
        }
        let tooltip = type_link
            .and_then(|link| link.sites.first())
            .map(|site| format!("{title} · Type used at {}", source_label(site, cx)).into())
            .unwrap_or(title);
        header = header.tooltip(Tooltip::text(tooltip));
        header = if direction == Some(Direction::Incoming) {
            header.children(toggle).child(title_element)
        } else {
            header
                .child(title_element)
                .when(
                    type_link.is_some() && Relation::Reference.matches(self.filter),
                    |header| {
                        header.child(
                            div()
                                .text_size(px(11. * zoom))
                                .text_color(colors.text_muted)
                                .child("Ref"),
                        )
                    },
                )
                .children(toggle)
        };
        v_flex()
            .id(("code-map-card", id))
            .absolute()
            .left(position.x)
            .top(position.y)
            .w(px(CARD_WIDTH * zoom))
            .rounded_md()
            .overflow_hidden()
            .border_1()
            .border_color(if id == 0 || selected.is_some() {
                colors.border_focused
            } else {
                colors.border
            })
            .text_size(px(13. * zoom))
            .text_color(colors.text)
            .bg(colors.elevated_surface_background)
            .when(!emphasized, |card| card.opacity(0.42))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .children(
                card.members
                    .iter()
                    .enumerate()
                    .filter(|(_, member)| !member.is_type())
                    .map(|(row, member)| {
                        let selected = selected.is_some_and(|s| s.row == Some(row));
                        let label = member.label();
                        let tooltip = format!("{label} · {}", source_label(&member.location, cx));
                        let mut badges = Vec::new();
                        for link in card
                            .links
                            .iter()
                            .filter(|link| link.row == row && link.relation.matches(self.filter))
                        {
                            if !badges.contains(&link.relation) {
                                badges.push(link.relation);
                            }
                        }
                        h_flex()
                            .id(("member", row))
                            .w_full()
                            .h(px(ROW * zoom))
                            .px(px(9. * zoom))
                            .gap(px(5. * zoom))
                            .cursor_pointer()
                            .when(selected, |row| {
                                row.bg(colors.element_selected)
                                    .text_color(colors.text_accent)
                            })
                            .when(
                                emphasized
                                    && (self.graph.selection.is_some() || self.filter.is_some())
                                    && !active.contains(&(id, row)),
                                |row| row.opacity(0.5),
                            )
                            .hover(|style| style.bg(colors.element_hover))
                            .child(div().flex_1().truncate().child(label))
                            .children(badges.into_iter().map(|relation| {
                                let color = relation.color().color(cx);
                                div()
                                    .text_size(px(11. * zoom))
                                    .text_color(color)
                                    .rounded_sm()
                                    .bg(color.opacity(0.12))
                                    .px(px(4. * zoom))
                                    .child(relation.badge())
                            }))
                            .tooltip(Tooltip::text(tooltip))
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.select(id, Some(row), event.click_count() == 2, cx);
                            }))
                    }),
            )
            .into_any_element()
    }

    fn diagram(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let visible = self.graph.visible();
        let active = self.graph.filtered(&visible, self.filter);
        let zoom = self.zoom;
        let origin = self.viewport.size.center() + self.pan;
        let mut connectors = Vec::new();
        let mut cards = Vec::new();
        for &id in &visible {
            let Some(card) = self.graph.nodes.get(id) else {
                continue;
            };
            let mut connected = false;
            if let Some(parent_id) = card.parent
                && let Some(parent) = self.graph.nodes.get(parent_id)
            {
                for link in &card.links {
                    let selected = active.contains(&(id, link.row))
                        && active.contains(&(parent_id, link.parent_row));
                    let on_path =
                        (self.graph.selection.is_none() && self.filter.is_none()) || selected;
                    let show = on_path && link.relation.matches(self.filter);
                    connected |= on_path;
                    if !on_path && self.follow {
                        continue;
                    }
                    let (left, right, left_row, right_row) = if card.depth < 0 {
                        (card, parent, link.row, link.parent_row)
                    } else {
                        (parent, card, link.parent_row, link.row)
                    };
                    let start = origin
                        + point(px(left.left() + CARD_WIDTH), px(left.row_center(left_row))) * zoom;
                    let end =
                        origin + point(px(right.left()), px(right.row_center(right_row))) * zoom;
                    let color = link.relation.color().color(cx);
                    connectors.push(Connector {
                        start,
                        end,
                        color: color.opacity(if show {
                            0.9
                        } else if on_path {
                            0.5
                        } else {
                            0.1
                        }),
                        selected: show && selected,
                    });
                }
            }
            if id != 0 && !connected && self.follow {
                continue;
            }
            let corner = origin + point(px(card.left()), px(card.top)) * zoom;
            if corner.x > self.viewport.size.width
                || corner.y > self.viewport.size.height
                || corner.x + px(CARD_WIDTH) * zoom < px(0.)
                || corner.y + px(card.height()) * zoom < px(0.)
            {
                continue;
            }
            cards.push(self.render_card(id, card, origin, &active, cx));
        }
        let map = cx.weak_entity();
        div()
            .id("code-map-surface")
            .relative()
            .size_full()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .cursor(if self.drag.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .on_scroll(cx.listener(Self::scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.drag = Some(event.position);
                    this.dragged = false;
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.drag = None;
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some(last) = this.drag {
                    if event.pressed_button == Some(MouseButton::Left) {
                        this.pan += event.position - last;
                        this.dragged |= event.position != last;
                        this.drag = Some(event.position);
                    } else {
                        this.drag = None;
                    }
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.dragged {
                    this.graph.selection = None;
                    cx.notify();
                }
            }))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        map.update(cx, |map, cx| {
                            let changed = map.viewport.size != bounds.size;
                            let initial = map.viewport.size.is_zero();
                            map.viewport = bounds;
                            if changed {
                                if initial && !map.graph.nodes.is_empty() {
                                    map.fit();
                                }
                                cx.notify();
                            }
                        })
                        .log_err();
                    },
                    move |bounds, _, window, _| {
                        for connector in connectors {
                            connector.paint(bounds.origin, zoom, window);
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .children(cards)
    }

    fn status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let mut bar = h_flex()
            .id("code-map-status")
            .overflow_x_scroll()
            .gap_2()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(colors.border);
        if let Some(card) = self.graph.nodes.first() {
            for direction in [Direction::Incoming, Direction::Outgoing] {
                let branch = card.branch(direction);
                let (id, label) = match direction {
                    Direction::Incoming => ("root-callers", "← Callers"),
                    Direction::Outgoing => ("root-dependencies", "Dependencies →"),
                };
                let state = if branch.loading.is_some() {
                    "…".to_string()
                } else if branch.loaded {
                    branch.children.len().to_string()
                } else {
                    "Retry".to_string()
                };
                bar = bar.child(
                    Button::new(id, format!("{label}  {state}"))
                        .size(ButtonSize::Compact)
                        .toggle_state(branch.open)
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle(0, direction, cx))),
                );
                if let Some(message) = &branch.message {
                    bar = bar.child(
                        Label::new(message.clone())
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    );
                }
            }
        }
        if let Some(selected) = self.graph.selection
            && let Some(card) = self.graph.nodes.get(selected.node)
        {
            if let Some(direction) = card.direction() {
                let branch = card.branch(direction);
                if let Some(message) = &branch.message {
                    bar = bar.child(Label::new(message.clone()).color(Color::Warning));
                } else if branch.loading.is_some() {
                    bar = bar.child(Label::new("Loading…").color(Color::Muted));
                } else if branch.loaded && branch.children.is_empty() {
                    bar = bar.child(
                        Label::new(if direction == Direction::Incoming {
                            "No more callers"
                        } else {
                            "No more dependencies"
                        })
                        .color(Color::Muted),
                    );
                }
            }
            let member = selected
                .row
                .and_then(|row| card.members.get(row))
                .or_else(|| card.members.last().filter(|member| member.is_type()))
                .or_else(|| card.members.first());
            if let Some(member) = member {
                let location = member.location.clone();
                let site = card
                    .links
                    .iter()
                    .filter(|link| {
                        selected.row.is_none_or(|row| row == link.row)
                            && link.relation.matches(self.filter)
                    })
                    .flat_map(|link| &link.sites)
                    .next()
                    .cloned();
                bar = bar
                    .child(div().flex_1())
                    .child(
                        Label::new(source_label(&location, cx))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .when_some(site, |bar, site| {
                        bar.child(Button::new("map-site", "Open usage").on_click(cx.listener(
                            move |this, _, window, cx| this.open_source(site.clone(), window, cx),
                        )))
                    })
                    .child(
                        Button::new("map-definition", "Go to symbol").on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.open_source(location.clone(), window, cx)
                            },
                        )),
                    );
            }
        } else {
            bar = bar.child(
                Label::new(if self.follow {
                    "Select a member to see its paths • Drag to pan"
                } else {
                    "Double-click a card to expand or collapse • Drag to pan"
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            );
        }
        bar
    }
}

fn source_label(location: &Location, cx: &App) -> SharedString {
    let buffer = location.buffer.read(cx);
    let line = location.range.start.to_point(buffer).row + 1;
    let path = crate::call_display_path(buffer, cx).unwrap_or_default();
    format!("{}:{line}", path.display()).into()
}

impl Render for CodeMap {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut view = v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("CodeMap")
            .bg(cx.theme().colors().editor_background)
            .child(self.toolbar(cx));
        if self.graph.nodes.is_empty() {
            view = view.child(
                v_flex()
                    .flex_1()
                    .justify_center()
                    .items_center()
                    .p_4()
                    .gap_2()
                    .child(
                        Label::new(
                            self.error
                                .clone()
                                .unwrap_or_else(|| "Resolving symbol…".into()),
                        )
                        .color(Color::Muted),
                    )
                    .when(self.error.is_some(), |view| {
                        view.child(
                            Button::new("retry", "Retry")
                                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                        )
                    }),
            );
        } else {
            view = view
                .child(self.breadcrumbs(cx))
                .child(self.diagram(cx))
                .child(self.status(cx));
        }
        view
    }
}
