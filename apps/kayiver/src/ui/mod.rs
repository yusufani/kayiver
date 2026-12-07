//! `kayiver ui` — the layout editor.
//!
//! A deliberately tiny, dependency-free HTTP server bound to localhost only,
//! serving one embedded page (`index.html`). The page arranges machines by
//! drag & drop and POSTs the resulting edge links, which are written to
//! config.toml; a running host hot-reloads the layout within ~2 s.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use kayiver_core::config::Config;
use kayiver_core::layout::Link;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::warn;

const INDEX_HTML: &str = include_str!("index.html");
pub const UI_PORT: u16 = 24818;

/// Live status the running host publishes for the editor to render
/// (connection dots, latency, which machine currently has the cursor).
#[derive(Default, Clone)]
pub struct PeerLive {
    pub connected: bool,
    pub rtt_ms: Option<f64>,
    /// Worst RTT sample over the trailing 10s — makes latency spikes (e.g.
    /// Wi-Fi radio wake-ups) visible even between status polls.
    pub rtt_max_ms: Option<f64>,
    rtt_max_at: Option<std::time::Instant>,
    /// This side's socket address for the live session ("ip:port").
    pub local_addr: Option<String>,
    /// The peer's socket address for the live session.
    pub remote_addr: Option<String>,
    /// Human label for the interface the session rides ("Wi-Fi (en0)",
    /// "USB 10/100/1000 LAN (en8) · kablo").
    pub link_label: Option<String>,
    /// Per-monitor "is a built-in laptop panel" flags the peer reported.
    pub builtin: Vec<bool>,
    pub monitor_details: Vec<kayiver_core::proto::MonitorDetails>,
    monitor_identities: Vec<(String, kayiver_core::proto::Rect)>,
}

/// Commands the editor (or `kayiver monitor`) sends to the running host router.
pub enum UiCmd {
    SetSharedOwner(String),
    SharedPreset { request: PresetRequest, reply: tokio::sync::oneshot::Sender<Result<()>> },
    /// Enter (true) or leave (false) tablet control: forward the keyboard/mouse
    /// to the connected Android device instead of the local desktop.
    TabletControl(bool),
    /// Tell `peer` to reconnect to us at `addr` (path picked in the editor).
    UseAddr { peer: String, addr: String },
    /// The editor's desk arrangement for `machine`'s monitors (its own
    /// coordinates): pushed to that peer, or applied here if it is us.
    Arrange { machine: String, monitors: Vec<kayiver_core::proto::Rect> },
    /// Accept a quick share file transfer from `peer` for offer `id`.
    QuickShareAccept { peer: String, id: u64 },
    /// Dismiss the active quick share prompt.
    QuickShareDismiss,
    /// A new peer was paired via the GUI; start dialing/connecting immediately.
    PeerPaired(String),
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PresetRequest {
    Save(kayiver_core::config::SharedPreset),
    Apply { name: String },
    Delete { name: String },
}

pub fn validate_preset(preset: &kayiver_core::config::SharedPreset, cfg: &Config, peer: &str) -> Result<()> {
    anyhow::ensure!(
        !preset.name.is_empty() && preset.name.trim() == preset.name
            && preset.name.chars().count() <= 48 && !preset.name.chars().any(char::is_control),
        "invalid preset name"
    );
    let keys: std::collections::BTreeSet<_> = cfg.shared_panels().map(|panel| panel.preset_key(peer)).collect();
    anyhow::ensure!(
        !keys.is_empty() && keys.len() == cfg.shared_panels().count()
            && preset.owners.keys().eq(keys.iter())
            && preset.owners.values().all(|owner| owner == &cfg.name || owner == peer),
        "the preset must assign every shared screen to one of its computers"
    );
    Ok(())
}

#[derive(Debug, serde::Deserialize)]
pub struct PresetMenuItem {
    pub name: String,
    pub active: bool,
}

#[cfg(any(target_os = "macos", all(target_os = "windows", not(feature = "sim"))))]
pub fn preset_menu_items() -> Vec<PresetMenuItem> {
    let Ok((200, body)) = local_api("GET", "/api/presets", None) else { return Vec::new() };
    serde_json::from_str(&body).unwrap_or_default()
}

#[cfg(any(target_os = "macos", all(target_os = "windows", not(feature = "sim"))))]
pub fn apply_preset_from_menu(name: String) {
    if let Ok(body) = serde_json::to_string(&PresetRequest::Apply { name }) {
        if let Ok((code, message)) = local_api("POST", "/api/presets", Some(&body)) {
            if code != 200 { warn!("could not apply preset: {message}"); }
        }
    }
}

#[derive(Default)]
struct PairUiState {
    active_code: Option<(String, std::time::Instant)>,
    last_paired_peer: Option<String>,
    last_error: Option<String>,
}

static PAIR_STATE: OnceLock<Mutex<PairUiState>> = OnceLock::new();

fn pair_state() -> &'static Mutex<PairUiState> {
    PAIR_STATE.get_or_init(|| Mutex::new(PairUiState::default()))
}

const PAIR_CODE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Atomically consume the active GUI pairing code (SPAKE2 codes are single-use).
pub fn take_active_pair_code() -> Option<String> {
    let mut st = pair_state().lock().unwrap();
    let (code, created) = st.active_code.take()?;
    if created.elapsed() <= PAIR_CODE_TTL {
        Some(code)
    } else {
        None
    }
}

