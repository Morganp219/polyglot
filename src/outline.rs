//! Document symbols for breadcrumbs, the outline view and "Go to Symbol".
//!
//! Symbols come from the Tree-sitter tree that folding already parses (in the
//! same background job, so a file is parsed once), from simple heading rules
//! for Markdown, and from the language server's `textDocument/documentSymbol`
//! for languages Polyglot has no grammar for.
//!
//! The list is flat and in document order. Each symbol knows its depth and its
//! parent, so the outline is a tree without boxing nodes.

use tree_sitter::{Node, Tree};

use crate::syntax_tree::Lang;

/// More symbols than this (huge generated files, big JSON) are cut off.
const MAX_SYMBOLS: usize = 20_000;
/// Keys of data files (JSON/YAML/TOML) deeper than this are left out.
const MAX_DATA_DEPTH: u16 = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SymKind {
    Module,
    Namespace,
    Class,
    Struct,
    Interface,
    Enum,
    EnumMember,
    Function,
    Method,
    Constructor,
    Field,
    Constant,
    Variable,
    Type,
    Impl,
    Macro,
    Heading,
    Key,
    Selector,
}

impl SymKind {
    /// Map an LSP `SymbolKind` number.
    pub fn from_lsp(k: u64) -> SymKind {
        use SymKind::*;
        match k {
            2 | 4 => Module,
            3 => Namespace,
            5 => Class,
            6 => Method,
            7 | 8 => Field,
            9 => Constructor,
            10 => Enum,
            11 => Interface,
            12 | 24 => Function,
            14 => Constant,
            15 | 16 | 17 | 18 | 19 | 21 => Key,
            20 => Key,
            22 => EnumMember,
            23 => Struct,
            25 => Function,
            26 => Type,
            _ => Variable,
        }
    }

    pub fn label(self) -> &'static str {
        use SymKind::*;
        match self {
            Module => "module",
            Namespace => "namespace",
            Class => "class",
            Struct => "struct",
            Interface => "interface",
            Enum => "enum",
            EnumMember => "variant",
            Function => "function",
            Method => "method",
            Constructor => "constructor",
            Field => "field",
            Constant => "constant",
            Variable => "variable",
            Type => "type",
            Impl => "impl",
            Macro => "macro",
            Heading => "heading",
            Key => "key",
            Selector => "selector",
        }
    }

    /// Short badge drawn in front of the name (same style as the completion list).
    pub fn badge(self) -> &'static str {
        use SymKind::*;
        match self {
            Module | Namespace => "{}",
            Class => "C",
            Struct => "S",
            Interface => "I",
            Enum => "E",
            EnumMember => "e",
            Function | Method | Constructor => "ƒ",
            Field => "◆",
            Constant => "π",
            Variable => "x",
            Type => "T",
            Impl => "im",
            Macro => "!",
            Heading => "#",
            Key => "k",
            Selector => "#",
        }
    }

}

#[derive(Clone, Debug, PartialEq)]
pub struct Symbol {
    pub name: String,
    pub kind: SymKind,
    /// 0 for top level.
    pub depth: u16,
    /// Index of the enclosing symbol in the same list.
    pub parent: Option<usize>,
    /// 0-based first and last line of the whole symbol (body included).
    pub start_line: usize,
    pub end_line: usize,
    /// Where the name is: 0-based line and column in chars. "Go to" puts the cursor here.
    pub line: usize,
    pub col: usize,
}

/// Symbols for a file: Tree-sitter when there's a grammar, headings for Markdown, else none
/// (the language server may fill those in).
pub fn symbols(lang: Option<Lang>, tree: Option<&Tree>, text: &str, path: Option<&std::path::Path>, syntax: &str) -> Vec<Symbol> {
    if let (Some(lang), Some(tree)) = (lang, tree) {
        return tree_symbols(lang, tree, text);
    }
    if is_markdown(path, syntax) {
        return markdown_symbols(text);
    }
    vec![]
}

/// Whether `symbols` can produce anything for this file without a language server.
pub fn has_local_symbols(lang: Option<Lang>, path: Option<&std::path::Path>, syntax: &str) -> bool {
    lang.is_some() || is_markdown(path, syntax)
}

pub fn is_markdown(path: Option<&std::path::Path>, syntax: &str) -> bool {
    let ext = path.and_then(|p| p.extension()).and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
    matches!(ext.as_deref(), Some("md" | "markdown" | "mdx" | "mkd")) || syntax.eq_ignore_ascii_case("markdown")
}

