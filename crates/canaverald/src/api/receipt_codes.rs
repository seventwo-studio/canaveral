//! Drift test for the codes clients may treat as establishing a mutation's outcome.
//!
//! OpenAPI lists them under `components.schemas.ErrorCode.x-canaveral-establishes-outcome`
//! and the TypeScript SDK is generated from that list. A code establishes an operation's
//! outcome only if the daemon can return it solely from the receipt lookup or from a
//! rejection it records in the receipt. This test over-approximates every code that can
//! be returned earlier: it scans the server code of this crate (not the CLI, which is a
//! client of the API), conversions, and the call graph of the domain's `admit`, which holds
//! every check that runs before the receipt lookup. It fails if a listed code appears there
//! or is one `apply_command` returns after the lookup without recording it.
//!
//! The scan resolves calls by name, so it errs towards finding more early codes: a call
//! reaches every function of that name that Rust's privacy rules let the caller see (from
//! the daemon, the domain's `pub` functions and trait methods; inside a crate, anything but
//! another module's private functions). It stops only at `apply`, `apply_command` and the
//! domain's two `prepare` functions, which run from the receipt lookup onwards.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

struct Function {
    file: String,
    body: String,
    /// Callable from another crate: `pub fn`, or a method of a trait implementation.
    public: bool,
    /// Private to its module and that module's descendants, as Rust's privacy rules make it.
    private: bool,
}

/// A source file's module path, such as `canaveral-domain/apply/mutation`.
fn module(file: &str) -> String {
    let path = file.replacen("/src/", "/", 1);
    let path = path.trim_end_matches(".rs");
    path.strip_suffix("/lib")
        .or_else(|| path.strip_suffix("/main"))
        .unwrap_or(path)
        .to_owned()
}

