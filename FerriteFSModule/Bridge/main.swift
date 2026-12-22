// bridge_check — proves the Swift bridge and the real library agree, without mounting anything.
//
// Usage: bridge-check <image> <wal-dir>
//
// Run by `make bridge-check`: the image is formatted with `ferrite format`, this walks the whole
// C ABI through the Swift wrapper (write, read, list, paginate, stat, statfs, rename, truncate,
// remove, and the error codes), and the exit status is the answer.

import Foundation

var failures: [String] = []

func check(_ label: String, _ body: () throws -> Void) {
    do {
        try body()
        print("ok   \(label)")
    } catch {
        failures.append("\(label): \(error)")
        print("FAIL \(label): \(error)")
    }
}

func expect(_ label: String, _ code: Int32, _ body: () throws -> Void) {
    do {
        try body()
        failures.append("\(label): expected \(code), got success")
        print("FAIL \(label): expected \(code), got success")
    } catch let error as FerriteError where error.code == code {
        print("ok   \(label) → \(error.name)")
    } catch {
        failures.append("\(label): expected \(code), got \(error)")
        print("FAIL \(label): expected \(code), got \(error)")
    }
}

let args = CommandLine.arguments
guard args.count >= 3 else {
    print("usage: bridge-check <image> <wal-dir>")
    exit(2)
}
let image = args[1]
let wal = args[2]

let volume: FerriteVolume
do {
    volume = try FerriteVolume(path: image, walDirectory: wal, writable: true)
} catch {
    print("FAIL open: \(error)")
    exit(1)
}

check("mkdir /Bridge") {
    try volume.mkdir("/Bridge")
}

check("write a file") {
    try volume.write("/Bridge/hello.txt", data: Data("hello bridge".utf8))
}

check("read it back byte for byte") {
    let back = try volume.read("/Bridge/hello.txt")
    guard back == Data("hello bridge".utf8) else {
        throw FerriteError(code: 5)
    }
}

check("list names it once, with its size") {
    let entries = try volume.list("/Bridge")
    guard entries.count == 1,
          entries[0].name == "hello.txt",
          entries[0].isDirectory == false,
          entries[0].size == 12
    else {
        throw FerriteError(code: 5)
    }
}

check("stat agrees with list") {
    let entry = try volume.stat("/Bridge/hello.txt")
    guard entry.size == 12, entry.record > 0 else { throw FerriteError(code: 5) }
}

check("statfs reports 4 KiB clusters and free space") {
    let fs = try volume.statfs()
    guard fs.clusterSize == 4096, fs.clusterCount > 0, fs.freeClusters > 0,
          fs.freeBytes == fs.freeClusters * UInt64(fs.clusterSize)
    else {
        throw FerriteError(code: 5)
    }
}

check("readdir paginates with a resuming cookie") {
    for n in 0..<5 {
        try volume.write("/Bridge/page\(n).bin", data: Data(repeating: UInt8(n), count: 8))
    }
    var seen: [String] = []
    var cookie: UInt64 = 0
    var rounds = 0
    while true {
        let batch = try volume.readdir("/Bridge", from: cookie, max: 2)
        rounds += 1
        seen.append(contentsOf: batch.entries.map(\.name))
        if batch.entries.isEmpty { break }
        guard batch.cookie != cookie || batch.entries.isEmpty else { throw FerriteError(code: 5) }
        cookie = batch.cookie
        if rounds > 10 { throw FerriteError(code: 5) }
    }
    guard seen.count == 6, Set(seen).count == 6 else { throw FerriteError(code: 5) }
}

check("rename moves the name") {
    try volume.rename("/Bridge/hello.txt", to: "/Bridge/renamed.txt")
    let entries = try volume.list("/Bridge")
    guard entries.contains(where: { $0.name == "renamed.txt" }) else { throw FerriteError(code: 5) }
}

check("truncate keeps a prefix") {
    try volume.truncate("/Bridge/renamed.txt", to: 5)
    let back = try volume.read("/Bridge/renamed.txt")
    guard back == Data("hello".utf8) else { throw FerriteError(code: 5) }
}

check("truncate grows sparsely and reads as zeros") {
    try volume.truncate("/Bridge/renamed.txt", to: 8192)
    let back = try volume.read("/Bridge/renamed.txt")
    guard back.count == 8192,
          back.prefix(5) == Data("hello".utf8),
          back.suffix(100).allSatisfy({ $0 == 0 })
    else {
        throw FerriteError(code: 5)
    }
}

expect("listing something that is not there is ENOENT", 2) {
    _ = try volume.list("/nope")
}

expect("writing under a missing parent is ENOENT", 2) {
    try volume.write("/nope/x", data: Data("x".utf8))
}

expect("removing a non-empty directory is ENOTEMPTY", 66) {
    try volume.remove("/Bridge")
}

check("remove a file, then the directory") {
    for n in 0..<5 {
        try volume.remove("/Bridge/page\(n).bin")
    }
    try volume.remove("/Bridge/renamed.txt")
    try volume.remove("/Bridge")
    let entries = try volume.list("/")
    guard entries.isEmpty else { throw FerriteError(code: 5) }
}

check("close is idempotent") {
    try volume.close()
    try volume.close()
}

check("a read-only mount refuses writes with EROFS") {
    let ro = try FerriteVolume(path: image)
    defer { try? ro.close() }
    do {
        try ro.write("/x", data: Data("nope".utf8))
        throw FerriteError(code: 5)
    } catch let error as FerriteError where error.code == 30 {
        // expected
    }
}

if failures.isEmpty {
    print("bridge-check: all checks passed")
    exit(0)
} else {
    print("bridge-check: \(failures.count) failed")
    exit(1)
}
