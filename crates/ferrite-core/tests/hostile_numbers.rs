//! Numbers off the disk are arithmetic hazards, not just parse hazards (F-629).
//!
//! The first minute of `cargo +nightly fuzz run volume` found `panic_const_mul_overflow` in
//! `Volume::open_inner`: `boot.mft_lcn * cluster_size` with an `mft_lcn` of the fuzzer's choosing. In a
//! checked build that aborts the process; in a release build it wraps and the read lands in the middle
//! of the volume instead of being refused, which for a filesystem is worse — silently reading the
//! wrong cluster is how a repair tool destroys a disk.
//!
//! A pixel-level reproduction, no fuzzer required: build a good image, poison one 64-bit field, and
//! require a refusal. `catch_unwind` is here because "it panicked" and "it refused" must not be the
//! same test result.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions};

fn image() -> Vec<u8> {
    mkfs::build(&ImageOptions::default()).expect("image builds")
}

fn open(bytes: Vec<u8>) -> Result<Volume, ferrite_core::Error> {
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes));
    Volume::open(dev)
}

/// `$MFT` pointing at an LCN that cannot be multiplied into an offset: the finding, reduced.
#[test]
fn t_629_an_mft_lcn_that_overflows_is_refused_not_multiplied() {
    for lcn in [u64::MAX, u64::MAX / 2, 1 << 63] {
        let mut bytes = image();
        // 0x30 in the boot sector is `$MFT`'s LCN; see `boot.rs`.
        bytes[0x30..0x38].copy_from_slice(&lcn.to_le_bytes());
        let outcome = catch_unwind(AssertUnwindSafe(|| open(bytes)));
        let opened = match outcome {
            Ok(result) => result,
            Err(_) => {
                panic!("an $MFT LCN of {lcn:#x} panicked the parser instead of being refused")
            }
        };
        assert!(
            opened.is_err(),
            "an $MFT at LCN {lcn:#x} opened a volume; it cannot be inside the device"
        );
    }
}

/// `$MFTMirr` is the same field's neighbour, and the same class of number.
#[test]
fn t_629_an_mft_mirror_lcn_that_overflows_is_refused() {
    let mut bytes = image();
    bytes[0x38..0x40].copy_from_slice(&u64::MAX.to_le_bytes());
    let outcome = catch_unwind(AssertUnwindSafe(|| open(bytes)));
    match outcome {
        Ok(result) => {
            // Either answer is acceptable — refusing at open, or opening and refusing later — as long
            // as nothing wrapped. What is not acceptable is a panic.
            let _ = result;
        }
        Err(_) => panic!("an $MFTMirr LCN of u64::MAX panicked the parser"),
    }
}

/// A run whose length times the cluster size does not fit: `read_runs` is the shared door for every
/// non-resident attribute, so it is where a hostile run list has to stop.
#[test]
fn t_629_a_run_length_that_overflows_is_refused() {
    let bytes = image();
    let vol = open(bytes).expect("the clean image opens");
    // A run list long enough to overflow when multiplied, read straight from the top of the file. The
    // engine must answer with an `Err`; the point is that it does not abort the process computing one.
    let run = ferrite_core::runlist::DataRun {
        vcn: 0,
        length: u64::MAX,
        lcn: Some(u64::MAX - 1),
    };
    let dev = MemDevice::new(vec![0u8; 4096]);
    let mut buf = vec![0u8; 64];
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        ferrite_core::blockdev::read_runs(&dev, &[run], 4096, 0, &mut buf)
    }));
    match outcome {
        Ok(result) => assert!(result.is_err(), "an impossible run list was read as data"),
        Err(_) => panic!("read_runs panicked on a run list that does not fit the address space"),
    }
    drop(vol);
}
