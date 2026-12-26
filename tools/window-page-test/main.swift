// The shared page (windows/ui) in a real WKWebView without a window, with the app's own scheme, policy, messages and
// State (App/WindowPage, WindowMessage, WindowState). No server, no account, no files besides the page.
//   swiftc … (see mac.yml) && ./window-page-test windows/ui
import AppKit
import WebKit

@MainActor
func run(_ dir: URL) async -> Int32 {
    var bad: Int32 = 0
    func ok(_ c: Bool, _ what: String) { print((c ? "ok   " : "FAIL ") + what); if !c { bad += 1 } }
    func pause(_ s: Double) async { try? await Task.sleep(nanoseconds: UInt64(s * 1e9)) }
    ok(WindowPage.complete(dir), "the three files are there")

    var f = WindowFacts()
    f.user = "ann"; f.server = "cloud.example.com"; f.version = "1.2.3"; f.title = "Up to date"; f.subtitle = "Checked"
    f.reachable = true; f.lastPoll = Date().timeIntervalSince1970; f.connection = "Direct"
    f.blocked = ["*.tmp", "<img src=x onerror=window.pwned=1>"]
    f.history = [.init(at: f.lastPoll, kind: "create", name: "<b>bold</b>.txt", error: nil)]
    let state = WindowState.make(f)

    for (kind, wants) in [(WindowKind.panel, ["Up to date", "<b>bold</b>.txt", "Sync now", "Open folder"]),
                          (.settings, ["Blocked files", "ann on cloud.example.com", "Files at once", "Open at login"]),
                          (.signIn, ["You’re signed in"])] {
        var said: [FromPage] = [], refused = 0
        let ear = PageEar { m in MainActor.assumeIsolated {
            if let t = m.body as? String, let p = FromPage.parse(t) { said.append(p) } else { refused += 1 }
        } }
        let web = WindowPage.webView(size: NSSize(width: 880, height: 608), files: dir, ear: ear)
        func js(_ body: String) async -> Any? {
            do { return try await web.callAsyncJavaScript(body, arguments: [:], contentWorld: .page) }
            catch { print("     (JavaScript: \(error.localizedDescription))"); return nil }
        }
        func until(_ what: String, _ done: () async -> Bool) async {
            for _ in 0..<600 { if await done() { ok(true, "\(kind): \(what)"); return }; await pause(0.05) }
            ok(false, "\(kind): \(what)")
        }
        web.load(URLRequest(url: URL(string: WindowPage.address(kind))!))
        await until("the page starts and says it is ready") { said.contains(.ready) }
        guard said.contains(.ready) else { continue }
        WindowPage.post(["type": "state", "state": state], to: web)
        var show: [String: Any] = ["type": "show", "page": NSNull()]
        if kind == .settings { show["page"] = "general" }
        WindowPage.post(show, to: web)
        await until("it draws what it is told") { said.contains(.rendered) }
        let text = await js("return document.getElementById('app').textContent") as? String ?? ""
        for w in wants { ok(text.contains(w), "\(kind): shows “\(w)”") }
        ok(await js("return document.documentElement.classList.contains('mac')") as? Bool == true, "\(kind): in the Mac's look")
        ok(await js("return getComputedStyle(document.body).display === 'block' && getComputedStyle(document.body).overflow === 'hidden'") as? Bool == true,
           "\(kind): with its style sheet")
        // Locked down: no code from text, no network, no other page.
        _ = await js("const s = document.createElement('script'); try { s.textContent = 'window.pwned = 2' } catch {} document.body.append(s)")
        ok(await js("return window.pwned === undefined") as? Bool == true, "\(kind): inline code does not run")
        ok(await js("try { await fetch('https://example.com'); return 'open' } catch { return 'closed' }") as? String == "closed", "\(kind): no network")
        ok(refused == 0, "\(kind): no message was refused")
        if kind == .panel {
            _ = await js("[...document.querySelectorAll('button')].find(b => b.textContent === 'Sync now').click()")
            await until("a click sends its command") { said.contains { if case .command(_, .syncNow) = $0 { return true }; return false } }
        }
    }
    return bad
}

guard CommandLine.arguments.count == 2 else { print("usage: window-page-test <folder with index.html>"); exit(2) }
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
Task { @MainActor in
    let rc = await run(URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true))
    exit(rc == 0 ? 0 : 1)
}
// A page that hangs must not hang the build.
DispatchQueue.main.asyncAfter(deadline: .now() + 180) { print("FAIL the page test did not end in 180 s"); exit(1) }
app.run()
