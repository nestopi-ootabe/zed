use anyhow::{Result, bail};
use collections::HashMap;
use futures::future::join_all;
use gpui::{AsyncApp, Entity, EntityId, SharedString};
use language::{
    Anchor, Bias, Buffer, BufferSnapshot, Location, SymbolKind, ToOffset, lsp_to_symbol_kind,
};
use project::{CallHierarchyItem, DocumentSymbol, Project, lsp_store::OpenLspBufferHandle};

use super::{Direction, graph::Relation, syntax};

const BATCH_SIZE: usize = 4;

#[derive(Clone)]
pub(super) struct Member {
    pub name: SharedString,
    pub owner: Option<SharedString>,
    pub kind: SymbolKind,
    pub location: Location,
    pub item: Option<CallHierarchyItem>,
    declaration: Declaration,
}

#[derive(Clone)]
enum Declaration {
    Local,
    OutOfLine,
    Resolved(Location),
}

impl Member {
    fn identity(&self) -> &Location {
        match &self.declaration {
            Declaration::Resolved(location) => location,
            _ => &self.location,
        }
    }

    async fn resolve_declaration(&mut self, project: &Entity<Project>, cx: &mut AsyncApp) {
        if !matches!(self.declaration, Declaration::OutOfLine) {
            return;
        }
        // Keep the definition for navigation and use its declaration for grouping.
        // Names alone would merge unrelated classes with the same spelling.
        let result = project
            .update(cx, |project, cx| {
                project.declarations(&self.location.buffer, self.location.range.start, cx)
            })
            .await;
        match result {
            Ok(Some(mut links)) if links.len() == 1 => {
                if let Some(link) = links.pop() {
                    let mut target = link.target;
                    target.range.start = target
                        .buffer
                        .read_with(cx, |buffer, _| buffer.anchor_after(target.range.start));
                    self.declaration = Declaration::Resolved(target);
                }
            }
            Err(error) => log::warn!("Code Map: declaration of {}: {error:#}", self.name),
            _ => {}
        }
    }

    pub fn symbol_key(&self) -> (EntityId, Anchor) {
        let location = self.identity();
        (location.buffer.entity_id(), location.range.start)
    }

    pub fn card_key(&self) -> (EntityId, Option<SharedString>, Option<Anchor>) {
        let (buffer, start) = self.symbol_key();
        (
            buffer,
            self.owner.clone(),
            self.owner.is_none().then_some(start),
        )
    }

    pub fn is_type(&self) -> bool {
        is_type(self.kind)
    }

    pub fn label(&self) -> SharedString {
        if callable(self.kind) && !self.name.contains('(') {
            format!("{}()", self.name).into()
        } else {
            self.name.clone()
        }
    }

    fn from_document(
        buffer: &Entity<Buffer>,
        snapshot: &BufferSnapshot,
        symbol: &DocumentSymbol,
        owner: Option<SharedString>,
    ) -> Self {
        let start = snapshot.clip_point_utf16(symbol.selection_range.start, Bias::Right);
        let end = snapshot.clip_point_utf16(symbol.selection_range.end, Bias::Left);
        let name = if is_type(symbol.kind) {
            symbol.name.as_str()
        } else {
            unqualified(&symbol.name)
        };
        Self {
            name: name.into(),
            kind: symbol.kind,
            declaration: if qualifier(&symbol.name).is_some() && is_member(symbol.kind) {
                Declaration::OutOfLine
            } else {
                Declaration::Local
            },
            owner,
            location: Location {
                buffer: buffer.clone(),
                range: snapshot.anchor_after(start)..snapshot.anchor_before(end),
            },
            item: None,
        }
    }

    fn from_item(item: CallHierarchyItem, symbols: &[DocumentSymbol], cx: &AsyncApp) -> Self {
        let kind = lsp_to_symbol_kind(item.kind);
        let (name, owner, declaration) = item.buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let path = containing(symbols, &snapshot, item.selection_range.start);
            let owner = owner_name(&path)
                .or_else(|| qualifier(&item.name).map(SharedString::from))
                .or_else(|| syntax::owner(&snapshot, item.selection_range.start));
            let declaration = if path
                .last()
                .is_some_and(|symbol| qualifier(&symbol.name).is_some())
            {
                Declaration::OutOfLine
            } else {
                Declaration::Local
            };
            (unqualified(&item.name).into(), owner, declaration)
        });
        Self {
            name,
            owner,
            kind,
            declaration,
            location: super::super::item_location(&item),
            item: Some(item),
        }
    }
}

