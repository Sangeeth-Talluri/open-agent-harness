//! Per-language extraction over tree-sitter concrete syntax trees.
//!
//! One recursive walker per language family. Each walker collects,
//! for a single file: symbol definitions (functions, methods,
//! types, constants, modules), reference/call sites (with the
//! enclosing definition as container), import statements (raw, as
//! written — resolution to files happens in `super` where the
//! whole file set is known), and the HTTP surface (route
//! definitions and outbound client calls whose target is a string
//! literal).
//!
//! Extraction is deliberately name-based: no type inference, no
//! macro expansion. What the tree shows is what gets recorded —
//! see docs/CODE-INDEX.md for the honest per-language depth table.

use tree_sitter::{Language, Node, Parser};

use super::{HttpKind, HttpSite, Lang, RefSite, SymbolDef, SymbolKind};

/// What one file yields before cross-file resolution.
#[derive(Debug, Default, Clone)]
pub struct FileFacts {
    pub defs: Vec<SymbolDef>,
    pub refs: Vec<RefSite>,
    /// Import statements as written (`crate::a::b`, `./util`,
    /// `com.foo.Bar`, …), one per import declaration line-group.
    pub imports: Vec<RawImport>,
    pub http: Vec<HttpSite>,
    /// Declared package (Java `package a.b;`, Go `package foo`).
    pub package: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RawImport {
    pub raw: String,
    pub line: u32,
}

/// Parse `source` as `lang` and extract its facts. A file that
/// fails to parse (or parses with errors) still yields whatever
/// the walkers find — tree-sitter is error-tolerant by design, and
/// a partial index beats none.
pub fn extract(lang: Lang, source: &[u8]) -> FileFacts {
    let language: Language = match lang {
        Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
        Lang::Python => tree_sitter_python::LANGUAGE.into(),
        Lang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Lang::Go => tree_sitter_go::LANGUAGE.into(),
        Lang::Java => tree_sitter_java::LANGUAGE.into(),
    };
    let mut parser = Parser::new();
    if parser.set_language(&language).is_err() {
        return FileFacts::default();
    }
    let tree = match parser.parse(source, None) {
        Some(t) => t,
        None => return FileFacts::default(),
    };
    let mut cx = Cx {
        src: source,
        facts: FileFacts::default(),
        containers: Vec::new(),
    };
    match lang {
        Lang::Rust => walk_rust(tree.root_node(), &mut cx),
        Lang::Python => walk_python(tree.root_node(), &mut cx),
        Lang::JavaScript | Lang::TypeScript | Lang::Tsx => walk_js(tree.root_node(), &mut cx),
        Lang::Go => walk_go(tree.root_node(), &mut cx),
        Lang::Java => walk_java(tree.root_node(), &mut cx),
    }
    cx.facts
}

/// Walker state: the facts so far plus the stack of enclosing
/// definition names (innermost last) used as `container`.
struct Cx<'a> {
    src: &'a [u8],
    facts: FileFacts,
    containers: Vec<String>,
}

impl<'a> Cx<'a> {
    fn text(&self, node: Node) -> String {
        node.utf8_text(self.src).unwrap_or("").to_string()
    }
    fn line(&self, node: Node) -> u32 {
        node.start_position().row as u32 + 1
    }
    fn container(&self) -> Option<String> {
        self.containers.last().cloned()
    }
    fn def(&mut self, node: Node, name: String, kind: SymbolKind) {
        if name.is_empty() {
            return;
        }
        self.facts.defs.push(SymbolDef {
            name,
            kind,
            line: self.line(node),
            signature: signature_of(node, self.src),
            container: self.container(),
        });
    }
    fn reference(&mut self, node: Node, name: String) {
        if name.is_empty() {
            return;
        }
        self.facts.refs.push(RefSite {
            name,
            line: self.line(node),
            container: self.container(),
        });
    }
    fn import(&mut self, node: Node, raw: String) {
        let raw = raw.trim().to_string();
        if !raw.is_empty() {
            self.facts.imports.push(RawImport {
                raw,
                line: self.line(node),
            });
        }
    }
    fn http(&mut self, node: Node, kind: HttpKind, method: Option<String>, target: String) {
        self.facts.http.push(HttpSite {
            kind,
            method,
            target,
            line: self.line(node),
            container: self.container(),
        });
    }
}

