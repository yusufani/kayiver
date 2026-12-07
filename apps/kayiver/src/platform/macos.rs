//! macOS backend.
//!
//! Capture: one session-level CGEventTap on a dedicated thread. Local motion
//! uses native positions; remote motion uses OS event displacement. Remote
//! reports are consumed in the same callback that makes the control decision;
//! keys and buttons are swallowed. A return reuses the physical motion event
//! with only the distance consumed on the local screen.
//!
//! Injection: CGEventPost at the HID level. Modifier flags are tracked
//! explicitly because synthetic modifier key events do not implicitly flag
//! subsequent events.
//!
//! Permissions: Accessibility (event posting + active tap) and Input
//! Monitoring (listening). `kayiver doctor` reports both.

#![allow(non_snake_case, non_upper_case_globals, clippy::upper_case_acronyms)]

use std::ffi::{c_char, c_void};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use kayiver_core::proto::{InputEvent, MouseButton, Rect};
use tokio::sync::mpsc::UnboundedSender;

use crate::engine::Captured;
use crate::keymap;
use crate::platform::CaptureCtl;

// ---------------------------------------------------------------- FFI ----

type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type TapCallback =
    unsafe extern "C" fn(proxy: *mut c_void, etype: u32, event: CGEventRef, user: *mut c_void) -> CGEventRef;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(tap: u32, place: u32, options: u32, mask: u64, cb: TapCallback, user: *mut c_void) -> CFMachPortRef;
    fn CGEventTapEnable(port: CFMachPortRef, enable: bool);
    fn CGEventGetLocation(e: CGEventRef) -> CGPoint;
    fn CGEventSetLocation(e: CGEventRef, point: CGPoint);
    fn CGEventGetTimestamp(e: CGEventRef) -> u64;
    fn CGEventGetDoubleValueField(e: CGEventRef, field: u32) -> f64;
    fn CGEventGetFlags(e: CGEventRef) -> u64;
    fn CGEventGetIntegerValueField(e: CGEventRef, field: u32) -> i64;
    fn CGEventSetIntegerValueField(e: CGEventRef, field: u32, value: i64);
    fn CGEventSetFlags(e: CGEventRef, flags: u64);
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventCreateCopy(event: CGEventRef) -> CGEventRef;
    fn CGEventCreateMouseEvent(source: CGEventSourceRef, ty: u32, pos: CGPoint, button: u32) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(source: CGEventSourceRef, keycode: u16, keydown: bool) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(source: CGEventSourceRef, units: u32, wheel_count: u32, w1: i32, w2: i32, w3: i32) -> CGEventRef;
    fn CGEventPost(tap: u32, e: CGEventRef);
    fn CGEventSourceCreate(state: i32) -> CGEventSourceRef;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
    fn CGEventSourceSetLocalEventsFilterDuringSuppressionState(source: CGEventSourceRef, filter: u32, state: u32);
    fn CGWarpMouseCursorPosition(p: CGPoint) -> i32;
    // Unlike posted events, CGWarp has no CGEventSource parameter. This legacy
    // API configures its default source; zeroing an Injector's separate source
    // does not remove native return suppression.
    fn CGSetLocalEventsSuppressionInterval(seconds:f64) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
    fn CGGetOnlineDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(id: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(id: u32) -> *const c_void;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
    fn CGConfigureDisplayOrigin(config: *mut c_void, id: u32, x: i32, y: i32) -> i32;
    fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
    fn CGDisplayIsInMirrorSet(display: u32) -> u32;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
    fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
    fn CGConfigureDisplayMirrorOfDisplay(config: *mut c_void, display: u32, master: u32) -> i32;
    fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
}

#[link(name = "ColorSync", kind = "framework")]
extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    // Canonical Input-Monitoring APIs: requesting access is what registers the
    // app in System Settings → Privacy & Security → Input Monitoring so the
    // user can toggle it on. `request_type` 1 = kIOHIDRequestTypeListenEvent.
    fn IOHIDRequestAccess(request_type: u32) -> bool;
}
const K_IOHID_REQUEST_TYPE_LISTEN_EVENT: u32 = 1;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(alloc: *const c_void, port: CFMachPortRef, order: i64) -> CFRunLoopSourceRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, src: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(p: *const c_void);
    fn CFUUIDGetUUIDBytes(uuid: *const c_void) -> DisplayUuidBytes;
    fn CFStringCreateWithCString(alloc: *const c_void, cstr: *const c_char, encoding: u32) -> CFStringRef;
    fn CFPreferencesGetAppIntegerValue(key: CFStringRef, app: CFStringRef, exists: *mut u8) -> i64;
    fn CFPreferencesGetAppBooleanValue(key: CFStringRef, app: CFStringRef, exists: *mut u8) -> u8;
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
}

// CGEventType values.
const ET_LEFT_DOWN: u32 = 1;
const ET_LEFT_UP: u32 = 2;
const ET_RIGHT_DOWN: u32 = 3;
const ET_RIGHT_UP: u32 = 4;
const ET_MOVED: u32 = 5;
const ET_LEFT_DRAG: u32 = 6;
const ET_RIGHT_DRAG: u32 = 7;
const ET_KEY_DOWN: u32 = 10;
const ET_KEY_UP: u32 = 11;
const ET_FLAGS: u32 = 12;
const ET_SYS_DEFINED: u32 = 14;
const ET_SCROLL: u32 = 22;
const ET_OTHER_DOWN: u32 = 25;
const ET_OTHER_UP: u32 = 26;
const ET_OTHER_DRAG: u32 = 27;
const ET_TAP_DISABLED_TIMEOUT: u32 = 0xFFFFFFFE;
const ET_TAP_DISABLED_INPUT: u32 = 0xFFFFFFFF;

// CGEventField values.
const F_MOUSE_CLICK_STATE: u32 = 1;
const F_MOUSE_BUTTON: u32 = 3;
const F_MOUSE_DELTA_X: u32 = 4;
const F_MOUSE_DELTA_Y: u32 = 5;
const F_KEYCODE: u32 = 9;
/// kCGEventSourceUserData — a free i64 that rides along with a posted event.
/// We stamp `TAG_OURS` on everything we inject so our own tap can tell our
/// synthetic events apart from real hardware (Windows gets this for free from
/// LLMHF_INJECTED). Without it, a machine that both captures AND injects
/// re-captures its own injection and feeds it back to the peer — an infinite
/// echo the moment either side can drive the other.
const F_SOURCE_USER_DATA: u32 = 42;
const TAG_OURS: i64 = 0x4B41_5949; // "KAYI"
const F_SCROLL_AXIS1: u32 = 11; // vertical, line units
const F_SCROLL_AXIS2: u32 = 12; // horizontal, line units

// CGEventFlags masks.
const FLAG_CAPS: u64 = 0x0001_0000;
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CTRL: u64 = 0x0004_0000;
const FLAG_ALT: u64 = 0x0008_0000;
const FLAG_CMD: u64 = 0x0010_0000;

const TAP_SESSION: u32 = 1;
const TAP_HID: u32 = 0; // kCGHIDEventTap
const TAP_HEAD_INSERT: u32 = 0;
const TAP_OPT_DEFAULT: u32 = 0;
const SCROLL_UNIT_LINE: u32 = 1;
const SOURCE_HID_STATE: i32 = 1; // kCGEventSourceStateHIDSystemState

// ------------------------------------------------------------- helpers ----

