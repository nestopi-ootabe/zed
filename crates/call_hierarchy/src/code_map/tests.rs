use gpui::{MouseDownEvent, MouseUpEvent, TestAppContext, VisualTestContext};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use super::*;
use crate::{
    OpenCodeMap,
    tests::{init_test, make_lsp_call_hierarchy_item, setup_modal_test},
};

fn open_map(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<CodeMap> {
    cx.dispatch_action(OpenCodeMap);
    cx.run_until_parked();
    workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<CodeMap>(cx))
        .expect("Open Code Map should open a workspace tab")
}

fn card_id(graph: &Graph, title: &str) -> NodeId {
    graph
        .visible()
        .into_iter()
        .find(|&id| graph.nodes[id].title() == title)
        .unwrap_or_else(|| {
            panic!(
                "Expected {title} in map: {:?}",
                graph.nodes.iter().map(Card::title).collect::<Vec<_>>()
            )
        })
}

fn double_click(map: &Entity<CodeMap>, title: &str, cx: &mut VisualTestContext) {
    let position = map.read_with(cx, |map, _| {
        let card = &map.graph.nodes[card_id(&map.graph, title)];
        let center = map.viewport.center()
            + map.pan
            + point(
                px(card.left() + CARD_WIDTH / 2.),
                px(card.top + HEADER / 2.),
            ) * map.zoom;
        assert!(
            map.viewport.contains(&center),
            "{title} at {center:?} should be visible in {:?}",
            map.viewport
        );
        center
    });
    for click_count in [1, 2] {
        cx.simulate_event(MouseDownEvent {
            position,
            button: MouseButton::Left,
            click_count,
            ..Default::default()
        });
        cx.simulate_event(MouseUpEvent {
            position,
            button: MouseButton::Left,
            click_count,
            ..Default::default()
        });
        cx.run_until_parked();
    }
}

#[gpui::test]
async fn expands_callers_to_the_left_and_dependencies_to_the_right(cx: &mut TestAppContext) {
    init_test(cx);
    let (workspace, server, uri, cx) = setup_modal_test(
        "fn fire() { launch(); }\nfn input() { fire(); }\nfn main() { input(); }\nfn launch() { hit(); }\nfn hit() {}\n",
        cx,
    ).await;
    server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
        let uri = uri.clone();
        move |_, _| {
            let root = make_lsp_call_hierarchy_item("fire", uri.clone(), 0);
            async move { Ok(Some(vec![root])) }
        }
    });
    let requests = Arc::new(AtomicUsize::new(0));
    server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
        let uri = uri.clone();
        let requests = requests.clone();
        move |params, _| {
            requests.fetch_add(1, Ordering::SeqCst);
            let (name, line) = match params.item.name.as_str() {
                "fire" => ("input", 1),
                "input" => ("main", 2),
                "main" => ("fire", 0),
                other => panic!("wrong direction: {other}"),
            };
            let from = make_lsp_call_hierarchy_item(name, uri.clone(), line);
            async move {
                Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                    from,
                    from_ranges: vec![],
                }]))
            }
        }
    });
    server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>(
        move |params, _| {
            let (name, line) = match params.item.name.as_str() {
                "fire" => ("launch", 3),
                "launch" => ("hit", 4),
                other => panic!("wrong direction: {other}"),
            };
            let to = make_lsp_call_hierarchy_item(name, uri.clone(), line);
            async move {
                Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                    to,
                    from_ranges: vec![],
                }]))
            }
        },
    );
    let map = open_map(&workspace, cx);
    map.read_with(cx, |map, _| {
        assert_eq!(map.graph.visible().len(), 3);
        assert_eq!(map.graph.nodes[card_id(&map.graph, "input")].depth, -1);
        assert_eq!(map.graph.nodes[card_id(&map.graph, "launch")].depth, 1);
    });
    double_click(&map, "input", cx);
    map.read_with(cx, |map, _| {
        let id = card_id(&map.graph, "main");
        assert_eq!(map.graph.nodes[id].depth, -2);
        assert_eq!(
            map.graph.path(id),
            vec![id, card_id(&map.graph, "input"), 0]
        );
    });
    double_click(&map, "main", cx);
    map.read_with(cx, |map, _| {
        let repeated = map
            .graph
            .nodes
            .iter()
            .position(|card| card.depth == -3)
            .expect("recursive edge");
        assert_eq!(
            map.graph
                .repeated_at(repeated, &map.graph.nodes[repeated].members[0]),
            Some(0)
        );
    });
    map.update(cx, |map, cx| map.focus_card(0, cx));
    cx.run_until_parked();
    double_click(&map, "launch", cx);
    map.read_with(cx, |map, _| {
        assert_eq!(map.graph.nodes[card_id(&map.graph, "hit")].depth, 2);
        assert_eq!(map.graph.visible().len(), 6);
    });
    map.update(cx, |map, cx| map.focus_card(0, cx));
    cx.run_until_parked();
    double_click(&map, "input", cx);
    map.read_with(cx, |map, _| {
        assert_eq!(map.graph.visible().len(), 4);
        assert_eq!(map.graph.nodes[card_id(&map.graph, "hit")].depth, 2);
    });
    double_click(&map, "input", cx);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        3,
        "reopening should reuse the loaded branch"
    );
    map.read_with(cx, |map, _| assert_eq!(map.graph.visible().len(), 6));
}

