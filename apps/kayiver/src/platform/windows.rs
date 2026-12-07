//! Windows backend.
//!
//! Capture: WH_MOUSE_LL / WH_KEYBOARD_LL hooks on a dedicated thread with a
//! message pump. While forwarding, hook procs return 1 to swallow events, so
//! the physical cursor never moves; each blocked WM_MOUSEMOVE still reports
//! the *proposed* position, and the delta against the parked position is the
//! raw motion we forward. The cursor is parked a safe inset away from the
//! portal edge so proposed positions are never clamped by the screen bounds.
//!
//! Injection: relative SendInput deltas (so raw-input games see real motion)
//! pinned to the exact position with SetCursorPos, and VK+scancode pairs for
//! keys. A windowless injection worker follows the input desktop before every
//! event, including stationary clicks and keys on UAC prompts.

#![allow(clippy::missing_safety_doc)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use kayiver_core::proto::{InputEvent, MouseButton, Rect};
use tokio::sync::mpsc::UnboundedSender;

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetCursorPos, GetMessageW, GetSystemMetrics, PostMessageW,
    SetCursorPos, SetWindowsHookExW, HWND_BROADCAST, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    SC_MONITORPOWER, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use crate::engine::Captured;
use crate::keymap;
use crate::platform::CaptureCtl;

const LLMHF_INJECTED: u32 = 0x1;
const LLKHF_INJECTED: u32 = 0x10;
/// Park the cursor this far inside the portal edge while forwarding, so
/// proposed positions in the hook are never clamped by the desktop bounds.

pub fn desktop_bounds() -> Rect {
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

// --------------------------------------------------------------- DDC/CI ----

/// Enumerate physical monitors and read each one's current input source
/// (VCP 0x60). Index is a stable 0-based order across the call.
pub fn displays() -> Vec<(u32, String, Option<u16>)> {
    with_physical_monitors(|mons| {
        use windows::Win32::Devices::Display::GetVCPFeatureAndVCPFeatureReply;
        let mut out = Vec::new();
        for (i, pm) in mons.iter().enumerate() {
            // PHYSICAL_MONITOR is packed; copy the name array out unaligned.
            let desc: [u16; 128] = unsafe { std::ptr::addr_of!(pm.szPhysicalMonitorDescription).read_unaligned() };
            let name = String::from_utf16_lossy(&desc)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            let mut cur: u32 = 0;
            let mut max: u32 = 0;
            let ok = unsafe { GetVCPFeatureAndVCPFeatureReply(pm.hPhysicalMonitor, 0x60, None, &mut cur, Some(&mut max)) };
            out.push((i as u32, name, if ok != 0 { Some(cur as u16) } else { None }));
        }
        out
    })
    .unwrap_or_default()
}

/// Run `f` with the list of physical monitors, cleaning them up after.
fn with_physical_monitors<T>(f: impl FnOnce(&[windows::Win32::Devices::Display::PHYSICAL_MONITOR]) -> T) -> Option<T> {
    use windows::Win32::Devices::Display::{
        DestroyPhysicalMonitors, GetNumberOfPhysicalMonitorsFromHMONITOR,
        GetPhysicalMonitorsFromHMONITOR, PHYSICAL_MONITOR,
    };
    use windows::core::BOOL;
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

    unsafe extern "system" fn cb(m: HMONITOR, _dc: HDC, _rc: *mut RECT, out: LPARAM) -> BOOL {
        (*(out.0 as *mut Vec<HMONITOR>)).push(m);
        BOOL(1)
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut handles as *mut _ as isize));
    }
    let mut all: Vec<PHYSICAL_MONITOR> = Vec::new();
    for h in handles {
        let mut n: u32 = 0;
        if unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(h, &mut n) }.is_err() || n == 0 {
            continue;
        }
        let mut v = vec![PHYSICAL_MONITOR::default(); n as usize];
        if unsafe { GetPhysicalMonitorsFromHMONITOR(h, &mut v) }.is_ok() {
            all.extend(v);
        }
    }
    if all.is_empty() {
        return None;
    }
    let result = f(&all);
    unsafe {
        let _ = DestroyPhysicalMonitors(&all);
    }
    Some(result)
}

// -------------------------------------------- display attach / detach ----
// "Disabling" a display detaches it from the desktop (ChangeDisplaySettingsExW
// with a zero mode), so the cursor can no longer wander onto a panel that is
// physically showing the other machine. The previous mode is saved to a file
// next to config.toml, because enable/disable typically run in different
// processes.

const DD_ATTACHED_TO_DESKTOP: u32 = 0x0000_0001;
const DD_MIRRORING_DRIVER: u32 = 0x0000_0008;

/// All display adapters (`\\.\DISPLAYn`) with their state flags, in
/// enumeration order. Mirroring pseudo-devices are filtered out.
fn display_devices() -> Vec<(String, u32)> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};
    let mut out = Vec::new();
    let mut i = 0u32;
    loop {
        let mut dd = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) };
        if !ok.as_bool() {
            break;
        }
        i += 1;
        if dd.StateFlags.0 & DD_MIRRORING_DRIVER != 0 {
            continue;
        }
        let name = String::from_utf16_lossy(&dd.DeviceName)
            .trim_end_matches('\0')
            .to_string();
        out.push((name, dd.StateFlags.0));
    }
    out
}

fn state_path(device: &str) -> std::path::PathBuf {
    let safe: String = device.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    kayiver_core::config::Config::path().with_file_name(format!("display_state_{safe}.json"))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Detach (enabled=false) or re-attach (enabled=true) a display. `index` is
/// the 0-based position among *attached* displays for disable (matches
/// `kayiver display list` order); for enable, the saved state file identifies
/// the device (index is used as a tie-breaker when several are saved).
pub fn set_display_enabled(index: u32, expect: Option<Rect>, enabled: bool) -> Result<()> {
    if enabled {
        enable_display(index)
    } else {
        disable_display(index, expect)
    }
}

fn disable_display(index: u32, expect: Option<Rect>) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_NORESET, CDS_TYPE,
        CDS_UPDATEREGISTRY, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT, DM_PELSWIDTH,
        DM_POSITION, ENUM_CURRENT_SETTINGS,
    };

    // Same ordering as `monitors()` so the editor's index and this index refer
    // to the exact same physical display.
    let attached = attached_displays();
    anyhow::ensure!(attached.len() > 1, "refusing to detach the only attached display");
    let (name, rect) = attached
        .get(index as usize)
        .ok_or_else(|| anyhow::anyhow!("display index {index} out of range (attached: {})", attached.len()))?;
    // Safety: never detach a monitor that isn't the one we mean.
    if let Some(exp) = expect.filter(|e| e.w != 0 && e.h != 0) {
        anyhow::ensure!(
            kayiver_core::proto::rects_match(*rect, exp),
            "safety: display {index} is {rect:?}, expected shared panel {exp:?} — refusing to detach the wrong monitor"
        );
    }
    let name = name.clone();
    let wname = to_wide(&name);

    // Remember the current mode so enable can restore it exactly.
    let mut cur = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let ok = unsafe { EnumDisplaySettingsW(PCWSTR(wname.as_ptr()), ENUM_CURRENT_SETTINGS, &mut cur) };
    anyhow::ensure!(ok.as_bool(), "EnumDisplaySettings failed for {name}");
    let pos = unsafe { cur.Anonymous1.Anonymous2.dmPosition };
    let saved = serde_json::json!({
        "device": name, "index": index,
        "x": pos.x, "y": pos.y,
        "w": cur.dmPelsWidth, "h": cur.dmPelsHeight,
        "bpp": cur.dmBitsPerPel, "freq": cur.dmDisplayFrequency,
    });
    std::fs::write(state_path(&name), saved.to_string())?;

    // A zero-size mode with position+size fields set means "detach".
    let mut detach = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    detach.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;
    unsafe {
        let r = ChangeDisplaySettingsExW(
            PCWSTR(wname.as_ptr()),
            Some(&detach),
            None,
            CDS_UPDATEREGISTRY | CDS_NORESET,
            None,
        );
        anyhow::ensure!(r == DISP_CHANGE_SUCCESSFUL, "detach {name} failed: {r:?}");
        // Apply the whole pending topology change at once.
        let r = ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
        anyhow::ensure!(r == DISP_CHANGE_SUCCESSFUL, "applying topology failed: {r:?}");
    }
    Ok(())
}

