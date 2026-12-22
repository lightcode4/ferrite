#!/usr/bin/env swift

// The licence policy, checked headlessly (F-112). No window server, no network, no key on this
// machine: the test mints its own signing key and proves both directions of every rule.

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

func t_112_license_never_blocks_io() {
    let signingKey = Curve25519.Signing.PrivateKey()
    let publicKey = signingKey.publicKey.rawRepresentation

    func mint(expiryDay: Int) -> LicenseKey {
        let key = LicenseKey(product: "ferrite", expiryDay: expiryDay, signature: Data())
        let signature = try! signingKey.signature(for: LicensePolicy.payload(for: key))
        return LicenseKey(product: "ferrite", expiryDay: expiryDay, signature: signature)
    }

    // --- a trial runs 14 days from the first run, and not a day longer
    let firstRun = LicenseState(trialStartDay: 20_000, lastSeenDay: 20_000)
    check(LicensePolicy.entitlement(state: firstRun, today: 20_000, verified: false) == .trial(daysLeft: 14), "day 0 leaves 14 days")
    check(LicensePolicy.entitlement(state: firstRun, today: 20_010, verified: false) == .trial(daysLeft: 4), "day 10 leaves 4 days")
    check(LicensePolicy.entitlement(state: firstRun, today: 20_013, verified: false) == .trial(daysLeft: 1), "day 13 leaves 1 day")
    check(LicensePolicy.entitlement(state: firstRun, today: 20_014, verified: false) == .expired, "day 14 is expired")
    check(LicensePolicy.entitlement(state: firstRun, today: 20_100, verified: false) == .expired, "day 100 is still expired")

    // --- the clock cannot be wound back to restart the trial
    let timeTraveller = LicenseState(trialStartDay: 20_000, lastSeenDay: 20_030)
    check(
        LicensePolicy.entitlement(state: timeTraveller, today: 20_001, verified: false) == .expired,
        "setting the clock back does not revive an expired trial"
    )

    // --- expiry stops new writes and nothing else
    let expired = LicensePolicy.entitlement(state: firstRun, today: 20_014, verified: false)
    check(!LicensePolicy.mayStartWrite(expired), "expiry blocks starting a new write")
    check(
        LicensePolicy.statusLine(expired).contains("reading and ejecting still work"),
        "the status line says what still works"
    )
    check(LicensePolicy.mayStartWrite(.trial(daysLeft: 1)), "the last trial day still writes")
    check(LicensePolicy.mayStartWrite(.licensed(untilDay: 20_500)), "a valid licence writes")

    // --- a signed licence is honoured offline, exactly until its last day
    let licence = mint(expiryDay: 20_100)
    check(LicensePolicy.verify(licence, publicKey: publicKey), "a licence signed by the seller verifies")
    let licensed = LicenseState(trialStartDay: 20_000, lastSeenDay: 20_050, key: licence)
    check(
        LicensePolicy.entitlement(state: licensed, today: 20_050, verified: true) == .licensed(untilDay: 20_100),
        "a paid licence is licensed before its expiry"
    )
    check(
        LicensePolicy.entitlement(state: licensed, today: 20_100, verified: true) == .licensed(untilDay: 20_100),
        "the expiry day itself still counts"
    )
    check(
        LicensePolicy.entitlement(state: licensed, today: 20_101, verified: true) == .expired,
        "the day after expiry is expired"
    )
    check(
        LicensePolicy.entitlement(state: licensed, today: 20_050, verified: false) == .expired,
        "an unverified key falls back to the trial, never to licensed"
    )

    // --- tampering
    var tampered = licence
    tampered.expiryDay = 90_000
    check(!LicensePolicy.verify(tampered, publicKey: publicKey), "changing the expiry day invalidates the signature")
    var wrongProduct = licence
    wrongProduct.product = "other"
    check(!LicensePolicy.verify(wrongProduct, publicKey: publicKey), "a licence for another product does not verify")
    let otherSeller = Curve25519.Signing.PrivateKey().publicKey.rawRepresentation
    check(!LicensePolicy.verify(licence, publicKey: otherSeller), "a licence from another key does not verify")

    // --- the paste format round-trips, and junk is rejected
    let parsed = LicenseKey.parse(licence.text)
    check(parsed == licence, "a licence survives its text form")
    for junk in ["", "FERRITE", "FERRITE-abc-xyz", "FERRITE-123-!!!", "LICENCE-123-AAAA"] {
        check(LicenseKey.parse(junk) == nil, "\(junk.isEmpty ? "an empty string" : junk) is not a licence")
    }

    // --- prompting: never during a copy, never twice a day, not while licensed
    check(!LicensePolicy.shouldPrompt(.trial(daysLeft: 1), copiesInFlight: 1, alreadyShownToday: false), "no prompt during a copy")
    check(!LicensePolicy.shouldPrompt(.expired, copiesInFlight: 3, alreadyShownToday: false), "no expiry prompt during a copy")
    check(!LicensePolicy.shouldPrompt(.trial(daysLeft: 1), copiesInFlight: 0, alreadyShownToday: true), "one prompt a day at most")
    check(LicensePolicy.shouldPrompt(.trial(daysLeft: 2), copiesInFlight: 0, alreadyShownToday: false), "the last three trial days prompt")
    check(!LicensePolicy.shouldPrompt(.trial(daysLeft: 10), copiesInFlight: 0, alreadyShownToday: false), "the middle of the trial is quiet")
    check(!LicensePolicy.shouldPrompt(.licensed(untilDay: 20_100), copiesInFlight: 0, alreadyShownToday: false), "a licensed install never prompts")

    // --- day conversion is floor, not round
    check(LicensePolicy.day(of: Date(timeIntervalSince1970: 0)) == 0, "epoch is day 0")
    check(LicensePolicy.day(of: Date(timeIntervalSince1970: 86_400 * 3 + 5)) == 3, "day boundaries are midnight UTC-floored")
}

t_112_license_never_blocks_io()

if failures == 0 {
    print("licensecheck: all checks passed")
    exit(0)
} else {
    print("licensecheck: \(failures) check(s) failed")
    exit(1)
}
