//! The public API SURFACE gate: the class `cargo-semver-checks` cannot see.
//!
//! `cargo-semver-checks` has NO lint for an inherent method's return type and
//! none for a type alias: a diff that changes ONLY those passes its 202
//! checks, and the release gate calls that "no breaking change". The 0.10.0
//! release declared its eight breaks BY HAND for exactly that reason -- a
//! manual list is a claim, not a proof.
//!
//! This gate proves it instead. It scans the crate's PUBLIC surface -- the
//! signatures a caller can see: a function's parameter and return types, a
//! type alias' target, a public field's type, a variant's type, a
//! re-export -- and compares the working tree against the LAST RELEASE tag
//! (`git describe --tags --abbrev=0`, the same baseline the semver gate
//! uses). Every item that was REMOVED or CHANGED must be named in the
//! CHANGELOG's `<!-- api-breaks ... -->` block; an undeclared break of this
//! class is RED.
//!
//! It does not decide whether a change is breaking -- the declaration
//! channel (the CHANGELOG) is where that is argued, exactly as it is for
//! every other break.
//!
//! WHY NOT A COMMITTED FINGERPRINT: the baseline is the last RELEASE, so
//! the file cannot drift from the published API, and nobody has to remember
//! to refresh an artifact.
//!
//! PROOF: `SNUBBER_API_BASELINE=v0.9.0 cargo test --test api_surface` runs
//! the gate against the tag BEFORE the replay release -- the diff the
//! semver gate called "no breaking change".
//!
//! SKIP: a packaged crate (no `.git`, no tag) has no baseline to compare
//! against -- the test says so and returns. A checkout without tags is the
//! same case.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// One public item: its public path (the key) and its signature (the value).
type Surface = BTreeMap<String, String>;

/// A module of the crate: its public path, the file it lives in, and
/// whether that path is PUBLIC (a private module's items are not the
/// crate's API unless a `pub use` re-exports them).
struct Module {
    path: String,
    file: PathBuf,
    public: bool,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// One module's source: its path, its visibility and its content.
struct Source {
    path: String,
    public: bool,
    content: String,
}

/// The crate's public surface, as the working tree has it.
fn scan_current() -> Surface {
    let mut sources = Vec::new();
    for module in collect_modules() {
        let Ok(src) = std::fs::read_to_string(&module.file) else {
            continue;
        };
        sources.push(Source {
            path: module.path,
            public: module.public,
            content: src,
        });
    }
    scan_side(&sources)
}

/// The same surface as the BASELINE had it.
///
/// The module map comes from the working tree (a module added since the
/// tag simply has no baseline file and shows up as ADDED), and so does the
/// visibility: a module made private since the tag is a break, and the
/// baseline scan still sees its items -- so they show up as REMOVED.
fn scan_baseline(tag: &str) -> Surface {
    let mut sources = Vec::new();
    for module in collect_modules() {
        let Ok(rel) = module.file.strip_prefix(repo_root()) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let Some(src) = git_show(&format!("{tag}:{rel}")) else {
            continue;
        };
        sources.push(Source {
            path: module.path,
            public: module.public,
            content: src,
        });
    }
    scan_side(&sources)
}

/// The surface of one side of the comparison.
///
/// Every module is scanned -- the PRIVATE ones too. A private module
/// holds no API of its own, but it can hold an `impl` block for a
/// PUBLIC type, and those methods are API wherever the block sits.
fn scan_side(sources: &[Source]) -> Surface {
    let types = collect_types(sources);
    let mut surface = Surface::new();
    for source in sources {
        let cleaned = strip_comments(&source.content);
        let lines: Vec<&str> = cleaned.iter().map(String::as_str).collect();
        let mut out = Surface::new();
        scan_file(&source.path, source.public, &lines, &types, &mut out);
        for (key, value) in out {
            surface.insert(key, value);
        }
    }
    surface
}

/// Every type the side declares, and where it lives.
///
/// An INHERENT impl can sit in a different file from its type: the
/// methods of a PUBLIC type are API wherever the `impl` block is, and
/// the path a caller sees is the path of the TYPE -- not of the file
/// that happens to hold the block.
///
/// The privacy of the type decides the rest. The methods of a PRIVATE
/// type are not API at all, so the scanner skips those impl blocks --
/// and it skips them on BOTH sides of the comparison, so a type that
/// moves into a private submodule does not read as a removal.
fn collect_types(sources: &[Source]) -> BTreeMap<String, (String, bool)> {
    let mut types: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for source in sources {
        let cleaned = strip_comments(&source.content);
        for line in cleaned.iter() {
            let Some((declared_pub, name)) = type_declaration(line) else {
                continue;
            };
            let public = declared_pub && source.public;
            match types.get(&name) {
                Some((_, known_public)) => {
                    // The same name in two modules: the PUBLIC one wins,
                    // so a type that is public somewhere is never read
                    // as private.
                    if public && !*known_public {
                        types.insert(name, (source.path.clone(), public));
                    }
                }
                None => {
                    types.insert(name, (source.path.clone(), public));
                }
            }
        }
    }
    types
}

/// A top-level type declaration: its visibility and its name.
///
/// Only column-0 declarations count: a `struct` inside a function body
/// is not a type of the module.
fn type_declaration(line: &str) -> Option<(bool, String)> {
    let mut rest = line;
    let mut declared_pub = false;
    if let Some(tail) = rest.strip_prefix("pub ") {
        declared_pub = true;
        rest = tail;
    } else if let Some(tail) = rest.strip_prefix("pub(crate) ") {
        rest = tail;
    } else if let Some(tail) = rest.strip_prefix("pub(super) ") {
        rest = tail;
    }
    let tail = rest
        .strip_prefix("struct ")
        .or(rest.strip_prefix("enum "))?;
    let name: String = tail
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }
    Some((declared_pub, name))
}