fn enable_display(index: u32) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_NORESET, CDS_TYPE,
        CDS_UPDATEREGISTRY, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL,
        DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION,
        ENUM_DISPLAY_SETTINGS_MODE,
    };

    // Candidates: detached devices, preferring ones we detached ourselves
    // (state file present), tie-broken by the saved index.
    let devices = display_devices();
    let detached: Vec<&(String, u32)> =
        devices.iter().filter(|(_, f)| f & DD_ATTACHED_TO_DESKTOP == 0).collect();
    anyhow::ensure!(!detached.is_empty(), "no detached display to enable");

    let mut chosen: Option<(&str, Option<serde_json::Value>)> = None;
    for (name, _) in &detached {
        if let Ok(text) = std::fs::read_to_string(state_path(name)) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                let saved_idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(u64::MAX);
                if saved_idx == index as u64 || chosen.is_none() {
                    chosen = Some((name, Some(v)));
                }
            }
        }
    }
    let (name, saved) = match chosen {
        Some(c) => c,
        // No state file (detached by other means): take the index-th detached.
        None => (
            detached
                .get(index as usize)
                .map(|(n, _)| n.as_str())
                .unwrap_or(detached[0].0.as_str()),
            None,
        ),
    };
    let wname = to_wide(name);

    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    if let Some(v) = &saved {
        dm.dmPelsWidth = v["w"].as_u64().unwrap_or(0) as u32;
        dm.dmPelsHeight = v["h"].as_u64().unwrap_or(0) as u32;
        dm.dmBitsPerPel = v["bpp"].as_u64().unwrap_or(32) as u32;
        dm.dmDisplayFrequency = v["freq"].as_u64().unwrap_or(60) as u32;
        dm.Anonymous1.Anonymous2.dmPosition.x = v["x"].as_i64().unwrap_or(0) as i32;
        dm.Anonymous1.Anonymous2.dmPosition.y = v["y"].as_i64().unwrap_or(0) as i32;
    }
    if dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
        // No usable saved mode: pick the device's best supported mode and
        // place it to the right of the current desktop.
        let mut best = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let mut i = 0u32;
        loop {
            let mut m = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            let ok = unsafe {
                EnumDisplaySettingsW(PCWSTR(wname.as_ptr()), ENUM_DISPLAY_SETTINGS_MODE(i), &mut m)
            };
            if !ok.as_bool() {
                break;
            }
            i += 1;
            if (m.dmPelsWidth, m.dmPelsHeight, m.dmDisplayFrequency)
                > (best.dmPelsWidth, best.dmPelsHeight, best.dmDisplayFrequency)
            {
                best = m;
            }
        }
        anyhow::ensure!(best.dmPelsWidth > 0, "no display mode found for {name}");
        let b = desktop_bounds();
        dm.dmPelsWidth = best.dmPelsWidth;
        dm.dmPelsHeight = best.dmPelsHeight;
        dm.dmBitsPerPel = if best.dmBitsPerPel > 0 { best.dmBitsPerPel } else { 32 };
        dm.dmDisplayFrequency = best.dmDisplayFrequency;
        dm.Anonymous1.Anonymous2.dmPosition.x = b.right();
        dm.Anonymous1.Anonymous2.dmPosition.y = 0;
    }
    dm.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;

    unsafe {
        let mut r = ChangeDisplaySettingsExW(
            PCWSTR(wname.as_ptr()),
            Some(&dm),
            None,
            CDS_UPDATEREGISTRY | CDS_NORESET,
            None,
        );
        if r != DISP_CHANGE_SUCCESSFUL {
            // Windows may have rearranged the remaining displays over the
            // saved position; retry to the right of the current desktop.
            let b = desktop_bounds();
            dm.Anonymous1.Anonymous2.dmPosition.x = b.right();
            dm.Anonymous1.Anonymous2.dmPosition.y = 0;
            r = ChangeDisplaySettingsExW(
                PCWSTR(wname.as_ptr()),
                Some(&dm),
                None,
                CDS_UPDATEREGISTRY | CDS_NORESET,
                None,
            );
        }
        anyhow::ensure!(r == DISP_CHANGE_SUCCESSFUL, "attach {name} failed: {r:?}");
        let r = ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
        anyhow::ensure!(r == DISP_CHANGE_SUCCESSFUL, "applying topology failed: {r:?}");
    }
    let _ = std::fs::remove_file(state_path(name));
    Ok(())
}

/// Is the shared display currently detached by us? Windows can't easily map a
/// detached device back to its old attached index, so this reports true when
/// any kayiver-saved detach state exists. None is never returned here.
pub fn display_disabled(_index: u32) -> Option<bool> {
    let devices = display_devices();
    Some(devices.iter().any(|(name, flags)| {
        flags & DD_ATTACHED_TO_DESKTOP == 0 && state_path(name).exists()
    }))
}

/// Attached displays as (device name, rect) in `EnumDisplayDevices` order —
/// the SAME order `disable_display` indexes into. `monitors()` is built from
/// this so an index means the exact same physical display in the editor and in
/// detach/attach (otherwise the wrong monitor gets turned off).
/// Move attached displays to `desired` (see `layout::arranged`). Returns
/// Ok(true) when the topology was changed. Positions are set per device with
/// CDS_NORESET and committed in one apply, the same dance as detach/enable.
pub fn apply_arrangement(desired: &[Rect]) -> Result<bool> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::POINTL;
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY,
        DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_POSITION, ENUM_CURRENT_SETTINGS,
    };
    let attached = attached_displays();
    let current: Vec<Rect> = attached.iter().map(|(_, r)| *r).collect();
    let Some(target) = kayiver_core::layout::arranged(&current, desired) else {
        return Ok(false);
    };
    for ((name, cur), want) in attached.iter().zip(&target) {
        if cur.x == want.x && cur.y == want.y {
            continue;
        }
        let wname = to_wide(name);
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let ok = unsafe { EnumDisplaySettingsW(PCWSTR(wname.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) };
        anyhow::ensure!(ok.as_bool(), "EnumDisplaySettings failed for {name}");
        dm.Anonymous1.Anonymous2.dmPosition = POINTL { x: want.x, y: want.y };
        dm.dmFields = dm.dmFields | DM_POSITION;
        let r = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(wname.as_ptr()), Some(&dm), None, CDS_UPDATEREGISTRY | CDS_NORESET, None)
        };
        anyhow::ensure!(r == DISP_CHANGE_SUCCESSFUL, "moving {name} to ({},{}) failed: {r:?}", want.x, want.y);
    }
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    anyhow::ensure!(r == DISP_CHANGE_SUCCESSFUL, "applying arrangement failed: {r:?}");
    Ok(true)
}

fn attached_displays() -> Vec<(String, Rect)> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
    let mut out = Vec::new();
    for (name, flags) in display_devices() {
        if flags & DD_ATTACHED_TO_DESKTOP == 0 {
            continue;
        }
        let wname = to_wide(&name);
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let ok = unsafe { EnumDisplaySettingsW(PCWSTR(wname.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) };
        if ok.as_bool() {
            let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
            out.push((name, Rect { x: pos.x, y: pos.y, w: dm.dmPelsWidth as i32, h: dm.dmPelsHeight as i32 }));
        }
    }
    out
}

/// Monitor interface path survives display-order/primary changes; adapters do not.
pub fn identified_monitors() -> Vec<(Option<String>,Rect)> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW,DISPLAY_DEVICEW};
    attached_displays().into_iter().map(|(name,r)| {
        let wide=to_wide(&name);
        let mut device=DISPLAY_DEVICEW {cb:std::mem::size_of::<DISPLAY_DEVICEW>() as u32,..Default::default()};
        let ok=unsafe {EnumDisplayDevicesW(PCWSTR(wide.as_ptr()),0,&mut device,1)};
        let id=String::from_utf16_lossy(&device.DeviceID).trim_end_matches('\0').to_string();
        (if ok.as_bool() && !id.is_empty() {Some(id)}else{None},r)
    }).collect()
}

/// Every physical display, in virtual-screen coordinates, in the same order as
/// `disable_display` uses (so the shared-monitor index is consistent).
pub fn monitors() -> Vec<Rect> {
    let list: Vec<Rect> = attached_displays().into_iter().map(|(_, r)| r).collect();
    if list.is_empty() {
        vec![desktop_bounds()]
    } else {
        list
    }
}

pub fn monitor_details() -> Vec<kayiver_core::proto::MonitorDetails> {
    let active = active_display_paths();
    attached_displays().into_iter().map(|(adapter, rect)| {
        let mut matches = active.iter().filter(|path| path.adapter.eq_ignore_ascii_case(&adapter));
        let path = matches.next().filter(|_| matches.next().is_none());
        kayiver_core::proto::MonitorDetails {
            rect,
            name: path.and_then(|path| path.name.clone()),
            pixel_size: Some((rect.w as u32, rect.h as u32)),
            refresh_hz: path.and_then(|path| path.refresh_hz),
        }
    }).collect()
}

struct DisplayPath {
    adapter: String,
    internal: bool,
    name: Option<String>,
    refresh_hz: Option<f64>,
}