/// Every physical display, in global top-left-origin coordinates.
/// Apply explicit editor positions as one Quartz transaction. Device artwork
/// and vendor/model data never participate in display matching.
pub fn apply_arrangement(desired: &[Rect]) -> Result<bool> {
    let ids=online_display_ids();
    let current:Vec<_>=ids.iter().map(|&id| unsafe {cgrect_to_rect(CGDisplayBounds(id))}).collect();
    let Some(target)=kayiver_core::layout::arranged(&current,desired) else {return Ok(false)};
    unsafe {
        let mut config=std::ptr::null_mut();
        let begin=CGBeginDisplayConfiguration(&mut config);
        anyhow::ensure!(begin==0 && !config.is_null(), "starting display arrangement failed: {begin}");
        for (&id,rect) in ids.iter().zip(&target) {
            let error=CGConfigureDisplayOrigin(config,id,rect.x,rect.y);
            if error!=0 {CGCancelDisplayConfiguration(config);anyhow::bail!("display arrangement rejected: {error}");}
        }
        // Session scope: persisted desired coordinates remain Kayiver's config.
        let error=CGCompleteDisplayConfiguration(config,1);
        anyhow::ensure!(error==0,"applying display arrangement failed: {error}");
        let applied:Vec<_>=ids.iter().map(|&id|cgrect_to_rect(CGDisplayBounds(id))).collect();
        anyhow::ensure!(applied==target,"macOS adjusted the layout; disconnected gaps or overlaps may not be supported");
    }
    Ok(true)
}

/// Rescue standard windows off the locally hidden shared panel using AX.
pub fn rescue_windows_off(blocked: &[Rect]) -> usize {
    super::window_rescue_macos::rescue(blocked)
}

#[repr(C)]
struct DisplayUuidBytes { bytes: [u8; 16] }

/// Read UUID and geometry from the same enumeration to avoid index drift.
pub fn identified_monitors() -> Vec<(Option<String>, Rect)> {
    online_display_ids().into_iter().map(|id| unsafe {
        let uuid = CGDisplayCreateUUIDFromDisplayID(id);
        let key = if uuid.is_null() { None } else {
            let bytes = CFUUIDGetUUIDBytes(uuid).bytes;
            CFRelease(uuid);
            Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
        };
        (key, cgrect_to_rect(CGDisplayBounds(id)))
    }).collect()
}

/// Built-in flags use the same connected-display inventory as geometry and UUIDs.
pub fn builtin_flags() -> Vec<bool> {
    online_display_ids().into_iter().map(|id| unsafe { CGDisplayIsBuiltin(id) != 0 }).collect()
}

pub fn monitors() -> Vec<Rect> {
    online_display_ids().into_iter().map(|id| unsafe { cgrect_to_rect(CGDisplayBounds(id)) }).collect()
}

static MONITOR_NAMES: std::sync::Mutex<Vec<(Rect, String)>> = std::sync::Mutex::new(Vec::new());

/// NSScreen names are only available on AppKit's main thread.
pub(crate) fn cache_monitor_names(mtm: objc2_foundation::MainThreadMarker) {
    let screens = objc2_app_kit::NSScreen::screens(mtm);
    let Some(primary) = screens.firstObject() else { return };
    let height = primary.frame().size.height;
    let names = screens.iter().map(|screen| {
        let frame = screen.frame();
        (Rect {
            x: frame.origin.x.round() as i32,
            y: (height - frame.origin.y - frame.size.height).round() as i32,
            w: frame.size.width.round() as i32,
            h: frame.size.height.round() as i32,
        }, screen.localizedName().to_string())
    }).collect();
    *MONITOR_NAMES.lock().unwrap() = names;
}

pub fn monitor_details() -> Vec<kayiver_core::proto::MonitorDetails> {
    let names = MONITOR_NAMES.lock().unwrap();
    online_display_ids().into_iter().map(|id| unsafe {
        let rect = cgrect_to_rect(CGDisplayBounds(id));
        let name = names.iter().find(|(r, _)| *r == rect).map(|(_, n)| n.clone());
        let mode = CGDisplayCopyDisplayMode(id);
        let (pixel_size, refresh_hz) = if mode.is_null() {
            (None, None)
        } else {
            let size = (CGDisplayModeGetPixelWidth(mode) as u32, CGDisplayModeGetPixelHeight(mode) as u32);
            let hz = CGDisplayModeGetRefreshRate(mode);
            CFRelease(mode);
            (Some(size), (hz.is_finite() && hz > 0.0).then_some(hz))
        };
        kayiver_core::proto::MonitorDetails { rect, name, pixel_size, refresh_hz }
    }).collect()
}

pub fn desktop_bounds() -> Rect {
    let mons = monitors();
    let min_x = mons.iter().map(|m| m.x).min().unwrap_or(0);
    let min_y = mons.iter().map(|m| m.y).min().unwrap_or(0);
    let max_x = mons.iter().map(|m| m.right()).max().unwrap_or(1920);
    let max_y = mons.iter().map(|m| m.bottom()).max().unwrap_or(1080);
    Rect { x: min_x, y: min_y, w: max_x - min_x, h: max_y - min_y }
}

fn cgrect_to_rect(b: CGRect) -> Rect {
    Rect { x: b.origin.x as i32, y: b.origin.y as i32, w: b.size.width as i32, h: b.size.height as i32 }
}

fn permissions_ok() -> bool {
    unsafe { AXIsProcessTrusted() && CGPreflightListenEventAccess() && CGPreflightPostEventAccess() }
}

/// Show the native macOS permission dialog for Accessibility (registers the
/// app in the Settings list and offers an "Open System Settings" button).
fn prompt_accessibility() {
    unsafe {
        let key = kAXTrustedCheckOptionPrompt as *const c_void;
        let val = kCFBooleanTrue;
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            &key,
            &val,
            1,
            &kCFTypeDictionaryKeyCallBacks as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const c_void,
        );
        AXIsProcessTrustedWithOptions(dict);
        if !dict.is_null() {
            CFRelease(dict);
        }
    }
}

/// Fresh-install flow: trigger the native permission prompts and wait until
/// the user approves, then continue automatically — no manual Settings
/// spelunking, no restart required in the common case.
pub fn init() {} // nothing to do on macOS

// --------------------------------------------------------------- DDC/CI ----
// Apple Silicon DDC goes through IOAVService, which the `m1ddc` helper wraps.
// We shell out to it (kept simple and robust); `kayiver doctor` warns if absent.

fn m1ddc_path() -> Option<&'static str> {
    for p in ["/opt/homebrew/bin/m1ddc", "/usr/local/bin/m1ddc"] {
        if std::path::Path::new(p).exists() {
            return Some(p);
        }
    }
    None
}

/// (index, name, current input-source VCP value) for each external display.
pub fn displays() -> Vec<(u32, String, Option<u16>)> {
    let Some(m) = m1ddc_path() else { return vec![] };
    let out = match std::process::Command::new(m).args(["display", "list"]).output() {
        Ok(o) => o,
        Err(_) => return vec![],
    };
    let list = String::from_utf8_lossy(&out.stdout);
    let mut result = Vec::new();
    for line in list.lines() {
        // "[1] LC32G5xT (UUID)"
        if let Some(rest) = line.trim().strip_prefix('[') {
            if let Some((idx, name)) = rest.split_once(']') {
                if let Ok(i) = idx.trim().parse::<u32>() {
                    let cur = std::process::Command::new(m)
                        .args(["display", &i.to_string(), "get", "input"])
                        .output()
                        .ok()
                        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u16>().ok());
                    result.push((i, name.trim().to_string(), cur));
                }
            }
        }
    }
    result
}

