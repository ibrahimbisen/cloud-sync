// The bundled editor page (App/Resources/live-editor.html + .js) in a web view without a window, as the app's
// LiveWebPage drives it. Checks what LiveSession relies on and tools/meter-tests can't see (it has no web view):
//   • a page loaded as editable takes typing and reports it
//   • a page loaded again as read only (LiveSession.lock) keeps the doc and takes no typing
//   • "merge and serialize" in one call gives the merged doc
// No server, no account, no files besides the two bundled ones.
//   swiftc -swift-version 5 -o live-page-test tools/live-page-test/main.swift && ./live-page-test App/Resources
import AppKit
import WebKit

final class Messages: NSObject, WKScriptMessageHandler {
    var ready = false
    var saves = 0
    var errors: [String] = []
    func userContentController(_ u: WKUserContentController, didReceive m: WKScriptMessage) {
        guard let b = m.body as? [String: Any], let t = b["type"] as? String else { return }
        switch t {
        case "ready": ready = true
        case "save": saves += 1
        case "error": errors.append(b["message"] as? String ?? "?")
        default: break
        }
    }
}

@MainActor
func run(_ dir: URL) async -> Int32 {
    var bad: Int32 = 0
    func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
    let cfg = WKWebViewConfiguration()
    cfg.websiteDataStore = .nonPersistent()
    let msg = Messages()
    cfg.userContentController.add(msg, name: "live")
    let web = WKWebView(frame: NSRect(x: 0, y: 0, width: 900, height: 700), configuration: cfg)
    web.loadFileURL(dir.appendingPathComponent("live-editor.html"), allowingReadAccessTo: dir)
    func pause(_ s: Double) async { try? await Task.sleep(nanoseconds: UInt64(s * 1e9)) }
    func js(_ body: String, _ args: [String: Any] = [:]) async -> Any? {
        do { return try await web.callAsyncJavaScript(body, arguments: args, contentWorld: .page) }
        catch { print("     (JavaScript: \(error.localizedDescription))"); return nil }
    }
    func doc() async -> String { await js("return live.serialize()") as? String ?? "" }
    /// A keystroke, as far as a page can be sent one: the browser's own "insert text" into the focused editor.
    func type(_ t: String) async -> Bool {
        (await js("const e = document.querySelector('.ProseMirror'); e.focus(); return document.execCommand('insertText', false, t)",
                  ["t": t]) as? Bool) ?? false
    }
    var waited = 0.0
    while !msg.ready && waited < 30 { await pause(0.05); waited += 0.05 }
    ok(msg.ready, "the bundled page starts and says it is ready")
    guard msg.ready else { return 1 }

    // 1. An editable page.
    _ = await js("live.load(text, true, title)", ["text": "<p>hello</p>", "title": "T"])
    await pause(0.3)
    let start = await doc()
    ok(start.contains("id=\"cloudsync-live-state\"") && start.contains("hello"), "a loaded page gives a live doc file")
    let typed = await type("ABC")
    await pause(0.7)                                    // the page's own 300 ms before it reports
    let edited = await doc()
    ok(typed && edited.contains("ABC"), "an editable page takes typing")
    ok(msg.saves >= 1, "…and reports the change")

    // 2. The same doc loaded again as read only: what LiveSession.lock does when the file can no longer be saved.
    _ = await js("live.load(text, false, title)", ["text": edited, "title": "T"])
    await pause(0.3)
    let locked = await doc()
    ok(locked.contains("ABC") && locked.contains("hello"), "loaded again as read only, the doc is still all there")
    let saves = msg.saves
    let typed2 = await type("XYZ")
    await pause(0.7)
    let after = await doc()
    ok(!typed2 && !after.contains("XYZ") && after == locked, "a read-only page takes no typing")
    ok(msg.saves == saves, "…and reports no change")
    ok((await js("return document.documentElement.classList.contains('readonly')") as? Bool) == true, "…and is marked read only")

    // 3. Merge and serialize in one call (LiveWebPage.remote): a page without the edit gets it from the other copy.
    _ = await js("live.load(text, true, title)", ["text": start, "title": "T"])
    await pause(0.3)
    let merged = await js("live.remote(text); return live.serialize()", ["text": edited]) as? String
    ok(merged?.contains("ABC") == true && merged?.contains("hello") == true, "merging another copy returns the merged doc in the same call")
    ok(msg.saves == saves, "…and a merged change is not reported as typing")
    ok(msg.errors.isEmpty, "the page reported no error" + (msg.errors.isEmpty ? "" : ": " + msg.errors.joined(separator: "; ")))
    return bad
}

guard CommandLine.arguments.count == 2 else { print("usage: live-page-test <folder with live-editor.html>"); exit(2) }
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
Task { @MainActor in
    let rc = await run(URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true))
    exit(rc == 0 ? 0 : 1)
}
// A page that hangs must not hang the build.
DispatchQueue.main.asyncAfter(deadline: .now() + 120) { print("FAIL the page test did not end in 120 s"); exit(1) }
app.run()
