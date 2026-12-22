// Which disks are attached, and how to mount one — the half of the app that was missing.
//
// Until now the menu bar could only look: it read `mount(8)` and offered eject. A person who plugs in
// a Windows disk had to leave the app and type a command, which is exactly the step NTFS for Mac
// exists to remove. This file is that step: the NTFS partitions `diskutil` knows about, which of them
// Ferrite already has mounted (asked of our own CLI, which is the only thing that knows an NFS mount
// came from `/dev/disk4s1`), and the one shell-out that mounts one.
//
// Everything here is Foundation, so `make appcheck` drives it with no disk attached and no window
// server. The dev override `FERRITE_DISK_LIST=<plist>` reads a captured `diskutil list -plist`
// instead of asking the machine, for the same reason `FERRITE_MOUNT_TABLE` exists.

import Foundation

/// One NTFS partition, as the app offers it.
public struct AttachedDisk: Equatable {
    /// `/dev/disk4s1` — what `ferrite mount` takes.
    public var device: String
    /// The volume label, or the device name when the label is empty.
    public var name: String
    public var sizeBytes: UInt64

    public init(device: String, name: String, sizeBytes: UInt64) {
        self.device = device
        self.name = name
        self.sizeBytes = sizeBytes
    }
}

/// What the app needs from the machine to offer a mount. A protocol so the tests need no disk.
public protocol DiskCatalog {
    /// NTFS partitions that are attached right now, in the order `diskutil` reports them.
    func attachedNTFSDisks() throws -> [AttachedDisk]
    /// Image or device paths Ferrite currently has mounted (from `ferrite volume list --json`).
    func mountedPaths() throws -> Set<String>
    /// Mount one device at one path. Throws with the reason the CLI gave.
    func mount(device: String, at mountPoint: String, readOnly: Bool) throws
}

/// The real catalog: `diskutil` for the disks, our own CLI for the mounts.
public final class DiskutilCatalog: DiskCatalog {
    public typealias Runner = ([String]) throws -> (status: Int32, out: String, err: String)

    private let run: Runner
    private let cliPath: String?

    public init(
        cliPath: String? = DiskutilCatalog.findCLI(),
        run: @escaping Runner = DiskutilCatalog.runProcess
    ) {
        self.cliPath = cliPath
        self.run = run
    }

    // MARK: - Disks

    public func attachedNTFSDisks() throws -> [AttachedDisk] {
        let listing: String
        // Dev-only, like `FERRITE_MOUNT_TABLE`: look at the window on a machine with no NTFS disk.
        if let path = ProcessInfo.processInfo.environment["FERRITE_DISK_LIST"] {
            listing = try String(contentsOfFile: path, encoding: .utf8)
        } else {
            let result = try run(["/usr/sbin/diskutil", "list", "-plist"])
            guard result.status == 0 else {
                throw CatalogError(message: result.err.isEmpty ? "diskutil exited \(result.status)" : result.err)
            }
            listing = result.out
        }
        return try DiskutilCatalog.parseDisks(plist: listing)
    }

    /// Read `diskutil list -plist` into the NTFS partitions it names.
    ///
    /// `diskutil` describes a disk as `{ Content, DeviceIdentifier, Partitions: [...] }`; a partition
    /// carries its own `Content`, `VolumeName` and `Size`. Only `Windows_NTFS` is offered — an APFS or
    /// FAT volume that happened to be here is not ours to mount, and offering it would be a promise
    /// the engine cannot keep.
    public static func parseDisks(plist: String) throws -> [AttachedDisk] {
        guard let data = plist.data(using: .utf8) else {
            throw CatalogError(message: "diskutil output is not UTF-8")
        }
        let any: Any
        do {
            any = try PropertyListSerialization.propertyList(from: data, format: nil)
        } catch {
            throw CatalogError(message: "diskutil output is not a plist: \(error)")
        }
        guard let root = any as? [String: Any],
            let disks = root["AllDisksAndPartitions"] as? [[String: Any]]
        else {
            throw CatalogError(message: "diskutil output has no AllDisksAndPartitions")
        }

        var out: [AttachedDisk] = []
        for disk in disks {
            // A whole disk can be the NTFS volume (no partition table), which is what a small USB
            // stick looks like after it was written by Windows.
            if (disk["Content"] as? String) == "Windows_NTFS",
                let id = disk["DeviceIdentifier"] as? String
            {
                out.append(
                    AttachedDisk(
                        device: "/dev/" + id,
                        name: label(disk["VolumeName"], fallback: id),
                        sizeBytes: size(disk["Size"])
                    )
                )
            }
            for partition in disk["Partitions"] as? [[String: Any]] ?? [] {
                guard (partition["Content"] as? String) == "Windows_NTFS",
                    let id = partition["DeviceIdentifier"] as? String
                else { continue }
                out.append(
                    AttachedDisk(
                        device: "/dev/" + id,
                        name: label(partition["VolumeName"], fallback: id),
                        sizeBytes: size(partition["Size"])
                    )
                )
            }
        }
        return out
    }

