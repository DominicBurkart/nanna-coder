use super::parse::{HunkId, MarkedFile, Side};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::Range;
use tree_sitter::{Node, Parser, Tree};

const TEXT_WINDOW: usize = 5;
const MAX_SCOPE_DEPTH: usize = 64;
const MAX_ERRORS: usize = 200;
const DETAIL_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Rust,
    Python,
    TypeScript,
    Tsx,
    JavaScript,
    Go,
    Toml,
    Json,
    Yaml,
    Markdown,
    Text,
}

impl Language {
    pub fn from_path(path: &str) -> Self {
        let extension = std::path::Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        match extension {
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "go" => Self::Go,
            "toml" => Self::Toml,
            "json" => Self::Json,
            "yaml" | "yml" => Self::Yaml,
            "md" | "markdown" => Self::Markdown,
            _ => Self::Text,
        }
    }

    fn grammar(self) -> Option<tree_sitter::Language> {
        let grammar = match self {
            Self::Rust => tree_sitter_rust::LANGUAGE,
            Self::Python => tree_sitter_python::LANGUAGE,
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
            Self::Tsx | Self::JavaScript => tree_sitter_typescript::LANGUAGE_TSX,
            Self::Go => tree_sitter_go::LANGUAGE,
            Self::Toml => tree_sitter_toml_ng::LANGUAGE,
            Self::Json => tree_sitter_json::LANGUAGE,
            Self::Yaml => tree_sitter_yaml::LANGUAGE,
            Self::Markdown => tree_sitter_md::LANGUAGE,
            Self::Text => return None,
        };
        Some(grammar.into())
    }

    pub(crate) fn parse(self, source: &str) -> Option<Tree> {
        let mut parser = Parser::new();
        parser.set_language(&self.grammar()?).ok()?;
        parser.parse(source, None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxError {
    pub line: usize,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definition {
    pub kind: String,
    pub path: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    pub kind: String,
    pub name: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
}

pub(crate) struct Fault {
    pub error: SyntaxError,
    pub fingerprint: String,
}

fn first_line(text: &str) -> String {
    text.trim()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(DETAIL_CHARS)
        .collect()
}

fn text_of<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or_default()
}

fn fault(fingerprint: String, line: usize, detail: String) -> Fault {
    Fault {
        fingerprint,
        error: SyntaxError { line, detail },
    }
}

pub(crate) fn faults(language: Language, source: &str) -> Option<Vec<Fault>> {
    let tree = language.parse(source)?;
    let mut found = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let faulty = node.is_error() || node.is_missing();
        if faulty && found.len() < MAX_ERRORS {
            let detail = if node.is_missing() {
                format!("missing {}", node.kind())
            } else {
                format!("unexpected `{}`", first_line(text_of(node, source)))
            };
            let parent = node.parent().map_or("", |parent| parent.kind());
            let fingerprint = format!("{parent}\u{0}{detail}");
            found.push(fault(fingerprint, node.start_position().row + 1, detail));
        }
        if !faulty && node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                let unlocated = found.is_empty() && tree.root_node().has_error();
                found
                    .extend(unlocated.then(|| fault("root".to_string(), 1, "syntax error".into())));
                return Some(found);
            }
        }
    }
}

pub fn syntax_errors(language: Language, source: &str) -> Option<Vec<SyntaxError>> {
    Some(
        faults(language, source)?
            .into_iter()
            .map(|fault| fault.error)
            .collect(),
    )
}

pub(crate) struct Item {
    pub kind: &'static str,
    pub name: String,
    pub path: String,
    pub rows: Range<usize>,
    pub node: usize,
    pub unique: bool,
}

pub(crate) fn rows(node: Node<'_>) -> Range<usize> {
    let start = node.start_position().row;
    let end = node.end_position();
    let last = if end.column == 0 && end.row > start {
        end.row - 1
    } else {
        end.row
    };
    start..last + 1
}

