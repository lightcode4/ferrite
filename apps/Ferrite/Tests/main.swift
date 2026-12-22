// The headless half of the menu-bar app: the model, driven with no window server, no disk and no
// signed module. `make appcheck` compiles this file with `Sources/VolumeModel.swift` and runs it.
//
// What it proves is exactly what a person would check by hand: the list reflects the mount table,
// a toggle survives a relaunch, eject removes a row or reports why it did not, and every row can
// say *why* it is read-only.

import Foundation

/// Records what the test tells it to, and remembers what was ejected.
final class FakeSource: VolumeSource {
    var records: [VolumeRecord]
    var ejectError: Error?
    var ejected: [String] = []

    init(records: [VolumeRecord] = []) {
        self.records = records
    }

    func list() throws -> [VolumeRecord] { records }

    func eject(record: VolumeRecord) throws {
        if let ejectError { throw ejectError }
        ejected.append(record.device)
        records.removeAll { $0.device == record.device }
    }
}

final class MemoryStore: PreferenceStore {
    var values: [String: String] = [:]
    func string(forKey key: String) -> String? { values[key] }
    func set(_ value: String?, forKey key: String) {
        if let value { values[key] = value } else { values.removeValue(forKey: key) }
    }
}

struct EjectFailure: Error, CustomStringConvertible {
    var description: String { "volume is busy (EBUSY)" }
}

var failures = 0
func check(_ condition: Bool, _ what: String) {
    if condition {
        print("ok   \(what)")
    } else {
        print("FAIL \(what)")
        failures += 1
    }
}

func record(
    _ device: String,
    _ name: String,
    readOnly: Bool,
    capacity: UInt64 = 500_000_000_000,
    free: UInt64 = 250_000_000_000
) -> VolumeRecord {
    VolumeRecord(
        device: device,
        name: name,
        mountPoint: "/Volumes/\(name)",
        readOnly: readOnly,
        capacityBytes: capacity,
        freeBytes: free,
        // Matches what the parser produces, so a fixture cannot quietly reintroduce the "status
        // line is just the badge again" shape that F-115 forbids.
        statusReason: readOnly
            ? "Read-only (mounted read-only)"
            : "Mounted read-write; changes go through the journal"
    )
}

// MARK: - parsing the mount table

let table = """
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
/dev/disk4s1 on /Volumes/Work Disk (ferrite, local, nodev, nosuid, read-only, noowners)
/dev/disk5s2 on /Volumes/Photos (ferrite, local, nodev, nosuid, noowners)
map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)
"""

let parsed = MountTableSource.parse(text: table) { path in
    path == "/Volumes/Work Disk" ? (1_000_000_000_000, 40_000_000_000) : (2_000_000_000_000, 2_000_000_000_000)
}
check(parsed.count == 2, "only ferrite mounts are listed (got \(parsed.count))")
check(parsed.first?.device == "/dev/disk4s1", "the device is the mount table's device")
check(parsed.first?.name == "Work Disk", "a mount point with a space keeps its whole name")
check(parsed.first?.readOnly == true, "`read-only` in the options means read-only")
check(parsed.last?.readOnly == false, "the absence of `read-only` means read-write")
check(parsed.first?.capacityBytes == 1_000_000_000_000, "capacity comes from statfs")
check(parsed.first?.freeBytes == 40_000_000_000, "free space comes from statfs")
check(parsed.allSatisfy { !$0.statusReason.isEmpty }, "every row says why in its own words")
check(
    MountTableSource.parse(text: "garbage\n/dev/disk9 on /Volumes/X (apfs, local)\n") { _ in nil }.isEmpty,
    "a table with no ferrite lines yields no rows"
)

