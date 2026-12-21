//! `host_tree` — moving a real directory onto an image and back (T-226 / T-227).

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::MemDevice;
use ferrite_core::host;
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::verify;

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrite-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// T-226 / F-226: `image create --from DIR` turns a real directory into an image tree, literal and
/// sorted, with anything that is not a file or directory reported rather than invented.
#[test]
fn t_226_import_a_host_directory() {
    let src = scratch("import-src");
    std::fs::create_dir_all(src.join("docs/deep")).expect("dirs");
    std::fs::write(src.join("hello.txt"), b"hello from the host\n").expect("file");
    std::fs::write(src.join("empty.bin"), b"").expect("empty file");
    std::fs::write(src.join("docs/spec.md"), b"# spec\n").expect("nested file");
    std::fs::write(src.join("docs/deep/big.bin"), vec![7u8; 9_000]).expect("big file");
    #[cfg(unix)]
    std::os::unix::fs::symlink("hello.txt", src.join("link.txt")).expect("symlink");

    let (tree, report) = host::tree_from_dir(&src).expect("import");
    assert_eq!(report.files, 4, "{report:?}");
    assert_eq!(report.dirs, 2, "{report:?}");
    assert_eq!(report.bytes, 20 + 7 + 9_000);
    #[cfg(unix)]
    assert_eq!(
        report.skipped,
        vec!["link.txt".to_string()],
        "a link is not its target"
    );
    #[cfg(not(unix))]
    assert!(report.skipped.is_empty());

    // Sorted by name: the image is deterministic for a given directory.
    let names: Vec<&str> = tree.iter().map(|n| n.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "{names:?}");

    let bytes = mkfs::build(&ImageOptions {
        tree,
        mft_records: 64,
        ..ImageOptions::default()
    })
    .expect("image builds");
    let vol = Volume::open(Arc::new(MemDevice::new(bytes.clone()))).expect("open");
    let findings = verify::verify_device(Arc::new(MemDevice::new(bytes.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    assert_eq!(
        vol.read_file("/hello.txt").expect("hello"),
        b"hello from the host\n"
    );
    assert_eq!(vol.read_file("/empty.bin").expect("empty").len(), 0);
    assert_eq!(vol.read_file("/docs/spec.md").expect("spec"), b"# spec\n");
    assert_eq!(
        vol.read_file("/docs/deep/big.bin").expect("big").len(),
        9_000
    );
    assert!(vol.lookup("/link.txt").is_err(), "skipped stays skipped");

    // The real filesystem wins on names the other side cannot hold: importing a file named with a
    // slash is impossible, but an empty directory must survive.
    std::fs::create_dir_all(src.join("emptydir")).expect("empty dir");
    let (tree, _) = host::tree_from_dir(&src).expect("import again");
    let bytes = mkfs::build(&ImageOptions {
        tree,
        mft_records: 64,
        ..ImageOptions::default()
    })
    .expect("image builds");
    let vol = Volume::open(Arc::new(MemDevice::new(bytes))).expect("open");
    assert!(vol.lookup("/emptydir").expect("emptydir").is_dir);
    let _ = std::fs::remove_dir_all(&src);
}

/// T-227 / F-227: `ferrite export` writes the image's tree out to a real directory, and a round
/// trip through both directions lands on the same bytes.
#[test]
fn t_227_export_back_to_a_directory() {
    let tree = vec![
        Node::file("hello.txt", "hello from ferrite\n"),
        Node::file("empty.bin", ""),
        Node::dir(
            "docs",
            vec![
                Node::file("spec.md", "# spec\n"),
                Node::dir("deep", vec![Node::file("big.bin", vec![9u8; 8_000])]),
            ],
        ),
        Node::dir("emptydir", Vec::new()),
    ];
    let bytes = mkfs::build(&ImageOptions {
        tree,
        mft_records: 64,
        ..ImageOptions::default()
    })
    .expect("image builds");
    let vol = Volume::open(Arc::new(MemDevice::new(bytes))).expect("open");

    let dest = scratch("export-dest");
    let report = host::export(&vol, &dest).expect("export");
    assert_eq!(report.files, 4, "{report:?}");
    assert_eq!(report.dirs, 3, "{report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");

    assert_eq!(
        std::fs::read(dest.join("hello.txt")).expect("hello"),
        b"hello from ferrite\n"
    );
    assert_eq!(
        std::fs::read(dest.join("empty.bin")).expect("empty").len(),
        0
    );
    assert_eq!(
        std::fs::read(dest.join("docs/spec.md")).expect("spec"),
        b"# spec\n"
    );
    let big = std::fs::read(dest.join("docs/deep/big.bin")).expect("big");
    assert_eq!(big.len(), 8_000);
    assert!(big.iter().all(|b| *b == 9));
    assert!(
        dest.join("emptydir").is_dir(),
        "an empty directory survives"
    );

    // Round trip: importing what we exported reproduces the same tree.
    let with_demo = std::path::PathBuf::from(&dest);
    let (back, report2) = host::tree_from_dir(&with_demo).expect("import the export");
    assert_eq!(report2.files, 4);
    assert_eq!(report2.dirs, 3);
    let mut names: Vec<&str> = back.iter().map(|n| n.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["docs", "empty.bin", "emptydir", "hello.txt"]);

    // And the exported tree, put into a fresh image, lists exactly the same paths.
    let bytes = mkfs::build(&ImageOptions {
        tree: back,
        mft_records: 64,
        ..ImageOptions::default()
    })
    .expect("image builds");
    let vol = Volume::open(Arc::new(MemDevice::new(bytes))).expect("open");
    assert_eq!(vol.list("/").expect("root").len(), 4);
    assert_eq!(vol.list("/docs").expect("docs").len(), 2);
    let _ = std::fs::remove_dir_all(&dest);
}

/// T-238 / F-238: exporting keeps holes — a file that stored only zeros in the image comes out of
/// `export` as a sparse file on the host, with the same bytes and the same size.
#[test]
fn t_238_export_leaves_holes() {
    use std::os::unix::fs::MetadataExt;

    let dir = scratch("sparse-export");
    let opts = ImageOptions {
        size_bytes: 32 << 20,
        tree: vec![Node::file("holes.bin", vec![0u8; 8 << 20])],
        ..ImageOptions::default()
    };
    let img = mkfs::build(&opts).expect("image");
    let dev = Arc::new(MemDevice::new(img));
    let vol = Volume::open(dev.clone()).expect("open");
    let dest = dir.join("out");
    let report = host::export(&vol, &dest).expect("export");
    assert_eq!(report.files, 1);
    assert_eq!(report.bytes, 8 << 20);
    drop(vol);

    let path = dest.join("holes.bin");
    let meta = std::fs::metadata(&path).expect("metadata");
    assert_eq!(meta.len(), 8 << 20, "the size survives");
    // st_blocks is in 512-byte units; a dense 8 MiB file would report 8 MiB worth.
    assert!(
        meta.blocks() * 512 < 1 << 20,
        "the exported file is dense: {} bytes on disk",
        meta.blocks() * 512
    );
    assert_eq!(
        std::fs::read(&path).expect("read"),
        vec![0u8; 8 << 20],
        "and it still reads as zeros"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
