#!/usr/bin/env swift

// The privileged helper's policy, checked headlessly.
//
// This is F-111 (the helper's request policy), the half of F-604 that is provable without root,
// XPC or a signed bundle: the decision function is pure, so the only thing it needs is inputs.
// F-604 stays pending until an installable helper performs a real mount on a clean machine.
// `make helpercheck` compiles this file with `Sources/HelperPolicy.swift` and runs it.

import Foundation

var failures = 0
func check(_ condition: Bool, _ what: String) {
    if condition {
        print("ok   \(what)")
    } else {
        print("FAIL \(what)")
        failures += 1
    }
}

func t_111_helper_refuses_anything_it_was_not_told_to_do() {
    var clock = Date(timeIntervalSince1970: 1_000_000)
    let ledger = AuthorizationLedger(now: { clock })
    let exists: (String) -> Bool = { $0 == "/Volumes/Work" }

    func decide(_ request: HelperRequest) -> HelperDecision {
        HelperPolicy.decide(request, ledger: ledger, fileExists: exists)
    }

    // --- no token, nothing done
    let untokened = HelperRequest(verb: .mount, device: "/dev/disk4s1", mountPoint: "/Volumes/Work")
    check(
        decide(untokened) == .deny(code: HelperDecision.eperm, reason: "not authorized: unknown token"),
        "a request without a token is EPERM"
    )

    // --- a token authorizes exactly one device, once
    ledger.grant(token: "T1", device: "/dev/disk4s1")
    let good = HelperRequest(verb: .mount, device: "/dev/disk4s1", mountPoint: "/Volumes/Work", token: "T1")
    check(decide(good) == .allow(good), "a granted device with a fresh token is allowed")

    ledger.grant(token: "T2", device: "/dev/disk4s1")
    let otherDevice = HelperRequest(verb: .mount, device: "/dev/disk5s1", mountPoint: "/Volumes/Work", token: "T2")
    check(
        decide(otherDevice) == .deny(code: HelperDecision.eperm, reason: "not authorized: token is for /dev/disk4s1, not /dev/disk5s1"),
        "a token for one device cannot be replayed on another"
    )

    // --- a used token is spent
    let replay = HelperRequest(verb: .mount, device: "/dev/disk4s1", mountPoint: "/Volumes/Work", token: "T1")
    check(
        decide(replay) == .deny(code: HelperDecision.eperm, reason: "not authorized: token already used"),
        "a token is single-use"
    )

    // --- an expired token is no token
    ledger.grant(token: "T3", device: "/dev/disk4s1", ttl: 30)
    clock = clock.addingTimeInterval(31)
    let late = HelperRequest(verb: .mount, device: "/dev/disk4s1", mountPoint: "/Volumes/Work", token: "T3")
    check(
        decide(late) == .deny(code: HelperDecision.eperm, reason: "not authorized: token expired"),
        "an expired token is refused"
    )
    clock = clock.addingTimeInterval(-31)

    // --- shape: a value is a value, never a command
    ledger.grant(token: "T4", device: "/dev/disk4s1")
    for (value, what) in [
        ("/dev/disk4s1; rm -rf /", "a semicolon"),
        ("/dev/disk4s1 && mount", "&&"),
        ("/dev/disk4s1`id`", "a backtick"),
        ("/dev/disk4s1 $(id)", "a dollar-and-paren"),
        ("/dev/disk4s1 | sh", "a pipe"),
        ("/dev/disk 4", "a space"),
    ] {
        let request = HelperRequest(verb: .mount, device: value, mountPoint: "/Volumes/Work", token: "T4")
        if case .deny(let code, _) = decide(request) {
            check(code == HelperDecision.einval, "\(what) in a device is EINVAL")
        } else {
            check(false, "\(what) in a device must be refused")
        }
        ledger.grant(token: "T4", device: "/dev/disk4s1")  // the refusal must not have spent the token
    }

    // --- target: only real disk devices
    for device in ["/tmp/x", "/dev/disk", "/dev/diskx", "/dev/disk4s", "/etc/passwd", "disk4s1"] {
        check(!HelperPolicy.isValidDevice(device), "\(device) is not a disk device")
    }
    for device in ["/dev/disk0", "/dev/disk4s1", "/dev/disk10s12"] {
        check(HelperPolicy.isValidDevice(device), "\(device) is a disk device")
    }

    // --- target: mount points
    ledger.grant(token: "T5", device: "/dev/disk5s1")
    let root = HelperRequest(verb: .mount, device: "/dev/disk5s1", mountPoint: "/", token: "T5")
    check(
        decide(root) == .deny(code: HelperDecision.einval, reason: "refused: the root volume is never ours to touch"),
        "the root volume is refused"
    )
    let system = HelperRequest(verb: .mount, device: "/dev/disk5s1", mountPoint: "/System/x", token: "T5")
    check(
        decide(system) == .deny(code: HelperDecision.einval, reason: "refused: /System is Apple's"),
        "/System is refused"
    )
    let relative = HelperRequest(verb: .mount, device: "/dev/disk5s1", mountPoint: "Volumes/Work", token: "T5")
    check(
        { if case .deny(let c, _) = decide(relative) { return c == HelperDecision.einval }; return false }(),
        "a relative mount point is refused"
    )
    let nothingThere = HelperRequest(verb: .unmount, device: "/dev/disk5s1", mountPoint: "/Volumes/Gone", token: "T5")
    check(
        decide(nothingThere) == .deny(code: HelperDecision.enoent, reason: "nothing is mounted at /Volumes/Gone"),
        "unmounting nothing is ENOENT"
    )

    // --- format is the one verb that writes the disk, so it is the strictest
    ledger.grant(token: "T6", device: "/dev/disk5s1")
    let implicit = HelperRequest(verb: .format, device: "/dev/disk5s1", mountPoint: "/Volumes/Work", token: "T6")
    check(
        { if case .deny(let c, _) = decide(implicit) { return c == HelperDecision.einval }; return false }(),
        "format without a named filesystem is refused"
    )
    let apfs = HelperRequest(verb: .format, device: "/dev/disk5s1", mountPoint: "/Volumes/Work", filesystem: "apfs", token: "T6")
    check(
        { if case .deny(_, let reason) = decide(apfs) { return reason.contains("only formats ntfs") }; return false }(),
        "format is only ever ntfs"
    )
    let ntfs = HelperRequest(verb: .format, device: "/dev/disk5s1", mountPoint: "/Volumes/Work", filesystem: "ntfs", token: "T6")
    check(decide(ntfs) == .allow(ntfs), "an authorized ntfs format is allowed")

    // --- eject needs no mount point, but still needs a token
    ledger.revokeAll()
    let eject = HelperRequest(verb: .eject, device: "/dev/disk5s1", token: "T7")
    check(
        { if case .deny(let c, _) = decide(eject) { return c == HelperDecision.eperm }; return false }(),
        "eject without a token is EPERM"
    )
    ledger.grant(token: "T7", device: "/dev/disk5s1")
    check(decide(eject) == .allow(eject), "eject with a token needs no mount point")

    // --- a refusal must never spend a token: the legitimate request still works afterwards
    ledger.revokeAll()
    ledger.grant(token: "T8", device: "/dev/disk6s1")
    _ = decide(HelperRequest(verb: .mount, device: "/dev/disk6s1", mountPoint: "/System/x", token: "T8"))
    let retry = HelperRequest(verb: .mount, device: "/dev/disk6s1", mountPoint: "/Volumes/Work", token: "T8")
    check(decide(retry) == .allow(retry), "a validation refusal does not burn the token")
}

t_111_helper_refuses_anything_it_was_not_told_to_do()

if failures == 0 {
    print("helpercheck: all checks passed")
    exit(0)
} else {
    print("helpercheck: \(failures) check(s) failed")
    exit(1)
}
