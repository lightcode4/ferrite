// FerriteBridge — the Swift face of the C ABI (Part 2 of the plan).
//
// The FSKit extension never talks to Rust directly: it talks to this file, which owns the two
// things Swift callers get wrong — memory handed back by the library, and errno turned into a
// throw. Everything here is a straight translation; decisions stay in `ferrite-core`, so the
// extension and the CLI cannot disagree about what a volume means.

import Foundation

/// What the library can refuse with. The codes are the ones the header promises.
public struct FerriteError: Error, CustomStringConvertible, Equatable {
    public let code: Int32

    public init(code: Int32) {
        self.code = code
    }

    public var description: String {
        "\(name) (\(code))"
    }

    public var name: String {
        switch code {
        case 2: "ENOENT"
        case 5: "EIO"
        case 16: "EBUSY"
        case 20: "ENOTDIR"
        case 22: "EINVAL"
        case 28: "ENOSPC"
        case 30: "EROFS"
        case 66: "ENOTEMPTY"
        case 102: "EOPNOTSUPP"
        default: "errno"
        }
    }

    /// The code FSKit's POSIX-flavoured error paths expect.
    public var posix: POSIXErrorCode? {
        POSIXErrorCode(rawValue: code)
    }
}

/// One directory entry, as the library reports it.
public struct FerriteEntry: Hashable, Sendable {
    public let name: String
    public let isDirectory: Bool
    public let size: UInt64
    public let record: UInt64
}

/// Space and geometry, for `statfs`.
public struct FerriteStatFS: Hashable, Sendable {
    public let clusterSize: UInt32
    public let clusterCount: UInt64
    public let freeClusters: UInt64
    public let freeBytes: UInt64
    public let sizeBytes: UInt64
    public let readOnly: Bool
}

/// A mounted volume. One instance owns one `FrtVolume *`; `close()` is idempotent and `deinit`
/// closes a handle the caller forgot, because a leaked handle is a leaked journal.
public final class FerriteVolume {
    private var handle: OpaquePointer?

    public init(path: String, walDirectory: String? = nil, writable: Bool = false) throws {
        var out: OpaquePointer?
        let status = path.withCString { p in
            if let wal = walDirectory {
                return wal.withCString { w in
                    frt_open(p, writable ? 1 : 0, w, &out)
                }
            }
            return frt_open(p, writable ? 1 : 0, nil, &out)
        }
        guard status == 0, let opened = out else {
            throw FerriteError(code: status == 0 ? 22 : status)
        }
        handle = opened
    }

    deinit {
        if let h = handle {
            _ = frt_close(h)
        }
    }

    public var isOpen: Bool { handle != nil }

    /// Finish a clean unmount. Safe to call twice.
    public func close() throws {
        guard let h = handle else { return }
        handle = nil
        let status = frt_close(h)
        if status != 0 {
            throw FerriteError(code: status)
        }
    }

    private func live() throws -> OpaquePointer {
        guard let h = handle else { throw FerriteError(code: 22) }
        return h
    }

    public func list(_ path: String) throws -> [FerriteEntry] {
        let h = try live()
        var json: UnsafeMutablePointer<CChar>?
        let status = path.withCString { frt_list(h, $0, &json) }
        guard status == 0 else { throw FerriteError(code: status) }
        defer { frt_free_string(json) }
        return try Self.decodeEntries(json)
    }

    public func readdir(_ path: String, from cookie: UInt64, max: Int) throws -> (entries: [FerriteEntry], cookie: UInt64) {
        let h = try live()
        var json: UnsafeMutablePointer<CChar>?
        var next: UInt64 = 0
        let status = path.withCString { frt_readdir(h, $0, cookie, max, &json, &next) }
        guard status == 0 else { throw FerriteError(code: status) }
        defer { frt_free_string(json) }
        return (try Self.decodeEntries(json), next)
    }

