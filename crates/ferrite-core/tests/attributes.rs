//! Attribute flags: where they live, what they mean, and what must not overwrite them.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::fs::{MountOptions, PosixAttrs};
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::write::Writer;

fn opened(tree: Vec<Node>) -> (Volume, std::path::PathBuf) {
    let bytes = mkfs::build(&ImageOptions {
        tree,
        ..ImageOptions::default()
    })
    .expect("image");
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes));
    let wal_dir = std::env::temp_dir().join(format!(
        "ferrite-attrs-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(ferrite_core::txn::Wal::open(&wal_dir).expect("wal"));
    (Volume::open_rw(dev, wal).expect("open"), wal_dir)
}

fn mode(vol: &Volume, path: &str) -> PosixAttrs {
    vol.lookup(path)
        .expect("lookup")
        .posix(&MountOptions::default())
}

/// T-206b: growing a file must not change what it is.
///
/// The timestamps live in `$STANDARD_INFORMATION` next to the attribute flags, and refreshing them
/// used to write the *record* header's flags over them — so any file big enough to take that path
/// turned read-only. A 40 KiB `cp` through a real mount showed `-r--r--r--`; this keeps it from
/// coming back.
#[test]
fn t_206b_a_growing_file_keeps_its_attributes() {
    let (vol, wal) = opened(vec![
        Node::file("rw.txt", "small"),
        Node::file("ro.txt", "locked").readonly(),
    ]);

    assert_eq!(mode(&vol, "rw.txt").mode, 0o644);
    assert_eq!(
        mode(&vol, "ro.txt").mode,
        0o444,
        "mkfs's read-only file stays read-only"
    );

    let w = Writer::new(&vol);
    let payload = vec![b'x'; 40_000];
    w.overwrite_at("/rw.txt", 0, &payload).expect("grow");

    assert_eq!(
        mode(&vol, "rw.txt").mode,
        0o644,
        "growing past one block leaves an ordinary file writable"
    );
    assert_eq!(vol.lookup("rw.txt").expect("lookup").size, 40_000);
    assert_eq!(
        mode(&vol, "ro.txt").mode,
        0o444,
        "and does not disturb a locked one"
    );

    // A directory keeps its own bits after its children change.
    w.create_file("/", "child.txt", b"hi").expect("create");
    assert_eq!(mode(&vol, "/").mode, 0o755);

    drop(vol);
    let _ = std::fs::remove_dir_all(wal);
}
