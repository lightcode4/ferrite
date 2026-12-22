//! What the engine does when the disk lies to it — hostile input, deterministically.
//!
//! A volume from a Windows machine is attacker-controlled in the sense that matters: any byte of it
//! may be anything, deliberately or through corruption. The engine must answer every such image with
//! an `Err` and never with a panic, an infinite loop or an allocation it cannot satisfy. This test
//! does what a fuzzer does, but with a fixed seed, so it runs in CI and any failure reproduces
//! exactly:
//!
//! * mutate a known-good image (single-byte flips, 16-bit writes, zeroed runs, truncation),
//! * reopen it and walk the tree, read files, verify, and try to write,
//! * assert only that the process survives and that a volume which opens can also be dropped.
//!
//! A crash found here is a real bug in a parser; a `catch_unwind` that fires is the same thing with a
//! friendlier name.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions};
use ferrite_core::txn::Wal;

/// A tiny deterministic PRNG (xorshift64*), so any failure is one seed away from reproducing.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn mem(bytes: Vec<u8>) -> Arc<dyn BlockDevice> {
    Arc::new(MemDevice::new(bytes))
}

/// Walk the tree, best effort — a `list` that errors is a fine answer, a panic is not.
fn walk(vol: &Volume) {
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

/// Open a mutated image and touch everything the engine exposes, discarding every error.
fn exercise(bytes: Vec<u8>) {
    let vol = match Volume::open(mem(bytes)) {
        Ok(v) => v,
        Err(_) => return,
    };
    let _ = vol.info();
    let _ = vol.verify_basic();
    let _ = ferrite_core::verify::verify_deep(&vol);
    walk(&vol);
    // A write path, on a volume we did not author. It must refuse or work; never panic.
    let _ = vol.create_file("", "zz_probe.tmp", b"probe");
    let _ = vol.create_dir("", "zz_probe_dir");
}

/// The clean image: the default fixture plus a few things a mutation can reach for.
fn clean_image() -> Vec<u8> {
    let bytes = mkfs::build(&ImageOptions::default()).expect("image builds");
    let dev = Arc::new(MemDevice::new(bytes));
    let as_dev: Arc<dyn BlockDevice> = dev.clone();
    let dir = std::env::temp_dir().join(format!("ferrite-robust-wal-{}", std::process::id()));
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

#[test]
fn t_117_mutated_volumes_are_refused_and_never_crash() {
    let clean = clean_image();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    let mut opened = 0usize;
    for round in 0..200 {
        let mut bytes = clean.clone();
        match round % 4 {
            // One bit, somewhere: the honest single-bit corruption.
            0 => {
                let at = rng.below(bytes.len());
                bytes[at] ^= 1 << rng.below(8);
            }
            // A 16-bit write near the front, where the boot sector and the record table live.
            1 => {
                let at = rng.below(bytes.len().min(64 * 1024));
                let v = rng.next() as u16;
                bytes[at..at + 2].copy_from_slice(&v.to_le_bytes());
            }
            // A zeroed run: the shape a failing sector takes.
            2 => {
                let at = rng.below(bytes.len().min(1024 * 1024));
                let len = 1 + rng.below(4096);
                let end = (at + len).min(bytes.len());
                for b in &mut bytes[at..end] {
                    *b = 0;
                }
            }
            // Truncation: the shape a half-copied image takes.
            _ => {
                let keep = 512 + rng.below(bytes.len().saturating_sub(512));
                bytes.truncate(keep);
            }
        }

        let survives = catch_unwind(AssertUnwindSafe(|| exercise(bytes.clone())));
        assert!(
            survives.is_ok(),
            "round {round} (seed 0x9E3779B97F4A7C15) panicked on a mutated volume"
        );
        if Volume::open(mem(bytes)).is_ok() {
            opened += 1;
        }
    }

    // Not a claim about quality — a guard against the harness quietly doing nothing: a healthy image
    // survives most single-byte flips, so a real run opens plenty of them.
    assert!(
        opened > 20,
        "only {opened} mutated volumes opened; the harness may not be reaching the engine"
    );
}
