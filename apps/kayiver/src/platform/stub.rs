//! Placeholder backend for platforms without an implementation yet
//! (Linux is planned — see docs/ROADMAP.md).

use std::sync::Arc;

use anyhow::{bail, Result};
use kayiver_core::proto::{MouseButton, Rect};
use tokio::sync::mpsc::UnboundedSender;

use crate::engine::Captured;
use crate::platform::CaptureCtl;

pub fn desktop_bounds() -> Rect {
    Rect { x: 0, y: 0, w: 1920, h: 1080 }
}

pub fn apply_arrangement(_desired: &[Rect]) -> Result<bool> {
    Ok(false)
}

/// Windows-only: rescuing windows off a hidden monitor is a Win32 window
/// manager job. Elsewhere the OS keeps its own arrangement, so nothing to do.
pub fn rescue_windows_off(_blocked: &[Rect]) -> usize {
    0
}

pub fn monitors() -> Vec<Rect> {
    vec![desktop_bounds()]
}

pub fn displays() -> Vec<(u32, String, Option<u16>)> {
    vec![]
}

pub fn set_display_enabled(_index: u32, _expect: Option<Rect>, _enabled: bool) -> anyhow::Result<()> {
    anyhow::bail!("display enable/disable not supported on this platform")
}

pub fn display_disabled(_index: u32) -> Option<bool> {
    None
}

pub fn init() {}

pub fn ensure_permissions() -> Result<()> {
    Ok(())
}

pub fn doctor_permissions() {
    println!("  platform    : unsupported (input capture/injection unavailable)");
}

pub fn start_capture(_ctl: Arc<CaptureCtl>, _tx: UnboundedSender<Captured>) -> Result<()> {
    bail!("input capture is not implemented on this platform")
}

pub fn set_forwarding_visuals(_on: bool) -> bool {true}

pub fn warp_cursor(_x: i32, _y: i32) {}
pub fn warp_cursor_settled(_x: i32, _y: i32) {}

#[allow(dead_code)]
pub fn cursor_pos() -> (i32, i32) {
    (0, 0)
}

pub struct Injector;

impl Injector {
    pub fn new() -> Result<Self> {
        bail!("input injection is not implemented on this platform")
    }
    // Buttons use the current native cursor on this backend.
    pub fn rebase_position(&mut self, _x: i32, _y: i32) {}
    pub fn mouse_to(&mut self, _x: i32, _y: i32, _dx: i32, _dy: i32) -> bool {false}
    pub fn button(&mut self, _b: MouseButton, _pressed: bool) {}
    pub fn wheel(&mut self, _dx: i32, _dy: i32) {}
    pub fn key(&mut self, _hid: u16, _pressed: bool) {}
    pub fn release_all(&mut self) {}
}

pub fn get_clipboard() -> Option<String> { None }
pub fn set_clipboard(_text: &str) {}
pub fn drag_url() -> Option<String> { None }
pub fn open_url(_url: &str) {}
pub fn reveal_path(_path: &str) {}
pub fn get_clipboard_file() -> Option<String> { None }
pub fn get_clipboard_files() -> Vec<String> { Vec::new() }

pub fn clipboard_seq() -> u64 { 0 }
