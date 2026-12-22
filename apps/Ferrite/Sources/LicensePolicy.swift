// LicensePolicy — what a licence may and may not do to a filesystem.
//
// The rule that shapes everything here: **a licence never blocks I/O**. Reads, writes that were
// already in flight, and unmounting must keep working when a trial ends, a key is missing, or the
// machine has been offline for a year. The only thing expiry changes is whether a *new* write may
// start, and even then the answer is "explain", never "vanish a file".
//
// Verification is Ed25519 over a small, boring payload. The public key is compiled in; the private
// key exists only on the sales side. Offline: a signed licence carries its own expiry, so no network
// call is needed to honour it — and a machine that never goes online still expires on time because
// the trial clock is compared against the latest of (first run, last seen wall clock).
//
// Nothing here imports SwiftUI, so `make licensecheck` can run it with no window server.

import CryptoKit
import Foundation

/// A licence as it arrives: a product id, an expiry and a signature over both.
public struct LicenseKey: Equatable {
    public var product: String
    /// Days since the Unix epoch — an integer, because a licence that expires at 23:59:59 invites
    /// arguments about time zones.
    public var expiryDay: Int
    public var signature: Data

    public init(product: String, expiryDay: Int, signature: Data) {
        self.product = product
        self.expiryDay = expiryDay
        self.signature = signature
    }

    /// `FERRITE-<expiryDay>-<base64 signature>`: one line a person can paste.
    public var text: String {
        "FERRITE-\(expiryDay)-\(signature.base64EncodedString())"
    }

    public static func parse(_ text: String) -> LicenseKey? {
        let parts = text.trimmingCharacters(in: .whitespacesAndNewlines).split(separator: "-", maxSplits: 2)
        guard parts.count == 3, parts[0] == "FERRITE", let day = Int(parts[1]),
            let signature = Data(base64Encoded: String(parts[2]))
        else { return nil }
        return LicenseKey(product: "ferrite", expiryDay: day, signature: signature)
    }
}

public enum Entitlement: Equatable {
    /// Days left in the trial (0 means today is the last day).
    case trial(daysLeft: Int)
    case licensed(untilDay: Int)
    case expired

    public var allowsNewWrites: Bool {
        switch self {
        case .trial, .licensed: true
        case .expired: false
        }
    }
}

/// Everything the policy needs to know about this machine, injected so it can be tested.
public struct LicenseState: Equatable {
    /// The day the trial started (days since the Unix epoch).
    public var trialStartDay: Int
    /// The latest wall-clock day this machine has ever seen. Guards against setting the clock back.
    public var lastSeenDay: Int
    /// A licence the user has installed, if any.
    public var key: LicenseKey?

    public init(trialStartDay: Int, lastSeenDay: Int, key: LicenseKey? = nil) {
        self.trialStartDay = trialStartDay
        self.lastSeenDay = lastSeenDay
        self.key = key
    }
}

public enum LicensePolicy {
    public static let trialDays = 14
    public static let product = "ferrite"

    /// Verify a key against the compiled-in public key. Raw Ed25519 over `product|expiryDay`.
    public static func verify(_ key: LicenseKey, publicKey: Data) -> Bool {
        guard key.product == product,
            let pk = try? Curve25519.Signing.PublicKey(rawRepresentation: publicKey)
        else { return false }
        return pk.isValidSignature(key.signature, for: Data("\(key.product)|\(key.expiryDay)".utf8))
    }

    /// The signature payload, exported so the sales side signs exactly what we verify.
    public static func payload(for key: LicenseKey) -> Data {
        Data("\(key.product)|\(key.expiryDay)".utf8)
    }

    /// Today's entitlement. `now` is days since the Unix epoch.
    public static func entitlement(state: LicenseState, today: Int, verified: Bool) -> Entitlement {
        // A clock wound back cannot buy time: the effective day is the latest one we have seen.
        let day = max(today, state.lastSeenDay)
        if let key = state.key, verified {
            return day <= key.expiryDay ? .licensed(untilDay: key.expiryDay) : .expired
        }
        let used = day - state.trialStartDay
        if used < 0 { return .trial(daysLeft: trialDays) }  // first run: clock is behind the start
        if used >= trialDays { return .expired }
        return .trial(daysLeft: trialDays - used)
    }

    /// May a *new* write start? Reads never consult this, and neither does unmounting.
    public static func mayStartWrite(_ entitlement: Entitlement) -> Bool {
        entitlement.allowsNewWrites
    }

    /// Whether to show the licence notice. Never while a copy is in flight: a dialog on top of a
    /// Finder copy is how people lose work.
    public static func shouldPrompt(_ entitlement: Entitlement, copiesInFlight: Int, alreadyShownToday: Bool) -> Bool {
        if copiesInFlight > 0 || alreadyShownToday { return false }
        switch entitlement {
        case .trial(let daysLeft): return daysLeft <= 3
        case .expired: return true
        case .licensed: return false
        }
    }

    /// One sentence for the menu bar. Empty when there is nothing to say.
    public static func statusLine(_ entitlement: Entitlement) -> String {
        switch entitlement {
        case .licensed(let day): return "Licensed until day \(day)"
        case .trial(let daysLeft): return daysLeft == 0 ? "Trial ends today" : "Trial: \(daysLeft) day(s) left"
        case .expired: return "Trial ended — new writes are blocked, reading and ejecting still work"
        }
    }

    /// Days since the Unix epoch, from a date. One conversion, used everywhere.
    public static func day(of date: Date) -> Int {
        Int(floor(date.timeIntervalSince1970 / 86_400))
    }
}
