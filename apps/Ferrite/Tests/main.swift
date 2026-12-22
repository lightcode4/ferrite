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
    check(model.lastError.contains("Work Disk") && model.lastError.contains("EBUSY"), "a failed eject names the volume and the reason")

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

t_110_volume_model_reflects_and_persists()
t_115_the_window_says_only_what_is_true()

if failures == 0 {
    print("appcheck: all checks passed")
    exit(0)
} else {
    print("appcheck: \(failures) check(s) failed")
    exit(1)
}
