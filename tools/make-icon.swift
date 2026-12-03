// Draws the Cloud Sync app icon (1024×1024 PNG): dark squircle with a simple white outline cloud,
// so it matches the menu bar icon. Finder also shows this icon next to the right-click actions.
// Usage: swift tools/make-icon.swift <out.png>
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let size = 1024
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "icon-1024.png"
let space = CGColorSpace(name: CGColorSpace.sRGB)!
let ctx = CGContext(data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0, space: space,
                    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!

func rgb(_ hex: UInt32, _ a: CGFloat = 1) -> CGColor {
    CGColor(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: a)
}

/// Superellipse ("squircle") like the macOS icon shape.
func squircle(_ r: CGRect, n: CGFloat = 5) -> CGPath {
    let p = CGMutablePath()
    let a = r.width / 2, b = r.height / 2, cx = r.midX, cy = r.midY
    for i in 0...720 {
        let t = CGFloat(i) / 720 * 2 * .pi
        let c = cos(t), s = sin(t)
        let x = cx + a * (c < 0 ? -1 : 1) * pow(abs(c), 2 / n)
        let y = cy + b * (s < 0 ? -1 : 1) * pow(abs(s), 2 / n)
        if i == 0 { p.move(to: CGPoint(x: x, y: y)) } else { p.addLine(to: CGPoint(x: x, y: y)) }
    }
    p.closeSubpath()
    return p
}

// 1. Dark squircle with drop shadow (Big Sur grid: 824 px shape centred on a 1024 canvas).
let shapeRect = CGRect(x: 100, y: 100, width: 824, height: 824)
let shape = squircle(shapeRect)
ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -10), blur: 28, color: rgb(0x000000, 0.30))
ctx.addPath(shape)
ctx.setFillColor(rgb(0x2A2A2D))
ctx.fillPath()
ctx.restoreGState()
ctx.saveGState()
ctx.addPath(shape)
ctx.clip()
let bg = CGGradient(colorsSpace: space, colors: [rgb(0x46464A), rgb(0x2A2A2D), rgb(0x1E1E20)] as CFArray,
                    locations: [0, 0.6, 1])!
ctx.drawLinearGradient(bg, start: CGPoint(x: 512, y: 924), end: CGPoint(x: 512, y: 100), options: [])
ctx.restoreGState()

// 2. Outline cloud (same shape as the sidebar symbol), even line width all round, in white.
let k: CGFloat = 5.9                      // glyph units → pixels
let ox = 512 - 54.75 * k, oy = 512 - 27 * k // glyph spans x 11…98.5, y 0…52
func circle(_ cx: CGFloat, _ cy: CGFloat, _ r: CGFloat) -> CGPath {
    CGPath(ellipseIn: CGRect(x: ox + (cx - r) * k, y: oy + (cy - r) * k, width: 2 * r * k, height: 2 * r * k),
           transform: nil)
}
let cloud = CGPath(rect: CGRect(x: ox + 27 * k, y: oy, width: 53 * k, height: 26 * k), transform: nil)
    .union(circle(27, 16, 16)).union(circle(53, 29, 23)).union(circle(80, 18.5, 18.5))
let line: CGFloat = 9 * k                 // line width in pixels
let band = cloud.copy(strokingWithWidth: 2 * line, lineCap: .round, lineJoin: .round, miterLimit: 10)
ctx.addPath(cloud.intersection(band))
ctx.setFillColor(rgb(0xFFFFFF))
ctx.fillPath()

// 3. Write PNG.
let image = ctx.makeImage()!
let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: out) as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(dest, image, nil)
CGImageDestinationFinalize(dest)
print("wrote \(out)")
