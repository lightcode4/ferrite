//! The campaign behind `cargo xtask fuzz` and `cargo +nightly fuzz run volume` (F-628).
//!
//! `t_117` proves the engine survives 200 seeded mutations. This proves the thing a fuzzer is for:
//! a campaign the library owns, driven from two front doors, that reports *how far it got* instead of
//! quietly finding nothing. The numbers are deliberately weak claims — no panics, and more than a
//! handful of mutated images actually opened — because the only strong claim available is the absence
//! of a crash, and that is checked, not asserted in prose.

use std::path::{Path, PathBuf};

use ferrite_core::campaign::{Rng, campaign, exercise, ingest, mutate};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

/// A campaign with its own seed survives, and it reaches the parser rather than bouncing off the boot
/// sector every time. A campaign that opens nothing has proved nothing.
#[test]
fn t_628_a_campaign_reaches_the_parser_and_never_panics() {
    let report = campaign(120, 0xDEAD_BEEF_CAFE_D00D);
    assert_eq!(
        report.panics, 0,
        "round {:?} panicked on a mutated volume",
        report.first_panic
    );
    assert_eq!(report.rounds, 120);
    assert!(
        report.opened > 20,
        "only {} of {} mutated images opened; the campaign is not reaching the engine",
        report.opened,
        report.rounds
    );
}

/// The mutations are a function of the seed and nothing else, so a failure is reproducible from the
/// number in the message. This is what makes a fuzz campaign usable in CI at all.
#[test]
fn t_628_the_same_seed_mutates_the_same_bytes() {
    let clean = ferrite_core::campaign::clean_image();
    let mut a = Rng::new(7);
    let mut b = Rng::new(7);
    for round in 0..8 {
        assert_eq!(
            mutate(&clean, &mut a, round),
            mutate(&clean, &mut b, round),
            "round {round} differed between two generators with the same seed"
        );
    }
    // And a different seed is a different campaign, or the seed is decoration.
    let mut c = Rng::new(8);
    let differ = (0..8).any(|round| mutate(&clean, &mut c, round) != mutate(&clean, &mut a, round));
    assert!(differ, "seed 8 produced the same mutations as seed 7");
}

/// libFuzzer's entry point is the same body as the campaign's round: a byte string becomes an image,
/// and a short one is skipped rather than spending a corpus slot on something that cannot hold a boot
/// sector.
#[test]
fn t_628_fuzzer_bytes_go_through_the_same_engine_call() {
    let clean = ferrite_core::campaign::clean_image();
    ingest(&clean);
    ingest(&clean[..511]);
    ingest(b"");
    // The path the fuzzer takes on a *good* image must be the same one the campaign takes, or the two
    // front doors are testing different code.
    assert!(exercise(clean.clone()), "the seed image did not open");
    assert!(exercise(clean), "the seed image did not open twice");
}

/// The two front doors exist and call this module: a target that quietly does something else is a
/// fuzzer that finds nothing and a CI job that says it found nothing.
#[test]
fn t_628_both_front_doors_call_the_campaign() {
    let root = repo_root();

    let target = root.join("fuzz/fuzz_targets/volume.rs");
    let source = std::fs::read_to_string(&target).expect("the libFuzzer target is missing");
    assert!(
        source.contains("ferrite_core::campaign::ingest"),
        "the libFuzzer target does not call the campaign"
    );
    assert!(
        source.contains("fuzz_target!"),
        "the libFuzzer target is not a fuzz target"
    );

    let manifest = std::fs::read_to_string(root.join("fuzz/Cargo.toml")).expect("fuzz manifest");
    assert!(
        manifest.contains("cargo-fuzz = true"),
        "cargo fuzz will not recognise the crate without the marker"
    );
    assert!(
        manifest.contains("path = \"fuzz_targets/volume.rs\""),
        "the target binary is not declared"
    );

    let root_manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("root manifest");
    assert!(
        root_manifest.contains("exclude = [\"fuzz\"]"),
        "the fuzz crate must stay out of the workspace, or `cargo build` needs nightly"
    );

    let xtask = std::fs::read_to_string(root.join("xtask/src/main.rs")).expect("xtask");
    assert!(
        xtask.contains("ferrite_core::campaign::campaign"),
        "`cargo xtask fuzz` does not run the campaign"
    );
}