    private static func label(_ any: Any?, fallback: String) -> String {
        let text = (any as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return text.isEmpty ? fallback : text
    }

    private static func size(_ any: Any?) -> UInt64 {
        if let number = any as? NSNumber { return number.uint64Value }
        if let text = any as? String { return UInt64(text) ?? 0 }
        return 0
    }

    // MARK: - Mounts

    public func mountedPaths() throws -> Set<String> {
        let result = try runCLI(["volume", "list", "--json"])
        guard result.status == 0 else {
            throw CatalogError(message: result.err.isEmpty ? "ferrite volume list exited \(result.status)" : result.err)
        }
        guard let data = result.out.data(using: .utf8),
            let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            let volumes = root["volumes"] as? [[String: Any]]
        else {
            throw CatalogError(message: "ferrite volume list did not answer with JSON")
        }
        var out = Set<String>()
        for volume in volumes {
            // `mount_point` is null for a volume Ferrite knows about but has not mounted.
            guard volume["mount_point"] is String, let image = volume["image"] as? String else { continue }
            out.insert(image)
        }
        return out
    }

    public func mount(device: String, at mountPoint: String, readOnly: Bool) throws {
        var arguments = ["mount", device, "--at", mountPoint]
        if readOnly { arguments += ["--mode", "ro"] }
        let result = try runCLI(arguments)
        guard result.status == 0 else {
            let said = result.err.trimmingCharacters(in: .whitespacesAndNewlines)
            throw CatalogError(message: said.isEmpty ? "ferrite mount exited \(result.status)" : said)
        }
    }

    private func runCLI(_ arguments: [String]) throws -> (status: Int32, out: String, err: String) {
        guard let cliPath else {
            throw CatalogError(
                message: "ferrite CLI not found — install it with `brew install lightcode4/tap/ferrite`, "
                    + "or point FERRITE_CLI at it"
            )
        }
        return try run([cliPath] + arguments)
    }

    /// Where the CLI is. `FERRITE_CLI` first (so a checkout can drive the app), then the two prefixes
    /// Homebrew uses on Apple silicon and Intel, then the per-user install `install.sh` writes.
    public static func findCLI() -> String? {
        if let explicit = ProcessInfo.processInfo.environment["FERRITE_CLI"],
            FileManager.default.isExecutableFile(atPath: explicit)
        {
            return explicit
        }
        let home = NSHomeDirectory()
        for candidate in [
            "/opt/homebrew/bin/ferrite",
            "/usr/local/bin/ferrite",
            home + "/.local/bin/ferrite",
        ] where FileManager.default.isExecutableFile(atPath: candidate) {
            return candidate
        }
        return nil
    }

    public static func runProcess(_ argv: [String]) throws -> (status: Int32, out: String, err: String) {
        guard let executable = argv.first else {
            throw CatalogError(message: "no executable given")
        }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: executable)
        process.arguments = Array(argv.dropFirst())
        let out = Pipe()
        let err = Pipe()
        process.standardOutput = out
        process.standardError = err
        try process.run()
        let outData = out.fileHandleForReading.readDataToEndOfFile()
        let errData = err.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return (
            process.terminationStatus,
            String(decoding: outData, as: UTF8.self),
            String(decoding: errData, as: UTF8.self)
        )
    }

    public struct CatalogError: Error, CustomStringConvertible {
        public let message: String
        public var description: String { message }
    }
}
