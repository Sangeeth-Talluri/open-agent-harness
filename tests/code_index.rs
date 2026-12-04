//! Integration tests for the built-in code index (codeindex.rs).
//!
//! Layers, mirroring the module's design:
//! 1. Pure extraction tests per language (tree-sitter facts from
//!    fixture sources: definitions, references, imports, and the
//!    HTTP surface — a route and an outbound client call each).
//! 2. One end-to-end test over a real multi-language fixture
//!    repo on disk: incremental refresh by content hash,
//!    .gitignore / vendor skipping, cross-file caller chains,
//!    dependency queries in both directions, the ranked map's
//!    budget, and the three agent tools over the refreshed index.
//! 3. A CLI smoke test (`oah code index|map|search|deps`) in a
//!    subprocess with an isolated data dir.

use open_agent_harness::codeindex::extract::{extract, FileFacts};
use open_agent_harness::codeindex::{self as ci, HttpKind, Lang, SymbolKind};
use open_agent_harness::tools::ToolContext;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// ============================ fixtures ============================

const RUST_LIB: &str = r#"
pub mod net;
pub mod store;

pub fn compute_total(items: &[u32]) -> u32 {
    items.iter().sum()
}
"#;

const RUST_STORE: &str = r#"
use crate::compute_total;

pub struct Store {
    pub total: u32,
}

impl Store {
    pub fn new() -> Self {
        Store { total: 0 }
    }

    pub fn add(&mut self, items: &[u32]) {
        self.total += compute_total(items);
    }
}
"#;

const RUST_NET: &str = r#"
use axum::{routing::get, Router};
use crate::store::Store;

pub fn routes() -> Router {
    let _store = Store::new();
    Router::new().route("/health", get(health))
}

pub async fn health() -> &'static str {
    "ok"
}

pub async fn fetch_price() -> String {
    let resp = reqwest::get("https://example.com/price").await.unwrap();
    resp.status().to_string()
}
"#;

const PY_CORE: &str = r#"
def compute_total(items):
    return sum(items)


class Store:
    def add(self, items):
        return compute_total(items)
"#;

const PY_APP: &str = r#"
from flask import Flask
from pkg.core import compute_total
import requests

app = Flask(__name__)


@app.get("/health")
def health():
    return {"total": compute_total([1, 2])}


def fetch_price():
    return requests.get("https://example.com/price")
"#;

const TS_UTIL: &str = r#"
export function computeTotal(items: number[]): number {
  return items.reduce((a, b) => a + b, 0);
}
"#;

const TS_SERVER: &str = r#"
import express from 'express';
import { computeTotal } from './util';

const app = express();

app.get('/health', (req, res) => {
  res.json({ total: computeTotal([1, 2]) });
});

export async function fetchPrice(): Promise<string> {
  const r = await fetch('https://example.com/price');
  return r.status.toString();
}
"#;

const GO_MOD: &str = "module example.com/fixture\n\ngo 1.21\n";

const GO_MAIN: &str = r#"
package main

import (
	"fmt"
	"net/http"

	"example.com/fixture/store"
)

func health(w http.ResponseWriter, r *http.Request) {
	fmt.Fprint(w, store.Total([]int{1, 2}))
}

func main() {
	http.HandleFunc("/health", health)
}
"#;

const GO_STORE: &str = r#"
package store

import "net/http"

func Total(items []int) int {
	s := 0
	for _, v := range items {
		s += v
	}
	return s
}

func FetchPrice() string {
	resp, err := http.Get("https://example.com/price")
	if err != nil {
		return ""
	}
	return resp.Status
}
"#;

const JAVA_CONTROLLER: &str = r#"
package com.example;

import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RestController;

@RestController
public class Controller {
    private final Service service = new Service();

    @GetMapping("/health")
    public int health() {
        return service.total();
    }
}
"#;

const JAVA_SERVICE: &str = r#"
package com.example;

import org.springframework.web.client.RestTemplate;

public class Service {
    public int total() {
        return 3;
    }

    public String fetchPrice() {
        RestTemplate rt = new RestTemplate();
        return rt.getForObject("https://example.com/price", String.class);
    }
}
"#;

fn def_names(facts: &FileFacts) -> Vec<&str> {
    facts.defs.iter().map(|d| d.name.as_str()).collect()
}

fn http_of(facts: &FileFacts) -> Vec<(HttpKind, Option<&str>, &str)> {
    facts
        .http
        .iter()
        .map(|h| (h.kind, h.method.as_deref(), h.target.as_str()))
        .collect()
}

// ============================ extraction ============================

