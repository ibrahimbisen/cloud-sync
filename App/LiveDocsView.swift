import AppKit
import SwiftUI
import UniformTypeIdentifiers

// MARK: - Live Docs: list window (Mine / Shared with me, drag to reorder)

@MainActor
final class LiveDocsModel: ObservableObject {
    static let shared = LiveDocsModel()
    @Published var mine: [LiveDocInfo] = []
    @Published var shared: [LiveDocInfo] = []
    @Published var loading = false
    @Published var error: String?
    var onMakeLive: (() -> Void)?        // set by the app: "Make Live…" button
    private var editors: [LiveWindow] = []
    private var opening = Set<String>()
    private var window: NSWindow?

    /// Per-account order, saved on this Mac (paths, top first).
    private var orderKey: String { "liveOrder." + Config.userID.lowercased() }

    func reload() {
        guard !loading else { return }
        loading = true
        Task {
            defer { loading = false }
            do {
                let all = try await LiveAPI.search()
                error = nil
                mine = sorted(all.filter(\.isMine))
                shared = sorted(all.filter { !$0.isMine })
            } catch {
                self.error = (error as? DAVError)?.description ?? error.localizedDescription
            }
        }
    }

    /// Saved order first; new docs (not ordered yet) on top, newest first.
    private func sorted(_ docs: [LiveDocInfo]) -> [LiveDocInfo] {
        let order = Config.defaults.stringArray(forKey: orderKey) ?? []
        let rank = Dictionary(order.enumerated().map { ($1, $0) }, uniquingKeysWith: { a, _ in a })
        return docs.sorted { a, b in
            switch (rank[a.path], rank[b.path]) {
            case let (x?, y?): return x < y
            case (nil, nil): return a.mtime > b.mtime
            case (nil, _): return true
            case (_, nil): return false
            }
        }
    }

    // MARK: Pinned to the menu bar menu (per account, this Mac)

    private var pinKey: String { "livePinned." + Config.userID.lowercased() }
    var pinned: [String] { Config.defaults.stringArray(forKey: pinKey) ?? [] }
    /// Pinned docs that still exist, in list order.
    var pinnedDocs: [LiveDocInfo] { let p = Set(pinned); return (mine + shared).filter { p.contains($0.path) } }

    func togglePin(_ path: String) {
        var p = pinned
        if let i = p.firstIndex(of: path) { p.remove(at: i) } else { p.append(path) }
        Config.defaults.set(p, forKey: pinKey)
        objectWillChange.send()
    }

    func move(mine isMine: Bool, from: IndexSet, to: Int) {
        if isMine { mine.move(fromOffsets: from, toOffset: to) } else { shared.move(fromOffsets: from, toOffset: to) }
        Config.defaults.set((mine + shared).map(\.path), forKey: orderKey)
    }

    // MARK: Windows

    func showList() {
        if window == nil {
            let host = NSHostingController(rootView: LiveDocsView(m: self))
            let w = NSWindow(contentViewController: host)
            w.title = "Live Docs"
            w.styleMask = [.titled, .closable, .resizable, .miniaturizable]
            w.setContentSize(NSSize(width: 420, height: 520))
            w.isReleasedWhenClosed = false
            w.setFrameAutosaveName("LiveDocs")
            w.center()
            window = w
        }
        reload()
        NSApp.activate(ignoringOtherApps: true)
        window?.makeKeyAndOrderFront(nil)
    }

    /// Opens a .live file (server path): app-mode files in a page window, the rest in the editor.
    func open(path raw: String) {
        let path = raw.hasPrefix("/") ? raw : "/" + raw
        if let e = editors.first(where: { $0.path == path }) { e.show(); return }
        guard !opening.contains(path) else { return }
        opening.insert(path)
        let account = Config.userID          // the doc of the account that is signed in now, and its window too
        Task {
            defer { opening.remove(path) }
            do {
                try await WebDAV.asAccount(account) {
                    let (d, tag) = try await LiveAPI.get(path)
                    let text = LiveAppFile.decodeText(d)
                    track(LiveAppFile.isApp(text) ? LiveAppWindow(path: path, text: text, etag: tag) : LiveEditor(path: path))
                }
            } catch {
                fail("Could not open \((path as NSString).lastPathComponent)", error)
            }
        }
    }

    /// Turns an .html file on the server into a live doc next to it (the .html stays).
    /// Pages that run code become live apps (they keep working, their saved data syncs); plain pages become docs.
    func convert(htmlPath raw: String) {
        let src = raw.hasPrefix("/") ? raw : "/" + raw
        let account = Config.userID          // the file of the account that is signed in now, and the doc made of it
        Task {
            do {
                try await WebDAV.asAccount(account) { try await self.makeLive(src) }
            } catch {
                fail("Could not make a Live Doc from \((src as NSString).lastPathComponent)", error)
            }
        }
    }

    /// Run inside `WebDAV.asAccount` (see `convert`): the window it opens is that account's too.
    private func makeLive(_ src: String) async throws {
        let (d, _) = try await LiveAPI.get(src)
        var html = LiveAppFile.decodeText(d)
        var storage = LiveAppFile.Storage()
        // Already an app (say a .live renamed to .html): keep its data, never append a second block.
        switch LiveAppFile.parse(html) {
        case .app(let h, let st): (html, storage) = (h, st)
        case .unreadable(_, let why):
            let a = NSAlert()
            a.messageText = "Could not make a Live Doc from \((src as NSString).lastPathComponent)"
            a.informativeText = "It already holds Live Doc data that can't be read: \(why)."
            NSApp.activate(ignoringOtherApps: true)
            a.runModal()
            return
        case .page:
            guard LiveAppFile.hasScripts(html) else { track(LiveEditor(path: "", convertFrom: src)); return }
        }
        let base = ((src as NSString).lastPathComponent as NSString).deletingPathExtension
        let target = try await LiveAPI.freePath(folder: parentPath(src), base: base)
        let text = LiveAppFile.encode(html: html, storage: storage)
        let tag = try await LiveAPI.put(target, Data(text.utf8), ifMatch: nil, createOnly: true)
        track(LiveAppWindow(path: target, text: text, etag: tag))
        reload()
    }