// ------------------------------------------------------------------ queries over the list

/// Symbols around `line` (0-based), outermost first.
pub fn chain_at(symbols: &[Symbol], line: usize) -> Vec<usize> {
    let mut best: Option<usize> = None;
    for (i, s) in symbols.iter().enumerate() {
        if s.start_line > line {
            break;
        }
        if s.end_line >= line {
            // Later symbols that contain the line are nested deeper (document order).
            if best.map(|b| s.depth >= symbols[b].depth).unwrap_or(true) {
                best = Some(i);
            }
        }
    }
    let mut out = vec![];
    let mut cur = best;
    while let Some(i) = cur {
        out.push(i);
        cur = symbols[i].parent;
    }
    out.reverse();
    out
}

/// Symbols that share a parent with `of` (including itself), or the top level for `None`.
pub fn siblings(symbols: &[Symbol], parent: Option<usize>) -> Vec<usize> {
    symbols.iter().enumerate().filter(|(_, s)| s.parent == parent).map(|(i, _)| i).collect()
}

/// "Outer › Inner" names of a symbol's parents, for the Go to Symbol list.
pub fn container_path(symbols: &[Symbol], i: usize) -> String {
    let mut names = vec![];
    let mut cur = symbols[i].parent;
    while let Some(p) = cur {
        names.push(symbols[p].name.as_str());
        cur = symbols[p].parent;
    }
    names.reverse();
    names.join(" › ")
}

/// Move symbols with lines after `at` by `delta` lines, so breadcrumbs stay put while typing
/// until the next background parse.
pub fn shift(symbols: &mut [Symbol], at: usize, delta: isize) {
    if delta == 0 {
        return;
    }
    let mv = |l: usize| if l > at { (l as isize + delta).max(at as isize) as usize } else { l };
    for s in symbols {
        s.start_line = mv(s.start_line);
        s.line = mv(s.line);
        s.end_line = if s.end_line >= at { (s.end_line as isize + delta).max(s.start_line as isize) as usize } else { s.end_line };
    }
}

// ------------------------------------------------------------------ Tree-sitter

struct Builder<'a> {
    text: &'a str,
    lines: Vec<&'a str>,
    out: Vec<Symbol>,
    data: bool,
}

impl<'a> Builder<'a> {
    fn node_text(&self, n: Node) -> &'a str {
        self.text.get(n.byte_range()).unwrap_or("")
    }

    fn col_chars(&self, row: usize, byte_col: usize) -> usize {
        self.lines.get(row).and_then(|l| l.get(..byte_col.min(l.len()))).map(|s| s.chars().count()).unwrap_or(0)
    }

    fn push(&mut self, name: String, kind: SymKind, node: Node, name_node: Node, depth: u16, parent: Option<usize>) -> usize {
        let p = name_node.start_position();
        let col = self.col_chars(p.row, p.column);
        let end = node.end_position();
        // A node that ends at column 0 really ended on the line before.
        let end_line = if end.column == 0 && end.row > node.start_position().row { end.row - 1 } else { end.row };
        self.out.push(Symbol {
            name,
            kind,
            depth,
            parent,
            start_line: node.start_position().row,
            end_line,
            line: p.row,
            col,
        });
        self.out.len() - 1
    }
}

/// Collapse whitespace and cut long names (signatures, selectors).
fn tidy(s: &str) -> String {
    let mut out = String::new();
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    if out.chars().count() > 80 {
        out = out.chars().take(79).collect::<String>() + "…";
    }
    out
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    for q in ['"', '\''] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return t[1..t.len() - 1].to_string();
        }
    }
    t.to_string()
}

pub fn tree_symbols(lang: Lang, tree: &Tree, text: &str) -> Vec<Symbol> {
    let mut b = Builder { text, lines: text.split('\n').collect(), out: vec![], data: matches!(lang, Lang::Json | Lang::Yaml | Lang::Toml) };
    if lang == Lang::Toml {
        toml_symbols(&mut b, tree.root_node());
    } else {
        walk(&mut b, lang, tree.root_node(), 0, None, None);
    }
    b.out
}