/// Every module of the crate, with its public path and its file.
fn collect_modules() -> Vec<Module> {
    let mut out = Vec::new();
    let root = repo_root();
    walk_module("snubber", &root.join("src").join("lib.rs"), true, &mut out);
    out
}

fn walk_module(path: &str, file: &Path, public: bool, out: &mut Vec<Module>) {
    out.push(Module {
        path: path.to_string(),
        file: file.to_path_buf(),
        public,
    });
    let Ok(src) = std::fs::read_to_string(file) else {
        return;
    };
    let Some(dir) = file.parent() else {
        return;
    };
    for (name, vis) in mod_declarations(&src) {
        // Where the CHILD lives: next to the parent for a `mod.rs` or the
        // crate root, and in the parent's own directory for the
        // `foo.rs` + `foo/` layout Rust 2018 uses.
        let child_dir = match file.file_name().and_then(|n| n.to_str()) {
            Some("mod.rs") | Some("lib.rs") => dir.to_path_buf(),
            Some(other) => dir.join(other.trim_end_matches(".rs")),
            None => dir.to_path_buf(),
        };
        let candidate = child_dir.join(format!("{name}.rs"));
        let child_file = if candidate.exists() {
            candidate
        } else {
            child_dir.join(&name).join("mod.rs")
        };
        if !child_file.exists() {
            continue;
        }
        let child_public = public && vis == "pub";
        walk_module(&format!("{path}::{name}"), &child_file, child_public, out);
    }
}

/// The file modules a file declares. An INLINE module (`mod x {`) is not a
/// file module and is not listed here -- the test modules are inline, and a
/// test module is never public API.
fn mod_declarations(src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim();
        let (rest, vis) = if let Some(rest) = trimmed.strip_prefix("pub mod ") {
            (rest, "pub")
        } else if let Some(rest) = trimmed.strip_prefix("pub(crate) mod ") {
            (rest, "pub(crate)")
        } else if let Some(rest) = trimmed.strip_prefix("pub(super) mod ") {
            (rest, "pub(super)")
        } else if let Some(rest) = trimmed.strip_prefix("mod ") {
            (rest, "private")
        } else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        if !rest[name.len()..].trim_start().starts_with(';') {
            continue;
        }
        out.push((name, vis.to_string()));
    }
    out
}

/// Scan one block of lines for public items.
///
/// `ctx` is the enclosing type or trait (an `impl` or a `trait` block),
/// which is what turns `pub fn attach` into `PoolLane::attach`.
/// `public` is false inside a private inline module: those items are not
/// the crate's API. `in_trait` is true inside a trait, where the methods
/// carry no `pub` but are API all the same.
/// The types the side declares, and where they live.
type Types = BTreeMap<String, (String, bool)>;