/// Record the outcome of an inbound GUI pairing attempt.
pub fn record_pair_result(result: std::result::Result<String, String>) {
    let mut st = pair_state().lock().unwrap();
    match result {
        Ok(peer) => {
            st.last_paired_peer = Some(peer);
            st.last_error = None;
        }
        Err(err) => {
            st.last_error = Some(err);
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ActiveQuickShare {
    pub peer: String,
    pub id: u64,
    pub payload: kayiver_core::proto::QuickSharePayload,
    pub status: String, // "pending", "done", "error"
    pub message: Option<String>,
}

type QuickShareNotifier = Box<dyn Fn(ActiveQuickShare) + Send + Sync>;
static QUICKSHARE_NOTIFIER: OnceLock<QuickShareNotifier> = OnceLock::new();

pub fn register_quickshare_notifier(f: impl Fn(ActiveQuickShare) + Send + Sync + 'static) {
    let _ = QUICKSHARE_NOTIFIER.set(Box::new(f));
}

pub fn present_quick_share(peer: String, offer: kayiver_core::proto::QuickShareOffer) {
    let item = ActiveQuickShare {
        peer,
        id: offer.id,
        payload: offer.payload,
        status: "pending".into(),
        message: None,
    };
    live().lock().unwrap().quick_share = Some(item.clone());
    if let Some(cb) = QUICKSHARE_NOTIFIER.get() {
        cb(item);
    }
}

pub fn complete_quick_share_file(peer:&str,id: u64, success: bool, message: Option<String>) {
    let mut s = live().lock().unwrap();
    if let Some(qs) = &mut s.quick_share {
        if qs.id == id && qs.peer==peer {
            qs.status = if success { "done".into() } else { "error".into() };
            qs.message = message.clone();
            let item = qs.clone();
            drop(s);
            if let Some(cb) = QUICKSHARE_NOTIFIER.get() {
                cb(item);
            }
        }
    }
}

pub fn dismiss_quick_share() {
    live().lock().unwrap().quick_share = None;
}

pub fn get_quick_share() -> Option<ActiveQuickShare> {
    live().lock().unwrap().quick_share.clone()
}

/// Expose actual capture geometry for diagnosing crossing failures.
pub fn set_capture(ctl: std::sync::Arc<crate::platform::CaptureCtl>) {
    live().lock().unwrap().capture = Some(ctl);
}

/// Hand a command to the running router (false if none is running).
pub fn send_cmd(cmd: UiCmd) -> bool {
    live().lock().unwrap().cmd.as_ref().map(|tx| tx.send(cmd).is_ok()).unwrap_or(false)
}

#[derive(Default)]
pub struct LiveState {
    capture: Option<std::sync::Arc<crate::platform::CaptureCtl>>,
    pub running: bool,
    pub focus: Option<String>,
    pub peers: HashMap<String, PeerLive>,
    /// Shared-monitor live state (host only).
    pub shared_configured: bool,
    pub shared_peer: Option<String>,
    pub shared_owner: Option<String>,
    pub shared_error: Option<String>,
    /// Client: last connection failure details (None while connected).
    pub link_error: Option<String>,
    /// Successful local recovery is a temporary notice, not a broken link.
    control_notice: Option<(String, std::time::Instant)>,
    /// Channel into the router; present while a host is running.
    pub cmd: Option<tokio::sync::mpsc::UnboundedSender<UiCmd>>,
    /// Client: the host's editor view (StateSync payload). The client's
    /// editor serves this so both machines show the same map.
    pub synced_state: Option<String>,
    /// Active quick share prompt (URL or file).
    pub quick_share: Option<ActiveQuickShare>,
}

static LIVE: OnceLock<Mutex<LiveState>> = OnceLock::new();

fn live() -> &'static Mutex<LiveState> {
    LIVE.get_or_init(|| Mutex::new(LiveState::default()))
}

pub struct TraySnapshot {
    pub running: bool,
    pub peers: Vec<(String,bool,Option<f64>)>,
}
/// The in-process tray only needs connection/RTT fields. Do not make it call
/// the full diagnostic API (cursor, TCC checks and interface enumeration).
pub fn tray_snapshot() -> Option<TraySnapshot> {
    let state=live().lock().unwrap();
    state.capture.as_ref()?;
    Some(TraySnapshot {running:state.running,peers:state.peers.iter()
        .map(|(name,p)|(name.clone(),p.connected,p.rtt_ms)).collect()})
}

/// Called by the host once, to mark that a live session router exists.
pub fn mark_running() {
    live().lock().unwrap().running = true;
}

pub fn set_connected(peer: &str, connected: bool) {
    let mut s = live().lock().unwrap();
    let e = s.peers.entry(peer.to_string()).or_default();
    e.connected = connected;
    if !connected {
        e.rtt_ms = None;
        e.rtt_max_ms = None;
        e.rtt_max_at = None;
    }
}

pub fn set_builtin(peer: &str, flags: Vec<bool>) {
    live().lock().unwrap().peers.entry(peer.to_string()).or_default().builtin = flags;
}

pub fn set_monitor_identities(peer: &str, monitors: Vec<(String, kayiver_core::proto::Rect)>) {
    live().lock().unwrap().peers.entry(peer.to_owned()).or_default().monitor_identities = monitors;
}

pub fn monitor_id_for(
    monitors: &[(String, kayiver_core::proto::Rect)],
    rect: kayiver_core::proto::Rect,
) -> Option<String> {
    let mut matches = monitors.iter().filter(|(_, r)| *r == rect);
    let (id, _) = matches.next()?;
    (matches.next().is_none() && !id.starts_with("legacy-")).then(|| id.clone())
}

pub fn set_monitor_details(peer: &str, details: Vec<kayiver_core::proto::MonitorDetails>) {
    live().lock().unwrap().peers.entry(peer.to_owned()).or_default().monitor_details = details;
}

pub fn builtin_of(peer: &str) -> Vec<bool> {
    live().lock().unwrap().peers.get(peer).map(|p| p.builtin.clone()).unwrap_or_default()
}

pub fn set_rtt(peer: &str, rtt_ms: f64) {
    let mut s = live().lock().unwrap();
    let p = s.peers.entry(peer.to_string()).or_default();
    p.rtt_ms = Some(rtt_ms);
    let now = std::time::Instant::now();
    let stale = p.rtt_max_at.map_or(true, |t| now.duration_since(t) > std::time::Duration::from_secs(10));
    if stale || p.rtt_max_ms.map_or(true, |m| rtt_ms > m) {
        p.rtt_max_ms = Some(rtt_ms);
        p.rtt_max_at = Some(now);
    }
}

/// Record which socket pair a peer's live session rides, so the editor can
/// show the actual path (Wi-Fi vs cable) instead of leaving the user to guess
/// why it lags.
pub fn set_link(peer: &str, local: Option<std::net::SocketAddr>, remote: Option<std::net::SocketAddr>) {
    let label = local.map(|a| iface_label(a.ip()));
    let mut s = live().lock().unwrap();
    let p = s.peers.entry(peer.to_string()).or_default();
    p.local_addr = local.map(|a| a.to_string());
    p.remote_addr = remote.map(|a| a.to_string());
    p.link_label = label;
}

/// Human label for the local interface owning `ip`: "Wi-Fi (en0)",
/// "USB 10/100/1000 LAN (en8) · kablo". Falls back to the bare device name
/// (or nothing) where the platform can't say.
fn iface_label(ip: std::net::IpAddr) -> String {
    let dev = iface_for_ip(ip);
    #[cfg(target_os = "macos")]
    {
        if let Some(dev) = &dev {
            let ports = std::process::Command::new("networksetup")
                .arg("-listallhardwareports")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let mut port_name = None;
            let mut current = None;
            for line in ports.lines() {
                if let Some(p) = line.strip_prefix("Hardware Port: ") {
                    current = Some(p.trim().to_string());
                } else if let Some(d) = line.strip_prefix("Device: ") {
                    if d.trim() == dev {
                        port_name = current.clone();
                    }
                }
            }
            let mut label = match port_name {
                Some(p) => format!("{p} ({dev})"),
                None => dev.clone(),
            };
            if matches!(ip, std::net::IpAddr::V4(v) if v.is_link_local()) {
                label.push_str(" · direct cable");
            }
            return label;
        }
    }
    let mut label = dev.unwrap_or_default();
    if matches!(ip, std::net::IpAddr::V4(v) if v.is_link_local()) {
        if !label.is_empty() {
            label.push_str(" · ");
        }
        label.push_str("direct cable");
    }
    label
}

/// Device name (en0, en8, …) owning `ip`, via `ifconfig` on macOS.
fn iface_for_ip(ip: std::net::IpAddr) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ifconfig").arg("-a").output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let needle = format!("inet {ip} ");
        let mut dev = None;
        for line in text.lines() {
            if !line.starts_with(['\t', ' ']) {
                dev = line.split(':').next().map(|s| s.to_string());
            } else if line.trim_start().starts_with(&needle.trim_start().to_string()) {
                return dev;
            }
        }
        None
    }
    // Everywhere else (Windows): ask the OS for its adapters. This used to
    // return None unconditionally, which was invisible while only the
    // listening machine drew a link widget — now both do, and an unnamed link
    // reads as "no link at all".
    #[cfg(not(target_os = "macos"))]
    {
        if_addrs::get_if_addrs()
            .ok()?
            .into_iter()
            .find(|i| i.ip() == ip)
            .map(|i| i.name)
    }
}

/// All local IPv4 addresses a client could dial for this host, labeled by
/// interface — the editor's path picker. Excludes loopback.
pub fn host_candidate_addrs(port: u16) -> Vec<(String, String)> {
    #[derive(Default)]
    struct Cache {
        port: u16,
        updated: Option<std::time::Instant>,
        refreshing: bool,
        addresses: Vec<(String,String)>,
    }
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Cache>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut state = cache.lock().unwrap();
    let refresh = !state.refreshing && (state.port != port || state.updated.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(30)));
    let addresses = if state.port == port {state.addresses.clone()} else {Vec::new()};
    if refresh {state.refreshing=true;}
    drop(state);
    if refresh {
        // UI polling shares the engine runtime. Never execute ifconfig and
        // networksetup there: they can stall every motion/network message.
        if std::thread::Builder::new().name("kayiver-link-labels".into()).spawn(move || {
            let addresses=scan_host_candidate_addrs(port);
            let mut state=cache.lock().unwrap();
            state.port=port;state.addresses=addresses;state.updated=Some(std::time::Instant::now());state.refreshing=false;
        }).is_err() {cache.lock().unwrap().refreshing=false;}
    }
    addresses
}

fn scan_host_candidate_addrs(port: u16) -> Vec<(String, String)> {
    #[cfg(target_os = "macos")]
    {
        let Some(out) = std::process::Command::new("ifconfig").arg("-a").output().ok() else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut dev: Option<String> = None;
        let mut found = Vec::new();
        for line in text.lines() {
            if !line.starts_with(['\t', ' ']) {
                dev = line.split(':').next().map(|s| s.to_string());
            } else if let Some(rest) = line.trim_start().strip_prefix("inet ") {
                if let Some(ips) = rest.split_whitespace().next() {
                    if let Ok(ip) = ips.parse::<std::net::Ipv4Addr>() {
                        if !ip.is_loopback() {
                            let _ = &dev;
                            found.push((
                                format!("{ip}:{port}"),
                                iface_label(std::net::IpAddr::V4(ip)),
                            ));
                        }
                    }
                }
            }
        }
        found
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = port;
        Vec::new()
    }
}

/// Client: store the host's pushed editor view.
pub fn set_synced_state(state: String) {
    live().lock().unwrap().synced_state = Some(state);
}

pub fn set_focus(focus: Option<String>) {
    live().lock().unwrap().focus = focus;
}

pub fn set_cmd_sender(tx: tokio::sync::mpsc::UnboundedSender<UiCmd>) {
    live().lock().unwrap().cmd = Some(tx);
}

/// Update shared-monitor config-derived state. `owner: None` keeps the
/// current owner untouched (used on config hot-reload).
pub fn set_shared_state(configured: bool, peer: Option<String>, owner: Option<String>) {
    let mut s = live().lock().unwrap();
    s.shared_configured = configured;
    s.shared_peer = peer;
    if owner.is_some() {
        s.shared_owner = owner;
    }
}

pub fn set_shared_owner(owner: Option<String>) {
    live().lock().unwrap().shared_owner = owner;
}

pub fn set_shared_error(err: Option<String>) {
    live().lock().unwrap().shared_error = err;
}

/// Client-side link diagnostics: why the last connect attempt failed
/// (which addresses were tried). None = connected / not applicable.
pub fn set_link_error(err: Option<String>) {
    live().lock().unwrap().link_error = err;
}

pub fn set_control_notice(reason: &str) {
    live().lock().unwrap().control_notice = Some((reason.to_owned(), std::time::Instant::now() + std::time::Duration::from_secs(6)));
}

fn current_control_notice(notice: &Option<(String, std::time::Instant)>, now: std::time::Instant) -> Option<&str> {
    notice.as_ref().filter(|(_, expires)| now < *expires).map(|(message, _)| message.as_str())
}

pub fn url() -> String {
    format!("http://127.0.0.1:{}", editor_port())
}

fn editor_port() -> u16 {
    #[cfg(feature = "sim")]
    if let Some(port) = std::env::var("KAYIVER_SIM_UI").ok().and_then(|value| value.parse().ok()) {
        return port;
    }
    UI_PORT
}