fn active_display_paths() -> Vec<DisplayPath> {
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };

    let mut result = Vec::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if !GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_ok() {
            return result;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if !QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_ok() {
            return result;
        }
        for path in paths.into_iter().take(np as usize) {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 { continue; }
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            let name = (DisplayConfigGetDeviceInfo(&mut target.header) == 0)
                .then(|| String::from_utf16_lossy(&target.monitorFriendlyDeviceName).trim_end_matches(char::from(0)).to_owned())
                .filter(|name| !name.is_empty());
            let tech = path.targetInfo.outputTechnology;
            let refresh = path.targetInfo.refreshRate;
            result.push(DisplayPath {
                adapter: String::from_utf16_lossy(&source.viewGdiDeviceName).trim_end_matches(char::from(0)).to_owned(),
                internal: tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                    || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                    || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
                name,
                refresh_hz: (refresh.Denominator > 0 && refresh.Numerator > 0)
                    .then(|| f64::from(refresh.Numerator) / f64::from(refresh.Denominator)),
            });
        }
    }
    result
}

/// Built-in (laptop) panel flags in the same order as `monitors()`.
pub fn builtin_flags() -> Vec<bool> {
    let active = active_display_paths();
    let attached = attached_displays();
    if attached.is_empty() { return vec![false]; }
    attached.iter().map(|(adapter, _)| {
        active.iter().any(|path| path.internal && path.adapter.eq_ignore_ascii_case(adapter))
    }).collect()
}

/// Make the process per-monitor DPI aware, so `GetSystemMetrics`,
/// `EnumDisplayMonitors` and `SendInput` all speak the same (physical) pixel
/// coordinates. Without this, on a scaled display (125/150/175%) the geometry
/// we read and the coordinates SendInput expects disagree, and the injected
/// cursor lands in the wrong place. Must run before any geometry is read.
pub fn init() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // The launcher places the engine/editor on winsta0\default. Only the
    // windowless injection worker follows the input desktop. Binding this
    // GUI thread to Winlogon during UAC would strand browser/notice windows.
    super::quickshare_windows::init();
}

/// Move every app window that is stranded on `blocked` — this machine's copy
/// of the shared panel while the panel is showing the OTHER machine — onto a
/// monitor that is actually visible here. Without this a window that opens
/// (or was left) there is invisible and unreachable: the cursor cannot even
/// go get it, because the whole point of the block is that the cursor skips
/// that rect. Returns how many windows were rescued.
pub fn rescue_windows_off(blocked: &[Rect]) -> usize {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, IsIconic,
        IsWindowVisible, IsZoomed, SetWindowPos, ShowWindow, GWL_EXSTYLE, SWP_NOACTIVATE,
        SWP_NOSIZE, SWP_NOZORDER, SW_MAXIMIZE, SW_RESTORE, WS_EX_TOOLWINDOW,
    };

    // Somewhere to put them: any attached monitor that is not the hidden one.
    if blocked.is_empty() { return 0; }
    let Some(target) = monitors().into_iter().find(|m| !blocked.iter().any(|b| rects_overlap_mostly(*m, *b))) else {
        return 0;
    };

    struct Ctx<'a> {
        blocked: &'a [Rect],
        target: Rect,
        moved: usize,
    }
    let mut ctx = Ctx { blocked, target, moved: 0 };

    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return true.into();
            }
            // Tool windows (palettes, tooltips) and title-less windows are not
            // things the user "opened"; moving them causes more churn than it
            // solves. Our own click-through notice lives on the hidden panel
            // BY DESIGN and must never be dragged off it.
            if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                return true.into();
            }
            if GetWindowTextLengthW(hwnd) == 0 {
                return true.into();
            }
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_err() {
                return true.into();
            }
            let win = Rect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top };
            if win.w <= 0 || win.h <= 0 {
                return true.into();
            }
            let Some(to) = ctx.blocked.iter().find_map(|b| kayiver_core::layout::relocate_off(win, *b, ctx.target)) else {
                return true.into();
            };
            // A maximized window ignores a plain move: restore it, move it,
            // then maximize again so it fills the monitor it landed on.
            let was_max = IsZoomed(hwnd).as_bool();
            if was_max {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetWindowPos(hwnd, None, to.x, to.y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            if was_max {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
            ctx.moved += 1;
        }
        true.into()
    }

    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    if ctx.moved > 0 {
        tracing::info!("rescued {} window(s) off the hidden shared panel", ctx.moved);
    }
    ctx.moved
}

/// Two rects describing the same monitor (allowing for the small rounding the
/// shared-panel config can carry).
fn rects_overlap_mostly(a: Rect, b: Rect) -> bool {
    kayiver_core::proto::rects_match(a, b)
}

pub fn ensure_permissions() -> Result<()> {
    Ok(()) // no special permissions needed on Windows
}

/// Launch `kayiver run` inside the active console session on the visible input
/// desktop. Must be called from a process running as SYSTEM (a scheduled task
/// with the SYSTEM principal) — that is the only way to obtain the logged-in
/// user's token and start a process that can actually inject input. This is
/// how a remotely-triggered launch reaches the user's real desktop.
pub fn launch_in_active_session() -> Result<()> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, CREATE_UNICODE_ENVIRONMENT, NORMAL_PRIORITY_CLASS, PROCESS_INFORMATION,
        STARTUPINFOW,
    };

    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        anyhow::ensure!(session != 0xFFFF_FFFF, "no active console session");

        // Interactive user logged in → run as that user on the default
        // desktop. Nobody logged in (boot / sign-out) → run as SYSTEM on the
        // SECURE desktop (winsta0\Winlogon), which only SYSTEM may attach to
        // — that is what lets the password be typed through kayiver at the
        // login screen. The pre-logon instance exits by itself once a user
        // signs in (see `start_prelogon_handover`).
        // Run the in-session engine as SYSTEM in the active console session,
        // NOT as the user. Only a SYSTEM process may attach to the SECURE
        // desktop (winsta0\\Winlogon) that Windows switches to for the login
        // screen AND for every UAC consent prompt — a user process, even a
        // UAC-elevated one, is denied there, so its injected cursor freezes on
        // the "Do you want to allow..." dialog. SYSTEM is also high integrity,
        // so UIPI never blocks injection over an elevated window either. One
        // instance handles it all; `attach_input_desktop` follows the input
        // desktop to the secure desktop and back at runtime.
        use windows::Win32::Security::{
            DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary,
            TokenSessionId, TOKEN_ALL_ACCESS,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        // A user logged in → start on the normal desktop and keep running.
        // Nobody logged in → the pre-logon instance on the secure desktop that
        // bows out once someone signs in.
        // Retry the probe: right after a sign-in, a deploy restart or a
        // session transition WTSQueryUserToken can fail for a moment even
        // though someone IS logged in. Believing that single failure parks the
        // whole engine on the SECURE desktop for the rest of the session —
        // input still works (attach_input_desktop follows the input desktop)
        // but every window we create, notably the "this panel is showing the
        // other machine" notice, is drawn on a desktop the user never sees.
        let mut user_logged_in = false;
        for _ in 0..10 {
            let mut probe = HANDLE::default();
            if WTSQueryUserToken(session, &mut probe).is_ok() {
                if !probe.is_invalid() {
                    let _ = CloseHandle(probe);
                }
                user_logged_in = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }

        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)
            .map_err(|e| anyhow::anyhow!("OpenProcessToken: {e:?}"))?;
        let mut token = HANDLE::default();
        DuplicateTokenEx(own, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut token)
            .map_err(|e| anyhow::anyhow!("DuplicateTokenEx: {e:?}"))?;
        let _ = CloseHandle(own);
        SetTokenInformation(
            token,
            TokenSessionId,
            &session as *const u32 as *const std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .map_err(|e| anyhow::anyhow!("SetTokenInformation(session): {e:?}"))?;

        // SYSTEM has no kayiver profile: point config + log at the real user.
        if let Some(dir) = newest_user_config_dir() {
            std::env::set_var("KAYIVER_CONFIG_DIR", &dir);
            // <profile>\AppData\Roaming\kayiver → <profile>\AppData\Local\kayiver\kayiver.log
            if let Some(local_log) = dir
                .parent()
                .and_then(|p| p.parent())
                .map(|profile_appdata| profile_appdata.join(r"Local\kayiver\kayiver.log"))
            {
                if let Some(ld) = local_log.parent() {
                    let _ = std::fs::create_dir_all(ld);
                }
                std::env::set_var("KAYIVER_LOGFILE", &local_log);
            }
        }

        let desktop_name = if user_logged_in {
            // A user is signed in: stay alive (don't hand over like pre-logon).
            std::env::set_var("KAYIVER_SYSTEM_INSESSION", "1");
            tracing::info!("launching in-session SYSTEM engine on the default desktop");
            "winsta0\\default"
        } else {
            std::env::remove_var("KAYIVER_SYSTEM_INSESSION");
            tracing::info!("no interactive user — pre-logon (secure desktop) SYSTEM engine");
            let logdir = std::path::Path::new(r"C:\ProgramData\kayiver");
            let _ = std::fs::create_dir_all(logdir);
            std::env::set_var("KAYIVER_LOGFILE", logdir.join("prelogon.log"));
            "winsta0\\Winlogon"
        };

        let exe = std::env::current_exe()?;
        // Subcommand to launch in-session (default "run"; overridable for
        // diagnostics via KAYIVER_LAUNCH_ARGS).
        let args = std::env::var("KAYIVER_LAUNCH_ARGS").unwrap_or_else(|_| "run".into());
        let mut cmd: Vec<u16> = format!("\"{}\" {args}", exe.display())
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut desktop: Vec<u16> = format!("{desktop_name}\0").encode_utf16().collect();

        let mut si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();

        // Pre-logon: lpEnvironment = NULL inherits THIS process's env (SYSTEM
        // env + the config/log overrides set above).
        let res = CreateProcessAsUserW(
            Some(token),
            None,
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | NORMAL_PRIORITY_CLASS,
            None, // inherit our SYSTEM env plus the config/log overrides set above
            None,
            &si as *const _ as *const STARTUPINFOW as *mut _,
            &mut pi,
        );

        let _ = CloseHandle(token);

        res.map_err(|e| anyhow::anyhow!("CreateProcessAsUserW failed: {e:?}"))?;
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
        // Silence unused warning for si (used via raw pointer above).
        let _ = &mut si;
        Ok(())
    }
}

