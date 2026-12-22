// The menu bar. Everything a person can click, and nothing else: the state lives in VolumeModel.
//
// Two scenes: a menu-bar extra with the volume list (the common case — glance, eject, quit), and a
// window with the same list at a comfortable size when a row needs reading. Neither one decides
// anything; both call the model.

import SwiftUI

@main
struct FerriteApp: App {
    @StateObject private var state = AppState()

    var body: some Scene {
        MenuBarExtra("Ferrite", systemImage: "externaldrive") {
            VolumeList(state: state, compact: true)
        }
        .menuBarExtraStyle(.window)

        Window("Ferrite", id: "volumes") {
            VolumeList(state: state, compact: false)
                .frame(minWidth: 520, minHeight: 280)
        }
        .defaultSize(width: 620, height: 360)
    }
}

/// Thin bridge between the model and SwiftUI's observation.
final class AppState: ObservableObject {
    @Published var volumes: [VolumeRecord] = []
    @Published var lastError: String = ""

    private let model: VolumeModel
    private var timer: Timer?

    init(model: VolumeModel = VolumeModel(source: MountTableSource(), prefs: DefaultsStore())) {
        self.model = model
        refresh()
        // Five seconds is slower than a person's attention and far cheaper than a directory watch:
        // volumes appear on attach, which is a rare event, and a stale row for a few seconds costs
        // nothing. Eject and toggles refresh immediately.
        timer = Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { [weak self] _ in
            self?.refresh()
        }
    }

    func refresh() {
        model.refresh()
        volumes = model.volumes
        lastError = model.lastError
    }

    func nextMode(for record: VolumeRecord) -> VolumeModel.NextMountMode { model.nextMountMode(for: record) }
    func applied(for record: VolumeRecord) -> Bool { model.modeIsApplied(for: record) }

    func setNextMode(_ mode: VolumeModel.NextMountMode, for record: VolumeRecord) {
        model.setNextMountMode(mode, for: record)
        refresh()
    }

    func eject(_ record: VolumeRecord) {
        model.eject(record)
        volumes = model.volumes
        lastError = model.lastError
    }
}

struct VolumeList: View {
    @ObservedObject var state: AppState
    let compact: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if state.volumes.isEmpty {
                EmptyState()
            } else {
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(state.volumes, id: \.device) { record in
                            VolumeRow(state: state, record: record, compact: compact)
                            Divider()
                        }
                    }
                }
                .frame(maxHeight: compact ? 320 : .infinity)
            }

            if !state.lastError.isEmpty {
                Text(state.lastError)
                    .font(.callout)
                    .foregroundStyle(.red)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .textSelection(.enabled)
            }

            HStack {
                Button("Refresh") { state.refresh() }
                Spacer()
                if compact {
                    Button("Quit") { NSApplication.shared.terminate(nil) }
                }
            }
            .padding(10)
        }
        .frame(width: compact ? 380 : nil)
    }
}

struct VolumeRow: View {
    @ObservedObject var state: AppState
    let record: VolumeRecord
    let compact: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline) {
                Image(systemName: record.readOnly ? "externaldrive" : "externaldrive.fill")
                    .foregroundStyle(record.readOnly ? .secondary : .primary)
                Text(record.name).font(.headline)
                Spacer()
                Text(record.readOnly ? "Read-only" : "Read-write")
                    .font(.caption)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(record.readOnly ? Color.secondary.opacity(0.15) : Color.accentColor.opacity(0.18))
                    .clipShape(Capsule())
            }

            Text(record.mountPoint)
                .font(.caption)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)

            Text(VolumeModel.capacityLabel(record))
                .font(.caption)
                .foregroundStyle(.secondary)

            // The reason is the product: "read-only" without a why is what the incumbents do.
            Text(record.statusReason)
                .font(.caption)
                .foregroundStyle(record.readOnly ? Color.orange : Color.secondary)

            HStack(spacing: 10) {
                Picker(
                    "Next mount",
                    selection: Binding(
                        get: { state.nextMode(for: record) },
                        set: { state.setNextMode($0, for: record) }
                    )
                ) {
                    Text("Read-write").tag(VolumeModel.NextMountMode.readWrite)
                    Text("Read-only").tag(VolumeModel.NextMountMode.readOnly)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(maxWidth: compact ? 200 : 260)

                if !state.applied(for: record) {
                    Text("applies on next mount")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }

                Spacer()

                Button("Eject") { state.eject(record) }
                    .disabled(record.mountPoint == "/")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
    }
}

struct EmptyState: View {
    var body: some View {
        VStack(spacing: 8) {
            Image(systemName: "externaldrive.badge.questionmark")
                .font(.largeTitle)
                .foregroundStyle(.secondary)
            Text("No Ferrite volumes mounted")
                .font(.headline)
            Text("Attach an NTFS disk, or mount an image with `ferrite mount`.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity)
        .padding(24)
    }
}
