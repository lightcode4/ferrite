// UpdatePolicy — when an update may touch this machine, and how to survive being killed.
//
// Three promises, each of which is a decision here rather than a habit in the updater:
//
// 1. **A package is refused unless it was signed for us.** The signature covers the archive digest
//    and the version string, so neither can be swapped for another.
// 2. **Nothing installs while a volume is mounted.** A filesystem driver replaced under a copy in
//    flight is a corrupted file, so the updater waits for an idle machine instead of asking.
// 3. **Being killed mid-update loses nothing.** Work is a journal with ordered states; each state is
//    idempotent, so a relaunch resumes and finishes exactly once. Volume toggles live in the app's
//    own defaults and are never part of what an update replaces.
//
// No SwiftUI, no network, no `FileManager` writes: this file is the reasoning, and
// `make updatecheck` runs it.

import CryptoKit
import Foundation

/// A version as the updater understands it: numeric, comparable, and boring on purpose.
public struct UpdateVersion: Equatable, Comparable, CustomStringConvertible {
    public var major: Int
    public var minor: Int
    public var patch: Int

    public init(_ major: Int, _ minor: Int, _ patch: Int) {
        self.major = major
        self.minor = minor
        self.patch = patch
    }

    public init?(_ text: String) {
        let parts = text.split(separator: ".")
        guard parts.count == 3,
            let major = Int(parts[0]), let minor = Int(parts[1]), let patch = Int(parts[2])
        else { return nil }
        self.init(major, minor, patch)
    }

    public var description: String { "\(major).\(minor).\(patch)" }

    public static func < (lhs: UpdateVersion, rhs: UpdateVersion) -> Bool {
        (lhs.major, lhs.minor, lhs.patch) < (rhs.major, rhs.minor, rhs.patch)
    }
}

/// A downloaded update: what it claims to be, and the proof that we shipped it.
public struct UpdatePackage: Equatable {
    public var version: UpdateVersion
    /// Lowercase hex SHA-256 of the archive, as recorded on the download.
    public var archiveDigest: String
    /// Ed25519 over `ferrite-update|<version>|<archiveDigest>`.
    public var signature: Data
    /// The oldest macOS the archive supports, as a version.
    public var minimumOS: UpdateVersion

    public init(version: UpdateVersion, archiveDigest: String, signature: Data, minimumOS: UpdateVersion = UpdateVersion(15, 4, 0)) {
        self.version = version
        self.archiveDigest = archiveDigest
        self.signature = signature
        self.minimumOS = minimumOS
    }
}

public enum UpdateDecision: Equatable {
    case install
    case refuse(reason: String)
}

public enum UpdatePolicy {
    public static let product = "ferrite-update"

    public static func payload(for package: UpdatePackage) -> Data {
        Data("\(product)|\(package.version)|\(package.archiveDigest.lowercased())".utf8)
    }

    /// Verify against the compiled-in public key. A digest that is not 64 lowercase hex characters
    /// is refused before the signature is even checked: the digest is an input we quote back in the
    /// UI, so it has to have exactly one spelling.
    public static func verify(_ package: UpdatePackage, publicKey: Data) -> Bool {
        guard package.archiveDigest.count == 64,
            package.archiveDigest.allSatisfy({ $0.isHexDigit && !$0.isUppercase }),
            let pk = try? Curve25519.Signing.PublicKey(rawRepresentation: publicKey)
        else { return false }
        return pk.isValidSignature(package.signature, for: payload(for: package))
    }

    /// The whole decision, in the order a user would want to hear it.
    public static func decide(
        package: UpdatePackage,
        current: UpdateVersion,
        runningOS: UpdateVersion,
        mountedVolumes: Int,
        verified: Bool
    ) -> UpdateDecision {
        guard verified else {
            return .refuse(reason: "the package's signature does not verify — not installing it")
        }
        if mountedVolumes > 0 {
            return .refuse(reason: "\(mountedVolumes) volume(s) are mounted — mounting a driver update under a copy corrupts files, so this waits")
        }
        if package.minimumOS > runningOS {
            return .refuse(reason: "this build needs macOS \(package.minimumOS) or newer")
        }
        if package.version <= current {
            return .refuse(reason: "\(package.version) is not newer than the installed \(current)")
        }
        if package.version.major != current.major {
            return .refuse(reason: "a major upgrade (\(current) → \(package.version)) is a deliberate install, not an automatic update")
        }
        return .install
    }
}

/// Where a half-finished update stopped. Every state is safe to be killed in, and
/// `advance` is idempotent so resuming cannot do anything twice.
public enum UpdateJournal: String, Equatable {
    /// Archive downloaded and verified, nothing touched yet.
    case staged
    /// The old bundle is set aside and the new one moved into place.
    case replaced
    /// The new bundle is signed, launched once and reports its version.
    case verifiedRunning
    /// Update recorded; the old bundle can be deleted.
    case done

    public static let order: [UpdateJournal] = [.staged, .replaced, .verifiedRunning, .done]

    /// The next state after `self`, or `self` when there is nothing left. Passing `false` for a
    /// step means that step could not be confirmed, so we stay put rather than skip it.
    public func advance(stepSucceeded: Bool = true) -> UpdateJournal {
        guard stepSucceeded, let index = UpdateJournal.order.firstIndex(of: self),
            index + 1 < UpdateJournal.order.count
        else { return self }
        return UpdateJournal.order[index + 1]
    }

    /// Resuming from a journal is just advancing until nothing changes.
    public static func resume(from state: UpdateJournal, stepsSucceed: (UpdateJournal) -> Bool) -> UpdateJournal {
        var state = state
        while true {
            let next = state.advance(stepSucceeded: stepsSucceed(state))
            if next == state { return state }
            state = next
        }
    }

    public var isComplete: Bool { self == .done }
}