fn named_children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn field_text<'a>(node: Node<'_>, field: &str, source: &'a str) -> Option<&'a str> {
    node.child_by_field_name(field)
        .map(|child| text_of(child, source))
}

fn unquote(text: &str) -> String {
    text.trim().trim_matches(['"', '\'']).to_string()
}

#[derive(Default)]
struct Step<'t> {
    items: Vec<(&'static str, String, bool)>,
    segment: Option<String>,
    children: Vec<(Node<'t>, Option<String>)>,
}

impl<'t> Step<'t> {
    fn through(node: Node<'t>) -> Self {
        Self {
            children: named_children(node)
                .into_iter()
                .map(|child| (child, None))
                .collect(),
            ..Self::default()
        }
    }

    fn item(kind: &'static str, name: String) -> Self {
        Self {
            items: vec![(kind, name, true)],
            ..Self::default()
        }
    }

    fn scope(mut self, node: Node<'t>, segment: String) -> Self {
        self.segment = Some(segment);
        self.children = Self::through(node).children;
        self
    }
}

fn named<'t>(kind: &'static str, node: Node<'t>, source: &str) -> Step<'t> {
    match field_text(node, "name", source) {
        Some(name) if name != "_" => Step::item(kind, name.to_string()),
        _ => Step::default(),
    }
}

fn body_scope<'t>(mut step: Step<'t>, node: Node<'t>) -> Step<'t> {
    if let (Some((_, name, _)), Some(body)) = (step.items.first(), node.child_by_field_name("body"))
    {
        step.segment = Some(name.clone());
        step.children = vec![(body, None)];
    }
    step
}

fn bindings(node: Node<'_>, source: &str, prefix: &str, found: &mut Vec<String>) {
    let mut pending = vec![(node, prefix.to_string())];
    while let Some((node, prefix)) = pending.pop() {
        match node.kind() {
            "identifier" => found.push(text_of(node, source).to_string()),
            "self" => found.push(prefix),
            "scoped_identifier" => {
                found.extend(field_text(node, "name", source).map(str::to_string));
            }
            "use_as_clause" => {
                found.extend(field_text(node, "alias", source).map(str::to_string));
            }
            "scoped_use_list" => {
                let last = field_text(node, "path", source)
                    .and_then(|path| path.rsplit("::").next())
                    .unwrap_or_default()
                    .to_string();
                if let Some(list) = node.child_by_field_name("list") {
                    pending.push((list, last));
                }
            }
            "use_list" => pending.extend(
                named_children(node)
                    .into_iter()
                    .map(|child| (child, prefix.clone())),
            ),
            _ => {}
        }
    }
    found.retain(|name| name != "_" && !name.is_empty());
}

const RUST_ITEMS: [&str; 10] = [
    "function_item",
    "function_signature_item",
    "struct_item",
    "enum_item",
    "union_item",
    "const_item",
    "static_item",
    "type_item",
    "associated_type",
    "macro_definition",
];
const SCRIPT_WRAPPERS: [&str; 7] = [
    "program",
    "export_statement",
    "lexical_declaration",
    "variable_declaration",
    "class_body",
    "statement_block",
    "ambient_declaration",
];
const SCRIPT_ITEMS: [&str; 5] = [
    "function_declaration",
    "generator_function_declaration",
    "interface_declaration",
    "type_alias_declaration",
    "enum_declaration",
];
const SCRIPT_SCOPES: [&str; 4] = [
    "class_declaration",
    "abstract_class_declaration",
    "internal_module",
    "module",
];
const GO_WRAPPERS: [&str; 5] = [
    "source_file",
    "type_declaration",
    "const_declaration",
    "var_declaration",
    "var_spec_list",
];
const YAML_WRAPPERS: [&str; 6] = [
    "document",
    "block_node",
    "flow_node",
    "block_mapping",
    "flow_mapping",
    "block_sequence_item",
];

fn rust_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    match node.kind() {
        "source_file" | "declaration_list" => Step::through(node),
        kind if RUST_ITEMS.contains(&kind) => named(kind, node, source),
        kind @ ("mod_item" | "trait_item") => body_scope(named(kind, node, source), node),
        "impl_item" => {
            let target = field_text(node, "type", source).unwrap_or_default();
            let name = match field_text(node, "trait", source) {
                Some(of) => format!("impl {of} for {target}"),
                None => format!("impl {target}"),
            };
            let mut step = Step::default();
            step.items.push(("impl_item", name.clone(), false));
            step.scope(node, name)
        }
        "use_declaration" => {
            let mut found = Vec::new();
            if let Some(argument) = node.child_by_field_name("argument") {
                bindings(argument, source, "", &mut found);
            }
            Step {
                items: found
                    .into_iter()
                    .map(|name| ("use_declaration", name, true))
                    .collect(),
                ..Step::default()
            }
        }
        _ => Step::default(),
    }
}

