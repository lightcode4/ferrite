//! Repository chores that are not part of the shipped product.
//!
//! `cargo xtask spec-lint` is INV-7 with teeth: every `F-xxx` in `SPEC.md` maps to exactly one
//! `T-xxx`, and that test actually exists in a suite. It reads the tables in §4, so the SPEC
//! remains the single source of truth.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("spec-lint") => {
            let strict = args.any(|a| a == "--strict");
            match spec_lint(strict) {
                Ok(0) => std::process::ExitCode::SUCCESS,
                Ok(n) => {
                    eprintln!("spec-lint: {n} problem(s)");
                    std::process::ExitCode::FAILURE
                }
                Err(e) => {
                    eprintln!("spec-lint: {e}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        Some(other) => {
            eprintln!("xtask: unknown task {other:?}\\n  spec-lint   check every F-xxx has one T-xxx and a test");
            std::process::ExitCode::from(2)
        }
        None => {
            eprintln!("usage: cargo xtask spec-lint");
            std::process::ExitCode::from(2)
        }
    }
}

fn repo_root() -> PathBuf {
    // xtask lives one directory under the root; cargo runs it from the workspace root anyway.
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace root").to_path_buf()
}

fn spec_lint(strict: bool) -> Result<usize, String> {
    let root = repo_root();
    let spec = std::fs::read_to_string(root.join("SPEC.md"))
        .map_err(|e| format!("cannot read SPEC.md: {e}"))?;
    let features = std::fs::read_to_string(root.join("features.md"))
        .map_err(|e| format!("cannot read features.md: {e}"))?;

    // 1. Which features does the product list?
    let mut declared = BTreeMap::new();
    for line in features.lines() {
        if let Some(rest) = line.strip_prefix("| F-") {
            if let Some(id) = rest.split('|').next() {
                let id = format!("F-{}", id.trim());
                declared.insert(id, ());
            }
        }
    }

    // 2. Which ones does the SPEC pin to one test, and where? Only the last two columns count:
    //    the acceptance text mentions many things in backticks that are not suites.
    let mut covered: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut problems = 0usize;
    for line in spec.lines() {
        let Some(cells) = row_cells(line) else { continue };
        let Some(feature) = cells.iter().find(|c| c.starts_with("F-")) else { continue };
        if cells.len() < 4 {
            println!("{feature}: row has {} columns, expected 4", cells.len());
            problems += 1;
            continue;
        }
        let test_spans = backticked(cells[cells.len() - 2]);
        let test_ids: Vec<&String> = test_spans.iter().filter(|t| t.starts_with("T-")).collect();
        let fns: Vec<&String> = test_spans.iter().filter(|t| t.starts_with("t_")).collect();
        let suites = backticked(cells[cells.len() - 1]);

        if test_ids.len() != 1 || fns.len() != 1 {
            println!("{feature}: test column names {} ids and {} functions, expected one each", test_ids.len(), fns.len());
            problems += 1;
            continue;
        }
        if suites.len() != 1 {
            println!("{feature}: suite column names {} suites, expected one", suites.len());
            problems += 1;
            continue;
        }
        covered.insert(feature.to_string(), (fns[0].clone(), suites[0].clone()));
    }

    // 3. Every feature is covered, and nothing is covered that the product does not claim.
    for feature in declared.keys() {
        if !covered.contains_key(feature) {
            println!("{feature}: in features.md but not in SPEC.md");
            problems += 1;
        }
    }
    for feature in covered.keys() {
        if !declared.contains_key(feature) {
            println!("{feature}: in SPEC.md but not in features.md");
            problems += 1;
        }
    }

    // 4. Every named test exists as a `fn` in the tree (unit tests included). Missing tests in
    //    a suite that needs a signed module, a real device or a release machine are *pending*:
    //    reported, but they only fail the lint under `--strict` (which is what CI will run once
    //    those suites exist).
    let mut corpus = String::new();
    collect_rs(&root.join("crates"), &mut corpus);
    let mut pending = 0usize;
    for (feature, (fn_name, suite)) in &covered {
        if corpus.contains(&format!("fn {fn_name}(")) {
            continue;
        }
        let platform_bound = matches!(suite.as_str(), "e2e_mount" | "e2e_write" | "gate");
        if platform_bound {
            println!("pending: {feature} ({suite}) has no test yet");
            pending += 1;
        } else {
            println!("{feature}: names `{fn_name}` in suite `{suite}`, which no `fn` defines");
            problems += 1;
        }
    }

    let implemented = covered.len();
    println!(
        "spec-lint: {} features declared, {} pinned to a test, {} pending (platform), {} problems",
        declared.len(),
        implemented,
        pending,
        problems
    );
    if pending > 0 && strict {
        problems += pending;
    }
    Ok(problems)
}

fn row_cells(line: &str) -> Option<Vec<&str>> {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') {
        return None;
    }
    let mut cells: Vec<&str> = trimmed.split('|').skip(1).map(|c| c.trim()).collect();
    // A markdown row ends with `|`, so the split leaves one empty trailing cell.
    if cells.last() == Some(&"") {
        cells.pop();
    }
    if cells.len() < 4 {
        return None;
    }
    Some(cells)
}

/// Every `` `...` `` span in a cell.
fn backticked(cell: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = cell;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else { break };
        out.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    out
}

fn collect_rs(dir: &Path, out: &mut String) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().map(|x| x == "rs").unwrap_or(false) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push_str(&text);
                out.push('\n');
            }
        }
    }
}
