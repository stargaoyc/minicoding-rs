#![allow(clippy::pedantic)]
use super::*;
use camino::Utf8PathBuf;

#[test]
fn extracts_rust_impl_scopes_definitions_and_references() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
    std::fs::write(
        root.join("engine.rs"),
        "pub struct Router {\n    pub id: u32,\n}\n\nimpl Router {\n    pub async fn dispatch_turn(&self) {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("main.rs"),
        "fn main() {\n    let r = Router { id: 1 };\n    r.dispatch_turn();\n}\n",
    )
    .unwrap();

    let defs = find_definitions(&root, "Router::dispatch_turn", 10);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].path, "engine.rs");
    assert_eq!(defs[0].line, 6);
    assert_eq!(defs[0].kind, "method");
    assert_eq!(defs[0].scope.as_deref(), Some("Router"));

    let refs = find_references(&root, "dispatch_turn", 10);
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].path, "main.rs");
    assert_eq!(refs[0].line, 3);

    let search_hits = search_symbols(&root, "dispatch", 10);
    assert!(search_hits.iter().any(|s| s.name == "dispatch_turn"));
}

#[test]
fn extracts_ts_and_python_symbols() {
    let ts = "export class SessionStore {\n  async loadSession(id: string) {\n    return id;\n  }\n}\nexport function createStore() {}\n";
    let syms = extract_file_symbols("store.ts", ts);
    assert!(
        syms.iter()
            .any(|s| s.name == "SessionStore" && s.kind == "class")
    );
    assert!(syms.iter().any(|s| s.name == "loadSession"
        && s.kind == "method"
        && s.scope.as_deref() == Some("SessionStore")));
    assert!(
        syms.iter()
            .any(|s| s.name == "createStore" && s.kind == "function")
    );

    let py = "class Runner:\n    def execute(self):\n        pass\n\ndef top_fn():\n    pass\n";
    let py_syms = extract_file_symbols("run.py", py);
    assert!(py_syms.iter().any(|s| s.name == "execute"
        && s.kind == "method"
        && s.scope.as_deref() == Some("Runner")));
    assert!(
        py_syms
            .iter()
            .any(|s| s.name == "top_fn" && s.kind == "def")
    );
}
