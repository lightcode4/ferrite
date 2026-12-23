// FerriteFSVolume — one NTFS volume, as FSKit sees it.
//
// This stage is deliberately read-only: mount, list, look up, stat and read all come from the
// engine through the bridge, and every mutation answers EOPNOTSUPP with a reason instead of
// pretending. Reads never write, which is what makes it safe to mount a stranger's disk.

import FSKit
import Foundation

/// One item in the tree. FSKit keeps these alive between calls, so the identity it carries is the
/// path the engine resolves — not a cached copy of the record's bytes.
final class FerriteFSItem: FSItem {
    let path: String
    let name: String
    let isDirectory: Bool
    let size: UInt64
    let record: UInt64

    init(path: String, name: String, isDirectory: Bool, size: UInt64, record: UInt64) {
        self.path = path
        self.name = name
        self.isDirectory = isDirectory
        self.size = size
        self.record = record
        super.init()
    }
}

/// An `FSItem.Identifier` for an MFT record number, on either SDK.
///
/// `FSItem.Identifier.init(rawValue:)` is failable in one macOS SDK and non-failable in another, so
/// neither `Identifier(n)` nor a bare `Identifier(rawValue: n)` compiles on both. Assigning to an
/// explicit `Optional` makes the call legal either way, and the guard says what an impossible record
/// number means: we built it from a record we read, so nil is a bug, not input.
func ferriteItemIdentifier(_ record: UInt64) -> FSItem.Identifier {
    let built: FSItem.Identifier? = FSItem.Identifier(rawValue: record)
    guard let built else {
        fatalError("MFT record \(record) is not a valid FSItem identifier")
    }
    return built
}

final class FerriteFSVolume: FSVolume, FSVolume.Operations {
    private let volume: FerriteVolume
    private let readOnly: Bool

    init(resource: FSBlockDeviceResource, readOnly: Bool, volumeName: String) throws {
        let devicePath = "/dev/" + resource.bsdName
        let logDirectory = try Self.logDirectory(for: resource.bsdName)
        self.volume = try FerriteVolume(
            path: devicePath,
            walDirectory: readOnly ? nil : logDirectory,
            writable: !readOnly
        )
        self.readOnly = readOnly
        super.init(
            volumeID: FSVolume.Identifier(),
            volumeName: FSFileName(string: volumeName)
        )
    }

    /// Where this volume's sidecar journal lives: per-device, under Application Support, so two
    /// disks never share a log.
    private static func logDirectory(for bsdName: String) throws -> String {
        let base = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Ferrite", isDirectory: true)
            .appendingPathComponent("wal", isDirectory: true)
            .appendingPathComponent(bsdName.replacingOccurrences(of: "/", with: "_"), isDirectory: true)
        try FileManager.default.createDirectory(at: base, withIntermediateDirectories: true)
        return base.path
    }

    /// Turn a bridge error into the NSError FSKit expects.
    private func fail(_ error: Error, _ reply: (NSError?) -> Void) {
        if let e = error as? FerriteError {
            reply(e.nsError)
        } else {
            reply(error as NSError)
        }
    }

    private func refuse(_ what: String, _ reply: (NSError?) -> Void) {
        // 102 EOPNOTSUPP with a sentence, so the kernel's error is the same one the CLI prints.
        reply(NSError(
            domain: NSPOSIXErrorDomain,
            code: 102,
            userInfo: [NSLocalizedDescriptionKey: "read-only mount: \(what) is not supported yet"]
        ))
    }

    private func join(_ directory: FerriteFSItem, _ name: String) -> String {
        directory.path == "/" ? "/" + name : directory.path + "/" + name
    }

    private func item(_ path: String, name: String? = nil) throws -> FerriteFSItem {
        let entry = try volume.stat(path)
        return FerriteFSItem(
            path: path,
            name: name ?? entry.name,
            isDirectory: entry.isDirectory,
            size: entry.size,
            record: entry.record
        )
    }

    // MARK: - Mount lifecycle

    func activate(options: FSTaskOptions, replyHandler: @escaping (FSItem?, (any Error)?) -> Void) {
        do {
            let root = try item("/", name: "")
            replyHandler(root, nil)
        } catch {
            replyHandler(nil, (error as? FerriteError)?.nsError ?? error)
        }
    }