/// Connected displays, including sleeping panels. Active-only enumeration can
/// become empty during display sleep and must not destroy stable identities or
/// replace the layout with a synthetic main-display rectangle. All inventory
/// consumers use this list, including mirrored panels needed for re-enabling.
fn online_display_ids() -> Vec<u32> {
    unsafe {
        let mut count = 0u32;
        if CGGetOnlineDisplayList(0, std::ptr::null_mut(), &mut count) != 0 {
            return vec![];
        }
        let mut ids = vec![0u32; count as usize];
        if count == 0 || CGGetOnlineDisplayList(count, ids.as_mut_ptr(), &mut count) != 0 {
            return vec![];
        }
        ids.truncate(count as usize);
        ids
    }
}

/// "Disable" (true=enable) an external display for cursor purposes: disabling
/// mirrors it onto the main display, so it leaves the extended desktop and the
/// pointer can no longer wander onto a panel that is physically showing the
/// other machine. Fully reversible. `index` is 1-based (matches m1ddc/list).
pub fn set_display_enabled(index: u32, expect: Option<Rect>, enabled: bool) -> anyhow::Result<()> {
    let ids = online_display_ids();
    let target = *ids
        .get(index.saturating_sub(1) as usize)
        .ok_or_else(|| anyhow::anyhow!("display index {index} out of range"))?;
    let main = unsafe { CGMainDisplayID() };
    anyhow::ensure!(target != main, "refusing to disable the main display");
    // Safety: only ever disable the exact monitor we mean.
    if !enabled {
        if let Some(exp) = expect.filter(|e| e.w != 0 && e.h != 0) {
            let got = cgrect_to_rect(unsafe { CGDisplayBounds(target) });
            anyhow::ensure!(
                kayiver_core::proto::rects_match(got, exp),
                "safety: display {index} is {got:?}, expected shared panel {exp:?} — refusing to disable the wrong monitor"
            );
        }
    }
    unsafe {
        let mut config: *mut c_void = std::ptr::null_mut();
        anyhow::ensure!(CGBeginDisplayConfiguration(&mut config) == 0, "begin config failed");
        // master = main to mirror (disable); 0 (kCGNullDirectDisplay) to restore.
        let master = if enabled { 0 } else { main };
        CGConfigureDisplayMirrorOfDisplay(config, target, master);
        // option 2 = kCGConfigurePermanently.
        anyhow::ensure!(CGCompleteDisplayConfiguration(config, 2) == 0, "complete config failed");
    }
    Ok(())
}

/// Is a display currently "disabled" (mirrored away by `set_display_enabled`)?
/// `index` is 1-based, matching `kayiver display list`. None = can't tell.
pub fn display_disabled(index: u32) -> Option<bool> {
    let ids = online_display_ids();
    let target = *ids.get(index.saturating_sub(1) as usize)?;
    let main = unsafe { CGMainDisplayID() };
    if target == main {
        return Some(false);
    }
    Some(unsafe { CGDisplayIsInMirrorSet(target) } != 0)
}

pub fn permission_grants() -> (bool, bool, bool) {
    unsafe { (AXIsProcessTrusted(), CGPreflightListenEventAccess(), CGPreflightPostEventAccess()) }
}

/// Trigger requests without waiting, so the editor remains responsive.
pub fn request_permission_prompts() {
    unsafe {
        // Each of these pops the corresponding system dialog (once) and
        // registers this binary in the right Privacy & Security list.
        if !AXIsProcessTrusted() {
            prompt_accessibility();
        }
        if !CGPreflightListenEventAccess() {
            // Both requests register the app in the Input Monitoring list;
            // IOHIDRequestAccess is the canonical one and is what reliably
            // makes "Kayıver" appear there as a toggle.
            IOHIDRequestAccess(K_IOHID_REQUEST_TYPE_LISTEN_EVENT);
            CGRequestListenEventAccess();
        }
        if !CGPreflightPostEventAccess() {
            CGRequestPostEventAccess();
        }
    }
}

pub fn ensure_permissions() -> Result<()> {
    if permissions_ok() {
        return Ok(());
    }
    request_permission_prompts();
    eprintln!();
    eprintln!("kayiver needs two macOS permissions: Accessibility and Input Monitoring.");
    eprintln!("Approve the dialogs that just appeared — kayiver will continue by itself.");

    let start = Instant::now();
    let mut opened_settings = false;
    let mut last_reminder = Instant::now();
    // Wait patiently (up to 15 min): granting these takes a trip through
    // System Settings and there is no reason to rush the user.
    while start.elapsed() < Duration::from_secs(900) {
        if permissions_ok() {
            eprintln!("permissions granted — continuing.");
            return Ok(());
        }
        // If nothing happened after a few seconds the dialogs were probably
        // dismissed; open the exact Settings panes as a fallback.
        if !opened_settings && start.elapsed() > Duration::from_secs(6) {
            opened_settings = true;
            eprintln!("opening System Settings at the right panes — enable kayiver (or Terminal) in BOTH:");
            eprintln!("  • Privacy & Security → Accessibility");
            eprintln!("  • Privacy & Security → Input Monitoring");
            let _ = std::process::Command::new("open")
                .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
                .spawn();
            let _ = std::process::Command::new("open")
                .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent")
                .spawn();
        }
        if last_reminder.elapsed() > Duration::from_secs(30) {
            last_reminder = Instant::now();
            eprintln!("still waiting for permissions… (kayiver continues automatically once granted)");
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    anyhow::bail!(
        "permissions still missing — enable kayiver in System Settings → Privacy & Security → \
         Accessibility and Input Monitoring, then run `kayiver run` again"
    )
}

pub fn doctor_permissions() {
    unsafe {
        println!("  accessibility   : {}", if AXIsProcessTrusted() { "granted" } else { "MISSING (System Settings -> Privacy & Security -> Accessibility)" });
        println!("  input monitoring: {}", if CGPreflightListenEventAccess() { "granted" } else { "MISSING (System Settings -> Privacy & Security -> Input Monitoring)" });
        println!("  event posting   : {}", if CGPreflightPostEventAccess() { "granted" } else { "MISSING (usually granted with Accessibility)" });
    }
    if let Some(mods) = zoom_scroll_modifiers() {
        println!(
            "  zoom scroll     : ON ({mods}+scroll) — macOS Zoom handles this upstream of our\n\
             \x20                   event tap, so this Mac still zooms while you are driving a\n\
             \x20                   peer. Turn it off in System Settings -> Accessibility ->\n\
             \x20                   Zoom -> \"Use scroll gesture with modifier keys to zoom\"."
        );
    }
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

/// Create a CFString from a NUL-terminated literal. Caller releases it.
unsafe fn cfstr(s: &str) -> CFStringRef {
    let c = std::ffi::CString::new(s).unwrap();
    CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8)
}

/// macOS Zoom's "use scroll gesture with modifier keys" is applied before
/// CGEventTaps get a say: kayiver swallows the scroll while forwarding, yet the
/// Mac zooms anyway. There is nothing the tap can do about it, so `doctor`
/// names the culprit instead. Returns the modifier names when it is enabled.
fn zoom_scroll_modifiers() -> Option<String> {
    unsafe {
        let app = cfstr("com.apple.universalaccess");
        let mut exists = 0u8;
        let on_key = cfstr("closeViewScrollWheelToggle");
        let on = CFPreferencesGetAppBooleanValue(on_key, app, &mut exists) != 0 && exists != 0;
        CFRelease(on_key as *const c_void);
        let mods = if on {
            let mod_key = cfstr("closeViewScrollWheelModifiersInt");
            let raw = CFPreferencesGetAppIntegerValue(mod_key, app, &mut exists);
            CFRelease(mod_key as *const c_void);
            let raw = if exists != 0 { raw as u64 } else { FLAG_CTRL };
            let names: Vec<&str> = [
                (FLAG_SHIFT, "Shift"),
                (FLAG_CTRL, "Control"),
                (FLAG_ALT, "Option"),
                (FLAG_CMD, "Command"),
            ]
            .iter()
            .filter(|(bit, _)| raw & bit != 0)
            .map(|&(_, name)| name)
            .collect();
            Some(if names.is_empty() { "modifier".to_string() } else { names.join("+") })
        } else {
            None
        };
        CFRelease(app as *const c_void);
        mods
    }
}

pub fn warp_cursor(x: i32, y: i32) {
    unsafe {
        CGWarpMouseCursorPosition(CGPoint { x: x as f64, y: y as f64 });
    }
}

// A native warp uses the default Quartz source, unlike Injector's explicitly
// created event source. Genuine return recordings showed ~250 ms of frozen
// native positions despite nonzero accelerated reports and re-association.
// Disable that suppression before the warp; keep normal remote containment.
unsafe fn prepare_local_warp() {
    SUPPRESSION_ERROR.store(CGSetLocalEventsSuppressionInterval(0.0),Ordering::Relaxed);
}

/// Restore local control without Quartz's default post-warp pause.
/// Never use for receiver parking: that must retain source disassociation.
pub fn warp_cursor_settled(x: i32, y: i32) {
    unsafe {
        prepare_local_warp();
        CGWarpMouseCursorPosition(CGPoint { x: x as f64, y: y as f64 });
        let error=CGAssociateMouseAndMouseCursorPosition(1);
        ASSOCIATION_ERROR.store(error,Ordering::Relaxed);
        if error==0 {DETACHED.store(false,Ordering::SeqCst);}
    }
}

#[allow(dead_code)]
pub fn cursor_pos() -> (i32, i32) {
    unsafe {
        let e = CGEventCreate(std::ptr::null_mut());
        let p = CGEventGetLocation(e);
        CFRelease(e);
        (p.x as i32, p.y as i32)
    }
}



// Quartz cursor visibility is normally foreground-only. Enable background
// control on this process's WindowServer connection without taking focus.
// Resolve optional private symbols dynamically so unsupported systems can
// still start, report the limitation and keep the session event gate active.
fn background_cursor_control() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| unsafe {
        extern "C" {fn dlsym(handle:*mut c_void,name:*const c_char)->*mut c_void;}
        let handle=-2isize as *mut c_void; // RTLD_DEFAULT on Darwin
        let mut connection=dlsym(handle,b"_CGSDefaultConnection\0".as_ptr().cast());
        if connection.is_null() {connection=dlsym(handle,b"CGSMainConnectionID\0".as_ptr().cast());}
        let property=dlsym(handle,b"CGSSetConnectionProperty\0".as_ptr().cast());
        if connection.is_null() || property.is_null() {
            tracing::warn!("background cursor control unavailable; delivery gate remains active");
            return false;
        }
        let connection:unsafe extern "C" fn()->i32=std::mem::transmute(connection);
        let property:unsafe extern "C" fn(i32,i32,CFStringRef,*const c_void)->i32=std::mem::transmute(property);
        let key=CFStringCreateWithCString(std::ptr::null(),b"SetsCursorInBackground\0".as_ptr().cast(),0x08000100);
        if key.is_null() {return false;}
        let cid=connection();let result=property(cid,cid,key,kCFBooleanTrue);
        CFRelease(key);
        if result!=0 {tracing::warn!(result,"background cursor control rejected");}
        result==0
    })
}

static HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HIDE_ERROR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static SHOW_ERROR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static DETACHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ASSOCIATION_ERROR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static VISUALS_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub fn set_forwarding_visuals(on: bool) -> bool {
    let _visuals=VISUALS_GATE.lock().unwrap();
    background_cursor_control();
    // Dropping a session event prevents application delivery but cannot undo
    // the cursor update that preceded it. Freeze the physical source once per
    // ownership change; consuming the reports alone is not cursor containment.
    if DETACHED.load(Ordering::SeqCst) != on {
        let error=unsafe {CGAssociateMouseAndMouseCursorPosition(if on {0} else {1})};
        ASSOCIATION_ERROR.store(error,Ordering::Relaxed);
        if error!=0 {return false;}
        DETACHED.store(on,Ordering::SeqCst);
    }
    // Freeze at the departure position. Relocating a detached source changes
    // the next native delta: real reports contained hundreds of relocation
    // pixels despite only 3-5 unaccelerated device units. Remote motion has no
    // dependence on this absolute position, so no remote warp is necessary.

    // CGDisplayHideCursor/ShowCursor are REFERENCE-COUNTED: two hides need two
    // shows or the cursor stays hidden (and, being app-scoped, only reappears
    // when kayiver isn't frontmost). Crossing onto the tablet used to hide twice
    // — once from the capture thread, once from tablet control — but restore
    // once. Guard the hide/show so it's idempotent: exactly one of each.
    unsafe {
        if on {
            if !HIDDEN.swap(true, Ordering::SeqCst) {
                HIDE_ERROR.store(CGDisplayHideCursor(CGMainDisplayID()),Ordering::Relaxed);
            }
            // OS event deltas remain the movement contract while absolute
            // source coordinates are frozen. Never infer motion from parking.
        } else {
            if HIDDEN.swap(false, Ordering::SeqCst) {
                SHOW_ERROR.store(CGDisplayShowCursor(CGMainDisplayID()),Ordering::Relaxed);
            }
        }
    }
    true
}

// ------------------------------------------------------------- capture ----

struct CaptureState {
    ctl: Arc<CaptureCtl>,
    tx: UnboundedSender<Captured>,
    tap: CFMachPortRef,
    esc_downs: [Option<Instant>; 2],
    motion_position: Option<CGPoint>,
    motion_generation: u64,
    local_warp_reference: Option<super::source_motion::ReturnWarp>,

}

pub fn start_capture(ctl: Arc<CaptureCtl>, tx: UnboundedSender<Captured>) -> Result<()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

    std::thread::Builder::new()
        .name("kayiver-capture".into())
        .spawn(move || unsafe {
            CGAssociateMouseAndMouseCursorPosition(1);
            background_cursor_control();
            let state = Box::into_raw(Box::new(CaptureState {
                ctl,
                tx,
                tap: std::ptr::null_mut(),
                esc_downs: [None, None],
                motion_position: None,
                motion_generation: 0,
                local_warp_reference: None,
            }));

            let mask: u64 = [
                ET_LEFT_DOWN, ET_LEFT_UP, ET_RIGHT_DOWN, ET_RIGHT_UP, ET_MOVED, ET_LEFT_DRAG,
                ET_RIGHT_DRAG, ET_KEY_DOWN, ET_KEY_UP, ET_FLAGS, ET_SYS_DEFINED, ET_SCROLL,
                ET_OTHER_DOWN, ET_OTHER_UP, ET_OTHER_DRAG,
            ]
            .iter()
            .fold(0u64, |m, t| m | (1u64 << t));

            let tap = CGEventTapCreate(TAP_SESSION, TAP_HEAD_INSERT, TAP_OPT_DEFAULT, mask, tap_callback, state as *mut c_void);
            if tap.is_null() {
                let _ = ready_tx.send(Err(anyhow::anyhow!(
                    "CGEventTapCreate failed — grant Accessibility & Input Monitoring permissions (see `kayiver doctor`)"
                )));
                return;
            }
            (*state).tap = tap;

            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            let _ = ready_tx.send(Ok(()));
            CFRunLoopRun();
        })?;

    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow::anyhow!("capture thread did not start"))?
}