pub(super) struct Neighbor {
    pub parent_row: usize,
    pub member: Member,
    pub relation: Relation,
    pub sites: Vec<Location>,
}

fn is_type(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Class | SymbolKind::Interface | SymbolKind::Struct | SymbolKind::Object
    )
}

fn callable(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Function | SymbolKind::Method | SymbolKind::Constructor | SymbolKind::Operator
    )
}

fn field(kind: SymbolKind) -> bool {
    matches!(kind, SymbolKind::Field | SymbolKind::Property)
}

fn is_member(kind: SymbolKind) -> bool {
    callable(kind) || field(kind) || kind == SymbolKind::Event
}

fn containing<'a>(
    mut symbols: &'a [DocumentSymbol],
    snapshot: &BufferSnapshot,
    position: Anchor,
) -> Vec<&'a DocumentSymbol> {
    let offset = position.to_offset(snapshot);
    let mut path = Vec::new();
    while let Some(symbol) = symbols.iter().find(|symbol| {
        let start = snapshot.clip_point_utf16(symbol.range.start, Bias::Right);
        let end = snapshot.clip_point_utf16(symbol.range.end, Bias::Left);
        start.to_offset(snapshot) <= offset && offset < end.to_offset(snapshot)
    }) {
        path.push(symbol);
        symbols = &symbol.children;
    }
    path
}

fn qualifier(name: &str) -> Option<&str> {
    name.split('(')
        .next()?
        .rsplit_once("::")
        .map(|(scope, _)| scope)
}

fn unqualified(name: &str) -> &str {
    qualifier(name)
        .and_then(|scope| name.strip_prefix(scope)?.strip_prefix("::"))
        .unwrap_or(name)
}

fn owner_name(path: &[&DocumentSymbol]) -> Option<SharedString> {
    // clangd reports out-of-line definitions as e.g. "Weapon::fire" at file scope.
    let scope = path
        .iter()
        .rev()
        .find(|symbol| is_member(symbol.kind))
        .and_then(|symbol| qualifier(&symbol.name));
    if scope.is_none() && !path.iter().any(|symbol| is_type(symbol.kind)) {
        return None;
    }
    let mut parts = path
        .iter()
        .filter(|symbol| {
            is_type(symbol.kind)
                || matches!(symbol.kind, SymbolKind::Namespace | SymbolKind::Module)
        })
        .map(|symbol| symbol.name.as_str())
        .collect::<Vec<_>>();
    if let Some(scope) = scope
        && parts.last() != Some(&scope)
    {
        parts.push(scope);
    }
    Some(parts.join("::").into())
}