/// Scan one module file: the public items it declares.
///
/// The scan is FLAT: an item is a line at column 0, and its extent is the
/// next line that closes it at the same indent. Nothing depends on the
/// ORDER of the items, so a module that is SPLIT into submodules reads
/// exactly like the module it came from -- and the gate compares
/// surfaces, not file layouts.
fn scan_file(path: &str, public: bool, lines: &[&str], types: &Types, out: &mut Surface) {
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("#") {
            index += 1;
            continue;
        }
        // Only a COLUMN-0 line is an item of this module.
        if line.starts_with(' ') || line.starts_with('\t') {
            index += 1;
            continue;
        }

        // A re-export: the path a caller sees.
        if trimmed.starts_with("pub use ") {
            let (statement, next) = collect_statement(lines, index);
            if public {
                record_uses(path, &statement, out);
            }
            index = next;
            continue;
        }

        // An inline module: private in this crate, so its items are not
        // API -- but the scan has to STEP OVER it. A FILE module
        // (`mod x;`) is one line: the file is scanned on its own.
        if (trimmed.starts_with("mod ") || trimmed.starts_with("pub mod "))
            && trimmed.ends_with('{')
        {
            index = block_extent(lines, index) + 1;
            continue;
        }

        // An impl block: the methods belong to the type it names.
        if trimmed.starts_with("impl") {
            let owner = impl_type_name(trimmed);
            let end = block_extent(lines, index);
            let owner_path = match types.get(owner.as_str()) {
                // A PUBLIC type: the methods are API wherever the impl
                // block sits, and the path a caller sees is the path of
                // the TYPE.
                Some((module, true)) => Some(format!("{module}::{owner}")),
                // A PRIVATE type: not API at all -- on both sides of the
                // comparison, so a type that moves into a private
                // submodule does not read as a removal.
                Some((_, false)) => None,
                // A type this scan does not know: the old shape.
                None => Some(format!("{path}::{owner}")),
            };
            let mut cursor = index + 1;
            while cursor < end {
                if is_public_method(lines[cursor]) {
                    let (signature, _) = collect_header(lines, cursor);
                    if let (Some(owner_path), Some((name, value))) =
                        (owner_path.as_ref(), parse_fn(&signature))
                    {
                        out.insert(format!("fn {owner_path}::{name}"), value);
                    }
                }
                cursor += 1;
            }
            index = end + 1;
            continue;
        }

        // A trait: its methods are API too.
        if trimmed.starts_with("pub trait ") || trimmed.starts_with("trait ") {
            let Some(name) = trait_name(trimmed) else {
                index += 1;
                continue;
            };
            let end = block_extent(lines, index);
            if public {
                out.insert(format!("trait {path}::{name}"), String::new());
            }
            let mut cursor = index + 1;
            while cursor < end {
                if lines[cursor].starts_with("    fn ") {
                    let (signature, _) = collect_header(lines, cursor);
                    if let Some((method, value)) = parse_fn(&signature) {
                        out.insert(format!("fn {path}::{name}::{method}"), value);
                    }
                }
                cursor += 1;
            }
            index = end + 1;
            continue;
        }

        // A struct or an enum.
        if trimmed.starts_with("pub struct ") || trimmed.starts_with("pub enum ") {
            if trimmed.ends_with(';') {
                // A UNIT struct: no body, so the fields are on the
                // header line.
                if public {
                    let (name, generics) = parse_struct_header(trimmed);
                    let kind = if trimmed.starts_with("pub enum ") {
                        "enum"
                    } else {
                        "struct"
                    };
                    out.insert(format!("{kind} {path}::{name}"), generics);
                    for (index, value) in parse_tuple_fields(trimmed) {
                        out.insert(format!("field {path}::{name}::{index}"), value);
                    }
                }
                index += 1;
                continue;
            }
            let end = block_extent(lines, index);
            let (block, _) = collect_block(lines, index);
            if public {
                let (name, generics) = parse_struct_header(&block);
                if trimmed.starts_with("pub enum ") {
                    out.insert(format!("enum {path}::{name}"), generics);
                    for (variant, value) in parse_variants(&block) {
                        out.insert(format!("variant {path}::{name}::{variant}"), value);
                    }
                } else {
                    out.insert(format!("struct {path}::{name}"), generics);
                    for (field, value) in parse_public_fields(&block) {
                        out.insert(format!("field {path}::{name}::{field}"), value);
                    }
                }
            }
            index = end + 1;
            continue;
        }

        // A type alias.
        if trimmed.starts_with("pub type ") {
            let (signature, next) = collect_header(lines, index);
            if public {
                if let Some((name, value)) = parse_type_alias(&signature) {
                    out.insert(format!("type {path}::{name}"), value);
                }
            }
            index = next;
            continue;
        }

        // A constant or a static.
        if trimmed.starts_with("pub const ") || trimmed.starts_with("pub static ") {
            let (signature, next) = collect_header(lines, index);
            if public {
                if let Some((name, value)) = parse_const(&signature) {
                    let kind = if trimmed.starts_with("pub const ") {
                        "const"
                    } else {
                        "static"
                    };
                    out.insert(format!("{kind} {path}::{name}"), value);
                }
            }
            index = next;
            continue;
        }

        // A function.
        if is_public_fn(trimmed) {
            let (signature, next) = collect_header(lines, index);
            if public {
                if let Some((name, value)) = parse_fn(&signature) {
                    out.insert(format!("fn {path}::{name}"), value);
                }
            }
            index = next;
            continue;
        }

        index += 1;
    }
}

/// The line that CLOSES the block starting at `start`.
fn block_extent(lines: &[&str], start: usize) -> usize {
    lines[start + 1..]
        .iter()
        .position(|line| *line == "}")
        .map(|at| at + start + 1)
        .unwrap_or_else(|| lines.len().saturating_sub(1))
}

/// Is this line the header of a PUBLIC method (four spaces deep)?
fn is_public_method(line: &str) -> bool {
    line.starts_with("    pub fn ")
        || line.starts_with("    pub async fn ")
        || line.starts_with("    pub const fn ")
        || line.starts_with("    pub unsafe fn ")
        || line.starts_with("    pub extern ")
}

/// Is this line the header of a PUBLIC function?
fn is_public_fn(trimmed: &str) -> bool {
    trimmed.starts_with("pub fn ")
        || trimmed.starts_with("pub async fn ")
        || trimmed.starts_with("pub const fn ")
        || trimmed.starts_with("pub unsafe fn ")
        || trimmed.starts_with("pub extern ")
}

/// Remove the comments from a source file.
///
/// A doc comment that carries a brace ("the map {x}") would throw the
/// brace counting off by one, and the scanner would swallow the next item
/// whole -- a gate that sees a DIFFERENT surface than the caller does.
fn strip_comments(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in src.lines() {
        let mut cleaned = String::new();
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_block {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    in_block = false;
                }
                continue;
            }
            if ch == '/' && chars.peek() == Some(&'/') {
                break;
            }
            if ch == '/' && chars.peek() == Some(&'*') {
                chars.next();
                in_block = true;
                continue;
            }
            cleaned.push(ch);
        }
        out.push(cleaned);
    }
    out
}

