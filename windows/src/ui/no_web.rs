//! Builds without the WebView2 loader: no windows. The tray shows its full menu.

use super::Kind;
use windows::Win32::Foundation::RECT;

pub fn available() -> bool {
    false
}
pub fn open(_: Kind, _: Option<&str>, _: Option<RECT>) -> bool {
    false
}
pub fn hide(_: Kind) {}
pub fn just_hidden(_: Kind) -> bool {
    false
}
pub fn tick(_: &str) -> bool {
    false
}
pub fn in_use() -> (bool, bool) {
    (false, false)
}
pub fn shutdown() {}