#[test]
fn extract_rust_defs_refs_imports_http() {
    let lib = extract(Lang::Rust, RUST_LIB.as_bytes());
    assert!(def_names(&lib).contains(&"compute_total"));
    assert!(lib
        .defs
        .iter()
        .any(|d| d.name == "net" && d.kind == SymbolKind::Module));

    let store = extract(Lang::Rust, RUST_STORE.as_bytes());
    assert!(def_names(&store).contains(&"Store"));
    assert!(def_names(&store).contains(&"add"));
    assert!(
        store
            .defs
            .iter()
            .find(|d| d.name == "add")
            .and_then(|d| d.container.as_deref())
            == Some("Store")
    );
    assert!(store.refs.iter().any(|r| r.name == "compute_total"));
    assert!(store
        .imports
        .iter()
        .any(|i| i.raw == "crate::compute_total"));

    let net = extract(Lang::Rust, RUST_NET.as_bytes());
    let http = http_of(&net);
    assert!(
        http.contains(&(HttpKind::Route, Some("GET"), "/health")),
        "axum route missing: {http:?}"
    );
    assert!(
        http.contains(&(
            HttpKind::ClientCall,
            Some("GET"),
            "https://example.com/price"
        )),
        "reqwest call missing: {http:?}"
    );
}

#[test]
fn extract_python_defs_refs_imports_http() {
    let core = extract(Lang::Python, PY_CORE.as_bytes());
    assert!(def_names(&core).contains(&"compute_total"));
    assert!(def_names(&core).contains(&"Store"));
    assert!(core.refs.iter().any(|r| r.name == "compute_total"));

    let app = extract(Lang::Python, PY_APP.as_bytes());
    assert!(app.imports.iter().any(|i| i.raw == "pkg.core"));
    let http = http_of(&app);
    assert!(
        http.contains(&(HttpKind::Route, Some("GET"), "/health")),
        "flask route missing: {http:?}"
    );
    assert!(
        http.contains(&(
            HttpKind::ClientCall,
            Some("GET"),
            "https://example.com/price"
        )),
        "requests call missing: {http:?}"
    );
    // The route names its handler as container.
    assert!(
        app.http
            .iter()
            .find(|h| h.kind == HttpKind::Route)
            .and_then(|h| h.container.as_deref())
            == Some("health")
    );
}

#[test]
fn extract_typescript_defs_refs_imports_http() {
    let util = extract(Lang::TypeScript, TS_UTIL.as_bytes());
    assert!(def_names(&util).contains(&"computeTotal"));

    let server = extract(Lang::TypeScript, TS_SERVER.as_bytes());
    assert!(server.imports.iter().any(|i| i.raw == "./util"));
    assert!(server.refs.iter().any(|r| r.name == "computeTotal"));
    let http = http_of(&server);
    assert!(
        http.contains(&(HttpKind::Route, Some("GET"), "/health")),
        "express route missing: {http:?}"
    );
    assert!(
        http.iter()
            .any(|(k, _, t)| *k == HttpKind::ClientCall && *t == "https://example.com/price"),
        "fetch call missing: {http:?}"
    );
}

#[test]
fn extract_go_defs_refs_imports_http() {
    let main = extract(Lang::Go, GO_MAIN.as_bytes());
    assert_eq!(main.package.as_deref(), Some("main"));
    assert!(def_names(&main).contains(&"health"));
    assert!(main
        .imports
        .iter()
        .any(|i| i.raw == "example.com/fixture/store"));
    assert!(main.refs.iter().any(|r| r.name == "Total"));
    let http = http_of(&main);
    assert!(
        http.contains(&(HttpKind::Route, None, "/health")),
        "HandleFunc route missing: {http:?}"
    );

    let store = extract(Lang::Go, GO_STORE.as_bytes());
    assert!(def_names(&store).contains(&"Total"));
    let http = http_of(&store);
    assert!(
        http.contains(&(
            HttpKind::ClientCall,
            Some("GET"),
            "https://example.com/price"
        )),
        "http.Get call missing: {http:?}"
    );
}

#[test]
fn extract_java_defs_refs_imports_http() {
    let controller = extract(Lang::Java, JAVA_CONTROLLER.as_bytes());
    assert_eq!(controller.package.as_deref(), Some("com.example"));
    assert!(def_names(&controller).contains(&"Controller"));
    assert!(def_names(&controller).contains(&"health"));
    assert!(controller.refs.iter().any(|r| r.name == "total"));
    let http = http_of(&controller);
    assert!(
        http.contains(&(HttpKind::Route, Some("GET"), "/health")),
        "@GetMapping route missing: {http:?}"
    );

    let service = extract(Lang::Java, JAVA_SERVICE.as_bytes());
    assert!(def_names(&service).contains(&"total"));
    let http = http_of(&service);
    assert!(
        http.contains(&(
            HttpKind::ClientCall,
            Some("GET"),
            "https://example.com/price"
        )),
        "RestTemplate call missing: {http:?}"
    );
}

