import Foundation

// MARK: - Live Docs: one open doc, without its window
//
// What an editor window does with the server: open, the 1 s change check, save with If-Match, merge on 412, and
// what happens when the file can no longer take the doc. No AppKit and no WebKit in here, so tools/meter-tests runs
// it against a server and a page that are plain values (App/LiveTests.swift).

/// The server calls a live doc needs (LiveAPI in the app).
protocol LiveServer {
    func get(_ path: String) async throws -> (Data, String)
    func put(_ path: String, _ data: Data, ifMatch: String?, createOnly: Bool) async throws -> String
    func head(_ path: String) async throws -> (etag: String, canEdit: Bool)
    func freePath(folder: String, base: String) async throws -> String
}

/// The editor page (live-editor.js in a web view).
@MainActor
protocol LivePage: AnyObject {
    /// Starts the page with this file text. An `editable` page takes typing, any other only shows the doc.
    func load(_ text: String, editable: Bool, title: String) async throws
    /// Merges another copy of the doc into the page and returns the page's doc after it, in one step.
    func remote(_ text: String) async throws -> String?
    func serialize() async throws -> String?
    func setStatus(_ s: String)
}

@MainActor
final class LiveSession {
    /// Server path of the .live file ("" until a conversion is saved).
    private(set) var path: String
    /// The doc got its path (a conversion) or another one (`saveAsNew`): the window's title, the list of docs.
    var onPath: ((String) -> Void)?
    private let server: LiveServer
    private let page: LivePage
    private var etag = ""
    private(set) var canEdit = true
    private var loaded = false
    private var saving = false
    private var dirty = false                   // local edits not yet on the server
    private var checking = false
    private var lastSaved: String?              // the doc as last loaded, merged or saved: the page differs = unsaved edits
    /// The file at `path` can no longer take this doc while the page holds edits: the next save makes a new doc of
    /// them (see `lost`).
    private var homeless: Lost?
    /// Nothing more is checked or saved: the page is read only for good (see `lock`).
    private(set) var ended = false
    /// The page (read only by now) holds edits that no place on the server took: closing the window loses them.
    private(set) var stranded = false
    private var note = ""                       // why this window is a new doc now: stays in the status line

    init(path: String, server: LiveServer, page: LivePage) {
        self.path = path
        self.server = server
        self.page = page
    }

    static func title(_ p: String) -> String {
        ((p as NSString).lastPathComponent as NSString).deletingPathExtension
    }

    // MARK: Open / convert

    func open() async {
        do {
            status("Loading…")
            let (d, tag) = try await server.get(path)
            etag = tag
            canEdit = (try? await server.head(path).canEdit) ?? true
            let text = LiveAppFile.decodeText(d)
            // A file that isn't a live doc (e.g. from a newer version) must never be overwritten from here.
            let known = text.isEmpty || LiveAppFile.isDoc(text)
            if !known { canEdit = false }
            try await page.load(text, editable: canEdit, title: Self.title(path))
            lastSaved = try? await page.serialize()
            status(!known ? "Unknown format — read only" : (canEdit ? "Live" : "Read only"))
            loaded = true
        } catch {
            status("Could not open: \(Self.describe(error))")
        }
    }

    /// Makes a live doc of the .html file at `src`, next to it (the .html stays).
    func convert(from src: String) async {
        do {
            status("Converting…")
            let (d, _) = try await server.get(src)
            try await create(html: LiveAppFile.decodeText(d), folder: parentPath(src), base: Self.title(src))
        } catch {
            status("Could not open: \(Self.describe(error))")
        }
    }

    /// Makes a live doc of HTML text, saved as `base` in `folder`.
    func convert(html: String, folder: String, base: String) async {
        do {
            status("Converting…")
            try await create(html: html, folder: folder, base: base)
        } catch {
            status("Could not open: \(Self.describe(error))")
        }
    }

    private func create(html: String, folder: String, base: String) async throws {
        try await page.load(html, editable: true, title: base)
        let target = try await server.freePath(folder: folder, base: base)
        guard let file = try await page.serialize() else { return }
        etag = try await server.put(target, Data(file.utf8), ifMatch: nil, createOnly: true)
        lastSaved = file
        path = target
        onPath?(target)
        status("Live — saved as \((target as NSString).lastPathComponent)")
        loaded = true
    }

    // MARK: Instant updates (the window asks every second while it is open)

    func check() async {
        guard loaded, !ended, !checking, !saving, !path.isEmpty else { return }
        checking = true
        defer { checking = false }
        if homeless != nil { await save(); return }         // the old file is not this doc's: nothing to ask about it
        do {
            let h = try await server.head(path)
            if h.etag != etag { try await pull() }
            if ended { return }
            if dirty { await save() }                       // retry edits made while offline
            else if canEdit { status("Live" + note) }
        } catch DAVError.notFound {
            await lost(.gone)
            if homeless != nil { await save() }
        } catch {
            status(offline(error))
        }
    }

    /// The status line after a call that got no answer. A window that was open over "Change Account…" is the old
    /// account's: its calls are refused for good (LiveAPI.Server), so "will sync" would not be true.
    private func offline(_ error: Error) -> String {
        if WebDAV.isOtherAccount(error) {
            return "Signed in to another account — this doc is not saved from here" + (dirty ? ". Copy what you need" : "")
        }
        return dirty ? "Offline — your changes are kept and will sync" : "Offline"
    }

