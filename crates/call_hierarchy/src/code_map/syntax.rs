use super::graph::Relation;
use gpui::{AsyncApp, SharedString};
use language::{Anchor, BufferSnapshot, Location, Node, ToOffset};

pub(super) fn owner(snapshot: &BufferSnapshot, position: Anchor) -> Option<SharedString> {
    let mut node = snapshot.syntax_ancestor(position..position)?;
    loop {
        let field = match node.kind() {
            "impl_item" => Some("type"),
            "class_specifier"
            | "struct_specifier"
            | "class_definition"
            | "class_declaration"
            | "interface_declaration"
            | "struct_item"
            | "trait_item" => Some("name"),
            _ => None,
        };
        if let Some(name) = field.and_then(|name| node.child_by_field_name(name)) {
            return Some(
                snapshot
                    .text_for_range(name.byte_range())
                    .collect::<String>()
                    .into(),
            );
        }
        node = node.parent()?;
    }
}

fn call_target(node: Node) -> Option<Node> {
    let field = match node.kind() {
        "call" | "call_expression" | "invocation_expression" => "function",
        "method_invocation" => "name",
        _ => return None,
    };
    node.child_by_field_name(field)
}

fn field(node: Node) -> Option<Node> {
    let name = match node.kind() {
        "field_expression" | "field_access" => "field",
        "member_expression" => "property",
        "member_access_expression" => "name",
        "attribute" => "attribute",
        _ => return None,
    };
    node.child_by_field_name(name)
}

fn access(node: Node, snapshot: &BufferSnapshot) -> Relation {
    let Some(parent) = node.parent() else {
        return Relation::Reference;
    };
    if call_target(parent) == Some(node) {
        return Relation::Call;
    }
    match parent.kind() {
        "update_expression" => Relation::ReadWrite,
        "postfix_unary_expression" | "prefix_unary_expression" => {
            if parent
                .children(&mut parent.walk())
                .any(|child| matches!(child.kind(), "++" | "--"))
            {
                Relation::ReadWrite
            } else {
                Relation::Read
            }
        }
        "assignment_expression"
        | "assignment"
        | "augmented_assignment"
        | "compound_assignment_expr"
            if parent.child_by_field_name("left") == Some(node) =>
        {
            let compound = parent
                .child_by_field_name("operator")
                .is_some_and(|operator| {
                    snapshot
                        .text_for_range(operator.byte_range())
                        .collect::<String>()
                        != "="
                });
            if compound
                || matches!(
                    parent.kind(),
                    "augmented_assignment" | "compound_assignment_expr"
                )
            {
                Relation::ReadWrite
            } else {
                Relation::Write
            }
        }
        _ => Relation::Read,
    }
}

pub(super) fn accesses(sites: &[Location], cx: &AsyncApp) -> Relation {
    let mut relation = Relation::Reference;
    for site in sites {
        let next = site.buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let start = site.range.start.to_offset(&snapshot);
            let Some(mut node) = snapshot.syntax_ancestor(start..start) else {
                return Relation::Reference;
            };
            while let Some(parent) = node.parent()
                && (field(parent) == Some(node)
                    || (matches!(parent.kind(), "scoped_identifier" | "qualified_identifier")
                        && parent.child_by_field_name("name") == Some(node)))
            {
                node = parent;
            }
            access(node, &snapshot)
        });
        relation = match (relation, next) {
            (Relation::Read, Relation::Write)
            | (Relation::Write, Relation::Read)
            | (Relation::ReadWrite, _) => Relation::ReadWrite,
            (_, Relation::Reference) => relation,
            _ => next,
        };
    }
    relation
}

fn body(snapshot: &BufferSnapshot, position: Anchor) -> Option<Node<'_>> {
    let mut node = snapshot.syntax_ancestor(position..position)?;
    loop {
        if matches!(
            node.kind(),
            "function_item"
                | "function_definition"
                | "function_declaration"
                | "method_declaration"
                | "method_definition"
                | "constructor_declaration"
                | "arrow_function"
        ) {
            return node.child_by_field_name("body");
        }
        node = node.parent()?;
    }
}

pub(super) fn uses(
    source: &Location,
    include_calls: bool,
    cx: &AsyncApp,
) -> Option<Vec<(Location, Relation)>> {
    source.buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let body = body(&snapshot, source.range.start)?;
        let mut uses = Vec::new();
        let mut cursor = body.walk();
        loop {
            let node = cursor.node();
            let site = if let Some(target) = call_target(node) {
                include_calls.then(|| {
                    let name = field(target)
                        .or_else(|| target.child_by_field_name("name"))
                        .unwrap_or(target);
                    (name, Relation::Call)
                })
            } else if let Some(name) = field(node) {
                let relation = access(node, &snapshot);
                (relation != Relation::Call).then_some((name, relation))
            } else {
                None
            };
            if let Some((name, relation)) = site {
                uses.push((
                    Location {
                        buffer: source.buffer.clone(),
                        range: snapshot.anchor_after(name.start_byte())
                            ..snapshot.anchor_before(name.end_byte()),
                    },
                    relation,
                ));
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return Some(uses);
                }
            }
        }
    })
}
