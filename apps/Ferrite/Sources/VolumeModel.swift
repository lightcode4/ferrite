// VolumeModel — what the menu bar shows, with no UI attached.
//
// Everything here is Foundation: the table of mounted Ferrite volumes, the per-volume
// next-mount mode, and eject. The SwiftUI layer above it only renders this, which is what makes
// the behaviour testable without a mount, a window server or a signed module (`make appcheck`).
//
// The truth about what is mounted comes from `mount(8)` filtered to `ferrite`: FSKit registers the
// filesystem type, so a volume served by our module is visible there and nowhere else. Capacity
// comes from `statfs` on the mount point. What Ferrite has decided — the mode the *next* mount
// should use — is not on disk in the volume; it is our own preference, so it lives in
// UserDefaults and is replayed on the next mount.

import Foundation

/// One mounted volume, as the menu bar needs it.
public struct VolumeRecord: Equatable {
    /// The device (`/dev/disk4s1`) — stable while attached, and what eject needs.
    public var device: String
    /// What identifies this row. Not the device: every loopback NFS export on this machine is
    /// `127.0.0.1:/export`, so keying rows by device collapsed three mounted volumes into one — the
    /// window showed one and hid two (F-630).
    public var id: String { mountPoint }
    /// The last path component of the mount point — `mnt2` — which is where the volume is, not what
    /// it is called.
    public var name: String
    /// The NTFS label out of `$Volume` (`Work Disk`), when the CLI could read it. This is the name a
    /// person gave the disk, and it is what a row should say (F-635).
    public var label: String?
    /// What a row is titled with: the volume's own name, falling back to the mount point's last
    /// segment when the volume has no label or could not be opened.
    public var title: String {
        if let label, !label.trimmingCharacters(in: .whitespaces).isEmpty { return label }
        return name
    }
    /// The mount point, for a person who needs to know where the volume actually is.
    public var location: String { mountPoint }
    public var mountPoint: String
    /// What this mount actually is, right now — not what the user asked for.
    public var readOnly: Bool
    public var capacityBytes: UInt64
    public var freeBytes: UInt64
    /// Never empty: "Read-write", "Read-only (mounted read-only by the module)", or a refusal code.
    public var statusReason: String

    public init(
        device: String,
        name: String,
        mountPoint: String,
        readOnly: Bool,
        capacityBytes: UInt64,
        freeBytes: UInt64,
        statusReason: String,
        label: String? = nil
    ) {
        self.device = device
        self.name = name
        self.mountPoint = mountPoint
        self.readOnly = readOnly
        self.capacityBytes = capacityBytes
        self.freeBytes = freeBytes
        self.statusReason = statusReason
        self.label = label
    }
}

/// Where records come from and where eject goes. A protocol so the tests can answer without a
/// disk, and so the real implementation stays a thin shell over `mount` and `statfs`.
public protocol VolumeSource {
    func list() throws -> [VolumeRecord]
    func eject(record: VolumeRecord) throws
}

/// Small key-value store: UserDefaults in the app, a dictionary in tests.
public protocol PreferenceStore: AnyObject {
    func string(forKey key: String) -> String?
    func set(_ value: String?, forKey key: String)
}

/// The app's store. A wrapper rather than a `UserDefaults` extension: `UserDefaults.set(_:forKey:)`
/// already takes `Any?`, and an overload would make every call site a guessing game.
public final class DefaultsStore: PreferenceStore {
    private let defaults: UserDefaults
    public init(suite: String? = nil) {
        defaults = suite.flatMap { UserDefaults(suiteName: $0) } ?? .standard
    }
    public func string(forKey key: String) -> String? { defaults.string(forKey: key) }
    public func set(_ value: String?, forKey key: String) {
        if let value { defaults.set(value, forKey: key) } else { defaults.removeObject(forKey: key) }
    }
}

/// The one place the menu bar's state lives.
public final class VolumeModel {
    public enum NextMountMode: String {
        case readOnly = "ro"
        case readWrite = "rw"

        public var label: String {
            switch self {
            case .readOnly: "Read-only"
            case .readWrite: "Read-write"
            }
        }
    }

    /// Prefix for the per-volume keys. The tag is the mount table's own naming, so a volume that
    /// moves between ports (`disk4s1` → `disk6s1`) starts with a clean preference instead of
    /// inheriting another disk's toggle.
    private static let nextModePrefix = "nextMountMode."

    private let source: VolumeSource
    private let prefs: PreferenceStore
    private let catalog: DiskCatalog