// ============================ end-to-end refresh ============================

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn plant_fixture_repo(base: &Path) -> PathBuf {
    let repo = base.join("repo");
    // Rust crate
    write(&repo.join("src/lib.rs"), RUST_LIB);
    write(&repo.join("src/store.rs"), RUST_STORE);
    write(&repo.join("src/net.rs"), RUST_NET);
    // Python package
    write(&repo.join("pkg/__init__.py"), "");
    write(&repo.join("pkg/core.py"), PY_CORE);
    write(&repo.join("pkg/app.py"), PY_APP);
    // TypeScript
    write(&repo.join("web/util.ts"), TS_UTIL);
    write(&repo.join("web/server.ts"), TS_SERVER);
    // Go
    write(&repo.join("go.mod"), GO_MOD);
    write(&repo.join("cmd/main.go"), GO_MAIN);
    write(&repo.join("store/store.go"), GO_STORE);
    // Java
    write(
        &repo.join("java/com/example/Controller.java"),
        JAVA_CONTROLLER,
    );
    write(&repo.join("java/com/example/Service.java"), JAVA_SERVICE);
    // Ignored + vendored material that must never be indexed.
    write(&repo.join(".gitignore"), "ignored.rs\nnode_modules/\n");
    write(&repo.join("src/ignored.rs"), "pub fn ignored_fn() {}\n");
    write(
        &repo.join("node_modules/pkg/index.js"),
        "function vendored() {}\n",
    );
    // A git repo so `git ls-files` drives the walk.
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(out.status.success(), "git init failed");
    repo
}

#[tokio::test]
async fn refresh_incremental_queries_and_tools() {
    let base = std::env::temp_dir().join(format!("oah-codeindex-it-{}", uuid::Uuid::new_v4()));
    let data = base.join("data");
    std::fs::create_dir_all(&data).unwrap();
    // The index store resolves through paths::data_dir; an
    // absolute XDG_DATA_HOME wins on every platform. Only this
    // test in the binary touches the store, so the process env
    // is safe to set here.
    std::env::set_var("XDG_DATA_HOME", &data);
    let repo = plant_fixture_repo(&base);
    let settings = ci::CodeSettings::default();

    // --- first build: everything parses, ignored files stay out
    let (index, report) = ci::refresh(&repo, &settings).unwrap();
    assert_eq!(report.parsed, 12, "report: {report:?}");
    assert_eq!(report.reused, 0);
    assert_eq!(report.removed, 0);
    let paths: Vec<&str> = index.files.iter().map(|f| f.path.as_str()).collect();
    assert!(!paths.iter().any(|p| p.contains("ignored")), "{paths:?}");
    assert!(
        !paths.iter().any(|p| p.contains("node_modules")),
        "{paths:?}"
    );
    assert!(paths.contains(&"src/store.rs"));
    assert!(paths.contains(&"store/store.go"));

    let view = Arc::new(index).view();

    // --- cross-file caller chains, one per language family
    let rust_callers = view.callers("compute_total", None);
    assert!(
        rust_callers
            .iter()
            .any(|(f, _, c)| f == "src/store.rs" && c.as_deref() == Some("add")),
        "rust callers: {rust_callers:?}"
    );
    let py_callers = view.callers("compute_total", None);
    assert!(
        py_callers.iter().any(|(f, _, _)| f == "pkg/app.py"),
        "python callers: {py_callers:?}"
    );
    let ts_callers = view.callers("computeTotal", None);
    assert!(
        ts_callers.iter().any(|(f, _, _)| f == "web/server.ts"),
        "ts callers: {ts_callers:?}"
    );
    let go_callers = view.callers("Total", None);
    assert!(
        go_callers.iter().any(|(f, _, _)| f == "cmd/main.go"),
        "go callers: {go_callers:?}"
    );
    let java_callers = view.callers("total", None);
    assert!(
        java_callers
            .iter()
            .any(|(f, _, _)| f == "java/com/example/Controller.java"),
        "java callers: {java_callers:?}"
    );

    // --- dependencies in both directions
    let (out, inc) = view.file_deps("src/store.rs").unwrap();
    assert!(out.contains(&"src/lib.rs".to_string()), "out: {out:?}");
    assert!(inc.contains(&"src/net.rs".to_string()), "inc: {inc:?}");
    let (gout, _ginc) = view.file_deps("cmd/main.go").unwrap();
    assert!(
        gout.contains(&"store/store.go".to_string()),
        "go deps: {gout:?}"
    );

    // --- HTTP surface across the repo: 5 routes + 5 client calls
    let sites = view.http_sites();
    let routes = sites
        .iter()
        .filter(|(_, h)| h.kind == HttpKind::Route)
        .count();
    let calls = sites
        .iter()
        .filter(|(_, h)| h.kind == HttpKind::ClientCall)
        .count();
    assert_eq!(routes, 5, "sites: {sites:?}");
    assert_eq!(calls, 5, "sites: {sites:?}");

    // --- the ranked map: key files and symbols, budget honored
    let map = ci::render_map(&view, Some("health"), 4_000);
    assert!(map.contains("src/net.rs"), "map:\n{map}");
    assert!(map.contains("/health"), "map:\n{map}");
    assert!(map.len() <= 4_200, "map over budget: {}", map.len());

    // --- the agent tools over the same index
    let (index2, _) = ci::refresh(&repo, &settings).unwrap();
    let tools = ci::code_tools(index2, &settings);
    let by_name = |n: &str| tools.iter().find(|t| t.def().name == n).unwrap();
    let ctx = ToolContext::default();
    let out = by_name("code_search")
        .run(&ctx, &json!({"symbol": "compute_total", "kind": "all"}))
        .await;
    assert!(!out.is_error);
    assert!(out.content.contains("src/lib.rs"), "{}", out.content);
    assert!(out.content.contains("src/store.rs"), "{}", out.content);
    let out = by_name("code_deps")
        .run(&ctx, &json!({"target": "add"}))
        .await;
    assert!(out.content.contains("calls:"), "{}", out.content);
    assert!(out.content.contains("compute_total"), "{}", out.content);
    let out = by_name("code_map")
        .run(&ctx, &json!({"focus": "price"}))
        .await;
    assert!(
        out.content.contains("fetch_price") || out.content.contains("FetchPrice"),
        "{}",
        out.content
    );

    // --- incremental: touch one file, only it re-parses
    let changed = format!("{RUST_STORE}\npub fn extra_fn() {{}}\n");
    write(&repo.join("src/store.rs"), &changed);
    let (index3, report3) = ci::refresh(&repo, &settings).unwrap();
    assert_eq!(report3.parsed, 1, "report: {report3:?}");
    assert_eq!(report3.reused, 11, "report: {report3:?}");
    assert!(index3
        .file("src/store.rs")
        .unwrap()
        .defs
        .iter()
        .any(|d| d.name == "extra_fn"));

    // --- deletion is noticed
    std::fs::remove_file(repo.join("web/util.ts")).unwrap();
    let (_index4, report4) = ci::refresh(&repo, &settings).unwrap();
    assert_eq!(report4.removed, 1, "report: {report4:?}");
    assert_eq!(report4.parsed, 0);

    std::fs::remove_dir_all(&base).ok();
}

