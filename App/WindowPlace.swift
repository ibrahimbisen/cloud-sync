import Foundation

/// Where the panel goes: below the menu-bar icon, inside of the screen. (Screen coordinates: y goes up.)
enum WindowPlace {
    static let gap: CGFloat = 6, margin: CGFloat = 8

    static func panel(under icon: NSRect, on screen: NSRect, size: NSSize) -> NSRect {
        let height = min(size.height, screen.height - gap - margin)
        let left = screen.minX + margin, right = screen.maxX - margin - size.width
        let x = max(left, min(right, icon.midX - size.width / 2))
        let top = min(icon.minY, screen.maxY) - gap
        return NSRect(x: x.rounded(), y: max(screen.minY + margin, top - height).rounded(), width: size.width, height: height)
    }
}