    public func stat(_ path: String) throws -> FerriteEntry {
        let h = try live()
        var json: UnsafeMutablePointer<CChar>?
        let status = path.withCString { frt_stat(h, $0, &json) }
        guard status == 0 else { throw FerriteError(code: status) }
        defer { frt_free_string(json) }
        guard let object = try Self.decodeObject(json) as? [String: Any],
              let name = object["name"] as? String,
              let dir = object["dir"] as? Bool,
              let size = object["size"] as? NSNumber,
              let record = object["record"] as? NSNumber
        else { throw FerriteError(code: 5) }
        return FerriteEntry(name: name, isDirectory: dir, size: size.uint64Value, record: record.uint64Value)
    }

    public func statfs() throws -> FerriteStatFS {
        let h = try live()
        var json: UnsafeMutablePointer<CChar>?
        let status = frt_statfs(h, &json)
        guard status == 0 else { throw FerriteError(code: status) }
        defer { frt_free_string(json) }
        guard let o = try Self.decodeObject(json) as? [String: Any],
              let cs = o["cluster_size"] as? NSNumber,
              let cc = o["cluster_count"] as? NSNumber,
              let fc = o["free_clusters"] as? NSNumber,
              let fb = o["free_bytes"] as? NSNumber,
              let sb = o["size_bytes"] as? NSNumber,
              let ro = o["read_only"] as? Bool
        else { throw FerriteError(code: 5) }
        return FerriteStatFS(
            clusterSize: cs.uint32Value,
            clusterCount: cc.uint64Value,
            freeClusters: fc.uint64Value,
            freeBytes: fb.uint64Value,
            sizeBytes: sb.uint64Value,
            readOnly: ro
        )
    }

    public func read(_ path: String) throws -> Data {
        let h = try live()
        var bytes: UnsafeMutablePointer<UInt8>?
        var length: Int = 0
        let status = path.withCString { frt_read(h, $0, &bytes, &length) }
        guard status == 0 else { throw FerriteError(code: status) }
        guard let base = bytes else { return Data() }
        defer { frt_free_bytes(base, length) }
        return Data(bytes: base, count: length)
    }

    public func write(_ path: String, data: Data) throws {
        let h = try live()
        let status: Int32 = data.withUnsafeBytes { buffer in
            let base = buffer.bindMemory(to: UInt8.self).baseAddress
            return path.withCString { frt_write(h, $0, base, data.count) }
        }
        if status != 0 {
            throw FerriteError(code: status)
        }
    }

    public func mkdir(_ path: String) throws {
        let h = try live()
        let status = path.withCString { frt_mkdir(h, $0) }
        if status != 0 {
            throw FerriteError(code: status)
        }
    }

    public func remove(_ path: String, recursive: Bool = false) throws {
        let h = try live()
        let status = path.withCString { frt_unlink(h, $0, recursive ? 1 : 0) }
        if status != 0 {
            throw FerriteError(code: status)
        }
    }

    public func rename(_ from: String, to: String) throws {
        let h = try live()
        let status = from.withCString { f in to.withCString { t in frt_rename(h, f, t) } }
        if status != 0 {
            throw FerriteError(code: status)
        }
    }

    public func truncate(_ path: String, to size: UInt64) throws {
        let h = try live()
        let status = path.withCString { frt_truncate(h, $0, size) }
        if status != 0 {
            throw FerriteError(code: status)
        }
    }

    // MARK: - JSON

    private static func decodeEntries(_ json: UnsafeMutablePointer<CChar>?) throws -> [FerriteEntry] {
        let object = try decodeObject(json)
        guard let rows = object as? [[String: Any]] else { throw FerriteError(code: 5) }
        return try rows.map { row in
            guard let name = row["name"] as? String,
                  let dir = row["dir"] as? Bool,
                  let size = row["size"] as? NSNumber,
                  let record = row["record"] as? NSNumber
            else { throw FerriteError(code: 5) }
            return FerriteEntry(name: name, isDirectory: dir, size: size.uint64Value, record: record.uint64Value)
        }
    }

    private static func decodeObject(_ json: UnsafeMutablePointer<CChar>?) throws -> Any {
        guard let json else { throw FerriteError(code: 5) }
        let text = String(cString: json)
        guard let data = text.data(using: .utf8) else { throw FerriteError(code: 5) }
        return try JSONSerialization.jsonObject(with: data)
    }
}
