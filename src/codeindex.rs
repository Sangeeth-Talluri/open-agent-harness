//! Built-in code-repository intelligence: a tree-sitter index of
//! the repository the agent is working in — symbol definitions,
//! references/call sites, imports, file dependencies, and the
//! HTTP surface (routes + outbound client calls) — extracted
//! with no third-party tool to configure, refreshed incrementally
//! by content hash, and exposed to the agent as the `code_map`,
//! `code_search`, and `code_deps` tools (plus the `oah code`
//! CLI). Design and honest limits: docs/CODE-INDEX.md.
//!
//! The index is its own store (one JSON file per repo root under
//! the data dir), deliberately NOT part of the Agent Graph: graph
//! nodes are run-provenance records guarded by invariants, while
//! index entries are derived, high-volume, rebuildable cache
//! data — thousands of symbol nodes would swamp the provenance
//! graph and its checks. The two stores answer different
//! questions and stay separate on purpose.

pub mod extract;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::paths;

// ============================ types ============================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    Java,
}

impl Lang {
    pub fn from_path(path: &Path) -> Option<Lang> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "rs" => Lang::Rust,
            "py" | "pyi" => Lang::Python,
            "js" | "mjs" | "cjs" | "jsx" => Lang::JavaScript,
            "ts" | "mts" | "cts" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "go" => Lang::Go,
            "java" => Lang::Java,
            _ => return None,
        })
    }
    pub fn label(&self) -> &'static str {
        match self {
            Lang::Rust => "rust",
            Lang::Python => "python",
            Lang::JavaScript => "javascript",
            Lang::TypeScript => "typescript",
            Lang::Tsx => "tsx",
            Lang::Go => "go",
            Lang::Java => "java",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolKind {
    Function,
    Method,
    Type,
    Constant,
    Module,
}

impl SymbolKind {
    pub fn label(&self) -> &'static str {
        match self {
            SymbolKind::Function => "fn",
            SymbolKind::Method => "method",
            SymbolKind::Type => "type",
            SymbolKind::Constant => "const",
            SymbolKind::Module => "mod",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolDef {
    pub name: String,
    pub kind: SymbolKind,
    pub line: u32,
    /// First source line of the definition, collapsed + capped.
    pub signature: String,
    /// Enclosing definition (impl type, class, module), if any.
    pub container: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefSite {
    pub name: String,
    pub line: u32,
    /// Enclosing definition the reference occurs in, if any.
    pub container: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Import {
    /// As written in the source.
    pub raw: String,
    /// Repo-relative file (or, for Go, directory ending in `/`)
    /// the import resolved to; `None` = external / unresolved.
    pub resolved: Option<String>,
    pub line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HttpKind {
    Route,
    ClientCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpSite {
    pub kind: HttpKind,
    /// Upper-case HTTP method when the shape names one.
    pub method: Option<String>,
    /// Route path or URL literal; `<dynamic>` when not a literal.
    pub target: String,
    pub line: u32,
    pub container: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    /// Repo-relative path, forward slashes.
    pub path: String,
    pub lang: Lang,
    /// sha256 hex of the file bytes at index time.
    pub hash: String,
    pub defs: Vec<SymbolDef>,
    pub refs: Vec<RefSite>,
    pub imports: Vec<Import>,
    pub http: Vec<HttpSite>,
    /// Declared package (Java / Go), used by import resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeIndex {
    pub version: u32,
    /// Canonical absolute path of the repo root.
    pub repo_root: String,
    pub files: Vec<FileEntry>,
}

pub const INDEX_VERSION: u32 = 1;

impl CodeIndex {
    pub fn total_symbols(&self) -> usize {
        self.files.iter().map(|f| f.defs.len()).sum()
    }
    pub fn file(&self, rel: &str) -> Option<&FileEntry> {
        self.files.iter().find(|f| f.path == rel)
    }
    /// A derived, query-ready view (name → definitions, resolved
    /// call edges). Built once per load; cheap maps over the
    /// stored entries.
    pub fn view(self: &std::sync::Arc<Self>) -> IndexView {
        IndexView::build(self.clone())
    }
}

// ============================ settings ============================

#[derive(Debug, Clone)]
pub struct CodeSettings {
    pub enabled: bool,
    pub max_files: usize,
    pub max_file_bytes: u64,
    pub map_max_chars: usize,
}

impl Default for CodeSettings {
    fn default() -> Self {
        CodeSettings {
            enabled: true,
            max_files: 5_000,
            max_file_bytes: 1_048_576,
            map_max_chars: 8_000,
        }
    }
}

// ============================ store ============================

/// Directory holding one index file per repository.
pub fn store_dir() -> Result<PathBuf> {
    let base = paths::data_dir().context("no data directory available")?;
    Ok(base.join("oah").join("code-index"))
}

fn store_path(root: &Path) -> Result<PathBuf> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let key = hex::encode(&hasher.finalize()[..16]);
    Ok(store_dir()?.join(format!("{key}.json")))
}

pub fn load(root: &Path) -> Result<Option<CodeIndex>> {
    let path = store_path(root)?;
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading code index {}", path.display()))?;
    let index: CodeIndex = serde_json::from_str(&text)
        .with_context(|| format!("parsing code index {}", path.display()))?;
    if index.version != INDEX_VERSION {
        return Ok(None);
    }
    Ok(Some(index))
}

pub fn save(index: &CodeIndex) -> Result<()> {
    let path = store_path(Path::new(&index.repo_root))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string(index)?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

// ============================ walking ============================

const SKIP_DIRS: [&str; 14] = [
    ".git",
    "target",
    "node_modules",
    "vendor",
    "dist",
    "build",
    "out",
    ".venv",
    "venv",
    "__pycache__",
    ".next",
    ".idea",
    ".gradle",
    "coverage",
];

/// Candidate source files (repo-relative, forward slashes,
/// sorted). In a Git work tree this is `git ls-files` — tracked
/// plus untracked-but-not-ignored, so .gitignore is honored
/// exactly. Outside Git, a plain walk with a built-in skip list.
pub fn list_source_files(root: &Path) -> Vec<String> {
    if root.join(".git").exists() {
        if let Some(files) = git_ls_files(root) {
            return files;
        }
    }
    let mut out = Vec::new();
    walk_dir(root, root, &mut out);
    out.sort();
    out
}

fn git_ls_files(root: &Path) -> Option<Vec<String>> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut files: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter_map(|chunk| {
            if chunk.is_empty() {
                return None;
            }
            let s = String::from_utf8_lossy(chunk).to_string();
            let p = Path::new(&s);
            if Lang::from_path(p).is_some() {
                Some(s.replace('\\', "/"))
            } else {
                None
            }
        })
        .collect();
    files.sort();
    Some(files)
}

fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if SKIP_DIRS.contains(&name.as_str()) || name.starts_with('.') && name != "." {
                continue;
            }
            walk_dir(root, &path, out);
        } else if Lang::from_path(&path).is_some() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

// ============================ refresh ============================

#[derive(Debug, Default, Clone)]
pub struct RefreshReport {
    pub parsed: usize,
    pub reused: usize,
    pub removed: usize,
    pub skipped_large: usize,
    /// Candidate files beyond the cap were not indexed.
    pub truncated: bool,
    pub total_files: usize,
    pub total_symbols: usize,
}

/// Build or incrementally refresh the index for `root`: re-parse
/// only files whose content hash changed, drop deleted files,
/// then re-resolve every import against the current file set
/// (cheap string work, no parsing — so a newly added target file
/// fixes up old imports without a re-parse).
pub fn refresh(root: &Path, settings: &CodeSettings) -> Result<(CodeIndex, RefreshReport)> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root_str = canonical.to_string_lossy().to_string();

    let old = load(root).ok().flatten().unwrap_or(CodeIndex {
        version: INDEX_VERSION,
        repo_root: root_str.clone(),
        files: Vec::new(),
    });
    let mut old_by_path: HashMap<String, FileEntry> =
        old.files.into_iter().map(|f| (f.path.clone(), f)).collect();

    let mut candidates = list_source_files(&canonical);
    let mut report = RefreshReport::default();
    if candidates.len() > settings.max_files {
        candidates.truncate(settings.max_files);
        report.truncated = true;
    }

    let mut files: Vec<FileEntry> = Vec::new();
    for rel in &candidates {
        let abs = canonical.join(rel);
        let meta = match std::fs::metadata(&abs) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.len() > settings.max_file_bytes {
            report.skipped_large += 1;
            continue;
        }
        let bytes = match std::fs::read(&abs) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let hash = hex::encode(hasher.finalize());
        if let Some(existing) = old_by_path.remove(rel) {
            if existing.hash == hash {
                report.reused += 1;
                files.push(existing);
                continue;
            }
        }
        let lang = match Lang::from_path(Path::new(rel)) {
            Some(l) => l,
            None => continue,
        };
        let facts = extract::extract(lang, &bytes);
        report.parsed += 1;
        files.push(FileEntry {
            path: rel.clone(),
            lang,
            hash,
            defs: facts.defs,
            refs: facts.refs,
            imports: facts
                .imports
                .into_iter()
                .map(|i| Import {
                    raw: i.raw,
                    resolved: None,
                    line: i.line,
                })
                .collect(),
            http: facts.http,
            package: facts.package,
        });
    }
    report.removed = old_by_path.len();
    files.sort_by(|a, b| a.path.cmp(&b.path));

    let mut index = CodeIndex {
        version: INDEX_VERSION,
        repo_root: root_str,
        files,
    };
    resolve_imports(&mut index);
    report.total_files = index.files.len();
    report.total_symbols = index.total_symbols();
    save(&index)?;
    Ok((index, report))
}

// ============================ resolution ============================

/// Fill in `Import.resolved` for every file, against the current
/// file set. Name-based, per language:
/// - Rust: `crate::a::b` / `super::` / `self::` module paths map
///   to files under the crate's `src/` (or the importing file's
///   own directory chain); bare external crates stay unresolved.
/// - Python: dotted module paths (incl. relative dots) map to
///   `a/b.py` or `a/b/__init__.py`.
/// - JS/TS: relative specifiers only, with extension and
///   `/index.*` probing; bare specifiers are packages.
/// - Go: an import path under the go.mod module maps to its
///   directory (stored with a trailing `/`); stdlib stays out.
/// - Java: `a.b.C` resolves to the file declaring package `a.b`
///   named `C.java`.
fn resolve_imports(index: &mut CodeIndex) {
    let file_set: HashSet<String> = index.files.iter().map(|f| f.path.clone()).collect();
    let go_module = read_go_module(&index.repo_root);
    let java_by_package_file: HashMap<(String, String), String> = index
        .files
        .iter()
        .filter(|f| f.lang == Lang::Java)
        .filter_map(|f| {
            let pkg = f.package.clone()?;
            let base = f.path.rsplit('/').next()?.to_string();
            Some(((pkg, base), f.path.clone()))
        })
        .collect();

    for i in 0..index.files.len() {
        let (lang, from) = {
            let f = &index.files[i];
            (f.lang, f.path.clone())
        };
        for imp in &mut index.files[i].imports {
            imp.resolved = match lang {
                Lang::Rust => resolve_rust_import(&imp.raw, &from, &file_set),
                Lang::Python => resolve_python_import(&imp.raw, &from, &file_set),
                Lang::JavaScript | Lang::TypeScript | Lang::Tsx => {
                    resolve_js_import(&imp.raw, &from, &file_set)
                }
                Lang::Go => resolve_go_import(&imp.raw, go_module.as_deref(), &file_set),
                Lang::Java => {
                    let raw = imp.raw.trim_end_matches(".*").to_string();
                    let (pkg, class) = match raw.rsplit_once('.') {
                        Some((p, c)) => (p.to_string(), format!("{c}.java")),
                        None => continue,
                    };
                    java_by_package_file.get(&(pkg, class)).cloned()
                }
            };
        }
    }
}

fn resolve_rust_import(raw: &str, from: &str, file_set: &HashSet<String>) -> Option<String> {
    // A use tree may name several paths (`a::{b, c}`); resolution
    // works on the longest plain prefix before any `{`.
    let head = raw
        .split('{')
        .next()
        .unwrap_or("")
        .trim_end_matches(':')
        .trim_end_matches("::");
    let segs: Vec<&str> = head.split("::").filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    let mut bases: Vec<Vec<String>> = Vec::new();
    match segs[0] {
        "crate" => {
            let rest: Vec<String> = segs[1..].iter().map(|s| s.to_string()).collect();
            // Crate root candidates: <repo>/src, plus every
            // ancestor directory of the importing file (covers
            // src/bin, tests/, benches/ crate roots).
            let mut dirs: Vec<String> = vec!["src".to_string()];
            let mut acc = String::new();
            for part in from.split('/').take(from.split('/').count() - 1) {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(part);
                dirs.push(acc.clone());
            }
            for d in dirs {
                let mut v = vec![d];
                v.extend(rest.iter().cloned());
                bases.push(v);
            }
        }
        "super" | "self" => {
            // Module path of the importing file, relative: drop
            // the file name, then walk up for each `super`.
            let mut parts: Vec<String> = from.split('/').map(|s| s.to_string()).collect();
            parts.pop(); // file name
            if parts.last().map(|s| s.as_str()) == Some("mod") {
                parts.pop();
            }
            let mut idx = 0;
            while idx < segs.len() && (segs[idx] == "super" || segs[idx] == "self") {
                if segs[idx] == "super" {
                    parts.pop();
                }
                idx += 1;
            }
            let mut v = parts;
            v.extend(segs[idx..].iter().map(|s| s.to_string()));
            bases.push(v);
        }
        _ => return None, // external crate
    }
    for base in &bases {
        // Try the longest module path first, then shorter
        // prefixes (the last segment may be an item, not a file).
        for k in (1..=base.len()).rev() {
            let joined = base[..k].join("/");
            for cand in [format!("{joined}.rs"), format!("{joined}/mod.rs")] {
                if file_set.contains(&cand) {
                    return Some(cand);
                }
            }
        }
        // The path may name an item declared in the crate root
        // module itself (`crate::helper` defined in src/lib.rs).
        let dir = &base[0];
        for cand in [format!("{dir}/lib.rs"), format!("{dir}/main.rs")] {
            if file_set.contains(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

fn resolve_python_import(raw: &str, from: &str, file_set: &HashSet<String>) -> Option<String> {
    let mut parts: Vec<String>;
    if raw.starts_with('.') {
        let dots = raw.chars().take_while(|c| *c == '.').count();
        let mut dir: Vec<String> = from.split('/').map(|s| s.to_string()).collect();
        dir.pop(); // file name
        for _ in 1..dots {
            dir.pop();
        }
        parts = dir;
        let rest = raw.trim_start_matches('.');
        if !rest.is_empty() {
            parts.extend(rest.split('.').map(|s| s.to_string()));
        }
    } else {
        parts = raw.split('.').map(|s| s.to_string()).collect();
    }
    if parts.is_empty() {
        return None;
    }
    for k in (1..=parts.len()).rev() {
        let joined = parts[..k].join("/");
        for cand in [format!("{joined}.py"), format!("{joined}/__init__.py")] {
            if file_set.contains(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

fn resolve_js_import(raw: &str, from: &str, file_set: &HashSet<String>) -> Option<String> {
    if !raw.starts_with('.') {
        return None; // bare specifier = package
    }
    let mut parts: Vec<String> = from.split('/').map(|s| s.to_string()).collect();
    parts.pop(); // file name
    for seg in raw.split('/') {
        match seg {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s.to_string()),
        }
    }
    let joined = parts.join("/");
    const EXTS: [&str; 7] = ["ts", "tsx", "js", "jsx", "mts", "mjs", "json"];
    if file_set.contains(&joined) {
        return Some(joined);
    }
    for ext in EXTS {
        let cand = format!("{joined}.{ext}");
        if file_set.contains(&cand) {
            return Some(cand);
        }
    }
    for ext in EXTS {
        let cand = format!("{joined}/index.{ext}");
        if file_set.contains(&cand) {
            return Some(cand);
        }
    }
    None
}

fn read_go_module(root: &str) -> Option<String> {
    let text = std::fs::read_to_string(Path::new(root).join("go.mod")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("module ") {
            return Some(rest.trim().to_string());
        }
    }
    None
}

fn resolve_go_import(
    raw: &str,
    module: Option<&str>,
    file_set: &HashSet<String>,
) -> Option<String> {
    let module = module?;
    let rel = raw.strip_prefix(module)?.trim_start_matches('/');
    let dir = if rel.is_empty() {
        String::new()
    } else {
        format!("{rel}/")
    };
    // The import resolves if any indexed file lives in that dir.
    if file_set
        .iter()
        .any(|f| dir.is_empty() || f.starts_with(&dir))
    {
        Some(dir)
    } else {
        None
    }
}

// ============================ derived view ============================

/// A definition's location in the index.
#[derive(Debug, Clone)]
pub struct DefLoc {
    pub file: String,
    pub def_index: usize,
}

/// Query-ready derived data over a [`CodeIndex`].
pub struct IndexView {
    pub index: std::sync::Arc<CodeIndex>,
    defs_by_name: HashMap<String, Vec<DefLoc>>,
    file_index: HashMap<String, usize>,
}

impl IndexView {
    pub fn build(index: std::sync::Arc<CodeIndex>) -> IndexView {
        let mut defs_by_name: HashMap<String, Vec<DefLoc>> = HashMap::new();
        let mut file_index = HashMap::new();
        for (fi, f) in index.files.iter().enumerate() {
            file_index.insert(f.path.clone(), fi);
            for (di, d) in f.defs.iter().enumerate() {
                defs_by_name
                    .entry(d.name.clone())
                    .or_default()
                    .push(DefLoc {
                        file: f.path.clone(),
                        def_index: di,
                    });
            }
        }
        IndexView {
            index,
            defs_by_name,
            file_index,
        }
    }

    pub fn defs_of(&self, name: &str) -> Vec<(&FileEntry, &SymbolDef)> {
        match self.defs_by_name.get(name) {
            Some(locs) => locs
                .iter()
                .filter_map(|loc| {
                    let f = self.index.file(&loc.file)?;
                    Some((f, &f.defs[loc.def_index]))
                })
                .collect(),
            None => Vec::new(),
        }
    }

    /// Resolve one reference site to the definitions it most
    /// likely means, in tiers: (1) a definition in the same
    /// file; (2) definitions in files the referencing file
    /// imports; (3) the name's definitions when they live in
    /// exactly one file in the repo (unambiguous). A name
    /// defined in several files with no import to pin it is
    /// honestly unresolvable without type information, and
    /// resolves to nothing — the alternative (crediting every
    /// candidate file) floods dependency answers with false
    /// edges for common method names like `new` or `default`.
    pub fn resolve_ref(&self, from: &FileEntry, name: &str) -> Vec<DefLoc> {
        let all = match self.defs_by_name.get(name) {
            Some(v) => v,
            None => return Vec::new(),
        };
        let same: Vec<DefLoc> = all
            .iter()
            .filter(|l| l.file == from.path)
            .cloned()
            .collect();
        if !same.is_empty() {
            return same;
        }
        let imported: Vec<DefLoc> = all
            .iter()
            .filter(|l| {
                from.imports.iter().any(|imp| match &imp.resolved {
                    Some(r) => r == &l.file || (r.ends_with('/') && l.file.starts_with(r.as_str())),
                    None => false,
                })
            })
            .cloned()
            .collect();
        if !imported.is_empty() {
            return imported;
        }
        let mut files = HashSet::new();
        for l in all {
            files.insert(&l.file);
        }
        if files.len() == 1 {
            return all.clone();
        }
        Vec::new()
    }

    /// Reference sites across the repo that resolve to a
    /// definition of `name` in `def_file` (or any definition of
    /// `name` when `def_file` is None).
    pub fn callers(
        &self,
        name: &str,
        def_file: Option<&str>,
    ) -> Vec<(String, u32, Option<String>)> {
        let mut out = Vec::new();
        for f in &self.index.files {
            for r in &f.refs {
                if r.name != name {
                    continue;
                }
                let targets = self.resolve_ref(f, name);
                let hit = targets
                    .iter()
                    .any(|t| def_file.map(|df| t.file == df).unwrap_or(true));
                if hit {
                    out.push((f.path.clone(), r.line, r.container.clone()));
                }
            }
        }
        out
    }

    /// Names a definition (or a whole file, when `container` is
    /// None) references that resolve to definitions elsewhere in
    /// the repo: (callee name, defining file, line of the call).
    pub fn callees(&self, file: &FileEntry, container: Option<&str>) -> Vec<(String, String, u32)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for r in &file.refs {
            if let Some(c) = container {
                if r.container.as_deref() != Some(c) {
                    continue;
                }
            }
            for t in self.resolve_ref(file, &r.name) {
                if seen.insert((r.name.clone(), t.file.clone(), r.line)) {
                    out.push((r.name.clone(), t.file, r.line));
                }
            }
        }
        out
    }

    /// Files `path` depends on (imports resolved + files holding
    /// definitions it references), and files that depend on it.
    pub fn file_deps(&self, path: &str) -> Option<(Vec<String>, Vec<String>)> {
        let fi = *self.file_index.get(path)?;
        let f = &self.index.files[fi];
        let mut outgoing: BTreeSet<String> = BTreeSet::new();
        for imp in &f.imports {
            if let Some(r) = &imp.resolved {
                if r.ends_with('/') {
                    for other in &self.index.files {
                        if other.path.starts_with(r.as_str()) && other.path != path {
                            outgoing.insert(other.path.clone());
                        }
                    }
                } else if r != path {
                    outgoing.insert(r.clone());
                }
            }
        }
        for r in &f.refs {
            for t in self.resolve_ref(f, &r.name) {
                if t.file != path {
                    outgoing.insert(t.file);
                }
            }
        }
        let mut incoming: BTreeSet<String> = BTreeSet::new();
        for other in &self.index.files {
            if other.path == path {
                continue;
            }
            let (out, _) = match self.file_deps_shallow(other) {
                Some(v) => v,
                None => continue,
            };
            if out.contains(path) {
                incoming.insert(other.path.clone());
            }
        }
        Some((
            outgoing.into_iter().collect(),
            incoming.into_iter().collect(),
        ))
    }

    /// Outgoing deps only (no recursion into incoming) — the
    /// building block for `file_deps`' incoming pass.
    fn file_deps_shallow(&self, f: &FileEntry) -> Option<(BTreeSet<String>, ())> {
        let mut outgoing: BTreeSet<String> = BTreeSet::new();
        for imp in &f.imports {
            if let Some(r) = &imp.resolved {
                if r.ends_with('/') {
                    for other in &self.index.files {
                        if other.path.starts_with(r.as_str()) && other.path != f.path {
                            outgoing.insert(other.path.clone());
                        }
                    }
                } else if r != &f.path {
                    outgoing.insert(r.clone());
                }
            }
        }
        for r in &f.refs {
            for t in self.resolve_ref(f, &r.name) {
                if t.file != f.path {
                    outgoing.insert(t.file);
                }
            }
        }
        Some((outgoing, ()))
    }

    /// HTTP edges across the repo: every route and client call,
    /// grouped for display.
    pub fn http_sites(&self) -> Vec<(&FileEntry, &HttpSite)> {
        let mut out = Vec::new();
        for f in &self.index.files {
            for h in &f.http {
                out.push((f, h));
            }
        }
        out
    }
}

// ============================ the ranked map ============================

/// Render the ranked, token-budgeted repo map (the design follows
/// the proven extract → graph → rank → budget pipeline: files
/// are nodes, an edge runs from a referencing file to the file
/// defining the referenced symbol, weighted by sqrt(reference
/// count); personalized PageRank concentrates rank on files
/// matching `focus` when one is given). Output is capped at
/// `budget_chars` with truncation marked.
pub fn render_map(view: &IndexView, focus: Option<&str>, budget_chars: usize) -> String {
    let index = &view.index;
    let mut out = String::new();
    out.push_str(&format!(
        "code map — {} ({} files, {} symbols)\n",
        repo_label(&index.repo_root),
        index.files.len(),
        index.total_symbols()
    ));
    if index.files.is_empty() {
        out.push_str("(no source files indexed)\n");
        return out;
    }
    let ranks = page_rank(view, focus);
    let mut order: Vec<usize> = (0..index.files.len()).collect();
    order.sort_by(|a, b| {
        ranks[*b]
            .partial_cmp(&ranks[*a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(index.files[*a].path.cmp(&index.files[*b].path))
    });

    // Incoming reference counts per definition, for ordering
    // symbols inside a file.
    let mut def_incoming: HashMap<(String, String), usize> = HashMap::new();
    for f in &index.files {
        for r in &f.refs {
            for t in view.resolve_ref(f, &r.name) {
                *def_incoming.entry((t.file, r.name.clone())).or_default() += 1;
            }
        }
    }

    for (shown_files, fi) in order.iter().enumerate() {
        let f = &index.files[*fi];
        let mut block = String::new();
        block.push_str(&format!("\n{}\n", f.path));
        let mut defs: Vec<&SymbolDef> = f.defs.iter().collect();
        defs.sort_by(|a, b| {
            let ka = def_incoming
                .get(&(f.path.clone(), a.name.clone()))
                .copied()
                .unwrap_or(0);
            let kb = def_incoming
                .get(&(f.path.clone(), b.name.clone()))
                .copied()
                .unwrap_or(0);
            kb.cmp(&ka).then(a.line.cmp(&b.line))
        });
        for d in defs {
            let sig = if d.signature.is_empty() {
                format!("{} {}", d.kind.label(), d.name)
            } else {
                d.signature.clone()
            };
            block.push_str(&format!("  {sig}\n"));
        }
        for h in &f.http {
            let kind = match h.kind {
                HttpKind::Route => "route",
                HttpKind::ClientCall => "http-call",
            };
            let method = h.method.as_deref().unwrap_or("ANY");
            block.push_str(&format!("  [{kind}] {method} {}\n", h.target));
        }
        if out.len() + block.len() > budget_chars && shown_files > 0 {
            out.push_str(&format!(
                "\n[map truncated at {budget_chars} chars: {} of {} files shown — narrow with a focus query]\n",
                shown_files,
                index.files.len()
            ));
            return out;
        }
        out.push_str(&block);
    }
    out
}

fn repo_label(root: &str) -> String {
    Path::new(root)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| root.to_string())
}

/// Personalized PageRank over the file graph. Edge A→B weight =
/// sqrt(number of references in A resolving to definitions in
/// B). Focus tokens (split on non-alphanumerics) personalize the
/// restart distribution toward files whose path or symbol names
/// mention them, and boost edges into definitions of mentioned
/// symbols — the two multipliers the repo-map literature found
/// to matter most.
fn page_rank(view: &IndexView, focus: Option<&str>) -> Vec<f64> {
    let index = &view.index;
    let n = index.files.len();
    if n == 0 {
        return Vec::new();
    }
    let pos: HashMap<&str, usize> = index
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.as_str(), i))
        .collect();
    let focus_tokens: Vec<String> = focus
        .unwrap_or("")
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| s.len() >= 3)
        .map(|s| s.to_ascii_lowercase())
        .collect();

    // Weighted adjacency: edges[i] = [(j, weight)]
    let mut edges: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    for (i, f) in index.files.iter().enumerate() {
        let mut counts: HashMap<usize, f64> = HashMap::new();
        for r in &f.refs {
            for t in view.resolve_ref(f, &r.name) {
                if let Some(&j) = pos.get(t.file.as_str()) {
                    if j != i {
                        let mut w = 1.0;
                        if !focus_tokens.is_empty()
                            && focus_tokens
                                .iter()
                                .any(|t| r.name.to_ascii_lowercase().contains(t))
                        {
                            w = 5.0;
                        }
                        *counts.entry(j).or_default() += w;
                    }
                }
            }
        }
        for (j, c) in counts {
            edges[i].push((j, c.sqrt()));
        }
    }

    // Restart distribution: uniform, or concentrated on
    // focus-matching files when a focus is given.
    let mut restart = vec![1.0 / n as f64; n];
    if !focus_tokens.is_empty() {
        let mut hits: Vec<usize> = Vec::new();
        for (i, f) in index.files.iter().enumerate() {
            let path_l = f.path.to_ascii_lowercase();
            let hit = focus_tokens.iter().any(|t| path_l.contains(t))
                || f.defs.iter().any(|d| {
                    focus_tokens
                        .iter()
                        .any(|t| d.name.to_ascii_lowercase().contains(t))
                });
            if hit {
                hits.push(i);
            }
        }
        if !hits.is_empty() {
            restart = vec![0.0; n];
            for i in &hits {
                restart[*i] = 1.0 / hits.len() as f64;
            }
        }
    }

    let damping = 0.85f64;
    let mut rank = restart.clone();
    for _ in 0..100 {
        let mut next = vec![0.0; n];
        let mut dangling = 0.0;
        for i in 0..n {
            let total: f64 = edges[i].iter().map(|(_, w)| *w).sum();
            if total == 0.0 {
                dangling += rank[i];
                continue;
            }
            for (j, w) in &edges[i] {
                next[*j] += rank[i] * w / total;
            }
        }
        let mut delta = 0.0f64;
        for i in 0..n {
            next[i] = (1.0 - damping) * restart[i] + damping * (next[i] + dangling * restart[i]);
            delta += (next[i] - rank[i]).abs();
        }
        rank = next;
        if delta < 1e-6 {
            break;
        }
    }
    rank
}

// ============================ queries (shared by CLI + tools) ============================

/// `code_search` / `oah code search`: definitions and/or callers
/// of a symbol, as compact text.
pub fn search_symbol(view: &IndexView, name: &str, kind: &str) -> String {
    let mut out = String::new();
    if kind != "refs" {
        let defs = view.defs_of(name);
        if defs.is_empty() {
            out.push_str(&format!("no definition of '{name}' in the index\n"));
        } else {
            out.push_str(&format!("definitions of {name}:\n"));
            for (f, d) in defs {
                let container = d
                    .container
                    .as_deref()
                    .map(|c| format!(" (in {c})"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "  {}:{} — {}{}\n",
                    f.path, d.line, d.signature, container
                ));
            }
        }
    }
    if kind != "defs" {
        let callers = view.callers(name, None);
        if callers.is_empty() {
            out.push_str(&format!("no callers of '{name}' in the index\n"));
        } else {
            out.push_str(&format!("callers of {name} ({}):\n", callers.len()));
            for (file, line, container) in callers.iter().take(50) {
                let c = container
                    .as_deref()
                    .map(|c| format!(" in {c}"))
                    .unwrap_or_default();
                out.push_str(&format!("  {file}:{line}{c}\n"));
            }
            if callers.len() > 50 {
                out.push_str(&format!("  ... and {} more\n", callers.len() - 50));
            }
        }
    }
    out
}

/// `code_deps` / `oah code deps`: dependencies of a file (both
/// directions) or of a symbol (its defining files' deps plus its
/// callers and callees).
pub fn deps_of(view: &IndexView, target: &str) -> String {
    let index = &view.index;
    // File target: exact path, or a unique path suffix match.
    let file_target: Option<String> = if index.file(target).is_some() {
        Some(target.to_string())
    } else {
        let matches: Vec<&FileEntry> = index
            .files
            .iter()
            .filter(|f| f.path.ends_with(target))
            .collect();
        if matches.len() == 1 {
            Some(matches[0].path.clone())
        } else {
            None
        }
    };
    if let Some(path) = file_target {
        let (outgoing, incoming) = view.file_deps(&path).unwrap_or_default();
        let mut out = format!("dependencies of {path}:\n");
        out.push_str("  depends on:\n");
        if outgoing.is_empty() {
            out.push_str("    (nothing in this repo)\n");
        }
        for o in &outgoing {
            out.push_str(&format!("    {o}\n"));
        }
        out.push_str("  depended on by:\n");
        if incoming.is_empty() {
            out.push_str("    (nothing in this repo)\n");
        }
        for i in &incoming {
            out.push_str(&format!("    {i}\n"));
        }
        let f = index.file(&path).unwrap();
        if !f.http.is_empty() {
            out.push_str("  http surface:\n");
            for h in &f.http {
                let kind = match h.kind {
                    HttpKind::Route => "route",
                    HttpKind::ClientCall => "http-call",
                };
                out.push_str(&format!(
                    "    [{kind}] {} {} (line {})\n",
                    h.method.as_deref().unwrap_or("ANY"),
                    h.target,
                    h.line
                ));
            }
        }
        return out;
    }
    // Symbol target.
    let defs = view.defs_of(target);
    if defs.is_empty() {
        return format!("'{target}' is neither an indexed file nor a defined symbol\n");
    }
    let mut out = format!("dependencies of symbol {target}:\n");
    for (f, d) in &defs {
        out.push_str(&format!(
            "  defined at {}:{} — {}\n",
            f.path, d.line, d.signature
        ));
        let callees = view.callees(f, Some(&d.name));
        if !callees.is_empty() {
            out.push_str("    calls:\n");
            let mut seen = BTreeMap::new();
            for (name, file, _line) in callees {
                seen.entry((name, file)).or_insert(());
            }
            for (name, file) in seen.keys() {
                out.push_str(&format!("      {name} (in {file})\n"));
            }
        }
    }
    let callers = view.callers(target, None);
    if !callers.is_empty() {
        out.push_str(&format!("  called from ({} sites):\n", callers.len()));
        for (file, line, container) in callers.iter().take(30) {
            let c = container
                .as_deref()
                .map(|c| format!(" in {c}"))
                .unwrap_or_default();
            out.push_str(&format!("    {file}:{line}{c}\n"));
        }
        if callers.len() > 30 {
            out.push_str(&format!("    ... and {} more\n", callers.len() - 30));
        }
    }
    out
}

// ============================ agent tools ============================

use crate::tools::{Tool, ToolContext, ToolOutput};
use crate::types::ToolDef;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

fn tool_def(name: &str, description: &str, props: Value, required: &[&str]) -> ToolDef {
    ToolDef {
        name: name.to_string(),
        description: description.to_string(),
        input_schema: json!({
            "type": "object",
            "properties": props,
            "required": required,
        }),
    }
}

pub struct CodeMapTool {
    view: Arc<IndexView>,
    budget: usize,
}

impl CodeMapTool {
    pub fn new(view: Arc<IndexView>, budget: usize) -> Self {
        CodeMapTool { view, budget }
    }
}

#[async_trait]
impl Tool for CodeMapTool {
    fn def(&self) -> ToolDef {
        tool_def(
            "code_map",
            "A ranked structural map of this repository from the built-in code index: the most important files and their key symbols, plus routes and outbound HTTP calls. Call this FIRST to orient in an unfamiliar repo instead of reading files blindly. Optional `focus`: words from the task (a symbol, feature, or area) to rank the map by relevance.",
            json!({ "focus": { "type": "string", "description": "Optional focus text (task words or a symbol name)." } }),
            &[],
        )
    }
    async fn run(&self, _ctx: &ToolContext, input: &Value) -> ToolOutput {
        let focus = input.get("focus").and_then(|v| v.as_str());
        ToolOutput::ok(render_map(&self.view, focus, self.budget))
    }
}

pub struct CodeSearchTool {
    view: Arc<IndexView>,
}

impl CodeSearchTool {
    pub fn new(view: Arc<IndexView>) -> Self {
        CodeSearchTool { view }
    }
}

#[async_trait]
impl Tool for CodeSearchTool {
    fn def(&self) -> ToolDef {
        tool_def(
            "code_search",
            "Structural search over the built-in code index: find where a symbol is DEFINED and/or who CALLS it, across the whole repo, without grepping. `kind`: 'defs' (definitions only), 'refs' (callers only), or 'all' (default).",
            json!({
                "symbol": { "type": "string", "description": "The symbol name to look up." },
                "kind": { "type": "string", "enum": ["defs", "refs", "all"], "description": "What to return (default all)." }
            }),
            &["symbol"],
        )
    }
    async fn run(&self, _ctx: &ToolContext, input: &Value) -> ToolOutput {
        let Some(symbol) = input.get("symbol").and_then(|v| v.as_str()) else {
            return ToolOutput::err("code_search needs a 'symbol' string");
        };
        let kind = input.get("kind").and_then(|v| v.as_str()).unwrap_or("all");
        ToolOutput::ok(search_symbol(&self.view, symbol, kind))
    }
}

pub struct CodeDepsTool {
    view: Arc<IndexView>,
}

impl CodeDepsTool {
    pub fn new(view: Arc<IndexView>) -> Self {
        CodeDepsTool { view }
    }
}

#[async_trait]
impl Tool for CodeDepsTool {
    fn def(&self) -> ToolDef {
        tool_def(
            "code_deps",
            "Dependency relations from the built-in code index. Give a file path: what it depends on and what depends on it, plus its HTTP surface (routes it serves, outbound calls it makes). Give a symbol name: where it is defined, what it calls, and who calls it. Use this before editing a shared function to see the blast radius.",
            json!({
                "target": { "type": "string", "description": "A repo-relative file path or a symbol name." }
            }),
            &["target"],
        )
    }
    async fn run(&self, _ctx: &ToolContext, input: &Value) -> ToolOutput {
        let Some(target) = input.get("target").and_then(|v| v.as_str()) else {
            return ToolOutput::err("code_deps needs a 'target' string");
        };
        ToolOutput::ok(deps_of(&self.view, target))
    }
}

/// Build the three code tools over a refreshed index, ready for
/// `ToolRegistry::register_external`.
pub fn code_tools(index: CodeIndex, settings: &CodeSettings) -> Vec<Box<dyn Tool>> {
    let view = Arc::new(IndexView::build(Arc::new(index)));
    vec![
        Box::new(CodeMapTool::new(view.clone(), settings.map_max_chars)),
        Box::new(CodeSearchTool::new(view.clone())),
        Box::new(CodeDepsTool::new(view)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> CodeSettings {
        CodeSettings::default()
    }

    #[test]
    fn lang_detection() {
        assert_eq!(Lang::from_path(Path::new("a/b.rs")), Some(Lang::Rust));
        assert_eq!(Lang::from_path(Path::new("x.py")), Some(Lang::Python));
        assert_eq!(Lang::from_path(Path::new("x.tsx")), Some(Lang::Tsx));
        assert_eq!(Lang::from_path(Path::new("x.md")), None);
    }

    #[test]
    fn map_respects_budget_and_marks_truncation() {
        // Build a synthetic index with many files so the map
        // must truncate.
        let mut files = Vec::new();
        for i in 0..40 {
            files.push(FileEntry {
                path: format!("src/mod_{i}.rs"),
                lang: Lang::Rust,
                hash: String::new(),
                defs: (0..10)
                    .map(|j| SymbolDef {
                        name: format!("func_{i}_{j}"),
                        kind: SymbolKind::Function,
                        line: j,
                        signature: format!("fn func_{i}_{j}(a: u32, b: u32) -> u32"),
                        container: None,
                    })
                    .collect(),
                refs: Vec::new(),
                imports: Vec::new(),
                http: Vec::new(),
                package: None,
            });
        }
        let index = CodeIndex {
            version: INDEX_VERSION,
            repo_root: "/tmp/fake".to_string(),
            files,
        };
        let view = IndexView::build(Arc::new(index));
        let map = render_map(&view, None, 800);
        assert!(
            map.len() <= 800 + 200,
            "map should stay near budget: {}",
            map.len()
        );
        assert!(
            map.contains("truncated"),
            "truncation must be marked: {map}"
        );
    }

    #[test]
    fn pagerank_prefers_referenced_files() {
        let mk = |path: &str, defs: Vec<&str>, refs: Vec<&str>| FileEntry {
            path: path.to_string(),
            lang: Lang::Rust,
            hash: String::new(),
            defs: defs
                .into_iter()
                .map(|n| SymbolDef {
                    name: n.to_string(),
                    kind: SymbolKind::Function,
                    line: 1,
                    signature: format!("fn {n}()"),
                    container: None,
                })
                .collect(),
            refs: refs
                .into_iter()
                .map(|n| RefSite {
                    name: n.to_string(),
                    line: 1,
                    container: None,
                })
                .collect(),
            imports: Vec::new(),
            http: Vec::new(),
            package: None,
        };
        let index = CodeIndex {
            version: INDEX_VERSION,
            repo_root: "/tmp/fake".to_string(),
            files: vec![
                mk("src/a.rs", vec!["helper"], vec![]),
                mk("src/b.rs", vec![], vec!["helper", "helper", "helper"]),
                mk("src/c.rs", vec![], vec!["helper"]),
                mk("src/d.rs", vec!["lonely"], vec![]),
            ],
        };
        let view = IndexView::build(Arc::new(index));
        let ranks = page_rank(&view, None);
        // a.rs defines the much-referenced helper: it must
        // outrank the unreferenced d.rs.
        assert!(ranks[0] > ranks[3], "ranks: {ranks:?}");
        let _ = settings();
    }
}
