import SwiftUI

/// "Blocked Files…" editor. Every change is saved to blocklist.txt and applied right away.
struct BlocklistView: View {
    @State private var patterns: [String] = Blocklist.load()
    @State private var newPattern = ""
    @State private var selection: Set<String> = []
    @State private var problem: String?
    let onChange: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("These never sync. They stay on this Mac only.")
                .font(.callout)
            List(selection: $selection) {
                ForEach(patterns, id: \.self) { p in
                    Text(p).font(.system(.body, design: .monospaced))
                }
            }
            .frame(minHeight: 220)
            HStack {
                TextField("node_modules, *.mp4 or Projects/**/dist", text: $newPattern)
                    .onSubmit(add)
                Button("Add", action: add)
                    .disabled(newPattern.trimmingCharacters(in: .whitespaces).isEmpty)
                Button("Remove", action: remove)
                    .disabled(selection.isEmpty)
            }
            if let problem { Text(problem).font(.caption).foregroundStyle(.red) }
            Text("Name: node_modules · Extension: *.mp4 · Path: Projects/**/dist · End with / = folders only")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(16)
        .frame(width: PreferencesSize.width, height: 400)
    }

    private func add() {
        let p = newPattern.trimmingCharacters(in: .whitespaces)
        guard !p.isEmpty, !patterns.contains(p) else { return }
        // A pattern that matches every name (*, **, /*) would stop all syncing and hide every file on this Mac.
        if Blocklist.blocksEverything(p) {
            problem = "“\(p)” would block every file. Use a more specific name."
            return
        }
        problem = nil
        patterns.append(p)
        newPattern = ""
        save()
    }

    private func remove() {
        patterns.removeAll { selection.contains($0) }
        selection = []
        save()
    }

    private func save() {
        // The file is there but could not be read, so the list shown is not the user's: saving would replace it.
        guard Blocklist.read() != nil else {
            problem = "The block list file can't be read right now. Nothing was changed."
            patterns = Blocklist.load()
            return
        }
        do { try Blocklist.save(patterns); problem = nil }
        catch { problem = "The block list could not be saved: \(error.localizedDescription)" }
        onChange()
    }
}
