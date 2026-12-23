//! Image builder (`mkfs`): produces a valid NTFS volume byte-for-byte, in memory.
//!
//! Two jobs, one code path:
//!   * test fixtures (`T-101`, `T-201`, `T-301`, … make images instead of committing binaries);
//!   * the `ferrite image create` command (F-502).
//!
//! Deliberate Part 1 limits, documented rather than hidden:
//!   * `$UpCase` is synthesized from Rust's uppercase mapping, so a volume we create may differ
//!     from Windows in rare code points. Mounts always use the table on disk.
//!   * no `$ATTRIBUTE_LIST`, no `$Secure` content, no journal content beyond a size marker.
//!   * the boot-sector checksum field is left zero.

use std::collections::BTreeSet;

use crate::attr::{
    ATTR_BITMAP, ATTR_DATA, ATTR_FILE_NAME, ATTR_INDEX_ALLOCATION, ATTR_INDEX_ROOT,
    ATTR_REPARSE_POINT, ATTR_STANDARD_INFORMATION, ATTR_VOLUME_INFORMATION, ATTR_VOLUME_NAME,
};
use crate::error::{Error, Result};
use crate::mft::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FILE_ATTR_READONLY};
use crate::runlist;
use crate::upcase::UpCase;

/// Fixed timestamp for every fixture: 2026-01-01T00:00:00Z in FILETIME.
pub const FIXTURE_FILETIME: u64 = 133_000_000_000_000_000;
/// Soft cap on entries per index block; the real limit is bytes (`split_children`).
const ENTRIES_PER_BLOCK: usize = 40;

/// The most a resident `$MFT` map may be; past this the map lives in clusters.
const RESIDENT_MAP_LIMIT: usize = 480;

#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub data: Option<Vec<u8>>,
    pub children: Vec<Node>,
    pub fragmented: bool,
    pub compressed: bool,
    pub sparse: bool,
    pub readonly: bool,
    /// Raw `$REPARSE_POINT` payload, when this node is a link rather than plain data (F-205).
    pub reparse: Option<Vec<u8>>,
}

impl Node {
    pub fn file(name: &str, data: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.to_string(),
            data: Some(data.into()),
            children: Vec::new(),
            fragmented: false,
            compressed: false,
            sparse: false,
            reparse: None,
            readonly: false,
        }
    }

    pub fn dir(name: &str, children: Vec<Node>) -> Self {
        Self {
            name: name.to_string(),
            data: None,
            children,
            fragmented: false,
            compressed: false,
            sparse: false,
            reparse: None,
            readonly: false,
        }
    }

    /// Set the NTFS read-only attribute, which maps to mode 0444 (F-206).
    pub fn readonly(mut self) -> Self {
        self.readonly = true;
        self
    }

    pub fn fragmented(mut self) -> Self {
        self.fragmented = true;
        self
    }

    /// A symlink: a file record whose `$REPARSE_POINT` says where it points (F-205).
    pub fn symlink(name: &str, target: &str) -> Self {
        let mut n = Self::file(name, Vec::new());
        n.reparse = Some(symlink_reparse(target));
        n
    }

    /// A junction: same layout, but `IO_REPARSE_TAG_MOUNT_POINT`.
    pub fn junction(name: &str, target: &str) -> Self {
        let mut n = Self::file(name, Vec::new());
        n.reparse = Some(reparse_point(0xA000_0003, target));
        n
    }

    /// Any other reparse point — a cloud placeholder, say — which must read as an opaque file.
    pub fn opaque_reparse(name: &str, tag: u32, payload: &[u8]) -> Self {
        let mut n = Self::file(name, Vec::new());
        let mut value = Vec::with_capacity(8 + payload.len());
        value.extend_from_slice(&tag.to_le_bytes());
        value.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        value.extend_from_slice(&0u16.to_le_bytes());
        value.extend_from_slice(payload);
        n.reparse = Some(value);
        n
    }

    pub fn compressed(mut self) -> Self {
        self.compressed = true;
        self
    }

    pub fn sparse(mut self) -> Self {
        self.sparse = true;
        self
    }
}

#[derive(Debug, Clone)]
pub struct ImageOptions {
    pub size_bytes: u64,
    pub cluster_size: u32,
    /// Bytes per sector: 512 on most disks, 4096 on a 4Kn disk (F-230).
    pub sector_size: u32,
    /// `$MFT` record size: 1024 normally, 4096 on a 4Kn volume.
    pub record_size: u32,
    pub label: String,
    pub dirty: bool,
    /// Give `$LogFile` real content, i.e. "Windows did not finish" (T-403 fixture).
    pub busy_logfile: bool,
    /// Minimum number of `$MFT` record slots. A fixture meant to be written to needs headroom;
    /// a real volume is generous here too. Zero means "exactly as many as the tree needs".
    pub mft_records: u64,
    /// Reserve `$INDEX_ALLOCATION` space in every directory, so a mounted volume can take many new
    /// names without the directory having to grow its record. See `INDEX_GROWTH_ROOM_BYTES`.
    ///
    /// Off by default: a fixture meant for reading keeps the plain inline `$INDEX_ROOT` that tests
    /// and other readers expect to find there.
    pub index_growth_room: bool,
    pub tree: Vec<Node>,
}

impl Default for ImageOptions {
    fn default() -> Self {
        Self {
            size_bytes: 32 * 1024 * 1024,
            cluster_size: 4096,
            sector_size: 512,
            record_size: 1024,
            label: "FerriteTest".to_string(),
            dirty: false,
            busy_logfile: false,
            mft_records: 512,
            index_growth_room: false,
            tree: demo_tree(),
        }
    }
}

