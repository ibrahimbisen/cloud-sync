// Draws the Finder status badges (1024 px PNG masters):
//   cloud   = blue cloud            "Cloud only"
//   partial = yellow circle         "Partly on this Mac"
//   local   = green check mark      "On this Mac"
//   pinned  = green circle          "Always on this Mac"
// Usage: swift tools/make-badges.swift <outdir>
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let outDir = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "."
let space = CGColorSpace(name: CGColorSpace.sRGB)!
func rgb(_ hex: UInt32, _ a: CGFloat = 1) -> CGColor {
    CGColor(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: a)
}
let green = rgb(0x30C252), white = rgb(0xFFFFFF)
let c = CGPoint(x: 512, y: 512)

// Badges are drawn tiny (~10 px) by Finder: bold shapes, full canvas, no background.
func badge(_ name: String, _ draw: (CGContext) -> Void) {
    let ctx = CGContext(data: nil, width: 1024, height: 1024, bitsPerComponent: 8, bytesPerRow: 0, space: space,
                        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    draw(ctx)
    let img = ctx.makeImage()!
    let url = URL(fileURLWithPath: outDir).appendingPathComponent("\(name).png")
    let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(dest, img, nil)
    CGImageDestinationFinalize(dest)
}

func disc(_ ctx: CGContext) {
    ctx.setFillColor(green)
    ctx.fillEllipse(in: CGRect(x: 12, y: 12, width: 1000, height: 1000))
}

func stroke(_ ctx: CGContext, _ points: [CGPoint], width: CGFloat) {
    ctx.setStrokeColor(white)
    ctx.setLineWidth(width)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    ctx.addLines(between: points)
    ctx.strokePath()
}

// On this Mac: green check mark
badge("local") { ctx in
    ctx.setStrokeColor(green)
    ctx.setLineWidth(190)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    ctx.addLines(between: [CGPoint(x: 140, y: 540), CGPoint(x: 400, y: 260), CGPoint(x: 890, y: 790)])
    ctx.strokePath()
}

// Always on this Mac: solid green circle
badge("pinned") { ctx in
    disc(ctx)
}

// Partly on this Mac: solid yellow circle
badge("partial") { ctx in
    ctx.setFillColor(rgb(0xFFC60A))
    ctx.fillEllipse(in: CGRect(x: 12, y: 12, width: 1000, height: 1000))
}

// Cloud only: cloud
badge("cloud") { ctx in
    let cloud = CGMutablePath()
    cloud.addRoundedRect(in: CGRect(x: 40, y: 190, width: 944, height: 330), cornerWidth: 165, cornerHeight: 165)
    cloud.addEllipse(in: CGRect(x: 270 - 205, y: 420 - 205, width: 410, height: 410))
    cloud.addEllipse(in: CGRect(x: 560 - 290, y: 560 - 290, width: 580, height: 580))
    cloud.addEllipse(in: CGRect(x: 800 - 185, y: 400 - 185, width: 370, height: 370))
    ctx.addPath(cloud)
    ctx.setFillColor(rgb(0x5AA9FF))
    ctx.fillPath()
}
print("badges written to \(outDir)")