/// The definition's first source line, whitespace-collapsed and
/// capped — the map's one-line view of a symbol.
fn signature_of(node: Node, src: &[u8]) -> String {
    let text = node.utf8_text(src).unwrap_or("");
    let first = text.lines().next().unwrap_or("").trim();
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 120 {
        let kept: String = collapsed.chars().take(117).collect();
        format!("{kept}...")
    } else {
        collapsed
    }
}

/// Value of a string-literal node across languages: strip the
/// surrounding quotes/backticks and any Python-style prefix
/// (`r"..."`, `f'...'`). Concatenated/templated strings yield
/// their literal head only — good enough for route paths and
/// URLs, and `<dynamic>` covers the rest.
fn string_value(raw: &str) -> Option<String> {
    let t = raw.trim();
    // Template literal (JS): take the literal text before `${`.
    if let Some(rest) = t.strip_prefix('`') {
        let head = rest.split("${").next().unwrap_or("");
        let head = head.strip_suffix('`').unwrap_or(head);
        return Some(head.to_string());
    }
    let bytes = t.as_bytes();
    let mut i = 0;
    while i < bytes.len()
        && matches!(
            bytes[i],
            b'r' | b'b' | b'f' | b'u' | b'R' | b'B' | b'F' | b'U'
        )
    {
        i += 1;
    }
    let t = &t[i..];
    // Rust raw strings: r#"..."#
    if let Some(rest) = t.strip_prefix('#') {
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        let head = rest.strip_suffix("\"#").unwrap_or(rest);
        return Some(head.to_string());
    }
    for q in ['"', '\''] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return Some(t[1..t.len() - 1].to_string());
        }
    }
    None
}

/// First string-literal argument of a call-like node, looking at
/// direct children (and, for JS member calls, the arguments node).
fn first_string_arg(cx: &Cx, call: Node) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    // Only the first argument counts: if it is not a string
    // literal, the target is dynamic, not the second argument.
    let first = args.named_children(&mut cursor).next()?;
    if matches!(
        first.kind(),
        "string"
            | "string_literal"
            | "interpreted_string_literal"
            | "raw_string_literal"
            | "template_string"
    ) {
        string_value(&cx.text(first))
    } else {
        None
    }
}

const HTTP_VERBS: [&str; 7] = ["get", "post", "put", "delete", "patch", "head", "options"];

fn verb_of(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if HTTP_VERBS.contains(&lower.as_str()) {
        Some(lower.to_uppercase())
    } else {
        None
    }
}

// ============================ Rust ============================

fn walk_rust(node: Node, cx: &mut Cx) {
    match node.kind() {
        "function_item" | "struct_item" | "enum_item" | "trait_item" | "union_item"
        | "type_item" | "const_item" | "static_item" | "mod_item" | "macro_definition" => {
            let kind = match node.kind() {
                "function_item" | "macro_definition" => {
                    if cx.containers.is_empty() {
                        SymbolKind::Function
                    } else {
                        SymbolKind::Method
                    }
                }
                "struct_item" | "enum_item" | "trait_item" | "union_item" | "type_item" => {
                    SymbolKind::Type
                }
                "const_item" | "static_item" => SymbolKind::Constant,
                _ => SymbolKind::Module,
            };
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), kind);
            cx.containers.push(name);
            walk_rust_children(node, cx);
            cx.containers.pop();
            return;
        }
        "impl_item" => {
            let ty = node
                .child_by_field_name("type")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.containers.push(ty);
            walk_rust_children(node, cx);
            cx.containers.pop();
            return;
        }
        "use_declaration" => {
            let raw = cx.text(node);
            let raw = raw.trim();
            // Handles `use`, `pub use`, `pub(crate) use`, …
            let raw = match raw.find("use ") {
                Some(i) => raw[i + 4..].trim_end_matches(';').trim().to_string(),
                None => raw.trim_end_matches(';').trim().to_string(),
            };
            cx.import(node, raw);
            return; // identifiers inside a use tree are not call refs
        }
        "call_expression" => {
            rust_call(node, cx);
        }
        "macro_invocation" => {
            let name = node
                .child_by_field_name("macro")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            let last = name.rsplit("::").next().unwrap_or("").to_string();
            cx.reference(node, last);
        }
        "attribute_item" => {
            rust_attribute_route(node, cx);
        }
        _ => {}
    }
    walk_rust_children(node, cx);
}

