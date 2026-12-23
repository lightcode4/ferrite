//! `index_growth` — a mounted volume has to accept a directory full of new names.
//!
//! Found through a real NFS mount: the 62nd file in a fresh directory came back `EINVAL` because the
//! directory's inline `$INDEX_ROOT` had filled and its record had no room left for the
//! `$INDEX_ALLOCATION` header that growth needs. A volume meant to be written to now reserves index
//! blocks up front (`ImageOptions::index_growth_room`).

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::verify;
use ferrite_core::write::Writer;

/// T-230b (F-230): a fresh volume with growth room takes a hundred names in one directory, and
/// every one of them is there after a remount.
#[test]
fn t_230b_a_fresh_directory_takes_a_hundred_names() {
    let bytes = mkfs::build(&ImageOptions {
        tree: vec![Node::file("seed.txt", "seed")],
        size_bytes: 32 * 1024 * 1024,
        index_growth_room: true,
        ..ImageOptions::default()
    })
    .expect("image");
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes));
    let dir = std::env::temp_dir().join(format!(
        "ferrite-many-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let vol = Volume::open_rw(
            dev.clone(),
            Arc::new(ferrite_core::txn::Wal::open(&dir).expect("wal")),
        )
        .expect("open");
        let w = Writer::new(&vol);
        for i in 0..100 {
            w.create_file("/", &format!("f{i}.txt"), format!("body {i}").as_bytes())
                .unwrap_or_else(|e| panic!("create f{i}.txt failed: {e:?}"));
        }
        assert_eq!(
            vol.list("/").expect("list").len(),
            101,
            "seed plus a hundred"
        );
        assert!(
            verify::verify_deep(&vol).is_empty(),
            "a grown directory still verifies: {:?}",
            verify::verify_deep(&vol)
        );
        vol.close_clean().expect("clean close");
    }
}

/// T-625 (F-625): a directory made *through the engine* — a folder a copy creates, not one the image
/// builder laid out — takes hundreds of names.
///
/// Found through a real `cp -R`: the destination folder refused its 138th file with EINVAL. Two
/// space calculations were wrong. `attr_room` counted the record's whole size less the other
/// attributes, forgetting the record header that attributes begin after, so a `$INDEX_ROOT` that did
/// not fit was believed to. And a block split grows the root *and* the allocation's run list in the
/// same repatch while checking them one at a time, so a pair that did not fit passed both checks and
/// failed in `replace_attr`. A directory that was given growth room when the image was built never
/// showed either, which is why only folders created at runtime hit the wall.
#[test]
fn t_625_a_directory_created_at_runtime_takes_four_hundred_names() {
    for growth_room in [true, false] {
        let bytes = mkfs::build(&ImageOptions {
            size_bytes: 64 * 1024 * 1024,
            index_growth_room: growth_room,
            ..ImageOptions::default()
        })
        .expect("image");
        let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes));
        let dir = std::env::temp_dir().join(format!(
            "ferrite-runtime-dir-{}-{}",
            growth_room,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let vol = Volume::open_rw(
                dev.clone(),
                Arc::new(ferrite_core::txn::Wal::open(&dir).expect("wal")),
            )
            .expect("open");
            let w = Writer::new(&vol);
            w.create_dir("/", "copy").expect("mkdir copy");
            let bad = (0..400)
                .filter_map(|i| {
                    w.create_file("/copy", &format!("f{i:03}.bin"), b"")
                        .err()
                        .map(|e| (i, format!("{e:?}")))
                })
                .collect::<Vec<_>>();
            assert!(
                bad.is_empty(),
                "growth_room={growth_room}: names were refused: {bad:?}"
            );
            assert_eq!(vol.list("/copy").expect("list").len(), 400);
            assert!(
                vol.list("/")
                    .expect("root list")
                    .iter()
                    .any(|e| e.name == "copy"),
                "the folder is in the root"
            );
            assert!(
                verify::verify_deep(&vol).is_empty(),
                "growth_room={growth_room}: a full folder still verifies: {:?}",
                verify::verify_deep(&vol)
            );
            vol.close_clean().expect("clean close");
        }
        let reopened = Volume::open(dev.clone()).expect("reopen read-only");
        assert_eq!(
            reopened.list("/copy").expect("list after remount").len(),
            400,
            "growth_room={growth_room}: every name survives a remount"
        );
    }
}
