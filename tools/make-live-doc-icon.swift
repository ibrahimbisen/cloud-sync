// Draws the Finder icon for .live files: a white page with the orange Live Docs bolt.
// Usage: swift tools/make-live-doc-icon.swift <out.iconset>
import AppKit

let out = URL(fileURLWithPath: CommandLine.arguments[1])
try? FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)

func draw(_ px: Int) -> NSBitmapImageRep {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8, samplesPerPixel: 4,
                               hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let s = CGFloat(px) / 1024
    // page with folded corner
    let page = NSRect(x: 180 * s, y: 70 * s, width: 664 * s, height: 884 * s)
    let fold = 170 * s
    let p = NSBezierPath()
    p.move(to: NSPoint(x: page.minX, y: page.minY))
    p.line(to: NSPoint(x: page.maxX, y: page.minY))
    p.line(to: NSPoint(x: page.maxX, y: page.maxY - fold))
    p.line(to: NSPoint(x: page.maxX - fold, y: page.maxY))
    p.line(to: NSPoint(x: page.minX, y: page.maxY))
    p.close()
    let shadow = NSShadow(); shadow.shadowBlurRadius = 18 * s; shadow.shadowOffset = NSSize(width: 0, height: -6 * s)
    shadow.shadowColor = NSColor.black.withAlphaComponent(0.3)
    NSGraphicsContext.saveGraphicsState(); shadow.set(); NSColor.white.setFill(); p.fill(); NSGraphicsContext.restoreGraphicsState()
    NSColor(white: 0.82, alpha: 1).setStroke(); p.lineWidth = 4 * s; p.stroke()
    let f = NSBezierPath()
    f.move(to: NSPoint(x: page.maxX - fold, y: page.maxY)); f.line(to: NSPoint(x: page.maxX - fold, y: page.maxY - fold))
    f.line(to: NSPoint(x: page.maxX, y: page.maxY - fold)); f.close()
    NSColor(white: 0.9, alpha: 1).setFill(); f.fill(); f.stroke()
    // orange disc + white bolt (same symbol as the app's Live Docs list)
    let d = NSRect(x: 512 * s - 230 * s, y: 330 * s, width: 460 * s, height: 460 * s)
    NSColor.systemOrange.setFill(); NSBezierPath(ovalIn: d).fill()
    let cfg = NSImage.SymbolConfiguration(pointSize: 300 * s, weight: .bold).applying(.init(paletteColors: [.white]))
    if let sym = NSImage(systemSymbolName: "bolt.horizontal.fill", accessibilityDescription: nil)?.withSymbolConfiguration(cfg) {
        let sz = sym.size
        sym.draw(in: NSRect(x: d.midX - sz.width / 2, y: d.midY - sz.height / 2, width: sz.width, height: sz.height))
    }
    // "LIVE" label
    let attrs: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 110 * s, weight: .heavy),
                                                .foregroundColor: NSColor.systemOrange]
    let t = NSAttributedString(string: "LIVE", attributes: attrs)
    t.draw(at: NSPoint(x: 512 * s - t.size().width / 2, y: 140 * s))
    NSGraphicsContext.restoreGraphicsState()
    return rep
}

for (name, px) in [("16x16", 16), ("16x16@2x", 32), ("32x32", 32), ("32x32@2x", 64), ("128x128", 128), ("128x128@2x", 256),
                   ("256x256", 256), ("256x256@2x", 512), ("512x512", 512), ("512x512@2x", 1024)] {
    try! draw(px).representation(using: .png, properties: [:])!.write(to: out.appendingPathComponent("icon_\(name).png"))
}
