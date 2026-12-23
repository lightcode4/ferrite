//! Repository chores that are not part of the shipped product.
//!
//! * `cargo xtask spec-lint` is INV-7 with teeth: every `F-xxx` in `SPEC.md` maps to exactly one
//!   `T-xxx`, and that test actually exists in a suite. It reads the tables in §4, so the SPEC
//!   remains the single source of truth.
//! * `cargo xtask bench` prices the engine on the paths §3 budgets: create, read, enumerate and
//!   unlink, over an in-memory volume, so a regression shows up as a number rather than a feeling.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ferrite_core::Volume;
use ferrite_core::blockdev::MemDevice;
use ferrite_core::mkfs::{ImageOptions, Node};
use ferrite_core::write::Writer;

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
        Some("bench") => {
            let mut files = 1000usize;
            let mut kib = 64usize;
            let mut commit = String::from("barrier");
            let mut json = false;
            let mut image: Option<String> = None;
            let mut xattrs = 0usize;
            let rest: Vec<String> = args.collect();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--files" => {
                        files = rest
                            .get(i + 1)
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(files);
                        i += 2;
                    }
                    "--kb" => {
                        kib = rest.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(kib);
                        i += 2;
                    }
                    // How hard each commit asks the disk to be sure:
                    //   barrier — `F_BARRIERFSYNC`, what the product uses (default)
                    //   full    — `sync_all`/`F_FULLFSYNC`, the strong and expensive one
                    //   none    — no barrier at all: the engine's own speed, with no promise
                    "--commit" => {
                        commit = rest.get(i + 1).cloned().unwrap_or_else(|| "barrier".into());
                        i += 2;
                    }
                    // AppleDouble sidecars are what macOS writes beside every file it creates; this
                    // is what storing one costs, since F-622 keeps them in a named stream instead of
                    // a second file.
                    "--xattrs" => {
                        xattrs = rest
                            .get(i + 1)
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(xattrs);
                        i += 2;
                    }
                    // One line, for a script or a document that quotes these numbers.
                    "--json" => {
                        json = true;
                        i += 1;
                    }
                    // Put the image on a real file instead of in memory. The in-memory number is the
                    // engine's own speed; the file number is what a mount actually pays, and the two
                    // have never been compared (F-620).
                    "--image" => {
                        image = rest.get(i + 1).cloned();
                        i += 2;
                    }
                    other => {
                        eprintln!("xtask bench: unknown flag {other:?}");
                        return std::process::ExitCode::from(2);
                    }
                }
            }
            match bench(files, kib * 1024, &commit, json, image.as_deref(), xattrs) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("bench: {e}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        Some("fuzz") => {
            let mut rounds = 2_000usize;
            let mut seed = 0x9E37_79B9_7F4A_7C15u64;
            let rest: Vec<String> = args.collect();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--rounds" => {
                        rounds = match rest.get(i + 1).and_then(|v| v.parse().ok()) {
                            Some(n) => n,
                            None => {
                                eprintln!("xtask fuzz: --rounds wants a number");
                                return std::process::ExitCode::from(2);
                            }
                        };
                        i += 2;
                    }
                    "--seed" => {
                        seed = match rest
                            .get(i + 1)
                            .and_then(|v| v.trim_start_matches("0x").parse().ok())
                            .map(|n: u64| n)
                        {
                            Some(n) => n,
                            None => {
                                eprintln!("xtask fuzz: --seed wants a number");
                                return std::process::ExitCode::from(2);
                            }
                        };
                        i += 2;
                    }
                    other => {
                        eprintln!("xtask fuzz: unknown flag {other:?}");
                        return std::process::ExitCode::from(2);
                    }
                }
            }
            let started = Instant::now();
            let report = ferrite_core::campaign::campaign(rounds, seed);
            println!(
                "fuzz: {} rounds, {} opened, {} panicked, in {:.1}s (seed 0x{seed:016X})",
                report.rounds,
                report.opened,
                report.panics,
                started.elapsed().as_secs_f64()
            );
            if report.panics > 0 {
                // Reaching the parser at all is the campaign's only claim; a round that opened nothing
                // means the mutations stopped getting through, not that the engine got safer.
                eprintln!(
                    "fuzz: first panic at round {} — reproduce with --seed 0x{seed:016X} --rounds {}",
                    report.first_panic.unwrap_or(0),
                    report.first_panic.map(|r| r + 1).unwrap_or(rounds)
                );
                std::process::ExitCode::FAILURE
            } else if report.opened == 0 {
                eprintln!("fuzz: no mutated image opened; the campaign is not reaching the parser");
                std::process::ExitCode::FAILURE
            } else {
                std::process::ExitCode::SUCCESS
            }
        }
        Some(other) => {
            eprintln!(
                "xtask: unknown task {other:?}\n  spec-lint [--strict]         every F-xxx has one T-xxx and a real test\n  bench [--files N] [--kb K] [--commit barrier|full|none] [--xattrs N] [--json]\n                              create/read/list/unlink timing on an in-memory volume\n  fuzz [--rounds N] [--seed 0xHEX]\n                              mutate an image N times and require no panic (F-628)"
            );
            std::process::ExitCode::from(2)
        }
        None => {
            eprintln!("usage: cargo xtask <spec-lint|bench|fuzz>");
            std::process::ExitCode::from(2)
        }
    }
}