/// The type an `impl` block belongs to.
fn impl_type_name(trimmed: &str) -> String {
    let rest = trimmed.trim_start_matches("impl").trim();
    let rest = strip_generics(rest);
    let rest = rest.as_str();
    let rest = match rest.find(" for ") {
        Some(at) => &rest[at + 5..],
        None => rest,
    };
    let rest = match rest.find(" where ") {
        Some(at) => &rest[..at],
        None => rest,
    };
    last_segment(rest)
}

/// The name of a trait declaration.
fn trait_name(trimmed: &str) -> Option<String> {
    let rest = trimmed
        .strip_prefix("pub unsafe trait ")
        .or_else(|| trimmed.strip_prefix("pub trait "))
        .or_else(|| trimmed.strip_prefix("unsafe trait "))
        .or_else(|| trimmed.strip_prefix("trait "))?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn last_segment(text: &str) -> String {
    let text = text.trim().trim_end_matches('{').trim();
    let segment = text.rsplit("::").next().unwrap_or(text).trim();
    let name: String = segment
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        "?".to_string()
    } else {
        name
    }
}

/// Drop a leading generic parameter list (`impl<T> Foo`).
fn strip_generics(text: &str) -> String {
    let text = text.trim_start();
    if !text.starts_with('<') {
        return text.to_string();
    }
    let mut depth = 0i32;
    for (index, ch) in text.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return text[index + 1..].trim_start().to_string();
                }
            }
            _ => {}
        }
    }
    text.to_string()
}

/// The braces a piece of text opens and closes.
///
/// The braces inside a string, a char literal or a comment do NOT count:
/// a `format!("{{")` in a method body would otherwise close the body
/// early, and the scanner would file the items after it under the wrong
/// name -- a gate that reads a surface the caller does not see.
fn brace_delta(text: &str) -> i32 {
    let chars: Vec<char> = text.chars().collect();
    let mut delta = 0i32;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c == '"' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '\'' {
            // A char literal or a LIFETIME.
            match chars.get(i + 1).copied() {
                Some('\\') => {
                    i += 2;
                    while i < chars.len() && chars[i] != '\'' {
                        i += 1;
                    }
                    i += 1;
                }
                Some(_) if chars.get(i + 2) == Some(&'\'') => {
                    i += 3;
                }
                _ => {
                    // A lifetime: the name after the quote.
                    i += 1;
                    while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                        i += 1;
                    }
                }
            }
            continue;
        }
        if c == '{' {
            delta += 1;
        } else if c == '}' {
            delta -= 1;
        }
        i += 1;
    }
    delta
}

/// Collect a whole statement (`pub use x::{A, B};`): the braces are part of
/// the statement, not a body.
fn collect_statement(lines: &[&str], start: usize) -> (String, usize) {
    let mut text = String::new();
    let mut paren = 0i32;
    let mut brace = 0i32;
    let mut index = start;
    while index < lines.len() {
        let line = lines[index];
        for ch in line.chars() {
            match ch {
                '(' | '[' => paren += 1,
                ')' | ']' => paren -= 1,
                '{' => brace += 1,
                '}' => brace -= 1,
                ';' if paren == 0 && brace == 0 => {
                    return (text, index + 1);
                }
                _ => {}
            }
            text.push(ch);
        }
        text.push('\n');
        index += 1;
    }
    (text, index)
}

/// Collect a SIGNATURE HEADER: the text up to the opening brace, and the
/// cursor right after the line that carries it.
///
/// `collect_signature` skips the BODY as well -- which is right for a
/// function, and wrong for a trait or an `impl`: their bodies are what
/// the scanner has to read.
fn collect_header(lines: &[&str], start: usize) -> (String, usize) {
    let mut text = String::new();
    let mut paren = 0i32;
    for (index, line) in lines.iter().enumerate().skip(start) {
        for ch in line.chars() {
            if ch == '(' || ch == '[' {
                paren += 1;
            } else if ch == ')' || ch == ']' {
                paren -= 1;
            } else if ch == '{' && paren == 0 {
                return (text, index + 1);
            }
            text.push(ch);
        }
        text.push('\n');
    }
    (text, start + 1)
}

/// Collect a whole item (a struct, an enum, an unknown block), body
/// included.
fn collect_block(lines: &[&str], start: usize) -> (String, usize) {
    let mut text = String::new();
    let mut brace = 0i32;
    let mut started = false;
    let mut index = start;
    while index < lines.len() {
        let line = lines[index];
        let delta = brace_delta(line);
        if delta > 0 {
            started = true;
        }
        brace += delta;
        text.push_str(line);
        text.push('\n');
        if started && brace <= 0 {
            return (text, index + 1);
        }
        if !started && delta == 0 && line.contains('{') {
            // A block that opens AND closes on this line: it is done.
            return (text, index + 1);
        }
        index += 1;
    }
    (text, index)
}

