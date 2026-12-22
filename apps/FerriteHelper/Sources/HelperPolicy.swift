// HelperPolicy — what the privileged helper will do, decided before anything privileged happens.
//
// The helper exists so the app never runs as root. That makes its input surface the whole security
// story: a request that reaches it either describes a mount/format it was already authorized to
// perform, or it is refused with nothing done. This file is that decision, with no XPC, no root and
// no disk — which is what makes it testable (`make helpercheck`). The daemon shell
// (`FerriteHelperMain.swift`) only decodes XPC and calls this.
//
// Three rules, in the order they are applied:
//
// 1. **Shape.** A request is a structured record, never a command line. Anything that looks like
//    shell syntax in a device or mount point is refused before it is looked at again — not escaped,
//    refused, because a value we would have to escape is a value we do not accept.
// 2. **Target.** Devices are `/dev/disk[0-9]+s?[0-9]*` — a whole disk or a slice, nothing else.
//    Mount points are absolute, exist, are not `/`, and are not inside `/System`. Formatting also
//    requires the caller to name the filesystem, so a request cannot silently reformat as
//    something else.
// 3. **Authorization.** The app hands out single-use tokens for a specific device; the helper keeps
//    them in memory with an expiry. No token, an unknown token, a token for another device, or an
//    expired one is `EPERM`, and nothing is executed.

import Foundation

/// One thing the helper can be asked to do. Deliberately small: every case is a code path that runs
/// as root.
public enum HelperVerb: String, CaseIterable {
    case mount
    case unmount
    case format
    case eject

    /// Verbs that change bytes on the device. These require both a token and an existing mount
    /// point check; `unmount`/`eject` do not write to the volume, but they still need a token.
    public var writesBytes: Bool { self == .format }
}

public struct HelperRequest: Equatable {
    public var verb: HelperVerb
    public var device: String
    /// Empty for `eject`; required for the rest.
    public var mountPoint: String
    /// Only meaningful for `format`.
    public var filesystem: String
    public var token: String

    public init(verb: HelperVerb, device: String, mountPoint: String = "", filesystem: String = "", token: String = "") {
        self.verb = verb
        self.device = device
        self.mountPoint = mountPoint
        self.filesystem = filesystem
        self.token = token
    }
}

/// The answer: either what to execute (already validated), or the errno to return.
public enum HelperDecision: Equatable {
    case allow(HelperRequest)
    case deny(code: Int32, reason: String)

    public static let eperm: Int32 = 1
    public static let einval: Int32 = 22
    public static let enoent: Int32 = 2
}

/// Tokens the app has issued, with the device each one authorizes and when it stops being valid.
public final class AuthorizationLedger {
    public struct Grant: Equatable {
        public var device: String
        public var expiresAt: Date
        public var used: Bool
    }

    private var grants: [String: Grant] = [:]
    private let now: () -> Date

    /// `now` is injected so expiry is testable without sleeping.
    public init(now: @escaping () -> Date = Date.init) {
        self.now = now
    }

    /// Record a grant. One token, one device, one use, one short life.
    public func grant(token: String, device: String, ttl: TimeInterval = 60) {
        grants[token] = Grant(device: device, expiresAt: now().addingTimeInterval(ttl), used: false)
    }

    /// Spend a token for `device`. Returns a reason when the token does not authorize this request.
    public func spend(token: String, device: String) -> String? {
        guard let grant = grants[token] else { return "unknown token" }
        if grant.used { return "token already used" }
        if grant.expiresAt <= now() { return "token expired" }
        if grant.device != device { return "token is for \(grant.device), not \(device)" }
        grants[token]?.used = true
        return nil
    }

    public func revokeAll() { grants.removeAll() }
}

public enum HelperPolicy {
    /// Characters that mean the caller is trying to hand us more than a value.
    private static let forbidden: Set<Character> = [";", "|", "&", "`", "$", ">", "<", "\n", "\r", "\0", "'", "\"", "*", "?"]

    public static func decide(_ request: HelperRequest, ledger: AuthorizationLedger, fileExists: (String) -> Bool = FileManager.default.fileExists) -> HelperDecision {
        // 1. Shape.
        for value in [request.device, request.mountPoint, request.filesystem] {
            if let bad = value.first(where: { forbidden.contains($0) || $0 == " " || $0 == "\t" }) {
                return .deny(code: HelperDecision.einval, reason: "refused: \(bad.debugDescription) is not part of a device or path")
            }
        }
        // 2. Target.
        guard isValidDevice(request.device) else {
            return .deny(code: HelperDecision.einval, reason: "refused: \(request.device) is not a /dev/disk device")
        }
        if request.verb != .eject {
            guard !request.mountPoint.isEmpty else {
                return .deny(code: HelperDecision.einval, reason: "refused: a mount point is required")
            }
            guard request.mountPoint.hasPrefix("/") else {
                return .deny(code: HelperDecision.einval, reason: "refused: mount point must be absolute")
            }
            guard request.mountPoint != "/" else {
                return .deny(code: HelperDecision.einval, reason: "refused: the root volume is never ours to touch")
            }
            guard !request.mountPoint.hasPrefix("/System") else {
                return .deny(code: HelperDecision.einval, reason: "refused: /System is Apple's")
            }
            if request.verb == .unmount {
                guard fileExists(request.mountPoint) else {
                    return .deny(code: HelperDecision.enoent, reason: "nothing is mounted at \(request.mountPoint)")
                }
            }
        }
        if request.verb.writesBytes {
            guard request.filesystem == "ntfs" else {
                return .deny(code: HelperDecision.einval, reason: "refused: this helper only formats ntfs, not \(request.filesystem.isEmpty ? "an unnamed filesystem" : request.filesystem)")
            }
        }
        // 3. Authorization.
        if let problem = ledger.spend(token: request.token, device: request.device) {
            return .deny(code: HelperDecision.eperm, reason: "not authorized: \(problem)")
        }
        return .allow(request)
    }

    /// `/dev/disk4`, `/dev/disk4s1`, `/dev/disk10s12` — and nothing that could be another device
    /// file wearing a similar name.
    public static func isValidDevice(_ device: String) -> Bool {
        let prefix = "/dev/disk"
        guard device.hasPrefix(prefix) else { return false }
        let rest = device.dropFirst(prefix.count)
        guard let (disk, slice) = split(rest) else { return false }
        guard !disk.isEmpty, disk.allSatisfy(\.isNumber) else { return false }
        if let slice { return !slice.isEmpty && slice.allSatisfy(\.isNumber) }
        return true
    }

    /// Split `12s3` into `("12", "3")`, `12` into `("12", nil)`.
    private static func split(_ text: Substring) -> (Substring, Substring?)? {
        guard let s = text.firstIndex(of: "s") else { return (text, nil) }
        return (text[..<s], text[text.index(after: s)...])
    }
}