static REMOTE_SUPPRESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PHYSICAL_REMOTE_SUPPRESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SUPPRESSION_ERROR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static WARP_ERROR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
pub fn mouse_delivery_status()->serde_json::Value {
    serde_json::json!({"tap_location":"session","cursor_detached_requested":DETACHED.load(Ordering::SeqCst),"association_error":ASSOCIATION_ERROR.load(Ordering::Relaxed),"remote_suppressed":REMOTE_SUPPRESSED.load(Ordering::Relaxed),
        "physical_remote_suppressed":PHYSICAL_REMOTE_SUPPRESSED.load(Ordering::Relaxed),
        "suppression_error":SUPPRESSION_ERROR.load(Ordering::Relaxed),"warp_error":WARP_ERROR.load(Ordering::Relaxed),"hide_error":HIDE_ERROR.load(Ordering::Relaxed),"show_error":SHOW_ERROR.load(Ordering::Relaxed),"cursor_hidden_requested":HIDDEN.load(Ordering::Relaxed),"background_cursor_control":background_cursor_control()})
}
unsafe fn contain_remote_motion(event:CGEventRef)->CGEventRef {
    if super::motion_trace::native_enabled() {
        let p=CGEventGetLocation(event);
        super::motion_trace::record_native(super::motion_trace::NativeSample {
            stage:"suppressed",timestamp:CGEventGetTimestamp(event),source_pid:CGEventGetIntegerValueField(event,41),remote:true,
            position:(p.x,p.y),delta:(CGEventGetIntegerValueField(event,F_MOUSE_DELTA_X) as f64,CGEventGetIntegerValueField(event,F_MOUSE_DELTA_Y) as f64),
            unaccelerated:(CGEventGetDoubleValueField(event,170),CGEventGetDoubleValueField(event,171)),
        });
    }
    // The physical source is detached at entry. Never reposition it per
    // report: repeated warps perturb the source pipeline and can visibly
    // correct movement that has already reached the native cursor.

    REMOTE_SUPPRESSED.fetch_add(1,Ordering::Relaxed);
    if CGEventGetIntegerValueField(event,41)==0 && (CGEventGetDoubleValueField(event,170)!=0.0 || CGEventGetDoubleValueField(event,171)!=0.0) {
        PHYSICAL_REMOTE_SUPPRESSED.fetch_add(1,Ordering::Relaxed);
    }
    // This same callback computed the motion and its ownership. There is no
    // second tap, event identity transfer, or delayed forwarding-state read.
    std::ptr::null_mut()
}