/// The most recently used real user's kayiver config dir — the pre-logon
/// instance runs as SYSTEM, whose own profile has no pairing/config.
fn newest_user_config_dir() -> Option<std::path::PathBuf> {
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for e in std::fs::read_dir(r"C:\Users").ok()?.flatten() {
        let dir = e.path().join(r"AppData\Roaming\kayiver");
        if let Ok(md) = std::fs::metadata(dir.join("config.toml")) {
            let t = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if best.as_ref().map_or(true, |(bt, _)| t > *bt) {
                best = Some((t, dir));
            }
        }
    }
    best.map(|(_, d)| d)
}

/// Pre-logon (SYSTEM / secure desktop) instances exit as soon as a real user
/// signs in, so the per-user At-logon instance can take over cleanly (its
/// single-instance guard retries long enough to bridge the gap). No-op when
/// not running as SYSTEM.
pub fn start_prelogon_handover() {
    // The in-session SYSTEM engine is ALSO SYSTEM, but a user is logged in and
    // we must keep running — only the true pre-logon (secure-desktop) instance
    // hands over. Distinguished by the flag launch-session set for us.
    if std::env::var_os("KAYIVER_SYSTEM_INSESSION").is_some() {
        return;
    }
    let is_system = std::env::var("USERNAME")
        .map(|u| u.eq_ignore_ascii_case("SYSTEM"))
        .unwrap_or(true);
    if !is_system {
        return;
    }
    std::thread::Builder::new()
        .name("kayiver-prelogon-watch".into())
        .spawn(|| {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            use windows::Win32::System::RemoteDesktop::{
                WTSGetActiveConsoleSessionId, WTSQueryUserToken,
            };
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                unsafe {
                    let mut tok = HANDLE::default();
                    if WTSQueryUserToken(WTSGetActiveConsoleSessionId(), &mut tok).is_ok() {
                        let _ = CloseHandle(tok);
                        tracing::info!("user signed in — pre-logon instance handing over");
                        std::process::exit(0);
                    }
                }
            }
        })
        .ok();
}

pub fn doctor_permissions() {
    println!("  permissions : none required on Windows");
}

pub fn warp_cursor(x: i32, y: i32) {
    unsafe {
        let _ = set_cursor_position(x, y);
    }
    rebase_native_capture();
    if let Some(s) = STATE.get() {
        *s.park.lock().unwrap() = cursor_pos();
    }
}

/// Call before allowing local physical reports after remote injection/parking.
pub fn rebase_native_capture() { rebase_native_capture_at(cursor_pos()); }
fn rebase_native_capture_at(position: (i32, i32)) {
    if let Some(s)=STATE.get() {s.last_native.lock().unwrap().rebase(position);}
}

/// Windows has no post-warp event suppression; identical to `warp_cursor`.
/// Exists so the cross-platform return path can call one name.
pub fn warp_cursor_settled(x: i32, y: i32) {
    warp_cursor(x, y);
}

#[allow(dead_code)]
pub fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

pub fn set_forwarding_visuals(_on: bool) -> bool {
    // The hook swallows all motion, so the cursor simply stays parked.
    // Truly hiding a cursor owned by other processes needs an overlay
    // window; tracked in ROADMAP.
    true
}

// ------------------------------------------------------------- capture ----

struct CapState {
    ctl: Arc<CaptureCtl>,
    tx: UnboundedSender<Captured>,
    /// Where the physical cursor is parked while forwarding; deltas are
    /// computed against this point.
    park: Mutex<(i32, i32)>,
    last_native: Mutex<super::source_motion::PositionReference>,
    esc_downs: Mutex<[Option<Instant>; 2]>,
}

static STATE: OnceLock<CapState> = OnceLock::new();
static CURSOR_WARP: Mutex<Option<(i32, i32)>> = Mutex::new(None);

unsafe fn set_cursor_position(x: i32, y: i32) -> windows::core::Result<()> {
    // SetCursorPos can produce an unflagged hook report. Keep its coordinates
    // until the next report, without holding the lock across the native API.
    let driven = STATE.get().is_some_and(|state| state.ctl.driven.load(Ordering::SeqCst));
    if driven { *CURSOR_WARP.lock().unwrap() = Some((x, y)); }
    let result = SetCursorPos(x, y);
    if driven && result.is_err() {
        CURSOR_WARP.lock().unwrap().take();
    }
    result
}