    /// The last failure of a *read* — the mount table or the disk list could not be read. Cleared by
    /// the next successful refresh.
    public private(set) var lastError: String = ""
    /// The last failure of an *action* the user took (mount, eject). It survives refreshes on
    /// purpose: a poll every five seconds must not wipe the sentence the person is still reading.
    /// Cleared when the next action starts.
    public private(set) var actionError: String = ""

    /// The one line the window shows in red. One rule, in one place, so the window and
    /// `--dump-state` cannot disagree about which failure is speaking.
    public var visibleError: String {
        actionError.isEmpty ? lastError : actionError
    }
    public private(set) var volumes: [VolumeRecord] = []
    /// NTFS partitions that are attached and not mounted by Ferrite yet — the "Mount" rows.
    public private(set) var available: [AttachedDisk] = []

    public init(source: VolumeSource, prefs: PreferenceStore, catalog: DiskCatalog = DiskutilCatalog()) {
        self.source = source
        self.prefs = prefs
        self.catalog = catalog
    }

    /// Re-read the mount table and the attached disks. Failures are reported, not swallowed: an app
    /// that shows an empty list when it could not read the machine is lying about the machine.
    ///
    /// The two questions are independent — a broken `diskutil` must not blank out the volumes that
    /// *are* mounted — so each has its own failure and the volume list wins if both go wrong.
    public func refresh() {
        do {
            volumes = try source.list().sorted { $0.mountPoint < $1.mountPoint }
            lastError = ""
        } catch {
            volumes = []
            lastError = "Could not read the mount table: \(error)"
        }
        refreshAvailable()
    }

    /// Which attached disks are worth offering: NTFS ones Ferrite has not already mounted.
    ///
    /// A failure to list disks is not fatal — a Mac with `diskutil` unreadable still has volumes to
    /// eject — but it is said out loud rather than shown as "no disks attached".
    private func refreshAvailable() {
        let disks: [AttachedDisk]
        do {
            disks = try catalog.attachedNTFSDisks()
        } catch {
            available = []
            if lastError.isEmpty { lastError = "Could not list attached disks: \(error)" }
            return
        }
        let mounted = (try? catalog.mountedPaths()) ?? []
        available = disks.filter { !mounted.contains($0.device) }
    }

