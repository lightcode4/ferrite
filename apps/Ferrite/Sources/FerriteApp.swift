// The menu bar. Everything a person can click, and nothing else: the state lives in VolumeModel.
//
// Two scenes: a menu-bar extra with the volume list (the common case — glance, eject, quit), and a
// window with the same list at a comfortable size when a row needs reading. Neither one decides
// anything; both call the model.

import SwiftUI

// `--dump-state` has to answer before any window machinery starts, so the entry point is a thin
// launcher rather than `@main` on the App itself (F-503).
@main
enum FerriteMain {
    static func main() {
        if StateDump.runIfAsked() {
            exit(0)
        }
        FerriteApp.main()
    }
}

struct FerriteApp: App {
    @StateObject private var state = AppState()

    var body: some Scene {
        MenuBarExtra {
            VolumeList(state: state, compact: true)
        } label: {
            // The icon carries the state, in the order a person cares about it: a filled drive means
            // at least one volume is writable; a badge-plus means an NTFS disk is attached and waiting
            // to be mounted, which used to look exactly like having no disk at all (F-630).
            Label("Ferrite", systemImage: state.menuBarSymbol)
        }
        .menuBarExtraStyle(.window)

        Window("Ferrite", id: "volumes") {
            VolumeList(state: state, compact: false)
                .frame(minWidth: 520, minHeight: 280)
        }
        .defaultSize(width: 620, height: 430)
        // A menu-bar app with `LSUIElement` has no Dock icon and no window on launch, so a first
        // run looks like nothing happened. Present the window once; after that macOS restores
        // whatever the user left open.
        .defaultLaunchBehavior(.presented)
        .commands {
            CommandGroup(after: .toolbar) {
                Button("Refresh Volumes") { state.refresh() }
                    .keyboardShortcut("r", modifiers: .command)
            }
        }
    }
}

/// Thin bridge between the model and SwiftUI's observation.
final class AppState: ObservableObject {
    @Published var volumes: [VolumeRecord] = []
    @Published var available: [AttachedDisk] = []
    @Published var lastError: String = ""
    @Published var actionError: String = ""
    /// Devices whose row is currently working. A real disk takes a second or more to mount, and the
    /// first version ran `Process` on the main thread: the window froze, with no spinner and no way to
    /// see that anything had been asked for (F-630).
    @Published var busy: Set<String> = []
    /// A neutral sentence after a successful action. Errors are red and live in `message`; this is the
    /// other half of an action having a result.
    @Published var actionNote: String = ""

    private let model: VolumeModel
    private var timer: Timer?
    /// One serial queue for actions: two mounts at once would fight over the same mount table, and a
    /// mount and an eject on the same device would race.
    private let actions = DispatchQueue(label: "com.lightcode4.ferrite.actions")

    init(model: VolumeModel = VolumeModel(source: MountTableSource(), prefs: DefaultsStore())) {
        self.model = model
        refresh()
        // Five seconds is slower than a person's attention and far cheaper than a directory watch:
        // volumes appear on attach, which is a rare event, and a stale row for a few seconds costs
        // nothing. Eject and toggles refresh immediately.
        timer = Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { [weak self] _ in
            self?.refresh()
        }
        // …but a mount made in Terminal should not wait for the poll to be noticed: clicking the app
        // is the strongest signal that the person is looking at it right now (F-630).
        NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            self?.refresh()
        }
    }

    /// What the red line says, by the model's rule rather than a second copy of it.
    var message: String { actionError.isEmpty ? lastError : actionError }

    /// The line under the rows when there is nothing wrong: the last thing that worked.
    var note: String { message.isEmpty ? actionNote : "" }

    /// The menu-bar glyph, decided by the model so the test can pin it.
    var menuBarSymbol: String {
        VolumeModel.menuBarSymbol(volumes: volumes, available: available)
    }

    func refresh() {
        model.refresh()
        volumes = model.volumes
        available = model.available
        lastError = model.lastError
        actionError = model.actionError
    }

    /// Work a device's row is doing, so the row can show it and refuse a second click.
    func isBusy(_ device: String) -> Bool { busy.contains(device) }

    func mount(_ disk: AttachedDisk) {
        let key = disk.device
        guard !busy.contains(key) else { return }
        busy.insert(key)
        actionNote = ""
        let point = model.mountPoint(for: disk)
        actions.async { [weak self] in
            guard let self else { return }
            self.model.mount(disk)
            let failed = !self.model.actionError.isEmpty
            DispatchQueue.main.async {
                self.busy.remove(key)
                self.refresh()
                if !failed {
                    self.actionNote = "\(disk.name) mounted at \(point)"
                }
            }
        }
    }

    func mountPoint(for disk: AttachedDisk) -> String { model.mountPoint(for: disk) }
    func nextMode(forDevice device: String) -> VolumeModel.NextMountMode { model.nextMountMode(forDevice: device) }
    func setNextMode(_ mode: VolumeModel.NextMountMode, forDevice device: String) {
        model.setNextMountMode(mode, forDevice: device)
        refresh()
    }

    func nextMode(for record: VolumeRecord) -> VolumeModel.NextMountMode { model.nextMountMode(for: record) }
    func applied(for record: VolumeRecord) -> Bool { model.modeIsApplied(for: record) }

    func setNextMode(_ mode: VolumeModel.NextMountMode, for record: VolumeRecord) {
        model.setNextMountMode(mode, for: record)
        refresh()
    }

    func eject(_ record: VolumeRecord) {
        let key = record.device
        guard !busy.contains(key) else { return }
        busy.insert(key)
        actionNote = ""
        actions.async { [weak self] in
            guard let self else { return }
            self.model.eject(record)
            let failed = !self.model.actionError.isEmpty
            DispatchQueue.main.async {
                self.busy.remove(key)
                self.refresh()
                if !failed {
                    self.actionNote = "Ejected \(record.title)"
                }
            }
        }
    }
}