pub fn start_capture(ctl: Arc<CaptureCtl>, tx: UnboundedSender<Captured>) -> Result<()> {
    if STATE
        .set(CapState { ctl, tx, park: Mutex::new((0, 0)), last_native:Mutex::new({let mut reference=super::source_motion::PositionReference::default();reference.rebase(cursor_pos());reference}), esc_downs: Mutex::new([None, None]) })
        .is_err()
    {
        bail!("capture already started");
    }

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
    std::thread::Builder::new().name("kayiver-capture".into()).spawn(move || unsafe {
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(HINSTANCE::default()), 0);
        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(HINSTANCE::default()), 0);
        match (mouse, keyboard) {
            (Ok(_), Ok(_)) => {
                let _ = ready_tx.send(Ok(()));
            }
            (m, k) => {
                let _ = ready_tx.send(Err(anyhow::anyhow!("SetWindowsHookExW failed: {m:?} / {k:?}")));
                return;
            }
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
    })?;

    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow::anyhow!("capture thread did not start"))?
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let Some(state) = STATE.get() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };
    let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
    let msg = wparam.0 as u32;

    if info.flags & LLMHF_INJECTED != 0 {
        // Our own SendInput/SetCursorPos events: never touch them.
        return CallNextHookEx(None, code, wparam, lparam);
    }

    if state.ctl.driven.load(Ordering::SeqCst) {
        let warp = msg == WM_MOUSEMOVE
            && CURSOR_WARP.lock().unwrap().take() == Some((info.pt.x, info.pt.y));
        if msg == WM_MOUSEMOVE && !warp {
            state.ctl.local_mouse_priority.record(&state.tx);
        }
        return if !warp && state.ctl.local_mouse_priority.active() {
            CallNextHookEx(None, code, wparam, lparam)
        } else {
            LRESULT(1)
        };
    }

    let _motion=state.ctl.motion_gate.lock().unwrap();
    let forwarding = state.ctl.forwarding.load(Ordering::SeqCst);
    if msg==WM_MOUSEMOVE {
        if state.ctl.driven.load(Ordering::SeqCst) {
            if CURSOR_WARP.lock().unwrap().take() == Some((info.pt.x, info.pt.y)) {
                return LRESULT(1);
            }
            state.ctl.local_mouse_priority.record(&state.tx);
            drop(_motion);
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let point=(info.pt.x,info.pt.y);
        let parked=if forwarding {Some(*state.park.lock().unwrap())}else{None};
        let (dx,dy)=state.last_native.lock().unwrap().consume(point,parked);
        if super::route_motion(&state.ctl,&state.tx,point,dx,dy) {
            if state.ctl.forwarding.load(Ordering::SeqCst) {
                if !forwarding {
                    let blocked=state.ctl.blocked.read().unwrap();
                    let screens=monitors();
                    let r=screens.iter().find(|r| !blocked.contains(r)).copied().unwrap_or(state.ctl.bounds());
                    *state.park.lock().unwrap()=(r.x+r.w/2,r.y+r.h/2);
                }
                let park=*state.park.lock().unwrap();
                let _=set_cursor_position(park.0,park.1);
            } else {
                state.last_native.lock().unwrap().rebase(cursor_pos());
            }
            return LRESULT(1);
        }
        return CallNextHookEx(None,code,wparam,lparam);
    }
    if state.ctl.driven.load(Ordering::SeqCst) {return LRESULT(1);}

    let captured = match msg {
        WM_LBUTTONDOWN => Some(InputEvent::MouseButton { button: MouseButton::Left, pressed: true }),
        WM_LBUTTONUP => Some(InputEvent::MouseButton { button: MouseButton::Left, pressed: false }),
        WM_RBUTTONDOWN => Some(InputEvent::MouseButton { button: MouseButton::Right, pressed: true }),
        WM_RBUTTONUP => Some(InputEvent::MouseButton { button: MouseButton::Right, pressed: false }),
        WM_MBUTTONDOWN => Some(InputEvent::MouseButton { button: MouseButton::Middle, pressed: true }),
        WM_MBUTTONUP => Some(InputEvent::MouseButton { button: MouseButton::Middle, pressed: false }),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let which = (info.mouseData >> 16) as u16;
            let button = if which == 2 { MouseButton::X2 } else { MouseButton::X1 };
            Some(InputEvent::MouseButton { button, pressed: msg == WM_XBUTTONDOWN })
        }
        WM_MOUSEWHEEL => Some(InputEvent::Wheel { dx: 0, dy: (info.mouseData >> 16) as i16 as i32 }),
        WM_MOUSEHWHEEL => Some(InputEvent::Wheel { dx: (info.mouseData >> 16) as i16 as i32, dy: 0 }),
        _ => None,
    };

    if let Some(ev) = captured {
        super::capture_input(&state.ctl,&state.tx,ev);
    }
    if forwarding {LRESULT(1)}else{CallNextHookEx(None,code,wparam,lparam)} // swallow only remote
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let Some(state) = STATE.get() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };
    let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    if info.flags.0 & LLKHF_INJECTED != 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let msg = wparam.0 as u32;

    // Shared-monitor hotkey (Ctrl+Alt+M) works in both modes.
    if state.ctl.shared_hotkey.load(Ordering::Relaxed)
        && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN)
        && info.vkCode == 0x4D
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
        let down = |vk: u16| (GetAsyncKeyState(vk as i32) as u16) & 0x8000 != 0;
        if down(VK_CONTROL.0) && down(VK_MENU.0) {
            let _ = state.tx.send(Captured::SharedHotkey);
            return LRESULT(1);
        }
    }

    // Tablet-control hotkey (Ctrl+Alt+T).
    if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) && info.vkCode == 0x54 {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
        let down = |vk: u16| (GetAsyncKeyState(vk as i32) as u16) & 0x8000 != 0;
        if down(VK_CONTROL.0) && down(VK_MENU.0) {
            let _ = state.tx.send(Captured::TabletHotkey);
            return LRESULT(1);
        }
    }

    if state.ctl.driven.load(Ordering::SeqCst) && state.ctl.local_mouse_priority.active() {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let _gate=state.ctl.motion_gate.lock().unwrap();
    let forwarding=state.ctl.forwarding.load(Ordering::SeqCst);

    let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let released = msg == WM_KEYUP || msg == WM_SYSKEYUP;
    if !(pressed || released) {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    const VK_ESCAPE: u16 = 0x1B;
    if pressed && info.vkCode as u16 == VK_ESCAPE && check_panic(state) {
        return LRESULT(1);
    }

    if state.ctl.driven.load(Ordering::SeqCst) {return LRESULT(1);}
    if let Some(key) = keymap::native_to_hid(info.vkCode as u16) {
        super::capture_input(&state.ctl,&state.tx,InputEvent::Key {key,pressed});
    }
    if forwarding {LRESULT(1)}else{CallNextHookEx(None,code,wparam,lparam)}
}





fn check_panic(state: &CapState) -> bool {
    let now = Instant::now();
    let window = Duration::from_millis(900);
    let mut esc = state.esc_downs.lock().unwrap();
    let hit = matches!(
        (esc[0], esc[1]),
        (Some(a), Some(b)) if now.duration_since(a) < window && now.duration_since(b) < window
    );
    esc[0] = esc[1];
    esc[1] = Some(now);
    if hit {
        *esc = [None, None];
        state.ctl.forwarding.store(false, Ordering::SeqCst);
        let _ = state.tx.send(Captured::Panic);
    }
    hit
}

// ------------------------------------------------------------ injector ----

/// HID usages that need KEYEVENTF_EXTENDEDKEY on Windows.
const EXTENDED_HIDS: &[u16] = &[
    0x46, // PrintScreen
    0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, // Ins/Home/PgUp/Del/End/PgDn
    0x4F, 0x50, 0x51, 0x52, // arrows
    0x54, // KP divide
    0x58, // KP enter
    0x7F, 0x80, 0x81, // Volume Mute/Up/Down
    0xE4, 0xE6, // RCtrl, RAlt
    0xE3, 0xE7, // LWin, RWin
    0xE8, 0xE9, 0xEA, 0xEB, // Media Play/Pause, Stop, Prev, Next
];

/// Input runs on a windowless, hook-free thread: SetThreadDesktop cannot
/// switch a thread that owns GUI windows/hooks to UAC's secure desktop.
pub struct Injector {
    worker: super::ordered_worker::OrderedWorker<InjectionCommand, bool>,
}
#[derive(Clone, Copy)]
enum InjectionCommand {
    Move { x: i32, y: i32, dx: i32, dy: i32 },
    Button(MouseButton, bool),
    Wheel(i32, i32),
    Key(u16, bool),
    Release,
}
struct NativeWorker { desktop: InjectionDesktop, native: NativeInjector }
impl NativeWorker {
    fn apply(&mut self, command: InjectionCommand) -> bool {
        let started = Instant::now();
        let previous=self.desktop.attached;
        let attached = self.desktop.follow_input();
        INJECTION_METRICS.desktop_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        if !attached { return false; }
        if self.desktop.attached!=previous {self.native.pointer.invalidate();}
        let started = Instant::now();
        let result = match command {
            InjectionCommand::Move {x,y,dx,dy} => self.native.mouse_to(x,y,dx,dy),
            InjectionCommand::Button(b,p) => { self.native.button(b,p); true },
            InjectionCommand::Wheel(dx,dy) => { self.native.wheel(dx,dy); true },
            InjectionCommand::Key(k,p) => { self.native.key(k,p); true },
            InjectionCommand::Release => { self.native.release_all(); true },
        };
        INJECTION_METRICS.native_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        result
    }
}
impl Drop for NativeWorker {
    fn drop(&mut self) { if self.desktop.follow_input() { self.native.release_all(); } }
}
impl Injector {
    pub fn new() -> Result<Self> {
        let worker = super::ordered_worker::OrderedWorker::spawn("kayiver-inject", || {
            let mut state = NativeWorker { desktop: InjectionDesktop::new(),
                native: NativeInjector::new().expect("native injector initialization") };
            move |command| state.apply(command)
        })?;
        Ok(Self { worker })
    }
    fn run(&mut self, command: InjectionCommand) -> bool {
        let started = Instant::now();
        let result = self.worker.run(command).unwrap_or(false);
        INJECTION_METRICS.record(started.elapsed(), result);
        result
    }
    // Windows button coordinates are implicit; no worker round-trip needed.
    pub fn rebase_position(&mut self, _x: i32, _y: i32) {}
    pub fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> bool {
        self.run(InjectionCommand::Move {x,y,dx,dy})
    }
    pub fn button(&mut self, b: MouseButton, pressed: bool) { self.run(InjectionCommand::Button(b,pressed)); }
    pub fn wheel(&mut self, dx: i32, dy: i32) { self.run(InjectionCommand::Wheel(dx,dy)); }
    pub fn key(&mut self, hid: u16, pressed: bool) { self.run(InjectionCommand::Key(hid,pressed)); }
    pub fn release_all(&mut self) { self.run(InjectionCommand::Release); }
}

struct InjectionMetrics {
    count: std::sync::atomic::AtomicU64,
    failed: std::sync::atomic::AtomicU64,
    total_us: std::sync::atomic::AtomicU64,
    max_us: std::sync::atomic::AtomicU64,
    over_2ms: std::sync::atomic::AtomicU64,
    desktop_us: std::sync::atomic::AtomicU64,
    native_us: std::sync::atomic::AtomicU64,
    position_fallbacks: std::sync::atomic::AtomicU64,
    sendinput_us: std::sync::atomic::AtomicU64,
    readback_us: std::sync::atomic::AtomicU64,
    direct_moves: std::sync::atomic::AtomicU64,
}
static INJECTION_METRICS: InjectionMetrics = InjectionMetrics {
    count: std::sync::atomic::AtomicU64::new(0), failed: std::sync::atomic::AtomicU64::new(0),
    total_us: std::sync::atomic::AtomicU64::new(0), max_us: std::sync::atomic::AtomicU64::new(0),
    over_2ms: std::sync::atomic::AtomicU64::new(0),
    desktop_us: std::sync::atomic::AtomicU64::new(0),
    native_us: std::sync::atomic::AtomicU64::new(0),
    position_fallbacks: std::sync::atomic::AtomicU64::new(0),
    sendinput_us: std::sync::atomic::AtomicU64::new(0),
    readback_us: std::sync::atomic::AtomicU64::new(0),
    direct_moves: std::sync::atomic::AtomicU64::new(0),
};
impl InjectionMetrics {
    fn record(&self, duration: Duration, success: bool) {
        let us = duration.as_micros().min(u64::MAX as u128) as u64;
        self.count.fetch_add(1, Ordering::Relaxed);
        self.total_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
        if !success { self.failed.fetch_add(1, Ordering::Relaxed); }
        if us > 2000 { self.over_2ms.fetch_add(1, Ordering::Relaxed); }
    }
}
pub fn injection_status() -> serde_json::Value {
    let count = INJECTION_METRICS.count.load(Ordering::Relaxed);
    serde_json::json!({"commands":count,"failed":INJECTION_METRICS.failed.load(Ordering::Relaxed),
        "direct_moves":INJECTION_METRICS.direct_moves.load(Ordering::Relaxed),
        "sendinput_mean_us": if count==0 {0.0} else {INJECTION_METRICS.sendinput_us.load(Ordering::Relaxed) as f64/count as f64},
        "readback_mean_us": if count==0 {0.0} else {INJECTION_METRICS.readback_us.load(Ordering::Relaxed) as f64/count as f64},
        "mean_us": if count == 0 {0.0} else {INJECTION_METRICS.total_us.load(Ordering::Relaxed) as f64 / count as f64},
        "max_us":INJECTION_METRICS.max_us.load(Ordering::Relaxed),
        "over_2ms":INJECTION_METRICS.over_2ms.load(Ordering::Relaxed),
        "desktop_mean_us": if count == 0 {0.0} else {INJECTION_METRICS.desktop_us.load(Ordering::Relaxed) as f64 / count as f64},
        "native_mean_us": if count == 0 {0.0} else {INJECTION_METRICS.native_us.load(Ordering::Relaxed) as f64 / count as f64},
        "position_fallbacks":INJECTION_METRICS.position_fallbacks.load(Ordering::Relaxed)})
}

struct InjectionDesktop {
    original: windows::Win32::System::StationsAndDesktops::HDESK,
    attached: Option<windows::Win32::System::StationsAndDesktops::HDESK>,
    attached_name: Option<Vec<u16>>,
}
impl InjectionDesktop {
    fn new() -> Self {
        use windows::Win32::System::{StationsAndDesktops::GetThreadDesktop, Threading::GetCurrentThreadId};
        Self { original: unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap_or_default() }, attached: None, attached_name: None }
    }
    fn follow_input(&mut self) -> bool {
        use windows::Win32::System::StationsAndDesktops::{OpenInputDesktop,
            DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS};
        unsafe {
            let next = match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x1000_0000)) {
                Ok(next) => next,
                Err(e) => { tracing::warn!("input desktop unavailable: {e:?}"); return false; }
            };
            self.bind(next)
        }
    }
    /// Takes ownership of an opened handle, including on failure.
    fn bind(&mut self, next: windows::Win32::System::StationsAndDesktops::HDESK) -> bool {
        use windows::Win32::System::StationsAndDesktops::{CloseDesktop, SetThreadDesktop};
        unsafe {
            if self.attached == Some(next) { return true; }
            let name = desktop_name(next);
            if self.attached.is_some() && name.is_some() && name == self.attached_name {
                // Rebinding the same desktop resets Windows thread input
                // association on every packet. Keep its existing binding;
                // only the newly opened duplicate handle needs closing.
                if self.attached != Some(next) { let _ = CloseDesktop(next); }
                return true;
            }
            if let Err(e) = SetThreadDesktop(next) {
                let _ = CloseDesktop(next);
                tracing::warn!("input desktop switch failed: {e:?}");
                return false;
            }
            // Never close a handle while it is still bound to this thread.
            if let Some(previous) = self.attached.replace(next) { let _ = CloseDesktop(previous); }
            self.attached_name = name;
            true
        }
    }
}
fn desktop_name(desktop: windows::Win32::System::StationsAndDesktops::HDESK) -> Option<Vec<u16>> {
    use windows::Win32::System::StationsAndDesktops::{GetUserObjectInformationW, UOI_NAME};
    let mut name = [0u16; 256];
    unsafe {
        GetUserObjectInformationW(windows::Win32::Foundation::HANDLE(desktop.0), UOI_NAME,
            Some(name.as_mut_ptr().cast()), std::mem::size_of_val(&name) as u32, None).ok()?;
    }
    let len = name.iter().position(|&c| c == 0)?;
    Some(name[..len].to_vec())
}