    func deactivate(options: FSDeactivateOptions, replyHandler: @escaping ((any Error)?) -> Void) {
        try? volume.close()
        replyHandler(nil)
    }

    func mount(options: FSTaskOptions, replyHandler: @escaping ((any Error)?) -> Void) {
        replyHandler(nil)
    }

    func unmount(replyHandler: @escaping () -> Void) {
        try? volume.close()
        replyHandler()
    }

    func synchronize(flags: FSSyncFlags, replyHandler: @escaping ((any Error)?) -> Void) {
        replyHandler(nil)
    }

    func reclaimItem(_ item: FSItem, replyHandler: @escaping ((any Error)?) -> Void) {
        replyHandler(nil)
    }

    // MARK: - Namespace

    func lookupItem(
        named name: FSFileName,
        inDirectory directory: FSItem,
        replyHandler: @escaping (FSItem?, FSFileName?, (any Error)?) -> Void
    ) {
        guard let dir = directory as? FerriteFSItem, let leaf = name.string else {
            replyHandler(nil, nil, POSIXError(.EINVAL))
            return
        }
        do {
            let found = try item(join(dir, leaf), name: leaf)
            replyHandler(found, name, nil)
        } catch {
            fail(error) { replyHandler(nil, nil, $0) }
        }
    }

    func getAttributes(
        _ desiredAttributes: FSItem.GetAttributesRequest,
        of item: FSItem,
        replyHandler: @escaping (FSItem.Attributes?, (any Error)?) -> Void
    ) {
        guard let target = item as? FerriteFSItem else {
            replyHandler(nil, POSIXError(.EINVAL))
            return
        }
        let attributes = FSItem.Attributes()
        attributes.fileID = ferriteItemIdentifier(target.record)
        attributes.type = target.isDirectory ? .directory : .file
        attributes.size = target.size
        attributes.allocSize = target.size
        attributes.linkCount = 1
        attributes.mode = target.isDirectory ? 0o040755 : 0o100644
        attributes.uid = getuid()
        attributes.gid = getgid()
        replyHandler(attributes, nil)
    }

    func enumerateDirectory(
        _ directory: FSItem,
        startingAt cookie: FSDirectoryCookie,
        verifier: FSDirectoryVerifier,
        attributes: FSItem.GetAttributesRequest?,
        packer: FSDirectoryEntryPacker,
        replyHandler: @escaping (FSDirectoryVerifier, (any Error)?) -> Void
    ) {
        guard let dir = directory as? FerriteFSItem else {
            replyHandler(verifier, POSIXError(.EINVAL))
            return
        }
        do {
            let batch = try volume.readdir(dir.path, from: cookie.rawValue, max: 128)
            var next = cookie.rawValue
            for entry in batch.entries {
                let child = FSItem.Attributes()
                child.fileID = ferriteItemIdentifier(entry.record)
                child.type = entry.isDirectory ? .directory : .file
                child.size = entry.size
                child.allocSize = entry.size
                child.linkCount = 1
                child.mode = entry.isDirectory ? 0o040755 : 0o100644
                // The packer stops accepting entries when the kernel's buffer is full; the cookie
                // it was given for the last accepted entry is where the next call resumes.
                let accepted = packer.packEntry(
                    name: FSFileName(string: entry.name),
                    itemType: entry.isDirectory ? .directory : .file,
                    itemID: ferriteItemIdentifier(entry.record),
                    nextCookie: FSDirectoryCookie(rawValue: batch.cookie),
                    attributes: child
                )
                if !accepted {
                    replyHandler(verifier, nil)
                    return
                }
                next = batch.cookie
            }
            replyHandler(FSDirectoryVerifier(rawValue: next), nil)
        } catch {
            fail(error) { replyHandler(verifier, $0) }
        }
    }

    // MARK: - Data