unsafe extern "C" fn tap_callback(_proxy: *mut c_void, etype: u32, event: CGEventRef, user: *mut c_void) -> CGEventRef {
    let state = &mut *(user as *mut CaptureState);

    if etype == ET_TAP_DISABLED_TIMEOUT || etype == ET_TAP_DISABLED_INPUT {
        // macOS disables taps it thinks are too slow; recover immediately.
        CGEventTapEnable(state.tap, true);
        return event;
    }

    // Our own injected events: pass straight through, untouched. Must come
    // before the hotkey checks and the forwarding translate, or a machine
    // being driven by its peer would echo every event back.
    if CGEventGetIntegerValueField(event, F_SOURCE_USER_DATA) == TAG_OURS
        || CGEventGetIntegerValueField(event,41)==std::process::id() as i64 {
        return event;
    }

    // Shared-monitor hotkey (Cmd+Alt+M) works in both modes: the tap sees
    // every physical key regardless of where the cursor currently lives.
    if etype == ET_KEY_DOWN && state.ctl.shared_hotkey.load(Ordering::Relaxed) {
        const VK_M: i64 = 46;
        let flags = CGEventGetFlags(event);
        if CGEventGetIntegerValueField(event, F_KEYCODE) == VK_M
            && flags & FLAG_CMD != 0
            && flags & FLAG_ALT != 0
        {
            let _ = state.tx.send(Captured::SharedHotkey);
            return std::ptr::null_mut(); // swallow the keystroke
        }
    }

    // Tablet-control hotkey (Cmd+Alt+T): toggle control of the Android tablet.
    if etype == ET_KEY_DOWN {
        const VK_T: i64 = 17;
        let flags = CGEventGetFlags(event);
        if CGEventGetIntegerValueField(event, F_KEYCODE) == VK_T
            && flags & FLAG_CMD != 0
            && flags & FLAG_ALT != 0
        {
            let _ = state.tx.send(Captured::TabletHotkey);
            return std::ptr::null_mut();
        }
    }

    let ctl = state.ctl.clone();
    // Local system-defined events belong to macOS. Converting one in the tap
    // can enter AppKit's input-method machinery on the wrong thread.
    if etype == ET_SYS_DEFINED && !ctl.forwarding.load(Ordering::SeqCst) { return event; }
    let moving = matches!(etype, ET_MOVED | ET_LEFT_DRAG | ET_RIGHT_DRAG | ET_OTHER_DRAG);
    if ctl.driven.load(Ordering::SeqCst) {
        if moving && (CGEventGetIntegerValueField(event, F_MOUSE_DELTA_X) != 0
            || CGEventGetIntegerValueField(event, F_MOUSE_DELTA_Y) != 0
            || CGEventGetDoubleValueField(event, 170) != 0.0
            || CGEventGetDoubleValueField(event, 171) != 0.0) {
            ctl.local_mouse_priority.record(&state.tx);
        }
        if ctl.local_mouse_priority.active() { return event; }
    }
    let _motion = ctl.motion_gate.lock().unwrap();
    let forwarding = ctl.forwarding.load(Ordering::SeqCst);
    if ctl.driven.load(Ordering::SeqCst) {
        if etype==ET_KEY_DOWN {let vk=CGEventGetIntegerValueField(event,F_KEYCODE) as u16;check_panic(state,vk);}
        return std::ptr::null_mut();
    }

    if matches!(etype,ET_FLAGS|ET_SCROLL|ET_KEY_DOWN|ET_KEY_UP) {
        // Repair missed/duplicate flagsChanged events before the dependent
        // key or wheel event is stamped and forwarded. No polling or motion
        // hot-path work is needed; this event carries its ordered flags.
        super::capture_macos_modifiers(&ctl,&state.tx,CGEventGetFlags(event));
    }

    if moving {
        if ctl.driven.load(Ordering::SeqCst) {return std::ptr::null_mut();}
        let p=CGEventGetLocation(event);
        {
            let mut nav=ctl.navigation.lock().unwrap();
            if nav.generation!=state.motion_generation {
                state.motion_generation=nav.generation;
                state.motion_position=None;
                state.local_warp_reference=None;
            }
            if !forwarding && state.local_warp_reference.is_none()
                && nav.local_interior(kayiver_core::motion::Point::new(p.x,p.y)) {
                state.motion_position=Some(p);
                ctl.local_motion_fast.fetch_add(1,Ordering::Relaxed);
                return event;
            }
        }
        ctl.local_motion_routed.fetch_add(1,Ordering::Relaxed);
        let raw=kayiver_core::motion::Point::new(CGEventGetIntegerValueField(event,F_MOUSE_DELTA_X) as f64,CGEventGetIntegerValueField(event,F_MOUSE_DELTA_Y) as f64);
        let unaccelerated=kayiver_core::motion::Point::new(CGEventGetDoubleValueField(event,170),CGEventGetDoubleValueField(event,171));
        if !super::source_motion::physical_motion(raw,unaccelerated) {
            if forwarding {
                return contain_remote_motion(event);
            } else if state.local_warp_reference.is_none() {
                state.motion_position=Some(p);
                ctl.navigation.lock().unwrap().native_reposition(kayiver_core::motion::Point::new(p.x,p.y));
            }
            return event;
        }
        let previous=state.motion_position;
        let native=kayiver_core::motion::Point::new(p.x,p.y);
        let rebasing=!forwarding && state.local_warp_reference.is_some();
        // OS displacement is independent of the frozen native position.
        // Native coordinates keep local subpixels; remote reports use only the
        // OS displacement, independent of the parking coordinate phase.
        let reference=previous.map(|o|kayiver_core::motion::Point::new(o.x,o.y));
        let (native,delta,settled)=if let Some(destination)=state.local_warp_reference.as_mut().filter(|_|!forwarding) {
            destination.consume(CGEventGetTimestamp(event), native, raw)
        } else {(native,super::source_motion::screen_delta(native,reference,raw,forwarding),true)};
        if super::motion_trace::native_enabled() && (delta.x!=0.0 || delta.y!=0.0) {
            super::motion_trace::record_native(super::motion_trace::NativeSample {
                stage:"captured",timestamp:CGEventGetTimestamp(event),source_pid:CGEventGetIntegerValueField(event,41),remote:forwarding,position:(p.x,p.y),
                delta:(raw.x,raw.y),
                unaccelerated:(unaccelerated.x,unaccelerated.y),
            });
        }
        if forwarding && delta.x==0.0 && delta.y==0.0 {return contain_remote_motion(event);}
        let result=super::route_motion_precise(&ctl,&state.tx,native,delta,true);
        if ctl.forwarding.load(Ordering::SeqCst) {
            state.motion_position=Some(p);
            state.local_warp_reference=None;
            return contain_remote_motion(event);
        }
        if let Some((position,remainder))=result.resume {
            if super::motion_trace::native_enabled() {
                super::motion_trace::record_native(super::motion_trace::NativeSample {
                    stage:"resumed",timestamp:CGEventGetTimestamp(event),source_pid:CGEventGetIntegerValueField(event,41),remote:false,
                    position:(position.x,position.y),delta:(remainder.x,remainder.y),unaccelerated:(unaccelerated.x,unaccelerated.y),
                });
            }
            let point=CGPoint{x:position.x,y:position.y};
            // Quartz folds this one relocation into the next physical delta.
            // Fence queued reports by their capture timestamp and remove only
            // that relocation, preserving the source acceleration.
            extern "C" {fn mach_absolute_time()->u64; fn mach_timebase_info(info:*mut [u32;2])->i32;}
            let mut timebase=[0u32;2];mach_timebase_info(&mut timebase);
            prepare_local_warp();
            WARP_ERROR.store(CGWarpMouseCursorPosition(point),Ordering::Relaxed);
            let cutoff=(mach_absolute_time() as u128*timebase[0] as u128/timebase[1] as u128) as u64;
            if super::motion_trace::native_enabled() {
                super::motion_trace::record_native(super::motion_trace::NativeSample {stage:"return_warp",timestamp:cutoff,source_pid:CGEventGetIntegerValueField(event,41),remote:false,position:(p.x,p.y),delta:(position.x-p.x,position.y-p.y),unaccelerated:(0.0,0.0)});
            }
            let error=CGAssociateMouseAndMouseCursorPosition(1);
            ASSOCIATION_ERROR.store(error,Ordering::Relaxed);
            CGEventSetLocation(event,point);
            CGEventSetIntegerValueField(event,F_MOUSE_DELTA_X,remainder.x.round() as i64);
            CGEventSetIntegerValueField(event,F_MOUSE_DELTA_Y,remainder.y.round() as i64);
            state.motion_position=Some(p);
            state.local_warp_reference=Some(super::source_motion::ReturnWarp::new(kayiver_core::motion::Point::new(p.x,p.y),position,cutoff));
            return event;
        }
        if rebasing {
            let position=ctl.navigation.lock().unwrap().location.as_ref().map(|l|l.point);
            if let Some(position)=position {
                let point=CGPoint{x:position.x,y:position.y};
                if !settled {CGEventSetLocation(event,point);}
                CGEventSetIntegerValueField(event,F_MOUSE_DELTA_X,delta.x.round() as i64);
                CGEventSetIntegerValueField(event,F_MOUSE_DELTA_Y,delta.y.round() as i64);
                if settled {state.local_warp_reference=None;}
            } else {state.local_warp_reference=None;}
        }
        state.motion_position=Some(p);
        if result.handled {return std::ptr::null_mut();}
        return event;
    }


    // Forwarding mode: translate, ship, swallow.
    let captured = match etype {
        ET_LEFT_DOWN => Some(InputEvent::MouseButton { button: MouseButton::Left, pressed: true }),
        ET_LEFT_UP => Some(InputEvent::MouseButton { button: MouseButton::Left, pressed: false }),
        ET_RIGHT_DOWN => Some(InputEvent::MouseButton { button: MouseButton::Right, pressed: true }),
        ET_RIGHT_UP => Some(InputEvent::MouseButton { button: MouseButton::Right, pressed: false }),
        ET_OTHER_DOWN | ET_OTHER_UP => {
            let n = CGEventGetIntegerValueField(event, F_MOUSE_BUTTON);
            let button = match n {
                2 => MouseButton::Middle,
                3 => MouseButton::X1,
                4 => MouseButton::X2,
                _ => MouseButton::Middle,
            };
            Some(InputEvent::MouseButton { button, pressed: etype == ET_OTHER_DOWN })
        }
        ET_SCROLL => {
            let dy = CGEventGetIntegerValueField(event, F_SCROLL_AXIS1) as i32;
            let dx = CGEventGetIntegerValueField(event, F_SCROLL_AXIS2) as i32;
            Some(InputEvent::Wheel { dx: dx * 120, dy: dy * 120 })
        }
        ET_KEY_DOWN | ET_KEY_UP => {
            let vk = CGEventGetIntegerValueField(event, F_KEYCODE) as u16;
            let pressed = etype == ET_KEY_DOWN;
            if pressed && check_panic(state, vk) {
                return std::ptr::null_mut();
            }
            keymap::native_to_hid(vk).map(|key| InputEvent::Key { key, pressed })
        }
        ET_FLAGS => {
            // Ordinary modifiers were reconciled from this event's flags.
            let vk = CGEventGetIntegerValueField(event, F_KEYCODE) as u16;
            if let Some(key) = keymap::native_to_hid(vk) {
                if key == keymap::HID_CAPSLOCK {
                    // Caps lock fires a SINGLE flagsChanged per press (state
                    // toggle), not a press/release pair. The held-set model
                    // then alternated press/release across separate presses,
                    // and Windows (which toggles on key-down only) reacted to
                    // every OTHER press. Send a full pair per event instead.
                    super::capture_input(&ctl,&state.tx,InputEvent::Key {key,pressed:true});
                    Some(InputEvent::Key { key, pressed: false })
                } else {None}
            } else {
                None
            }
        }
        ET_SYS_DEFINED => {
            if forwarding { forward_media_event(event, ctl.clone(), state.tx.clone()); }
            None
        }
        _ => None,
    };

    if let Some(ev) = captured {
        super::capture_input(&ctl,&state.tx,ev);
    }
    if forwarding {std::ptr::null_mut()}else{event} // swallow only remote control
}

/// Extract media key (`0x0100 | nx_key`) and press state from an NSSystemDefined (type 14) event.
unsafe fn parse_media_event(_main: objc2::MainThreadMarker, event: CGEventRef) -> Option<(u16, bool)> {
    use objc2::{class, msg_send, runtime::AnyObject};
    objc2::rc::autoreleasepool(|_| {
        let ns_event: *mut AnyObject = msg_send![class!(NSEvent), eventWithCGEvent: event];
        if ns_event.is_null() {
            return None;
        }
        let subtype: i16 = msg_send![ns_event, subtype];
        if subtype != 8 {
            return None;
        }
        let data1: isize = msg_send![ns_event, data1];
        let nx_key = ((data1 >> 16) & 0xFFFF) as u16;
        let key_state = ((data1 >> 8) & 0xFF) as u8;
        let pressed = match key_state {
            0x0A => true,
            0x0B => false,
            _ => return None,
        };
        Some((0x0100 | nx_key, pressed))
    })
}