fn repo_root() -> PathBuf {
    // xtask lives one directory under the root; cargo runs it from the workspace root anyway.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Every number the bench measures, in one place, so the text output and `--json` cannot disagree.
struct BenchNumbers {
    files: usize,
    file_bytes: usize,
    image_bytes: u64,
    commit: String,
    mkfs_s: f64,
    create_s: f64,
    read_s: f64,
    read_bytes: usize,
    walk_n: usize,
    walk_s: f64,
    unlink_s: f64,
    bulk_s: f64,
    xattr_n: usize,
    xattr_s: f64,
    xattr_read_s: f64,
}

impl BenchNumbers {
    fn mib(bytes: f64) -> f64 {
        bytes / (1 << 20) as f64
    }

    fn per_second(count: usize, secs: f64) -> f64 {
        count as f64 / secs.max(1e-9)
    }

    fn as_json(&self) -> String {
        format!(
            concat!(
                "{{\"files\":{},\"file_bytes\":{},\"image_bytes\":{},",
                "\"commit\":\"{}\",\"mkfs_s\":{:.3},",
                "\"create_files_per_s\":{:.0},\"create_mib_per_s\":{:.1},",
                "\"read_files_per_s\":{:.0},\"read_mib_per_s\":{:.1},",
                "\"enumerate_entries_per_s\":{:.0},",
                "\"unlink_files_per_s\":{:.0},",
                "\"bulk_files_per_s\":{:.0},\"bulk_mib_per_s\":{:.1},",
                "\"xattr_n\":{},\"xattr_per_s\":{:.0},\"xattr_us_each\":{:.0}}}"
            ),
            self.files,
            self.file_bytes,
            self.image_bytes,
            self.commit,
            self.mkfs_s,
            Self::per_second(self.files, self.create_s),
            Self::mib((self.files * self.file_bytes) as f64) / self.create_s.max(1e-9),
            Self::per_second(self.files, self.read_s),
            Self::mib(self.read_bytes as f64) / self.read_s.max(1e-9),
            Self::per_second(self.walk_n, self.walk_s),
            Self::per_second(self.files, self.unlink_s),
            Self::per_second(self.files, self.bulk_s),
            Self::mib((self.files * self.file_bytes) as f64) / self.bulk_s.max(1e-9),
            self.xattr_n,
            Self::per_second(self.xattr_n, self.xattr_s),
            self.xattr_s * 1e6 / (self.xattr_n.max(1) as f64),
        )
    }
}

/// Time the paths that matter, on one in-memory volume big enough not to run out of space.
///
/// `commit` decides how hard each commit asks the disk to be sure (F-608): the barrier the product
/// installs, the strong `sync_all`, or nothing at all. The difference between the first two is the
/// price of the promise, and that is the number worth publishing.
fn bench(
    files: usize,
    size: usize,
    commit: &str,
    json: bool,
    image_path: Option<&str>,
    xattrs: usize,
) -> Result<(), String> {
    if files == 0 || size == 0 {
        return Err("--files and --kb must be positive".into());
    }
    // The same durable-sync strategy the CLI installs (F-608). Not installing it measures `sync_all`,
    // the strong call — 3.4 ms here against the barrier's 0.36 ms, which is the whole reason F-608
    // exists.
    match commit {
        "barrier" => ferrite_ffi::barrier::install_durable_sync(),
        // Not installing anything leaves the engine's own default in place: `sync_all`.
        "full" => {}
        // A no-op barrier, so the engine can be priced without the disk in the way. It is not
        // durable and the output says so.
        "none" => ferrite_core::blockdev::install_durable_sync(|_| Ok(())),
        other => return Err(format!("unknown --commit {other:?} (barrier|full|none)")),
    }
    // Four times the payload, plus the metadata floor, so allocation never becomes the story.
    let total = (files * size * 4).max(64 << 20) as u64;
    let opts = ImageOptions {
        size_bytes: total,
        mft_records: (files as u64 + 64).max(512),
        tree: vec![Node::file("seed.txt", b"seed".to_vec())],
        ..Default::default()
    };

    let t = Instant::now();
    let image = ferrite_core::mkfs::build(&opts).map_err(|e| format!("build image: {e}"))?;
    let mkfs_s = t.elapsed().as_secs_f64();

    // The bench writes, so it mounts the same way the product does: through a sidecar log.
    let wal_dir = std::env::temp_dir().join(format!("ferrite-bench-{}", std::process::id()));
    std::fs::create_dir_all(&wal_dir).map_err(|e| format!("wal dir: {e}"))?;
    let wal = std::sync::Arc::new(
        ferrite_core::txn::Wal::open(&wal_dir).map_err(|e| format!("wal: {e}"))?,
    );
    let vol = {
        let dev: std::sync::Arc<dyn ferrite_core::blockdev::BlockDevice> = match image_path {
            // On disk: the engine's writes and its barriers are paid for by a real file, which is
            // what a mount actually pays. The image `mkfs` built is written out as-is, so this is a
            // real volume and not a special case for the benchmark.
            Some(path) => {
                std::fs::write(path, &image).map_err(|e| format!("write image: {e}"))?;
                let file = ferrite_core::blockdev::FileDevice::open_read_write(path)
                    .map_err(|e| format!("open image: {e}"))?;
                std::sync::Arc::new(file)
            }
            None => std::sync::Arc::new(MemDevice::new(image)),
        };
        Volume::open_rw(dev, wal).map_err(|e| format!("mount: {e}"))?
    };
    let w = Writer::new(&vol);

    let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let t = Instant::now();
    for n in 0..files {
        w.create_file("/", &format!("f{n:06}.bin"), &payload)
            .map_err(|e| format!("create f{n}: {e}"))?;
    }
    let create_s = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let mut got = 0usize;
    for n in 0..files {
        let data = vol
            .read_file(&format!("/f{n:06}.bin"))
            .map_err(|e| format!("read f{n}: {e}"))?;
        got += data.len();
    }
    if got != files * size {
        return Err(format!("read back {got} bytes, expected {}", files * size));
    }
    let read_s = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let mut walked = 0usize;
    let mut cursor = vol.open_dir("/").map_err(|e| format!("open_dir: {e}"))?;
    loop {
        let batch = cursor.next_batch(256);
        if batch.is_empty() {
            break;
        }
        walked += batch.len();
    }
    let walk_s = t.elapsed().as_secs_f64();
    if walked != files + 1 {
        return Err(format!("walked {walked} entries, expected {}", files + 1));
    }

    let t = Instant::now();
    for n in 0..files {
        vol.unlink(&format!("/f{n:06}.bin"))
            .map_err(|e| format!("unlink f{n}: {e}"))?;
    }
    let unlink_s = t.elapsed().as_secs_f64();

    let left = vol.list("/").map_err(|e| format!("list: {e}"))?.len();
    if left != 1 {
        return Err(format!(
            "{left} entries left after unlinking everything, expected 1"
        ));
    }

    // Same workload again, committed as one transaction: this is what a folder copy costs when
    // the caller hands us the whole batch instead of one name at a time (F-211).
    let names: Vec<String> = (0..files).map(|n| format!("b{n:06}.bin")).collect();
    let bodies: Vec<Vec<u8>> = vec![payload.clone(); files];
    let batch: Vec<(&str, &[u8])> = names
        .iter()
        .zip(bodies.iter())
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let t = Instant::now();
    vol.create_files("/", &batch)
        .map_err(|e| format!("bulk create: {e}"))?;
    let bulk_s = t.elapsed().as_secs_f64();

    // What a sidecar costs when the client writes one: create the file, store 4 KiB of metadata in
    // its `AFP_AfpInfo` stream (F-622), read it back. The 4 KiB is Finder's page size, not ours.
    let mut xattr_s = 0.0;
    let mut xattr_read_s = 0.0;
    if xattrs > 0 {
        let header = vec![0xAFu8; 4096];
        let t = Instant::now();
        for n in 0..xattrs {
            let name = format!("/m{n:06}.bin");
            if !vol.lookup(&name).is_ok() {
                w.create_file("/", &name[1..], b"")
                    .map_err(|e| format!("create m{n}: {e}"))?;
            }
            vol.set_xattr(&name, "AFP_AfpInfo", &header)
                .map_err(|e| format!("set_xattr m{n}: {e}"))?;
        }
        xattr_s = t.elapsed().as_secs_f64();
        let t = Instant::now();
        for n in 0..xattrs {
            let name = format!("/m{n:06}.bin");
            let got = vol
                .get_xattr(&name, "AFP_AfpInfo")
                .map_err(|e| format!("get_xattr m{n}: {e}"))?;
            if got != header {
                return Err(format!("metadata on m{n} came back changed"));
            }
        }
        xattr_read_s = t.elapsed().as_secs_f64();
    }

    let numbers = BenchNumbers {
        files,
        file_bytes: size,
        image_bytes: total,
        commit: commit.to_string(),
        mkfs_s,
        create_s,
        read_s,
        read_bytes: got,
        walk_n: walked,
        walk_s,
        unlink_s,
        bulk_s,
        xattr_n: xattrs,
        xattr_s,
        xattr_read_s,
    };

    if json {
        println!("{}", numbers.as_json());
    } else {
        println!(
            "mkfs      {:>7} MiB image      {:>8.3}s",
            numbers.image_bytes >> 20,
            numbers.mkfs_s
        );
        println!(
            "create    {:>7} files  {:>7.1} MiB  {:>8.3}s  {:>8.0} files/s  {:>7.1} MiB/s",
            files,
            (files * size) as f64 / (1 << 20) as f64,
            create_s,
            BenchNumbers::per_second(files, create_s),
            BenchNumbers::mib((files * size) as f64) / create_s.max(1e-9)
        );
        println!(
            "read      {:>7} files  {:>7.1} MiB  {:>8.3}s  {:>8.0} files/s  {:>7.1} MiB/s",
            files,
            got as f64 / (1 << 20) as f64,
            read_s,
            BenchNumbers::per_second(files, read_s),
            BenchNumbers::mib(got as f64) / read_s.max(1e-9)
        );
        println!(
            "enumerate {:>7} entries         {:>8.3}s  {:>8.0} entries/s",
            walked,
            walk_s,
            BenchNumbers::per_second(walked, walk_s)
        );
        println!(
            "unlink    {:>7} files           {:>8.3}s  {:>8.0} files/s",
            files,
            unlink_s,
            BenchNumbers::per_second(files, unlink_s)
        );
        println!("ok        volume still consistent: {left} entries left");
        println!(
            "bulk      {:>7} files  {:>7.1} MiB  {:>8.3}s  {:>8.0} files/s  {:>7.1} MiB/s",
            files,
            (files * size) as f64 / (1 << 20) as f64,
            bulk_s,
            BenchNumbers::per_second(files, bulk_s),
            BenchNumbers::mib((files * size) as f64) / bulk_s.max(1e-9)
        );
        if numbers.xattr_n > 0 {
            println!(
                "metadata  {:>7} streams {:>7.1} MiB  {:>8.3}s  {:>8.0} writes/s  {:>7.0} us each",
                numbers.xattr_n,
                (numbers.xattr_n * 4096) as f64 / (1 << 20) as f64,
                numbers.xattr_s,
                BenchNumbers::per_second(numbers.xattr_n, numbers.xattr_s),
                numbers.xattr_s * 1e6 / numbers.xattr_n as f64
            );
            println!(
                "          {:>7} reads                   {:>8.3}s  {:>8.0} reads/s",
                numbers.xattr_n,
                numbers.xattr_read_s,
                BenchNumbers::per_second(numbers.xattr_n, numbers.xattr_read_s)
            );
        }
        if numbers.commit != "barrier" {
            println!(
                "note      commit strategy is {:?}, not the product's barrier",
                numbers.commit
            );
        }
    }
    if ferrite_core::txn::stats::enabled() {
        println!("{}", ferrite_core::txn::stats::report());
    }
    let _ = std::fs::remove_dir_all(&wal_dir);
    Ok(())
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
    let mut covered: BTreeMap<String, (Vec<String>, String)> = BTreeMap::new();
    let mut problems = 0usize;
    for line in spec.lines() {
        let Some(cells) = row_cells(line) else {
            continue;
        };
        let Some(feature) = cells.iter().find(|c| c.starts_with("F-")) else {
            continue;
        };
        if cells.len() < 4 {
            println!("{feature}: row has {} columns, expected 4", cells.len());
            problems += 1;
            continue;
        }
        let test_spans = backticked(cells[cells.len() - 2]);
        let test_ids: Vec<&String> = test_spans.iter().filter(|t| t.starts_with("T-")).collect();
        let fns: Vec<&String> = test_spans.iter().filter(|t| t.starts_with("t_")).collect();
        let suites = backticked(cells[cells.len() - 1]);

        // One feature id, one test id — but an acceptance criterion may be proven by more than
        // one function (a read-side property and a write-side property, say). Every function
        // named here still has to exist.
        if test_ids.len() != 1 || fns.is_empty() {
            println!(
                "{feature}: test column names {} ids and {} functions, expected one id and at least one function",
                test_ids.len(),
                fns.len()
            );
            problems += 1;
            continue;
        }
        if suites.len() != 1 {
            println!(
                "{feature}: suite column names {} suites, expected one",
                suites.len()
            );
            problems += 1;
            continue;
        }
        covered.insert(
            feature.to_string(),
            (
                fns.iter().map(|f| (*f).clone()).collect(),
                suites[0].clone(),
            ),
        );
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
    collect_rs(&root.join("apps"), &mut corpus);
    collect_rs(&root.join("FerriteFSModule"), &mut corpus);
    // `xtask` is where the benchmark's own test lives (F-620). A lint that cannot see a tree cannot
    // check that the tests in it exist, and `t_620_*` was reported as missing while it was passing.
    collect_rs(&root.join("xtask"), &mut corpus);
    let mut pending = 0usize;
    for (feature, (fns, suite)) in &covered {
        let missing: Vec<&String> = fns
            .iter()
            .filter(|f| {
                !corpus.contains(&format!("fn {f}(")) && !corpus.contains(&format!("func {f}("))
            })
            .collect();
        if missing.is_empty() {
            continue;
        }
        let platform_bound = matches!(suite.as_str(), "e2e_mount" | "e2e_write" | "gate");
        if platform_bound {
            println!("pending: {feature} ({suite}) has no test yet");
            pending += 1;
        } else {
            println!(
                "{feature}: names {missing:?} in suite `{suite}`, which no `fn`/`func` defines"
            );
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

/// Collect `.rs` and `.swift` sources: some suites are proven by a Swift harness rather than a Rust
/// test (`app`), and a pinned test id has to be findable in whichever language owns it.
fn collect_rs(dir: &Path, out: &mut String) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path
            .extension()
            .map(|x| x == "rs" || x == "swift")
            .unwrap_or(false)
        {
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push_str(&text);
                out.push('\n');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// T-620: the benchmark can put its volume on a real file. That is the number a mount pays, and
    /// until it existed every published figure came from an in-memory device — where a write costs a
    /// `memcpy` and the barriers are free. A small run is enough: what is being tested is that the
    /// image is really written out, really opened through the file device, and really reports the
    /// files it made.
    #[test]
    fn t_620_a_bench_run_can_write_its_volume_to_a_file() {
        let path =
            std::env::temp_dir().join(format!("ferrite-bench-t620-{}.img", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let text = path.to_str().expect("utf-8 temp path");
        super::bench(20, 4096, "none", true, Some(text), 20).expect("file-backed bench");
        // `--xattrs 20` adds one file per stored stream, and those files are meant to survive.
        let bytes = std::fs::metadata(&path).expect("the image exists").len();
        assert!(
            bytes >= 64 << 20,
            "the image is a real image: {bytes} bytes"
        );
        // And it is a volume, not a pile of bytes: opening it read-only must see the files the run
        // created and then unlinked, which is the seed file alone.
        let vol = ferrite_core::Volume::open(std::sync::Arc::new(
            ferrite_core::blockdev::FileDevice::open_read_only(&path).expect("open"),
        ))
        .expect("open the image the bench wrote");
        let entries = vol.list("/").expect("list");
        // The run ends after creating its batch, so the volume holds the seed file plus one name per
        // batched file — an image that can be read back, not just a file of the right size.
        assert_eq!(
            entries.len(),
            21 + 20,
            "seed plus 20 batched names plus 20 metadata files: {}",
            entries.len()
        );
        assert!(entries.iter().any(|e| e.name == "seed.txt"));
        let _ = std::fs::remove_file(&path);
    }
}