/// A one-shot crossing signal for the on-screen overlay animation: the edge the
/// cursor just crossed (1=left 2=right 3=top 4=bottom), 0 = none. Set by the
/// host router on a crossing; drained by the macOS overlay each frame.
pub static CROSS_FLASH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn set_cross_flash(edge: kayiver_core::layout::Edge) {
    use kayiver_core::layout::Edge;
    let v = match edge {
        Edge::Left => 1,
        Edge::Right => 2,
        Edge::Top => 3,
        Edge::Bottom => 4,
    };
    CROSS_FLASH.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// Take and clear the pending crossing flash (0 = none).
pub fn take_cross_flash() -> u8 {
    CROSS_FLASH.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Talk to a running kayiver's local API over plain TCP (no HTTP client dep).
/// Used by the CLI (`kayiver monitor`) and the macOS menu-bar shell.
pub fn local_api(method: &str, path: &str, body: Option<&str>) -> anyhow::Result<(u16, String)> {
    use std::io::{Read, Write};
    let addr = format!("127.0.0.1:{}", editor_port());
    let mut stream = std::net::TcpStream::connect_timeout(
        &addr.parse().unwrap(),
        std::time::Duration::from_secs(2),
    )
    .map_err(|_| anyhow::anyhow!("kayiver is not running (nothing listening on {addr})"))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    let body = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes())?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp)?;
    let status: u16 = resp.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let payload = resp.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    Ok((status, payload))
}

/// Serve the editor forever. Used both by `kayiver ui` and by a running
/// `kayiver run` (which embeds the editor so it is always one click away).
pub async fn serve_forever() -> Result<()> {
    // Localhost: the editor writes to the local config and is not reachable
    // from the network by default.
    let port = editor_port();
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("ui port {port} busy"))?;

    // Opt-in LAN listener (mobile companion): same routes, one port up, and
    // every request must present the bearer token from the config.
    if let Ok(cfg) = Config::load_or_init() {
        if cfg.remote.enabled {
            match cfg.remote.token.clone() {
                Some(token) if !token.is_empty() => {
                    tokio::spawn(async move {
                        let lan = match TcpListener::bind(("0.0.0.0", UI_PORT + 1)).await {
                            Ok(l) => l,
                            Err(e) => return warn!("remote api port {} busy: {e}", UI_PORT + 1),
                        };
                        tracing::info!("remote api listening on 0.0.0.0:{}", UI_PORT + 1);
                        loop {
                            let Ok((stream, _)) = lan.accept().await else { return };
                            let token = token.clone();
                            tokio::spawn(async move {
                                if let Err(e) = handle(stream, Some(token)).await {
                                    warn!("remote api request: {e:#}");
                                }
                            });
                        }
                    });
                }
                _ => warn!("remote.enabled is set but remote.token is empty — run `kayiver remote enable`"),
            }
        }
    }

    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            if let Err(e) = handle(stream, None).await {
                warn!("ui request: {e:#}");
            }
        });
    }
}

pub fn run(open_browser: bool) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let url = url();
        // If a running `kayiver run` already serves the editor, just open it.
        if TcpStream::connect(("127.0.0.1", editor_port())).await.is_ok() {
            tracing::info!("kayiver layout editor (served by the running kayiver): {url}");
            if open_browser {
                open_in_browser(&url);
            }
            return Ok(());
        }
        let server = tokio::spawn(serve_forever());
        tracing::info!("kayiver layout editor: {url}  (Ctrl-C to quit)");
        if open_browser {
            open_in_browser(&url);
        }
        server.await??;
        Ok(())
    })
}