unsafe fn forward_media_event(event: CGEventRef, ctl: Arc<CaptureCtl>, tx: UnboundedSender<Captured>) {
    let event = CGEventCreateCopy(event);
    if event.is_null() { return; }
    let event_ptr = event as usize;
    let generation = ctl.navigation.lock().unwrap().generation;
    dispatch2::DispatchQueue::main().exec_async(move || {
        let event = event_ptr as CGEventRef;
        let parsed = objc2::MainThreadMarker::new().and_then(|main| parse_media_event(main, event));
        CFRelease(event);
        let Some((vk, pressed)) = parsed else { return };
        let Some(key) = keymap::native_to_hid(vk) else { return };
        let Ok(_motion) = ctl.motion_gate.try_lock() else { return };
        let Ok(nav) = ctl.navigation.try_lock() else { return };
        let current = nav.generation == generation && ctl.forwarding.load(Ordering::SeqCst);
        drop(nav);
        if current { super::capture_input(&ctl, &tx, InputEvent::Key { key, pressed }); }
    });
}



/// Triple-Esc within 900ms yanks input back to the host even if the remote
/// side is wedged.
unsafe fn check_panic(state: &mut CaptureState, vk: u16) -> bool {
    const ESC_VK: u16 = 53;
    if vk != ESC_VK {
        return false;
    }
    let now = Instant::now();
    let window = Duration::from_millis(900);
    let hit = matches!(
        (state.esc_downs[0], state.esc_downs[1]),
        (Some(a), Some(b)) if now.duration_since(a) < window && now.duration_since(b) < window
    );
    state.esc_downs[0] = state.esc_downs[1];
    state.esc_downs[1] = Some(now);
    if hit {
        state.ctl.forwarding.store(false, Ordering::SeqCst);
        set_forwarding_visuals(false);
        state.esc_downs = [None, None];
        let _ = state.tx.send(Captured::Panic);
    }
    hit
}

// ------------------------------------------------------------ injector ----

pub struct Injector {
    source: CGEventSourceRef,
    /// Native mouse button state, for choosing drag vs move event types.
    left_down: bool,
    right_down: bool,
    other_down: bool,
    flags: u64,
    down_keys: Vec<u16>, // HID
    down_buttons: Vec<MouseButton>,
    last_pos: CGPoint,
    last_click: Option<(Instant, CGPoint, i64)>,
}

// CGEventSourceRef/CGEventRef are used from the single client session task.
unsafe impl Send for Injector {}

impl Injector {
    pub fn new() -> Result<Self> {
        let source = unsafe { CGEventSourceCreate(SOURCE_HID_STATE) };
        if source.is_null() {
            bail!("CGEventSourceCreate failed — check Accessibility permission (`kayiver doctor`)");
        }
        // Our tap owns control arbitration. Synthetic handoff/button events
        // must never suppress the next physical report (including a drag).
        unsafe {
            CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0);
            CGEventSourceSetLocalEventsFilterDuringSuppressionState(source, 7, 0);
            CGEventSourceSetLocalEventsFilterDuringSuppressionState(source, 7, 1);
        }
        Ok(Injector {
            source,
            left_down: false,
            right_down: false,
            other_down: false,
            flags: 0,
            down_keys: Vec::new(),
            down_buttons: Vec::new(),
            last_pos: CGPoint { x: 0.0, y: 0.0 },
            last_click: None,
        })
    }

    fn post(&self, e: CGEventRef) {
        unsafe {
            if !e.is_null() {
                CGEventSetFlags(e, self.flags);
                // Stamp it as ours so our own capture tap skips it (see
                // F_SOURCE_USER_DATA): this machine may be capturing at the
                // same time it is being driven by a peer.
                CGEventSetIntegerValueField(e, F_SOURCE_USER_DATA, TAG_OURS);
                CGEventPost(TAP_HID, e);
                CFRelease(e);
            }
        }
    }

    /// Update button-event coordinates without posting a delayed mouse move.
    pub fn rebase_position(&mut self, x: i32, y: i32) {
        self.last_pos = CGPoint { x: x as f64, y: y as f64 };
    }

    pub fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> bool {
        let pos = CGPoint { x: x as f64, y: y as f64 };
        self.last_pos = pos;
        let (ty, button) = if self.left_down {
            (ET_LEFT_DRAG, 0)
        } else if self.right_down {
            (ET_RIGHT_DRAG, 1)
        } else if self.other_down {
            (ET_OTHER_DRAG, 2)
        } else {
            (ET_MOVED, 0)
        };
        unsafe {
            let e = CGEventCreateMouseEvent(self.source, ty, pos, button);
            if e.is_null() {return false;}
            // Preserve deltas for apps that read them (games, 3D tools).
            CGEventSetIntegerValueField(e, F_MOUSE_DELTA_X, dx as i64);
            CGEventSetIntegerValueField(e, F_MOUSE_DELTA_Y, dy as i64);
            self.post(e);
        }
        true
    }

    pub fn button(&mut self, b: MouseButton, pressed: bool) {
        let (ty, num) = match (b, pressed) {
            (MouseButton::Left, true) => (ET_LEFT_DOWN, 0),
            (MouseButton::Left, false) => (ET_LEFT_UP, 0),
            (MouseButton::Right, true) => (ET_RIGHT_DOWN, 1),
            (MouseButton::Right, false) => (ET_RIGHT_UP, 1),
            (MouseButton::Middle, p) => (if p { ET_OTHER_DOWN } else { ET_OTHER_UP }, 2),
            (MouseButton::X1, p) => (if p { ET_OTHER_DOWN } else { ET_OTHER_UP }, 3),
            (MouseButton::X2, p) => (if p { ET_OTHER_DOWN } else { ET_OTHER_UP }, 4),
        };
        match b {
            MouseButton::Left => self.left_down = pressed,
            MouseButton::Right => self.right_down = pressed,
            _ => self.other_down = pressed,
        }
        if pressed {
            if !self.down_buttons.contains(&b) {
                self.down_buttons.push(b);
            }
        } else {
            self.down_buttons.retain(|&x| x != b);
        }

        // Double-click detection: macOS relies on the click-state field.
        let click_state = if pressed {
            let now = Instant::now();
            let state = match self.last_click {
                Some((t, p, c))
                    if now.duration_since(t) < Duration::from_millis(500)
                        && (p.x - self.last_pos.x).abs() < 5.0
                        && (p.y - self.last_pos.y).abs() < 5.0 =>
                {
                    c + 1
                }
                _ => 1,
            };
            self.last_click = Some((now, self.last_pos, state));
            state
        } else {
            self.last_click.map(|(_, _, c)| c).unwrap_or(1)
        };

        unsafe {
            let e = CGEventCreateMouseEvent(self.source, ty, self.last_pos, num);
            CGEventSetIntegerValueField(e, F_MOUSE_CLICK_STATE, click_state);
            self.post(e);
        }
    }

    pub fn wheel(&mut self, dx: i32, dy: i32) {
        let lines_y = to_lines(dy);
        let lines_x = to_lines(dx);
        if lines_x == 0 && lines_y == 0 {
            return;
        }
        unsafe {
            let e = CGEventCreateScrollWheelEvent2(self.source, SCROLL_UNIT_LINE, 2, lines_y, lines_x, 0);
            self.post(e);
        }
    }

    pub fn key(&mut self, hid: u16, pressed: bool) {
        let Some(vk) = keymap::hid_to_native(hid) else { return };
        // Synthetic events need explicit modifier flags.
        let mask = match hid {
            keymap::HID_LSHIFT | keymap::HID_RSHIFT => FLAG_SHIFT,
            keymap::HID_LCTRL | keymap::HID_RCTRL => FLAG_CTRL,
            keymap::HID_LALT | keymap::HID_RALT => FLAG_ALT,
            keymap::HID_LGUI | keymap::HID_RGUI => FLAG_CMD,
            keymap::HID_CAPSLOCK => FLAG_CAPS,
            _ => 0,
        };
        if mask != 0 {
            if hid == keymap::HID_CAPSLOCK {
                if pressed {
                    self.flags ^= mask; // caps lock toggles
                }
            } else if pressed {
                self.flags |= mask;
            } else {
                self.flags &= !mask;
            }
        }
        if pressed {
            if !self.down_keys.contains(&hid) {
                self.down_keys.push(hid);
            }
        } else {
            self.down_keys.retain(|&k| k != hid);
        }
        if vk >= 0x0100 {
            dispatch2::DispatchQueue::main().exec_async(move || unsafe {
                use objc2::{class, msg_send, runtime::AnyObject};
                use objc2_foundation::NSPoint;
                objc2::rc::autoreleasepool(|_| {
                    let nx_key = (vk & 0xFF) as isize;
                    let key_state: isize = if pressed { 0x0A } else { 0x0B };
                    let data1: isize = (nx_key << 16) | (key_state << 8);
                    let flags: usize = (key_state as usize) << 8;
                    let ns_event: *mut AnyObject = msg_send![
                        class!(NSEvent),
                        otherEventWithType: 14usize,
                        location: NSPoint::new(0.0, 0.0),
                        modifierFlags: flags,
                        timestamp: 0.0f64,
                        windowNumber: 0isize,
                        context: std::ptr::null::<AnyObject>(),
                        subtype: 8i16,
                        data1: data1,
                        data2: -1isize
                    ];
                    if !ns_event.is_null() {
                        let cg_event: CGEventRef = msg_send![ns_event, CGEvent];
                        if !cg_event.is_null() {
                            CGEventSetIntegerValueField(cg_event, F_SOURCE_USER_DATA, TAG_OURS);
                            CGEventPost(TAP_HID, cg_event);
                        }
                    }
                });
            });
            return;
        }
        unsafe {
            let e = CGEventCreateKeyboardEvent(self.source, vk, pressed);
            self.post(e);
        }
    }

    /// Belt-and-braces: release anything still held (host also sends explicit
    /// releases on focus change, but a dropped connection skips those).
    pub fn release_all(&mut self) {
        for hid in std::mem::take(&mut self.down_keys) {
            self.key(hid, false);
        }
        for b in std::mem::take(&mut self.down_buttons) {
            self.button(b, false);
        }
        self.flags = 0;
    }
}