/// The name and the return type of a function signature.
fn parse_fn(signature: &str) -> Option<(String, String)> {
    let at = signature.find("fn ")?;
    let after = &signature[at + 3..];
    let open = after.find('(')?;
    let name = after[..open].trim().to_string();
    if name.is_empty() {
        return None;
    }
    let close = matching_paren(after, open)?;
    let params = split_top_level(&after[open + 1..close]);
    let params: Vec<String> = params
        .iter()
        .map(|param| {
            let param = param.trim();
            match param.find(':') {
                Some(colon) => normalize(&param[colon + 1..]),
                // A `mut self` is not a caller-visible change: the caller
                // passes the same value either way, and only the
                // implementation sees the binding. Strip the marker, or
                // the scanner would cry wolf on every `mut self` that
                // stops needing the binding.
                None => normalize(param.strip_prefix("mut ").unwrap_or(param)),
            }
        })
        .collect();
    let tail = &after[close + 1..];
    let (before_where, where_clause) = match split_where(tail) {
        Some((before, after)) => (before, after),
        None => (tail, ""),
    };
    let ret = match before_where.find("->") {
        Some(arrow) => normalize(&before_where[arrow + 2..]),
        None => String::new(),
    };
    let clause = if where_clause.is_empty() {
        String::new()
    } else {
        format!(" {}", normalize(where_clause))
    };
    Some((
        name,
        format!("({}) -> {}{}", params.join(", "), ret, clause),
    ))
}

/// Split a `where` clause off a signature.
///
/// The clause belongs to the signature: a changed BOUND (F: Fn(ProcessToken)
/// -> F: Fn(RescuedToken)) breaks the caller just as a changed return type
/// does -- and it is just as invisible to cargo-semver-checks.
fn split_where(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    for (offset, ch) in text.char_indices() {
        match ch {
            // The '>' of the return arrow is NOT a closing bracket: a
            // depth of -1 would hide the where clause of every fn that
            // has a return type.
            '<' | '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
        if depth == 0 && ch == 'w' {
            let word: String = text[offset..].chars().take(5).collect();
            if word == "where" {
                let before = text[..offset].chars().last();
                let after = text[offset + 5..].chars().next();
                if before.map(|c| c.is_whitespace()).unwrap_or(true)
                    && after.map(|c| c.is_whitespace()).unwrap_or(true)
                {
                    return Some((&text[..offset], &text[offset..]));
                }
            }
        }
    }
    None
}

/// The name and the target of a type alias.
fn parse_type_alias(signature: &str) -> Option<(String, String)> {
    let at = signature.find("type ")?;
    let after = &signature[at + 5..];
    let eq = after.find('=')?;
    let name = after[..eq].trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some((name, normalize(&after[eq + 1..])))
}

/// The name and the generic parameters of a struct or an enum.
fn parse_struct_header(block: &str) -> (String, String) {
    let keyword = if block.contains("struct ") {
        "struct "
    } else {
        "enum "
    };
    let Some(at) = block.find(keyword) else {
        return ("?".to_string(), String::new());
    };
    let after = &block[at + keyword.len()..];
    let end = after
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    let name = after[..end].to_string();
    let generics = match after[end..].find('<') {
        Some(generic_at) => {
            let rest = &after[end + generic_at..];
            match matching_angle(rest, 0) {
                Some(close) => normalize(&rest[..=close]),
                None => String::new(),
            }
        }
        None => String::new(),
    };
    (name, generics)
}

/// The public fields of a struct: name and type.
fn parse_public_fields(block: &str) -> Vec<(String, String)> {
    let Some(open) = block.find('{') else {
        return Vec::new();
    };
    let Some(close) = block.rfind('}') else {
        return Vec::new();
    };
    let body = &block[open + 1..close];
    let mut out = Vec::new();
    for part in split_top_level(body) {
        let part = part.trim();
        let Some(rest) = part.strip_prefix("pub ") else {
            continue;
        };
        let Some(colon) = rest.find(':') else {
            continue;
        };
        let name = rest[..colon].trim().to_string();
        if name.is_empty() {
            continue;
        }
        out.push((name, normalize(&rest[colon + 1..])));
    }
    out
}

/// The fields of a tuple struct: index and type.
fn parse_tuple_fields(header: &str) -> Vec<(String, String)> {
    let Some(open) = header.find('(') else {
        return Vec::new();
    };
    let Some(close) = header.rfind(')') else {
        return Vec::new();
    };
    let body = &header[open + 1..close];
    let mut out = Vec::new();
    for (index, part) in split_top_level(body).iter().enumerate() {
        let part = part.trim();
        let value = match part.find(':') {
            Some(colon) => normalize(&part[colon + 1..]),
            None => normalize(part),
        };
        out.push((index.to_string(), value));
    }
    out
}

/// The variants of an enum: name and type.
fn parse_variants(block: &str) -> Vec<(String, String)> {
    let Some(open) = block.find('{') else {
        return Vec::new();
    };
    let Some(close) = block.rfind('}') else {
        return Vec::new();
    };
    let body = &block[open + 1..close];
    let mut out = Vec::new();
    for part in split_top_level(body) {
        let part = part.trim();
        if part.is_empty() || part.starts_with('#') {
            continue;
        }
        let end = part
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(part.len());
        let name = part[..end].to_string();
        if name.is_empty() {
            continue;
        }
        let value = normalize(part[end..].trim_start_matches('(').trim_end_matches(')'));
        out.push((name, value));
    }
    out
}

/// The name and the type of a constant or a static.
fn parse_const(signature: &str) -> Option<(String, String)> {
    let keyword = if signature.contains("const ") {
        "const "
    } else {
        "static "
    };
    let at = signature.find(keyword)? + keyword.len();
    let after = &signature[at..];
    let colon = after.find(':')?;
    let eq = after.find('=')?;
    if eq < colon {
        return None;
    }
    let name = after[..colon].trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some((name, normalize(&after[colon + 1..eq])))
}

/// Record the re-exports: the paths a caller sees at this module.
fn record_uses(module: &str, statement: &str, out: &mut Surface) {
    let body = statement
        .trim()
        .trim_start_matches("pub use ")
        .trim()
        .trim_end_matches(';')
        .trim();
    let Some(brace) = body.find('{') else {
        let name = last_segment(body);
        out.insert(format!("use {module}::{name}"), normalize(body));
        return;
    };
    let source = body[..brace].trim().trim_end_matches("::").trim();
    let close = body.rfind('}').unwrap_or(body.len());
    for name in body[brace + 1..close].split(',') {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        out.insert(format!("use {module}::{name}"), format!("{source}::{name}"));
    }
}

/// Collapse whitespace: the same signature must always render the same.
fn normalize(text: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(ch);
    }
    out.trim().to_string()
}