/// Visit `node`'s children, adding symbols. `owner` is the kind of the nearest enclosing
/// symbol (functions inside classes become methods).
fn walk(b: &mut Builder, lang: Lang, node: Node, depth: u16, parent: Option<usize>, owner: Option<SymKind>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if b.out.len() >= MAX_SYMBOLS {
            return;
        }
        if child.is_error() || child.is_missing() {
            walk(b, lang, child, depth, parent, owner);
            continue;
        }
        match classify(b, lang, child, owner) {
            Some((name, kind, name_node)) if !name.is_empty() => {
                if b.data && depth >= MAX_DATA_DEPTH {
                    continue;
                }
                let idx = b.push(name, kind, child, name_node, depth, parent);
                walk(b, lang, child, depth + 1, Some(idx), Some(kind));
            }
            _ => walk(b, lang, child, depth, parent, owner),
        }
    }
}

fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
    n.child_by_field_name(name)
}

/// The identifier a C/C++ declarator names (`int *foo(int)` -> `foo`, `A::b()` -> `A::b`).
fn declarator_name(n: Node) -> Option<Node> {
    let mut cur = n;
    for _ in 0..16 {
        match cur.kind() {
            "identifier" | "field_identifier" | "qualified_identifier" | "destructor_name" | "operator_name" | "type_identifier" => return Some(cur),
            _ => cur = field(cur, "declarator").or_else(|| cur.named_child(0))?,
        }
    }
    None
}