impl Function {
    /// Whether code in `file` may call this function, by crate and module privacy.
    fn visible_from(&self, file: &str) -> bool {
        let same_crate = file.split('/').next() == self.file.split('/').next();
        if !same_crate {
            return self.public;
        }
        let home = module(&self.file);
        !self.private || module(file) == home || module(file).starts_with(&format!("{home}/"))
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("source directory") {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Blank comments and the contents of string and character literals, keeping lifetimes.
fn clean(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    while i < bytes.len() {
        let rest = &bytes[i..];
        if rest.starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if rest.starts_with(b"/*") {
            let mut depth = 0;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(' ');
        } else if (rest[0] == b'r' || rest.starts_with(b"br"))
            && (i == 0 || !ident(bytes[i - 1]))
            && {
                let start = if rest[0] == b'b' { 2 } else { 1 };
                let hashes = rest[start..].iter().take_while(|&&b| b == b'#').count();
                rest.get(start + hashes) == Some(&b'"')
            }
        {
            let start = if rest[0] == b'b' { 2 } else { 1 };
            let hashes = rest[start..].iter().take_while(|&&b| b == b'#').count();
            let mut terminator = vec![b'"'];
            terminator.extend(std::iter::repeat_n(b'#', hashes));
            i += start + hashes + 1;
            while i < bytes.len() && !bytes[i..].starts_with(&terminator) {
                i += 1;
            }
            i += terminator.len();
            out.push_str("\"\"");
        } else if rest[0] == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
            out.push_str("\"\"");
        } else if rest[0] == b'\''
            && (rest.get(1) == Some(&b'\\')
                || (rest.len() > 2 && rest[2] == b'\'')
                || (rest.len() > 1 && !rest[1].is_ascii() && {
                    let ch = source[i + 1..].chars().next().expect("character");
                    source.as_bytes().get(i + 1 + ch.len_utf8()) == Some(&b'\'')
                }))
        {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
            out.push_str("' '");
        } else {
            let ch = source[i..].chars().next().expect("character");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// The index just past the brace block that opens at `open`.
fn block_end(text: &str, open: usize) -> usize {
    let mut depth = 0usize;
    for (offset, b) in text.as_bytes()[open..].iter().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return open + offset + 1;
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces");
}

/// Remove test-only modules, functions, imports and aliases.
fn strip_test_items(mut text: String) -> String {
    let marker = "#[cfg(test)]";
    let mut from = 0;
    while let Some(found) = text[from..].find(marker) {
        let start = from + found;
        let after = start + marker.len();
        let rest = text[after..].trim_start();
        let item = after + (text[after..].len() - rest.len());
        let words: Vec<&str> = rest
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|word| !word.is_empty())
            .take(4)
            .collect();
        let kind = words
            .iter()
            .find(|word| !matches!(**word, "pub" | "crate" | "super" | "async"));
        let end = match kind.copied() {
            Some("mod" | "fn") => {
                let semicolon = text[item..].find(';').map(|i| item + i);
                let brace = text[item..].find('{').map(|i| item + i);
                match (semicolon, brace) {
                    (Some(semicolon), Some(brace)) if semicolon < brace => semicolon + 1,
                    (_, Some(brace)) => block_end(&text, brace),
                    (Some(semicolon), None) => semicolon + 1,
                    (None, None) => panic!("unterminated test item"),
                }
            }
            Some("use" | "type") => item + text[item..].find(';').expect("item end") + 1,
            _ => {
                from = after;
                continue;
            }
        };
        text.replace_range(start..end, " ");
        from = start;
    }
    text
}

/// Byte ranges of `impl Trait for Type` blocks, whose methods other crates can call.
fn trait_impls(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find("impl") {
        let start = from + found;
        from = start + 4;
        let boundary =
            |b: Option<&u8>| b.is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'));
        if !boundary(start.checked_sub(1).and_then(|i| bytes.get(i))) || !boundary(bytes.get(from))
        {
            continue;
        }
        let Some(open) = text[from..].find(['{', ';']).map(|i| from + i) else {
            break;
        };
        if bytes[open] == b'{' && text[from..open].contains(" for ") {
            ranges.push((open, block_end(text, open)));
        }
    }
    ranges
}

fn functions(file: &str, text: &str, out: &mut BTreeMap<String, Vec<Function>>) {
    let bytes = text.as_bytes();
    let impls = trait_impls(text);
    let mut from = 0;
    while let Some(found) = text[from..].find("fn ") {
        let start = from + found;
        from = start + 3;
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }
        let name: String = text[from..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        let mut depth = 0i32;
        let mut open = None;
        for (offset, b) in bytes[from..].iter().enumerate() {
            match b {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b';' if depth == 0 => break,
                b'{' if depth == 0 => {
                    open = Some(from + offset);
                    break;
                }
                _ => {}
            }
        }
        let Some(open) = open else { continue };
        let end = block_end(text, open);
        let line = &text[text[..start]
            .rfind(['\n', ';', '{', '}'])
            .map_or(0, |i| i + 1)..start];
        let in_trait_impl = impls
            .iter()
            .any(|(open, end)| (*open..*end).contains(&start));
        // Attributes and qualifiers may precede `pub` on the same line.
        let public = line.split_whitespace().any(|word| word == "pub") || in_trait_impl;
        let private =
            !line.split_whitespace().any(|word| word.starts_with("pub")) && !in_trait_impl;
        out.entry(name).or_default().push(Function {
            file: file.to_owned(),
            body: text[open..end].to_owned(),
            public,
            private,
        });
    }
}

fn codes(body: &str) -> impl Iterator<Item = String> + '_ {
    body.match_indices("ErrorCode::")
        .map(move |(index, marker)| {
            body[index + marker.len()..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        })
}

fn identifiers(body: &str) -> BTreeSet<&str> {
    body.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .collect()
}

fn pascal(code: &str) -> String {
    code.split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        })
        .collect()
}

struct Scan {
    functions: BTreeMap<String, Vec<Function>>,
    daemon: PathBuf,
}

fn scan() -> Scan {
    let daemon = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let crates = daemon.parent().expect("crates directory").to_owned();
    let mut functions_by_name = BTreeMap::new();
    for dir in [crates.join("canaveral-domain/src"), daemon.join("src")] {
        let mut files = Vec::new();
        rust_files(&dir, &mut files);
        for path in files {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let client = path.starts_with(daemon.join("src/cli"))
                || matches!(name, "cli.rs" | "install_cli.rs");
            if client
                || name.ends_with("tests.rs")
                || name == "testing.rs"
                || name == "receipt_codes.rs"
            {
                continue;
            }
            let text =
                strip_test_items(clean(&std::fs::read_to_string(&path).expect("read source")));
            let relative = path
                .strip_prefix(&crates)
                .expect("crate path")
                .to_string_lossy()
                .replace('\\', "/");
            functions(&relative, &text, &mut functions_by_name);
        }
    }
    Scan {
        functions: functions_by_name,
        daemon,
    }
}

/// Functions from the receipt lookup onwards. Pre-receipt code never reaches them.
fn after_receipt_lookup(name: &str, function: &Function) -> bool {
    matches!(
        (function.file.as_str(), name),
        ("canaveral-domain/src/apply.rs", "apply" | "apply_command")
            | (
                "canaveral-domain/src/apply/mutation.rs"
                    | "canaveral-domain/src/apply/mutation/cluster.rs",
                "prepare"
            )
    )
}

impl Scan {
    /// Every code mentioned in the HTTP adapter, in conversions, or in the call graph of
    /// the domain's pre-receipt checks, with one call chain that reaches each mention.
    fn pre_receipt_codes(&self) -> BTreeMap<String, Vec<String>> {
        type Key = (String, usize);
        let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut queue: Vec<Key> = Vec::new();
        for (name, functions) in &self.functions {
            for (index, function) in functions.iter().enumerate() {
                let root = function.file.starts_with("canaverald/")
                    || name == "from"
                    || (function.file == "canaveral-domain/src/apply.rs" && name == "admit")
                    || (function.file == "canaveral-domain/src/apply/maintenance.rs"
                        && name == "advance");
                if root {
                    queue.push((name.clone(), index));
                }
            }
        }
        queue.reverse();
        let mut caller: BTreeMap<Key, Key> = BTreeMap::new();
        let mut visited = BTreeSet::new();
        let label = |(name, index): &Key| format!("{}::{name}", self.functions[name][*index].file);
        while let Some(key) = queue.pop() {
            if !visited.insert(key.clone()) {
                continue;
            }
            let function = &self.functions[&key.0][key.1];
            for code in codes(&function.body) {
                let mut chain = vec![label(&key)];
                let mut current = &key;
                while let Some(parent) = caller.get(current) {
                    chain.push(label(parent));
                    current = parent;
                }
                found.entry(code).or_default().push(chain.join(" <- "));
            }
            for word in identifiers(&function.body) {
                let Some(callees) = self.functions.get(word) else {
                    continue;
                };
                for (index, candidate) in callees.iter().enumerate() {
                    let reachable = candidate.visible_from(&function.file);
                    let next = (word.to_owned(), index);
                    if reachable
                        && !after_receipt_lookup(word, candidate)
                        && !visited.contains(&next)
                    {
                        caller.entry(next.clone()).or_insert_with(|| key.clone());
                        queue.push(next);
                    }
                }
            }
        }
        found
    }

    /// Codes `apply_command` returns itself after the lookup without recording them.
    fn unrecorded_after_lookup(&self) -> BTreeSet<String> {
        let apply = self.functions["apply_command"]
            .iter()
            .find(|f| f.file == "canaveral-domain/src/apply.rs")
            .expect("apply_command");
        codes(&apply.body)
            .filter(|code| code != "OperationConflict")
            .collect()
    }
}

fn establishing_codes(daemon: &Path) -> (Vec<String>, BTreeSet<String>) {
    let contract: serde_yaml_ng::Value = serde_yaml_ng::from_str(
        &std::fs::read_to_string(daemon.join("../../api/openapi.yaml")).expect("read OpenAPI"),
    )
    .expect("parse OpenAPI");
    let schema = &contract["components"]["schemas"]["ErrorCode"];
    let strings = |value: &serde_yaml_ng::Value| -> Vec<String> {
        value
            .as_sequence()
            .expect("a list of codes")
            .iter()
            .map(|code| code.as_str().expect("a code").to_owned())
            .collect()
    };
    (
        strings(&schema["x-canaveral-establishes-outcome"]),
        strings(&schema["enum"]).into_iter().collect(),
    )
}

#[test]
fn establishing_codes_are_unreachable_before_the_receipt_lookup() {
    let scan = scan();
    let early = scan.pre_receipt_codes();
    // The scan must see the guards it is meant to see, or it proves nothing.
    for expected in [
        "StaleIncarnation",
        "Unauthenticated",
        "InvalidCredentials",
        "Forbidden",
        "NotFound",
        "InvalidRequest",
        "UntrustedCertificateIssuer",
        "RateLimited",
    ] {
        assert!(
            early.contains_key(expected),
            "scan missed {expected}: {early:?}"
        );
    }
    let unrecorded = scan.unrecorded_after_lookup();
    assert!(unrecorded.contains("ReceiptQuotaExceeded"));
    let (establishing, known) = establishing_codes(&scan.daemon);
    assert!(!establishing.is_empty());
    assert!(establishing.contains(&"operation_conflict".to_owned()));
    let mut problems = Vec::new();
    for code in &establishing {
        let variant = pascal(code);
        if !known.contains(code) {
            problems.push(format!("{code} is not an ErrorCode"));
        }
        if let Some(sites) = early.get(&variant) {
            problems.push(format!(
                "{code} can be returned before the receipt lookup: {}",
                sites.join("; ")
            ));
        }
        if unrecorded.contains(&variant) {
            problems.push(format!(
                "{code} is returned after the lookup without a receipt"
            ));
        }
    }
    let table: Vec<String> = known
        .iter()
        .map(|code| {
            let variant = pascal(code);
            let place = if early.contains_key(&variant) {
                "before receipt lookup"
            } else if unrecorded.contains(&variant) {
                "after lookup, unrecorded"
            } else if code == "operation_conflict" {
                "receipt lookup"
            } else {
                "recorded after lookup"
            };
            format!(
                "{code}: {place}, establishing={}",
                establishing.contains(code)
            )
        })
        .collect();
    println!("{}", table.join("\n"));
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_scan_finds_codes_in_test_free_call_graphs() {
    let source = r#"
        // fn hidden() { ErrorCode::Commented }
        fn root() -> u8 { let _ = "fn quoted() { ErrorCode::Quoted }"; helper(); b'{' }
        fn helper() { if x { ErrorCode::Reached } }
        fn unrelated() { ErrorCode::Unreached }
        #[cfg(test)]
        mod tests { fn root() { ErrorCode::TestOnly } }
    "#;
    let text = strip_test_items(clean(source));
    let mut found = BTreeMap::new();
    functions("canaverald/src/sample.rs", &text, &mut found);
    assert_eq!(
        found.keys().collect::<Vec<_>>(),
        ["helper", "root", "unrelated"]
    );
    let root = &found["root"][0].body;
    assert!(identifiers(root).contains("helper"));
    assert_eq!(
        codes(&found["helper"][0].body).collect::<Vec<_>>(),
        ["Reached"]
    );
    assert!(!text.contains("TestOnly") && !text.contains("Quoted") && !text.contains("Commented"));
    assert_eq!(pascal("stale_incarnation"), "StaleIncarnation");
}