pub(super) async fn root(
    project: &Entity<Project>,
    buffer: Entity<Buffer>,
    position: Anchor,
    cx: &mut AsyncApp,
) -> Result<Vec<Member>> {
    let mut query = Query::new(project);
    query.register(&buffer, cx);
    let (document, hierarchy) = project.update(cx, |project, cx| {
        (
            project.document_symbols(&buffer, cx),
            project.prepare_call_hierarchy(&buffer, position, cx),
        )
    });
    let (document, hierarchy) = futures::join!(document, hierarchy);
    let symbols = match document {
        Ok(symbols) => symbols,
        Err(error) => {
            log::warn!("Code Map: could not load document symbols: {error:#}");
            Vec::new()
        }
    };
    let (mut members, class) = buffer.read_with(cx, |source, _| {
        let snapshot = source.snapshot();
        let path = containing(&symbols, &snapshot, position);
        let Some(symbol) = path
            .iter()
            .rev()
            .find(|s| is_member(s.kind) || is_type(s.kind))
        else {
            return (Vec::new(), false);
        };
        let owner = owner_name(&path);
        if is_type(symbol.kind) {
            let mut members: Vec<_> = symbol
                .children
                .iter()
                .filter(|child| is_member(child.kind))
                .map(|child| Member::from_document(&buffer, &snapshot, child, owner.clone()))
                .collect();
            members.push(Member::from_document(&buffer, &snapshot, symbol, owner));
            (members, true)
        } else {
            (
                vec![Member::from_document(&buffer, &snapshot, symbol, owner)],
                false,
            )
        }
    });
    if !class {
        match hierarchy {
            Ok(Some(items)) if !items.is_empty() => {
                let mut selected = Vec::new();
                for item in items {
                    let document = if item.buffer == buffer {
                        symbols.as_slice()
                    } else {
                        query.symbols(&item.buffer, cx).await
                    };
                    let mut member = Member::from_item(item, document, cx);
                    member.resolve_declaration(project, cx).await;
                    selected.push(member);
                }
                return Ok(selected);
            }
            Err(error) if members.is_empty() => return Err(error),
            Err(error) => log::warn!("Code Map: prepare call hierarchy: {error:#}"),
            _ => {}
        }
    }
    if members.is_empty() {
        bail!(
            "No symbol found. Place the cursor on a method, function or class and check the language server."
        );
    }
    // Keep the server-issued data for each member. A class itself often has no call hierarchy.
    for chunk in members.chunks_mut(BATCH_SIZE) {
        for member in chunk.iter_mut() {
            member.resolve_declaration(project, cx).await;
        }
        let tasks = chunk
            .iter()
            .filter(|member| !member.is_type())
            .map(|member| {
                project.update(cx, |project, cx| {
                    project.prepare_call_hierarchy(&buffer, member.location.range.start, cx)
                })
            });
        let results = join_all(tasks).await;
        for (member, result) in chunk
            .iter_mut()
            .filter(|member| !member.is_type())
            .zip(results)
        {
            match result {
                Ok(items) => member.item = items.into_iter().flatten().next(),
                Err(error) => log::warn!("Code Map: prepare {}: {error:#}", member.name),
            }
        }
    }
    Ok(members)
}

#[derive(Default)]
pub(super) struct Neighbors {
    pub entries: Vec<Neighbor>,
    pub warning: Option<SharedString>,
}

impl Neighbors {
    fn warn(&mut self, message: impl Into<SharedString>) {
        let message = message.into();
        log::warn!("Code Map: {message}");
        self.warning.get_or_insert(message);
    }
}

struct Query<'a> {
    project: &'a Entity<Project>,
    registrations: HashMap<EntityId, OpenLspBufferHandle>,
    documents: HashMap<EntityId, Vec<DocumentSymbol>>,
    result: Neighbors,
}

impl<'a> Query<'a> {
    fn new(project: &'a Entity<Project>) -> Self {
        Self {
            project,
            registrations: HashMap::default(),
            documents: HashMap::default(),
            result: Neighbors::default(),
        }
    }

    fn register(&mut self, buffer: &Entity<Buffer>, cx: &mut AsyncApp) {
        // Locations returned by the server don't necessarily have an editor.
        // Multi-server requests only reach servers that have opened the buffer.
        self.registrations
            .entry(buffer.entity_id())
            .or_insert_with(|| {
                self.project.update(cx, |project, cx| {
                    project.register_buffer_with_language_servers(buffer, cx)
                })
            });
    }