/// The one test id this harness answers to (T-110): everything from here to the summary.
func t_110_volume_model_reflects_and_persists() {
    // MARK: - the model

    let source = FakeSource(records: [
        record("/dev/disk5s2", "Photos", readOnly: false),
        record("/dev/disk4s1", "Work Disk", readOnly: true),
    ])
    let store = MemoryStore()
    let model = VolumeModel(source: source, prefs: store)
    model.refresh()

    check(model.volumes.map(\.name) == ["Photos", "Work Disk"], "rows are ordered by mount point")
    check(model.lastError.isEmpty, "a successful refresh clears the error")
    check(model.nextMountMode(for: model.volumes[1]) == .readWrite, "the default for the next mount is read-write")

    let workDisk = model.volumes[1]
    check(!model.modeIsApplied(for: workDisk), "a read-only mount with a read-write preference is 'applies on next mount'")
    model.setNextMountMode(.readOnly, for: workDisk)
    check(store.values["nextMountMode./dev/disk4s1"] == "ro", "the toggle is persisted by device")
    check(model.modeIsApplied(for: workDisk), "now the preference matches the live mount")

    // Relaunch: a second model over the same store must see the same toggle.
    let relaunched = VolumeModel(source: source, prefs: store)
    relaunched.refresh()
    check(relaunched.nextMountMode(for: relaunched.volumes[1]) == .readOnly, "the toggle survives a relaunch")

    // Eject: success removes the row, failure keeps it and says why.
    model.eject(model.volumes[0])
    check(model.volumes.count == 1, "ejecting removes the row")
    check(source.ejected == ["/dev/disk5s2"], "eject went to the right device")
    check(model.lastError.isEmpty, "a successful eject reports nothing")

    source.ejectError = EjectFailure()
    model.refresh()
    model.eject(model.volumes[0])
    check(model.volumes.count == 1, "a failed eject leaves the volume visible")
    check(model.visibleError.contains("Work Disk") && model.visibleError.contains("EBUSY"), "a failed eject names the volume and the reason")

    // A source that cannot read the table is not an empty machine.
    struct BrokenSource: VolumeSource {
        func list() throws -> [VolumeRecord] { throw EjectFailure() }
        func eject(record: VolumeRecord) throws {}
    }
    let broken = VolumeModel(source: BrokenSource(), prefs: MemoryStore())
    broken.refresh()
    check(broken.volumes.isEmpty && broken.lastError.contains("Could not read the mount table"), "a broken table is reported, not hidden")

    check(VolumeModel.bytes(999) == "999 B", "bytes under a thousand print as bytes")
    check(VolumeModel.bytes(1_500_000) == "1.5 MB", "bytes scale at a thousand")
    check(
        VolumeModel.capacityLabel(record("/dev/disk6", "X", readOnly: false)) == "250.0 GB of 500.0 GB free",
        "the capacity line reads as one sentence"
    )

}

// MARK: - what the window is allowed to say

/// F-115. The window is wrong in a way a test cannot see if it merely compiles, so this pins the
/// three things a person reads: no Markdown punctuation leaking into copy, no invented numbers, and
/// no line that only repeats the badge beside it. Every case below was found by looking at the
/// running window, not by reading the source.
func t_115_the_window_says_only_what_is_true() {
    let mounted = record("/dev/disk6", "Work", readOnly: false)

    // 1. Capacity. `statfs` can fail on a mount we do not own; printing "0 B of 0 B free" states a
    //    number, and that number is a lie. Absence gets admitted instead.
    let unknown = record("/dev/disk8", "Ghost", readOnly: false, capacity: 0, free: 0)
    check(VolumeModel.capacityLabel(unknown) == "capacity unavailable", "an unreadable capacity is not reported as zero bytes")
    check(!VolumeModel.capacityLabel(unknown).contains("0 B"), "no fabricated byte count survives the label")

    // 2. The badge already says the mode. The status line exists to explain a decision, so it must
    //    not be the badge again — that was the state of the window before it was looked at.
    let reason = parsed.last?.statusReason ?? ""
    check(!reason.isEmpty, "a row always carries a reason")
    check(reason != "Read-write" && reason != "Read-only", "the status line is not a copy of the mode badge")
    check(VolumeModel.statusReason(mounted) != VolumeModel.modeLabel(mounted), "status and badge differ for a healthy mount")

    // 3. Copy. Backticks are Markdown; SwiftUI renders them literally. The empty state shipped with
    //    a visible "`ferrite mount`" for exactly one build because nobody read the window.
    let copy = [
        VolumeModel.capacityLabel(mounted),
        VolumeModel.capacityLabel(unknown),
        reason,
    ]
    for line in copy {
        check(!line.contains("`") && !line.contains("**") && !line.contains("_"), "no Markdown punctuation in \"\(line)\"")
    }

    // 4. The version line is data, not a hand-written string, so a bump cannot leave it stale.
    check(VolumeModel.versionLine(short: "0.1.0", build: "1") == "Ferrite 0.1.0 (1)", "the version line is built from the bundle's numbers")
    check(VolumeModel.versionLine(short: "", build: "") == "Ferrite 0.0.0 (0)", "a bundle with no version says so instead of rendering blanks")
}