/// A representative tree: case twins, Unicode twins, a `:` name, a subdirectory, a big one.
pub fn demo_tree() -> Vec<Node> {
    let mut many = Vec::new();
    for i in 0..90 {
        many.push(Node::file(
            &format!("file{i:03}.txt"),
            format!("entry {i}\n"),
        ));
    }
    vec![
        Node::file("hello.txt", "hello from ferrite\n"),
        Node::file("empty.bin", ""),
        Node::file("readme.TXT", "case is storage-only\n"),
        Node::file("caf\u{00E9}.txt", "NFC name\n"),
        Node::file("cafe\u{0301}.txt", "NFD name\n"),
        Node::file("12:30 notes.txt", "colon in name\n"),
        Node::dir(
            "docs",
            vec![
                Node::file("spec.md", "# spec\n"),
                Node::file("notes.txt", "notes\n"),
            ],
        ),
        Node::dir("many", many),
        Node::dir("emptydir", Vec::new()),
    ]
}

#[derive(Debug, Clone)]
struct Plan {
    number: u64,
    parent: u64,
    name: String,
    is_dir: bool,
    data: Vec<u8>,
    fragmented: bool,
    compressed: bool,
    sparse: bool,
    readonly: bool,
    reparse: Option<Vec<u8>>,
    runs: Vec<(Option<u64>, u64)>,
    data_size: u64,
    alloc_size: u64,
    index_lcn: Option<u64>,
    index_blocks: usize,
    children: Vec<usize>,
}

/// Bytes of `$FILE_NAME` keys a directory can take before it has to grow its own index allocation.
///
/// `index_growth_room` reserves this much in every directory of a fresh volume.
pub const INDEX_GROWTH_ROOM_BYTES: u32 = 16 * 1024;

/// The geometry every record and index block is cut with (F-230).
#[derive(Clone, Copy)]
struct Geo {
    record: usize,
    sector: usize,
    block: usize,
}

pub fn build(opts: &ImageOptions) -> Result<Vec<u8>> {
    let mut image = vec![0u8; opts.size_bytes as usize];
    assemble(opts, &mut |off, bytes| {
        let start =
            usize::try_from(off).map_err(|_| Error::InvalidArg("offset too large".into()))?;
        image
            .get_mut(start..start + bytes.len())
            .ok_or_else(|| Error::InvalidArg("write past the end of the image".into()))?
            .copy_from_slice(bytes);
        Ok(())
    })?;
    Ok(image)
}

/// Build an image straight into a sparse file: only the metadata clusters are written and the
/// rest stays holes. This is how a 3 TiB volume gets made without 3 TiB of RAM (F-309, F-502).
pub fn build_sparse(path: impl AsRef<std::path::Path>, opts: &ImageOptions) -> Result<()> {
    use std::os::unix::fs::FileExt;

    let file = std::fs::File::create(path.as_ref())?;
    file.set_len(opts.size_bytes)?;
    assemble(opts, &mut |off, bytes| {
        file.write_all_at(bytes, off)
            .map_err(|e| Error::Io(std::io::Error::other(format!("sparse image write: {e}"))))
    })
}