#[gpui::test]
async fn unsupported_symbol_can_be_retried(cx: &mut TestAppContext) {
    init_test(cx);
    let (workspace, server, uri, cx) = setup_modal_test("fn fire() {}\n", cx).await;
    let requests = Arc::new(AtomicUsize::new(0));
    server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>(move |_, _| {
        let result = (requests.fetch_add(1, Ordering::SeqCst) > 0)
            .then(|| vec![make_lsp_call_hierarchy_item("fire", uri.clone(), 0)]);
        async move { Ok(result) }
    });
    server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(|_, _| async {
        Ok(Some(vec![]))
    });
    server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>(|_, _| async {
        Ok(Some(vec![]))
    });
    let map = open_map(&workspace, cx);
    map.update(cx, |map, cx| {
        assert!(map.error.is_some());
        map.refresh(cx);
    });
    cx.run_until_parked();
    map.read_with(cx, |map, _| {
        assert!(map.error.is_none());
        assert_eq!(map.graph.visible(), vec![0]);
        assert!(map.graph.nodes[0].callers.loaded);
        assert!(map.graph.nodes[0].dependencies.loaded);
    });
}

fn symbol(
    sample: &str,
    name: &str,
    kind: lsp::SymbolKind,
    line: u32,
    start: u32,
    last: u32,
    children: Vec<lsp::DocumentSymbol>,
) -> lsp::DocumentSymbol {
    use lsp::{Position, Range};
    #[allow(deprecated)]
    lsp::DocumentSymbol {
        name: name.to_string(),
        kind,
        tags: None,
        detail: None,
        deprecated: None,
        selection_range: Range::new(
            Position::new(line, start),
            Position::new(line, start + name.len() as u32),
        ),
        range: Range::new(
            Position::new(line, 0),
            Position::new(
                last,
                sample
                    .lines()
                    .nth(last as usize)
                    .expect("symbol ends in sample")
                    .len() as u32,
            ),
        ),
        children: Some(children),
    }
}