impl Drop for InjectionDesktop {
    fn drop(&mut self) {
        use windows::Win32::System::StationsAndDesktops::{CloseDesktop, SetThreadDesktop};
        unsafe {
            if SetThreadDesktop(self.original).is_ok() {
                if let Some(attached) = self.attached.take() { let _ = CloseDesktop(attached); }
            }
        }
    }
}

/// Target the center of a physical pixel in SendInput's 16-bit coordinate
/// grid. Use the full virtual desktop, including negative monitor origins.
fn absolute_mouse_axis(pixel: i32, origin: i32, extent: i32) -> i32 {
    let extent = i64::from(extent.max(1));
    let pixel = (i64::from(pixel) - i64::from(origin)).clamp(0, extent - 1);
    ((pixel * 65_536 + 32_768) / extent).clamp(0, 65_535) as i32
}

struct NativeInjector {
    pointer:super::pointer_dispatch::PointerDispatch,
    down_keys: Vec<u16>,
    down_buttons: Vec<MouseButton>,
    /// Last time an injection problem was logged, to keep the log readable
    /// while a game clips the cursor for minutes at a time.
    last_issue_log: Option<Instant>,
    /// Last time a display-wake pulse was sent.
    last_wake: Option<Instant>,
}

impl NativeInjector {
    pub fn new() -> Result<Self> {
        Ok(NativeInjector {
            pointer:Default::default(),
            down_keys: Vec::new(),
            down_buttons: Vec::new(),
            last_issue_log: None,
            last_wake: None,
        })
    }