/// Lay out one volume image and send every region to `put`.
fn assemble(opts: &ImageOptions, put: &mut dyn FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
    let sector = opts.sector_size as usize;
    let rec = opts.record_size as usize;
    if !matches!(sector, 512 | 1024 | 2048 | 4096) {
        return Err(Error::InvalidArg(
            "sector size must be 512, 1024, 2048 or 4096".into(),
        ));
    }
    if !rec.is_power_of_two() || rec < sector || rec > 4096 {
        return Err(Error::InvalidArg(
            "record size must be a power of two, at least one sector, at most 4096".into(),
        ));
    }
    if opts.cluster_size < 512 || opts.cluster_size as usize % sector != 0 {
        return Err(Error::InvalidArg(
            "cluster size must be a multiple of the sector size".into(),
        ));
    }
    if opts.size_bytes % opts.cluster_size as u64 != 0 {
        return Err(Error::InvalidArg(
            "image size must be a multiple of the cluster size".into(),
        ));
    }
    let cs = opts.cluster_size as u64;
    let total_clusters = opts.size_bytes / cs;
    if total_clusters < 64 {
        return Err(Error::InvalidArg(
            "image must be at least 64 clusters".into(),
        ));
    }
    let geo = Geo {
        record: rec,
        sector,
        block: opts.cluster_size as usize,
    };
    let sectors_per_cluster = opts.cluster_size / sector as u32;

    // 1. Flatten the tree into numbered plans (record 16 onward; root is 5).
    let mut plans: Vec<Plan> = Vec::new();
    let mut next_number = 16u64;
    let root_children = flatten(&opts.tree, 5, &mut plans, &mut next_number);
    let _ = &root_children;

    let user_records = plans.len() as u64;
    let total_records = 16 + user_records.max(opts.mft_records);
    let mft_bytes = total_records * rec as u64;
    let mft_clusters = mft_bytes.div_ceil(cs).max(1);
    let mirr_clusters = (4 * rec as u64).div_ceil(cs).max(1);
    let upcase_bytes = crate::upcase::TABLE_BYTES as u64;
    let upcase_clusters = upcase_bytes.div_ceil(cs);

    // 2. Metadata layout.
    let mft_lcn = 1u64;
    let mirr_lcn = mft_lcn + mft_clusters;
    let upcase_lcn = mirr_lcn + mirr_clusters;
    let bitmap_lcn = upcase_lcn + upcase_clusters;
    let bitmap_bytes = total_clusters.div_ceil(8);
    let bitmap_clusters = bitmap_bytes.div_ceil(cs).max(1);

    let mut used: BTreeSet<u64> = BTreeSet::new();
    let mut next_free = bitmap_lcn + bitmap_clusters;
    for lcn in 0..next_free {
        used.insert(lcn);
    }

    // 3. Data allocation.
    let alloc = |count: u64, used: &mut BTreeSet<u64>, next: &mut u64| -> Result<u64> {
        if *next + count > total_clusters {
            return Err(Error::InvalidArg(
                "image is too small for its contents".into(),
            ));
        }
        let start = *next;
        for i in 0..count {
            used.insert(start + i);
        }
        *next += count;
        Ok(start)
    };

    // `$LogFile` first. It is a real journal, not a stub: 64 pages of it, two of which are restart
    // pages (F-610). A volume whose log a real NTFS driver cannot load is a volume Windows offers
    // to format — measured with Paragon's `chkntfs`, which said `Failed to load NTFS journal` about
    // every volume we used to make. The `busy_logfile` fixture keeps the log's space but leaves it
    // unreadable, which is what "Windows did not finish" looks like to us (F-403).
    let logfile_bytes = crate::journal::DEFAULT_BYTES;
    let logfile_clusters = logfile_bytes.div_ceil(cs).max(2);
    let logfile_lcn = alloc(logfile_clusters, &mut used, &mut next_free)?;

    // Which directories need `$INDEX_ALLOCATION`? Decided by building a trial index root and
    // measuring it: a root that would not fit in a 1 KiB record moves its keys into INDX blocks.
    let upcase = UpCase::synthesize();
    let mut block_plan: Vec<(usize, usize)> = Vec::new();
    for (i, p) in plans.iter().enumerate() {
        if !p.is_dir {
            continue;
        }
        let children: Vec<&Plan> = p.children.iter().map(|c| &plans[*c]).collect();
        if !index_fits_inline(&children, geo, &upcase) {
            block_plan.push((i, split_children(&children, geo.block, geo.sector).len()));
        } else if opts.index_growth_room && geo.block >= 1024 {
            // A directory that starts empty still gets its `$INDEX_ALLOCATION` up front when the
            // caller asks for growth room. Growing a directory means adding that attribute, and its
            // header has to fit in the record — which is full by the time the inline root
            // overflows. Through a real mount the 62nd file in a fresh directory failed with
            // "record is too full for this attribute".
            //
            // Enough blocks for `INDEX_GROWTH_ROOM_BYTES` of keys, so an ordinary directory never
            // has to grow its run list either. Past that the record genuinely has nowhere to put a
            // longer list, and that is a known limit rather than a surprise.
            //
            // Not for a 512-byte index block: our own reader rejects that geometry
            // ("INDX update sequence count mismatch", T-309 at cluster 512), so reserving one there
            // would trade a growth wall for a corrupt block. Those volumes keep the inline root.
            let blocks = (INDEX_GROWTH_ROOM_BYTES as usize / geo.block).max(1);
            block_plan.push((i, blocks));
        }
    }

    for (i, plan) in plans.iter_mut().enumerate() {
        if plan.is_dir {
            if let Some((_, blocks)) = block_plan.iter().find(|(idx, _)| *idx == i) {
                let lcn = alloc(*blocks as u64, &mut used, &mut next_free)?;
                plan.index_lcn = Some(lcn);
                plan.index_blocks = *blocks;
            }
            continue;
        }
        let len = plan.data.len() as u64;
        plan.data_size = len;
        if len == 0 {
            plan.runs = Vec::new();
            continue;
        }
        let clusters = len.div_ceil(cs);
        plan.alloc_size = clusters * cs;

        if plan.compressed {
            let unit_clusters = 16u64;
            let compressed = lznt1_encode_units(&plan.data, (unit_clusters * cs) as usize);
            let data_clusters = (compressed.len() as u64).div_ceil(cs);
            if data_clusters > unit_clusters {
                return Err(Error::InvalidArg(
                    "fixture too large for a single compression unit".into(),
                ));
            }
            let lcn = alloc(data_clusters, &mut used, &mut next_free)?;
            plan.data = compressed;
            plan.runs = vec![(Some(lcn), data_clusters)];
            if unit_clusters > data_clusters {
                plan.runs.push((None, unit_clusters - data_clusters));
            }
            plan.alloc_size = unit_clusters * cs;
        } else if plan.sparse {
            let gap = 2u64;
            let lcn = alloc(clusters, &mut used, &mut next_free)?;
            plan.runs = vec![(None, gap), (Some(lcn), clusters)];
            plan.data_size = len + gap * cs;
            plan.alloc_size = len + gap * cs;
        } else if plan.fragmented && clusters >= 2 {
            let first = clusters / 2;
            let head = alloc(first, &mut used, &mut next_free)?;
            next_free += 2; // leave a hole so the file really is fragmented
            let tail = alloc(clusters - first, &mut used, &mut next_free)?;
            plan.runs = vec![(Some(head), first), (Some(tail), clusters - first)];
        } else {
            let lcn = alloc(clusters, &mut used, &mut next_free)?;
            plan.runs = vec![(Some(lcn), clusters)];
        }
    }

    // Root directory index blocks, if its children do not fit inline. Same reasoning as the other
    // directories: give the root room for ~16 KiB of keys up front, so adding to it does not need a
    // new attribute in a full record.
    let root_children_plans: Vec<&Plan> = plans.iter().filter(|p| p.parent == 5).collect();
    let root_blocks_needed = !index_fits_inline(&root_children_plans, geo, &upcase);
    let root_block_count = if root_blocks_needed {
        split_children(&root_children_plans, geo.block, geo.sector).len()
    } else if opts.index_growth_room && geo.block >= 1024 {
        (INDEX_GROWTH_ROOM_BYTES as usize / geo.block).max(1)
    } else {
        0
    };
    let root_index_lcn = if root_block_count > 0 {
        Some(alloc(root_block_count as u64, &mut used, &mut next_free)?)
    } else {
        None
    };

    // `$MFT` names its own slots in `$BITMAP`, one bit per record. Windows and chkdsk read it, and
    // it is the record allocator the write path consults before scanning records. A table too large
    // for a resident value keeps its map in clusters instead (F-223).
    let mft_map_bytes = total_records.div_ceil(8) as usize;
    let mut mft_bitmap = vec![0u8; mft_map_bytes];
    for n in 0..16 + user_records {
        mft_bitmap[(n / 8) as usize] |= 1 << (n % 8);
    }
    let mft_map_runs: Option<(u64, u64)> = if mft_map_bytes > RESIDENT_MAP_LIMIT {
        let clusters = (mft_map_bytes as u64).div_ceil(cs);
        let lcn = alloc(clusters, &mut used, &mut next_free)?;
        Some((lcn, clusters))
    } else {
        None
    };

    // 4. Build records.
    let upcase = UpCase::synthesize();
    let upcase_bytes_vec = upcase.to_bytes();
    let bitmap = build_bitmap(&used, total_clusters);
    let boot = crate::boot::BootSector::build(
        sector as u16,
        sectors_per_cluster as u8,
        opts.size_bytes / sector as u64,
        mft_lcn,
        mirr_lcn,
        0x4665_7272_6974_6501,
        -((rec.trailing_zeros()) as i8),
    );

    let mut records: Vec<Vec<u8>> = Vec::with_capacity(total_records as usize);
    // 0..15: system records.
    records.push(system_record(
        0,
        "$MFT",
        vec![
            std_info(FILE_ATTR_ARCHIVE),
            file_name(
                5,
                "$MFT",
                mft_bytes,
                mft_bytes,
                FILE_ATTR_ARCHIVE,
                &[],
                false,
            ),
            data_nonresident(
                &[(Some(mft_lcn), mft_clusters)],
                mft_clusters * cs,
                mft_bytes,
                mft_bytes,
                ATTR_DATA,
                false,
            ),
            match mft_map_runs {
                Some((lcn, clusters)) => data_nonresident(
                    &[(Some(lcn), clusters)],
                    clusters * cs,
                    mft_map_bytes as u64,
                    mft_map_bytes as u64,
                    ATTR_BITMAP,
                    false,
                ),
                None => attr_resident(ATTR_BITMAP, 0, &mft_bitmap),
            },
        ],
        geo,
    )?);
    records.push(system_record(
        1,
        "$MFTMirr",
        vec![
            std_info(FILE_ATTR_ARCHIVE),
            file_name(5, "$MFTMirr", 4 * rec as u64, 4 * rec as u64, 0, &[], false),
            data_nonresident(
                &[(Some(mirr_lcn), mirr_clusters)],
                mirr_clusters * cs,
                4 * rec as u64,
                4 * rec as u64,
                ATTR_DATA,
                false,
            ),
        ],
        geo,
    )?);

    let mut logfile_record = vec![
        std_info(FILE_ATTR_ARCHIVE),
        file_name(5, "$LogFile", 0, 0, 0, &[], false),
    ];
    logfile_record.push(data_nonresident(
        &[(Some(logfile_lcn), logfile_clusters)],
        logfile_clusters * cs,
        logfile_clusters * cs,
        logfile_clusters * cs,
        ATTR_DATA,
        false,
    ));
    records.push(system_record(2, "$LogFile", logfile_record, geo)?);

    let mut vol_info = vec![0u8; 12];
    vol_info[0] = 3; // major
    vol_info[1] = 1; // minor
    if opts.dirty {
        vol_info[4..6].copy_from_slice(&1u16.to_le_bytes());
    }
    records.push(system_record(
        3,
        "$Volume",
        vec![
            std_info(0),
            file_name(5, "$Volume", 0, 0, 0, &[], false),
            attr_resident(ATTR_VOLUME_NAME, 0, &utf16_bytes(&opts.label)),
            attr_resident(ATTR_VOLUME_INFORMATION, 0, &vol_info),
        ],
        geo,
    )?);
    records.push(system_record(
        4,
        "$AttrDef",
        vec![
            std_info(0),
            file_name(5, "$AttrDef", 0, 0, 0, &[], false),
            data_resident(&attr_def_table()),
        ],
        geo,
    )?);

    // Root directory (record 5).
    let mut root_attrs = vec![
        std_info(FILE_ATTR_DIRECTORY),
        file_name(5, ".", 0, 0, FILE_ATTR_DIRECTORY, &[], true),
        index_root_for(&root_children_plans, root_index_lcn, geo, &upcase)?,
    ];
    if let Some(lcn) = root_index_lcn {
        let bytes = root_block_count as u64 * cs;
        root_attrs.push(data_nonresident(
            &[(Some(lcn), root_block_count as u64)],
            bytes,
            bytes,
            bytes,
            ATTR_INDEX_ALLOCATION,
            false,
        ));
    }
    records.push(system_record(5, ".", root_attrs, geo)?);

    records.push(system_record(
        6,
        "$Bitmap",
        vec![
            std_info(0),
            file_name(
                5,
                "$Bitmap",
                bitmap.len() as u64,
                bitmap.len() as u64,
                0,
                &[],
                false,
            ),
            // Real NTFS keeps $Bitmap non-resident; a resident copy overflows any real volume.
            data_nonresident(
                &[(Some(bitmap_lcn), bitmap_clusters)],
                bitmap_clusters * cs,
                bitmap.len() as u64,
                bitmap.len() as u64,
                ATTR_DATA,
                false,
            ),
        ],
        geo,
    )?);
    records.push(system_record(
        7,
        "$Boot",
        vec![
            std_info(0),
            file_name(5, "$Boot", cs, cs, 0, &[], false),
            data_nonresident(&[(Some(0), 1)], cs, cs, cs, ATTR_DATA, false),
        ],
        geo,
    )?);
    records.push(system_record(
        8,
        "$BadClus",
        vec![
            std_info(0),
            file_name(5, "$BadClus", 0, 0, 0, &[], false),
            data_resident(&[]),
        ],
        geo,
    )?);
    records.push(system_record(
        9,
        "$Secure",
        vec![
            std_info(0),
            file_name(5, "$Secure", 0, 0, 0, &[], false),
            data_resident(&[]),
        ],
        geo,
    )?);
    records.push(system_record(
        10,
        "$UpCase",
        vec![
            std_info(0),
            file_name(5, "$UpCase", upcase_bytes, upcase_bytes, 0, &[], false),
            data_nonresident(
                &[(Some(upcase_lcn), upcase_clusters)],
                upcase_clusters * cs,
                upcase_bytes,
                upcase_bytes,
                ATTR_DATA,
                false,
            ),
        ],
        geo,
    )?);
    records.push(system_record(
        11,
        "$Extend",
        vec![
            std_info(FILE_ATTR_DIRECTORY),
            file_name(5, "$Extend", 0, 0, FILE_ATTR_DIRECTORY, &[], true),
            index_root_for(&[], None, geo, &upcase)?,
        ],
        geo,
    )?);

    // 5. Records 12-15 are reserved in NTFS; user records must therefore start at index 16.
    for n in 12..16u64 {
        records.push(build_record(n, 1, &[std_info(0)], geo)?);
    }

    // 6. User records, in plan order (number - 16).
    for plan in plans.iter() {
        let children: Vec<&Plan> = plan.children.iter().map(|i| &plans[*i]).collect();
        let mut attrs = vec![
            std_info(plan_flags(plan)),
            file_name(
                plan.parent,
                &plan.name,
                plan.data_size,
                plan.alloc_size,
                plan_flags(plan),
                &[],
                plan.is_dir,
            ),
        ];
        if plan.is_dir {
            attrs.push(index_root_for(&children, plan.index_lcn, geo, &upcase)?);
            if let Some(lcn) = plan.index_lcn {
                attrs.push(data_nonresident(
                    &[(Some(lcn), plan.index_blocks as u64)],
                    plan.index_blocks as u64 * cs,
                    plan.index_blocks as u64 * cs,
                    plan.index_blocks as u64 * cs,
                    ATTR_INDEX_ALLOCATION,
                    false,
                ));
            }
        } else if plan.data_size == 0 && plan.runs.is_empty() {
            attrs.push(data_resident(&[]));
        } else {
            let mut nres = data_nonresident(
                &plan.runs,
                plan.alloc_size.max(plan.data_size),
                plan.data_size,
                plan.data_size,
                ATTR_DATA,
                plan.compressed,
            );
            if plan.compressed {
                mark_compressed(&mut nres);
            }
            attrs.push(nres);
        }
        if let Some(rp) = &plan.reparse {
            attrs.push(attr_resident(ATTR_REPARSE_POINT, 0, rp));
        }
        records.push(build_record(
            plan.number,
            if plan.is_dir { 3 } else { 1 },
            &attrs,
            geo,
        )?);
    }

    // 7. Assemble the image.
    put(0, &boot)?;
    // A real NTFS volume keeps a copy of the boot sector in its last sector, and both Windows and
    // `chkdsk` treat it as the recovery path for a damaged first sector. We had never written one —
    // found when an independent reader (The Sleuth Kit) refused the volume outright. The copy sits in
    // the volume's final 512 bytes, whatever the cluster size.
    put(opts.size_bytes - sector as u64, &boot)?;
    let mft_off = mft_lcn * cs;
    for (i, record) in records.iter().enumerate() {
        put(mft_off + i as u64 * rec as u64, record)?;
    }
    let mirr_off = mirr_lcn * cs;
    for (i, record) in records.iter().take(4).enumerate() {
        put(mirr_off + i as u64 * rec as u64, record)?;
    }
    // A clean journal, or a deliberately unreadable one for the busy fixture.
    let log = if opts.busy_logfile {
        vec![0u8; (logfile_clusters * cs) as usize]
    } else {
        crate::journal::build(logfile_clusters * cs, sector as u32)
    };
    put(logfile_lcn * cs, &log)?;
    put(upcase_lcn * cs, &upcase_bytes_vec)?;
    put(bitmap_lcn * cs, &bitmap)?;
    if let Some((lcn, _)) = mft_map_runs {
        put(lcn * cs, &mft_bitmap)?;
    }

    // File data.
    for plan in plans.iter() {
        if plan.is_dir || plan.data.is_empty() {
            continue;
        }
        let mut written = 0usize;
        for (lcn, len) in plan.runs.iter() {
            let Some(lcn) = lcn else { continue };
            let bytes = (*len * cs) as usize;
            let end = (written + bytes).min(plan.data.len());
            if written >= plan.data.len() {
                break;
            }
            put(*lcn * cs, &plan.data[written..end])?;
            written = end;
        }
    }

    // Directory index blocks (root first, then every directory that needed allocation).
    if let Some(lcn) = root_index_lcn {
        let blocks = build_blocks(&root_children_plans, root_block_count, &upcase, geo)?;
        for (i, block) in blocks.iter().enumerate() {
            put(lcn * cs + i as u64 * cs, block)?;
        }
    }
    for i in 0..plans.len() {
        if plans[i].index_lcn.is_none() {
            continue;
        }
        let children: Vec<&Plan> = plans[i].children.iter().map(|c| &plans[*c]).collect();
        let blocks = build_blocks(&children, plans[i].index_blocks, &upcase, geo)?;
        let base = plans[i].index_lcn.unwrap_or(0);
        for (b, block) in blocks.iter().enumerate() {
            put(base * cs + b as u64 * cs, block)?;
        }
    }

    Ok(())
}