#[gpui::test]
async fn maps_class_members_and_highlights_only_the_selected_path(cx: &mut TestAppContext) {
    use crate::tests::{call_hierarchy_adapter, open_modal_test_editor};
    use futures::StreamExt;
    use lsp::{Position, Range, SymbolKind, request};
    use util::path;

    const SAMPLE: &str = "impl Weapon {\nfn fire() { mag.rounds -= 1; }\nfn reload() { mag.rounds = mag.capacity; }\n}\nimpl Player {\nfn shoot() { weapon.fire(); }\nfn fill() { weapon.reload(); }\n}\nstruct Magazine {\nrounds: i32,\ncapacity: i32,\n}\nfn input() { player.shoot(); }\n";
    init_test(cx);
    let mut adapter = call_hierarchy_adapter(None);
    adapter.capabilities.document_symbol_provider = Some(lsp::OneOf::Left(true));
    adapter.capabilities.definition_provider = Some(lsp::OneOf::Left(true));
    let (workspace, mut servers, cx) = open_modal_test_editor(SAMPLE, vec![adapter], cx).await;
    let server = servers
        .first_mut()
        .expect("language server")
        .next()
        .await
        .expect("running server");
    let uri = lsp::Uri::from_file_path(path!("/test/src/main.rs")).expect("test URI");
    server.set_request_handler::<request::DocumentSymbolRequest, _, _>(|_, _| async {
        Ok(Some(lsp::DocumentSymbolResponse::Nested(vec![
            symbol(
                SAMPLE,
                "Weapon",
                SymbolKind::CLASS,
                0,
                5,
                3,
                vec![
                    symbol(SAMPLE, "fire", SymbolKind::METHOD, 1, 3, 1, vec![]),
                    symbol(SAMPLE, "reload", SymbolKind::METHOD, 2, 3, 2, vec![]),
                ],
            ),
            symbol(
                SAMPLE,
                "Player",
                SymbolKind::CLASS,
                4,
                5,
                7,
                vec![
                    symbol(SAMPLE, "shoot", SymbolKind::METHOD, 5, 3, 5, vec![]),
                    symbol(SAMPLE, "fill", SymbolKind::METHOD, 6, 3, 6, vec![]),
                ],
            ),
            symbol(
                SAMPLE,
                "Magazine",
                SymbolKind::STRUCT,
                8,
                7,
                11,
                vec![
                    symbol(SAMPLE, "rounds", SymbolKind::FIELD, 9, 0, 9, vec![]),
                    symbol(SAMPLE, "capacity", SymbolKind::FIELD, 10, 0, 10, vec![]),
                ],
            ),
            symbol(SAMPLE, "input", SymbolKind::FUNCTION, 12, 3, 12, vec![]),
        ])))
    });
    server.set_request_handler::<request::CallHierarchyPrepare, _, _>({
        let uri = uri.clone();
        move |params, _| {
            let line = params.text_document_position_params.position.line;
            let name = match line {
                1 => Some("fire"),
                2 => Some("reload"),
                _ => None,
            };
            let item = name.map(|name| make_lsp_call_hierarchy_item(name, uri.clone(), line));
            async move { Ok(item.map(|item| vec![item])) }
        }
    });
    server.set_request_handler::<request::CallHierarchyIncomingCalls, _, _>(move |params, _| {
        let caller = match params.item.name.as_str() {
            "fire" => Some(("shoot", 5)),
            "reload" => Some(("fill", 6)),
            "shoot" => Some(("input", 12)),
            _ => None,
        };
        let calls = caller
            .into_iter()
            .map(|(name, line)| lsp::CallHierarchyIncomingCall {
                from: make_lsp_call_hierarchy_item(name, uri.clone(), line),
                from_ranges: vec![],
            })
            .collect();
        async move { Ok(Some(calls)) }
    });
    server.set_request_handler::<request::CallHierarchyOutgoingCalls, _, _>(|_, _| async {
        Ok(Some(Vec::new()))
    });
    server.set_request_handler::<request::GotoDefinition, _, _>(move |params, _| async move {
        let params = params.text_document_position_params;
        let pos = params.position;
        let token = SAMPLE
            .lines()
            .nth(pos.line as usize)
            .and_then(|line| line.get(pos.character as usize..))
            .expect("valid definition position");
        let (line, len) = if token.starts_with("rounds") {
            (9, 6)
        } else if token.starts_with("capacity") {
            (10, 8)
        } else {
            return Ok(None);
        };
        Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
            uri: params.text_document.uri,
            range: Range::new(Position::new(line, 0), Position::new(line, len)),
        })))
    });
    cx.run_until_parked();
    let map = open_map(&workspace, cx);
    map.read_with(cx, |map, _| {
        let graph = &map.graph;
        assert_eq!(graph.nodes[0].title(), "Weapon");
        assert_eq!(graph.nodes[0].members.len(), 3);
        assert!(graph.nodes[0].members[2].is_type());
        let player = &graph.nodes[card_id(graph, "Player")];
        assert_eq!(player.members.len(), 2);
        let magazine = &graph.nodes[card_id(graph, "Magazine")];
        assert_eq!(magazine.members.len(), 2);
        let relations = magazine
            .links
            .iter()
            .map(|l| (l.parent_row, l.row, l.relation))
            .collect::<Vec<_>>();
        assert_eq!(
            relations,
            vec![
                (0, 0, Relation::ReadWrite),
                (1, 0, Relation::Write),
                (1, 1, Relation::Read)
            ]
        );
        assert_eq!(graph.visible().len(), 3);
    });
    double_click(&map, "Player", cx);
    map.update(cx, |map, cx| {
        let input = card_id(&map.graph, "input");
        let player = card_id(&map.graph, "Player");
        let magazine = card_id(&map.graph, "Magazine");
        map.graph.selection = None;
        let reads = map
            .graph
            .filtered(&map.graph.visible(), Some(Relation::Read));
        assert!(reads.contains(&(magazine, 0)));
        assert!(reads.contains(&(magazine, 1)));
        assert!(reads.contains(&(0, 0)));
        assert!(reads.contains(&(0, 1)));
        assert!(!reads.contains(&(player, 0)));
        map.select(input, Some(0), false, cx);
        let active = map.graph.highlighted(&map.graph.visible());
        assert!(active.contains(&(player, 0)));
        assert!(!active.contains(&(player, 1)));
        assert!(active.contains(&(0, 0)));
        assert!(!active.contains(&(0, 1)));
        assert!(active.contains(&(magazine, 0)));
        assert!(!active.contains(&(magazine, 1)));
        let writes = map
            .graph
            .filtered(&map.graph.visible(), Some(Relation::Write));
        for row in [(input, 0), (player, 0), (0, 0), (magazine, 0)] {
            assert!(writes.contains(&row));
        }
        assert!(!writes.contains(&(magazine, 1)));
    });
}

