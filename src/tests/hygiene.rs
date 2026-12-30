//! Source-tree hygiene checks enforcing `.github/CONTRIBUTING.md` § Tests:
//! no `thread::sleep` calls in `src/` or `tests/`, and no `#[cfg(test)]` items
//! in production `src/` files beyond `mod tests;` and `lib.rs`'s
//! `extern crate self as vitri;`.

use std::path::{Path, PathBuf};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn is_test_source(rel_under_src: &Path) -> bool {
    rel_under_src.components().any(|c| c.as_os_str() == "tests")
        || rel_under_src
            .file_name()
            .is_some_and(|name| name == "tests.rs")
}

/// Strip a trailing `//` line comment without breaking on `//` inside double-quoted
/// string literals.
fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
        } else if b == b'"' {
            in_str = true;
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        } else {
            i += 1;
        }
    }
    line
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// True if `code` (already stripped of `//` comments) contains a `#[cfg(...)]`
/// attribute mentioning the `test` predicate.
fn has_cfg_test_attr(code: &str) -> bool {
    let compact: String = code.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bytes = compact.as_bytes();
    let mut search = 0;
    while let Some(rel) = compact[search..].find("#[cfg(") {
        let start = search + rel + "#[cfg(".len();
        let mut depth = 1usize;
        let mut end = start;
        while end < bytes.len() && depth > 0 {
            match bytes[end] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            end += 1;
        }
        let inner = &compact[start..end.saturating_sub(1)];
        let ib = inner.as_bytes();
        let mut pos = 0;
        while let Some(hit) = inner[pos..].find("test") {
            let at = pos + hit;
            let before_ok = at == 0 || !is_ident_byte(ib[at - 1]);
            let after = at + 4;
            let after_ok = after == ib.len() || !is_ident_byte(ib[after]);
            if before_ok && after_ok {
                return true;
            }
            pos = after;
        }
        search = end;
    }
    false
}

/// Strip a trailing `//` line comment and blank out double-quoted string
/// contents so assertions or error messages naming a forbidden token do not
/// trigger false positives.
fn code_without_comments_or_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut in_str = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
                out.push('"');
            }
        } else if ch == '"' {
            in_str = true;
            out.push('"');
        } else if ch == '/' && chars.peek() == Some(&'/') {
            break;
        } else {
            out.push(ch);
        }
    }
    out
}

fn find_sleep_violations(rel: &Path, text: &str) -> Vec<String> {
    let needle = concat!("thread::", "sleep");
    let mut violations = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let code = code_without_comments_or_strings(line);
        if code.contains(needle) {
            violations.push(format!("{}:{}: {}", rel.display(), idx + 1, line.trim()));
        }
    }
    violations
}

fn find_cfg_test_violations(rel_under_src: &Path, text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut violations = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let code = strip_line_comment(line).trim();
        if !has_cfg_test_attr(code) {
            continue;
        }
        let same_line_rest = code
            .rfind(']')
            .map(|pos| code[pos + 1..].trim())
            .unwrap_or("");
        let item = if !same_line_rest.is_empty() {
            same_line_rest
        } else {
            lines[idx + 1..]
                .iter()
                .map(|next| strip_line_comment(next).trim())
                .find(|next| !next.is_empty() && !next.starts_with("#["))
                .unwrap_or("")
        };
        let allowed = item == "mod tests;"
            || (rel_under_src == Path::new("lib.rs") && item == "extern crate self as vitri;");
        if !allowed {
            violations.push(format!(
                "src/{}:{}: {} -> {}",
                rel_under_src.display(),
                idx + 1,
                code,
                item
            ));
        }
    }
    violations
}

#[test]
fn no_thread_sleep_in_source_or_tests() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);
    collect_rs_files(&root.join("tests"), &mut files);
    assert!(
        files.len() >= 50,
        "expected at least 50 Rust files, found {}",
        files.len()
    );

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        violations.extend(find_sleep_violations(rel, &text));
    }
    assert!(
        violations.is_empty(),
        "thread::sleep violates CONTRIBUTING.md § Tests:\n{}",
        violations.join("\n")
    );
}

#[test]
fn production_files_contain_no_cfg_test_items_outside_mod_tests() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src, &mut files);

    let mut checked = 0usize;
    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(&src).expect("under src/");
        if is_test_source(rel) {
            continue;
        }
        checked += 1;
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        violations.extend(find_cfg_test_violations(rel, &text));
    }
    assert!(
        checked >= 40,
        "expected at least 40 production Rust files, found {checked}"
    );
    assert!(
        violations.is_empty(),
        "production files contain disallowed #[cfg(test)] items (CONTRIBUTING.md § Tests):\n{}",
        violations.join("\n")
    );
}

#[test]
fn hygiene_scanners_catch_violations_and_allow_documented_exceptions() {
    let sleep_code = concat!("fn f() { std::", "thread::", "sleep(d); }\n");
    assert_eq!(
        find_sleep_violations(Path::new("a.rs"), sleep_code).len(),
        1
    );
    let sleep_comment = concat!("// no ", "thread::", "sleep here\n");
    assert!(find_sleep_violations(Path::new("a.rs"), sleep_comment).is_empty());
    let sleep_string = concat!("let s = \"", "thread::", "sleep\";\n");
    assert!(find_sleep_violations(Path::new("a.rs"), sleep_string).is_empty());

    let allowed = "#[cfg(test)]\nmod tests;\n";
    assert!(find_cfg_test_violations(Path::new("foo.rs"), allowed).is_empty());
    let allowed_lib = "#[cfg(test)]\nextern crate self as vitri;\n#[cfg(test)]\nmod tests;\n";
    assert!(find_cfg_test_violations(Path::new("lib.rs"), allowed_lib).is_empty());

    let bad_fn = "#[cfg(test)]\nfn helper() {}\n";
    assert_eq!(
        find_cfg_test_violations(Path::new("foo.rs"), bad_fn).len(),
        1
    );
    let bad_inline = "#[cfg(all(test, unix))] pub(super) fn helper() {}\n";
    assert_eq!(
        find_cfg_test_violations(Path::new("foo.rs"), bad_inline).len(),
        1
    );
    let bad_extern_outside_lib = "#[cfg(test)]\nextern crate self as vitri;\n";
    assert_eq!(
        find_cfg_test_violations(Path::new("foo.rs"), bad_extern_outside_lib).len(),
        1
    );
}
