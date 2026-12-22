#!/usr/bin/env swift

// The update policy, checked headlessly (F-113): signatures, the mounted-volume veto, and a journal
// that survives being killed at every step. `make updatecheck` runs it with a minted key pair.

import CryptoKit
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

func t_113_update_is_signed_and_never_interrupts_a_mount() {
    let signingKey = Curve25519.Signing.PrivateKey()
    let publicKey = signingKey.publicKey.rawRepresentation
    let digest = String(repeating: "ab", count: 32)

    func mint(version: String, digest: String, minimumOS: UpdateVersion = UpdateVersion(15, 4, 0)) -> UpdatePackage {
        var package = UpdatePackage(
            version: UpdateVersion(version)!,
            archiveDigest: digest,
            signature: Data(),
            minimumOS: minimumOS
        )
        package.signature = try! signingKey.signature(for: UpdatePolicy.payload(for: package))
        return package
    }

    let good = mint(version: "0.2.0", digest: digest)
    let current = UpdateVersion(0, 1, 0)
    let mac = UpdateVersion(27, 2, 1)

    // --- the happy path needs all five conditions at once
    check(UpdatePolicy.verify(good, publicKey: publicKey), "a package we signed verifies")
    check(
        UpdatePolicy.decide(package: good, current: current, runningOS: mac, mountedVolumes: 0, verified: true) == .install,
        "a verified, newer, same-major package on an idle machine installs"
    )

    // --- 1. signature
    check(
        UpdatePolicy.decide(package: good, current: current, runningOS: mac, mountedVolumes: 0, verified: false) == .refuse(reason: "the package's signature does not verify — not installing it"),
        "an unsigned package is refused before anything else is considered"
    )
    var tamperedDigest = good
    tamperedDigest.archiveDigest = String(repeating: "cd", count: 32)
    check(!UpdatePolicy.verify(tamperedDigest, publicKey: publicKey), "swapping the archive digest breaks the signature")
    var tamperedVersion = good
    tamperedVersion.version = UpdateVersion(9, 9, 9)
    check(!UpdatePolicy.verify(tamperedVersion, publicKey: publicKey), "swapping the version breaks the signature")
    var shortDigest = good
    shortDigest.archiveDigest = "ab"
    check(!UpdatePolicy.verify(shortDigest, publicKey: publicKey), "a digest of the wrong length is refused")
    var upperDigest = good
    upperDigest.archiveDigest = digest.uppercased()
    check(!UpdatePolicy.verify(upperDigest, publicKey: publicKey), "a digest has exactly one spelling (lowercase hex)")
    check(!UpdatePolicy.verify(good, publicKey: Curve25519.Signing.PrivateKey().publicKey.rawRepresentation), "another seller's key does not verify")

    // --- 2. mounted volumes veto everything, even a perfect package
    let vetoed = UpdatePolicy.decide(package: good, current: current, runningOS: mac, mountedVolumes: 2, verified: true)
    check(
        vetoed == .refuse(reason: "2 volume(s) are mounted — mounting a driver update under a copy corrupts files, so this waits"),
        "any mounted volume blocks the update"
    )

    // --- 3. version arithmetic
    check(
        { if case .refuse(let r) = UpdatePolicy.decide(package: mint(version: "0.3.0", digest: digest), current: current, runningOS: UpdateVersion(14, 0, 0), mountedVolumes: 0, verified: true) { return r.contains("macOS 15.4.0") }; return false }(),
        "a build that needs a newer macOS is refused"
    )
    check(
        { if case .refuse(let r) = UpdatePolicy.decide(package: good, current: UpdateVersion(0, 2, 0), runningOS: mac, mountedVolumes: 0, verified: true) { return r.contains("not newer") }; return false }(),
        "the same version is refused"
    )
    check(
        { if case .refuse(let r) = UpdatePolicy.decide(package: mint(version: "1.0.0", digest: digest), current: current, runningOS: mac, mountedVolumes: 0, verified: true) { return r.contains("major upgrade") }; return false }(),
        "a major upgrade is a deliberate install, not an automatic one"
    )
    check(UpdateVersion("0.2.0")! > UpdateVersion("0.1.9")!, "versions compare numerically, not as strings")
    check(UpdateVersion("0.10.0")! > UpdateVersion("0.9.9")!, "0.10.0 is newer than 0.9.9")
    check(UpdateVersion("0.1") == nil && UpdateVersion("x.y.z") == nil, "malformed versions are rejected")

    // --- 4. the journal: killed at any state, resuming finishes exactly once
    for start in UpdateJournal.order {
        let finished = UpdateJournal.resume(from: start) { _ in true }
        check(finished.isComplete, "resuming from \(start.rawValue) reaches done")
    }
    check(UpdateJournal.staged.advance() == .replaced, "staged advances to replaced")
    check(UpdateJournal.done.advance() == .done, "done is terminal")
    check(UpdateJournal.replaced.advance(stepSucceeded: false) == .replaced, "a failed step does not skip forward")
    let stuck = UpdateJournal.resume(from: .staged) { $0 != .replaced }
    check(stuck == .replaced, "resuming stops at the step that keeps failing instead of pretending to finish")

    // Idempotence: resuming twice from the same journal is the same answer, so a double launch
    // cannot install twice.
    check(
        UpdateJournal.resume(from: .staged) { _ in true } == UpdateJournal.resume(from: .staged) { _ in true },
        "the plan is deterministic: two relaunches produce the same end state"
    )
}

t_113_update_is_signed_and_never_interrupts_a_mount()

if failures == 0 {
    print("updatecheck: all checks passed")
    exit(0)
} else {
    print("updatecheck: \(failures) check(s) failed")
    exit(1)
}