fn python_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    match node.kind() {
        "module" | "block" | "decorated_definition" => Step::through(node),
        "function_definition" => named("function_definition", node, source),
        "class_definition" => body_scope(named("class_definition", node, source), node),
        _ => Step::default(),
    }
}

fn script_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    match node.kind() {
        kind if SCRIPT_WRAPPERS.contains(&kind) => Step::through(node),
        "expression_statement" => Step {
            children: named_children(node)
                .into_iter()
                .filter(|child| child.kind() == "internal_module")
                .map(|child| (child, None))
                .collect(),
            ..Step::default()
        },
        kind if SCRIPT_ITEMS.contains(&kind) => named(kind, node, source),
        kind if SCRIPT_SCOPES.contains(&kind) => body_scope(named(kind, node, source), node),
        "method_definition" => {
            let mut cursor = node.walk();
            let mut children = node.children(&mut cursor).map(|child| child.kind());
            let accessor = children.find(|kind| matches!(*kind, "get" | "set" | "static"));
            let kind = match accessor {
                Some("get") => "getter",
                Some("set") => "setter",
                Some("static") => "static_method",
                _ => "method_definition",
            };
            named(kind, node, source)
        }
        "variable_declarator" => match node.child_by_field_name("name") {
            Some(name) if name.kind() == "identifier" => {
                Step::item("variable_declarator", text_of(name, source).to_string())
            }
            _ => Step::default(),
        },
        _ => Step::default(),
    }
}

fn go_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    match node.kind() {
        kind if GO_WRAPPERS.contains(&kind) => Step::through(node),
        "function_declaration" => match field_text(node, "name", source) {
            Some("init" | "_") | None => Step::default(),
            Some(name) => Step::item("function_declaration", name.to_string()),
        },
        "method_declaration" => {
            let receiver = node
                .child_by_field_name("receiver")
                .and_then(|list| named_children(list).into_iter().next())
                .and_then(|parameter| field_text(parameter, "type", source))
                .unwrap_or_default()
                .trim_start_matches('*');
            let method = |name| Step::item("method_declaration", format!("{receiver}.{name}"));
            field_text(node, "name", source).map_or_else(Step::default, method)
        }
        kind @ ("type_spec" | "type_alias") => named(kind, node, source),
        kind @ ("const_spec" | "var_spec") => {
            let mut cursor = node.walk();
            Step {
                items: node
                    .children_by_field_name("name", &mut cursor)
                    .map(|name| text_of(name, source).to_string())
                    .filter(|name| name != "_" && name != ",")
                    .map(|name| (kind, name, true))
                    .collect(),
                ..Step::default()
            }
        }
        _ => Step::default(),
    }
}

fn toml_key(node: Node<'_>, source: &str) -> String {
    named_children(node)
        .first()
        .map(|key| {
            text_of(*key, source)
                .split('.')
                .map(unquote)
                .collect::<Vec<_>>()
                .join(".")
        })
        .unwrap_or_default()
}