fn walk_rust_children(node: Node, cx: &mut Cx) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_rust(child, cx);
    }
}

/// A Rust call: record the callee name as a reference, and check
/// the HTTP shapes — axum `.route("/p", get(h))`, `reqwest::get`,
/// `ureq::post`, and verb-named method calls whose first argument
/// is an `http...` string literal.
fn rust_call(node: Node, cx: &mut Cx) {
    let Some(func) = node.child_by_field_name("function") else {
        return;
    };
    match func.kind() {
        "identifier" => {
            let name = cx.text(func);
            cx.reference(node, name);
        }
        "scoped_identifier" => {
            let path = func
                .child_by_field_name("path")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            let name = func
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.reference(node, name.clone());
            if (path == "reqwest" || path == "ureq") && verb_of(&name).is_some() {
                let target = first_string_arg(cx, node).unwrap_or_else(|| "<dynamic>".into());
                cx.http(node, HttpKind::ClientCall, verb_of(&name), target);
            }
        }
        "field_expression" => {
            let field = func
                .child_by_field_name("field")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.reference(node, field.clone());
            if field == "route" {
                // axum Router::route("/path", get(handler))
                if let Some(target) = first_string_arg(cx, node) {
                    let method = axum_route_method(cx, node);
                    cx.http(node, HttpKind::Route, method, target);
                }
            } else if let Some(verb) = verb_of(&field) {
                if let Some(target) = first_string_arg(cx, node) {
                    if target.starts_with("http://") || target.starts_with("https://") {
                        cx.http(node, HttpKind::ClientCall, Some(verb), target);
                    }
                }
            }
        }
        _ => {}
    }
}

/// In `route("/p", get(handler))` the second argument is a call
/// whose callee names the HTTP method.
fn axum_route_method(cx: &Cx, call: Node) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut seen_string = false;
    for child in args.named_children(&mut cursor) {
        if !seen_string {
            if child.kind() == "string_literal" {
                seen_string = true;
            }
            continue;
        }
        if child.kind() == "call_expression" {
            if let Some(f) = child.child_by_field_name("function") {
                return verb_of(&cx.text(f));
            }
        }
        if child.kind() == "identifier" {
            return verb_of(&cx.text(child));
        }
    }
    None
}

/// actix / rocket style: `#[get("/path")]`, `#[route("/p", method = "POST")]`.
fn rust_attribute_route(node: Node, cx: &mut Cx) {
    let text = cx.text(node);
    let inner = text.trim().trim_start_matches('#').trim();
    let inner = inner.trim_start_matches('[').trim_end_matches(']');
    let name = inner
        .split(['(', ' ', ','])
        .next()
        .unwrap_or("")
        .to_string();
    if let Some(verb) = verb_of(&name) {
        if let Some(start) = inner.find('"') {
            if let Some(end) = inner[start + 1..].find('"') {
                let target = inner[start + 1..start + 1 + end].to_string();
                cx.http(node, HttpKind::Route, Some(verb), target);
            }
        }
    } else if name == "route" {
        if let Some(start) = inner.find('"') {
            if let Some(end) = inner[start + 1..].find('"') {
                let target = inner[start + 1..start + 1 + end].to_string();
                let method = if inner.contains("method") {
                    HTTP_VERBS
                        .iter()
                        .find(|v| inner.to_ascii_uppercase().contains(&v.to_uppercase()))
                        .map(|v| v.to_uppercase())
                } else {
                    None
                };
                cx.http(node, HttpKind::Route, method, target);
            }
        }
    }
}

// ============================ Python ============================

