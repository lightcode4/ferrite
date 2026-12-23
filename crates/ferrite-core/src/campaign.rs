//! A volume from a stranger, driven as hard as a fuzzer would drive it (F-628).
//!
//! `t_117` mutates a good image with a fixed seed and asserts the process survives. That is the part
//! CI can run on stable Rust, and it is deterministic, which is what a failing build needs. What it
//! cannot do is *explore*: 200 seeded rounds are 200 points in a space where a parser bug lives at the
//! one point nobody thought to write down.
//!
//! So the campaign lives here, in the library, with two front doors over one body:
//!
//! * `cargo xtask fuzz --seconds N` on stable: the same mutations, many more of them, with progress
//!   and a count of how many mutated images actually opened (a campaign that only ever sees refusals
//!   is not reaching the parser).
//! * `fuzz/fuzz_targets/volume.rs` under `cargo +nightly fuzz run volume`: libFuzzer supplies the
//!   bytes through `ingest`, which deliberately lets a panic escape so libFuzzer records it as a crash
//!   with a reproducer file rather than swallowing it the way `campaign` must.
//!
//! One body, so the two cannot disagree about what "exercised" means.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crate::blockdev::{BlockDevice, MemDevice};
use crate::mkfs::{self, ImageOptions};
use crate::txn::Wal;
use crate::volume::Volume;

/// A tiny deterministic PRNG (xorshift64*), so a failure is one seed away from reproducing.
pub struct Rng(u64);

impl Rng {
    /// Seed the generator. The same seed and the same code produce the same campaign, forever.
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next 64 bits. Named `bits` rather than `next`: this is not an iterator, and clippy is right
    /// that a `next` on an inherent type reads like one.
    pub fn bits(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A value in `0..n`.
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (self.bits() % n as u64) as usize
    }
}

fn mem(bytes: Vec<u8>) -> Arc<dyn BlockDevice> {
    Arc::new(MemDevice::new(bytes))
}

/// Walk the tree, best effort — a `list` that errors is a fine answer, a panic is not.
pub fn walk(vol: &Volume) {
    let mut dirs: Vec<String> = vec![String::new()];
    let mut seen = 0usize;
    while let Some(dir) = dirs.pop() {
        let entries = match vol.list(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for e in entries {
            seen += 1;
            if seen > 4_000 {
                return;
            }
            let path = if dir.is_empty() {
                format!("/{}", e.name)
            } else {
                format!("{}/{}", dir, e.name)
            };
            if e.is_dir {
                dirs.push(path);
                continue;
            }
            let _ = vol.lookup(&path);
            let _ = vol.nlink(&path);
            let _ = vol.read_link(&path);
            // The first bytes are what a viewer would show; a panic here is a viewer crash.
            if let Ok(data) = vol.read_file(&path) {
                let _ = &data[..data.len().min(64)];
            }
        }
    }
}

/// Open an image and touch everything the engine exposes, discarding every error. Returns whether the
/// volume opened at all, which is the only thing the caller can learn without asking a question the
/// engine is allowed to answer with `Err`.
pub fn exercise(bytes: Vec<u8>) -> bool {
    let vol = match Volume::open(mem(bytes)) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let _ = vol.info();
    let _ = vol.verify_basic();
    let _ = crate::verify::verify_deep(&vol);
    walk(&vol);
    // A write path, on a volume we did not author. It must refuse or work; never panic.
    let _ = vol.create_file("", "zz_probe.tmp", b"probe");
    let _ = vol.create_dir("", "zz_probe_dir");
    true
}

/// A clean image: the default fixture plus a few things a mutation can reach for.
pub fn clean_image() -> Vec<u8> {
    let bytes = mkfs::build(&ImageOptions::default()).expect("image builds");
    let dev = Arc::new(MemDevice::new(bytes));
    let as_dev: Arc<dyn BlockDevice> = dev.clone();
    let dir = std::env::temp_dir().join(format!(
        "ferrite-campaign-wal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(as_dev, wal).expect("clean image opens");
    vol.create_file("", "notes.txt", b"a note\n")
        .expect("write");
    vol.create_file("", "big.bin", &vec![0xABu8; 20_000])
        .expect("write");
    vol.create_dir("", "inner").expect("mkdir");
    vol.create_file("inner", "deep.txt", b"deep\n")
        .expect("write");
    drop(vol);
    let out = dev.snapshot();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// One mutation of a clean image, chosen by `round`: the four shapes a real disk produces —
/// a flipped bit, a 16-bit write over the boot sector or the record table, a zeroed run, a truncation.
pub fn mutate(clean: &[u8], rng: &mut Rng, round: usize) -> Vec<u8> {
    let mut bytes = clean.to_vec();
    match round % 4 {
        0 => {
            let at = rng.below(bytes.len());
            bytes[at] ^= 1 << rng.below(8);
        }
        1 => {
            let at = rng.below(bytes.len().min(64 * 1024));
            let v = rng.bits() as u16;
            // A 16-bit write at the last byte has nowhere to go; skip rather than panic.
            if at + 2 <= bytes.len() {
                bytes[at..at + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
        2 => {
            let at = rng.below(bytes.len().min(1024 * 1024));
            let len = 1 + rng.below(4096);
            let end = (at + len).min(bytes.len());
            for b in &mut bytes[at..end] {
                *b = 0;
            }
        }
        _ => {
            let keep = 512 + rng.below(bytes.len().saturating_sub(512));
            bytes.truncate(keep);
        }
    }
    bytes
}

/// libFuzzer's front door: whatever bytes it invented are the image. A panic here is the finding, so
/// unlike [`campaign`] it is not caught.
pub fn ingest(input: &[u8]) {
    // An image too short to hold a boot sector cannot open; there is nothing to learn from it, and
    // spending a libFuzzer corpus slot on it only slows the search.
    if input.len() < 512 {
        return;
    }
    exercise(input.to_vec());
}

/// What a campaign saw. `panics` is the only number that matters; the rest say whether the campaign
/// was doing anything.
#[derive(Debug, Default, Clone, Copy)]
pub struct Report {
    /// How many mutated images were built.
    pub rounds: usize,
    /// How many of them the engine opened (the rest were refused, which is also an answer).
    pub opened: usize,
    /// How many rounds panicked. Any value but zero is a bug, in this tree or in the parser.
    pub panics: usize,
    /// The first round that panicked, for reproducing by seed.
    pub first_panic: Option<usize>,
}

/// Mutate and exercise `rounds` images from one seed. Never panics: a panic inside the engine is
/// caught and counted, so the caller — a test or `xtask` — can decide what to do with it.
pub fn campaign(rounds: usize, seed: u64) -> Report {
    let clean = clean_image();
    let mut rng = Rng::new(seed);
    let mut report = Report {
        rounds,
        ..Report::default()
    };
    for round in 0..rounds {
        let bytes = mutate(&clean, &mut rng, round);
        let opened = match catch_unwind(AssertUnwindSafe(|| exercise(bytes))) {
            Ok(opened) => opened,
            Err(_) => {
                report.panics += 1;
                report.first_panic.get_or_insert(round);
                false
            }
        };
        if opened {
            report.opened += 1;
        }
    }
    report
}