fn toml_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    let key = || toml_key(node, source);
    match node.kind() {
        "document" => {
            let mut arrays: HashMap<String, usize> = HashMap::new();
            let mut count = 0;
            let mut step = Step::through(node);
            for (child, segment) in &mut step.children {
                if child.kind() == "table_array_element" {
                    *segment = Some(format!("[{count}]"));
                    arrays.insert(toml_key(*child, source), count);
                    count += 1;
                } else if child.kind() == "table" {
                    let name = toml_key(*child, source);
                    let owner = name
                        .match_indices('.')
                        .filter_map(|(at, _)| arrays.get(&name[..at]))
                        .max();
                    if let Some(index) = owner {
                        *segment = Some(format!("[{index}]"));
                    }
                }
            }
            step
        }
        "table" => {
            let name = key();
            Step::item("table", name.clone()).scope(node, name)
        }
        "table_array_element" => {
            let name = key();
            let mut step = Step::default();
            step.items
                .push(("table_array_element", name.clone(), false));
            step.scope(node, name)
        }
        "pair" => Step::item("pair", key()),
        _ => Step::default(),
    }
}

fn indexed<'t>(node: Node<'t>, wanted: impl Fn(Node<'t>) -> bool) -> Step<'t> {
    Step {
        children: named_children(node)
            .into_iter()
            .filter(|child| wanted(*child))
            .enumerate()
            .map(|(index, child)| (child, Some(format!("[{index}]"))))
            .collect(),
        ..Step::default()
    }
}

fn keyed<'t>(kind: &'static str, node: Node<'t>, source: &str) -> Step<'t> {
    let name = unquote(field_text(node, "key", source).unwrap_or_default());
    let mut step = Step::item(kind, name.clone());
    if let Some(value) = node.child_by_field_name("value") {
        step.segment = Some(name);
        step.children = vec![(value, None)];
    }
    step
}

fn json_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    match node.kind() {
        "document" | "object" => Step::through(node),
        "array" => indexed(node, |child| child.kind() != "comment"),
        "pair" => keyed("pair", node, source),
        _ => Step::default(),
    }
}

fn yaml_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    match node.kind() {
        "stream" => {
            let mut step = indexed(node, |child| child.kind() == "document");
            for (index, (_, segment)) in step.children.iter_mut().enumerate() {
                *segment = (index > 0).then(|| format!("document {index}"));
            }
            step
        }
        kind if YAML_WRAPPERS.contains(&kind) => Step::through(node),
        "block_sequence" => indexed(node, |child| child.kind() == "block_sequence_item"),
        "flow_sequence" => indexed(node, |child| child.kind() != "comment"),
        kind @ ("block_mapping_pair" | "flow_pair") => keyed(kind, node, source),
        _ => Step::default(),
    }
}

fn markdown_step<'t>(node: Node<'t>, source: &str) -> Step<'t> {
    match node.kind() {
        "document" => Step::through(node),
        "section" => {
            let heading = named_children(node)
                .into_iter()
                .next()
                .filter(|child| matches!(child.kind(), "atx_heading" | "setext_heading"));
            match heading.and_then(|heading| heading.child_by_field_name("heading_content")) {
                Some(content) => {
                    let name = text_of(content, source).trim().to_string();
                    Step::item("section", name.clone()).scope(node, name)
                }
                None => Step::through(node),
            }
        }
        _ => Step::default(),
    }
}

#[derive(Clone, Copy)]
struct Place<'t> {
    outer: Node<'t>,
    start_row: usize,
}

fn wraps(parent: Node<'_>) -> bool {
    match parent.kind() {
        "export_statement" | "decorated_definition" => true,
        "lexical_declaration"
        | "variable_declaration"
        | "type_declaration"
        | "const_declaration"
        | "var_declaration" => parent.named_child_count() == 1,
        _ => false,
    }
}