    /// Reset display/system idle timers without inventing keystrokes or
    /// relative motion. Fake Shift/F24 hides Terminal's cursor, while wake
    /// movement pulses can disturb a drag or a raw-input application.
    fn wake_display(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.last_wake {
            if now.duration_since(last) < Duration::from_secs(2) {
                return;
            }
        }
        self.last_wake = Some(now);

        unsafe {
            // 1. Tell Windows power manager display activity is required right now
            SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);

            // 2. Broadcast monitor power-on message (-1 = ON, 1 = standby, 2 = off)
            let _ = PostMessageW(
                Some(HWND_BROADCAST),
                WM_SYSCOMMAND,
                WPARAM(SC_MONITORPOWER as usize),
                LPARAM(-1),
            );


        }
    }

    fn send_mouse(&mut self, flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> bool {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            self.log_issue(format!("SendInput({flags:?}) injected nothing: {err:?}"));
        }
        sent == 1
    }

    /// Move the injected cursor. Two channels on purpose:
    ///   - the RELATIVE delta goes through SendInput, because raw-input
    ///     listeners (games doing mouselook) never see SetCursorPos warps;
    ///   - the exact position is then pinned with SetCursorPos, which is
    ///     immune to pointer acceleration (a relative-only stream drifts) and
    ///     handles a negative-origin virtual desktop (monitor above the
    ///     primary) without normalization games.
    /// Warps (dx=dy=0 — Enter/EnterAt handoffs) are position-critical, so
    /// they verify the landing with GetCursorPos and re-attach the input
    /// desktop before dispatch; retry once if a fullscreen app clips the cursor.
    // Buttons use the current native cursor on this backend.
    pub fn rebase_position(&mut self, _x: i32, _y: i32) {}
    pub fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> bool {
        if STATE.get().is_some_and(|state| state.ctl.local_mouse_priority.active()) {
            return true;
        }
        self.wake_display();
        let absolute = dx == 0 && dy == 0;
        let now=Instant::now();
        let notify_native=!absolute || self.pointer.needs_native(now) || !self.down_buttons.is_empty();
        let started=Instant::now();
        let sent = if !absolute {
            self.send_mouse(MOUSEEVENTF_MOVE, dx, dy, 0)
        } else if notify_native {
            // Native pointer input restores Terminal's hidden cursor without
            // applying pointer acceleration a second time.
            let bounds = desktop_bounds();
            self.send_mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                absolute_mouse_axis(x, bounds.x, bounds.w),
                absolute_mouse_axis(y, bounds.y, bounds.h), 0)
        } else {false};
        INJECTION_METRICS.sendinput_us.fetch_add(started.elapsed().as_micros() as u64,Ordering::Relaxed);
        let started=Instant::now();
        unsafe {
            // Steady absolute motion uses exact placement. Native pointer
            // events restore Terminal after typing/idle and remain enabled
            // for every drag/raw-input movement. No position is discarded.
            if !absolute || !sent { if set_cursor_position(x,y).is_err() { return false; } }
            let mut actual = POINT::default();
            if GetCursorPos(&mut actual).is_err() { return false; }
            if absolute && (actual.x != x || actual.y != y) {
                INJECTION_METRICS.position_fallbacks.fetch_add(1, Ordering::Relaxed);
                if set_cursor_position(x,y).is_err() || GetCursorPos(&mut actual).is_err() { return false; }
                if (i64::from(actual.x)-i64::from(x)).abs()>4 || (i64::from(actual.y)-i64::from(y)).abs()>4 {
                    self.log_issue(format!("cursor landing clipped: requested=({x},{y}) actual=({},{})", actual.x,actual.y));
                    rebase_native_capture_at((actual.x,actual.y));
                    return false;
                }
            }
            // Reuse the authoritative readback instead of querying Windows a
            // second time solely to reset the physical capture reference.
            rebase_native_capture_at((actual.x,actual.y));
        }
        INJECTION_METRICS.readback_us.fetch_add(started.elapsed().as_micros() as u64,Ordering::Relaxed);
        self.pointer.applied(now,sent);
        if !notify_native {INJECTION_METRICS.direct_moves.fetch_add(1,Ordering::Relaxed);}
        true
    }

    fn log_issue(&mut self, msg: String) {
        let now = Instant::now();
        if self.last_issue_log.map_or(true, |t| now.duration_since(t) > Duration::from_millis(500)) {
            self.last_issue_log = Some(now);
            tracing::warn!("inject: {msg}");
        }
    }

    pub fn button(&mut self, b: MouseButton, pressed: bool) {
        self.pointer.invalidate();
        if pressed {
            self.wake_display();
            if !self.down_buttons.contains(&b) {
                self.down_buttons.push(b);
            }
        } else {
            self.down_buttons.retain(|&x| x != b);
        }
        let (flags, data) = match (b, pressed) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::X1, p) => (if p { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1),
            (MouseButton::X2, p) => (if p { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2),
        };
        self.send_mouse(flags, 0, 0, data);
    }

    pub fn wheel(&mut self, dx: i32, dy: i32) {
        self.pointer.invalidate();
        if dy != 0 {
            self.send_mouse(MOUSEEVENTF_WHEEL, 0, 0, dy);
        }
        if dx != 0 {
            self.send_mouse(MOUSEEVENTF_HWHEEL, 0, 0, dx);
        }
    }

    pub fn key(&mut self, hid: u16, pressed: bool) {
        self.pointer.invalidate();
        let Some(vk) = keymap::hid_to_native(hid) else { return };
        if pressed {
            self.wake_display();
            if !self.down_keys.contains(&hid) {
                self.down_keys.push(hid);
            }
        } else {
            self.down_keys.retain(|&k| k != hid);
        }
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        if EXTENDED_HIDS.contains(&hid) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn release_all(&mut self) {
        self.pointer.invalidate();
        for hid in std::mem::take(&mut self.down_keys) {
            self.key(hid, false);
        }
        for b in std::mem::take(&mut self.down_buttons) {
            self.button(b, false);
        }
    }
}

// ------------------------------------------------------ clipboard / urls ----

const CF_UNICODETEXT: u32 = 13;
const CLIPBOARD_OPEN_RETRIES: u32 = 20;
const CLIPBOARD_OPEN_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Windows permits another process to hold the clipboard while it completes a
/// copy/paste operation.  A single `OpenClipboard` attempt makes clipboard
/// sharing randomly lose updates, so wait briefly for the owner to release it.
fn open_clipboard_with_retry() -> bool {
    use windows::Win32::System::DataExchange::OpenClipboard;

    for attempt in 0..CLIPBOARD_OPEN_RETRIES {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
        if attempt + 1 < CLIPBOARD_OPEN_RETRIES {
            std::thread::sleep(CLIPBOARD_OPEN_RETRY_DELAY);
        }
    }
    false
}

