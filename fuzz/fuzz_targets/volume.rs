//! libFuzzer's mouth, on the engine's parser (F-628).
//!
//! The body is `ferrite_core::campaign::ingest`, the same code `cargo xtask fuzz` drives on stable —
//! so a crash found here is reproducible there with a `--seed` and a round count, and a corpus the
//! fuzzer finds useful is useful to the CI job too.
//!
//! Run it:
//!
//! ```text
//! cargo +nightly fuzz run volume -- -max_total_time=300
//! ```
//!
//! Seed it with a real volume, or the first minutes are spent rediscovering a boot sector:
//!
//! ```text
//! cargo run -p ferrite-cli -- format /tmp/seed.img --size 2MiB
//! cargo +nightly fuzz run volume /tmp/seed.img -- -max_total_time=300
//! ```
//!
//! A crash lands in `fuzz/artifacts/volume/`. Keep it: it is a test case the engine failed.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    ferrite_core::campaign::ingest(data);
});
