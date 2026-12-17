import AppKit
import SwiftUI

// MARK: - Nextcloud sharing API (OCS)

struct ShareInfo: Identifiable, Equatable {
    let id: String
    let type: Int            // 0 user, 1 group, 3 public link, 4 email
    let with: String
    let label: String
    var permissions: Int
    let url: String?
    let expiration: String?

    var canEdit: Bool { permissions & 2 != 0 }
    var icon: String {
        switch type {
        case 1: return "person.2"
        case 3: return "link"
        case 4: return "envelope"
        default: return "person"
        }
    }
}

struct Sharee: Identifiable, Hashable {
    let type: Int
    let with: String
    let label: String
    var id: String { "\(type):\(with)" }
}

enum ShareError: LocalizedError {
    case server(String)
    var errorDescription: String? { if case .server(let m) = self { return m }; return nil }
}

enum ShareAPI {
    private static var base: String { "https://\(Config.host)/ocs/v2.php/apps/files_sharing/api/v1" }

    /// View only = read. Can edit = read + update (+ create + delete for folders).
    static func permissions(edit: Bool, isDir: Bool) -> Int { SharePermission.new(edit: edit, isDir: isDir) }

    private static func call(_ method: String, _ path: String, query: [String: String] = [:],
                             form: [String: String]? = nil) async throws -> Any {
        var c = URLComponents(string: base + path)!
        // URLComponents leaves & + = unescaped in a query value: a file "A & B.txt" or an address "a+b@x.com" would be cut or
        // read with a space. Everything but unreserved characters is percent-encoded.
        let strict = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-._~"))
        c.percentEncodedQueryItems = (query.merging(["format": "json"]) { a, _ in a }).map {
            URLQueryItem(name: $0.key, value: $0.value.addingPercentEncoding(withAllowedCharacters: strict))
        }
        var req = try WebDAV.shared.makeRequest(method, c.url!, headers: ["OCS-APIRequest": "true", "Accept": "application/json"])
        if let form {
            let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-._~"))
            req.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
            req.httpBody = Data(form.map { "\($0.key)=\($0.value.addingPercentEncoding(withAllowedCharacters: allowed) ?? "")" }
                .joined(separator: "&").utf8)
        }
        let (d, h) = try await WebDAV.shared.send(req)
        if h.statusCode == 401 { throw DAVError.unauthorized }
        guard let j = try? JSONSerialization.jsonObject(with: d) as? [String: Any], let ocs = j["ocs"] as? [String: Any] else {
            throw ShareError.server("Server answered HTTP \(h.statusCode)")
        }
        let meta = ocs["meta"] as? [String: Any]
        let code = meta?["statuscode"] as? Int ?? h.statusCode
        guard (200...299).contains(code) || code == 100 else {
            let msg = (meta?["message"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? "Error \(code)"
            throw ShareError.server(msg)
        }
        return ocs["data"] ?? NSNull()
    }

    private static func parse(_ o: [String: Any]) -> ShareInfo? {
        guard let id = (o["id"] as? String) ?? (o["id"] as? Int).map(String.init) else { return nil }
        let type = o["share_type"] as? Int ?? -1
        let with = o["share_with"] as? String ?? ""
        let display = (o["share_with_displayname"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? with
        let label: String
        switch type {
        case 3: label = (o["label"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? "Public link"
        case 1: label = display + " (group)"
        default: label = display
        }
        return ShareInfo(id: id, type: type, with: with, label: label, permissions: o["permissions"] as? Int ?? 1,
                         url: o["url"] as? String, expiration: o["expiration"] as? String)
    }

    static func list(path: String) async throws -> [ShareInfo] {
        let d = try await call("GET", "/shares", query: ["path": path, "reshares": "true"])
        return (d as? [[String: Any]] ?? []).compactMap(parse)
    }

    static func search(_ q: String, isDir: Bool) async throws -> [Sharee] {
        let d = try await call("GET", "/sharees", query: ["search": q, "itemType": isDir ? "folder" : "file", "perPage": "20"])
        guard let o = d as? [String: Any] else { return [] }
        var out: [Sharee] = []
        func add(_ any: Any?) {
            for e in any as? [[String: Any]] ?? [] {
                guard let v = e["value"] as? [String: Any], let t = v["shareType"] as? Int,
                      let w = v["shareWith"] as? String else { continue }
                out.append(Sharee(type: t, with: w, label: (e["label"] as? String) ?? w))
            }
        }
        if let exact = o["exact"] as? [String: Any] { for k in ["users", "groups", "emails"] { add(exact[k]) } }
        for k in ["users", "groups", "emails"] { add(o[k]) }
        var seen = Set<String>()
        return out.filter { seen.insert($0.id).inserted && $0.with != Config.userID }
    }

    static func create(path: String, type: Int, with: String?, permissions: Int,
                       password: String? = nil, expire: Date? = nil) async throws -> ShareInfo {
        var f = ["path": path, "shareType": String(type), "permissions": String(permissions)]
        if let with { f["shareWith"] = with }
        if let password, !password.isEmpty { f["password"] = password }
        if let expire { f["expireDate"] = day(expire) }
        guard let o = try await call("POST", "/shares", form: f) as? [String: Any], let s = parse(o) else {
            throw ShareError.server("Unexpected server answer")
        }
        return s
    }

    static func setPermissions(_ id: String, _ permissions: Int) async throws {
        _ = try await call("PUT", "/shares/\(id)", form: ["permissions": String(permissions)])
    }

    /// Updates link options. An empty value removes a password / expiration date.
    static func update(_ id: String, _ fields: [String: String]) async throws {
        _ = try await call("PUT", "/shares/\(id)", form: fields)
    }

    static func delete(_ id: String) async throws {
        _ = try await call("DELETE", "/shares/\(id)")
    }

    static func day(_ d: Date) -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd"
        return f.string(from: d)
    }
}

// MARK: - Share window

@MainActor
final class ShareModel: ObservableObject {
    let path: String, name: String, isDir: Bool, fileID: String
    @Published var shares: [ShareInfo] = []
    @Published var results: [Sharee] = []
    @Published var query = ""
    @Published var busy = false
    @Published var error: String?
    @Published var copied: String?
    @Published var passwordFor: ShareInfo?
    @Published var passwordDraft = ""
    @Published var expiryFor: ShareInfo?
    @Published var expiryDraft = Calendar.current.date(byAdding: .day, value: 7, to: Date()) ?? Date()
    private var searchTask: Task<Void, Never>?
    private let preview: Bool
    /// The window shows the shares of this account's item: after "Change Account…" its buttons change nothing
    /// (WebDAV.makeRequest), where they would have shared the new account's item of the same path.
    private let account = Config.userID

    init(path: String, name: String, isDir: Bool, fileID: String, preview: [ShareInfo]? = nil) {
        self.path = path; self.name = name; self.isDir = isDir; self.fileID = fileID
        self.preview = preview != nil
        if let preview { shares = preview }
    }

    var people: [ShareInfo] { shares.filter { $0.type != 3 } }
    var links: [ShareInfo] { shares.filter { $0.type == 3 } }
    var internalLink: String { Config.server.appendingPathComponent("f/\(fileID)").absoluteString }

    var summary: String {
        let p = people
        var parts: [String] = []
        if p.count == 1 { parts.append("Shared with \(p[0].label)") }
        else if p.count > 1 { parts.append("Shared with \(p.count) people") }
        if !links.isEmpty { parts.append("Link on") }
        return parts.isEmpty ? "Only you have access" : parts.joined(separator: " · ")
    }

    private func run(_ work: @escaping () async throws -> Void) {
        busy = true
        error = nil
        Task {
            do { try await WebDAV.asAccount(account, work) } catch { self.error = error.localizedDescription }
            self.busy = false
        }
    }

    private func reload() async throws { shares = try await ShareAPI.list(path: path) }

    func load() { if !preview { run { try await self.reload() } } }

    func search(_ q: String) {
        searchTask?.cancel()
        let q = q.trimmingCharacters(in: .whitespaces)
        guard q.count >= 2 else { results = []; return }
        searchTask = Task {
            try? await Task.sleep(nanoseconds: 300_000_000)
            guard !Task.isCancelled else { return }
            let r = (try? await WebDAV.asAccount(self.account) { try await ShareAPI.search(q, isDir: self.isDir) }) ?? []
            if !Task.isCancelled {
                let existing = Set(self.people.map { "\($0.type):\($0.with)" })
                self.results = r.filter { !existing.contains($0.id) }
            }
        }
    }

    func add(_ s: Sharee) {
        run {
            _ = try await ShareAPI.create(path: self.path, type: s.type, with: s.with,
                                          permissions: ShareAPI.permissions(edit: false, isDir: self.isDir))
            self.query = ""
            self.results = []
            try await self.reload()
        }
    }

    func setEdit(_ share: ShareInfo, _ edit: Bool) {
        guard share.canEdit != edit else { return }
        run {
            try await ShareAPI.setPermissions(share.id, SharePermission.switched(edit: edit, isDir: self.isDir, from: share.permissions))
            try await self.reload()
        }
    }

    func remove(_ share: ShareInfo) {
        run {
            try await ShareAPI.delete(share.id)
            try await self.reload()
        }
    }

    func createLink() {
        run {
            let s = try await ShareAPI.create(path: self.path, type: 3, with: nil, permissions: 1)
            try await self.reload()
            if let url = s.url { self.copy(url, key: s.id) }
        }
    }

    func savePassword(_ remove: Bool = false) {
        guard let link = passwordFor else { return }
        let pw = remove ? "" : passwordDraft
        passwordFor = nil
        passwordDraft = ""
        run {
            try await ShareAPI.update(link.id, ["password": pw])
            try await self.reload()
        }
    }

    func saveExpiry(_ date: Date?) {
        guard let link = expiryFor else { return }
        expiryFor = nil
        run {
            try await ShareAPI.update(link.id, ["expireDate": date.map(ShareAPI.day) ?? ""])
            try await self.reload()
        }
    }

    func copy(_ text: String?, key: String) {
        guard let text else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        copied = key
        Task {
            try? await Task.sleep(nanoseconds: 1_500_000_000)
            if self.copied == key { self.copied = nil }
        }
    }
}

/// A rounded group with an optional caption, like System Settings.
private struct Card<Content: View>: View {
    let title: String
    @ViewBuilder var content: Content
    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.subheadline.weight(.semibold)).foregroundStyle(.secondary).padding(.leading, 4)
            VStack(spacing: 0) { content }
                .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        }
    }
}

private struct Row<Content: View>: View {
    var divider = true
    @ViewBuilder var content: Content
    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) { content }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .frame(minHeight: 44)
            if divider { Divider().padding(.leading, 48) }
        }
    }
}