    /// Where a mount of this disk will land: `~/Volumes/<label>`, with anything a path cannot hold
    /// replaced. A label is chosen by Windows and can be almost anything, so it is sanitized rather
    /// than trusted.
    public func mountPoint(for disk: AttachedDisk) -> String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        return "\(home)/Volumes/\(VolumeModel.directoryName(for: disk))"
    }

    /// A label made safe for one path component: no separators, no leading dot, never empty.
    public static func directoryName(for disk: AttachedDisk) -> String {
        let cleaned = disk.name
            .replacingOccurrences(of: "/", with: "-")
            .replacingOccurrences(of: ":", with: "-")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if cleaned.isEmpty || cleaned == "." || cleaned == ".." {
            return disk.device.split(separator: "/").last.map(String.init) ?? "NTFS"
        }
        return cleaned
    }

    /// Mount one attached disk, using the mode this device's toggle asked for, then re-read the
    /// machine so the row that appears is the mount that happened rather than the one requested.
    public func mount(_ disk: AttachedDisk) {
        let point = mountPoint(for: disk)
        let readOnly = nextMountMode(forDevice: disk.device) == .readOnly
        actionError = ""
        var failure: String?
        do {
            try FileManager.default.createDirectory(
                atPath: point, withIntermediateDirectories: true)
            try catalog.mount(device: disk.device, at: point, readOnly: readOnly)
        } catch {
            failure = "Could not mount \(disk.name): \(error)"
        }
        // Refresh first (the row should reflect the machine), then report: the failure lives in
        // `actionError`, which no poll clears, so it stays until the person acts again.
        refresh()
        if let failure { actionError = failure }
    }

    /// The mode preference is keyed by the stable device path, the same key the mounted rows use, so
    /// toggling a mounted volume and mounting a freshly attached one speak the same language.
    public func nextMountMode(forDevice device: String) -> NextMountMode {
        guard let raw = prefs.string(forKey: Self.nextModePrefix + device),
            let mode = NextMountMode(rawValue: raw)
        else { return .readWrite }
        return mode
    }

    public func setNextMountMode(_ mode: NextMountMode, forDevice device: String) {
        prefs.set(mode.rawValue, forKey: Self.nextModePrefix + device)
        actionError = ""
    }


    /// The mode the *next* mount of this volume will use. Defaults to read-write: that is what a
    /// user asks for when they install an NTFS driver, and the engine refuses (F-107) when it is
    /// unsafe, so the default is safe to be optimistic about.
    /// Remember the mode for the next mount. The current mount is untouched — changing it would
    /// mean unmounting under whatever is copying a file.
    public func setNextMountMode(_ mode: NextMountMode, for record: VolumeRecord) {
        prefs.set(mode.rawValue, forKey: Self.nextModePrefix + record.id)
    }

    /// True when the current mount already matches what the user asked for next time.
    /// The mode asked for next time, for a mounted volume. Keyed by mount point rather than device
    /// for the same reason the rows are (F-630).
    public func nextMountMode(for record: VolumeRecord) -> NextMountMode {
        guard let raw = prefs.string(forKey: Self.nextModePrefix + record.id),
            let mode = NextMountMode(rawValue: raw)
        else { return .readWrite }
        return mode
    }

    public func modeIsApplied(for record: VolumeRecord) -> Bool {
        switch nextMountMode(for: record) {
        case .readOnly: record.readOnly
        case .readWrite: !record.readOnly
        }
    }

    /// Eject one volume. On failure the row stays: a volume that refused to unmount is still
    /// mounted and must still be visible.
    public func eject(_ record: VolumeRecord) {
        actionError = ""
        do {
            try source.eject(record: record)
            volumes.removeAll { $0.id == record.id }
        } catch {
            actionError = "Could not eject \(record.name): \(error)"
        }
    }

    /// The mode badge is a label, not a sentence: two words, the same two the picker uses, so the
    /// badge and the control cannot disagree about what "read-only" is called.
    public static func modeLabel(_ record: VolumeRecord) -> String {
        record.readOnly ? "Read-only" : "Read-write"
    }

    /// The reason line under a row. It is deliberately the record's own text rather than a
    /// reformatting of the mode, so a refusal from the module survives to the screen unchanged.
    public static func statusReason(_ record: VolumeRecord) -> String {
        record.statusReason
    }

    /// "Ferrite 0.1.0 (1)" — built from the bundle so a version bump cannot leave the footer stale.
    /// Values are passed in rather than read from `Bundle.main` so the test binary, which has no
    /// bundle, exercises exactly the string the app renders.
    public static func versionLine(short: String, build: String) -> String {
        let name = short.isEmpty ? "0.0.0" : short
        let number = build.isEmpty ? "0" : build
        return "Ferrite \(name) (\(number))"
    }

    /// "12.4 GB free of 465 GB", or an admission when the filesystem did not answer. "0 B of 0 B
    /// free" is the failure mode to avoid: it is a number, and it is wrong.
    ///
    /// The word order changed after looking at the window: "1.1 GB of 1.1 GB free" reads as *total*
    /// until the last word, and on a nearly empty fixture volume the two numbers are identical, so the
    /// line said nothing at all (F-630).
    public static func capacityLabel(_ record: VolumeRecord) -> String {
        guard record.capacityBytes > 0 else { return "capacity unavailable" }
        return "\(bytes(record.freeBytes)) free of \(bytes(record.capacityBytes))"
    }

    /// The menu-bar glyph, which is the whole product while the panel is closed. Three states, in the
    /// order a person cares about them: something is mounted read-write; something NTFS is attached
    /// and *not* mounted (the "plugged in my Windows disk" case, which used to look identical to no
    /// disk at all); nothing to do.
    public static func menuBarSymbol(readWriteMounted: Bool, unmountedNTFS: Bool) -> String {
        if readWriteMounted { return "externaldrive.fill" }
        if unmountedNTFS { return "externaldrive.badge.plus" }
        return "externaldrive"
    }

    /// What the menu bar has to be told, computed once so the app and the test cannot disagree about
    /// which state wins.
    public static func menuBarSymbol(volumes: [VolumeRecord], available: [AttachedDisk]) -> String {
        menuBarSymbol(
            readWriteMounted: volumes.contains { !$0.readOnly },
            unmountedNTFS: !available.isEmpty
        )
    }

    public static func bytes(_ value: UInt64) -> String {
        let units = ["B", "KB", "MB", "GB", "TB"]
        var value = Double(value)
        var unit = 0
        while value >= 1000, unit < units.count - 1 {
            value /= 1000
            unit += 1
        }
        if unit == 0 { return "\(Int(value)) B" }
        return String(format: "%.1f %@", value, units[unit])
    }
}