/// Read the clipboard as text.
pub fn get_clipboard() -> Option<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    unsafe {
        if !open_clipboard_with_retry() {
            return None;
        }
        let result = (|| {
            let h = GetClipboardData(CF_UNICODETEXT).ok()?;
            if h.0.is_null() {
                return None;
            }
            let ptr = GlobalLock(windows::Win32::Foundation::HGLOBAL(h.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(windows::Win32::Foundation::HGLOBAL(h.0));
            Some(s)
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Legacy Windows applications publish CF_DIB rather than PNG/CF_DIBV5.
/// Read bounded bitmap memory without exposing any clipboard payload in logs.
pub fn get_legacy_clipboard_image_data() -> Option<Vec<u8>> {
    use windows::Win32::System::DataExchange::{CloseClipboard,GetClipboardData};
    use windows::Win32::System::Memory::{GlobalSize,GlobalLock,GlobalUnlock};
    unsafe {
        if !open_clipboard_with_retry() {return None;}
        let result=(|| {
            let handle=GetClipboardData(8).ok()?; // CF_DIB
            let global=windows::Win32::Foundation::HGLOBAL(handle.0);
            let len=GlobalSize(global);
            if len<40 || len>64*1024*1024+65536 {return None;}
            let data=GlobalLock(global) as *const u8;
            if data.is_null() {return None;}
            let bytes=std::slice::from_raw_parts(data,len).to_vec();
            let _=GlobalUnlock(global);Some(bytes)
        })();
        let _=CloseClipboard();result
    }
}

/// Replace the clipboard with `text`.
pub fn set_clipboard(text: &str) {
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    unsafe {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        if !open_clipboard_with_retry() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
            let dst = GlobalLock(hmem) as *mut u16;
            if !dst.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                let _ = GlobalUnlock(hmem);
                // On success the clipboard owns hmem; on the rare failure we
                // leak a few bytes rather than pull in GlobalFree.
                let _ = SetClipboardData(CF_UNICODETEXT, Some(windows::Win32::Foundation::HANDLE(hmem.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

/// Windows drag payloads live in an OLE data object we don't hook; return None.
/// (Dragging a link FROM Windows to the Mac isn't supported yet; the reverse —
/// dragging from the Mac onto Windows — works via the host reading its own drag
/// pasteboard.)
pub fn drag_url() -> Option<String> {
    None
}

/// Open a URL in the default browser.
pub fn open_url(url: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// The input engine may run as SYSTEM to reach UAC's secure desktop. Its
/// editor must run as the signed-in user, with that user's browser profile.
pub fn launch_editor_in_user_session() -> Result<()> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, CREATE_UNICODE_ENVIRONMENT, NORMAL_PRIORITY_CLASS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };
    if raise_editor_if_present() { return Ok(()); }
    let exe = std::env::current_exe()?;
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        anyhow::ensure!(session != u32::MAX, "no signed-in console session for the layout editor");
        let mut token = HANDLE::default();
        WTSQueryUserToken(session, &mut token)?;
        let mut environment = std::ptr::null_mut();
        if let Err(e) = CreateEnvironmentBlock(&mut environment, Some(token), false) {
            let _ = CloseHandle(token);
            return Err(e.into());
        }
        let mut command: Vec<u16> = format!("\"{}\" ui", exe.display()).encode_utf16().chain(Some(0)).collect();
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        let result = CreateProcessAsUserW(Some(token), None, Some(PWSTR(command.as_mut_ptr())),
            None, None, false, CREATE_UNICODE_ENVIRONMENT | NORMAL_PRIORITY_CLASS,
            Some(environment), None, &startup, &mut process);
        let _ = DestroyEnvironmentBlock(environment);
        let _ = CloseHandle(token);
        result?;
        tracing::info!(session, pid = process.dwProcessId, "layout editor started with interactive user token");
        let _ = CloseHandle(process.hProcess);
        let _ = CloseHandle(process.hThread);
        Ok(())
    }
}

/// Highlight / reveal a file in File Explorer.
pub fn reveal_path(path: &str) {
    let _ = std::process::Command::new("explorer.exe")
        .arg(format!("/select,\"{path}\""))
        .spawn();
}

/// Return all copied local files or folders from the clipboard.
pub fn get_clipboard_files() -> Vec<String> {
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut c| c.get().file_list().ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.exists())
        .filter_map(|p| p.to_str().map(str::to_owned))
        .collect()
}

/// If a file was copied on Windows, return its local file path (if readable).
pub fn get_clipboard_file() -> Option<String> {
    let files = get_clipboard_files();
    // Never choose an arbitrary file from a multiple-selection clipboard.
    if files.len() != 1 { return None; }
    files.into_iter().next()
}

/// Monotonic clipboard change counter (cheap change detection).
pub fn clipboard_seq() -> u64 {
    use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
    unsafe { GetClipboardSequenceNumber() as u64 }
}

/// Find only Kayiver editor windows, never expose other application titles.
fn editor_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW,GetWindowTextW};
    use windows::Win32::System::StationsAndDesktops::{OpenDesktopW,EnumDesktopWindows,CloseDesktop,DESKTOP_CONTROL_FLAGS,DESKTOP_READOBJECTS};
    unsafe extern "system" fn each(hwnd:HWND,data:LPARAM)->windows::core::BOOL {
        let mut class=[0u16;64];let n=GetClassNameW(hwnd,&mut class);
        if !String::from_utf16_lossy(&class[..n.max(0) as usize]).starts_with("Chrome_WidgetWin_") {return true.into();}
        let mut title=[0u16;128];let n=GetWindowTextW(hwnd,&mut title);
        if String::from_utf16_lossy(&title[..n.max(0) as usize]).contains("Kayıver") {
            *(data.0 as *mut Option<HWND>)=Some(hwnd);return false.into();
        }
        true.into()
    }
    let mut found=None;
    unsafe {
        // HTTP requests can run on a thread created while a secure desktop
        // was active. The editor always belongs to Default, not that thread.
        let desktop=OpenDesktopW(windows::core::w!("default"),DESKTOP_CONTROL_FLAGS(0),false,DESKTOP_READOBJECTS.0).ok()?;
        let _=EnumDesktopWindows(Some(desktop),Some(each),LPARAM(&mut found as *mut Option<HWND> as isize));
        let _=CloseDesktop(desktop);
    }
    found
}
pub fn editor_screens() -> Vec<Rect> {
    let cfg=kayiver_core::config::Config::load_or_init().ok();
    let blocked: Vec<_> = cfg.as_ref().into_iter()
        .filter(|c| c.shared_monitor.last_owner.as_deref().is_some_and(|o| o != c.name))
        .flat_map(|c| c.shared_panels())
        .filter_map(|panel| super::resolve_shared_local(panel).map(|(_, r)| r))
        .collect();
    monitors().into_iter().filter(|r| !blocked.iter().any(|b| rects_overlap_mostly(*r, *b))).collect()

}
pub fn editor_status()->serde_json::Value {
    use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible,IsIconic,GetWindowRect};
    let Some(hwnd)=editor_window() else {return serde_json::json!({"visible":false});};
    let mut r=windows::Win32::Foundation::RECT::default();
    unsafe {let _=GetWindowRect(hwnd,&mut r);serde_json::json!({"visible":IsWindowVisible(hwnd).as_bool(),"minimized":IsIconic(hwnd).as_bool(),"rect":{"x":r.left,"y":r.top,"w":r.right-r.left,"h":r.bottom-r.top}})}
}
pub fn raise_editor_if_present()->bool {
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow,SetForegroundWindow,IsIconic,GetWindowRect,SetWindowPos,SW_RESTORE,SW_SHOW,SWP_NOZORDER,SWP_NOACTIVATE};
    let Some(hwnd)=editor_window() else {return false;};
    let screens=editor_screens();
    unsafe {
        let _=ShowWindow(hwnd,if IsIconic(hwnd).as_bool(){SW_RESTORE}else{SW_SHOW});
        let mut r=windows::Win32::Foundation::RECT::default();
        if GetWindowRect(hwnd,&mut r).is_ok() && !screens.iter().any(|m|r.left>=m.x && r.top>=m.y && r.right<=m.right() && r.bottom<=m.bottom()) {
            if let Some(m)=screens.first() {
                let w=(r.right-r.left).min(m.w-32).max(400);let h=(r.bottom-r.top).min(m.h-64).max(300);
                let _=SetWindowPos(hwnd,None,m.x+(m.w-w)/2,m.y+(m.h-h)/2,w,h,SWP_NOZORDER|SWP_NOACTIVATE);
            }
        }
        let _=SetForegroundWindow(hwnd);
    }
    true
}

/// True when the foreground Windows window covers an entire monitor.
pub fn is_fullscreen_active() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowRect, IsWindowVisible,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null()
            || hwnd == GetDesktopWindow()
            || hwnd == GetShellWindow()
            || !IsWindowVisible(hwnd).as_bool()
        {
            return false;
        }
        let mut r = windows::Win32::Foundation::RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        monitors().iter().any(|m| {
            r.left <= m.x && r.top <= m.y && r.right >= m.right() && r.bottom >= m.bottom()
        })
    }
}

#[cfg(test)]
mod secure_desktop_tests {
    use super::*;
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::StationsAndDesktops::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    fn test_desktop(name: &str) -> HDESK {
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        unsafe { CreateDesktopW(PCWSTR(name.as_ptr()), PCWSTR::null(), None,
            DESKTOP_CONTROL_FLAGS(0), 0x1000_0000, None).unwrap() }
    }

    #[test]
    fn repeated_probes_keep_the_existing_desktop_binding() {
        std::thread::spawn(|| {
            // SSH runs in session 0 without an interactive input desktop.
            // Use a private desktop: no dependency on user activity, UAC or
            // visible cursor position while exercising the real Win32 calls.
            let name = format!("KayiverProbe{}", std::process::id());
            let mut desktop = InjectionDesktop::new();
            assert!(desktop.bind(test_desktop(&name)));
            let original = desktop.attached.unwrap();
            let started = Instant::now();
            for _ in 0..1000 {
                let encoded: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
                let next = unsafe { OpenDesktopW(PCWSTR(encoded.as_ptr()), DESKTOP_CONTROL_FLAGS(0),
                    false, 0x81).unwrap() };
                assert!(desktop.bind(next));
                assert_eq!(desktop.attached.unwrap(), original);
            }
            println!("1000 unchanged desktop probes: {:.3} ms", started.elapsed().as_secs_f64() * 1000.0);
        }).join().unwrap();
    }

    #[test]
    fn absolute_pointer_coordinates_preserve_pixels_and_negative_origins() {
        for (origin, extent) in [(-2560, 7680i32), (0, 1920), (-1440, 4000), (0, 1)] {
            for offset in 0..extent {
                let encoded = absolute_mouse_axis(origin + offset as i32, origin, extent);
                assert_eq!(i64::from(encoded) * i64::from(extent) / 65_536,
                    i64::from(offset));
            }
            assert_eq!(absolute_mouse_axis(i32::MIN, origin, extent), absolute_mouse_axis(origin, origin, extent));
            assert_eq!(absolute_mouse_axis(i32::MAX, origin, extent), absolute_mouse_axis(origin + extent as i32 - 1, origin, extent));
        }
    }

    #[test]
    fn gui_thread_cannot_switch_but_windowless_injection_thread_can() {
        let name = format!("KayiverTest{}", std::process::id());
        // Invisible standard control: reproduce the GUI ownership constraint
        // without switching the user's visible desktop or injecting input.
        let window = unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!(""),
            WINDOW_STYLE(0), 0, 0, 1, 1, None, None, None, None).unwrap() };
        let mut gui_desktop = InjectionDesktop::new();
        assert!(!gui_desktop.bind(test_desktop(&name)));
        let result = std::thread::spawn(move || {
            let mut desktop = InjectionDesktop::new();
            assert!(desktop.bind(test_desktop(&name)));
            // Switch back and forth repeatedly. Drop restores the original
            // desktop and closes each formerly attached opened handle.
            for _ in 0..100 {
                assert!(desktop.bind(test_desktop(&format!("{name}Other"))));
                assert!(desktop.bind(test_desktop(&name)));
            }
        }).join();
        unsafe { DestroyWindow(window).unwrap(); }
        result.unwrap();
    }
}