fn walk_python(node: Node, cx: &mut Cx) {
    match node.kind() {
        "function_definition" => {
            let kind = if cx.containers.is_empty() {
                SymbolKind::Function
            } else {
                SymbolKind::Method
            };
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), kind);
            cx.containers.push(name);
            walk_python_children(node, cx);
            cx.containers.pop();
            return;
        }
        "class_definition" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), SymbolKind::Type);
            cx.containers.push(name);
            walk_python_children(node, cx);
            cx.containers.pop();
            return;
        }
        "import_statement" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "dotted_name" {
                    cx.import(node, cx.text(child));
                } else if child.kind() == "aliased_import" {
                    if let Some(n) = child.child_by_field_name("name") {
                        cx.import(node, cx.text(n));
                    }
                }
            }
            return;
        }
        "import_from_statement" => {
            let module = node
                .child_by_field_name("module_name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.import(node, module);
            return;
        }
        "call" => {
            python_call(node, cx);
        }
        "decorated_definition" => {
            // Walk the definition first, then the decorators with
            // the definition's name on the container stack, so a
            // route recorded from `@app.get(...)` names its
            // handler as the container.
            let mut cursor = node.walk();
            let children: Vec<Node> = node.named_children(&mut cursor).collect();
            let def_child = children
                .iter()
                .find(|c| matches!(c.kind(), "function_definition" | "class_definition"));
            if let Some(d) = def_child {
                walk_python(*d, cx);
                let name = d
                    .child_by_field_name("name")
                    .map(|n| cx.text(n))
                    .unwrap_or_default();
                cx.containers.push(name);
                for child in &children {
                    if child.kind() == "decorator" {
                        python_decorator_route(*child, cx);
                        walk_python_children(*child, cx);
                    }
                }
                cx.containers.pop();
            } else {
                walk_python_children(node, cx);
            }
            return;
        }
        "decorator" => {
            python_decorator_route(node, cx);
        }
        "assignment" => {
            // Module/class-level SCREAMING_CASE name = constant.
            if cx.containers.len() <= 1 {
                if let Some(left) = node.child_by_field_name("left") {
                    if left.kind() == "identifier" {
                        let name = cx.text(left);
                        if name.len() > 1
                            && name
                                .chars()
                                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                        {
                            cx.def(node, name, SymbolKind::Constant);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    walk_python_children(node, cx);
}

fn walk_python_children(node: Node, cx: &mut Cx) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_python(child, cx);
    }
}

fn python_call(node: Node, cx: &mut Cx) {
    let Some(func) = node.child_by_field_name("function") else {
        return;
    };
    match func.kind() {
        "identifier" => {
            let name = cx.text(func);
            cx.reference(node, name.clone());
            // Django-style URL routes: path("x/", view), re_path(...), url(...)
            if matches!(name.as_str(), "path" | "re_path" | "url") {
                if let Some(target) = first_string_arg(cx, node) {
                    cx.http(node, HttpKind::Route, None, target);
                }
            }
            if name == "urlopen" {
                let target = first_string_arg(cx, node).unwrap_or_else(|| "<dynamic>".into());
                cx.http(node, HttpKind::ClientCall, None, target);
            }
        }
        "attribute" => {
            let attr = func
                .child_by_field_name("attribute")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.reference(node, attr.clone());
            let object = func
                .child_by_field_name("object")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            let root = object.split(['.', '[', '(']).next().unwrap_or("");
            if let Some(verb) = verb_of(&attr) {
                let target = first_string_arg(cx, node);
                let known_client = matches!(root, "requests" | "httpx" | "urllib");
                let url_like = target
                    .as_deref()
                    .is_some_and(|t| t.starts_with("http://") || t.starts_with("https://"));
                if known_client || url_like {
                    cx.http(
                        node,
                        HttpKind::ClientCall,
                        Some(verb),
                        target.unwrap_or_else(|| "<dynamic>".into()),
                    );
                }
            }
        }
        _ => {}
    }
}

/// Flask / FastAPI style: `@app.get("/x")`, `@router.post("/y")`,
/// `@app.route("/z", methods=["POST"])`.
fn python_decorator_route(node: Node, cx: &mut Cx) {
    let text = cx.text(node);
    let body = text.trim_start_matches('@');
    let Some(paren) = body.find('(') else { return };
    let callee = &body[..paren];
    let last = callee.rsplit('.').next().unwrap_or("");
    // The decorator's arguments live on its inner `call` child.
    let mut cursor = node.walk();
    let call = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "call");
    let Some(call) = call else { return };
    if let Some(verb) = verb_of(last) {
        if let Some(target) = first_string_arg(cx, call) {
            cx.http(node, HttpKind::Route, Some(verb), target);
        }
    } else if last == "route" {
        if let Some(target) = first_string_arg(cx, call) {
            let method = HTTP_VERBS
                .iter()
                .find(|v| {
                    body.to_ascii_uppercase()
                        .contains(&format!("\"{}\"", v.to_uppercase()))
                })
                .map(|v| v.to_uppercase());
            cx.http(node, HttpKind::Route, method, target);
        }
    }
}

// ============================ JS / TS ============================

fn walk_js(node: Node, cx: &mut Cx) {
    match node.kind() {
        "function_declaration" | "generator_function_declaration" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), SymbolKind::Function);
            cx.containers.push(name);
            walk_js_children(node, cx);
            cx.containers.pop();
            return;
        }
        "method_definition" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), SymbolKind::Method);
            cx.containers.push(name);
            walk_js_children(node, cx);
            cx.containers.pop();
            return;
        }
        "class_declaration"
        | "abstract_class_declaration"
        | "interface_declaration"
        | "type_alias_declaration"
        | "enum_declaration" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), SymbolKind::Type);
            cx.containers.push(name);
            walk_js_children(node, cx);
            cx.containers.pop();
            return;
        }
        "lexical_declaration" | "variable_declaration" => {
            // const f = () => {} / const f = function(){} — a
            // function-valued binding is a function definition.
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "variable_declarator" {
                    if let (Some(name_node), Some(value)) = (
                        child.child_by_field_name("name"),
                        child.child_by_field_name("value"),
                    ) {
                        if name_node.kind() == "identifier"
                            && matches!(
                                value.kind(),
                                "arrow_function" | "function_expression" | "generator_function"
                            )
                        {
                            let name = cx.text(name_node);
                            cx.def(child, name.clone(), SymbolKind::Function);
                            cx.containers.push(name);
                            walk_js(value, cx);
                            cx.containers.pop();
                            continue;
                        }
                    }
                }
                walk_js(child, cx);
            }
            return;
        }
        "import_statement" => {
            if let Some(src) = node.child_by_field_name("source") {
                let raw = cx.text(src);
                if let Some(v) = string_value(&raw) {
                    cx.import(node, v);
                }
            }
            return;
        }
        "call_expression" => {
            js_call(node, cx);
        }
        "new_expression" => {
            if let Some(ctor) = node.child_by_field_name("constructor") {
                let name = match ctor.kind() {
                    "identifier" => cx.text(ctor),
                    "member_expression" => ctor
                        .child_by_field_name("property")
                        .map(|n| cx.text(n))
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                cx.reference(node, name);
            }
        }
        _ => {}
    }
    walk_js_children(node, cx);
}