/// A catalog with no disk behind it: the disks it was told about, the mounts it was told about.
final class FakeCatalog: DiskCatalog {
    var disks: [AttachedDisk]
    var mounts: Set<String>
    var mountError: Error?
    var mounted: [(device: String, at: String, readOnly: Bool)] = []
    var listError: Error?

    init(disks: [AttachedDisk] = [], mounts: Set<String> = []) {
        self.disks = disks
        self.mounts = mounts
    }

    func attachedNTFSDisks() throws -> [AttachedDisk] {
        if let listError { throw listError }
        return disks
    }

    func mountedPaths() throws -> Set<String> { mounts }

    func mount(device: String, at mountPoint: String, readOnly: Bool) throws {
        if let mountError { throw mountError }
        mounted.append((device, mountPoint, readOnly))
        mounts.insert(device)
        disks.removeAll { $0.device == device }
    }
}

struct CatalogFailure: Error, CustomStringConvertible {
    var description: String { "authopen was cancelled" }
}

/// The `diskutil list -plist` shape, trimmed to what matters: one whole-disk NTFS stick, one NTFS
/// partition, and an APFS partition that must not be offered.
func diskutilFixture() -> String {
    """
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
      <key>AllDisksAndPartitions</key>
      <array>
        <dict>
          <key>Content</key><string>Windows_NTFS</string>
          <key>DeviceIdentifier</key><string>disk6</string>
          <key>Size</key><integer>16000000000</integer>
          <key>VolumeName</key><string>USB Stick</string>
        </dict>
        <dict>
          <key>Content</key><string>GUID_partition_scheme</string>
          <key>DeviceIdentifier</key><string>disk4</string>
          <key>Partitions</key>
          <array>
            <dict>
              <key>Content</key><string>Windows_NTFS</string>
              <key>DeviceIdentifier</key><string>disk4s1</string>
              <key>Size</key><integer>500000000000</integer>
              <key>VolumeName</key><string>Windows</string>
            </dict>
            <dict>
              <key>Content</key><string>Apple_APFS</string>
              <key>DeviceIdentifier</key><string>disk4s2</string>
              <key>Size</key><integer>1000000000</integer>
            </dict>
          </array>
        </dict>
      </array>
    </dict>
    </plist>
    """
}

// 1. Parsing: only NTFS is offered, and a whole-disk volume counts as much as a partition.
let parsedDisks = try DiskutilCatalog.parseDisks(plist: diskutilFixture())
check(parsedDisks.map(\.device) == ["/dev/disk6", "/dev/disk4s1"], "both NTFS volumes are offered, and nothing else is")
check(parsedDisks.first?.name == "USB Stick", "a label is used as the name")
check(parsedDisks.last?.sizeBytes == 500_000_000_000, "the partition's size is read, not guessed")
check(!parsedDisks.contains { $0.device == "/dev/disk4s2" }, "an APFS partition is not offered as an NTFS mount")