    var hasWindows: Bool { !editors.isEmpty }

    /// Open windows whose changes are not on the server (asked for after `flushAll`, or while it still runs).
    var unsavedNames: [String] { editors.filter(\.unsaved).map { $0.window.title } }

    /// Saves every open window's last changes (quitting). The caller caps how long it waits.
    func flushAll() async {
        await withTaskGroup(of: Void.self) { g in
            for e in editors { g.addTask { @MainActor in await e.flush() } }
        }
    }

    private func track(_ e: LiveWindow) {
        e.onClose = { [weak self] ed in self?.editors.removeAll { $0 === ed } }
        editors.append(e)
        e.window.center()
        e.show()
    }

    private func fail(_ title: String, _ error: Error) {
        let a = NSAlert()
        a.messageText = title
        a.informativeText = (error as? DAVError)?.description ?? error.localizedDescription
        NSApp.activate(ignoringOtherApps: true)
        a.runModal()
    }

    /// "Make Live from HTML…": pick an .html file inside the Cloud Sync folder.
    func chooseHTML(root: URL?, resolve: @escaping (URL, @escaping (String?) -> Void) -> Void) {
        let p = NSOpenPanel()
        p.allowedContentTypes = [.html]
        p.allowsMultipleSelection = false
        p.directoryURL = root
        p.message = "Choose an HTML file in your Cloud Sync folder to turn into a Live Doc."
        p.prompt = "Make Live"
        NSApp.activate(ignoringOtherApps: true)
        guard p.runModal() == .OK, let url = p.url else { return }
        resolve(url) { [weak self] path in
            guard let path else {
                let a = NSAlert()
                a.messageText = "Choose a file inside the Cloud Sync folder"
                a.informativeText = "Live Docs live on your Nextcloud, so the HTML file must be in Cloud Sync."
                a.runModal()
                return
            }
            self?.convert(htmlPath: path)
        }
    }
}

struct LiveDocsView: View {
    @ObservedObject var m: LiveDocsModel

    var body: some View {
        VStack(spacing: 0) {
            HStack(alignment: .firstTextBaseline) {
                Text("Live Docs").font(.system(size: 22, weight: .bold, design: .rounded))
                Spacer()
                if m.loading { ProgressView().controlSize(.small) }
                Button { m.reload() } label: { Image(systemName: "arrow.clockwise") }
                    .buttonStyle(.borderless).help("Refresh")
                Button { m.onMakeLive?() } label: { Label("Make Live…", systemImage: "bolt.horizontal.circle.fill") }
                    .help("Turn an HTML file into a Live Doc")
            }
            .padding(.horizontal, 16).padding(.top, 14).padding(.bottom, 10)
            if let e = m.error {
                Text(e).font(.callout).foregroundStyle(.red).padding(.horizontal, 16).padding(.bottom, 8)
            }
            List {
                Section("Mine") {
                    if m.mine.isEmpty { empty("No live docs yet. Use Make Live… on an HTML file.") }
                    ForEach(m.mine) { row($0) }.onMove { m.move(mine: true, from: $0, to: $1) }
                }
                Section("Shared with me") {
                    if m.shared.isEmpty { empty("Nothing shared with you yet.") }
                    ForEach(m.shared) { row($0) }.onMove { m.move(mine: false, from: $0, to: $1) }
                }
            }
            .listStyle(.inset(alternatesRowBackgrounds: false))
        }
        .frame(minWidth: 360, minHeight: 360)
    }

    private func empty(_ s: String) -> some View {
        Text(s).font(.callout).foregroundStyle(.secondary)
    }

    private func row(_ d: LiveDocInfo) -> some View {
        HStack(spacing: 10) {
            Image(systemName: "bolt.horizontal.circle.fill")
                .font(.system(size: 18)).foregroundStyle(.orange)
            VStack(alignment: .leading, spacing: 2) {
                Text(d.name).font(.system(size: 14, weight: .semibold)).lineLimit(1)
                Text(detail(d)).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
            Spacer()
            Button { m.togglePin(d.path) } label: {
                Image(systemName: m.pinned.contains(d.path) ? "pin.fill" : "pin")
                    .foregroundStyle(m.pinned.contains(d.path) ? Color.orange : Color.secondary)
            }
            .buttonStyle(.borderless)
            .help(m.pinned.contains(d.path) ? "Unpin from the menu" : "Pin to the menu")
            if !d.canEdit { Image(systemName: "eye").foregroundStyle(.secondary).help("View only") }
        }
        .padding(.vertical, 3)
        .contentShape(Rectangle())
        .onTapGesture(count: 2) { m.open(path: d.path) }
        .contextMenu {
            Button("Open") { m.open(path: d.path) }
            Button(m.pinned.contains(d.path) ? "Unpin from Menu" : "Pin to Menu") { m.togglePin(d.path) }
        }
    }

    private func detail(_ d: LiveDocInfo) -> String {
        let folder = parentPath(d.path)
        let where_ = folder.isEmpty ? "Home" : (folder as NSString).lastPathComponent
        return d.isMine ? where_ : "from \(d.ownerName.isEmpty ? d.ownerID : d.ownerName)"
    }
}