// ============================ walker fallback ============================

#[test]
fn walker_fallback_skips_vendor_dirs() {
    let base = std::env::temp_dir().join(format!("oah-codeindex-walk-{}", uuid::Uuid::new_v4()));
    write(&base.join("src/a.rs"), "fn a() {}\n");
    write(&base.join("target/gen.rs"), "fn g() {}\n");
    write(&base.join("node_modules/x/i.js"), "function v() {}\n");
    write(&base.join("b.py"), "def b():\n    pass\n");
    let files = ci::list_source_files(&base);
    assert!(files.contains(&"src/a.rs".to_string()), "{files:?}");
    assert!(files.contains(&"b.py".to_string()), "{files:?}");
    assert!(!files.iter().any(|f| f.contains("target")), "{files:?}");
    assert!(
        !files.iter().any(|f| f.contains("node_modules")),
        "{files:?}"
    );
    std::fs::remove_dir_all(&base).ok();
}

// ============================ CLI smoke ============================

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

#[test]
fn cli_code_commands() {
    let base = std::env::temp_dir().join(format!("oah-codeindex-cli-{}", uuid::Uuid::new_v4()));
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = plant_fixture_repo(&base);
    let run = |args: &[&str]| {
        let out = std::process::Command::new(oah_bin())
            .args(args)
            .env("HOME", &home)
            .env("XDG_DATA_HOME", base.join("data"))
            .env("XDG_CONFIG_HOME", base.join("config"))
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "oah {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let out = run(&["code", "index"]);
    assert!(out.contains("12 files"), "index out: {out}");
    let out = run(&["code", "search", "compute_total"]);
    assert!(out.contains("src/lib.rs"), "search out: {out}");
    assert!(
        out.contains("callers of compute_total"),
        "search out: {out}"
    );
    let out = run(&["code", "deps", "src/store.rs"]);
    assert!(out.contains("src/lib.rs"), "deps out: {out}");
    assert!(out.contains("depended on by"), "deps out: {out}");
    let out = run(&["code", "map", "--focus", "health"]);
    assert!(out.contains("/health"), "map out: {out}");
    std::fs::remove_dir_all(&base).ok();
}