// 2. A malformed plist is an error, not an empty list — "no disks" and "cannot read the disks" are
//    different answers and the window must not confuse them.
var parseFailed = false
do { _ = try DiskutilCatalog.parseDisks(plist: "not a plist") } catch { parseFailed = true }
check(parseFailed, "a broken diskutil listing is refused")

// 3. Filtering: a disk Ferrite already mounted is not offered again.
let catalog = FakeCatalog(
    disks: parsedDisks,
    mounts: ["/dev/disk4s1"]
)
let model = VolumeModel(source: FakeSource(), prefs: MemoryStore(), catalog: catalog)
model.refresh()
check(model.available.map(\.device) == ["/dev/disk6"], "an already-mounted disk is not offered twice")

// 4. Mount: the mode the toggle holds is the mode that is asked for, at the advertised path.
let prefs = MemoryStore()
let mountedModel = VolumeModel(source: FakeSource(), prefs: MemoryStore(), catalog: catalog)
mountedModel.setNextMountMode(.readOnly, forDevice: "/dev/disk6")
let stick = AttachedDisk(device: "/dev/disk6", name: "USB Stick", sizeBytes: 16_000_000_000)
mountedModel.mount(stick)
check(catalog.mounted.count == 1, "exactly one mount was asked for")
check(catalog.mounted.first?.readOnly == true, "the read-only toggle reached the CLI")
check(catalog.mounted.first?.at == mountedModel.mountPoint(for: stick), "the mount landed at the advertised path")
check(mountedModel.mountPoint(for: stick).hasSuffix("/Volumes/USB Stick"), "the path is ~/Volumes/<label>")
check(mountedModel.available.isEmpty, "the row disappears once it is mounted")
_ = prefs

// 5. A label is Windows' text, not ours: it cannot become a path traversal or an empty component.
func name(_ label: String) -> String {
    VolumeModel.directoryName(for: AttachedDisk(device: "/dev/disk9s1", name: label, sizeBytes: 1))
}
check(name("a/b:c") == "a-b-c", "separators in a label cannot create directories")
check(name("  ") == "disk9s1", "a blank label falls back to the device")
check(name("..") == "disk9s1", "a label cannot walk up a path")

// 6. Failure: the user cancels the authorization dialog, or the disk is busy. The row stays and the
//    sentence names the volume — the same rule as eject.
let failing = FakeCatalog(disks: [stick], mounts: [])
failing.mountError = CatalogFailure()
let failingModel = VolumeModel(source: FakeSource(), prefs: MemoryStore(), catalog: failing)
failingModel.refresh()
failingModel.mount(stick)
check(failingModel.visibleError.contains("USB Stick"), "a failed mount names the volume")
check(failingModel.visibleError.contains("authopen"), "the CLI's own reason survives to the window")

// 6b. And it survives the poll. The five-second refresh clears read errors on a healthy machine; an
//     action's verdict must not be cleared with them, or the sentence is gone before it is read.
failingModel.refresh()
failingModel.refresh()
check(failingModel.visibleError.contains("authopen"), "a poll does not wipe the failure the user is reading")
check(failingModel.actionError == failingModel.visibleError, "the action's verdict is the one speaking")
// The next action clears it — a stale verdict would lie about what just happened.
failingModel.setNextMountMode(.readOnly, forDevice: stick.device)
check(failingModel.visibleError.isEmpty, "the next action clears the previous verdict")
check(!failingModel.available.isEmpty, "a disk that failed to mount is still offered")

// 7. A catalog that cannot be read says so instead of showing an empty machine.
let blind = FakeCatalog()
blind.listError = CatalogFailure()
let blindModel = VolumeModel(source: FakeSource(), prefs: MemoryStore(), catalog: blind)
blindModel.refresh()
check(blindModel.visibleError.contains("attached disks"), "an unreadable disk list is admitted")

t_110_volume_model_reflects_and_persists()
t_115_the_window_says_only_what_is_true()

if failures == 0 {
    print("appcheck: all checks passed")
    exit(0)
} else {
    print("appcheck: \(failures) check(s) failed")
    exit(1)
}
