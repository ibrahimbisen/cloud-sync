// Icon of the File Provider extension (shown next to the Finder right-click items): a simple blue outline cloud.
// Usage: swift tools/make-ext-icon.swift <out.png>
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "ext-icon.png"
let space = CGColorSpace(name: CGColorSpace.sRGB)!
let ctx = CGContext(data: nil, width: 1024, height: 1024, bitsPerComponent: 8, bytesPerRow: 0, space: space,
                    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
// Same cloud as the sidebar symbol, scaled to the canvas (y up).
let k: CGFloat = 9.6, ox: CGFloat = 40, oy: CGFloat = 250
func circle(_ cx: CGFloat, _ cy: CGFloat, _ r: CGFloat) -> CGRect {
    CGRect(x: ox + (cx - r) * k, y: oy + (cy - r) * k, width: 2 * r * k, height: 2 * r * k)
}
let cloud = CGMutablePath()
cloud.addRoundedRect(in: CGRect(x: ox + 27 * k, y: oy, width: 53 * k, height: 26 * k), cornerWidth: 1, cornerHeight: 1)
cloud.addEllipse(in: circle(27, 16, 16))
cloud.addEllipse(in: circle(53, 29, 23))
cloud.addEllipse(in: circle(80, 18.5, 18.5))
// outline = cloud minus a shrunken cloud
let blue = CGColor(srgbRed: 0.231, green: 0.510, blue: 0.965, alpha: 1)
ctx.addPath(cloud)
ctx.setFillColor(blue)
ctx.fillPath()
let t: CGFloat = 7.5   // stroke thickness in glyph units
let inner = CGMutablePath()
inner.addRect(CGRect(x: ox + 27 * k, y: oy + t * k, width: 53 * k, height: (26 - t) * k))
inner.addEllipse(in: circle(27, 16, 16 - t))
inner.addEllipse(in: circle(53, 29, 23 - t))
inner.addEllipse(in: circle(80, 18.5, 18.5 - t))
ctx.setBlendMode(.clear)
ctx.addPath(inner)
ctx.fillPath()
let img = ctx.makeImage()!
let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: out) as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(dest, img, nil)
CGImageDestinationFinalize(dest)
print("wrote \(out)")