fn flatten(nodes: &[Node], parent: u64, plans: &mut Vec<Plan>, next: &mut u64) -> Vec<usize> {
    let mut ids = Vec::new();
    for n in nodes {
        let id = plans.len();
        let number = *next;
        *next += 1;
        plans.push(Plan {
            number,
            parent,
            name: n.name.clone(),
            is_dir: n.data.is_none(),
            data: n.data.clone().unwrap_or_default(),
            fragmented: n.fragmented,
            compressed: n.compressed,
            sparse: n.sparse,
            readonly: n.readonly,
            reparse: n.reparse.clone(),
            runs: Vec::new(),
            data_size: 0,
            alloc_size: 0,
            index_lcn: None,
            index_blocks: 0,
            children: Vec::new(),
        });
        ids.push(id);
        let child_ids = flatten(&n.children, number, plans, next);
        plans[id].children = child_ids;
    }
    ids
}

fn entry_bytes(plan: &Plan) -> usize {
    align8(16 + 0x42 + 2 * plan.name.encode_utf16().count())
}

/// Build the real index root and see whether the record still fits. Exact beats estimated:
/// an optimistic budget here is what produces "attributes overflow" at write time.
fn index_fits_inline(children: &[&Plan], geo: Geo, upcase: &UpCase) -> bool {
    let Ok(root) = index_root_for(children, None, geo, upcase) else {
        return false;
    };
    let attrs = std_info(FILE_ATTR_DIRECTORY).len()
        + file_name(5, ".", 0, 0, FILE_ATTR_DIRECTORY, &[], true).len()
        + root.len();
    0x38 + attrs + 4 <= geo.record
}

