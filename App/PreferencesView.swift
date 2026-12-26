import Combine
import SwiftUI
import ServiceManagement

/// Preferences panes. AppDelegate shows them in a toolbar-style tab window (like System Settings panes).
enum PreferencesSize {
    static let width: CGFloat = 480
}

struct GeneralPane: View {
    let onOfflineNamesChange: () -> Void
    @State private var openAtLogin = SMAppService.mainApp.status == .enabled
    @State private var needsApproval = SMAppService.mainApp.status == .requiresApproval
    @State private var offlineNames = Config.offlineNames
    @State private var maxTransfers = Config.maxTransfers
    @State private var relayActive = Config.defaults.bool(forKey: Config.Key.relayActive)
    @State private var blocked = LocalNetwork.recentlyBlocked
    private let timer = Timer.publish(every: 2, on: .main, in: .common).autoconnect()

    var body: some View {
        Form {
            Toggle("Open Cloud Sync at login", isOn: $openAtLogin)
                .onChange(of: openAtLogin) { _, on in
                    Config.defaults.set(on, forKey: Config.Key.openAtLogin)
                    if on { try? SMAppService.mainApp.register() } else { try? SMAppService.mainApp.unregister() }
                    needsApproval = SMAppService.mainApp.status == .requiresApproval
                }
            if needsApproval {
                // register() succeeds but macOS keeps the item off until it is allowed in System Settings.
                Text("macOS needs your approval: System Settings → General → Login Items.")
                    .font(.caption).foregroundStyle(.red)
            }
            Toggle("Keep all file and folder names on this Mac", isOn: $offlineNames)
                .onChange(of: offlineNames) { _, on in
                    Config.defaults.set(on, forKey: Config.Key.offlineNames)
                    onOfflineNamesChange()
                }
            Text("Browse every folder instantly. Files still download only when you open them.")
                .font(.caption).foregroundStyle(.secondary)
            Stepper(value: $maxTransfers, in: TransferGate.range) {
                LabeledContent("Files at once", value: "\(maxTransfers)")
            }
            .onChange(of: maxTransfers) { _, n in Config.maxTransfers = n }
            Text("Downloads and uploads at the same time. Lower it if the server struggles.")
                .font(.caption).foregroundStyle(.secondary)
            LabeledContent("Connection") {
                Text(blocked && !relayActive ? "Local Network blocked"
                     : relayActive ? "Through Cloud Sync (Local Network workaround)" : "Direct")
            }
        }
        .formStyle(.grouped)
        .scrollDisabled(true)
        .frame(width: PreferencesSize.width, height: needsApproval ? 300 : 270)
        .onReceive(timer) { _ in
            maxTransfers = Config.maxTransfers        // changed with --parallel while the window is open
            relayActive = Config.defaults.bool(forKey: Config.Key.relayActive)
            blocked = LocalNetwork.recentlyBlocked
            needsApproval = SMAppService.mainApp.status == .requiresApproval
        }
    }
}

struct AccountPane: View {
    let onSignIn: () -> Void

    var body: some View {
        Form {
            LabeledContent("Server", value: Config.realHost)
            LabeledContent("Signed in as", value: Config.user.isEmpty ? "Not signed in" : Config.user)
            HStack {
                Spacer()
                Button(Config.user.isEmpty ? "Sign In…" : "Change Account…", action: onSignIn)
            }
        }
        .formStyle(.grouped)
        .scrollDisabled(true)
        .frame(width: PreferencesSize.width, height: 170)
    }
}

struct HistoryPane: View {
    @State private var rows: [Store.HistoryRecord] = []

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if rows.isEmpty {
                Spacer()
                Text("No activity yet").foregroundStyle(.secondary).frame(maxWidth: .infinity)
                Spacer()
            } else {
                List(rows) { r in
                    HStack {
                        Image(systemName: Self.icon(r)).foregroundStyle(r.error == nil ? Color.secondary : Color.red)
                        VStack(alignment: .leading) {
                            Text(r.name).lineLimit(1).truncationMode(.middle)
                            Text(Self.label(r)).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                        }
                        Spacer()
                        Text(Date(timeIntervalSince1970: r.at), format: .dateTime.month().day().hour().minute())
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
            HStack {
                Spacer()
                Button("Clear") { (try? Store())?.clearHistory(); load() }.disabled(rows.isEmpty)
            }
        }
        .padding(16)
        .frame(width: PreferencesSize.width, height: 420)
        .onAppear(perform: load)
    }

    private func load() { rows = (try? Store())?.history() ?? [] }

    private static func icon(_ r: Store.HistoryRecord) -> String {
        if r.error != nil { return "exclamationmark.triangle" }
        switch r.kind {
        case "download", "zip": return "arrow.down.circle"
        case "create", "upload": return "arrow.up.circle"
        case "delete": return "trash"
        case "keep": return "pin"
        case "expired", "cloudonlyPartial": return "icloud"
        default: return "pencil.circle"
        }
    }

    private static func label(_ r: Store.HistoryRecord) -> String {
        if Store.noticeKinds.contains(r.kind), let text = r.error { return text }
        let verb: String
        switch r.kind {
        case "download": verb = "Downloaded"
        case "zip": verb = "Downloaded as one zip"
        case "create": verb = "Added"
        case "modify": verb = "Changed"
        case "delete": verb = "Deleted"
        case "keep": verb = "Kept on this Mac"
        case "expired": verb = "Back to cloud only"
        case "cloudonlyPartial": verb = "Cloud only, except files that never sync (.git, .DS_Store…)"
        default: verb = r.kind.capitalized
        }
        return r.error.map { "\(verb) failed: \($0)" } ?? verb
    }
}