/// Open the editor as a chromeless **app window** (not a browser tab) using
/// whichever Chromium browser is installed (`--app=URL`), so it feels like a
/// native panel with no address bar / tabs. Falls back to a normal browser
/// open if none is found. This keeps kayiver a single dependency-free binary
/// (no bundled webview runtime) while still presenting an app-like window.
static EDITOR_NOTIFY:std::sync::OnceLock<Box<dyn Fn()->bool+Send+Sync>>=std::sync::OnceLock::new();
#[cfg(target_os="macos")]
pub fn register_editor_notifier(callback:impl Fn()->bool+Send+Sync+'static) {let _=EDITOR_NOTIFY.set(Box::new(callback));}
static EDITOR_REQUEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn take_editor_request() -> bool { EDITOR_REQUEST.swap(false,std::sync::atomic::Ordering::SeqCst) }

pub(crate) fn open_in_browser(url: &str) {
    #[cfg(all(target_os = "windows", not(feature = "sim")))]
    if std::env::var("USERNAME").is_ok_and(|name| name.eq_ignore_ascii_case("SYSTEM")) {
        if let Err(e) = crate::platform::launch_editor_in_user_session() {
            warn!("could not open layout in the signed-in user's session: {e:#}");
        }
        return;
    }
    #[cfg(all(target_os="windows",not(feature="sim")))]
    if crate::platform::raise_editor_if_present() {return;}
    if try_app_window(url) {
        return;
    }
    // Fallback: ordinary browser.
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

#[cfg(target_os = "macos")]
fn try_app_window(url: &str) -> bool {
    // Prefer Chrome/Edge/Brave/Chromium app-mode; each runs chromeless.
    const BROWSERS: &[&str] = &[
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    for b in BROWSERS {
        if std::path::Path::new(b).exists() {
            return std::process::Command::new(b)
                .arg(format!("--app={url}"))
                .arg("--window-size=980,680")
                .spawn()
                .is_ok();
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn try_app_window(url: &str) -> bool {
    use std::path::Path;
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    let pf86 = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let candidates = [
        format!(r"{pf}\Google\Chrome\Application\chrome.exe"),
        format!(r"{pf86}\Google\Chrome\Application\chrome.exe"),
        format!(r"{pf86}\Microsoft\Edge\Application\msedge.exe"),
        format!(r"{pf}\Microsoft\Edge\Application\msedge.exe"),
        format!(r"{local}\Google\Chrome\Application\chrome.exe"),
    ];
    // An isolated app profile prevents normal Edge sessions/extensions from
    // swallowing app-mode launches or restoring the editor off-screen.
    let profile=std::path::PathBuf::from(&local).join("kayiver").join("ui-browser");
    #[cfg(not(feature="sim"))]
    let screens=crate::platform::editor_screens();
    #[cfg(feature="sim")]
    let screens=crate::platform::monitors();
    let cursor=crate::platform::cursor_pos();
    let Some(screen)=screens.iter().find(|r|kayiver_core::layout::point_in(**r,cursor.0,cursor.1)).or(screens.first()).copied() else {
        warn!("no visible local monitor for the layout editor");
        return false;
    };
    let width=(screen.w-32).clamp(600,980);let height=(screen.h-64).clamp(400,680);
    let position=format!("--window-position={},{}",screen.x+(screen.w-width)/2,screen.y+(screen.h-height)/2);
    for c in candidates {
        if Path::new(&c).exists() {
            let launched=std::process::Command::new(&c)
                .arg(format!("--app={url}"))
                .arg(format!("--user-data-dir={}",profile.display()))
                .arg("--no-first-run")
                .arg("--no-default-browser-check")
                .arg(format!("--window-size={width},{height}"))
                .arg(&position)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
            if launched {
                // Chromium can reuse an existing process and ignore startup
                // position. Repair the actual editor once it becomes ready.
                for _ in 0..20 {
                    #[cfg(not(feature="sim"))]
                    if crate::platform::raise_editor_if_present() { break; }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            return launched;
        }
    }
    false
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn try_app_window(_url: &str) -> bool {
    false
}

async fn handle(mut stream: TcpStream, required_token: Option<String>) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    // Read until end of headers.
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_headers_end(&buf) {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            anyhow::bail!("request too large");
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let content_length: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);

    // LAN listener: reject anything without the right bearer token.
    if let Some(token) = &required_token {
        let ok = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v == &format!("Bearer {token}"))
            .unwrap_or(false);
        if !ok {
            let body = b"unauthorized";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.write_all(body).await?;
            stream.flush().await?;
            return Ok(());
        }
    }

    // Read the body.
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > 256 * 1024 {
            anyhow::bail!("body too large");
        }
    }

    let remote_permission_action = required_token.is_some()
        && request_line.split_whitespace().take(2).eq(["POST", "/api/permissions"]);
    let (status, ctype, payload) = if remote_permission_action {
        ("403 Forbidden", "text/plain", b"permission actions must be performed on this machine".to_vec())
    } else if request_line.split_whitespace().take(2).eq(["POST", "/api/presets"]) {
        if required_token.is_some() {
            ("403 Forbidden", "text/plain", b"preset actions are local only".to_vec())
        } else if !headers.iter().any(|(key, value)| key == "content-type"
            && value.split(';').next().is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json")))
        {
            ("415 Unsupported Media Type", "text/plain", b"expected JSON".to_vec())
        } else {
            match submit_preset(&body).await {
                Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
                Err(error) => ("400 Bad Request", "text/plain", error.to_string().into_bytes()),
            }
        }
    } else if request_line.split_whitespace().next() == Some("GET") {
        // A native display query can wait for the desktop. Keep it off the
        // editor's async workers so other connections can still be served.
        let path = request_line.split_whitespace().nth(1);
        match path {
            Some("/api/state" | "/api/status" | "/api/cursor" | "/api/permissions" | "/api/presets") => {
                tokio::task::spawn_blocking(move || route(&request_line, &body)).await?
            }
            _ => route(&request_line, &body),
        }
    } else {
        route(&request_line, &body)
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    Ok(())
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn route(request_line: &str, body: &[u8]) -> (&'static str, &'static str, Vec<u8>) {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();

    match (method, path) {
        ("GET", "/") => ("200 OK", "text/html; charset=utf-8", INDEX_HTML.replace("__KAYIVER_VERSION__",env!("CARGO_PKG_VERSION")).into_bytes()),
        ("GET", "/assets/alpine-blue.png") => ("200 OK", "image/png", include_bytes!("assets/alpine-blue.png").to_vec()),
        ("GET", "/api/state") => match api_state() {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("500 Internal Server Error", "text/plain", e.to_string().into_bytes()),
        },
        ("GET", "/api/presets") => match api_preset_menu() {
            Ok(body) => ("200 OK", "application/json", body.into_bytes()),
            Err(error) => ("500 Internal Server Error", "text/plain", error.to_string().into_bytes()),
        },
        ("GET", "/api/permissions") => ("200 OK", "application/json", crate::platform::permissions_status().to_string().into_bytes()),
        ("POST", "/api/permissions") => match api_permissions(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/editor/open") => {
            #[cfg(all(target_os="windows",not(feature="sim")))]
            if let Err(e)=crate::platform::launch_editor_in_user_session() {return ("500 Internal Server Error","text/plain",format!("editor launch failed: {e}").into_bytes());}
            #[cfg(not(all(target_os="windows",not(feature="sim"))))]
            if !EDITOR_NOTIFY.get().is_some_and(|notify|notify()) {EDITOR_REQUEST.store(true,std::sync::atomic::Ordering::SeqCst);}
            ("200 OK", "text/plain", b"ok".to_vec())
        },
        ("POST", "/api/clipboard/sync") => {
            let image_only = if body.is_empty() {false} else {
                match serde_json::from_slice::<serde_json::Value>(body) {
                    Ok(value)=>value.get("image_only").and_then(|v|v.as_bool()).unwrap_or(false),
                    Err(_)=>return ("400 Bad Request","text/plain",b"invalid JSON".to_vec()),
                }
            };
            if crate::engine::clipsync::request_sync(image_only) {("200 OK","text/plain",b"queued".to_vec())}
            else {("503 Service Unavailable","text/plain",b"clipboard worker not running".to_vec())}
        },
        ("GET", "/api/status") => ("200 OK", "application/json", api_status().into_bytes()),
        ("GET", "/api/cursor") => ("200 OK", "application/json", api_cursor().into_bytes()),
        ("POST", "/api/layout") => match api_save_layout(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/shared") => match api_set_shared(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/link") => match api_use_addr(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/shared-config") => match api_shared_config(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/shared-group") => match api_shared_group(body) {
            Ok(()) => ("200 OK", "application/json", b"{}".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("GET", "/api/quickshare") => {
            let qs = live().lock().unwrap().quick_share.clone();
            let json = serde_json::to_string(&qs).unwrap_or_else(|_| "null".into());
            ("200 OK", "application/json", json.into_bytes())
        }
        ("POST", "/api/quickshare") => match api_quickshare_action(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("GET", "/api/settings") => match api_get_settings() {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("500 Internal Server Error", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/settings") => match api_set_settings(body) {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("GET", "/api/android") => ("200 OK", "application/json", api_android_list().into_bytes()),
        ("POST", "/api/android/connect") => match api_android_connect(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/android/control") => {
            send_cmd(UiCmd::TabletControl(true));
            ("200 OK", "text/plain", b"ok".to_vec())
        }
        ("POST", "/api/android/disconnect") => {
            send_cmd(UiCmd::TabletControl(false));
            crate::android::disconnect();
            ("200 OK", "text/plain", b"ok".to_vec())
        }
        ("POST", "/api/android/wireless") => match api_android_wireless(body) {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/android/place") => match api_android_place(body) {
            Ok(()) => ("200 OK", "text/plain", b"ok".to_vec()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/android/add") => match api_android_add(body) {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/pair/start") => match api_pair_start() {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("500 Internal Server Error", "text/plain", e.to_string().into_bytes()),
        },
        ("GET", "/api/pair/status") => match api_pair_status() {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("500 Internal Server Error", "text/plain", e.to_string().into_bytes()),
        },
        ("POST", "/api/pair/join") => match api_pair_join(body) {
            Ok(json) => ("200 OK", "application/json", json.into_bytes()),
            Err(e) => ("400 Bad Request", "text/plain", e.to_string().into_bytes()),
        },
        ("GET", "/api/pair/discover") => ("200 OK", "application/json", api_pair_discover().into_bytes()),
        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
    }
}

/// POST /api/pair/start — generate a 6-digit pairing PIN and accept an inbound
/// SPAKE2 pairing connection (either on the running host listener or a
/// temporary standalone listener when `kayiver ui` is run by itself).
fn api_pair_start() -> Result<String> {
    let cfg = Config::load_or_init()?;
    let code = kayiver_core::pairing::generate_code();
    {
        let mut st = pair_state().lock().unwrap();
        st.active_code = Some((code.clone(), std::time::Instant::now()));
        st.last_paired_peer = None;
        st.last_error = None;
    }

    let port = cfg.port;
    let name = cfg.name.clone();
    // If the host listener is not already bound on `port` (e.g. client mode or
    // standalone `kayiver ui`), spawn a temporary pairing listener for up to 5 min.
    std::thread::Builder::new()
        .name("kayiver-ui-pair-listen".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            rt.block_on(async move {
                let Ok(listener) = TcpListener::bind(("0.0.0.0", port)).await else {
                    // Port already bound by the running `host_main` accept_loop,
                    // which will handle `Intro::Pair` via `take_active_pair_code()`.
                    return;
                };
                let _mdns = kayiver_core::discovery::advertise(&name, port).ok();
                let deadline = tokio::time::Instant::now() + PAIR_CODE_TTL;
                loop {
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let Ok(Ok((mut stream, addr))) = tokio::time::timeout(rem, listener.accept()).await else {
                        break;
                    };
                    let Ok(Ok(frame)) = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        kayiver_core::wire::read_frame(&mut stream),
                    )
                    .await
                    else {
                        continue;
                    };
                    let Ok(kayiver_core::proto::Intro::Pair) = kayiver_core::proto::Intro::decode(&frame) else {
                        continue;
                    };
                    let Some(active_code) = take_active_pair_code() else {
                        break;
                    };
                    match crate::engine::pairing::accept_pair_stream(&mut stream, addr, &active_code).await {
                        Ok(peer_name) => {
                            record_pair_result(Ok(peer_name.clone()));
                            send_cmd(UiCmd::PeerPaired(peer_name));
                        }
                        Err(e) => {
                            record_pair_result(Err(e.to_string()));
                        }
                    }
                    break;
                }
            });
        })
        .ok();

    let ip = crate::engine::pairing::local_ip().map(|ip| ip.to_string());
    Ok(serde_json::json!({
        "code": code,
        "ip": ip,
        "port": cfg.port,
        "name": cfg.name,
    })
    .to_string())
}

/// GET /api/pair/status — poll current GUI pairing PIN / completion / error.
fn api_pair_status() -> Result<String> {
    let cfg = Config::load_or_init()?;
    let st = pair_state().lock().unwrap();
    let active_code = st
        .active_code
        .as_ref()
        .and_then(|(c, t)| (t.elapsed() <= PAIR_CODE_TTL).then(|| c.clone()));
    let ip = crate::engine::pairing::local_ip().map(|ip| ip.to_string());
    Ok(serde_json::json!({
        "active_code": active_code,
        "paired_peer": st.last_paired_peer,
        "error": st.last_error,
        "ip": ip,
        "port": cfg.port,
        "name": cfg.name,
    })
    .to_string())
}

/// POST /api/pair/join {"addr": "192.168.1.10", "code": "123456"}
fn api_pair_join(body: &[u8]) -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let addr = v.get("addr").and_then(|s| s.as_str()).context("missing 'addr'")?;
    let code = v.get("code").and_then(|s| s.as_str()).context("missing 'code'")?;
    let peer = crate::engine::pairing::join_with_code(addr, code)?;
    record_pair_result(Ok(peer.clone()));
    send_cmd(UiCmd::PeerPaired(peer.clone()));
    Ok(serde_json::json!({ "peer": peer }).to_string())
}

/// GET /api/pair/discover — browse mDNS for available kayiver hosts on the LAN.
fn api_pair_discover() -> String {
    let me = Config::load_or_init().ok().map(|c| c.name);
    let hosts: Vec<serde_json::Value> =
        kayiver_core::discovery::browse_all(std::time::Duration::from_millis(800))
            .into_iter()
            .filter(|(name, _)| me.as_deref() != Some(name.as_str()))
            .map(|(name, addr)| {
                serde_json::json!({
                    "name": name,
                    "addr": addr.to_string(),
                    "ip": addr.ip().to_string(),
                })
            })
            .collect();
    serde_json::json!({ "hosts": hosts }).to_string()
}

/// GET /api/android — tool availability, devices, and live control state.
fn api_android_list() -> String {
    let devices: Vec<serde_json::Value> = crate::android::list_devices()
        .into_iter()
        .map(|d| {
            serde_json::json!({
                "serial": d.serial,
                "model": d.model,
                "connection": d.connection,
            })
        })
        .collect();
    serde_json::json!({
        "tools_ready": crate::android::tools_ready(),
        "devices": devices,
        "connected": crate::android::connected_serial(),
    })
    .to_string()
}

/// POST /api/android/connect {"serial": "..."} — open the control session (get
/// it ready). Taking control is a separate step: the hotkey or an edge cross,
/// so a click doesn't yank the cursor away.
fn api_android_connect(body: &[u8]) -> Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let serial = v.get("serial").and_then(|s| s.as_str()).context("missing 'serial'")?;
    crate::android::connect(serial)?;
    Ok(())
}

/// POST /api/android/place {"edge": "left"|"right"|"top"|"bottom"|null} — where
/// the tablet sits relative to the desktop, so crossing that edge controls it.
/// null clears the placement.
fn api_android_place(body: &[u8]) -> Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let edge = v.get("edge").and_then(|e| e.as_str()).map(|s| s.to_string());
    if let Some(e) = &edge {
        anyhow::ensure!(["left", "right", "top", "bottom"].contains(&e.as_str()), "bad edge");
    }
    let mut cfg = Config::load_or_init()?;
    let has = edge.is_some();
    cfg.tablet_edge = edge;
    cfg.save()?;
    // Pre-establish the control session so the first crossing is instant.
    if has {
        std::thread::spawn(|| { crate::android::ensure_connected(); });
    }
    Ok(())
}

/// POST /api/android/add {"ip": "1.2.3.4[:port]"} — connect a wireless device.
fn api_android_add(body: &[u8]) -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let ip = v.get("ip").and_then(|s| s.as_str()).context("missing 'ip'")?;
    let addr = crate::android::add_wireless(ip.trim())?;
    Ok(serde_json::json!({ "addr": addr }).to_string())
}

/// POST /api/android/wireless {"serial": "..."} — arm wireless adb, return addr.
fn api_android_wireless(body: &[u8]) -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let serial = v.get("serial").and_then(|s| s.as_str()).context("missing 'serial'")?;
    let addr = crate::android::enable_wireless(serial)?;
    Ok(serde_json::json!({ "addr": addr }).to_string())
}

/// GET /api/settings — current app settings for the editor's settings panel.
fn api_get_settings() -> Result<String> {
    let cfg = Config::load_or_init()?;
    Ok(serde_json::json!({
        "name": cfg.name,
        "port": cfg.port,
        "mode": format!("{:?}", cfg.mode).to_lowercase(),
        "hotkey": cfg.shared_monitor.hotkey,
        "remote_enabled": cfg.remote.enabled,
        "remote_token": cfg.remote.token,
        "remote_port": UI_PORT + 1,
        "autostart": crate::autostart::is_enabled(),
        "edge_dwell_ms": cfg.edge_dwell_ms,
        "corner_barrier_px": cfg.corner_barrier_px,
        "fullscreen_lock": cfg.fullscreen_lock,
        "mac_shortcuts": cfg.mac_shortcuts,
        "win_mod_cmd": cfg.win_modifiers.cmd,
        "win_mod_opt": cfg.win_modifiers.opt,
        "win_mod_ctrl": cfg.win_modifiers.ctrl,
        "config_path": Config::path().display().to_string(),
    })
    .to_string())
}

/// POST /api/settings — update a subset of settings. Any field may be omitted.
/// {"hotkey":bool, "remote_enabled":bool, "autostart":bool}
fn api_set_settings(body: &[u8]) -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let mut cfg = Config::load_or_init()?;

    if let Some(h) = v.get("hotkey").and_then(|x| x.as_bool()) {
        cfg.shared_monitor.hotkey = h;
    }
    if let Some(en) = v.get("remote_enabled").and_then(|x| x.as_bool()) {
        cfg.remote.enabled = en;
        if en && cfg.remote.token.as_deref().unwrap_or("").is_empty() {
            cfg.remote.token = Some(kayiver_core::config::RemoteApi::generate_token());
        }
    }
    if let Some(ms) = v.get("edge_dwell_ms").and_then(|x| x.as_u64()) {
        cfg.edge_dwell_ms = ms.min(10_000); // cap at 10 s
    }
    if let Some(px) = v.get("corner_barrier_px").and_then(|x| x.as_u64()) {
        cfg.corner_barrier_px = (px as u32).min(256);
    }
    if let Some(fs) = v.get("fullscreen_lock").and_then(|x| x.as_bool()) {
        cfg.fullscreen_lock = fs;
    }
    if let Some(b) = v.get("mac_shortcuts").and_then(|x| x.as_bool()) {
        cfg.mac_shortcuts = b;
    }
    let valid = |s: &str| matches!(s, "ctrl" | "alt" | "win");
    if let Some(m) = v.get("win_mod_cmd").and_then(|x| x.as_str()).filter(|s| valid(s)) {
        cfg.win_modifiers.cmd = m.to_string();
    }
    if let Some(m) = v.get("win_mod_opt").and_then(|x| x.as_str()).filter(|s| valid(s)) {
        cfg.win_modifiers.opt = m.to_string();
    }
    if let Some(m) = v.get("win_mod_ctrl").and_then(|x| x.as_str()).filter(|s| valid(s)) {
        cfg.win_modifiers.ctrl = m.to_string();
    }
    cfg.save()?;

    // Autostart is applied immediately (writes a LaunchAgent / registry value).
    if let Some(on) = v.get("autostart").and_then(|x| x.as_bool()) {
        crate::autostart::apply(on)?;
    }
    api_get_settings()
}

/// POST /api/shared {"owner": "<machine>" | "toggle"} — hand the shared panel
/// to a machine. Forwarded to the running host router.
/// POST /api/link — {"peer":"name","addr":"ip:port"}: ask `peer` to reconnect
/// to this host at `addr` (the user picked a path in the editor).
fn api_use_addr(body: &[u8]) -> Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let peer = v.get("peer").and_then(|x| x.as_str()).context("missing 'peer'")?.to_string();
    let addr = v.get("addr").and_then(|x| x.as_str()).context("missing 'addr'")?.to_string();
    addr.parse::<std::net::SocketAddr>().context("addr must be ip:port")?;
    let s = live().lock().unwrap();
    let tx = s.cmd.as_ref().context("host not running")?;
    tx.send(UiCmd::UseAddr { peer, addr }).ok().context("host router gone")?;
    Ok(())
}

fn api_set_shared(body: &[u8]) -> Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let owner = v.get("owner").and_then(|o| o.as_str()).context("missing 'owner'")?;
    let s = live().lock().unwrap();
    let tx = s.cmd.as_ref().context("host not running")?;
    tx.send(UiCmd::SetSharedOwner(owner.to_string())).ok().context("host router gone")?;
    Ok(())
}

async fn submit_preset(body: &[u8]) -> Result<()> {
    let request = serde_json::from_slice(body).context("invalid preset request")?;
    let (reply, result) = tokio::sync::oneshot::channel();
    anyhow::ensure!(send_cmd(UiCmd::SharedPreset { request, reply }), "host not running");
    tokio::time::timeout(std::time::Duration::from_secs(2), result).await
        .context("preset request timed out")?.context("host not running")?
}

fn api_preset_menu() -> Result<String> {
    let state: serde_json::Value = serde_json::from_str(&api_state()?)?;
    let owners: std::collections::BTreeMap<_, _> = state["shared_monitors"].as_array().into_iter()
        .flatten().filter_map(|panel| Some((panel["key"].as_str()?, panel["owner"].as_str()?))).collect();
    let choices: Vec<_> = state["shared_presets"].as_array().into_iter().flatten().filter_map(|preset| {
        let name = preset["name"].as_str()?;
        let saved = preset["owners"].as_object()?;
        if owners.is_empty() || saved.len() != owners.len()
            || !saved.keys().all(|key| owners.contains_key(key.as_str())) { return None; }
        let active = saved.iter().all(|(screen, owner)| owners.get(screen.as_str()).copied() == owner.as_str());
        Some(serde_json::json!({ "name": name, "active": active }))
    }).collect();
    Ok(serde_json::to_string(&choices)?)
}

/// POST /api/shared-config — add a pair of displays to the shared group.
/// Body: {"local_monitor":N, "peer":"name", "peer_monitor":M, "hotkey":bool}
/// where the monitor fields are 0-based editor picks (order of the machine's
/// monitor list); they are converted to each platform's display indexing
/// (macOS display lists are 1-based, Windows attached order is 0-based).
/// Body {"remove":true,"local_monitor":N} removes one pair.
/// Body {"clear":true} removes every pair.
static EDIT_SHARED: Mutex<()> = Mutex::new(());

#[derive(serde::Deserialize)]
struct SharedGroupEdit {
    peer: String,
    expected_peer: Option<String>,
    #[serde(default)]
    replace_group: bool,
    pairs: Vec<SharedPairPick>,
}

#[derive(serde::Deserialize)]
struct SharedPairPick {
    local_monitor: usize,
    peer_monitor: usize,
    local_rect: kayiver_core::proto::Rect,
    peer_rect: kayiver_core::proto::Rect,
}

fn shared_group_peer(cfg: &Config) -> Option<&str> {
    cfg.shared_monitor.configured().then(|| {
        cfg.shared_monitor.peer.as_deref().or_else(|| cfg.peers.first().map(|p| p.name.as_str()))
    }).flatten()
}

fn api_shared_group(body: &[u8]) -> Result<()> {
    let edit: SharedGroupEdit = serde_json::from_slice(body).context("invalid shared group")?;
    let _guard = EDIT_SHARED.lock().unwrap();
    let mut cfg = Config::load_or_init()?;
    let displays = crate::platform::identified_monitors();
    let identities = live().lock().unwrap().peers.get(&edit.peer)
        .map(|p| p.monitor_identities.clone()).unwrap_or_default();
    update_shared_group(&mut cfg, edit, &displays, &identities)?;
    cfg.save()?;
    Ok(())
}

fn update_shared_group(
    cfg: &mut Config,
    edit: SharedGroupEdit,
    displays: &[(Option<String>, kayiver_core::proto::Rect)],
    identities: &[(String, kayiver_core::proto::Rect)],
) -> Result<()> {
    use kayiver_core::{config::{Mode, SharedMonitor}, layout::resolve_monitor};

    anyhow::ensure!(cfg.mode == Mode::Host, "edit shared monitors on the host");
    let previous_peer = shared_group_peer(cfg);
    anyhow::ensure!(previous_peer == edit.expected_peer.as_deref(),
        "the shared monitor group changed; reopen the editor and try again");
    let new_peer = previous_peer.is_some_and(|peer| peer != edit.peer);
    anyhow::ensure!(!new_peer || (edit.replace_group && !edit.pairs.is_empty()),
        "choose a monitor pair and confirm before switching the shared group to a different computer");
    let peer = cfg.peer(&edit.peer).context("unknown peer")?;
    let peer_displays: Vec<_> = peer.screens.iter()
        .map(|r| (monitor_id_for(identities, *r), *r)).collect();
    let peer_is_mac = peer.os.as_deref() == Some("macos");
    let mut seen_local = std::collections::HashSet::new();
    let mut seen_peer = std::collections::HashSet::new();
    let mut panels = Vec::with_capacity(edit.pairs.len());
    for pair in edit.pairs {
        let (local_id, local_rect) = displays.get(pair.local_monitor)
            .filter(|(_, rect)| *rect == pair.local_rect)
            .context("local monitor changed; reopen the editor and try again")?;
        let (peer_id, peer_rect) = peer_displays.get(pair.peer_monitor)
            .filter(|(_, rect)| *rect == pair.peer_rect)
            .context("other computer's monitor changed; reopen the editor and try again")?;
        anyhow::ensure!(seen_local.insert(*local_rect) && seen_peer.insert(*peer_rect),
            "pair each monitor only once");
        panels.push(SharedMonitor {
            local_index: Some(pair.local_monitor as u32 + u32::from(cfg!(target_os = "macos"))),
            local_id: local_id.clone(),
            local_rect: Some(*local_rect),
            peer: Some(edit.peer.clone()),
            peer_index: Some(pair.peer_monitor as u32 + u32::from(peer_is_mac)),
            peer_id: peer_id.clone(),
            peer_rect: Some(*peer_rect),
            ..Default::default()
        });
    }
    if previous_peer == Some(edit.peer.as_str()) {
        for existing in cfg.shared_panels() {
            let local = resolve_monitor(displays, existing.local_id.as_deref(), existing.local_rect);
            let id = (!identities.is_empty()).then_some(existing.peer_id.as_deref()).flatten();
            let remote = resolve_monitor(&peer_displays, id, existing.peer_rect);
            if (local.is_none() || remote.is_none())
                && !local.is_some_and(|i| seen_local.contains(&displays[i].1))
                && !remote.is_some_and(|i| seen_peer.contains(&peer_displays[i].1))
            {
                // The editor cannot remove a pairing whose panel it cannot show.
                panels.push(existing.clone());
            }
        }
    }
    let mut panels = panels.into_iter();
    let mut primary = panels.next().unwrap_or_default();
    primary.hotkey = cfg.shared_monitor.hotkey;
    if primary.configured() {
        primary.last_owner = if new_peer { Some(cfg.name.clone()) } else { cfg.shared_monitor.last_owner.clone() };
    }
    cfg.shared_monitor = primary;
    cfg.shared_monitor_pairs = panels.collect();
    Ok(())
}

fn api_shared_config(body: &[u8]) -> Result<()> {
    let _guard = EDIT_SHARED.lock().unwrap();
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let mut cfg = Config::load_or_init()?;
    anyhow::ensure!(cfg.mode == kayiver_core::config::Mode::Host, "edit shared monitors on the host");
    let mut panels: Vec<_> = cfg.shared_panels().cloned().collect();
    let displays = crate::platform::identified_monitors();
    let mut switching_peer = false;
    let local_index = |p: &kayiver_core::config::SharedMonitor| {
        kayiver_core::layout::resolve_monitor(&displays, p.local_id.as_deref(), p.local_rect)
    };
    if v.get("clear").and_then(|x| x.as_bool()) == Some(true) {
        panels.clear();
    } else {
        let local_pick = v["local_monitor"].as_u64().context("missing local_monitor")? as usize;
        if v["remove"].as_bool() == Some(true) {
            let index = panels.iter().position(|p| local_index(p) == Some(local_pick))
                .context("shared panel is no longer available")?;
            panels.remove(index);
        } else {
            let peer_pick = v["peer_monitor"].as_u64().context("missing peer_monitor")? as usize;
            let peer_name = v["peer"].as_str().context("missing peer")?;
            let (local_id, local_rect) = displays.get(local_pick).cloned()
                .context("local monitor is no longer connected")?;
            let peer = cfg.peer(peer_name).context("unknown peer")?;
            let peer_rect = peer.screens.get(peer_pick).copied()
                .context("peer monitor is no longer available")?;
            let identities = live().lock().unwrap().peers.get(peer_name)
                .map(|p| p.monitor_identities.clone()).unwrap_or_default();
            let peer_id = monitor_id_for(&identities, peer_rect);
            let primary_peer = cfg.shared_monitor.peer.as_deref()
                .or_else(|| cfg.peers.first().map(|p| p.name.as_str()));
            let conflicts = |p: &kayiver_core::config::SharedMonitor| {
                local_index(p) == Some(local_pick) || match (&p.peer_id, &peer_id) {
                    (Some(existing), Some(selected)) => existing == selected,
                    _ => p.peer_rect == Some(peer_rect),
                }
            };
            let replace_peer = v["replace_peer"].as_str();
            anyhow::ensure!(replace_peer.is_none() || (!panels.is_empty() && replace_peer == primary_peer),
                "the shared monitor group changed; review it and try again");
            switching_peer = !panels.is_empty() && primary_peer != Some(peer_name);
            if switching_peer {
                anyhow::ensure!(replace_peer.is_some(),
                    "confirm replacing the shared monitor group before selecting a different computer");
                panels.clear();
            } else if panels.iter().any(conflicts) {
                anyhow::ensure!(replace_peer.is_some(), "confirm replacing the existing monitor pair");
                panels.retain(|panel| !conflicts(panel));
            }
            panels.push(kayiver_core::config::SharedMonitor {
                local_index: Some(local_pick as u32 + u32::from(cfg!(target_os = "macos"))),
                local_id,
                local_rect: Some(local_rect),
                peer: Some(peer_name.to_string()),
                peer_id,
                peer_index: Some(peer_pick as u32 + u32::from(peer.os.as_deref() == Some("macos"))),
                peer_rect: Some(peer_rect),
                ..Default::default()
            });
        }
    }
    let mut panels = panels.into_iter();
    let mut primary = panels.next().unwrap_or_default();
    primary.hotkey = cfg.shared_monitor.hotkey;
    primary.last_owner = if switching_peer {
        Some(cfg.name.clone())
    } else if primary.configured() {
        cfg.shared_monitor.last_owner
    } else {
        None
    };
    cfg.shared_monitor = primary;
    cfg.shared_monitor_pairs = panels.collect();
    cfg.save()?;
    Ok(())
}

/// The host's editor view as JSON — served over HTTP and pushed to clients
/// via `Msg::StateSync` so their editors mirror it.
pub fn state_json() -> Result<String> {
    api_state()
}

fn api_state() -> Result<String> {
    let cfg = Config::load_or_init()?;
    // Clients serve the HOST's synced view (same machines, real shapes,
    // links, shared panel) with only the "me" flags recomputed for this side.
    if cfg.mode == kayiver_core::config::Mode::Client {
        let synced = live().lock().unwrap().synced_state.clone();
        if let Some(raw) = synced {
            if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(ms) = v.get_mut("machines").and_then(|m| m.as_array_mut()) {
                    for m in ms {
                        let me = m.get("name").and_then(|n| n.as_str()) == Some(cfg.name.as_str());
                        m["me"] = serde_json::Value::Bool(me);
                        if me {
                            m["monitor_details"] = serde_json::to_value(crate::platform::monitor_details())?;
                        }
                    }
                }
                // The shared-monitor block is written from the HOST's
                // perspective (local = host, peer = us). The editor reads
                // local_* as "me", so flip it for this side — otherwise the
                // panel resolves to two of OUR monitors and the map scrambles.
                let host_name = v["machines"]
                    .as_array()
                    .and_then(|ms| {
                        ms.iter()
                            .find(|m| m["name"].as_str() != Some(cfg.name.as_str()))
                            .and_then(|m| m["name"].as_str().map(String::from))
                    });
                if let Some(host) = host_name {
                    let flip = |panel: &mut serde_json::Value| {
                        if panel["peer"].as_str() == Some(cfg.name.as_str()) {
                            let host_local = panel["local_monitor"].clone();
                            panel["local_monitor"] = panel["peer_monitor"].clone();
                            panel["peer_monitor"] = host_local;
                            panel["peer"] = serde_json::Value::String(host.clone());
                        }
                    };
                    if let Some(primary) = v.get_mut("shared_monitor") { flip(primary); }
                    if let Some(panels) = v.get_mut("shared_monitors").and_then(|p| p.as_array_mut()) {
                        panels.retain(|p| p["peer"].as_str() == Some(cfg.name.as_str()));
                        for panel in panels.iter_mut() { flip(panel); }
                        let count = panels.len();
                        v["shared_group_peer"] = (count != 0).then_some(host).into();
                        v["shared_group_size"] = serde_json::Value::from(count);
                    }
                }
                return Ok(v.to_string());
            }
        }
    }
    let fallback = vec![kayiver_core::proto::Rect { x: 0, y: 0, w: 1920, h: 1080 }];
    let mut machines = vec![serde_json::json!({
        "name": cfg.name,
        "me": true,
        "monitors": crate::platform::monitors(),
        "builtin": crate::platform::builtin_flags(),
        "monitor_details": crate::platform::monitor_details(),
    })];
    for p in &cfg.peers {
        let monitor_details = live().lock().unwrap().peers.get(&p.name)
            .map(|peer| peer.monitor_details.clone()).unwrap_or_default();
        machines.push(serde_json::json!({
            "name": p.name,
            "me": false,
            // Real shapes once the peer has connected at least once.
            "monitors": if p.screens.is_empty() { &fallback } else { &p.screens },
            "builtin": builtin_of(&p.name),
            "monitor_details": monitor_details,
        }));
    }
    // Editor-facing view of the shared-monitor config: raw platform indices
    // converted back to 0-based monitor picks.
    let shared: Vec<_> = cfg.shared_panels().filter_map(|panel| {
        let (local_pick, _) = crate::platform::resolve_shared_local(panel)?;
        let peer_name = panel.peer.as_deref().or_else(|| cfg.peers.first().map(|p| p.name.as_str()))?;
        let peer = cfg.peer(peer_name)?;
        let live_identities = live().lock().unwrap().peers.get(peer_name)
            .map(|p| p.monitor_identities.clone()).unwrap_or_default();
        let displays: Vec<_> = peer.screens.iter().map(|r| (monitor_id_for(&live_identities, *r), *r)).collect();
        let peer_id = (!live_identities.is_empty()).then_some(panel.peer_id.as_deref()).flatten();
        let peer_pick = kayiver_core::layout::resolve_monitor(&displays, peer_id, panel.peer_rect)?;
        Some(serde_json::json!({
            "local_monitor": local_pick,
            "peer": peer_name,
            "peer_monitor": peer_pick,
            "key": panel.preset_key(peer_name),
            "owner": panel.last_owner.as_deref().or(cfg.shared_monitor.last_owner.as_deref()).unwrap_or(&cfg.name),
            "hotkey": cfg.shared_monitor.hotkey,
        }))
    }).collect();
    Ok(serde_json::to_string(&serde_json::json!({
        "machines": machines,
        "label_anchor": if cfg.mode == kayiver_core::config::Mode::Host { Some(cfg.name.as_str()) } else { cfg.peers.first().map(|p| p.name.as_str()) },
        "links": cfg.layout.links,
        "shared_monitor": shared.first(),
        "shared_monitors": shared,
        "shared_presets": cfg.shared_presets,
        "shared_group_peer": shared_group_peer(&cfg),
        "shared_group_size": cfg.shared_panels().count(),
    }))?)
}

fn api_permissions(body: &[u8]) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(body).context("invalid JSON")?;
    let action = value.get("action").and_then(|v| v.as_str()).context("missing permission action")?;
    crate::platform::permission_action(action)
}

pub(crate) fn api_status() -> String {
    // Never hold the UI mutex while acquiring capture locks.
    let capture = live().lock().unwrap().capture.clone();
    let capture = capture.as_ref().and_then(|ctl| {
        // Native APIs may synchronize with mouse hooks. Never call them while
        // holding the gate those hooks acquire. Logical fields remain one
        // consistent snapshot; the native cursor is a separate diagnostic.
        let native_cursor=crate::platform::cursor_pos();
        let _motion = ctl.motion_gate.try_lock().ok()?;
        let nav = ctl.navigation.try_lock().ok()?;
        Some(serde_json::json!({
            "navigation": ({
                let control=match &nav.control {crate::platform::navigation::Control::Local=>"local",crate::platform::navigation::Control::Remote(_)=>"remote",crate::platform::navigation::Control::Driven(_)=>"driven",crate::platform::navigation::Control::Recovering=>"recovering"};
                serde_json::json!({"revision":nav.topology.revision,"generation":nav.generation,"sequence":nav.sequence,"control":control,"location":nav.location,"surfaces":nav.topology.surfaces.len(),"seams":nav.topology.seams.len()})
            }),
            "native_cursor": native_cursor,
            "native_system_changes": crate::platform::native_system_changes(),
            "heartbeat": {
                "fast": ctl.heartbeat_fast.load(std::sync::atomic::Ordering::Relaxed),
                "idle": ctl.heartbeat_idle.load(std::sync::atomic::Ordering::Relaxed),
            },
            "motion_work": {
                "local_fast": ctl.local_motion_fast.load(std::sync::atomic::Ordering::Relaxed),
                "routed": ctl.local_motion_routed.load(std::sync::atomic::Ordering::Relaxed),
            },
            "bounds": ctl.bounds(),
            "blocked": *ctl.blocked.read().unwrap(),
            "forwarding": ctl.forwarding.load(std::sync::atomic::Ordering::SeqCst),
            "driven": ctl.driven.load(std::sync::atomic::Ordering::SeqCst),
            "portals": *ctl.portals.read().unwrap(),
        }))
    });
    let state = {
        let s = live().lock().unwrap();
        let peers: HashMap<&String, serde_json::Value> = s.peers.iter().map(|(name, p)| {
            (name, serde_json::json!({
                "connected": p.connected,
                "rtt_ms": p.rtt_ms,
                "rtt_max_ms": p.rtt_max_ms,
                "local_addr": p.local_addr,
                "remote_addr": p.remote_addr,
                "link_label": p.link_label,
            }))
        })
        .collect();
        serde_json::json!({
            "running": s.running,
            "focus": s.focus,
            "peers": peers,
            "link_error": s.link_error,
            "control_notice": current_control_notice(&s.control_notice, std::time::Instant::now()),
            "shared": {
                "configured": s.shared_configured,
                "peer": s.shared_peer,
                "owner": s.shared_owner,
                "error": s.shared_error,
            },
        })
    };
    let port = kayiver_core::config::Config::load_or_init().map(|c| c.port).unwrap_or(24817);
    let host_addrs: Vec<serde_json::Value> = host_candidate_addrs(port)
        .into_iter()
        .map(|(addr, label)| serde_json::json!({ "addr": addr, "label": label }))
        .collect();
    let mut status = serde_json::json!({
        "clipboard": crate::engine::clipsync::status(),
        "version": env!("CARGO_PKG_VERSION"),
        "input_queue":crate::engine::host::input_queue_status(),
        "editor": ({
            #[cfg(all(target_os="windows",not(feature="sim")))] {crate::platform::editor_status()}
            #[cfg(not(all(target_os="windows",not(feature="sim"))))] {serde_json::Value::Null}
        }),
        "permissions": crate::platform::permissions_status(),
        "mouse_delivery": ({
            #[cfg(all(target_os="macos",not(feature="sim")))] {crate::platform::mouse_delivery_status()}
            #[cfg(not(all(target_os="macos",not(feature="sim"))))] {serde_json::Value::Null}
        }),
        "injection": ({
            #[cfg(all(target_os="windows",not(feature="sim")))] {crate::platform::injection_status()}
            #[cfg(not(all(target_os="windows",not(feature="sim"))))] {serde_json::Value::Null}
        }),
        "capture": capture,
        "host_addrs": host_addrs,
    });
    if let (Some(status), serde_json::Value::Object(state)) = (status.as_object_mut(), state) {
        status.extend(state);
    }
    status.to_string()
}

/// The live preview uses the same cursor owner and position as capture, not a
/// parked source cursor or the router's asynchronously updated focus.
fn cursor_snapshot(nav:&crate::platform::navigation::Navigation,native:kayiver_core::motion::Point)->serde_json::Value {
    use crate::platform::navigation::Control;
    let source=match &nav.control {Control::Driven(peer)=>peer.as_str(),_=>nav.machine.as_str()};
    if let Some((location,surface))=nav.location.as_ref().and_then(|l|nav.topology.surface(&l.surface).map(|s|(l,s))) {
        let focus=if surface.machine!=nav.machine {Some(&surface.machine)} else {None};
        return serde_json::json!({"x":location.point.x,"y":location.point.y,"focus":focus,"machine":surface.machine,"source":source,"surface":surface.id,"visible":true});
    }
    // Receivers apply the incoming cursor directly; their local navigation
    // location is empty while Driven. Use their own native coordinate space.
    let visible=nav.topology.surfaces.is_empty() || nav.topology.locate(&nav.machine,native).is_some();
    serde_json::json!({"x":native.x,"y":native.y,"focus":null,"machine":nav.machine,"source":source,"visible":visible})
}
fn api_cursor() -> String {
    let (capture,focus)={let s=live().lock().unwrap();(s.capture.clone(),s.focus.clone())};
    if let Some(ctl)=capture {
        let (x,y)=crate::platform::cursor_pos();
        let Ok(_gate) = ctl.motion_gate.try_lock() else {
            return serde_json::json!({"visible": false}).to_string();
        };
        if ctl.tablet_forwarding.load(std::sync::atomic::Ordering::SeqCst) {return serde_json::json!({"focus":"tablet","machine":"tablet","visible":true}).to_string();}
        let Ok(nav) = ctl.navigation.try_lock() else {
            return serde_json::json!({"visible": false}).to_string();
        };
        return cursor_snapshot(&nav,kayiver_core::motion::Point::new(x as f64,y as f64)).to_string();
    }
    let (x,y)=crate::platform::cursor_pos();
    serde_json::json!({"x":x,"y":y,"focus":focus}).to_string()
}

fn api_save_layout(body: &[u8]) -> Result<()> {
    // Body is either the bare link list (older editor) or
    // `{ links, arrangements: { machine: [rect, ...] } }`.
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid layout JSON")?;
    let (links_v, arrangements) = match v {
        serde_json::Value::Array(_) => (v, serde_json::Map::new()),
        serde_json::Value::Object(mut o) => (
            o.remove("links").unwrap_or(serde_json::Value::Array(vec![])),
            o.remove("arrangements").and_then(|a| a.as_object().cloned()).unwrap_or_default(),
        ),
        _ => anyhow::bail!("layout must be a list of links or an object"),
    };
    let links: Vec<Link> = serde_json::from_value(links_v).context("invalid links")?;
    let mut cfg = Config::load_or_init()?;
    let known = |n: &str| n == cfg.name || cfg.peers.iter().any(|p| p.name == n);
    for l in &links {
        anyhow::ensure!(known(&l.from) && known(&l.to), "unknown machine in link {} -> {}", l.from, l.to);
        anyhow::ensure!(l.from != l.to, "self-link on {}", l.from);
    }
    // Validate the entire payload before persisting any part of the layout.
    let mut validated = Vec::new();
    for (machine, rects) in arrangements {
        anyhow::ensure!(known(&machine), "unknown machine in arrangement: {machine}");
        let monitors: Vec<kayiver_core::proto::Rect> =
            serde_json::from_value(rects).with_context(|| format!("invalid arrangement for {machine}"))?;
        anyhow::ensure!(!monitors.is_empty() && monitors.iter().all(|r| r.w>0 && r.h>0),"invalid screen size for {machine}");
        for (i,a) in monitors.iter().enumerate() {
            for b in &monitors[i+1..] {
                let overlaps=(a.x as i64)<b.x as i64+b.w as i64 && (b.x as i64)<a.x as i64+a.w as i64
                    && (a.y as i64)<b.y as i64+b.h as i64 && (b.y as i64)<a.y as i64+a.h as i64;
                anyhow::ensure!(!overlaps,"screens overlap on {machine}");
            }
        }
        let current=if machine==cfg.name {crate::platform::monitors()} else {cfg.peer(&machine).unwrap().screens.clone()};
        let mut current_sizes:Vec<_>=current.iter().map(|r|(r.w,r.h)).collect();
        let mut desired_sizes:Vec<_>=monitors.iter().map(|r|(r.w,r.h)).collect();
        current_sizes.sort();desired_sizes.sort();
        anyhow::ensure!(current_sizes==desired_sizes,"screen inventory changed on {machine}; reload the layout");
        let state=live().lock().unwrap();
        anyhow::ensure!(state.cmd.is_some(),"host not running");
        if machine!=cfg.name {anyhow::ensure!(state.peers.get(&machine).is_some_and(|p|p.connected),"{machine} offline — arrangement not sent");}
        drop(state);
        validated.push((machine,monitors));
    }
    cfg.layout.links = links;
    cfg.save()?;
    for (machine,monitors) in validated {
        if !send_cmd(UiCmd::Arrange { machine: machine.clone(), monitors }) {
            anyhow::bail!("host not running — arrangement for {machine} not sent");
        }
    }
    Ok(())
}

pub(crate) fn api_quickshare_action(body: &[u8]) -> Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).context("invalid json")?;
    let action = v["action"].as_str().context("missing action field")?;
    let qs = live().lock().unwrap().quick_share.clone().context("no active quick share")?;

    match action {
        "open" => {
            if let kayiver_core::proto::QuickSharePayload::Url { url, .. } = &qs.payload {
                crate::platform::open_url(url);
                dismiss_quick_share();
                let _ = send_cmd(UiCmd::QuickShareDismiss);
            }
        }
        "accept" => {
            if let kayiver_core::proto::QuickSharePayload::File { .. } = &qs.payload {
                let _ = send_cmd(UiCmd::QuickShareAccept {
                    peer: qs.peer,
                    id: qs.id,
                });
            }
        }
        "dismiss" => {
            dismiss_quick_share();
            let _ = send_cmd(UiCmd::QuickShareDismiss);
        }
        _ => anyhow::bail!("unknown quickshare action: {action}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn successful_recovery_notice_expires_without_mutating_connection_error() {
        let now = std::time::Instant::now();
        let state = super::LiveState {
            link_error: Some("connection lost".into()),
            control_notice: Some(("active display changed".into(), now + std::time::Duration::from_secs(6))),
            ..Default::default()
        };
        assert_eq!(super::current_control_notice(&state.control_notice, now), Some("active display changed"));
        assert_eq!(super::current_control_notice(&state.control_notice, now + std::time::Duration::from_secs(6)), None);
        assert_eq!(state.link_error.as_deref(), Some("connection lost"));
    }

    use super::*;

    #[test]
    fn shared_group_saves_ten_pairs_without_replacing_existing_pairs_on_invalid_input() {
        use kayiver_core::{config::{Mode, Peer}, proto::Rect};

        let displays: Vec<_> = (0..10).map(|i| {
            (Some(format!("local-{i}")), Rect { x: i * 1280, y: 0, w: 1280, h: 800 })
        }).collect();
        let remote: Vec<_> = (0..10).map(|i| {
            (format!("remote-{i}"), Rect { x: i * 1600, y: 0, w: 1600, h: 1000 })
        }).collect();
        let make_edit = |count: usize, expected: Option<&str>| SharedGroupEdit {
            peer: "win".into(),
            expected_peer: expected.map(str::to_owned),
            replace_group: false,
            pairs: (0..count).map(|i| SharedPairPick {
                local_monitor: i,
                peer_monitor: i,
                local_rect: displays[i].1,
                peer_rect: remote[i].1,
            }).collect(),
        };
        let mut cfg = Config {
            name: "mac".into(),
            mode: Mode::Host,
            peers: vec![Peer {
                name: "win".into(), psk: String::new(), addr: None,
                addrs: vec![], last_good: None,
                screens: remote.iter().map(|(_, r)| *r).collect(), os: Some("windows".into()),
            }],
            ..Default::default()
        };
        update_shared_group(&mut cfg, make_edit(2, None), &displays, &remote).unwrap();
        update_shared_group(&mut cfg, make_edit(10, Some("win")), &displays, &remote).unwrap();
        let mut invalid = make_edit(10, Some("win"));
        invalid.pairs[9].peer_monitor = 8;
        invalid.pairs[9].peer_rect = remote[8].1;
        assert!(update_shared_group(&mut cfg, invalid, &displays, &remote).is_err());
        let pairs: Vec<_> = cfg.shared_panels().collect();
        assert_eq!(pairs.len(), 10);
        assert_eq!(pairs[9].peer_id.as_deref(), Some("remote-9"));
        assert_eq!(pairs[9].local_id.as_deref(), Some("local-9"));
    }

    #[test]
    fn cursor_preview_uses_remote_surface_position_instead_of_native_parking() {
        use kayiver_core::motion::{Surface,Point,Location};
        let mut nav=crate::platform::navigation::Navigation::default();nav.machine="mac".into();
        nav.topology.surfaces.push(Surface{id:"win:E".into(),machine:"win".into(),rect:kayiver_core::proto::Rect{x:0,y:0,w:1920,h:1080}});
        nav.location=Some(Location{surface:"win:E".into(),point:Point::new(727.25,580.5)});
        nav.control=crate::platform::navigation::Control::Remote("win".into());
        let c=cursor_snapshot(&nav,Point::new(3840.0,720.0));
        assert_eq!(c["machine"],"win");assert_eq!(c["source"],"mac");assert_eq!(c["x"],727.25);assert_eq!(c["y"],580.5);
    }
    #[test]
    fn driven_receiver_preview_uses_its_own_native_space_and_keeps_physical_source_separate() {
        use kayiver_core::motion::{Surface,Point};
        let mut nav=crate::platform::navigation::Navigation::default();nav.machine="win".into();
        nav.topology.surfaces.push(Surface{id:"win:E".into(),machine:"win".into(),rect:kayiver_core::proto::Rect{x:0,y:0,w:1920,h:1080}});
        nav.control=crate::platform::navigation::Control::Driven("mac".into());
        let c=cursor_snapshot(&nav,Point::new(727.0,580.0));
        assert_eq!(c["machine"],"win");assert_eq!(c["source"],"mac");assert_eq!(c["focus"],serde_json::Value::Null);assert_eq!(c["visible"],true);
        assert_eq!(cursor_snapshot(&nav,Point::new(5000.0,5000.0))["visible"],false);
    }
    #[test]
    fn routes_index() {
        let (status, ctype, body) = route("GET / HTTP/1.1", b"");
        assert_eq!(status, "200 OK");
        assert!(ctype.starts_with("text/html"));
        assert!(String::from_utf8_lossy(&body).contains("Kayıver"));
    }

    #[test]
    fn editor_polling_responds_while_input_owns_the_motion_gate() {
        let ctl = std::sync::Arc::new(crate::platform::CaptureCtl::new(
            kayiver_core::proto::Rect { x: 0, y: 0, w: 1920, h: 1080 },
        ));
        let previous = live().lock().unwrap().capture.replace(ctl.clone());
        let gate = ctl.motion_gate.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let (_, _, status) = route("GET /api/status HTTP/1.1", b"");
            let (_, _, cursor) = route("GET /api/cursor HTTP/1.1", b"");
            let _ = tx.send((status, cursor));
        });

        let response = rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(gate);
        worker.join().unwrap();
        live().lock().unwrap().capture = previous;
        let (status, cursor) = response.expect("editor polling waited for the motion gate");
        let status: serde_json::Value = serde_json::from_slice(&status).unwrap();
        let cursor: serde_json::Value = serde_json::from_slice(&cursor).unwrap();
        assert_eq!(status.get("capture"), Some(&serde_json::Value::Null));
        assert_eq!(cursor["visible"], false);
    }

    #[test]
    fn permission_actions_reject_invalid_requests_without_opening_settings() {
        for body in [b"{}".as_slice(), b"{\"action\":\"reset-everything\"}", b"not-json"] {
            assert_eq!(route("POST /api/permissions HTTP/1.1", body).0, "400 Bad Request");
        }
        let (status, _, body) = route("GET /api/permissions HTTP/1.1", b"");
        assert_eq!(status, "200 OK");
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(value["supported"].is_boolean());
    }

    #[test]
    fn rejects_unknown_path() {
        let (status, _, _) = route("GET /etc/passwd HTTP/1.1", b"");
        assert_eq!(status, "404 Not Found");
    }

    #[test]
    fn quickshare_api_routes() {
        // GET when empty
        let (status, ctype, _body) = route("GET /api/quickshare HTTP/1.1", b"");
        assert_eq!(status, "200 OK");
        assert_eq!(ctype, "application/json");

        // Present an offer
        present_quick_share(
            "peer-pc".into(),
            kayiver_core::proto::QuickShareOffer {
                id: 42,
                payload: kayiver_core::proto::QuickSharePayload::Url {
                    url: "https://example.com".into(),
                    title: None,
                },
            },
        );

        let (status, _, body) = route("GET /api/quickshare HTTP/1.1", b"");
        assert_eq!(status, "200 OK");
        let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(val["id"], 42);

        // Dismiss action
        let (status, _, _) = route("POST /api/quickshare HTTP/1.1", br#"{"action":"dismiss"}"#);
        assert_eq!(status, "200 OK");
        assert!(get_quick_share().is_none());
    }
}