#[gpui::test]
async fn traces_references_without_call_hierarchy(cx: &mut TestAppContext) {
    use crate::tests::{call_hierarchy_adapter, open_modal_test_editor};
    use futures::StreamExt;
    use lsp::{Position, Range, SymbolKind, request};

    const SAMPLE: &str = "fn fire() {}\nfn input() { fire(); }\nfn bind() { let f = fire; }\nfn tick() { input(); }\n";
    init_test(cx);
    let mut adapter = call_hierarchy_adapter(None);
    adapter.capabilities.call_hierarchy_provider = None;
    adapter.capabilities.document_symbol_provider = Some(lsp::OneOf::Left(true));
    adapter.capabilities.references_provider = Some(lsp::OneOf::Left(true));
    let (workspace, mut servers, cx) = open_modal_test_editor(SAMPLE, vec![adapter], cx).await;
    let server = servers
        .first_mut()
        .expect("language server")
        .next()
        .await
        .expect("running server");
    server.set_request_handler::<request::DocumentSymbolRequest, _, _>(|_, _| async {
        let functions = ["fire", "input", "bind", "tick"]
            .into_iter()
            .enumerate()
            .map(|(line, name)| {
                symbol(
                    SAMPLE,
                    name,
                    SymbolKind::FUNCTION,
                    line as u32,
                    3,
                    line as u32,
                    vec![],
                )
            })
            .collect();
        Ok(Some(lsp::DocumentSymbolResponse::Nested(functions)))
    });
    server.set_request_handler::<request::References, _, _>(|params, _| async move {
        let info = params.text_document_position;
        let reference = |line, column, length| lsp::Location {
            uri: info.text_document.uri.clone(),
            range: Range::new(
                Position::new(line, column),
                Position::new(line, column + length),
            ),
        };
        Ok(Some(match info.position.line {
            0 => vec![reference(1, 13, 4), reference(2, 20, 4)],
            1 => vec![reference(3, 12, 5)],
            _ => vec![],
        }))
    });
    cx.run_until_parked();
    let map = open_map(&workspace, cx);
    map.read_with(cx, |map, _| {
        let graph = &map.graph;
        let input = &graph.nodes[card_id(graph, "input")];
        let bind = &graph.nodes[card_id(graph, "bind")];
        assert_eq!(input.links[0].relation, Relation::Call);
        assert_eq!(bind.links[0].relation, Relation::Reference);
        assert_eq!(input.links[0].sites.len(), 1);
    });
    double_click(&map, "input", cx);
    map.read_with(cx, |map, _| {
        let graph = &map.graph;
        let tick = card_id(graph, "tick");
        assert_eq!(graph.nodes[tick].depth, -2);
        assert_eq!(graph.nodes[tick].links[0].relation, Relation::Call);
    });
}

