// `--dump-state`: the app's own answer about what it sees, as one line of JSON.
//
// The menu-bar window is hard to assert on and easy to photograph, so the state it draws is
// available headlessly as well (F-503): same `VolumeModel`, same source, no window server. If the
// dump and the window disagree, they disagree about a shared model, which is a bug this can catch.

import Foundation

enum StateDump {
    /// Print the model's rows and return true when the caller asked for a dump.
    @discardableResult
    static func runIfAsked() -> Bool {
        guard CommandLine.arguments.contains("--dump-state") else { return false }
        let model = VolumeModel(source: MountTableSource(), prefs: DefaultsStore())
        model.refresh()

        // From the bundle, not a literal: `--dump-state` is what a release is checked with, so a
        // version bump must move it without anyone remembering to edit this file.
        let info = Bundle.main.infoDictionary ?? [:]
        let versionLine = VolumeModel.versionLine(
            short: info["CFBundleShortVersionString"] as? String ?? "0.0.0",
            build: info["CFBundleVersion"] as? String ?? "0"
        )

        let rows: [String] = model.volumes.map { record in            let mode = model.modeIsApplied(for: record)
                ? VolumeModel.modeLabel(record)
                : "\(VolumeModel.modeLabel(record)) (next mount: \(model.nextMountMode(for: record).label))"
            return """
            {"device":\(quote(record.device)),\
            "name":\(quote(record.name)),\
            "title":\(quote(record.title)),\
            "label":\(record.label.map(quote) ?? "null"),\
            "mount_point":\(quote(record.mountPoint)),\
            "read_only":\(record.readOnly),\
            "mode":\(quote(mode)),\
            "capacity_bytes":\(record.capacityBytes),\
            "free_bytes":\(record.freeBytes),\
            "capacity_label":\(quote(VolumeModel.capacityLabel(record))),\
            "status_reason":\(quote(VolumeModel.statusReason(record))),\
            "version":\(quote(versionLine))}
            """
        }
        // Attached-but-unmounted disks are rows in the same window, so they are rows in the same
        // dump: a "Mount" button that cannot be asserted on is the thing F-503 exists to prevent.
        let attached: String = model.available.map { disk in
            """
            {"device":\(quote(disk.device)),\
            "name":\(quote(disk.name)),\
            "size_bytes":\(disk.sizeBytes),\
            "mount_point":\(quote(model.mountPoint(for: disk))),\
            "mode":\(quote(model.nextMountMode(forDevice: disk.device).label))}
            """
        }.joined(separator: ",")

        print("{\"schema\":1,\"command\":\"dump-state\",\"volumes\":[\(rows.joined(separator: ","))],\"attached\":[\(attached)],\"error\":\(quote(model.visibleError))}")
        return true
    }

    private static func quote(_ s: String) -> String {
        var out = "\""
        for ch in s.unicodeScalars {
            switch ch {
            case "\"": out += "\\\""
            case "\\": out += "\\\\"
            case "\n": out += "\\n"
            case "\t": out += "\\t"
            default:
                if ch.value < 0x20 {
                    out += String(format: "\\u%04x", ch.value)
                } else {
                    out.unicodeScalars.append(ch)
                }
            }
        }
        return out + "\""
    }
}