private struct Avatar: View {
    let label: String
    let type: Int
    private static let colors: [Color] = [.blue, .purple, .pink, .orange, .teal, .indigo, .green, .red]
    var body: some View {
        let c = Self.colors[label.unicodeScalars.reduce(0) { $0 + Int($1.value) } % Self.colors.count]
        ZStack {
            Circle().fill(type == 3 ? Color.accentColor.gradient : c.gradient)
            switch type {
            case 1: Image(systemName: "person.2.fill").font(.system(size: 11, weight: .semibold))
            case 3: Image(systemName: "link").font(.system(size: 12, weight: .semibold))
            case 4: Image(systemName: "envelope.fill").font(.system(size: 11, weight: .semibold))
            default: Text(String(label.prefix(1)).uppercased()).font(.system(size: 13, weight: .semibold))
            }
        }
        .foregroundStyle(.white)
        .frame(width: 26, height: 26)
    }
}

struct ShareView: View {
    @ObservedObject var m: ShareModel

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            header
            peopleCard
            linkCard
            footer
            if let e = m.error {
                Label(e, systemImage: "exclamationmark.triangle.fill").font(.caption).foregroundStyle(.red)
            }
        }
        .padding(.horizontal, 20)
        .padding(.top, 34)
        .padding(.bottom, 18)
        .frame(width: 440)
        .onAppear { m.load() }
        .onChange(of: m.query) { _, q in m.search(q) }
        .alert("Link Password", isPresented: Binding(get: { m.passwordFor != nil }, set: { if !$0 { m.passwordFor = nil } })) {
            SecureField("Password", text: $m.passwordDraft)
            Button("Save") { m.savePassword() }
            Button("Remove Password") { m.savePassword(true) }
            Button("Cancel", role: .cancel) { m.passwordFor = nil }
        } message: {
            Text("People need this password to open the link.")
        }
        .sheet(isPresented: Binding(get: { m.expiryFor != nil }, set: { if !$0 { m.expiryFor = nil } })) {
            VStack(alignment: .leading, spacing: 12) {
                Text("Link expires on").font(.headline)
                DatePicker("", selection: $m.expiryDraft, in: Date()..., displayedComponents: .date)
                    .datePickerStyle(.graphical)
                    .labelsHidden()
                HStack {
                    Button("No Expiration") { m.saveExpiry(nil) }
                    Spacer()
                    Button("Cancel") { m.expiryFor = nil }
                    Button("Save") { m.saveExpiry(m.expiryDraft) }.keyboardShortcut(.defaultAction)
                }
            }
            .padding(20)
            .frame(width: 320)
        }
    }

    private var header: some View {
        HStack(spacing: 12) {
            Image(systemName: m.isDir ? "folder.fill" : "doc.fill")
                .font(.system(size: 30))
                .foregroundStyle(m.isDir ? AnyShapeStyle(Color.accentColor.gradient) : AnyShapeStyle(.secondary))
            VStack(alignment: .leading, spacing: 2) {
                Text(m.name).font(.title3.weight(.semibold)).lineLimit(1).truncationMode(.middle)
                Text(m.summary).font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
            if m.busy { ProgressView().controlSize(.small) }
        }
    }

    private var peopleCard: some View {
        Card(title: "People") {
            Row(divider: !m.results.isEmpty || !m.people.isEmpty) {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary).frame(width: 26)
                TextField("Add people, groups or email", text: $m.query).textFieldStyle(.plain)
                if !m.query.isEmpty {
                    Button { m.query = "" } label: { Image(systemName: "xmark.circle.fill") }
                        .buttonStyle(.borderless).foregroundStyle(.tertiary)
                }
            }
            ForEach(m.results) { r in
                Row {
                    Avatar(label: r.label, type: r.type)
                    Text(r.label).lineLimit(1)
                    Spacer()
                    Button("Add") { m.add(r) }.buttonStyle(.borderedProminent).controlSize(.small)
                }
            }
            if m.people.isEmpty && m.results.isEmpty && m.query.isEmpty {
                EmptyView()
            }
            ForEach(Array(m.people.enumerated()), id: \.element.id) { i, s in
                Row(divider: i < m.people.count - 1) {
                    Avatar(label: s.label, type: s.type)
                    Text(s.label).lineLimit(1)
                    Spacer()
                    access(s, removeTitle: "Remove Access")
                }
            }
        }
    }

    private var linkCard: some View {
        Card(title: "Link") {
            if m.links.isEmpty {
                Row(divider: false) {
                    Avatar(label: "link", type: 3).opacity(0.5)
                    VStack(alignment: .leading, spacing: 1) {
                        Text("Anyone with the link")
                        Text("No link yet").font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Create Link") { m.createLink() }.controlSize(.small)
                }
            }
            ForEach(Array(m.links.enumerated()), id: \.element.id) { i, s in
                Row(divider: i < m.links.count - 1) {
                    Avatar(label: "link", type: 3)
                    VStack(alignment: .leading, spacing: 1) {
                        Text("Anyone with the link")
                        Text(linkDetail(s)).font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button(m.copied == s.id ? "Copied" : "Copy Link") { m.copy(s.url, key: s.id) }.controlSize(.small)
                    Menu {
                        Picker("", selection: Binding(get: { s.canEdit }, set: { m.setEdit(s, $0) })) {
                            Text("Can view").tag(false)
                            Text("Can edit").tag(true)
                        }
                        .pickerStyle(.inline)
                        .labelsHidden()
                        Divider()
                        Button("Password…") { m.passwordDraft = ""; m.passwordFor = s }
                        Button("Expiration…") { m.expiryFor = s }
                        Divider()
                        Button("Delete Link", role: .destructive) { m.remove(s) }
                    } label: {
                        Image(systemName: "ellipsis.circle")
                    }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .fixedSize()
                }
            }
        }
    }

    private var footer: some View {
        HStack {
            Button {
                m.copy(m.internalLink, key: "internal")
            } label: {
                Label(m.copied == "internal" ? "Copied" : "Copy Internal Link", systemImage: "link")
            }
            .buttonStyle(.borderless)
            .help("For people who already have access")
            Spacer()
            Button("Done") { NSApp.keyWindow?.close() }.keyboardShortcut(.defaultAction)
        }
    }

    private func access(_ s: ShareInfo, removeTitle: String) -> some View {
        Menu {
            Picker("", selection: Binding(get: { s.canEdit }, set: { m.setEdit(s, $0) })) {
                Text("Can view").tag(false)
                Text("Can edit").tag(true)
            }
            .pickerStyle(.inline)
            .labelsHidden()
            Divider()
            Button(removeTitle, role: .destructive) { m.remove(s) }
        } label: {
            Text(s.canEdit ? "Can edit" : "Can view").foregroundStyle(.secondary)
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
    }

    private func linkDetail(_ s: ShareInfo) -> String {
        var parts = [s.canEdit ? "Can edit" : "Can view"]
        if let e = s.expiration, !e.isEmpty { parts.append("Expires \(e.prefix(10))") }
        return parts.joined(separator: " · ")
    }
}