fn to_lines(v: i32) -> i32 {
    if v == 0 {
        0
    } else {
        let lines = (v as f32 / 120.0).round() as i32;
        if lines == 0 {
            v.signum()
        } else {
            lines
        }
    }
}

// ------------------------------------------------------ clipboard / urls ----

/// Read the general clipboard as text — straight from NSPasteboard.
/// (pbpaste/pbcopy decode their byte streams through the process LOCALE; in
/// a launchd environment with no LANG that turned UTF-8 Turkish into
/// MacRoman mojibake: "ö" arrived as "√∂". NSString has no such step.)
pub fn get_clipboard() -> Option<String> {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;
    unsafe {
        let pb = NSPasteboard::generalPasteboard();
        let ty = NSString::from_str("public.utf8-plain-text");
        // Read the RAW bytes and decode UTF-8 ourselves: stringForType runs
        // the data through a pasteboard flavor conversion that decoded the
        // UTF-8 payload as MacRoman ("ö" became "√∂") for some writers
        // (pbcopy's legacy flavor among them).
        if let Some(data) = pb.dataForType(&ty) {
            if let Ok(s) = String::from_utf8(data.to_vec()) {
                return Some(s);
            }
        }
        pb.stringForType(&ty).map(|s| s.to_string())
    }
}

/// Replace the general clipboard with `text` — straight to NSPasteboard.
pub fn set_clipboard(text: &str) {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;
    unsafe {
        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents();
        let ty = NSString::from_str("public.utf8-plain-text");
        let _ = pb.setString_forType(&NSString::from_str(text), &ty);
    }
}

/// If a link is currently being dragged, return its URL. Reads the system drag
/// pasteboard, which browsers populate with `public.url` when you drag a link
/// or a tab. `None` when nothing URL-like is on it.
pub fn drag_url() -> Option<String> {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;
    unsafe {
        let name = NSString::from_str("Apple CFPasteboard drag");
        let pb = NSPasteboard::pasteboardWithName(&name);
        for ty in ["public.url", "public.utf8-plain-text"] {
            let t = NSString::from_str(ty);
            if let Some(s) = pb.stringForType(&t) {
                let st = s.to_string();
                let trimmed = st.trim();
                if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    }
}

/// Open a URL in the default browser.
pub fn open_url(url: &str) {
    let _ = std::process::Command::new("open").arg(url).spawn();
}

/// Highlight / reveal a file in the file manager (Finder on macOS).
pub fn reveal_path(path: &str) {
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
}

fn percent_decode(s: &str) -> String {
    let mut bytes = Vec::new();
    let mut iter = s.as_bytes().iter().copied();
    while let Some(b) = iter.next() {
        if b == b'%' {
            if let (Some(h1), Some(h2)) = (iter.next(), iter.next()) {
                let hex_str = [h1, h2];
                if let Ok(s) = std::str::from_utf8(&hex_str) {
                    if let Ok(val) = u8::from_str_radix(s, 16) {
                        bytes.push(val);
                        continue;
                    }
                }
            }
        }
        bytes.push(b);
    }
    String::from_utf8(bytes).unwrap_or_else(|_| s.to_string())
}

/// Return all copied local files or folders from the clipboard.
pub fn get_clipboard_files() -> Vec<String> {
    if let Some(files) = arboard::Clipboard::new()
        .ok()
        .and_then(|mut c| c.get().file_list().ok())
    {
        let valid: Vec<String> = files
            .into_iter()
            .filter(|p| p.exists())
            .filter_map(|p| p.to_str().map(str::to_owned))
            .collect();
        if !valid.is_empty() {
            return valid;
        }
    }
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;
    let pb = NSPasteboard::generalPasteboard();
    let ty = NSString::from_str("public.file-url");
    let mut out = Vec::new();
    if let Some(items) = pb.pasteboardItems() {
        for item in items.iter() {
            if let Some(s) = item.stringForType(&ty) {
                let st = s.to_string();
                if let Some(rest) = st.strip_prefix("file://") {
                    let decoded = percent_decode(rest);
                    if std::path::Path::new(&decoded).exists() && !out.contains(&decoded) {
                        out.push(decoded);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(s) = pb.stringForType(&ty) {
            let st = s.to_string();
            if let Some(rest) = st.strip_prefix("file://") {
                let decoded = percent_decode(rest);
                if std::path::Path::new(&decoded).exists() {
                    out.push(decoded);
                }
            }
        }
    }
    out
}

/// If a file was copied (e.g. in Finder), return its local file path.
pub fn get_clipboard_file() -> Option<String> {
    let files = get_clipboard_files();
    if files.len() == 1 {
        files.into_iter().next()
    } else {
        None
    }
}

/// Monotonic clipboard change counter (cheap; avoids reading the whole
/// clipboard every poll). Bumps on any change by any app.
pub fn clipboard_seq() -> u64 {
    use objc2_app_kit::NSPasteboard;
    NSPasteboard::generalPasteboard().changeCount() as u64
}