#[gpui::test]
async fn collapsing_during_a_request_does_not_reopen_the_branch(cx: &mut TestAppContext) {
    use futures::{FutureExt, channel::oneshot};
    use lsp::request;

    init_test(cx);
    let (workspace, server, uri, cx) = setup_modal_test(
        "fn fire() {}\nfn input() { fire(); }\nfn tick() { input(); }\n",
        cx,
    )
    .await;
    server.set_request_handler::<request::CallHierarchyPrepare, _, _>({
        let uri = uri.clone();
        move |_, _| {
            let root = make_lsp_call_hierarchy_item("fire", uri.clone(), 0);
            async move { Ok(Some(vec![root])) }
        }
    });
    let (release, wait) = oneshot::channel::<()>();
    let wait = wait.shared();
    server.set_request_handler::<request::CallHierarchyIncomingCalls, _, _>(move |params, _| {
        let (name, line, wait) = match params.item.name.as_str() {
            "fire" => ("input", 1, None),
            "input" => ("tick", 2, Some(wait.clone())),
            other => panic!("Unexpected request for {other}"),
        };
        let from = make_lsp_call_hierarchy_item(name, uri.clone(), line);
        async move {
            if let Some(wait) = wait {
                wait.await?;
            }
            Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                from,
                from_ranges: Vec::new(),
            }]))
        }
    });
    server.set_request_handler::<request::CallHierarchyOutgoingCalls, _, _>(|_, _| async {
        Ok(Some(Vec::new()))
    });
    let map = open_map(&workspace, cx);
    double_click(&map, "input", cx);
    map.read_with(cx, |map, _| {
        let input = &map.graph.nodes[card_id(&map.graph, "input")];
        assert!(input.callers.loading.is_some());
    });
    double_click(&map, "input", cx);
    release.send(()).expect("release pending request");
    cx.run_until_parked();
    map.read_with(cx, |map, _| {
        let input = &map.graph.nodes[card_id(&map.graph, "input")];
        assert!(!input.callers.open);
        assert!(input.callers.loading.is_none());
        assert_eq!(map.graph.visible().len(), 2);
    });
    double_click(&map, "input", cx);
    map.read_with(cx, |map, _| {
        assert_eq!(map.graph.nodes[card_id(&map.graph, "tick")].depth, -2);
    });
}