fn build_blocks(
    children: &[&Plan],
    blocks: usize,
    upcase: &UpCase,
    geo: Geo,
) -> Result<Vec<Vec<u8>>> {
    let mut sorted: Vec<&Plan> = children.to_vec();
    sorted.sort_by(|a, b| upcase.cmp_name(&utf16_units(&a.name), &utf16_units(&b.name)));
    let mut chunks = split_children(&sorted, geo.block, geo.sector);
    let blocks = blocks.max(1);
    while chunks.len() > blocks {
        // Overflow into the last block rather than failing: block layout is an optimisation.
        let last = chunks.pop().unwrap_or_default();
        if let Some(prev) = chunks.last_mut() {
            prev.extend(last);
        }
    }
    while chunks.len() < blocks {
        chunks.push(Vec::new());
    }
    let mut out = Vec::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let next_vcn = if i + 1 < chunks.len() {
            Some((i + 1) as u64)
        } else {
            None
        };
        out.push(build_indx_block(i as u64, chunk, next_vcn, geo)?);
    }
    Ok(out)
}

/// Pack entries into blocks by bytes, not by count: an index block is 4 KiB of `$FILE_NAME` keys.
fn split_children<'a>(children: &[&'a Plan], block: usize, sector: usize) -> Vec<Vec<&'a Plan>> {
    let block_capacity = block - crate::index::indx_entries_start(block, sector);
    let mut out: Vec<Vec<&Plan>> = Vec::new();
    let mut cur: Vec<&Plan> = Vec::new();
    let mut bytes = 0usize;
    for c in children {
        let e = entry_bytes(c);
        // 24, not 16: the end marker is a full entry (0x10 of header plus its 8-byte child VCN).
        if !cur.is_empty() && (bytes + e + 24 > block_capacity || cur.len() >= ENTRIES_PER_BLOCK) {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        bytes += e;
        cur.push(c);
    }
    out.push(cur);
    out
}