fn walk_js_children(node: Node, cx: &mut Cx) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_js(child, cx);
    }
}

fn js_call(node: Node, cx: &mut Cx) {
    let Some(func) = node.child_by_field_name("function") else {
        return;
    };
    match func.kind() {
        "identifier" => {
            let name = cx.text(func);
            cx.reference(node, name.clone());
            if name == "require" {
                if let Some(v) = first_string_arg(cx, node) {
                    cx.import(node, v);
                }
            }
            if name == "fetch" {
                let target = first_string_arg(cx, node).unwrap_or_else(|| "<dynamic>".into());
                let method = js_fetch_method(cx, node);
                cx.http(node, HttpKind::ClientCall, method, target);
            }
        }
        "member_expression" => {
            let prop = func
                .child_by_field_name("property")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.reference(node, prop.clone());
            let object = func
                .child_by_field_name("object")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            if let Some(verb) = verb_of(&prop) {
                if let Some(target) = first_string_arg(cx, node) {
                    if target.starts_with('/') {
                        // app.get('/x', handler) — an Express-style route.
                        cx.http(node, HttpKind::Route, Some(verb.clone()), target.clone());
                    }
                    if target.starts_with("http://")
                        || target.starts_with("https://")
                        || object == "axios"
                        || object.ends_with("axios")
                    {
                        cx.http(node, HttpKind::ClientCall, Some(verb), target);
                    }
                }
            }
        }
        _ => {}
    }
}

/// `fetch(url, { method: 'POST' })` — pull the method out of the
/// options object when it is a literal.
fn js_fetch_method(cx: &Cx, call: Node) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() == "object" {
            let text = cx.text(child).to_ascii_lowercase();
            for v in HTTP_VERBS {
                if text.contains(&format!("method: '{v}'"))
                    || text.contains(&format!("method: \"{v}\""))
                    || text.contains(&format!("method:'{v}'"))
                {
                    return Some(v.to_uppercase());
                }
            }
        }
    }
    None
}