/// The real source: `mount` output plus `statfs`.
public final class MountTableSource: VolumeSource {
    /// Injected so the tests can parse text without running a process, and so the app can point at
    /// a different table if it ever needs to.
    public typealias MountLister = () throws -> String
    public typealias StatFSEvaluator = (String) -> (capacity: UInt64, free: UInt64)?
    /// Mount point → the volume's own label, from `ferrite volume list --json`.
    public typealias LabelLookup = () throws -> [String: String]

    private let listMounts: MountLister
    private let statfsOf: StatFSEvaluator
    private let labelsOf: LabelLookup

    public init(
        listMounts: @escaping MountLister = MountTableSource.systemMounts,
        statfsOf: @escaping StatFSEvaluator = MountTableSource.systemStatFS,
        labels: @escaping LabelLookup = MountTableSource.systemLabels
    ) {
        self.listMounts = listMounts
        self.statfsOf = statfsOf
        self.labelsOf = labels
    }

    public func list() throws -> [VolumeRecord] {
        let text = try listMounts()
        let records = MountTableSource.parse(text: text, statfs: statfsOf)
        // A label is a nicety: a CLI that is missing, still starting or listing a volume that has
        // gone away must leave the rows mounted and titled by their mount point, not empty.
        let labels = (try? labelsOf()) ?? [:]
        return MountTableSource.titled(records, labels: labels)
    }

    /// Attach each volume's own name to the row that shows it.
    ///
    /// Compared by resolved path, because the two sides spell a mount point differently: `mount(8)`
    /// prints `/private/tmp/mntA` and the CLI records the `/tmp/mntA` it was given. The same
    /// directory, two strings, and a row that silently lost its name (F-635).
    public static func titled(
        _ records: [VolumeRecord],
        labels: [String: String]
    ) -> [VolumeRecord] {
        var byPath: [String: String] = [:]
        for (point, label) in labels {
            byPath[canonical(point)] = label
        }
        return records.map { record in
            var copy = record
            copy.label = byPath[canonical(record.mountPoint)]
            return copy
        }
    }

    /// One spelling for a mount point, so `/tmp/x` and `/private/tmp/x` compare equal.
    ///
    /// macOS keeps `/tmp`, `/var` and `/etc` as firmlinks under `/private`, so `mount(8)` prints the
    /// resolved form while the CLI records the path it was handed. `NSString`'s
    /// `resolvingSymlinksInPath` does not know about firmlinks (measured: it leaves `/tmp` alone),
    /// so the prefix is stripped on both sides instead — no filesystem call, and nothing to be
    /// wrong about when the directory is not there.
    public static func canonical(_ path: String) -> String {
        for root in ["/private/tmp", "/private/var", "/private/etc"]
        where path == root || path.hasPrefix(root + "/") {
            return String(path.dropFirst("/private".count))
        }
        return path
    }

    /// Parse the CLI's `volume list --json` into mount point → label. Only volumes the CLI could
    /// open appear; a `null` label or a `null` mount point is simply absent.
    public static func labels(fromVolumeListJSON json: String) -> [String: String] {
        guard let data = json.data(using: .utf8),
            let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            let volumes = root["volumes"] as? [[String: Any]]
        else { return [:] }
        var out: [String: String] = [:]
        for volume in volumes {
            guard let point = volume["mount_point"] as? String,
                let label = volume["label"] as? String,
                !label.trimmingCharacters(in: .whitespaces).isEmpty
            else { continue }
            out[point] = label
        }
        return out
    }

    /// The real lookup: ask the CLI, which reads `$Volume` for each listed image.
    public static func systemLabels() throws -> [String: String] {
        guard let cli = DiskutilCatalog.findCLI() else { return [:] }
        let result = try DiskutilCatalog.runProcess([cli, "volume", "list", "--json"])
        guard result.status == 0 else { return [:] }
        return labels(fromVolumeListJSON: result.out)
    }