struct VolumeList: View {
    @ObservedObject var state: AppState
    let compact: Bool

    /// The menu-bar extra is a panel, not a window: without this the volume window cannot be
    /// reached at all on a Mac with no Dock icon (`LSUIElement`), which is how this ships.
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if state.volumes.isEmpty && state.available.isEmpty {
                EmptyState().frame(maxHeight: .infinity)
            } else {
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(state.volumes, id: \.id) { record in
                            VolumeRow(state: state, record: record, compact: compact)
                            Divider()
                        }
                        // Attached but not mounted: the row a person with a Windows disk is looking
                        // for. It sits below the mounted ones because those are what is happening.
                        ForEach(state.available, id: \.device) { disk in
                            AttachedRow(state: state, disk: disk, compact: compact)
                            Divider()
                        }
                    }
                }
                .frame(maxHeight: compact ? 320 : .infinity)
            }

            if !state.message.isEmpty {
                Text(state.message)
                    .font(.callout)
                    .foregroundStyle(.red)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .textSelection(.enabled)
            } else if !state.note.isEmpty {
                // The other half of an action having a result: mounted, ejected, at this path.
                Text(state.note)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 6)
                    .textSelection(.enabled)
            }

            HStack(spacing: 8) {
                Button {
                    state.refresh()
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .keyboardShortcut("r", modifiers: .command)
                .help("Re-read the mount table (⌘R)")

                if compact {
                    Button {
                        openWindow(id: "volumes")
                    } label: {
                        Label("Window", systemImage: "macwindow")
                    }
                    .help("Open the volume window")

                    Spacer()

                    Button("Quit") { NSApplication.shared.terminate(nil) }
                        .keyboardShortcut("q", modifiers: .command)
                } else {
                    Spacer()
                    Text(AppVersion.label)
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                        .textSelection(.enabled)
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
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Image(systemName: record.readOnly ? "externaldrive" : "externaldrive.fill")
                    .foregroundStyle(record.readOnly ? .secondary : .primary)
                // The disk's own name (`Work Disk`), not where it happens to be mounted (`mnt2`).
                Text(record.title).font(.headline)
                Spacer()
                Text(VolumeModel.modeLabel(record))
                    .font(.caption)
                    .accessibilityLabel("\(record.title) is \(record.readOnly ? "read-only" : "read-write")")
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
                .accessibilityLabel("Mode for the next mount of \(record.title)")
                .frame(maxWidth: compact ? 200 : 260)

                if !state.applied(for: record) {
                    Text("applies on next mount")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }

                Spacer()

                if state.isBusy(record.id) {
                    ProgressView()
                        .controlSize(.small)
                        .accessibilityLabel("Ejecting \(record.title)")
                } else {
                    Button("Eject") { state.eject(record) }
                        .disabled(record.mountPoint == "/")
                        .accessibilityLabel("Eject \(record.title)")
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }
}

/// An NTFS disk that is attached and not mounted: one button, and the path it will use.
struct AttachedRow: View {
    @ObservedObject var state: AppState
    let disk: AttachedDisk
    let compact: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline) {
                Image(systemName: "externaldrive.badge.plus")
                    .foregroundStyle(.secondary)
                Text(disk.name).font(.headline)
                Spacer()
                Text(disk.sizeBytes > 0 ? VolumeModel.bytes(disk.sizeBytes) : "size unavailable")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Text(disk.device)
                .font(.caption)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)

            Text("Not mounted by Ferrite; will mount at \(state.mountPoint(for: disk))")
                .font(.caption)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)

            HStack(spacing: 10) {
                Picker(
                    "Mode",
                    selection: Binding(
                        get: { state.nextMode(forDevice: disk.device) },
                        set: { state.setNextMode($0, forDevice: disk.device) }
                    )
                ) {
                    Text("Read-write").tag(VolumeModel.NextMountMode.readWrite)
                    Text("Read-only").tag(VolumeModel.NextMountMode.readOnly)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .accessibilityLabel("Mode for mounting \(disk.name)")
                .frame(maxWidth: compact ? 200 : 260)

                Spacer()

                if state.isBusy(disk.device) {
                    ProgressView()
                        .controlSize(.small)
                        .accessibilityLabel("Mounting \(disk.name)")
                } else {
                    Button("Mount") { state.mount(disk) }
                        .keyboardShortcut(.defaultAction)
                        .accessibilityLabel("Mount \(disk.name)")
                }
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
            // Backticks are Markdown, not SwiftUI: a literal "`ferrite mount`" is what shipped
            // before the window was looked at. Concatenate a monospaced run instead.
            (
                Text("Attach an NTFS disk, or mount an image with ")
                    + Text("ferrite mount").font(.system(.caption, design: .monospaced))
                    + Text(".")
            )
            .font(.caption)
            .foregroundStyle(.secondary)
            .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity)
        .padding(24)
    }
}

/// One place that reads the version, so the window footer and any About panel agree.
enum AppVersion {
    static var label: String {
        let short = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? ""
        let build = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? ""
        return VolumeModel.versionLine(short: short, build: build)
    }
}