    async fn symbols(&mut self, buffer: &Entity<Buffer>, cx: &mut AsyncApp) -> &[DocumentSymbol] {
        self.register(buffer, cx);
        let id = buffer.entity_id();
        if let collections::hash_map::Entry::Vacant(entry) = self.documents.entry(id) {
            let symbols = self
                .project
                .update(cx, |project, cx| project.document_symbols(buffer, cx))
                .await;
            entry.insert(match symbols {
                Ok(symbols) => symbols,
                Err(error) => {
                    self.result
                        .warn(format!("Could not resolve containing classes: {error:#}"));
                    Vec::new()
                }
            });
        }
        self.documents
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    async fn member_at(&mut self, site: &Location, cx: &mut AsyncApp) -> Option<Member> {
        let symbols = self.symbols(&site.buffer, cx).await;
        let mut member = site.buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let path = containing(symbols, &snapshot, site.range.start);
            let symbol = path.iter().rev().find(|s| is_member(s.kind))?;
            Some(Member::from_document(
                &site.buffer,
                &snapshot,
                symbol,
                owner_name(&path),
            ))
        })?;
        member.resolve_declaration(self.project, cx).await;
        Some(member)
    }

    async fn add_calls(
        &mut self,
        calls: Vec<Call>,
        target: &Member,
        direction: Direction,
        row: usize,
        cx: &mut AsyncApp,
    ) {
        for (other, sites) in calls {
            let symbols = self.symbols(&other.buffer, cx).await;
            let mut member = Member::from_item(other, symbols, cx);
            member.resolve_declaration(self.project, cx).await;
            let target_kind = match direction {
                Direction::Incoming => target.kind,
                Direction::Outgoing => member.kind,
            };
            let relation = if callable(target_kind) {
                Relation::Call
            } else if target_kind == SymbolKind::Event {
                Relation::Event
            } else {
                syntax::accesses(&sites, cx)
            };
            self.result.entries.push(Neighbor {
                parent_row: row,
                member,
                relation,
                sites,
            });
        }
    }

    async fn references(&mut self, member: &Member, row: usize, cx: &mut AsyncApp) -> Result<()> {
        let location = &member.location;
        let references = self
            .project
            .update(cx, |project, cx| {
                project.references(&location.buffer, location.range.start, cx)
            })
            .await?;
        for site in references.into_iter().flatten() {
            if site.buffer == location.buffer && site.range.start == location.range.start {
                continue;
            }
            let Some(caller) = self.member_at(&site, cx).await else {
                continue;
            };
            if caller.location.range.start == site.range.start {
                continue;
            }
            let relation = if member.is_type() {
                Relation::Reference
            } else if member.kind == SymbolKind::Event {
                Relation::Event
            } else {
                match syntax::accesses(std::slice::from_ref(&site), cx) {
                    Relation::Call => Relation::Call,
                    _ if callable(member.kind) => Relation::Reference,
                    access => access,
                }
            };
            self.result.entries.push(Neighbor {
                parent_row: row,
                member: caller,
                relation,
                sites: vec![site],
            });
        }
        Ok(())
    }

    async fn field_types(&mut self, member: &Member, row: usize, cx: &mut AsyncApp) -> Result<()> {
        let fields = if member.is_type() {
            let source = &member.location;
            let symbols = self.symbols(&source.buffer, cx).await;
            source.buffer.read_with(cx, |buffer, _| {
                let snapshot = buffer.snapshot();
                containing(symbols, &snapshot, source.range.start)
                    .last()
                    .into_iter()
                    .flat_map(|symbol| &symbol.children)
                    .filter(|child| field(child.kind))
                    .map(|child| {
                        Member::from_document(&source.buffer, &snapshot, child, None).location
                    })
                    .collect()
            })
        } else {
            vec![member.location.clone()]
        };
        for chunk in fields.chunks(BATCH_SIZE) {
            let requests = chunk.iter().map(|site| {
                self.project.update(cx, |project, cx| {
                    project.type_definitions(&site.buffer, site.range.start, cx)
                })
            });
            for (site, result) in chunk.iter().zip(join_all(requests).await) {
                for definition in result?.into_iter().flatten() {
                    let target = definition.target;
                    let symbols = self.symbols(&target.buffer, cx).await;
                    let dependency = target.buffer.read_with(cx, |buffer, _| {
                        let snapshot = buffer.snapshot();
                        let path = containing(symbols, &snapshot, target.range.start);
                        let symbol = path.last().filter(|symbol| is_type(symbol.kind))?;
                        Some(Member::from_document(
                            &target.buffer,
                            &snapshot,
                            symbol,
                            owner_name(&path),
                        ))
                    });
                    if let Some(dependency) = dependency {
                        self.result.entries.push(Neighbor {
                            parent_row: row,
                            member: dependency,
                            relation: Relation::Reference,
                            sites: vec![site.clone()],
                        });
                    }
                }
            }
        }
        Ok(())
    }

    async fn dependencies(
        &mut self,
        member: &Member,
        row: usize,
        include_calls: bool,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let mut source = member.location.clone();
        let mut uses = syntax::uses(&source, include_calls, cx);
        // A C++ declaration and its body can live in different files.
        if uses.is_none() && callable(member.kind) {
            let definitions = self
                .project
                .update(cx, |project, cx| {
                    project.definitions(&source.buffer, source.range.start, cx)
                })
                .await?;
            if let Some(definition) = definitions.into_iter().flatten().next() {
                source = definition.target;
                self.register(&source.buffer, cx);
                uses = syntax::uses(&source, include_calls, cx);
            }
        }
        let Some(uses) = uses else { return Ok(()) };
        for chunk in uses.chunks(BATCH_SIZE) {
            let tasks = chunk.iter().map(|(site, _)| {
                self.project.update(cx, |project, cx| {
                    project.definitions(&source.buffer, site.range.start, cx)
                })
            });
            let definitions = join_all(tasks).await;
            for ((site, relation), result) in chunk.iter().zip(definitions) {
                for definition in result?.into_iter().flatten() {
                    if let Some(dependency) = self.member_at(&definition.target, cx).await {
                        if *relation == Relation::Call && !callable(dependency.kind) {
                            continue;
                        }
                        if *relation != Relation::Call
                            && !matches!(
                                dependency.kind,
                                SymbolKind::Property | SymbolKind::Field | SymbolKind::Event
                            )
                        {
                            continue;
                        }
                        self.result.entries.push(Neighbor {
                            parent_row: row,
                            relation: if dependency.kind == SymbolKind::Event {
                                Relation::Event
                            } else {
                                *relation
                            },
                            member: dependency,
                            sites: vec![site.clone()],
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

type Call = (CallHierarchyItem, Vec<Location>);

async fn calls(
    project: &Entity<Project>,
    member: &Member,
    direction: Direction,
    prepared: bool,
    cx: &mut AsyncApp,
) -> Result<Vec<Call>> {
    if member.is_type() || (direction == Direction::Outgoing && !callable(member.kind)) {
        return Ok(Vec::new());
    }
    let item = if let Some(item) = &member.item {
        item.clone()
    } else if !prepared
        && let Some(item) = project
            .update(cx, |project, cx| {
                project.prepare_call_hierarchy(
                    &member.location.buffer,
                    member.location.range.start,
                    cx,
                )
            })
            .await?
            .into_iter()
            .flatten()
            .next()
    {
        item
    } else {
        return Ok(Vec::new());
    };
    Ok(match direction {
        Direction::Incoming => project
            .update(cx, |project, cx| project.incoming_calls(item, cx))
            .await?
            .into_iter()
            .flatten()
            .map(|call| (call.from, call.from_ranges))
            .collect(),
        Direction::Outgoing => project
            .update(cx, |project, cx| project.outgoing_calls(item, cx))
            .await?
            .into_iter()
            .flatten()
            .map(|call| (call.to, call.from_ranges))
            .collect(),
    })
}

pub(super) async fn neighbors(
    project: &Entity<Project>,
    members: Vec<(usize, Member)>,
    direction: Direction,
    is_root: bool,
    cx: &mut AsyncApp,
) -> Neighbors {
    let mut query = Query::new(project);
    for chunk in members.chunks(BATCH_SIZE) {
        for (_, member) in chunk {
            query.register(&member.location.buffer, cx);
        }
        let requests = chunk.iter().map(|(_, member)| {
            let mut cx = cx.clone();
            async move { calls(project, member, direction, is_root, &mut cx).await }
        });
        for ((row, member), result) in chunk.iter().zip(join_all(requests).await) {
            let complete = match result {
                Ok(calls) if !calls.is_empty() => {
                    // clangd can return the callee without a call site when the body
                    // is in another file. Resolve those locations from the definition.
                    let complete = direction == Direction::Incoming
                        || calls.iter().all(|(_, sites)| !sites.is_empty());
                    query.add_calls(calls, member, direction, *row, cx).await;
                    complete
                }
                Ok(_) => false,
                Err(error) => {
                    query
                        .result
                        .warn(format!("Could not load calls: {error:#}"));
                    false
                }
            };
            let result = match direction {
                Direction::Incoming if !complete => query.references(member, *row, cx).await,
                Direction::Outgoing if callable(member.kind) => {
                    query.dependencies(member, *row, !complete, cx).await
                }
                // On the root, fields already have their own rows.
                Direction::Outgoing if field(member.kind) || (member.is_type() && !is_root) => {
                    query.field_types(member, *row, cx).await
                }
                _ => Ok(()),
            };
            if let Err(error) = result {
                query
                    .result
                    .warn(format!("Could not resolve references: {error:#}"));
            }
        }
    }
    query.result
}