/// Name and kind of a node if it is a symbol.
fn classify<'t>(b: &Builder, lang: Lang, n: Node<'t>, owner: Option<SymKind>) -> Option<(String, SymKind, Node<'t>)> {
    use SymKind::*;
    let in_type = matches!(owner, Some(Class | Struct | Interface | Impl | Enum));
    let func = if in_type { Method } else { Function };
    let named = |kind: SymKind| -> Option<(String, SymKind, Node<'t>)> {
        let nn = field(n, "name")?;
        Some((tidy(b.node_text(nn)), kind, nn))
    };
    let k = n.kind();
    match lang {
        Lang::Rust => match k {
            "function_item" | "function_signature_item" => named(func),
            "struct_item" | "union_item" => named(Struct),
            "enum_item" => named(Enum),
            "enum_variant" => named(EnumMember),
            "trait_item" => named(Interface),
            "mod_item" => named(Module),
            "const_item" | "static_item" => named(Constant),
            "type_item" => named(Type),
            "macro_definition" => named(Macro),
            "field_declaration" if owner == Some(Struct) => named(Field),
            "impl_item" => {
                let ty = field(n, "type")?;
                let name = match field(n, "trait") {
                    Some(t) => format!("impl {} for {}", b.node_text(t), b.node_text(ty)),
                    None => format!("impl {}", b.node_text(ty)),
                };
                Some((tidy(&name), Impl, ty))
            }
            _ => None,
        },
        Lang::Python => match k {
            "function_definition" => {
                let r = named(func)?;
                Some(if r.0 == "__init__" && in_type { (r.0, Constructor, r.2) } else { r })
            }
            "class_definition" => named(Class),
            _ => None,
        },
        Lang::JavaScript | Lang::TypeScript | Lang::Tsx => match k {
            "function_declaration" | "generator_function_declaration" | "function_signature" => named(Function),
            "class_declaration" | "abstract_class_declaration" | "class" => named(Class),
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                let r = named(Method)?;
                Some(if r.0 == "constructor" { (r.0, Constructor, r.2) } else { r })
            }
            "interface_declaration" => named(Interface),
            "type_alias_declaration" => named(Type),
            "enum_declaration" => named(Enum),
            "internal_module" | "module" => named(Namespace),
            "public_field_definition" | "field_definition" | "property_signature" if in_type => {
                let nn = field(n, "name").or_else(|| field(n, "property"))?;
                Some((tidy(b.node_text(nn)), Field, nn))
            }
            "variable_declarator" => {
                let nn = field(n, "name")?;
                let value = field(n, "value")?;
                let kind = match value.kind() {
                    "arrow_function" | "function_expression" | "function" | "generator_function" => Function,
                    "class" => Class,
                    _ => return None,
                };
                Some((tidy(b.node_text(nn)), kind, nn))
            }
            _ => None,
        },
        Lang::Go => match k {
            "function_declaration" => named(Function),
            "method_declaration" => {
                let nn = field(n, "name")?;
                let recv = field(n, "receiver").map(|r| b.node_text(r)).unwrap_or("");
                let ty: String = recv.trim_matches(|c| c == '(' || c == ')').split_whitespace().last().unwrap_or("").trim_start_matches('*').to_string();
                let name = if ty.is_empty() { b.node_text(nn).to_string() } else { format!("({ty}) {}", b.node_text(nn)) };
                Some((tidy(&name), Method, nn))
            }
            "type_spec" => {
                let kind = match field(n, "type").map(|t| t.kind()) {
                    Some("struct_type") => Struct,
                    Some("interface_type") => Interface,
                    _ => Type,
                };
                named(kind)
            }
            "field_declaration" if owner == Some(Struct) => named(Field),
            "method_elem" | "method_spec" => named(Method),
            _ => None,
        },
        Lang::C | Lang::Cpp => match k {
            "function_definition" => {
                let nn = declarator_name(field(n, "declarator")?)?;
                let name = b.node_text(nn);
                let kind = if name.contains("::") || in_type { Method } else { Function };
                Some((tidy(name), kind, nn))
            }
            "struct_specifier" | "union_specifier" | "class_specifier" | "enum_specifier" if field(n, "body").is_some() => {
                let kind = match k {
                    "class_specifier" => Class,
                    "enum_specifier" => Enum,
                    _ => Struct,
                };
                match field(n, "name") {
                    Some(nn) => Some((tidy(b.node_text(nn)), kind, nn)),
                    None => Some(("(anonymous)".into(), kind, n)),
                }
            }
            "namespace_definition" => {
                let nn = field(n, "name");
                Some((nn.map(|x| tidy(b.node_text(x))).unwrap_or_else(|| "(anonymous)".into()), Namespace, nn.unwrap_or(n)))
            }
            "enumerator" => named(EnumMember),
            "field_declaration" if in_type => {
                let d = field(n, "declarator")?;
                let nn = declarator_name(d)?;
                let kind = if d.kind() == "function_declarator" { Method } else { Field };
                Some((tidy(b.node_text(nn)), kind, nn))
            }
            "preproc_def" | "preproc_function_def" => named(Macro),
            _ => None,
        },
        Lang::Java => match k {
            "class_declaration" => named(Class),
            "interface_declaration" | "annotation_type_declaration" => named(Interface),
            "enum_declaration" => named(Enum),
            "record_declaration" => named(Struct),
            "method_declaration" => named(Method),
            "constructor_declaration" => named(Constructor),
            "enum_constant" => named(EnumMember),
            "field_declaration" => {
                let nn = field(field(n, "declarator")?, "name")?;
                Some((tidy(b.node_text(nn)), Field, nn))
            }
            _ => None,
        },
        Lang::CSharp => match k {
            "class_declaration" => named(Class),
            "struct_declaration" | "record_declaration" | "record_struct_declaration" => named(Struct),
            "interface_declaration" => named(Interface),
            "enum_declaration" => named(Enum),
            "enum_member_declaration" => named(EnumMember),
            "method_declaration" | "local_function_statement" => named(Method),
            "constructor_declaration" => named(Constructor),
            "property_declaration" => named(Field),
            "namespace_declaration" | "file_scoped_namespace_declaration" => named(Namespace),
            "delegate_declaration" => named(Type),
            _ => None,
        },
        Lang::Ruby => match k {
            "class" => named(Class),
            "module" => named(Module),
            "method" => named(func),
            "singleton_method" => {
                let nn = field(n, "name")?;
                Some((format!("self.{}", b.node_text(nn)), Method, nn))
            }
            _ => None,
        },
        Lang::Bash => match k {
            "function_definition" => named(Function),
            _ => None,
        },
        Lang::Php => match k {
            "class_declaration" => named(Class),
            "interface_declaration" => named(Interface),
            "trait_declaration" => named(Interface),
            "enum_declaration" => named(Enum),
            "function_definition" => named(Function),
            "method_declaration" => {
                let r = named(Method)?;
                Some(if r.0 == "__construct" { (r.0, Constructor, r.2) } else { r })
            }
            "namespace_definition" => named(Namespace),
            "const_element" => {
                let nn = n.named_child(0)?;
                Some((tidy(b.node_text(nn)), Constant, nn))
            }
            "property_element" => {
                let nn = field(n, "name").or_else(|| n.named_child(0))?;
                Some((tidy(b.node_text(nn)), Field, nn))
            }
            _ => None,
        },
        Lang::Lua => match k {
            "function_declaration" => {
                let nn = field(n, "name")?;
                let name = b.node_text(nn);
                let kind = if name.contains([':', '.']) { Method } else { Function };
                Some((tidy(name), kind, nn))
            }
            _ => None,
        },
        Lang::Swift => match k {
            "class_declaration" => {
                let kind = match field(n, "declaration_kind").map(|d| b.node_text(d)) {
                    Some("struct") => Struct,
                    Some("enum") => Enum,
                    Some("extension") => Impl,
                    Some("actor") => Class,
                    _ => Class,
                };
                let nn = field(n, "name")?;
                let name = if kind == Impl { format!("extension {}", b.node_text(nn)) } else { b.node_text(nn).to_string() };
                Some((tidy(&name), kind, nn))
            }
            "protocol_declaration" => named(Interface),
            "function_declaration" | "protocol_function_declaration" => named(func),
            "init_declaration" => Some(("init".into(), Constructor, n)),
            "typealias_declaration" => named(Type),
            "enum_entry" => named(EnumMember),
            "property_declaration" if in_type => {
                let nn = field(n, "name")?;
                Some((tidy(b.node_text(nn)), Field, nn))
            }
            _ => None,
        },
        Lang::Kotlin => match k {
            "class_declaration" => {
                let nn = field(n, "name").or_else(|| first_kind(n, &["type_identifier", "identifier"]))?;
                let mut kind = Class;
                let mut c = n.walk();
                for ch in n.children(&mut c) {
                    match ch.kind() {
                        "interface" => kind = Interface,
                        "enum" => kind = Enum,
                        _ => {}
                    }
                }
                if b.node_text(n).trim_start().starts_with("enum") || has_modifier(b, n, "enum") {
                    kind = Enum;
                }
                Some((tidy(b.node_text(nn)), kind, nn))
            }
            "object_declaration" => {
                let nn = field(n, "name").or_else(|| first_kind(n, &["type_identifier", "identifier"]))?;
                Some((tidy(b.node_text(nn)), Class, nn))
            }
            "function_declaration" => {
                let nn = field(n, "name").or_else(|| first_kind(n, &["simple_identifier", "identifier"]))?;
                Some((tidy(b.node_text(nn)), func, nn))
            }
            "enum_entry" => {
                let nn = first_kind(n, &["simple_identifier", "identifier"])?;
                Some((tidy(b.node_text(nn)), EnumMember, nn))
            }
            _ => None,
        },
        Lang::Scala => match k {
            "class_definition" => named(Class),
            "object_definition" => named(Class),
            "trait_definition" => named(Interface),
            "enum_definition" => named(Enum),
            "function_definition" | "function_declaration" => named(func),
            "type_definition" => named(Type),
            _ => None,
        },
        Lang::Zig => match k {
            "function_declaration" | "FnProto" => named(Function).or_else(|| Some((tidy(b.node_text(first_kind(n, &["identifier", "IDENTIFIER"])?)), Function, first_kind(n, &["identifier", "IDENTIFIER"])?))),
            "variable_declaration" => {
                // `const Foo = struct { ... };`
                let nn = first_kind(n, &["identifier"])?;
                let mut c = n.walk();
                let kind = n.named_children(&mut c).find_map(|ch| match ch.kind() {
                    "struct_declaration" => Some(Struct),
                    "enum_declaration" => Some(Enum),
                    "union_declaration" => Some(Struct),
                    _ => None,
                })?;
                Some((tidy(b.node_text(nn)), kind, nn))
            }
            "container_field" if in_type => {
                let nn = field(n, "name").or_else(|| first_kind(n, &["identifier"]))?;
                Some((tidy(b.node_text(nn)), Field, nn))
            }
            _ => None,
        },
        Lang::Css => match k {
            "rule_set" => {
                let s = first_kind(n, &["selectors"])?;
                Some((tidy(b.node_text(s)), Selector, s))
            }
            "media_statement" | "keyframes_statement" | "supports_statement" => {
                let first = b.node_text(n).split('{').next().unwrap_or("");
                Some((tidy(first), Namespace, n))
            }
            _ => None,
        },
        Lang::Json => match k {
            "pair" => {
                let nn = field(n, "key")?;
                Some((unquote(b.node_text(nn)), Key, nn))
            }
            _ => None,
        },
        Lang::Yaml => match k {
            "block_mapping_pair" | "flow_pair" => {
                let nn = field(n, "key")?;
                Some((unquote(b.node_text(nn)), Key, nn))
            }
            _ => None,
        },
        Lang::Html => match k {
            // Headings and elements with an id make a useful outline of a page.
            "element" => {
                let start = first_kind(n, &["start_tag"])?;
                let tag = first_kind(start, &["tag_name"]).map(|t| b.node_text(t).to_ascii_lowercase())?;
                let id = attr_value(b, start, "id");
                let heading = matches!(tag.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
                let landmark = matches!(tag.as_str(), "head" | "body" | "header" | "main" | "nav" | "footer" | "section" | "article" | "aside" | "form" | "table" | "script" | "style" | "template");
                if heading {
                    let text = strip_tags(b.node_text(n));
                    Some((tidy(&format!("{tag} {text}")), Heading, start))
                } else if let Some(id) = id {
                    Some((format!("{tag}#{id}"), Field, start))
                } else if landmark {
                    Some((tag, Field, start))
                } else {
                    None
                }
            }
            "script_element" => Some(("script".into(), Field, n)),
            "style_element" => Some(("style".into(), Field, n)),
            _ => None,
        },
        Lang::Toml => None,
    }
}

