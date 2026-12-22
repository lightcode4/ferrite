// FerriteFileSystem — the FSUnaryFileSystem side of the module.
//
// Two questions, both answered from the resource itself: "is this NTFS?" (probe) and "give me a
// volume for it" (load). The NTFS answer comes from the boot sector's OEM field, read through
// FSBlockDeviceResource so nothing is guessed from a device name. Once a volume exists it is the
// bridge's job to be right about the format; this class never parses disk structures itself.

import FSKit
import Foundation

/// One `FrtVolume` per resource, opened through the Swift bridge.
final class FerriteFileSystem: FSUnaryFileSystem, FSUnaryFileSystemOperations {
    /// Probe: read the first sector and accept only a real NTFS boot sector.
    func probeResource(resource: FSResource, replyHandler: @escaping (FSProbeResult?, (any Error)?) -> Void) {
        guard let block = resource as? FSBlockDeviceResource else {
            replyHandler(FSProbeResult.notRecognized, nil)
            return
        }
        var sector = [UInt8](repeating: 0, count: 512)
        do {
            let read = try sector.withUnsafeMutableBytes { raw -> Int in
                try block.read(into: raw, startingAt: 0, length: 512)
            }
            guard read == 512 else {
                replyHandler(FSProbeResult.notRecognized, nil)
                return
            }
        } catch {
            replyHandler(nil, error)
            return
        }

        // OEM ID at offset 3, eight bytes, "NTFS    ". The jump instruction and 0x55AA signature
        // are checked too: a file that merely contains the word is not a volume.
        let oem = String(decoding: sector[3..<11], as: UTF8.self)
        let bootable = sector[0] == 0xEB && sector[510] == 0x55 && sector[511] == 0xAA
        if oem == "NTFS    " && bootable {
            replyHandler(FSProbeResult.usable(name: "Ferrite", containerID: FSContainerIdentifier()), nil)
        } else {
            replyHandler(FSProbeResult.notRecognized, nil)
        }
    }

    /// Load: hand back a volume over the same resource, read-write unless `--rdonly` was given.
    func loadResource(
        resource: FSResource,
        options: FSTaskOptions,
        replyHandler: @escaping (FSVolume?, (any Error)?) -> Void
    ) {
        guard let block = resource as? FSBlockDeviceResource else {
            replyHandler(nil, POSIXError(.EINVAL))
            return
        }
        let readOnly = options.taskOptions.contains("--rdonly")
        do {
            let volume = try FerriteFSVolume(
                resource: block,
                readOnly: readOnly,
                volumeName: "Ferrite"
            )
            replyHandler(volume, nil)
        } catch let error as FerriteError {
            replyHandler(nil, error.nsError)
        } catch {
            replyHandler(nil, error)
        }
    }

    /// Unload: nothing outlives the volume, so this only has to succeed.
    func unloadResource(
        resource: FSResource,
        options: FSTaskOptions,
        replyHandler: @escaping ((any Error)?) -> Void
    ) {
        replyHandler(nil)
    }
}

extension FerriteError {
    /// The same code FSKit hands to the kernel, so a refused mount shows up as EBUSY there too.
    var nsError: NSError {
        NSError(domain: NSPOSIXErrorDomain, code: Int(code))
    }
}