    /// Fetch the server copy and merge it into the open doc.
    private func pull() async throws {
        let (d, tag) = try await server.get(path)
        let text = LiveAppFile.decodeText(d)
        // As when the doc is opened: a file that is no live doc (saved by a newer version, or replaced by another
        // kind of file on another device) is never written over from here. Until 4.5.17 its ETag was taken as the
        // doc's own, nothing was merged, and the next keystroke saved this window's doc over that file.
        guard text.isEmpty || LiveAppFile.isDoc(text) else { await lost(.replaced); return }
        let clean = !(await holdsEdits())
        let merged = try await page.remote(text)
        etag = tag
        // Nothing of ours was waiting: what the page holds now is what the server holds, not an edit to save.
        if clean, let merged { lastSaved = merged }
    }

    // MARK: The file is no longer this doc's

    private enum Lost { case gone, replaced, refused }

    /// The page holds edits the server does not have.
    private func holdsEdits() async -> Bool {
        if dirty { return true }
        guard canEdit, let now = try? await page.serialize() else { return false }
        return now != lastSaved
    }

    /// The file at `path` was deleted or moved, is another kind of file now, or the server refuses our save.
    /// Until 4.5.18 the window only said so in its status line and went on taking typing: that text, and edits not
    /// yet saved, went nowhere and were gone when the window closed. Now the page stops taking typing; edits it
    /// already holds are saved as a new doc first (both are kept, as everywhere else in Cloud Sync).
    private func lost(_ why: Lost) async {
        if await holdsEdits() {
            homeless = why
            dirty = true
            return
        }
        switch why {
        case .gone: await lock("This doc was moved or deleted on the server — read only", end: true)
        case .replaced: await lock("Replaced on the server by a file that is not a live doc — read only", end: true)
        case .refused: await lock("Read only — you can't edit this doc", end: false)   // still shows what others write
        }
    }

    /// The page becomes read only. It took typing until now, so it is started again with what it holds: that stays
    /// on screen to read and to copy, and nothing more goes into a doc that is not saved.
    private func lock(_ message: String, end: Bool) async {
        canEdit = false
        homeless = nil
        dirty = false
        if end { ended = true }
        if let text = try? await page.serialize() { try? await page.load(text, editable: false, title: Self.title(path)) }
        status(message)
    }

    /// Saves the page as a new doc: next to the old file or, when that folder is gone or takes no file from us, at
    /// the top of the account. The window goes on as that doc. Throws `forbidden` when no place takes it.
    private func saveAsNew(_ file: String, _ why: Lost) async throws {
        let base = Self.title(path), home = parentPath(path)
        for folder in home.isEmpty ? [home] : [home, ""] {
            do {
                let target = try await server.freePath(folder: folder, base: base)
                etag = try await server.put(target, Data(file.utf8), ifMatch: nil, createOnly: true)
                path = target
                homeless = nil
                canEdit = true
                let reason: String
                switch why {
                case .gone: reason = "the doc was moved or deleted on the server"
                case .replaced: reason = "another kind of file took its place on the server"
                case .refused: reason = "the server takes no changes to the old one"
                }
                note = " — saved as a new doc “\(Self.title(target))” in \(folder.isEmpty ? "the top folder" : folder): \(reason)"
                onPath?(target)
                status("Live" + note)
                return
            } catch DAVError.forbidden {
            } catch DAVError.notFound {                     // the folder is gone
            } catch DAVError.conflict {                     // …or went between the two calls
            }
        }
        throw DAVError.forbidden
    }

    // MARK: Save with merge on conflict

    /// The page says the doc changed (its own 300 ms after the last keystroke).
    func edited() {
        guard loaded, !ended, canEdit || homeless != nil else { return }
        dirty = true
        Task { await self.save() }
    }

    private func save() async {
        guard loaded, !ended, !saving, !path.isEmpty, canEdit || homeless != nil else { return }
        saving = true
        defer { saving = false }
        for _ in 0..<6 {
            dirty = false
            do {
                guard let file = try await page.serialize() else { return }
                if let why = homeless {
                    try await saveAsNew(file, why)
                } else {
                    etag = try await server.put(path, Data(file.utf8), ifMatch: etag, createOnly: false)
                    status("Saved")
                }
                lastSaved = file
                if !dirty { return }                        // more typing arrived during the upload → loop
            } catch DAVError.preconditionFailed {
                dirty = true
                if homeless != nil { continue }             // the free name was taken meanwhile: the next one
                // Someone saved first: merge their version, then retry.
                do { try await pull() } catch DAVError.notFound { await lost(.gone) } catch { break }
                if ended { return }
            } catch DAVError.forbidden {
                if homeless != nil {
                    stranded = true
                    await lock("Saving failed: no place on the server takes these changes. Copy what you need — read only", end: true)
                    return
                }
                await lost(.refused)
                if !canEdit { return }
            } catch {
                dirty = true
                status(offline(error))
                return
            }
        }
        if dirty { status("Retrying…") }
    }

    // MARK: Close

    /// Saves the doc as it is now, including typing still inside the editor's 300 ms save delay.
    func flush() async {
        guard loaded, !ended, !path.isEmpty, canEdit || homeless != nil else { return }
        if let t = try? await page.serialize(), t != lastSaved { dirty = true }
        var waited = 0
        while saving && waited < 50 { try? await Task.sleep(nanoseconds: 100_000_000); waited += 1 }
        if dirty { await save() }
    }

    /// After `flush`: the page holds edits that are not on the server (no connection, a save still going, or no
    /// place took them). Closing the window now loses them.
    var unsaved: Bool { stranded || (loaded && !ended && (dirty || saving)) }

    private func status(_ s: String) { page.setStatus(s) }

    private static func describe(_ e: Error) -> String { (e as? DAVError)?.description ?? e.localizedDescription }
}