fn first_kind<'t>(n: Node<'t>, kinds: &[&str]) -> Option<Node<'t>> {
    let mut c = n.walk();
    let found = n.named_children(&mut c).find(|ch| kinds.contains(&ch.kind()));
    found
}

fn has_modifier(b: &Builder, n: Node, word: &str) -> bool {
    first_kind(n, &["modifiers"]).map(|m| b.node_text(m).split_whitespace().any(|w| w == word)).unwrap_or(false)
}

fn attr_value(b: &Builder, start_tag: Node, name: &str) -> Option<String> {
    let mut c = start_tag.walk();
    for a in start_tag.named_children(&mut c).filter(|a| a.kind() == "attribute") {
        let an = first_kind(a, &["attribute_name"]).map(|x| b.node_text(x))?;
        if an.eq_ignore_ascii_case(name) {
            let v = first_kind(a, &["quoted_attribute_value", "attribute_value"]).map(|x| unquote(b.node_text(x)))?;
            return Some(v);
        }
    }
    None
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// TOML: tables are the top level, their keys nested under them.
fn toml_symbols(b: &mut Builder, root: Node) {
    let mut c = root.walk();
    for child in root.named_children(&mut c) {
        if b.out.len() >= MAX_SYMBOLS {
            return;
        }
        match child.kind() {
            "table" | "table_array_element" => {
                let Some(key) = first_kind(child, &["bare_key", "dotted_key", "quoted_key"]) else { continue };
                let name = if child.kind() == "table" { format!("[{}]", b.node_text(key)) } else { format!("[[{}]]", b.node_text(key)) };
                let idx = b.push(name, SymKind::Module, child, key, 0, None);
                let mut c2 = child.walk();
                for pair in child.named_children(&mut c2).filter(|p| p.kind() == "pair") {
                    if let Some(k) = pair.named_child(0) {
                        let name = unquote(b.node_text(k));
                        b.push(name, SymKind::Key, pair, k, 1, Some(idx));
                    }
                }
            }
            "pair" => {
                if let Some(k) = child.named_child(0) {
                    let name = unquote(b.node_text(k));
                    b.push(name, SymKind::Key, child, k, 0, None);
                }
            }
            _ => {}
        }
    }
}

// ------------------------------------------------------------------ Markdown

/// ATX (`## Title`) and setext (`Title` over `===`) headings, nested by level.
pub fn markdown_symbols(text: &str) -> Vec<Symbol> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut heads: Vec<(usize, usize, String, usize)> = vec![]; // (line, level, title, col)
    let mut fence: Option<&str> = None;
    for (i, raw) in lines.iter().enumerate() {
        let line = raw.trim_end_matches('\r');
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if indent < 4 {
            for f in ["```", "~~~"] {
                if t.starts_with(f) {
                    fence = match fence {
                        Some(open) if open == f => None,
                        None => Some(f),
                        other => other,
                    };
                }
            }
        }
        if fence.is_some() || indent >= 4 {
            continue;
        }
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && (t.len() == hashes || t[hashes..].starts_with([' ', '\t'])) {
            let title = t[hashes..].trim().trim_end_matches('#').trim().to_string();
            if !title.is_empty() {
                heads.push((i, hashes, title, line[..indent].chars().count() + hashes + 1));
            }
            continue;
        }
        if i > 0 && !t.is_empty() && (t.chars().all(|c| c == '=') || (t.chars().all(|c| c == '-') && t.len() >= 2)) {
            let prev = lines[i - 1].trim();
            if !prev.is_empty() && !prev.starts_with(['#', '>', '-', '*', '|']) && heads.last().map(|h| h.0 != i - 1).unwrap_or(true) {
                let level = if t.starts_with('=') { 1 } else { 2 };
                heads.push((i - 1, level, prev.to_string(), 0));
            }
        }
    }
    let last_line = lines.len().saturating_sub(1);
    let mut out: Vec<Symbol> = vec![];
    let mut stack: Vec<(usize, usize)> = vec![]; // (level, index)
    for (n, (line, level, title, col)) in heads.iter().enumerate() {
        while stack.last().map(|s| s.0 >= *level).unwrap_or(false) {
            stack.pop();
        }
        // A section runs until the next heading of the same or a higher level.
        let end = heads[n + 1..].iter().find(|h| h.1 <= *level).map(|h| h.0.saturating_sub(1)).unwrap_or(last_line).max(*line);
        out.push(Symbol {
            name: tidy(title),
            kind: SymKind::Heading,
            depth: stack.len() as u16,
            parent: stack.last().map(|s| s.1),
            start_line: *line,
            end_line: end,
            line: *line,
            col: *col,
        });
        stack.push((*level, out.len() - 1));
    }
    out
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax_tree::parse;

    fn syms(lang: Lang, src: &str) -> Vec<(String, SymKind, u16)> {
        let tree = parse(lang, src).unwrap();
        tree_symbols(lang, &tree, src).into_iter().map(|s| (s.name, s.kind, s.depth)).collect()
    }

    fn names(lang: Lang, src: &str) -> Vec<String> {
        syms(lang, src).into_iter().map(|s| format!("{}{}:{}", "  ".repeat(s.2 as usize), s.0, s.1.label())).collect()
    }

    #[test]
    fn rust_outline() {
        let src = "mod a {\n    pub struct S { x: i32 }\n    impl Display for S {\n        fn fmt(&self) {}\n    }\n}\nenum E { One, Two }\nfn main() {\n    let x = 1;\n}\n";
        assert_eq!(
            names(Lang::Rust, src),
            vec!["a:module", "  S:struct", "    x:field", "  impl Display for S:impl", "    fmt:method", "E:enum", "  One:variant", "  Two:variant", "main:function"]
        );
    }

    #[test]
    fn python_outline() {
        let src = "import os\n\n@dataclass\nclass A:\n    def __init__(self):\n        pass\n\n    def go(self):\n        def inner():\n            pass\n\ndef top():\n    pass\n";
        assert_eq!(names(Lang::Python, src), vec!["A:class", "  __init__:constructor", "  go:method", "    inner:function", "top:function"]);
    }

    #[test]
    fn typescript_outline() {
        let src = "interface P { name: string }\nexport class Foo {\n  bar = 1;\n  constructor() {}\n  run(): void {}\n}\nconst go = () => 1;\nfunction f() {}\ntype T = string;\nenum C { A }\n";
        assert_eq!(
            names(Lang::TypeScript, src),
            vec!["P:interface", "  name:field", "Foo:class", "  bar:field", "  constructor:constructor", "  run:method", "go:function", "f:function", "T:type", "C:enum"]
        );
    }

    #[test]
    fn go_outline() {
        let src = "package main\n\ntype S struct {\n\tX int\n}\n\ntype R interface {\n\tRead() int\n}\n\nfunc (s *S) Do() {}\n\nfunc main() {}\n";
        assert_eq!(names(Lang::Go, src), vec!["S:struct", "  X:field", "R:interface", "  Read:method", "(S) Do:method", "main:function"]);
    }

    #[test]
    fn c_and_cpp_outline() {
        let src = "struct point { int x; int y; };\nstatic int *make(int n) { return 0; }\n";
        assert_eq!(names(Lang::C, src), vec!["point:struct", "  x:field", "  y:field", "make:function"]);
        let src = "namespace app {\nclass Foo {\n  int a;\n  void bar();\n};\nvoid Foo::bar() {}\n}\n";
        assert_eq!(names(Lang::Cpp, src), vec!["app:namespace", "  Foo:class", "    a:field", "    bar:method", "  Foo::bar:method"]);
    }

    #[test]
    fn java_csharp_outline() {
        let src = "class A {\n  int x;\n  A() {}\n  void go() {}\n}\n";
        assert_eq!(names(Lang::Java, src), vec!["A:class", "  x:field", "  A:constructor", "  go:method"]);
        let src = "namespace N {\n  class A {\n    int P { get; set; }\n    void Go() {}\n  }\n}\n";
        assert_eq!(names(Lang::CSharp, src), vec!["N:namespace", "  A:class", "    P:field", "    Go:method"]);
    }

    #[test]
    fn scripting_outlines() {
        assert_eq!(names(Lang::Ruby, "module M\n  class C\n    def go; end\n    def self.make; end\n  end\nend\n"), vec!["M:module", "  C:class", "    go:method", "    self.make:method"]);
        assert_eq!(names(Lang::Bash, "build() {\n  echo hi\n}\nfunction test { :; }\n"), vec!["build:function", "test:function"]);
        assert_eq!(names(Lang::Lua, "local function a() end\nfunction M.b() end\nfunction M:c() end\n"), vec!["a:function", "M.b:method", "M:c:method"]);
        assert_eq!(
            names(Lang::Php, "<?php\nnamespace App;\nclass User {\n  private $name;\n  public function __construct() {}\n  public function save() {}\n}\nfunction helper() {}\n"),
            vec!["App:namespace", "User:class", "  $name:field", "  __construct:constructor", "  save:method", "helper:function"]
        );
    }

    #[test]
    fn data_file_outlines() {
        assert_eq!(names(Lang::Json, "{\"a\": {\"b\": 1}, \"c\": [1]}"), vec!["a:key", "  b:key", "c:key"]);
        assert_eq!(names(Lang::Yaml, "a:\n  b: 1\nc: 2\n"), vec!["a:key", "  b:key", "c:key"]);
        assert_eq!(names(Lang::Toml, "name = 1\n[package]\nversion = \"1\"\n[[bin]]\npath = \"x\"\n"), vec!["name:key", "[package]:module", "  version:key", "[[bin]]:module", "  path:key"]);
        assert_eq!(names(Lang::Css, "a, b { color: red }\n@media (x) {\n  .c { x: y }\n}\n"), vec!["a, b:selector", "@media (x):namespace", "  .c:selector"]);
    }

    #[test]
    fn other_grammars_outline() {
        assert_eq!(names(Lang::Swift, "struct P {\n  var x: Int\n  func go() {}\n}\nprotocol Q {}\nextension P {}\n"), vec!["P:struct", "  x:field", "  go:method", "Q:interface", "extension P:impl"]);
        assert_eq!(names(Lang::Kotlin, "class A {\n  fun go() {}\n}\nobject B\nfun main() {}\n"), vec!["A:class", "  go:method", "B:class", "main:function"]);
        assert_eq!(names(Lang::Scala, "object M {\n  def go(): Unit = {}\n}\ntrait T\n"), vec!["M:class", "  go:method", "T:interface"]);
        assert_eq!(names(Lang::Zig, "const S = struct {\n    x: i32,\n};\nfn main() void {}\n"), vec!["S:struct", "  x:field", "main:function"]);
        assert_eq!(names(Lang::Html, "<html><body><h1>Hi <b>there</b></h1><div id=\"app\"></div></body></html>"), vec!["body:field", "  h1 Hi there:heading", "  div#app:field"]);
    }

    #[test]
    fn markdown_headings_nest() {
        let src = "# Title\ntext\n## A\n```\n# not a heading\n```\n### A.1\n## B\nSetext\n------\n";
        let s = markdown_symbols(src);
        let got: Vec<(String, u16, usize, usize)> = s.iter().map(|s| (s.name.clone(), s.depth, s.start_line, s.end_line)).collect();
        assert_eq!(
            got,
            vec![("Title".into(), 0, 0, 10), ("A".into(), 1, 2, 6), ("A.1".into(), 2, 6, 6), ("B".into(), 1, 7, 7), ("Setext".into(), 1, 8, 10)]
        );
    }

    #[test]
    fn chain_and_siblings() {
        let src = "struct A;\nimpl A {\n    fn one() {\n        1;\n    }\n    fn two() {}\n}\n";
        let tree = parse(Lang::Rust, src).unwrap();
        let s = tree_symbols(Lang::Rust, &tree, src);
        let chain: Vec<&str> = chain_at(&s, 3).into_iter().map(|i| s[i].name.as_str()).collect();
        assert_eq!(chain, vec!["impl A", "one"]);
        assert_eq!(chain_at(&s, 0).len(), 1);
        let impl_idx = s.iter().position(|x| x.name == "impl A").unwrap();
        assert_eq!(siblings(&s, Some(impl_idx)).len(), 2);
        assert_eq!(container_path(&s, impl_idx + 2), "impl A");
        // Name position: line and column of `two`.
        let two = &s[impl_idx + 2];
        assert_eq!((two.line, two.col), (5, 7));
    }

    #[test]
    fn shift_moves_later_symbols() {
        let mut s = markdown_symbols("# a\n\n# b\n");
        shift(&mut s, 0, 2);
        assert_eq!(s[1].start_line, 4);
        assert_eq!(s[0].start_line, 0);
    }
}