// ============================ Go ============================

fn walk_go(node: Node, cx: &mut Cx) {
    match node.kind() {
        "package_clause" => {
            if let Some(id) = node.named_child(0) {
                cx.facts.package = Some(cx.text(id));
            }
            return;
        }
        "function_declaration" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), SymbolKind::Function);
            cx.containers.push(name);
            walk_go_children(node, cx);
            cx.containers.pop();
            return;
        }
        "method_declaration" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            let receiver = node
                .child_by_field_name("receiver")
                .map(|r| go_receiver_type(cx, r))
                .unwrap_or_default();
            cx.def(node, name.clone(), SymbolKind::Method);
            let label = if receiver.is_empty() {
                name
            } else {
                format!("{receiver}.{name}")
            };
            cx.containers.push(label);
            walk_go_children(node, cx);
            cx.containers.pop();
            return;
        }
        "type_declaration" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "type_spec" {
                    if let Some(n) = child.child_by_field_name("name") {
                        cx.def(child, cx.text(n), SymbolKind::Type);
                    }
                }
            }
            walk_go_children(node, cx);
            return;
        }
        "const_declaration" | "var_declaration" => {
            if cx.containers.is_empty() {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if matches!(child.kind(), "const_spec" | "var_spec") {
                        if let Some(n) = child.child_by_field_name("name") {
                            cx.def(child, cx.text(n), SymbolKind::Constant);
                        }
                    }
                }
            }
            walk_go_children(node, cx);
            return;
        }
        "import_declaration" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_go_import(child, cx, node);
            }
            return;
        }
        "import_spec" => {
            collect_go_import(node, cx, node);
            return;
        }
        "call_expression" => {
            go_call(node, cx);
        }
        _ => {}
    }
    walk_go_children(node, cx);
}

fn collect_go_import(node: Node, cx: &mut Cx, at: Node) {
    if node.kind() == "import_spec" {
        if let Some(p) = node.child_by_field_name("path") {
            let raw = cx.text(p);
            if let Some(v) = string_value(&raw) {
                cx.import(at, v);
            }
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_go_import(child, cx, at);
    }
}

fn go_receiver_type(cx: &Cx, receiver: Node) -> String {
    // receiver is a parameter_list with one parameter_declaration
    // whose type is an identifier / pointer / generic type.
    let text = cx.text(receiver);
    let inner = text.trim().trim_start_matches('(').trim_end_matches(')');
    let parts: Vec<&str> = inner.split_whitespace().collect();
    let ty = parts.last().copied().unwrap_or("");
    ty.trim_start_matches('*').to_string()
}

fn walk_go_children(node: Node, cx: &mut Cx) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_go(child, cx);
    }
}

fn go_call(node: Node, cx: &mut Cx) {
    let Some(func) = node.child_by_field_name("function") else {
        return;
    };
    match func.kind() {
        "identifier" => {
            let name = cx.text(func);
            cx.reference(node, name);
        }
        "selector_expression" => {
            let field = func
                .child_by_field_name("field")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.reference(node, field.clone());
            let operand = func
                .child_by_field_name("operand")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            if operand == "http" {
                match field.as_str() {
                    "HandleFunc" | "Handle" => {
                        if let Some(target) = first_string_arg(cx, node) {
                            cx.http(node, HttpKind::Route, None, target);
                        }
                    }
                    "Get" | "Post" | "Head" => {
                        let target =
                            first_string_arg(cx, node).unwrap_or_else(|| "<dynamic>".into());
                        cx.http(
                            node,
                            HttpKind::ClientCall,
                            Some(field.to_uppercase()),
                            target,
                        );
                    }
                    _ => {}
                }
            }
            // Framework routers: r.GET("/x", h), mux.HandleFunc, e.POST(...)
            if matches!(field.as_str(), "GET" | "POST" | "PUT" | "DELETE" | "PATCH") {
                if let Some(target) = first_string_arg(cx, node) {
                    if target.starts_with('/') {
                        cx.http(node, HttpKind::Route, Some(field.clone()), target);
                    }
                }
            }
            if field == "HandleFunc" && operand != "http" {
                if let Some(target) = first_string_arg(cx, node) {
                    cx.http(node, HttpKind::Route, None, target);
                }
            }
        }
        _ => {}
    }
}