/// Split on the commas that are not inside brackets.
fn split_top_level(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for ch in text.chars() {
        match ch {
            '(' | '[' | '{' | '<' => {
                depth += 1;
                current.push(ch);
            }
            ')' | ']' | '}' | '>' => {
                depth -= 1;
                current.push(ch);
            }
            ',' if depth == 0 => {
                out.push(current.clone());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

/// The index of the ')' matching the '(' at `open`.
fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (index, ch) in text.char_indices().skip(open) {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The index of the '>' matching the '<' at `open`.
fn matching_angle(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (index, ch) in text.char_indices().skip(open) {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The baseline of the comparison: the latest release tag.
///
/// The baseline can be pinned (`SNUBBER_API_BASELINE`): the proof that the
/// gate SEES the class cargo-semver-checks cannot runs against the tag
/// BEFORE the release that introduced the breaks.
fn latest_tag() -> Option<String> {
    if let Ok(pinned) = std::env::var("SNUBBER_API_BASELINE") {
        let pinned = pinned.trim().to_string();
        if !pinned.is_empty() {
            return Some(pinned);
        }
    }
    let out = Command::new("git")
        .args(["describe", "--tags", "--abbrev=0"])
        .current_dir(repo_root())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tag = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if tag.is_empty() {
        None
    } else {
        Some(tag)
    }
}

/// One file of a revision, read through git.
fn git_show(spec: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["show", spec])
        .current_dir(repo_root())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

/// The wire-sized CONSTANTS are a fourth class the surface gate could not
/// see.
///
/// `parse_const` records a constant NAME and TYPE, never its VALUE -- so
/// `SNAPSHOT_LEN: usize = 512` -> `= 544` looks untouched to the scan. But
/// the frame size IS the wire: `encode()` returns `[u8; SNAPSHOT_LEN]`, the
/// app persists exactly that many bytes, and the crate example re-reads the
/// file into `[u8; SNAPSHOT_LEN]`. Measured 2026-12-09: the frame was grown
/// from 512 B to 544 B (the four live delivery counters inserted before
/// the node label)
/// and this gate stayed GREEN -- a silent wire break, in the very gate whose
/// job is to make a break DECLARED.
///
/// This test closes the class: every wire-sized constant is compared
/// against the baseline TAG, and a change the CHANGELOG api-breaks block
/// does not name is RED.
#[test]
fn the_wire_sized_constants_are_declared_when_they_change() {
    let Some(tag) = latest_tag() else {
        eprintln!(
            "SKIP: no release tag reachable -- a packaged crate has no baseline to \
             compare against. The gate runs in a checkout with tags (CI: \
             fetch-depth: 0)."
        );
        return;
    };

    let mut checked = 0usize;
    for (name, rel) in WIRE_SIZED_CONSTANTS {
        let Ok(current_src) = std::fs::read_to_string(repo_root().join(rel)) else {
            continue;
        };
        let Some(current) = const_value(&current_src, name) else {
            continue;
        };
        let Some(baseline_src) = git_show(&format!("{tag}:{rel}")) else {
            continue;
        };
        let Some(baseline) = const_value(&baseline_src, name) else {
            // The constant is new or moved: the surface gate owns the
            // removal, this one owns the VALUE.
            continue;
        };
        checked += 1;
        if baseline == current {
            continue;
        }
        let declared = declared_breaks();
        assert!(
            declared.iter().any(|item| item.contains(name)),
            "TRIPWIRE FIRED: the wire-sized constant `{name}` changed from {baseline} to \
             {current} since {tag}, and the change is not declared in the CHANGELOG \
             api-breaks block. A constant VALUE is the wire: `encode()` returns \
             `[u8; {name}]`, so the change breaks every app that persisted the \
             old frame (the size is in the type -- the old bytes do not even fit \
             the new decoder). Declare it like any other break."
        );
    }
    assert!(
        checked >= 8,
        "only {checked} wire-sized constants were compared -- the list or the \
         baseline scan broke, and a green result here means nothing"
    );
}

/// The literal value of a public constant, as the source spells it.
fn const_value(src: &str, name: &str) -> Option<String> {
    for line in src.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("pub const ") {
            continue;
        }
        let rest = trimmed.trim_start_matches("pub const ");
        let Some((ident, tail)) = rest.split_once(':') else {
            continue;
        };
        if ident.trim() != name {
            continue;
        }
        let Some((_, value)) = tail.split_once('=') else {
            continue;
        };
        return Some(value.trim().trim_end_matches(';').trim().to_string());
    }
    None
}

/// The constants that ARE a wire contract: their VALUE is the format, and
/// the surface scanner records only their type.
const WIRE_SIZED_CONSTANTS: &[(&str, &str)] = &[
    // The 512 B cold snapshot frame.
    ("SNAPSHOT_LEN", "src/diagnostics.rs"),
    ("SNAPSHOT_VERSION", "src/diagnostics.rs"),
    ("SNAPSHOT_CRC_RANGE", "src/diagnostics.rs"),
    ("SNAPSHOT_TAPE_CAP", "src/diagnostics.rs"),
    ("SNAPSHOT_TAPE_OFFSET", "src/diagnostics.rs"),
    ("SNAPSHOT_LABEL_OFFSET", "src/diagnostics.rs"),
    // The token wire.
    ("TOKEN_PAYLOAD_LEN", "src/drain.rs"),
    ("TOKEN_DATA_LEN", "src/drain.rs"),
    ("TOKEN_CRC_OFFSET", "src/drain.rs"),
    ("TOKEN_FRAME_AUTH_LEN", "src/drain.rs"),
    ("TOKEN_BODY_AUTH_LEN", "src/drain.rs"),
    ("TOKEN_MAGIC", "src/drain.rs"),
    ("TOKEN_MAGIC_AUTH", "src/drain.rs"),
    // The replay window.
    ("SETTLED_RING_MAX", "src/drain.rs"),
];

/// The declared breaks of the CHANGELOG: the api-breaks block of the
/// section under development (the topmost one) and of the section the
/// manifest names.
fn declared_breaks() -> Vec<String> {
    let Ok(changelog) = std::fs::read_to_string(repo_root().join("CHANGELOG.md")) else {
        return Vec::new();
    };
    let version = std::fs::read_to_string(repo_root().join("Cargo.toml"))
        .ok()
        .and_then(|manifest| {
            manifest.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("version = \"")
                    .map(|value| value.trim_end_matches('"').to_string())
            })
        })
        .unwrap_or_default();

    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;
    let mut in_block = false;
    for line in changelog.lines() {
        if let Some(header) = line.strip_prefix("## ") {
            if let Some(section) = current.take() {
                sections.push(section);
            }
            current = Some((header.trim().to_string(), Vec::new()));
            in_block = false;
            continue;
        }
        let Some((_, items)) = current.as_mut() else {
            continue;
        };
        let trimmed = line.trim();
        if in_block {
            if trimmed.starts_with("-->") {
                in_block = false;
                continue;
            }
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                items.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed.starts_with("<!--") && trimmed.contains("api-breaks") {
            in_block = true;
        }
    }
    if let Some(section) = current.take() {
        sections.push(section);
    }

    let top = sections
        .first()
        .map(|(header, _)| header.clone())
        .unwrap_or_default();
    let mut names: BTreeSet<String> = BTreeSet::new();
    for (header, items) in &sections {
        let is_top = *header == top;
        let is_version = !version.is_empty() && header.starts_with(version.as_str());
        if is_top || is_version {
            names.extend(items.iter().cloned());
        }
    }
    names.into_iter().collect()
}

/// The public surface must not break without a declaration.
///
/// The class this catches is the one `cargo-semver-checks` cannot see: a
/// changed RETURN TYPE, a changed type alias target, a changed public
/// field type. The 0.10.0 release declared eight such breaks by hand --
/// this gate makes the declaration a CHECK, not a promise.
#[test]
fn the_public_surface_break_since_the_last_release_is_declared() {
    let Some(tag) = latest_tag() else {
        eprintln!(
            "SKIP: no release tag reachable -- a packaged crate has no baseline to \
             compare against. The gate runs in a checkout with tags (CI: \
             fetch-depth: 0)."
        );
        return;
    };

    let current = scan_current();
    let baseline = scan_baseline(&tag);

    let mut removed: Vec<String> = Vec::new();
    let mut modified: Vec<String> = Vec::new();
    for (key, value) in &current {
        if let Some(old) = baseline.get(key) {
            if old != value {
                modified.push(format!("{key}: {old}  ->  {value}"));
            }
        }
    }
    for key in baseline.keys() {
        if !current.contains_key(key) {
            removed.push(key.clone());
        }
    }

    if removed.is_empty() && modified.is_empty() {
        return;
    }

    // The receipt: what the gate saw. A gate that says "nothing broke" and
    // a gate that says "nothing changed" must look different in the log.
    eprintln!(
        "[API SURFACE] {tag} -> HEAD: {} removed, {} changed",
        removed.len(),
        modified.len()
    );
    for item in removed.iter().chain(modified.iter()) {
        eprintln!("[API SURFACE]   {item}");
    }
    let declared = declared_breaks();
    let mut undeclared: Vec<String> = Vec::new();
    for item in removed.iter().chain(modified.iter()) {
        let covered = declared.iter().any(|name| item.contains(name.as_str()));
        if !covered {
            undeclared.push(item.clone());
        }
    }

    assert!(
        undeclared.is_empty(),
        "TRIPWIRE FIRED: the public surface broke since {tag} and the break is NOT \
         declared in the CHANGELOG's api-breaks block:\n{}\n\nThe class this \
         catches is the one cargo-semver-checks cannot see (a changed return type, \
         a changed type alias target, a changed public field type). Declare each \
         item in the api-breaks block of the section under development, or teach \
         the scanner why it is not a break.",
        undeclared.join("\n")
    );
}

/// The scanner must SEE the class the semver gate cannot.
///
/// A changed return type, a changed alias target and a changed public
/// field type are exactly what `cargo-semver-checks` has no lint for. If
/// the scanner missed them, the gate above would be green for the wrong
/// reason -- so the scanner is pinned against synthetic sources that
/// change ONE thing at a time.
#[test]
fn the_scanner_sees_the_class_the_semver_gate_cannot() {
    let before = [
        "pub struct Holder {",
        "    pub value: u32,",
        "}",
        "impl Holder {",
        "    pub fn get(&self, scale: u32) -> u32 {",
        "        self.value",
        "    }",
        "}",
        "pub type Alias = u32;",
    ]
    .join("\n");
    let after = [
        "pub struct Holder {",
        "    pub value: u64,",
        "}",
        "impl Holder {",
        "    pub fn get(&self, scale: u32) -> u64 {",
        "        self.value as u64",
        "    }",
        "}",
        "pub type Alias = u64;",
    ]
    .join("\n");

    let first = scan_text("demo", &before);
    let second = scan_text("demo", &after);
    for key in [
        "field demo::Holder::value",
        "fn demo::Holder::get",
        "type demo::Alias",
    ] {
        let old = first
            .get(key)
            .unwrap_or_else(|| panic!("the scanner does not see {key}"));
        let new = second
            .get(key)
            .unwrap_or_else(|| panic!("the scanner does not see {key} after the change"));
        assert!(
            old != new,
            "TRIPWIRE FIRED: the scanner cannot see a change of {key} -- this is \
             the class the release gate must catch, and a scanner that misses it \
             gates nothing."
        );
    }

    // And a parameter NAME is not a break: renaming one must not move the
    // signature.
    let renamed = before.replace("scale: u32", "factor: u32");
    let third = scan_text("demo", &renamed);
    assert_eq!(
        first.get("fn demo::Holder::get"),
        third.get("fn demo::Holder::get"),
        "a parameter NAME is not a break -- a scanner that flags it cries wolf"
    );
}

/// Scan a snippet: the scanner's own entry point for a synthetic source.
fn scan_text(module: &str, text: &str) -> Surface {
    let cleaned = strip_comments(text);
    let lines: Vec<&str> = cleaned.iter().map(String::as_str).collect();
    let mut out = Surface::new();
    scan_file(module, true, &lines, &BTreeMap::new(), &mut out);
    out
}

/// The scanner must SEE the surface: a scanner that finds nothing is a
/// gate that gates nothing.

#[test]
fn the_surface_scanner_finds_the_public_items() {
    let surface = scan_current();
    assert!(
        surface.len() > 500,
        "TRIPWIRE FIRED: the scanner found only {} public items -- it is not seeing \
         the crate's surface, and the gate above would be green for the wrong \
         reason",
        surface.len()
    );
    for expected in [
        "fn snubber::supervisor::PipeDrain::take_armed",
        "type snubber::supervisor::TokenRollback",
        "field snubber::pool::lane::PoolReap::token",
        "use snubber::PipeDrain",
    ] {
        assert!(
            surface.contains_key(expected),
            "TRIPWIRE FIRED: the scanner does not see `{expected}` -- the surface it \
             compares is not the surface a caller sees."
        );
    }
}

/// The scanner must not be fooled by a parameter NAME: renaming one is not
/// a break, and a scanner that flags it is a gate that cries wolf.
#[test]
fn the_surface_scanner_ignores_parameter_names() {
    let surface = scan_current();
    let take = surface
        .get("fn snubber::supervisor::PipeDrain::take_armed")
        .expect("the item exists");
    assert!(
        take.contains("Option<RescuedToken>"),
        "the return type must be in the signature: {take}"
    );
    let attach = surface
        .get("fn snubber::pool::lane::PoolLane::attach")
        .expect("the item exists");
    assert!(
        attach.contains("u32") && attach.contains("PipeDrain"),
        "the parameter TYPES must be in the signature: {attach}"
    );
    assert!(
        !attach.contains("pid") && !attach.contains("drain"),
        "a parameter NAME is not a break: {attach}"
    );
}