#[gpui::test]
async fn follows_type_uses_through_fields_to_readers(cx: &mut TestAppContext) {
    use crate::tests::{call_hierarchy_adapter, open_modal_test_editor};
    use futures::StreamExt;
    use lsp::{Position, Range, SymbolKind, request};

    const SAMPLE: &str = "struct Weapon {}\nstruct Player {\nweapon: Weapon,\n}\nfn inspect(p: &Player) { check(p.weapon); }\n";
    init_test(cx);
    let mut adapter = call_hierarchy_adapter(None);
    adapter.capabilities.call_hierarchy_provider = None;
    adapter.capabilities.document_symbol_provider = Some(lsp::OneOf::Left(true));
    adapter.capabilities.references_provider = Some(lsp::OneOf::Left(true));
    let (workspace, mut servers, cx) = open_modal_test_editor(SAMPLE, vec![adapter], cx).await;
    let server = servers
        .first_mut()
        .expect("language server")
        .next()
        .await
        .expect("running server");
    server.set_request_handler::<request::DocumentSymbolRequest, _, _>(|_, _| async {
        Ok(Some(lsp::DocumentSymbolResponse::Nested(vec![
            symbol(SAMPLE, "Weapon", SymbolKind::STRUCT, 0, 7, 0, vec![]),
            symbol(
                SAMPLE,
                "Player",
                SymbolKind::STRUCT,
                1,
                7,
                3,
                vec![symbol(SAMPLE, "weapon", SymbolKind::FIELD, 2, 0, 2, vec![])],
            ),
            symbol(SAMPLE, "inspect", SymbolKind::FUNCTION, 4, 3, 4, vec![]),
        ])))
    });
    server.set_request_handler::<request::References, _, _>(|params, _| async move {
        let info = params.text_document_position;
        let (line, start) = match info.position.line {
            0 => (2, 8),
            2 => (4, 33),
            _ => return Ok(None),
        };
        Ok(Some(vec![lsp::Location {
            uri: info.text_document.uri,
            range: Range::new(Position::new(line, start), Position::new(line, start + 6)),
        }]))
    });
    cx.run_until_parked();
    let map = open_map(&workspace, cx);
    map.read_with(cx, |map, _| {
        let graph = &map.graph;
        assert_eq!(graph.nodes[0].height(), HEADER);
        assert_eq!(graph.nodes[0].row_center(0), 0.);
        let player = &graph.nodes[card_id(graph, "Player")];
        assert_eq!(player.links[0].relation, Relation::Reference);
        assert_eq!(player.members[0].name, "weapon");
    });
    double_click(&map, "Player", cx);
    map.read_with(cx, |map, _| {
        let graph = &map.graph;
        let inspect = card_id(graph, "inspect");
        let player = card_id(graph, "Player");
        assert_eq!(graph.nodes[inspect].links[0].relation, Relation::Read);
        assert_eq!(graph.path(inspect), vec![inspect, player, 0]);
        let reads = graph.filtered(&graph.visible(), Some(Relation::Read));
        for id in [inspect, player, 0] {
            assert!(reads.contains(&(id, 0)));
        }
    });
}