// ============================ Java ============================

fn walk_java(node: Node, cx: &mut Cx) {
    match node.kind() {
        "package_declaration" => {
            let text = cx.text(node);
            let name = text
                .trim()
                .trim_start_matches("package")
                .trim()
                .trim_end_matches(';')
                .trim()
                .to_string();
            cx.facts.package = Some(name);
            return;
        }
        "class_declaration"
        | "interface_declaration"
        | "enum_declaration"
        | "record_declaration"
        | "annotation_type_declaration" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.def(node, name.clone(), SymbolKind::Type);
            cx.containers.push(name);
            walk_java_children(node, cx);
            cx.containers.pop();
            return;
        }
        "method_declaration" | "constructor_declaration" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            // Spring route annotations sit on the method's modifiers.
            java_route_annotation(node, cx);
            cx.def(node, name.clone(), SymbolKind::Method);
            cx.containers.push(name);
            walk_java_children(node, cx);
            cx.containers.pop();
            return;
        }
        "import_declaration" => {
            let text = cx.text(node);
            let raw = text
                .trim()
                .trim_start_matches("import")
                .trim()
                .trim_start_matches("static")
                .trim()
                .trim_end_matches(';')
                .trim()
                .to_string();
            cx.import(node, raw);
            return;
        }
        "method_invocation" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            cx.reference(node, name.clone());
            // RestTemplate-style client calls.
            if matches!(
                name.as_str(),
                "getForObject" | "getForEntity" | "postForObject" | "postForEntity" | "exchange"
            ) {
                let target = first_string_arg(cx, node).unwrap_or_else(|| "<dynamic>".into());
                let method = if name.starts_with("get") {
                    Some("GET".to_string())
                } else if name.starts_with("post") {
                    Some("POST".to_string())
                } else {
                    None
                };
                cx.http(node, HttpKind::ClientCall, method, target);
            }
            // OkHttp request builder: .url("https://...")
            if name == "url" {
                if let Some(target) = first_string_arg(cx, node) {
                    if target.starts_with("http://") || target.starts_with("https://") {
                        cx.http(node, HttpKind::ClientCall, None, target);
                    }
                }
            }
        }
        "object_creation_expression" => {
            if let Some(t) = node.child_by_field_name("type") {
                let name = cx.text(t);
                let last = name.rsplit('.').next().unwrap_or("").to_string();
                cx.reference(node, last);
            }
        }
        _ => {}
    }
    walk_java_children(node, cx);
}

fn walk_java_children(node: Node, cx: &mut Cx) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_java(child, cx);
    }
}

/// `@GetMapping("/x")`, `@RequestMapping(value = "/y", method = …)`
/// on a method (annotations live under its `modifiers` child).
fn java_route_annotation(node: Node, cx: &mut Cx) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "modifiers" {
            continue;
        }
        let mut mc = child.walk();
        for ann in child.named_children(&mut mc) {
            if !matches!(ann.kind(), "annotation" | "marker_annotation") {
                continue;
            }
            let name = ann
                .child_by_field_name("name")
                .map(|n| cx.text(n))
                .unwrap_or_default();
            let verb = match name.as_str() {
                "GetMapping" => Some("GET"),
                "PostMapping" => Some("POST"),
                "PutMapping" => Some("PUT"),
                "DeleteMapping" => Some("DELETE"),
                "PatchMapping" => Some("PATCH"),
                "RequestMapping" => None,
                _ => continue,
            };
            let target = annotation_string_arg(cx, ann).unwrap_or_else(|| "/".to_string());
            cx.http(ann, HttpKind::Route, verb.map(|v| v.to_string()), target);
        }
    }
}

fn annotation_string_arg(cx: &Cx, ann: Node) -> Option<String> {
    let args = ann.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() == "string_literal" {
            return string_value(&cx.text(child));
        }
        if child.kind() == "element_value_pair" {
            if let Some(v) = child.child_by_field_name("value") {
                if v.kind() == "string_literal" {
                    return string_value(&cx.text(v));
                }
            }
        }
    }
    None
}