fn places<'t>(parent: Node<'t>, inherited: Place<'t>) -> HashMap<usize, Place<'t>> {
    let wrapped = wraps(parent);
    let mut attached: Option<Range<usize>> = None;
    let mut found = HashMap::new();
    for child in named_children(parent) {
        let span = rows(child);
        let leading = attached
            .take()
            .filter(|earlier| earlier.end >= span.start)
            .map_or(span.start, |earlier| earlier.start);
        if matches!(
            child.kind(),
            "attribute_item" | "line_comment" | "block_comment" | "comment"
        ) {
            attached = Some(leading..span.end);
        }
        let place = if wrapped {
            inherited
        } else {
            Place {
                outer: child,
                start_row: leading,
            }
        };
        found.insert(child.id(), place);
    }
    found
}

pub(crate) fn outline(language: Language, tree: &Tree, source: &str) -> Vec<Item> {
    let step = match language {
        Language::Rust => rust_step,
        Language::Python => python_step,
        Language::TypeScript | Language::Tsx | Language::JavaScript => script_step,
        Language::Go => go_step,
        Language::Toml => toml_step,
        Language::Json => json_step,
        Language::Yaml => yaml_step,
        Language::Markdown | Language::Text => markdown_step,
    };
    let mut items = Vec::new();
    let root = Place {
        outer: tree.root_node(),
        start_row: 0,
    };
    let mut pending = vec![(tree.root_node(), Vec::<String>::new(), root)];
    while let Some((node, scope, place)) = pending.pop() {
        let found = step(node, source);
        for (kind, name, unique) in found.items {
            let path = scope
                .iter()
                .map(String::as_str)
                .chain([name.as_str()])
                .collect::<Vec<_>>()
                .join("::");
            items.push(Item {
                kind,
                name,
                path,
                rows: place.start_row..rows(place.outer).end,
                node: place.outer.id(),
                unique,
            });
        }
        if scope.len() >= MAX_SCOPE_DEPTH {
            continue;
        }
        if found.children.is_empty() {
            continue;
        }
        let near = places(node, place);
        for (child, segment) in found.children.into_iter().rev() {
            let mut inner = scope.clone();
            inner.extend(found.segment.clone());
            inner.extend(segment);
            let next = near.get(&child.id()).copied().unwrap_or(Place {
                outer: child,
                start_row: child.start_position().row,
            });
            pending.push((child, inner, next));
        }
    }
    items
}

pub fn definitions(language: Language, source: &str) -> Vec<Definition> {
    let Some(tree) = language.parse(source) else {
        return Vec::new();
    };
    outline(language, &tree, source)
        .into_iter()
        .filter(|item| item.unique)
        .map(|item| Definition {
            kind: item.kind.to_string(),
            line: item.rows.start + 1,
            path: item.path,
        })
        .collect()
}

pub fn enclosing_unit(language: Language, source: &str, lines: Range<usize>) -> Unit {
    let total = source.split_inclusive('\n').count();
    let start = lines.start.min(total.saturating_sub(1));
    let end = lines.end.clamp(start + 1, total.max(start + 1));
    let found = language.parse(source).and_then(|tree| {
        outline(language, &tree, source)
            .into_iter()
            .filter(|item| item.rows.start <= start && item.rows.end >= end)
            .min_by_key(|item| item.rows.len())
    });
    match found {
        Some(item) => Unit {
            kind: item.kind.to_string(),
            name: Some(item.name),
            start_line: item.rows.start + 1,
            end_line: item.rows.end,
        },
        None => Unit {
            kind: "lines".to_string(),
            name: None,
            start_line: start.saturating_sub(TEXT_WINDOW) + 1,
            end_line: (end + TEXT_WINDOW).min(total),
        },
    }
}

pub fn widen(file: &MarkedFile, id: &HunkId, side: Side) -> Option<Unit> {
    let source = file.compose(side)?;
    let lines = file.side_lines(id, side)?;
    Some(enclosing_unit(
        Language::from_path(&file.path),
        &source,
        lines,
    ))
}
