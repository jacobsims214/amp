//! The workspace sets `unsafe_code = "deny"`, not `forbid`, for one reason only: amp-harness
//! `main.rs::take_agent_token` removes AMP_AGENT_TOKEN from the environment (protocol.md 8.4.3,
//! #6278) and, on Linux/glibc, zeroes the values in the initial environ block (#6356). amp-core, amp-mcp and amp-tui forbid it at their crate roots, but amp-harness can't (it's
//! a bin crate, and a root `forbid` would reject that one `allow`). This test pins the exception:
//! exactly one `allow`/`expect` of `unsafe_code` in any `.rs` file under `crates/`, and it sits in
//! amp-harness `src/main.rs` (#6330).

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            rust_files(&path, out);
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn unsafe_code_is_allowed_only_in_take_agent_token() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .to_path_buf();
    let mut files = Vec::new();
    rust_files(&crates, &mut files);
    assert!(
        files.len() > 10,
        "found too few .rs files under {}",
        crates.display()
    );

    // Built from pieces so this file doesn't count itself.
    let lint = ["unsafe", "_code"].concat();
    let mut hits = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read .rs file");
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if code.contains(&lint) && (code.contains("allow(") || code.contains("expect(")) {
                hits.push((file.strip_prefix(&crates).unwrap().to_path_buf(), n + 1));
            }
        }
    }
    assert_eq!(
        hits.len(),
        1,
        "expected exactly one unsafe_code exception, found {hits:?}"
    );
    assert_eq!(
        hits[0].0,
        Path::new("amp-harness/src/main.rs"),
        "found {hits:?}"
    );
}