    func read(
        from item: FSItem,
        at offset: off_t,
        length: Int,
        into buffer: FSMutableFileDataBuffer,
        replyHandler: @escaping (Int, (any Error)?) -> Void
    ) {
        guard let target = item as? FerriteFSItem else {
            replyHandler(0, POSIXError(.EINVAL))
            return
        }
        do {
            let data = try volume.read(target.path)
            let start = min(Int(offset), data.count)
            let end = min(start + length, data.count)
            let slice = data.subdata(in: start..<end)
            buffer.withUnsafeMutableBytes { raw in
                guard let base = raw.baseAddress else { return }
                slice.copyBytes(to: base.assumingMemoryBound(to: UInt8.self), count: slice.count)
            }
            replyHandler(slice.count, nil)
        } catch {
            fail(error) { replyHandler(0, $0) }
        }
    }

    // MARK: - Mutations that this stage refuses, by name

    func createItem(
        named name: FSFileName,
        type: FSItem.ItemType,
        inDirectory directory: FSItem,
        attributes: FSItem.SetAttributesRequest,
        replyHandler: @escaping (FSItem?, FSFileName?, (any Error)?) -> Void
    ) {
        refuse("creating items") { replyHandler(nil, nil, $0) }
    }

    func createSymbolicLink(
        named name: FSFileName,
        inDirectory directory: FSItem,
        attributes: FSItem.SetAttributesRequest,
        linkContents contents: FSFileName,
        replyHandler: @escaping (FSItem?, FSFileName?, (any Error)?) -> Void
    ) {
        refuse("creating symbolic links") { replyHandler(nil, nil, $0) }
    }

    func createLink(to item: FSItem, named name: FSFileName, inDirectory directory: FSItem,
                    replyHandler: @escaping (FSFileName?, (any Error)?) -> Void) {
        refuse("hard links") { replyHandler(nil, $0) }
    }

    func renameItem(
        _ item: FSItem,
        inDirectory sourceDirectory: FSItem,
        named sourceName: FSFileName,
        to destinationName: FSFileName,
        inDirectory destinationDirectory: FSItem,
        overItem: FSItem?,
        replyHandler: @escaping (FSFileName?, (any Error)?) -> Void
    ) {
        refuse("renaming") { replyHandler(nil, $0) }
    }

    func removeItem(
        _ item: FSItem,
        named name: FSFileName,
        fromDirectory directory: FSItem,
        replyHandler: @escaping ((any Error)?) -> Void
    ) {
        refuse("removing items") { replyHandler($0) }
    }

    func setAttributes(
        _ newAttributes: FSItem.SetAttributesRequest,
        on item: FSItem,
        replyHandler: @escaping (FSItem.Attributes?, (any Error)?) -> Void
    ) {
        refuse("setting attributes") { replyHandler(nil, $0) }
    }

    func readSymbolicLink(
        _ item: FSItem,
        replyHandler: @escaping (FSFileName?, (any Error)?) -> Void
    ) {
        replyHandler(nil, POSIXError(.EOPNOTSUPP))
    }

    // MARK: - Path configuration and statistics

    var maximumLinkCount: Int { 1024 }
    var maximumNameLength: Int { 255 }
    var restrictsOwnershipChanges: Bool { false }
    var truncatesLongNames: Bool { false }
    var maximumFileSize: UInt64 { 16 * 1024 * 1024 * 1024 * 1024 }

    var supportedVolumeCapabilities: FSVolume.SupportedCapabilities {
        let caps = FSVolume.SupportedCapabilities()
        caps.supportsSymbolicLinks = false
        caps.supportsHardLinks = true
        caps.supportsPersistentObjectIDs = true
        caps.supportsSparseFiles = true
        caps.supportsZeroRuns = true
        caps.supportsFastStatFS = true
        caps.doesNotSupportVolumeSizes = false
        caps.caseFormat = .sensitive
        return caps
    }

    var volumeStatistics: FSStatFSResult {
        let result = FSStatFSResult(fileSystemTypeName: "ntfs")
        guard let fs = try? volume.statfs() else { return result }
        result.blockSize = Int(fs.clusterSize)
        result.ioSize = Int(fs.clusterSize)
        result.totalBlocks = fs.clusterCount
        result.availableBlocks = fs.freeClusters
        result.freeBlocks = fs.freeClusters
        result.usedBlocks = fs.clusterCount - fs.freeClusters
        result.totalBytes = fs.sizeBytes
        result.availableBytes = fs.freeBytes
        result.freeBytes = fs.freeBytes
        result.usedBytes = fs.sizeBytes - fs.freeBytes
        return result
    }
}
