//! Where the windows go. Only numbers in here: real pixels, any number of monitors, any scaling.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
}

/// Space between the panel, the taskbar and the edge of the screen, as Windows 11 has it.
const GAP: f64 = 12.0;
pub const PANEL: (f64, f64) = (360.0, 484.0);

/// The tray panel: beside the taskbar, over the icon as far as the screen lets it.
/// `icon`: the tray icon. `monitor` and `work`: its monitor, with and without the taskbar. `scale`: display scaling,
/// `text`: the user's text size (both 1.0 for 100 percent).
pub fn panel(icon: Rect, monitor: Rect, work: Rect, scale: f64, text: f64) -> Rect {
    let gap = (GAP * scale).round() as i32;
    let w = ((PANEL.0 * scale * text).round() as i32).min(work.w - 2 * gap).max(1);
    let h = ((PANEL.1 * scale * text).round() as i32).min(work.h - 2 * gap).max(1);
    let (left, right) = (work.x + gap, work.right() - gap - w);
    let (top, bottom) = (work.y + gap, work.bottom() - gap - h);
    let mid_x = (icon.x + icon.w / 2 - w / 2).clamp(left, right.max(left));
    let mid_y = (icon.y + icon.h / 2 - h / 2).clamp(top, bottom.max(top));

    // The side of the taskbar. When it hides itself it takes no space: then the side that the icon is nearest to.
    let taken = [work.y - monitor.y, work.x - monitor.x, monitor.right() - work.right(), monitor.bottom() - work.bottom()];
    let near = [icon.y - monitor.y, icon.x - monitor.x, monitor.right() - icon.right(), monitor.bottom() - icon.bottom()];
    let hidden = taken.iter().all(|t| *t <= 2);
    let side = if hidden { (0..4).rev().min_by_key(|i| near[*i]) } else { (0..4).rev().max_by_key(|i| taken[*i]) };
    let (x, y) = match side {
        Some(0) => (mid_x, if hidden { (icon.bottom() + gap).clamp(top, bottom.max(top)) } else { top }),
        Some(1) => (if hidden { (icon.right() + gap).clamp(left, right.max(left)) } else { left }, mid_y),
        Some(2) => (if hidden { (icon.x - gap - w).clamp(left, right.max(left)) } else { right }, mid_y),
        _ => (mid_x, if hidden { (icon.y - gap - h).clamp(top, bottom.max(top)) } else { bottom }),
    };
    Rect { x, y, w, h }
}

/// A normal window of this size (real pixels) in the middle of the screen, never larger than it.
pub fn centered(work: Rect, w: i32, h: i32) -> Rect {
    let (w, h) = (w.min(work.w), h.min(work.h));
    Rect { x: work.x + (work.w - w) / 2, y: work.y + (work.h - h) / 2, w, h }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    fn inside(p: Rect, area: Rect) {
        assert!(p.x >= area.x && p.y >= area.y && p.right() <= area.right() && p.bottom() <= area.bottom(), "{p:?} is not inside {area:?}");
    }

    #[test]
    fn above_a_taskbar_at_the_bottom() {
        let p = panel(r(1850, 1040, 24, 40), r(0, 0, 1920, 1080), r(0, 0, 1920, 1032), 1.0, 1.0);
        assert_eq!(p, r(1548, 536, 360, 484)); // as far right as the gap allows
        let p = panel(r(1000, 1040, 24, 40), r(0, 0, 1920, 1080), r(0, 0, 1920, 1032), 1.0, 1.0);
        assert_eq!(p.x + p.w / 2, 1012); // over the icon
    }

    #[test]
    fn beside_a_taskbar_at_any_side() {
        let m = r(0, 0, 1920, 1080);
        assert_eq!(panel(r(1700, 8, 24, 24), m, r(0, 48, 1920, 1032), 1.0, 1.0).y, 60);
        assert_eq!(panel(r(12, 1000, 24, 24), m, r(62, 0, 1858, 1080), 1.0, 1.0), r(74, 584, 360, 484));
        assert_eq!(panel(r(1880, 1000, 24, 24), m, r(0, 0, 1858, 1080), 1.0, 1.0), r(1486, 584, 360, 484));
    }

    #[test]
    fn a_taskbar_that_hides_itself() {
        let m = r(0, 0, 1920, 1080);
        let p = panel(r(1700, 1036, 24, 40), m, m, 1.0, 1.0);
        assert_eq!(p.bottom(), 1024);
        let p = panel(r(1700, 6, 24, 40), m, m, 1.0, 1.0);
        assert_eq!(p.y, 58);
    }

    /// Second monitors have negative places and scalings of their own.
    #[test]
    fn inside_the_right_monitor_at_every_scaling() {
        let monitors = [r(0, 0, 1920, 1080), r(-2560, -200, 2560, 1440), r(1920, -1080, 3840, 2160), r(0, 1080, 1280, 720), r(-1080, 0, 1080, 1920)];
        for m in monitors {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0] {
                for text in [1.0, 1.5, 2.0, 2.25] {
                    let bar = (48.0 * scale) as i32;
                    for (work, icon) in [
                        (r(m.x, m.y, m.w, m.h - bar), r(m.right() - 200, m.bottom() - bar, 24, bar)),
                        (r(m.x, m.y + bar, m.w, m.h - bar), r(m.right() - 200, m.y, 24, bar)),
                        (r(m.x + bar, m.y, m.w - bar, m.h), r(m.x, m.bottom() - 150, bar, 24)),
                        (r(m.x, m.y, m.w - bar, m.h), r(m.right() - bar, m.bottom() - 150, bar, 24)),
                        (m, r(m.right() - 200, m.bottom() - bar, 24, bar)),
                    ] {
                        let p = panel(icon, m, work, scale, text);
                        inside(p, work);
                        let full = ((360.0 * scale * text).round() as i32, (484.0 * scale * text).round() as i32);
                        assert!(p.w <= full.0 && p.h <= full.1 && p.w > 200 && p.h > 200, "{p:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn windows_fit_the_screen() {
        let work = r(-1280, 0, 1280, 680);
        assert_eq!(centered(work, 880, 604), r(-1080, 38, 880, 604));
        assert_eq!(centered(work, 1760, 1208), work);
    }
}