fn plan_flags(p: &Plan) -> u32 {
    if p.is_dir {
        FILE_ATTR_DIRECTORY
    } else if p.reparse.is_some() {
        FILE_ATTR_ARCHIVE | FILE_ATTR_REPARSE_POINT
    } else if p.readonly {
        FILE_ATTR_ARCHIVE | FILE_ATTR_READONLY
    } else {
        FILE_ATTR_ARCHIVE
    }
}

fn utf16_units(s: &str) -> Vec<u16> {
    crate::name::to_storage(s).unwrap_or_else(|_| s.encode_utf16().collect())
}

fn utf16_bytes(s: &str) -> Vec<u8> {
    let mut v = Vec::new();
    for u in s.encode_utf16() {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

fn build_record(number: u64, flags: u16, attrs: &[Vec<u8>], geo: Geo) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; geo.record];
    buf[0..4].copy_from_slice(b"FILE");
    let usa_off = 0x30usize;
    let usa_count = 1 + geo.record / geo.sector;
    buf[4..6].copy_from_slice(&(usa_off as u16).to_le_bytes());
    buf[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
    buf[0x10..0x12].copy_from_slice(&1u16.to_le_bytes()); // sequence
    buf[0x12..0x14].copy_from_slice(&1u16.to_le_bytes()); // link count
    let mut off = 0x38usize;
    buf[0x14..0x16].copy_from_slice(&(off as u16).to_le_bytes());
    buf[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
    buf[0x1C..0x20].copy_from_slice(&(geo.record as u32).to_le_bytes());
    for a in attrs {
        if off + a.len() > geo.record - 8 {
            return Err(Error::InvalidArg(format!(
                "record {number} attributes overflow"
            )));
        }
        buf[off..off + a.len()].copy_from_slice(a);
        off += a.len();
    }
    buf[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    off += 4;
    buf[0x18..0x1C].copy_from_slice(&(off as u32).to_le_bytes());
    buf[0x28..0x2A].copy_from_slice(&(attrs.len() as u16 + 1).to_le_bytes()); // next attr id

    // Apply the update sequence array: save each sector's last two bytes, write the USN.
    let usn = 1u16.to_le_bytes();
    buf[usa_off..usa_off + 2].copy_from_slice(&usn);
    for i in 1..usa_count {
        let end = i * geo.sector;
        let saved = [buf[end - 2], buf[end - 1]];
        buf[usa_off + i * 2] = saved[0];
        buf[usa_off + i * 2 + 1] = saved[1];
        buf[end - 2..end].copy_from_slice(&usn);
    }
    Ok(buf)
}

fn system_record(number: u64, name: &str, attrs: Vec<Vec<u8>>, geo: Geo) -> Result<Vec<u8>> {
    let flags = if matches!(name, "." | "$Extend") {
        3
    } else {
        1
    };
    build_record(number, flags, &attrs, geo)
}

fn attr_resident(type_code: u32, id: u16, value: &[u8]) -> Vec<u8> {
    let mut a = vec![0u8; 0x18];
    a[0..4].copy_from_slice(&type_code.to_le_bytes());
    a[8] = 0;
    a[0x0E..0x10].copy_from_slice(&id.to_le_bytes());
    a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
    a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
    a.extend_from_slice(value);
    // Attributes are 8-byte aligned on disk, and the length field includes the padding.
    a.resize(align8(a.len()), 0);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

fn data_resident(value: &[u8]) -> Vec<u8> {
    attr_resident(ATTR_DATA, 0, value)
}

fn data_nonresident(
    runs: &[(Option<u64>, u64)],
    alloc_size: u64,
    data_size: u64,
    init_size: u64,
    type_code: u32,
    compressed: bool,
) -> Vec<u8> {
    let encoded = runlist::encode(runs);
    let mut a = vec![0u8; 0x40];
    a[0..4].copy_from_slice(&type_code.to_le_bytes());
    a[8] = 1; // non-resident
    a[0x0A..0x0C].copy_from_slice(&0x40u16.to_le_bytes()); // name offset
    a[0x0C..0x0E].copy_from_slice(&if compressed { 1u16 } else { 0u16 }.to_le_bytes());
    a[0x18..0x20].copy_from_slice(
        &runs
            .iter()
            .map(|(_, l)| *l)
            .sum::<u64>()
            .saturating_sub(1)
            .to_le_bytes(),
    );
    a[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
    if compressed {
        a[0x22..0x24].copy_from_slice(&4u16.to_le_bytes());
    }
    a[0x28..0x30].copy_from_slice(&alloc_size.to_le_bytes());
    a[0x30..0x38].copy_from_slice(&data_size.to_le_bytes());
    a[0x38..0x40].copy_from_slice(&init_size.to_le_bytes());
    a.extend_from_slice(&encoded);
    while a.len() % 8 != 0 {
        a.push(0);
    }
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

fn mark_compressed(a: &mut [u8]) {
    a[0x0C..0x0E].copy_from_slice(&1u16.to_le_bytes());
    a[0x22..0x24].copy_from_slice(&4u16.to_le_bytes()); // 2^4 = 16 clusters per unit
}

fn std_info(flags: u32) -> Vec<u8> {
    let mut v = vec![0u8; 72];
    for i in 0..4 {
        v[i * 8..i * 8 + 8].copy_from_slice(&FIXTURE_FILETIME.to_le_bytes());
    }
    v[0x20..0x24].copy_from_slice(&flags.to_le_bytes());
    attr_resident(ATTR_STANDARD_INFORMATION, 0, &v)
}

fn file_name(
    parent: u64,
    name: &str,
    size: u64,
    alloc: u64,
    flags: u32,
    _extra: &[u8],
    is_dir: bool,
) -> Vec<u8> {
    let units: Vec<u16> = utf16_units(name);
    let mut v = vec![0u8; 0x42];
    let mut parent_ref = parent & 0x0000_FFFF_FFFF_FFFF;
    parent_ref |= 1u64 << 48; // sequence 1
    v[0x00..0x08].copy_from_slice(&parent_ref.to_le_bytes());
    for i in 0..4 {
        v[0x08 + i * 8..0x08 + i * 8 + 8].copy_from_slice(&FIXTURE_FILETIME.to_le_bytes());
    }
    v[0x28..0x30].copy_from_slice(&alloc.to_le_bytes());
    v[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    let flags = if is_dir {
        flags | FILE_ATTR_DIRECTORY
    } else {
        flags
    };
    v[0x38..0x3C].copy_from_slice(&flags.to_le_bytes());
    v[0x40] = units.len() as u8;
    v[0x41] = 3; // Win32 + DOS namespace
    for u in &units {
        v.extend_from_slice(&u.to_le_bytes());
    }
    attr_resident(ATTR_FILE_NAME, 0, &v)
}

fn index_entry_bytes(child: &Plan, upcase: &UpCase) -> Vec<u8> {
    let _ = upcase;
    let units: Vec<u16> = utf16_units(&child.name);
    let mut key = vec![0u8; 0x42];
    let parent_ref = (child.parent & 0x0000_FFFF_FFFF_FFFF) | (1u64 << 48);
    key[0..8].copy_from_slice(&parent_ref.to_le_bytes());
    for i in 0..4 {
        key[0x08 + i * 8..0x08 + i * 8 + 8].copy_from_slice(&FIXTURE_FILETIME.to_le_bytes());
    }
    key[0x28..0x30].copy_from_slice(&child.alloc_size.to_le_bytes());
    key[0x30..0x38].copy_from_slice(&child.data_size.to_le_bytes());
    let flags = plan_flags(child);
    key[0x38..0x3C].copy_from_slice(&flags.to_le_bytes());
    key[0x40] = units.len() as u8;
    key[0x41] = 3;
    for u in &units {
        key.extend_from_slice(&u.to_le_bytes());
    }

    let mut e = vec![0u8; 16];
    let file_ref = (child.number & 0x0000_FFFF_FFFF_FFFF) | (1u64 << 48);
    e[0..8].copy_from_slice(&file_ref.to_le_bytes());
    let total = align8(16 + key.len());
    e[8..10].copy_from_slice(&(total as u16).to_le_bytes());
    e[10..12].copy_from_slice(&(key.len() as u16).to_le_bytes());
    e[12..14].copy_from_slice(&0u16.to_le_bytes());
    e.extend_from_slice(&key);
    e.resize(total, 0);
    e
}

fn last_entry_bytes(child_vcn: Option<u64>) -> Vec<u8> {
    let mut e = vec![0u8; 16];
    let flags: u16 = if child_vcn.is_some() { 0x0003 } else { 0x0002 };
    e[8..10].copy_from_slice(&16u16.to_le_bytes());
    e[10..12].copy_from_slice(&0u16.to_le_bytes());
    e[12..14].copy_from_slice(&flags.to_le_bytes());
    if let Some(vcn) = child_vcn {
        e.extend_from_slice(&vcn.to_le_bytes());
    }
    e
}

fn index_root_for(
    children: &[&Plan],
    index_lcn: Option<u64>,
    geo: Geo,
    upcase: &UpCase,
) -> Result<Vec<u8>> {
    let mut sorted: Vec<&Plan> = children.to_vec();
    sorted.sort_by(|a, b| upcase.cmp_name(&utf16_units(&a.name), &utf16_units(&b.name)));

    let mut entries: Vec<u8> = Vec::new();
    if index_lcn.is_some() {
        entries.extend_from_slice(&last_entry_bytes(Some(0)));
    } else {
        for c in &sorted {
            entries.extend_from_slice(&index_entry_bytes(c, upcase));
        }
        entries.extend_from_slice(&last_entry_bytes(None));
    }

    let mut v = vec![0u8; 0x20];
    v[0x00..0x04].copy_from_slice(&ATTR_FILE_NAME.to_le_bytes());
    v[0x04..0x08].copy_from_slice(&1u32.to_le_bytes()); // COLLATION_FILE_NAME
    v[0x08..0x0C].copy_from_slice(&(geo.block as u32).to_le_bytes());
    v[0x0C] = 1; // clusters per index block
    // Index header at 0x10: entries_offset (relative to 0x10), index_length, alloc_size, flags.
    v[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes());
    v[0x14..0x18].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    v[0x18..0x1C].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    v[0x1C] = if index_lcn.is_some() { 1 } else { 0 };
    v.extend_from_slice(&entries);
    Ok(attr_resident(ATTR_INDEX_ROOT, 0, &v))
}

fn build_indx_block(
    vcn: u64,
    children: &[&Plan],
    next_vcn: Option<u64>,
    geo: Geo,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; geo.block];
    buf[0..4].copy_from_slice(b"INDX");
    let usa_off = 0x28usize;
    let usa_count = 1 + buf.len() / geo.sector;
    buf[4..6].copy_from_slice(&(usa_off as u16).to_le_bytes());
    buf[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
    buf[0x10..0x18].copy_from_slice(&vcn.to_le_bytes());

    let mut entries: Vec<u8> = Vec::new();
    let upcase = UpCase::synthesize();
    for c in children {
        entries.extend_from_slice(&index_entry_bytes(c, &upcase));
    }
    entries.extend_from_slice(&last_entry_bytes(next_vcn));

    // The entry area starts after the update-sequence array, not at a fixed 0x40. The array is two
    // bytes per sector: at a 4 KiB block it ends at 0x3A and 0x40 is clear, but an 8 KiB block has 17
    // entries and ends at 0x4A — where the fixed 0x40 put them straight through the entries, and our
    // own reader called the block "index entry length invalid".
    let entries_start = crate::index::indx_entries_start(buf.len(), geo.sector);
    let alloc_size = (buf.len() - entries_start) as u32;
    buf[0x18..0x1C].copy_from_slice(&((entries_start - 0x18) as u32).to_le_bytes());
    buf[0x1C..0x20].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    buf[0x20..0x24].copy_from_slice(&alloc_size.to_le_bytes());
    buf[0x24] = 1;
    if entries_start + entries.len() > buf.len() {
        return Err(Error::InvalidArg("index block overflow".into()));
    }
    buf[entries_start..entries_start + entries.len()].copy_from_slice(&entries);

    let usn = 1u16.to_le_bytes();
    buf[usa_off..usa_off + 2].copy_from_slice(&usn);
    for i in 1..usa_count {
        let end = i * geo.sector;
        let saved = [buf[end - 2], buf[end - 1]];
        buf[usa_off + i * 2] = saved[0];
        buf[usa_off + i * 2 + 1] = saved[1];
        buf[end - 2..end].copy_from_slice(&usn);
    }
    Ok(buf)
}

fn build_bitmap(used: &BTreeSet<u64>, total_clusters: u64) -> Vec<u8> {
    let mut bm = vec![0u8; total_clusters.div_ceil(8) as usize];
    for lcn in used {
        let byte = (*lcn / 8) as usize;
        let bit = (*lcn % 8) as u8;
        bm[byte] |= 1 << bit;
    }
    bm
}

fn attr_def_table() -> Vec<u8> {
    // 0x80-byte entries: name (UTF-16, 128 bytes), type, display rule, collation, flags,
    // min size, max size. Three entries plus a zero terminator is enough for readers we target.
    let mut out = Vec::new();
    out.extend_from_slice(&[0u8; 0x80]);
    out.extend_from_slice(&[0u8; 0x80]);
    out.extend_from_slice(&[0u8; 0x80]);
    out.extend_from_slice(&[0u8; 0x80]);
    out
}

/// LZNT1-encode data into a single compression unit using uncompressed chunks.
///
/// This is valid LZNT1 (chunks may be stored verbatim), which is what a fixture needs: the
/// decompressor's chunk walk and unit arithmetic get exercised without us shipping a compressor.
fn lznt1_encode_units(data: &[u8], unit_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for unit in data.chunks(unit_bytes) {
        for chunk in unit.chunks(crate::lznt1::CHUNK_SIZE) {
            let header = 0x3000u16 | (chunk.len() as u16 - 1);
            out.extend_from_slice(&header.to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out
}

/// Bytes 0x400 marks a file as holding a reparse point.
pub const FILE_ATTR_REPARSE_POINT: u32 = 0x400;

fn symlink_reparse(target: &str) -> Vec<u8> {
    reparse_point(crate::fs::REPARSE_TAG_SYMLINK, target)
}

/// The shared symlink/junction payload: substitute name (`\\??\` form, as Windows writes it),
/// print name (what `readlink` should show), and a flags word.
fn reparse_point(tag: u32, target: &str) -> Vec<u8> {
    const HEADER: usize = 12;
    let subst: Vec<u16> = format!("\\\\??\\{}", target.replace('/', "\\\\"))
        .encode_utf16()
        .collect();
    let print: Vec<u16> = target.encode_utf16().collect();
    let subst_off = HEADER;
    let print_off = HEADER + subst.len() * 2;

    let mut data = Vec::with_capacity(HEADER + (subst.len() + print.len()) * 2);
    data.extend_from_slice(&(subst_off as u16).to_le_bytes());
    data.extend_from_slice(&((subst.len() * 2) as u16).to_le_bytes());
    data.extend_from_slice(&(print_off as u16).to_le_bytes());
    data.extend_from_slice(&((print.len() * 2) as u16).to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // flags: relative path
    for u in subst.iter().chain(print.iter()) {
        data.extend_from_slice(&u.to_le_bytes());
    }

    let mut value = Vec::with_capacity(8 + data.len());
    value.extend_from_slice(&tag.to_le_bytes());
    value.extend_from_slice(&(data.len() as u16).to_le_bytes());
    value.extend_from_slice(&0u16.to_le_bytes());
    value.extend_from_slice(&data);
    value
}