    public func eject(record: VolumeRecord) throws {
        // `diskutil eject` is the only supported way to ask for an unmount that also releases the
        // device; a plain `umount` leaves the disk attached and the FSKit session alive.
        //
        // Except for the loopback export, whose "device" is `127.0.0.1:/export` and not a disk at
        // all: `diskutil eject` answers "not a whole disk", so that row could never be removed
        // (F-630). A volume with no device behind it is unmounted at its mount point.
        let realDevice = record.device.hasPrefix("/dev/")
        let process = Process()
        process.executableURL = URL(
            fileURLWithPath: realDevice ? "/usr/sbin/diskutil" : "/sbin/umount")
        process.arguments = realDevice ? ["eject", record.device] : [record.mountPoint]
        let pipe = Pipe()
        process.standardError = pipe
        process.standardOutput = pipe
        try process.run()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            let data = pipe.fileHandleForReading.readDataToEndOfFile()
            let message = String(decoding: data, as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            throw EjectError(message: message.isEmpty ? "diskutil exited \(process.terminationStatus)" : message)
        }
    }

    public struct EjectError: Error, CustomStringConvertible {
        public let message: String
        public var description: String { message }
    }

    /// Parse `mount` output. A line is
    /// `DEVICE on MOUNTPOINT (fstype, opts…)`; mount points may contain spaces, so the options are
    /// split off from the *last* ` (`, and the device from the first ` on `.
    public static func parse(
        text: String,
        statfs: StatFSEvaluator
    ) -> [VolumeRecord] {
        var out: [VolumeRecord] = []
        for line in text.split(separator: "\n", omittingEmptySubsequences: true) {
            guard let optionsStart = line.range(of: " (", options: .backwards),
                line.hasSuffix(")")
            else { continue }
            let head = line[..<optionsStart.lowerBound]
            let options = line[optionsStart.upperBound...].dropLast()
            let parts = options.split(separator: ",").map {
                $0.trimmingCharacters(in: .whitespaces)
            }
            // Two ways a Ferrite volume presents itself: the FSKit module (`ferrite`, dormant until a
            // signed build exists) and the loopback NFS export that replaced it (ADR-0005) — which
            // is `nfs` from 127.0.0.1 with `nobrowse`, our own signature, since the client is the
            // stock macOS NFS client and cannot invent an fstype.
            let fsType = parts.first ?? ""
            guard let onRange = head.range(of: " on ") else { continue }
            let device = String(head[..<onRange.lowerBound])
            let mountPoint = String(head[onRange.upperBound...])
            let isFerrite = fsType == "ferrite" && device.hasPrefix("/dev/")
            let isLoopback = fsType == "nfs"
                && device.hasPrefix("127.0.0.1:")
                && parts.contains("nobrowse")
            guard isFerrite || isLoopback else { continue }
            let readOnly = parts.contains("read-only")
            let sizes = statfs(mountPoint) ?? (0, 0)
            out.append(
                VolumeRecord(
                    device: device,
                    name: (mountPoint as NSString).lastPathComponent,
                    mountPoint: mountPoint,
                    readOnly: readOnly,
                    capacityBytes: sizes.capacity,
                    freeBytes: sizes.free,
                    // Not the badge again: the badge already says which mode this is. The line
                    // exists to explain a *decision*, so for a healthy read-write mount it says
                    // what is true rather than repeating the label on the right.
                    statusReason: readOnly
                        ? "Read-only (mounted read-only)"
                        : "Mounted read-write; changes go through the journal"
                )
            )
        }
        return out
    }

    public static func systemMounts() throws -> String {
        // Dev-only: `FERRITE_MOUNT_TABLE=/path/to/table` reads that file instead of running
        // `mount(8)`. It exists so the window can be looked at (screenshots, layout work) on a
        // machine where no Ferrite volume can be mounted yet — the signing wall, F-101. It cannot
        // fake anything in a test: `make appcheck` drives `VolumeModel` through `FakeSource`, and
        // nothing here is consulted unless the variable is set.
        if let path = ProcessInfo.processInfo.environment["FERRITE_MOUNT_TABLE"] {
            return try String(contentsOfFile: path, encoding: .utf8)
        }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/sbin/mount")
        let pipe = Pipe()
        process.standardOutput = pipe
        try process.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return String(decoding: data, as: UTF8.self)
    }

    public static func systemStatFS(_ path: String) -> (capacity: UInt64, free: UInt64)? {
        // `FileManager` rather than a raw `statfs(2)` call: the C symbol collides with the `statfs`
        // struct in Swift, and this API reports the same two numbers (total and available bytes).
        guard let attrs = try? FileManager.default.attributesOfFileSystem(forPath: path),
            let capacity = attrs[.systemSize] as? NSNumber,
            let free = attrs[.systemFreeSize] as? NSNumber
        else { return nil }
        return (capacity.uint64Value, free.uint64Value)
    }
}