#[gpui::test]
async fn groups_out_of_line_callers_with_their_declarations(cx: &mut TestAppContext) {
    use crate::tests::{call_hierarchy_adapter, open_modal_test_editor};
    use futures::StreamExt;
    use lsp::{Position, Range, SymbolKind, request};
    use util::path;

    const HEADER: &str =
        "struct Weapon {\nfn fire();\n}\nstruct Player {\nweapon: Weapon,\nfn shoot();\n}\n";
    const BODY: &str = "fn shoot() { weapon.fire(); }\nfn play() { player.shoot(); }\n";
    init_test(cx);
    let mut adapter = call_hierarchy_adapter(None);
    adapter.capabilities.document_symbol_provider = Some(lsp::OneOf::Left(true));
    adapter.capabilities.references_provider = Some(lsp::OneOf::Left(true));
    adapter.capabilities.declaration_provider = Some(lsp::DeclarationCapability::Simple(true));
    let (workspace, mut servers, cx) = open_modal_test_editor(HEADER, vec![adapter], cx).await;
    let fs = workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).fs().clone()
    });
    fs.create_file_with(
        path!("/test/src/body.rs").as_ref(),
        std::pin::pin!(BODY.as_bytes()),
    )
    .await
    .expect("create the implementation file");
    let server = servers
        .first_mut()
        .expect("language server")
        .next()
        .await
        .expect("running server");
    let header = lsp::Uri::from_file_path(path!("/test/src/main.rs")).expect("header URI");
    let body = lsp::Uri::from_file_path(path!("/test/src/body.rs")).expect("implementation URI");
    server.set_request_handler::<request::DocumentSymbolRequest, _, _>({
        let header = header.clone();
        move |params, _| {
            let symbols = if params.text_document.uri == header {
                vec![
                    symbol(
                        HEADER,
                        "Weapon",
                        SymbolKind::STRUCT,
                        0,
                        7,
                        2,
                        vec![symbol(HEADER, "fire", SymbolKind::METHOD, 1, 3, 1, vec![])],
                    ),
                    symbol(
                        HEADER,
                        "Player",
                        SymbolKind::STRUCT,
                        3,
                        7,
                        6,
                        vec![
                            symbol(HEADER, "weapon", SymbolKind::FIELD, 4, 0, 4, vec![]),
                            symbol(HEADER, "shoot", SymbolKind::METHOD, 5, 3, 5, vec![]),
                        ],
                    ),
                ]
            } else {
                let mut method = symbol(BODY, "shoot", SymbolKind::METHOD, 0, 3, 0, vec![]);
                method.name = "Player::shoot".into();
                vec![
                    method,
                    symbol(BODY, "play", SymbolKind::FUNCTION, 1, 3, 1, vec![]),
                ]
            };
            async move { Ok(Some(lsp::DocumentSymbolResponse::Nested(symbols))) }
        }
    });
    server.set_request_handler::<request::CallHierarchyPrepare, _, _>(|params, _| async move {
        let pos = params.text_document_position_params;
        Ok((pos.position.line == 1).then(|| {
            vec![make_lsp_call_hierarchy_item(
                "fire",
                pos.text_document.uri,
                1,
            )]
        }))
    });
    server.set_request_handler::<request::CallHierarchyIncomingCalls, _, _>(move |params, _| {
        let (name, line) = match params.item.name.as_str() {
            "fire" => ("shoot", 0),
            "shoot" => ("play", 1),
            other => panic!("unexpected request for {other}"),
        };
        let from = make_lsp_call_hierarchy_item(name, body.clone(), line);
        async move {
            Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                from,
                from_ranges: vec![Range::new(Position::new(line, 20), Position::new(line, 24))],
            }]))
        }
    });
    server.set_request_handler::<request::CallHierarchyOutgoingCalls, _, _>(|_, _| async {
        Ok(None)
    });
    server.set_request_handler::<request::GotoDeclaration, _, _>(move |_, _| {
        let result = lsp::Location {
            uri: header.clone(),
            range: Range::new(Position::new(5, 3), Position::new(5, 8)),
        };
        async move { Ok(Some(lsp::GotoDefinitionResponse::Scalar(result))) }
    });
    server.set_request_handler::<request::References, _, _>(|params, _| async move {
        let pos = params.text_document_position;
        Ok((pos.position.line == 0).then(|| {
            vec![lsp::Location {
                uri: pos.text_document.uri,
                range: Range::new(Position::new(4, 8), Position::new(4, 14)),
            }]
        }))
    });
    cx.run_until_parked();
    let map = open_map(&workspace, cx);
    map.read_with(cx, |map, cx| {
        let graph = &map.graph;
        assert_eq!(graph.nodes[0].callers.children.len(), 1);
        let player = &graph.nodes[card_id(graph, "Player")];
        assert_eq!(player.members.len(), 2);
        assert_eq!(player.members[1].name, "shoot");
        assert_eq!(player.links[1].relation, Relation::Call);
        assert_eq!(player.links[0].relation, Relation::Reference);
        assert!(source_label(&player.members[1].location, cx).ends_with("body.rs:1"));
        assert!(source_label(&player.members[0].location, cx).ends_with("main.rs:5"));
    });
    double_click(&map, "Player", cx);
    map.read_with(cx, |map, _| {
        assert_eq!(map.graph.nodes[card_id(&map.graph, "play")].depth, -2);
    });
}

