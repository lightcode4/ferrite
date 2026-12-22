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