#[gpui::test]
async fn expands_field_types_and_stops_at_the_original_class(cx: &mut TestAppContext) {
    use crate::tests::{call_hierarchy_adapter, open_modal_test_editor};
    use futures::StreamExt;
    use lsp::{Position, Range, SymbolKind, request};

    const SAMPLE: &str = "struct Weapon {\nmag: Magazine,\n}\nstruct Magazine {\nammo: Ammo,\n}\nstruct Ammo {\nowner: Weapon,\n}\n";
    init_test(cx);
    let mut adapter = call_hierarchy_adapter(None);
    adapter.capabilities.call_hierarchy_provider = None;
    adapter.capabilities.document_symbol_provider = Some(lsp::OneOf::Left(true));
    adapter.capabilities.type_definition_provider =
        Some(lsp::TypeDefinitionProviderCapability::Simple(true));
    let (workspace, mut servers, cx) = open_modal_test_editor(SAMPLE, vec![adapter], cx).await;
    let server = servers
        .first_mut()
        .expect("language server")
        .next()
        .await
        .expect("running server");
    server.set_request_handler::<request::DocumentSymbolRequest, _, _>(|_, _| async {
        let symbols = [
            ("Weapon", "mag", 0),
            ("Magazine", "ammo", 3),
            ("Ammo", "owner", 6),
        ]
        .into_iter()
        .map(|(class, field, line)| {
            symbol(
                SAMPLE,
                class,
                SymbolKind::STRUCT,
                line,
                7,
                line + 2,
                vec![symbol(
                    SAMPLE,
                    field,
                    SymbolKind::FIELD,
                    line + 1,
                    0,
                    line + 1,
                    vec![],
                )],
            )
        })
        .collect();
        Ok(Some(lsp::DocumentSymbolResponse::Nested(symbols)))
    });
    server.set_request_handler::<request::GotoTypeDefinition, _, _>(|params, _| async move {
        let pos = params.text_document_position_params;
        let (line, end) = match pos.position.line {
            1 => (3, 15),
            4 => (6, 11),
            7 => (0, 13),
            other => panic!("unexpected type query on line {other}"),
        };
        Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
            uri: pos.text_document.uri,
            range: Range::new(Position::new(line, 7), Position::new(line, end)),
        })))
    });
    cx.run_until_parked();
    let map = open_map(&workspace, cx);
    double_click(&map, "Magazine", cx);
    double_click(&map, "Ammo", cx);
    map.update(cx, |map, cx| {
        let graph = &map.graph;
        assert_eq!(graph.visible().len(), 4);
        let last = graph.nodes[card_id(graph, "Ammo")].dependencies.children[0];
        let repeated = &graph.nodes[last];
        assert_eq!(repeated.title(), "Weapon");
        assert_eq!(repeated.depth, 3);
        assert_eq!(repeated.links[0].relation, Relation::Reference);
        assert_eq!(graph.repeated_at(last, &repeated.members[0]), Some(0));
        map.select(last, None, true, cx);
        assert_eq!(map.graph.selection, None);
        assert_eq!(map.pan, Point::default());
        assert_eq!(map.graph.visible().len(), 4);
    });
}
