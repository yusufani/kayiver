//! End-to-end regression suite on a VIRTUAL desk (`cargo test --features sim`).
//!
//! Each test spawns two real `kayiver` processes — a host and a client, each
//! with its own config dir, so each acts like its own machine — connected over
//! real TCP with the real Noise handshake. Only the OS layer is simulated
//! (virtual monitors, virtual cursor, recorded injection), driven through the
//! sim control socket.
//!
//! The scenarios are the bug classes that actually bit on the real desk:
//!   1. diagonal shared-panel entry must land at the entry height
//!   2. a primary-display switch on the client must re-derive the panel rect
//!   3. the panel vanishing locally must NOT re-anchor onto a same-size screen
//!   4. shared-panel ownership must survive a host restart
//!   5. heavy traffic + geometry churn must never desync the Noise nonce

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// base64 of 32 zero bytes — both sides share it, replacing real pairing.
const PSK: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// Mac-like host: A (main) + its copy of the shared panel B to the right.
const HOST_MONS: &str = "0,0,2560,1440;2560,0,2560,1440";
/// Windows-like client: its copy of B (primary) + a 1080p C above it.
const CLIENT_MONS: &str = "0,0,2560,1440;636,-1080,1920,1080";

struct Machine {
    child: Child,
    ctl: Option<BufReader<TcpStream>>,
    cfg_dir: PathBuf,
    log: PathBuf,
    name: &'static str,
}

impl Machine {
    fn spawn(
        name: &'static str,
        cfg_toml: &str,
        monitors: &str,
        ctl_port: u16,
        scenario: &str,
    ) -> Machine {
        let cfg_dir = std::env::temp_dir().join(format!("kayiver-sim-{scenario}-{name}"));
        let _ = std::fs::remove_dir_all(&cfg_dir);
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("config.toml"), cfg_toml).unwrap();
        Machine::spawn_in(name, cfg_dir, monitors, ctl_port)
    }

    /// Start (or restart) a machine on an EXISTING config dir — the deploy /
    /// crash-recovery flow, where persisted state must carry over.
    fn spawn_in(name: &'static str, cfg_dir: PathBuf, monitors: &str, ctl_port: u16) -> Machine {
        let log = cfg_dir.join("kayiver.log");
        let _ = std::fs::remove_file(&log); // fresh log per process lifetime
        let child = Command::new(env!("CARGO_BIN_EXE_kayiver"))
            .args(["run", "--no-gui"])
            .env("KAYIVER_CONFIG_DIR", &cfg_dir)
            .env("KAYIVER_SIM_CTL", ctl_port.to_string())
            .env("KAYIVER_SIM_UI", (ctl_port + 10_000).to_string())
            .env("KAYIVER_SIM_MONITORS", monitors)
            .env("KAYIVER_LOGFILE", &log)
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kayiver sim process");
        let mut m = Machine { child, ctl: None, cfg_dir, log, name };
        m.connect_ctl(ctl_port);
        m
    }

    fn connect_ctl(&mut self, port: u16) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => {
                    s.set_nodelay(true).unwrap();
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    self.ctl = Some(BufReader::new(s));
                    return;
                }
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => panic!("{}: sim ctl port {port} never came up: {e}", self.name),
            }
        }
    }

    fn ctl(&mut self, cmd: serde_json::Value) -> serde_json::Value {
        let r = self.ctl.as_mut().expect("ctl connected");
        writeln!(r.get_mut(), "{cmd}").expect("ctl write");
        let mut line = String::new();
        r.read_line(&mut line).expect("ctl read");
        serde_json::from_str(&line).expect("ctl reply json")
    }

    fn state(&mut self) -> serde_json::Value {
        self.ctl(serde_json::json!({ "op": "state" }))
    }

    fn injected(&mut self) -> Vec<serde_json::Value> {
        self.ctl(serde_json::json!({ "op": "injected" }))["events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.cfg_dir.join("config.toml")).unwrap_or_default()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for: {what}");
}

fn editor_request(port: u16, method: &str, path: &str, payload: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port + 10_000)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.into())
}

fn host_cfg(port: u16) -> String {
    format!(
        r#"name = "simhost"
mode = "host"
port = {port}
edge_dwell_ms = 0

[[peers]]
name = "simwin"
psk = "{PSK}"
os = "windows"

[[peers.screens]]
x = 0
y = 0
w = 2560
h = 1440

[[peers.screens]]
x = 636
y = -1080
w = 1920
h = 1080

[[layout.links]]
from = "simhost"
edge = "right"
to = "simwin"

[shared_monitor]
local_index = 2
peer = "simwin"
peer_index = 0
hotkey = true

[shared_monitor.local_rect]
x = 2560
y = 0
w = 2560
h = 1440

[shared_monitor.peer_rect]
x = 0
y = 0
w = 2560
h = 1440
"#
    )
}

fn client_cfg(port: u16) -> String {
    format!(
        r#"name = "simwin"
mode = "client"
port = {port}

[[peers]]
name = "simhost"
psk = "{PSK}"
addr = "127.0.0.1:{port}"
"#
    )
}

/// The client as real pairing leaves it: with its OWN copy of the shared
/// panel config (local = its panel copy, peer = the host's), and a stale,
/// restart-restored belief that the panel is currently its.
fn client_cfg_shared(port: u16) -> String {
    format!(
        r#"{}
[[layout.links]]
from = "simwin"
edge = "left"
to = "simhost"

[shared_monitor]
local_index = 0
peer = "simhost"
peer_index = 2
hotkey = true
last_owner = "simwin"

[shared_monitor.local_rect]
x = 0
y = 0
w = 2560
h = 1440

[shared_monitor.peer_rect]
x = 2560
y = 0
w = 2560
h = 1440
"#,
        client_cfg(port)
    )
}

/// Spawn a connected host+client pair for one scenario. `base` must be unique
/// per scenario so parallel tests never share a port.
fn desk(scenario: &'static str, base: u16) -> (Machine, Machine) {
    let port = base;
    let mut host = Machine::spawn("host", &host_cfg(port), HOST_MONS, base + 1, scenario);
    let mut client = Machine::spawn("client", &client_cfg(port), CLIENT_MONS, base + 2, scenario);
    // (The right edge is legitimately a WALL on this desk — the panel fills
    // it and C is above, not beyond — so probe the session, not the portals.)
    wait_until("host sees the client", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });
    wait_until("both desks installed the same identified topology", Duration::from_secs(10), || {
        let h=host.state();let c=client.state();
        h["navigation"]["surfaces"].as_u64().is_some_and(|n|n>=3) &&
            h["navigation"]["revision"] == c["navigation"]["revision"] &&
            h["navigation"]["surfaces"] == c["navigation"]["surfaces"]
    });
    // The host pushes its editor view on connect; the client's /api/state
    // must mirror it (machines by name, links, shared panel) — that is what
    // keeps the two editors in sync.
    (host, client)
}

/// Give the panel to the client (hotkey toggle) and wait for the local block.
fn give_panel_to_client(host: &mut Machine) {
    assert!(host.ctl(serde_json::json!({ "op": "hotkey" }))["ok"].as_bool().unwrap());
    wait_until("host blocks its panel copy", Duration::from_secs(5), || {
        !host.state()["blocked"].is_null()
    });
}

/// Drive the host's virtual cursor from A diagonally into the blocked panel
/// (|dy| > |dx| on the entering step — the motion that used to misread the
/// entry edge) and return the client's resulting warp (x, y).
fn cross_diagonally(host: &mut Machine, client: &mut Machine) -> (i64, i64) {
    client.injected(); // drain anything stale
    for (x, y) in [(2300, 700), (2480, 700), (2550, 700), (2565, 760)] {
        host.ctl(serde_json::json!({ "op": "warp", "x": x, "y": y }));
        std::thread::sleep(Duration::from_millis(40)); // let the ordered receiver apply each sample
    }
    let mut landing = None;
    wait_until("client receives the EnterAt warp", Duration::from_secs(10), || {
        let evs = client.injected();
        landing = evs
            .iter()
            .find(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0)
            .map(|e| (e["x"].as_i64().unwrap(), e["y"].as_i64().unwrap()));
        landing.is_some()
    });
    landing.unwrap()
}

// ------------------------------------------------------------ scenarios ----

#[test]
fn physical_mouse_pauses_incoming_input_and_resumes_the_same_session() {
    let (mut host, mut client) = desk("physical-mouse-priority", 28940);
    give_panel_to_client(&mut host);
    cross_diagonally(&mut host, &mut client);
    client.injected();

    host.ctl(serde_json::json!({"op":"input_key","key":4,"pressed":true}));
    wait_until("remote key is down", Duration::from_secs(2), || {
        client.injected().iter().any(|e| e["kind"] == "key" && e["pressed"] == true)
    });
    client.ctl(serde_json::json!({"op":"local_mouse"}));
    wait_until("local movement releases remote input", Duration::from_secs(2), || {
        client.injected().iter().any(|e| e["kind"] == "release_all")
    });

    for _ in 0..3 {
        client.ctl(serde_json::json!({"op":"local_mouse"}));
        host.ctl(serde_json::json!({"op":"input_move","dx":12,"dy":0}));
        host.ctl(serde_json::json!({"op":"input_wheel","dx":0,"dy":-120}));
        std::thread::sleep(Duration::from_millis(180));
        assert!(client.injected().iter().all(|e| e["kind"] != "wheel" && e["kind"] != "mouse_to"));
    }
    assert_eq!(client.state()["driven"], true);
    std::thread::sleep(Duration::from_millis(500));
    host.ctl(serde_json::json!({"op":"input_wheel","dx":0,"dy":-120}));
    wait_until("remote input resumes after local mouse stops", Duration::from_secs(2), || {
        client.injected().iter().any(|e| e["kind"] == "wheel")
    });
    assert_eq!(host.state()["forwarding"], true);
}

#[test]
fn macos_modifier_snapshots_release_stale_shift_before_remote_scroll() {
    let (mut host,mut client)=desk("scroll-stale-shift",28240);
    give_panel_to_client(&mut host);
    cross_diagonally(&mut host,&mut client);
    client.injected();
    // Two identical flagsChanged reports must leave Shift DOWN, not toggle
    // it back up. Then lose its release and receive an unmodified wheel.
    for _ in 0..2 {host.ctl(serde_json::json!({"op":"input_macos_flags","flags":0x20002}));}
    host.ctl(serde_json::json!({"op":"input_wheel","macos_flags":0x20002,"dx":0,"dy":-120}));
    host.ctl(serde_json::json!({"op":"input_wheel","macos_flags":0,"dx":0,"dy":-120}));
    let mut received=Vec::new();
    wait_until("wheel after missed Shift release",Duration::from_secs(5),|| {
        received.extend(client.injected());
        received.iter().filter(|e|e["kind"]=="wheel").count()==2
    });
    let relevant:Vec<_>=received.into_iter().filter(|e|e["kind"]=="key" || e["kind"]=="wheel").collect();
    assert_eq!(relevant.len(),4,"duplicate flags must not introduce a second press or an early release: {relevant:?}");
    assert_eq!(relevant[0]["key"],0xe1);assert_eq!(relevant[0]["pressed"],true);
    assert_eq!(relevant[1]["kind"],"wheel");
    assert_eq!(relevant[2]["key"],0xe1);assert_eq!(relevant[2]["pressed"],false);
    assert_eq!(relevant[3]["kind"],"wheel");
}


/// Bug class #1: a diagonal entry (|dy| > |dx|) used to be read as a TOP-edge
/// entry and dumped the cursor in the peer's top-left corner. The entry point
/// of prev→cur crosses B's left edge at y = 740; the peer must be warped to
/// its panel's left inset at that exact height.
#[test]
fn diagonal_cross_lands_at_entry_height() {
    let (mut host, mut client) = desk("cross", 27200);
    give_panel_to_client(&mut host);
    let (x, y) = cross_diagonally(&mut host, &mut client);
    assert_eq!(x, 5, "crossing must preserve the 5px remainder, got x={x}");
    assert_eq!(y,760,"diagonal remainder must preserve the final height");
    assert!(
        host.state()["forwarding"].as_bool().unwrap(),
        "host must be forwarding after the handover"
    );

    // Mac hosts remap modifiers for a Windows peer; other hosts retain HID codes.
    // The peer's config says os = "windows". Defaults: ⌘ (0xE3) → Ctrl (224),
    // ⌥ (0xE2) → Win (227), ⌃ (0xE0) → Ctrl (224). Press+release both.
    client.injected();
    for (send, mac_want) in [(0xE3u16, 224i64), (0xE2u16, 227i64), (0xE0u16, 224i64)] {
        let want = if cfg!(target_os = "macos") { mac_want } else { i64::from(send) };
        for pressed in [true, false] {
            let r = host.ctl(serde_json::json!({ "op": "input_key", "key": send, "pressed": pressed }));
            assert!(r["ok"].as_bool().unwrap(), "key inject failed: {r}");
        }
        let mut got = Vec::new();
        wait_until("client receives the remapped key", Duration::from_secs(5), || {
            got.extend(client.injected());
            got.iter().filter(|e| e["kind"] == "key").count() >= 2
        });
        for e in got.iter().filter(|e| e["kind"] == "key") {
            assert_eq!(e["key"].as_i64().unwrap(), want, "HID {send:#x} must remap to {want}");
        }
    }
}

/// Bug class #2: switching the client's primary display re-anchors every rect
/// (B moved to (-638,1080)); the host's peer_rect must follow within seconds
/// and the next crossing must land inside the panel's NEW location.
#[test]
fn primary_display_switch_rederives_peer_rect() {
    let (mut host, mut client) = desk("primary", 27210);
    let r = client.ctl(serde_json::json!({
        "op": "set_monitors",
        "monitors": [[-638, 1080, 2560, 1440], [0, 0, 1920, 1080]],
    }));
    assert!(r["ok"].as_bool().unwrap());
    wait_until("host re-derives peer_rect to the new panel position", Duration::from_secs(10), || {
        let cfg = host.config_text();
        cfg.contains("x = -638") && cfg.contains("y = 1080")
    });
    give_panel_to_client(&mut host);
    let (x, y) = cross_diagonally(&mut host, &mut client);
    assert_eq!(x, -633, "5px remainder on the moved panel, got x={x}");
    assert!((1835..=1845).contains(&y), "entry height inside the moved panel (~1820), got y={y}");
}

/// Bug class #3: when the panel disappears from the host's own display list
/// (its input switched away for a moment), the re-derivation must NOT re-anchor
/// onto A just because A has the same resolution — that glued the peer's
/// screens onto the wrong monitor ("A suddenly crosses to C").
#[test]
fn vanished_panel_never_reanchors_to_same_size_screen() {
    let (mut host, mut client) = desk("vanish", 27220);
    // Panel gone locally; only A (same 2560x1440!) remains.
    assert!(host.ctl(serde_json::json!({
        "op": "set_monitors", "monitors": [[0, 0, 2560, 1440]],
    }))["ok"]
        .as_bool()
        .unwrap());
    // Nudge the client's geometry so the host runs its re-derivation path.
    assert!(client.ctl(serde_json::json!({
        "op": "set_monitors",
        "monitors": [[0, 0, 2560, 1440], [640, -1080, 1920, 1080]],
    }))["ok"]
        .as_bool()
        .unwrap());
    wait_until("host processed the client geometry update", Duration::from_secs(10), || {
        host.log_text().contains("geometry update")
    });
    let cfg = host.config_text();
    assert!(
        cfg.contains("x = 2560"),
        "local_rect must still point at the (absent) panel, not re-anchor onto A:\n{cfg}"
    );
}

/// Bug class #4: shared-panel ownership must survive a host restart — a
/// deploy used to silently claim the panel back and cover the client's screen
/// (and its fullscreen game) with the notice overlay.
#[test]
fn owner_survives_host_restart() {
    let (mut host, mut client) = desk("owner", 27230);
    give_panel_to_client(&mut host);
    wait_until("owner persisted", Duration::from_secs(5), || {
        host.config_text().contains(r#"last_owner = "simwin""#)
    });
    wait_until("local ownership change shows notice on the resolved panel", Duration::from_secs(5), || {
        let state = host.state();
        !state["blocked"].is_null() && state["passive_notice"] == state["blocked"]
    });
    // The local notice can settle before its ownership update has crossed
    // the socket and been applied by the peer. Observe both desks before
    // asserting the active screen is uncovered or restarting the host.
    wait_until("active peer applies ownership and clears its notice", Duration::from_secs(5), || {
        let state=client.state();
        state["blocked"].is_null() && state["passive_notice"].is_null()
    });
    // Kill and restart the host on the SAME config dir — the deploy flow.
    let dir = host.cfg_dir.clone();
    drop(host);
    let mut host = Machine::spawn_in("host", dir, HOST_MONS, 27231);
    wait_until("client reconnects to restarted host", Duration::from_secs(20), || {
        host.log_text().contains("client connected: simwin")
    });
    wait_until("restored owner blocks the host's panel copy", Duration::from_secs(5), || {
        !host.state()["blocked"].is_null()
    });
    wait_until("restart restores notice before a new ownership request", Duration::from_secs(5), || {
        let state = host.state();
        state["passive_notice"] == state["blocked"] && !state["passive_notice"].is_null()
    });
    host.ctl(serde_json::json!({ "op": "hotkey" }));
    wait_until("active host clears notice and passive peer shows its own geometry", Duration::from_secs(5), || {
        let h = host.state();
        let c = client.state();
        h["blocked"].is_null() && h["passive_notice"].is_null()
            && !c["blocked"].is_null() && c["passive_notice"] == c["blocked"]
    });
}

/// Dial failures cannot clear a notice while the locally saved owner still
/// makes this panel passive (including when no peer is reachable at startup).
#[test]
fn passive_notice_survives_failed_dials() {
    let cfg = host_cfg(27620)
        .replace("mode = \"host\"", "mode = \"client\"")
        .replace("hotkey = true", "hotkey = true\nlast_owner = \"simwin\"")
        .replace("os = \"windows\"", "os = \"windows\"\naddr = \"127.0.0.1:27622\"");
    let mut host = Machine::spawn("host", &cfg, HOST_MONS, 27621, "passivenotice");
    wait_until("offline owner restores the passive panel", Duration::from_secs(5), || {
        !host.state()["blocked"].is_null()
    });
    // Cover multiple connection failures and the reconnect backoff.
    std::thread::sleep(Duration::from_secs(6));
    assert!(host.log_text().contains("connection failed"), "must exercise the failed dial path");
    let state = host.state();
    assert_eq!(state["passive_notice"], state["blocked"], "failed dial hid a still-passive panel");
    assert!(!state["passive_notice"].is_null());
}

/// The headline of the symmetric engine: the machine that used to be a
/// pure "client" can now take control of the other one. It arms a portal edge
/// of its own (adopting the link from the peer's Welcome, since pairing never
/// wrote one on that side), grabs the cursor on an edge hit, and the peer
/// becomes the one being driven.
#[test]
fn client_can_take_control_of_the_host() {
    let (mut host, mut client) = desk("clientdrive", 27260);
    wait_until("client arms a portal edge of its own", Duration::from_secs(15), || {
        client.state()["portals"].as_array().is_some_and(|a| !a.is_empty())
    });
    host.injected(); // drain anything stale

    assert!(client.ctl(serde_json::json!({ "op": "warp", "x": 1500, "y": 2 }))["ok"]
        .as_bool()
        .unwrap());
    wait_until("client takes control", Duration::from_secs(5), || {
        client.state()["forwarding"].as_bool().unwrap_or(false)
    });
    // The host is now the driven side: it injects what the client sends.
    wait_until("host injects the client's input", Duration::from_secs(10), || {
        client.ctl(serde_json::json!({ "op": "input_move", "dx": 12, "dy": 0 }));
        !host.injected().is_empty()
    });
    // While driven, the host's own edges are disarmed — a physical nudge there
    // must not start a second, competing crossing.
    assert!(
        host.state()["portals"].as_array().unwrap().is_empty(),
        "driven side must disarm its portal edges"
    );
}

/// Bug class #6: every route for switching the shared panel — hotkey, tray,
/// editor button, `kayiver monitor` — used to work only on the machine running
/// the router. On the other machine the hotkey reached no hook at all and the
/// editor button 400'd into an empty `catch`, so the panel silently refused to
/// switch. The client now captures locally (portals stay empty, so it can
/// never grab the cursor) and asks the router over the wire.
#[test]
fn client_can_switch_the_shared_panel() {
    let (mut host, mut client) = desk("clientflip", 27250);
    // Panel starts with the host; press the hotkey on the CLIENT.
    assert!(client.ctl(serde_json::json!({ "op": "hotkey" }))["ok"].as_bool().unwrap());
    wait_until("host hands the panel over and blocks its own copy", Duration::from_secs(10), || {
        !host.state()["blocked"].is_null()
    });
    assert!(host.config_text().contains(r#"last_owner = "simwin""#));

    // And back again, so this isn't a one-way latch.
    assert!(client.ctl(serde_json::json!({ "op": "hotkey" }))["ok"].as_bool().unwrap());
    wait_until("host takes the panel back", Duration::from_secs(10), || {
        host.state()["blocked"].is_null()
    });
}

#[test]
fn ten_shared_panels_switch_together_even_when_no_local_screen_is_visible() {
    use std::fmt::Write as _;
    const SCREENS: usize = 10;
    let base = 28440;
    let mut host_config = format!(
        "name = \"simhost\"\nmode = \"host\"\nport = {base}\n[[peers]]\nname = \"simwin\"\npsk = \"{PSK}\"\n"
    );
    let mut host_monitors = Vec::new();
    let mut client_monitors = Vec::new();
    for index in 0..SCREENS {
        let local_x = index * 1280;
        let peer_x = index * 1600;
        host_monitors.push(format!("{local_x},0,1280,800"));
        client_monitors.push(format!("{peer_x},0,1600,1000"));
        let table = if index == 0 { "[shared_monitor]" } else { "[[shared_monitor_pairs]]" };
        writeln!(host_config, r#"
{table}
local_index = {index}
peer = "simwin"
peer_index = {index}
local_rect = {{ x = {local_x}, y = 0, w = 1280, h = 800 }}
peer_rect = {{ x = {peer_x}, y = 0, w = 1600, h = 1000 }}
"#).unwrap();
    }
    let mut host = Machine::spawn(
        "host", &host_config, &host_monitors.join(";"), base + 1, "ten-panels",
    );
    let mut client = Machine::spawn(
        "client", &client_cfg(base), &client_monitors.join(";"), base + 2, "ten-panels",
    );
    let blocked = |state: serde_json::Value| state["blocked_panels"].as_array().unwrap().len();
    wait_until("all client copies are passive", Duration::from_secs(10), || {
        let client_state = client.state();
        client_state["navigation"]["surfaces"].as_u64() == Some(SCREENS as u64) && blocked(client_state) == SCREENS
    });
    client.ctl(serde_json::json!({"op":"hotkey"}));
    wait_until("all host copies are passive and client copies are active", Duration::from_secs(10), || {
        blocked(host.state()) == SCREENS && blocked(client.state()) == 0
    });
    host.ctl(serde_json::json!({"op":"warp","x":11800,"y":360}));
    host.ctl(serde_json::json!({"op":"input_move","dx":20,"dy":0}));
    wait_until("motion from the hidden tenth copy reaches the visible tenth panel", Duration::from_secs(5), || {
        let state = client.state();
        state["driven"] == true && state["cursor"][0].as_i64().is_some_and(|x| (14400..16000).contains(&x))
    });
    host.ctl(serde_json::json!({"op":"hotkey"}));
    wait_until("ownership returns to the host and releases forwarding", Duration::from_secs(10), || {
        let host_state = host.state();
        host_state["forwarding"] == false && blocked(host_state) == 0 && blocked(client.state()) == SCREENS
    });

    let (_, state) = editor_request(base + 1, "GET", "/api/state", "");
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    let panels = state["shared_monitors"].as_array().unwrap();
    assert_eq!(panels.len(), SCREENS);
    let owners: std::collections::BTreeMap<_, _> = panels.iter().enumerate().map(|(i, panel)| {
        (panel["key"].as_str().unwrap(), if i == 1 { "simwin" } else { "simhost" })
    }).collect();
    let save = serde_json::json!({"action":"save", "name":"Split", "owners":owners});
    assert_eq!(editor_request(base + 2, "POST", "/api/presets", &save.to_string()).0, 200);
    let apply = serde_json::json!({"action":"apply", "name":"Split"});
    assert_eq!(editor_request(base + 2, "POST", "/api/presets", &apply.to_string()).0, 200);
    wait_until("each desk blocks only the other owner's screens", Duration::from_secs(5), || {
        let h = host.state();
        let c = client.state();
        h["blocked_panels"] == serde_json::json!([{"x":1280,"y":0,"w":1280,"h":800}])
            && blocked(c) == SCREENS - 1
    });
    wait_until("client menu marks the preset active", Duration::from_secs(5), || {
        let (_, body) = editor_request(base + 2, "GET", "/api/presets", "");
        let menu: serde_json::Value = serde_json::from_str(&body).unwrap();
        menu == serde_json::json!([{"name":"Split","active":true}])
    });
}

/// Bug class #7: reclaiming the panel while still forwarding to the peer must
/// pull input home, not just flip the display-side bookkeeping.
///
/// The real desk hit this by crossing HOST→panel (forwarding starts), then
/// pressing the hotkey again before ever leaving through a portal — exactly
/// what happens when the panel is flipped back with the peer's cursor still
/// resting on it. `set_shared_owner` used to only touch `blocked` and the
/// persisted owner, leaving `forwarding` (and focus) untouched: the panel
/// visibly showed the host again while every keystroke and mouse move kept
/// going to the peer, with no portal left to cross back through since the
/// host was never actually "away". That reads as the desk being stuck on the
/// peer's side.
#[test]
fn reclaiming_panel_mid_forward_pulls_input_home() {
    let (mut host, mut client) = desk("reclaim", 27310);
    give_panel_to_client(&mut host);
    cross_diagonally(&mut host, &mut client);
    assert!(host.state()["forwarding"].as_bool().unwrap(), "handover must have started forwarding");

    // Flip the panel back to the host WITHOUT the peer ever reporting a
    // portal exit (CursorLeft) — the hotkey/editor/physical-switch path.
    assert!(host.ctl(serde_json::json!({ "op": "hotkey" }))["ok"].as_bool().unwrap());
    wait_until("host stops forwarding once it reclaims the panel", Duration::from_secs(5), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });
    wait_until("host unblocks its own panel copy", Duration::from_secs(5), || {
        host.state()["blocked"].is_null()
    });

    // The client's cursor was left sitting on ITS copy of the panel — which
    // the reclaim just blocked. Its guard must NOT read that as a fresh
    // "moved onto the shared panel" and hand control straight back to us:
    // that put the host into "driven by the client" with nobody at the
    // client's desk, and while driven the host's own guard is a no-op, so
    // the host could never cross onto the panel again (the real-desk "stuck
    // on the Mac" symptom).
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !host.state()["driven"].as_bool().unwrap(),
        "host must not end up driven by a client nobody is sitting at:\n{}",
        host.log_text()
    );
    assert!(!host.log_text().contains("is driving this desk"), "spurious EnterAt after reclaim");
    // Its cursor must end up on a monitor that is actually showing it — not
    // on the hidden panel, and not skipped out to x=-1 off the desktop (the
    // panel's left edge is also that desk's portal edge).
    wait_until("client parks its cursor on a visible monitor", Duration::from_secs(5), || {
        let st = client.state();
        let c = st["cursor"].as_array().unwrap();
        let (x, y) = (c[0].as_i64().unwrap(), c[1].as_i64().unwrap());
        let inside = |r: &serde_json::Value| {
            let r = r.as_array().unwrap();
            let (rx, ry, rw, rh) =
                (r[0].as_i64().unwrap(), r[1].as_i64().unwrap(), r[2].as_i64().unwrap(), r[3].as_i64().unwrap());
            x >= rx && x < rx + rw && y >= ry && y < ry + rh
        };
        !inside(&st["blocked"]) && st["monitors"].as_array().unwrap().iter().any(inside)
    });

    // And the desk is fully usable again: hand the panel over and cross a
    // second time. (Move the host cursor back onto A first — the reclaim
    // warped it onto the panel, and a cursor already resting there when the
    // panel flips is deliberately carried over at once.)
    host.ctl(serde_json::json!({ "op": "warp", "x": 1000, "y": 700 }));
    std::thread::sleep(Duration::from_millis(50));
    give_panel_to_client(&mut host);
    cross_diagonally(&mut host, &mut client);
    assert!(host.state()["forwarding"].as_bool().unwrap(), "second handover must forward again");
}

/// Bug class #10: (re)connecting must never hand control to a desk nobody is
/// sitting at, and the two desks must agree on who the panel shows.
///
/// The real desk hit this at EVERY restart: the client's cursor was left
/// resting on its copy of the panel; the host re-sent its block on connect;
/// the client's guard read "cursor inside a freshly blocked rect" as a real
/// entry and took control of the host — whose own guard is a no-op while
/// driven, so the host could never cross onto the panel again. On top, both
/// sides re-asserted their own restart-restored owner on connect, so the two
/// desks blocked opposite panels.
#[test]
fn reconnect_never_hands_control_to_an_empty_desk() {
    let scenario = "reconnect";
    let base = 27320;
    let mut host = Machine::spawn("host", &host_cfg(base), HOST_MONS, base + 1, scenario);
    let mut client = Machine::spawn("client", &client_cfg_shared(base), CLIENT_MONS, base + 2, scenario);
    // (The sim cursor starts at (100,100): on the client that is ON its panel copy.)
    let settle = |host: &mut Machine, client: &mut Machine, when: &str| {
        wait_until(&format!("client blocks its panel copy ({when})"), Duration::from_secs(10), || {
            !client.state()["blocked"].is_null()
        });
        std::thread::sleep(Duration::from_millis(700));
        assert!(!host.state()["driven"].as_bool().unwrap(), "{when}: host driven by an empty desk:\n{}", host.log_text());
        assert!(!host.log_text().contains("is driving this desk"), "{when}: spurious handover");
        assert!(host.state()["blocked"].is_null(), "{when}: client's stale owner blocked the host's panel");
        assert!(!client.state()["forwarding"].as_bool().unwrap(), "{when}: client forwarding to nobody");
        let st = client.state();
        let c = st["cursor"].as_array().unwrap();
        let (x, y) = (c[0].as_i64().unwrap(), c[1].as_i64().unwrap());
        assert!(!(x < 2560 && y >= 0), "{when}: client cursor still on the hidden panel at ({x},{y})");
    };
    settle(&mut host, &mut client, "first connect");
    // The client adopted the arbiter's owner, and persisted it.
    wait_until("client persists the adopted owner", Duration::from_secs(5), || {
        client.config_text().contains(r#"last_owner = "simhost""#)
    });

    // Put the client's cursor back on its panel copy and restart the host —
    // the deploy / crash flow, where the host re-sends its block on reconnect.
    client.ctl(serde_json::json!({ "op": "warp", "x": 100, "y": 100 }));
    let dir = host.cfg_dir.clone();
    drop(host);
    let mut host = Machine::spawn_in("host", dir, HOST_MONS, base + 1);
    wait_until("client reconnects to restarted host", Duration::from_secs(20), || {
        host.log_text().contains("client connected: simwin")
    });
    settle(&mut host, &mut client, "after host restart");

    // And the desk works: hand the panel over and cross.
    host.ctl(serde_json::json!({ "op": "warp", "x": 1000, "y": 700 }));
    std::thread::sleep(Duration::from_millis(50));
    give_panel_to_client(&mut host);
    cross_diagonally(&mut host, &mut client);
    assert!(host.state()["forwarding"].as_bool().unwrap());
}

/// Bug class #12: the shared panel's edge that leads to a peer monitor
/// BEYOND it must arm itself from geometry, not wait for a layout link. The
/// link that puts C above the panel is drawn on the PEER's side (C-bottom
/// touches the panel), so it only arms the PEER's edge; this desk's top edge
/// stayed unarmed, the hook never fired, and the cursor could not leave the
/// panel upward toward C at all — the "B shared / Mac active, still can't get
/// to Windows C" bug. Here the host has NO top link (only right), yet must
/// cross up onto C.
#[test]
fn shared_panel_arms_the_edge_to_a_beyond_monitor_without_a_link() {
    let (mut host, mut client) = desk("beyondarm", 27340);
    // Panel starts with the host, so its own copy is not blocked and the
    // cursor can sit on it. C is at (636,-1080) on the client — above the
    // panel copy — so the host's TOP edge should now be armed.
    wait_until("host arms its top edge from panel geometry", Duration::from_secs(10), || {
        host.state()["portals"].as_array().unwrap().iter().any(|e| e == "Top")
    });
    // The host has no top LINK — only the right one from host_cfg.
    assert!(!host.config_text().contains(r#"edge = "top""#), "test premise: no top link exists");

    client.injected(); // drain
    host.ctl(serde_json::json!({ "op": "warp", "x": 3800, "y": 40 }));
    let r = host.ctl(serde_json::json!({ "op": "edge", "edge": "top", "ratio": 3800.0 / 5120.0 }));
    assert!(r["ok"].as_bool().unwrap_or(false), "top edge must be armed and cross: {r}");

    let mut landing = None;
    wait_until("client is driven onto C above the panel", Duration::from_secs(10), || {
        let evs = client.injected();
        landing = evs.iter().find(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0)
            .map(|e| e["y"].as_i64().unwrap());
        landing.is_some()
    });
    assert!(landing.unwrap() < 0, "must land on C (negative y, above the panel), got y={}", landing.unwrap());
    assert!(host.state()["forwarding"].as_bool().unwrap(), "host must be forwarding to the client");
}

#[test]
fn moving_a_local_monitor_keeps_real_shared_edge_segments_available() {
    let port = 27420;
    let mut host = Machine::spawn("host", &host_cfg(port),
        "0,0,2560,1440;2560,0,2560,1440;0,-982,1512,982", port + 1, "boundsrefresh");
    let mut client = Machine::spawn("client", &client_cfg(port), CLIENT_MONS,
        port + 2, "boundsrefresh");
    wait_until("client connects", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });
    // A separate laptop above the desktop must not hide the actual shared
    // panel top edge. Only real edge segments govern a crossing.
    wait_until("real panel top edge is available before laptop moves", Duration::from_secs(10), || {
        host.state()["portals"].as_array().unwrap().iter().any(|e| e == "Top")
    });
    // Moving the laptop changes the desktop bounds, but not the panel seam.
    host.ctl(serde_json::json!({"op":"set_monitors", "monitors":[
        [0,0,2560,1440], [2560,0,2560,1440], [-1512,273,1512,982]
    ]}));
    wait_until("top crossing follows the new desktop bounds", Duration::from_secs(10), || {
        let state=host.state();
        state["capture_bounds"][0] == -1512 && state["capture_bounds"][1] == 0 &&
            state["portals"].as_array().unwrap().iter().any(|e| e == "Top")
    });
    client.injected();
    let ratio = (3800.0 + 1512.0) / (5120.0 + 1512.0);
    assert!(host.ctl(serde_json::json!({"op":"edge", "edge":"top", "ratio":ratio}))["ok"].as_bool().unwrap());
    wait_until("cursor lands on the Windows screen above the panel", Duration::from_secs(5), || {
        client.injected().iter().any(|e| e["kind"] == "mouse_to" &&
            e["x"].as_i64().is_some_and(|x| (636..2556).contains(&x)) &&
            e["y"].as_i64().is_some_and(|y| (-1080..0).contains(&y)))
    });
}

#[test]
fn crossing_to_the_windows_screen_above_survives_a_primary_switch() {
    let port = 27430;
    let mut host = Machine::spawn("host", &host_cfg(port),
        "0,0,2560,1440;2560,0,2560,1440;-1512,273,1512,982", port + 1, "aboveprimary");
    let mut client = Machine::spawn("client", &client_cfg(port), CLIENT_MONS,
        port + 2, "aboveprimary");
    wait_until("client connects", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });
    // The separate Windows screen becomes primary; its panel copy moves below it.
    client.ctl(serde_json::json!({"op":"set_monitors", "monitors":[
        [0,0,1920,1080], [-163,1080,2560,1440]
    ]}));
    wait_until("host uses the moved panel", Duration::from_secs(10), || {
        let cfg = host.config_text();
        cfg.contains("x = -163") && cfg.contains("y = 1080")
    });
    // Persisting the config precedes publication of the versioned topology.
    // Exercise the crossing only once both real routers have installed it.
    wait_until("both routers install the moved-panel topology", Duration::from_secs(10), || {
        let h=host.state(); let c=client.state();
        h["navigation"]["layout"]==c["navigation"]["layout"]
            && h["navigation"]["layout"]["surfaces"].as_array().is_some_and(|surfaces|
                surfaces.iter().any(|s|s["machine"]=="simwin"
                    && s["rect"]==serde_json::json!({"x":0,"y":0,"w":1920,"h":1080})))
            && c["capture_bounds"]==serde_json::json!([-163,0,2560,2520])
    });
    client.injected();
    let ratio = (3600.0 + 1512.0) / (5120.0 + 1512.0);
    assert!(host.ctl(serde_json::json!({"op":"edge", "edge":"top", "ratio":ratio}))["ok"].as_bool().unwrap());
    wait_until("cursor lands on D above the shared panel", Duration::from_secs(5), || {
        client.injected().iter().any(|e| e["kind"] == "mouse_to" &&
            e["x"].as_i64().is_some_and(|x| (0..1920).contains(&x)) &&
            e["y"].as_i64().is_some_and(|y| (900..1080).contains(&y)))
    });
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":-100}));
    wait_until("input stays on D", Duration::from_secs(5), || {
        client.state()["cursor"][1].as_i64().is_some_and(|y| (800..980).contains(&y))
    });
    assert!(host.state()["forwarding"].as_bool().unwrap());
    assert!(!client.state()["blocked"].is_null(), "moving to D must not change the panel owner");
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":300}));
    wait_until("crossing down returns to C", Duration::from_secs(5), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });
    let cursor = host.state()["cursor"].clone();
    assert!(cursor[0].as_i64().is_some_and(|x| (3500..3700).contains(&x)), "must return at the same horizontal position: {cursor}");
    assert!(cursor[1].as_i64().is_some_and(|y| (195..=200).contains(&y)), "must keep movement remaining after the top seam: {cursor}");
}

#[test]
fn stale_client_panel_pair_is_repaired_before_crossing_back() {
    let port = 27440;
    let host_config = host_cfg(port)
        .replace("x = 0\ny = 0\nw = 2560\nh = 1440", "x = -163\ny = 1080\nw = 2560\nh = 1440")
        .replace("x = 636\ny = -1080", "x = 0\ny = 0");
    // This matches the broken Windows config: D paired with A, while the
    // arbiter and both editor views pair the shared panel C/E.
    let client_config = client_cfg_shared(port)
        .replace("last_owner = \"simwin\"", "last_owner = \"simhost\"")
        .replace("[shared_monitor.local_rect]\nx = 0\ny = 0\nw = 2560\nh = 1440",
            "[shared_monitor.local_rect]\nx = 0\ny = 0\nw = 1920\nh = 1080")
        .replace("[shared_monitor.peer_rect]\nx = 2560", "[shared_monitor.peer_rect]\nx = 0");
    let mut host = Machine::spawn("host", &host_config, HOST_MONS, port + 1, "stalepair");
    let mut client = Machine::spawn("client", &client_config,
        "0,0,1920,1080;-163,1080,2560,1440", port + 2, "stalepair");
    wait_until("client persists the arbiter's C/E pair", Duration::from_secs(10), || {
        let cfg = client.config_text();
        cfg.contains("[shared_monitor.local_rect]\nx = -163\ny = 1080") &&
            cfg.contains("[shared_monitor.peer_rect]\nx = 2560\ny = 0")
    });
    assert!(!client.state()["portals"].as_array().unwrap().iter().any(|e| e == "Right"),
        "D's right edge must not lead to the shared panel");
    assert!(host.ctl(serde_json::json!({"op":"edge", "edge":"top", "ratio":3600.0/5120.0}))["ok"].as_bool().unwrap());
    wait_until("Windows is driven on D", Duration::from_secs(5), || {
        client.state()["driven"].as_bool().unwrap()
    });
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":300}));
    wait_until("crossing D's taskbar seam returns to C", Duration::from_secs(5), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });
    let cursor = host.state()["cursor"].clone();
    assert!(cursor[0].as_i64().is_some_and(|x| (3500..3700).contains(&x)), "wrong return x: {cursor}");
    assert!(cursor[1].as_i64().is_some_and(|y| (295..=300).contains(&y)), "must preserve the remaining movement onto C: {cursor}");
    wait_until("peer has released driven input",Duration::from_secs(5),|| !client.state()["driven"].as_bool().unwrap());
}

fn primary_windows_desk(scenario: &str, port: u16) -> (Machine, Machine) {
    let host_cfg = host_cfg(port)
        .replace("x = 0\ny = 0\nw = 2560\nh = 1440", "x = -163\ny = 1080\nw = 2560\nh = 1440")
        .replace("x = 636\ny = -1080", "x = 0\ny = 0");
    let client_cfg = client_cfg_shared(port)
        .replace("last_owner = \"simwin\"", "last_owner = \"simhost\"")
        .replace("[shared_monitor.local_rect]\nx = 0\ny = 0", "[shared_monitor.local_rect]\nx = -163\ny = 1080");
    let mut host = Machine::spawn("host", &host_cfg, HOST_MONS, port + 1, scenario);
    let mut client = Machine::spawn("client", &client_cfg,
        "0,0,1920,1080;-163,1080,2560,1440", port + 2, scenario);
    wait_until("Windows adopts its real panel", Duration::from_secs(10), || {
        let h=host.state();let c=client.state();
        c["blocked"] == serde_json::json!([-163,1080,2560,1440]) &&
            h["portals"].as_array().unwrap().iter().any(|e|e=="Top") &&
            h["navigation"]["surfaces"].as_u64().is_some_and(|n|n>=3) &&
            h["navigation"]["revision"] == c["navigation"]["revision"]
    });
    host.ctl(serde_json::json!({"op":"edge", "edge":"top", "ratio":3600.0/5120.0}));
    wait_until("Windows is driven on D", Duration::from_secs(5), || {
        client.state()["driven"].as_bool().unwrap()
    });
    (host, client)
}

#[test]
fn d_side_walls_do_not_drift_into_gaps_or_follow_machine_links() {
    let (mut host, mut client) = primary_windows_desk("dwall", 27480);
    host.ctl(serde_json::json!({"op":"input_move", "dx":4000, "dy":0}));
    wait_until("D right edge is a wall", Duration::from_secs(5), || {
        client.state()["cursor"][0] == 1919
    });
    assert!(host.state()["forwarding"].as_bool().unwrap());
    host.ctl(serde_json::json!({"op":"input_move", "dx":-4000, "dy":0}));
    wait_until("D left edge is a wall", Duration::from_secs(5), || {
        client.state()["cursor"][0] == 0
    });
    assert!(host.state()["forwarding"].as_bool().unwrap(), "D left must not teleport to Mac");
    assert!(client.state()["driven"].as_bool().unwrap());
    host.ctl(serde_json::json!({"op":"input_move", "dx":50, "dy":0}));
    wait_until("motion resumes without hidden gap debt", Duration::from_secs(5), || {
        client.state()["cursor"][0] == 50
    });
}

#[test]
fn windows_owned_panel_can_return_to_a_and_reenter_without_bouncing() {
    let (mut host, mut client) = desk("panelroundtrip", 27600);
    give_panel_to_client(&mut host);
    for _ in 0..3 {
        host.ctl(serde_json::json!({"op":"warp", "x":2400, "y":700}));
        std::thread::sleep(Duration::from_millis(40));
        host.ctl(serde_json::json!({"op":"warp", "x":2568, "y":700}));
        wait_until("A enters the Windows-owned panel", Duration::from_secs(5), || {
            client.state()["driven"].as_bool().unwrap()
        });
        host.ctl(serde_json::json!({"op":"input_move", "dx":10, "dy":0}));
        wait_until("inward motion stays on Windows", Duration::from_secs(5), || {
            client.state()["cursor"][0].as_i64().is_some_and(|x| x >= 12)
        });
        assert!(host.state()["forwarding"].as_bool().unwrap());
        host.ctl(serde_json::json!({"op":"input_move", "dx":-100, "dy":0}));
        wait_until("Windows panel exits back onto A", Duration::from_secs(5), || {
            !host.state()["forwarding"].as_bool().unwrap()
        });
        assert!(host.state()["cursor"][0].as_i64().unwrap() < 2560);
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn windows_owned_panel_return_preserves_flick_and_both_motion_queues() {
    let (mut host, mut client) = desk("portalcarry", 27640);
    give_panel_to_client(&mut host);
    host.ctl(serde_json::json!({"op":"warp", "x":2400, "y":700}));
    std::thread::sleep(Duration::from_millis(40));
    host.ctl(serde_json::json!({"op":"warp", "x":2568, "y":700}));
    wait_until("A enters D", Duration::from_secs(5), || client.state()["driven"].as_bool().unwrap());
    let start = client.state()["cursor"].clone();
    let sx = start[0].as_i64().unwrap();
    let sy = start[1].as_i64().unwrap();
    host.ctl(serde_json::json!({"op":"delay_shared_return", "ms":250}));
    host.ctl(serde_json::json!({"op":"input_move", "dx":-100, "dy":100}));
    wait_until("D has exited before A hears back", Duration::from_secs(5), || !client.state()["driven"].as_bool().unwrap());
    assert!(!host.state()["forwarding"].as_bool().unwrap(),"return must not wait for peer acknowledgement");
    host.ctl(serde_json::json!({"op":"input_move", "dx":-60, "dy":140}));
    let expected_x = 2560 + sx - 100 - 60;
    let expected_y = sy + 100 + 140;
    wait_until("flick remainder and in-flight tail reach A", Duration::from_secs(5), || {
        let c = host.state()["cursor"].clone();
        !host.state()["forwarding"].as_bool().unwrap() &&
            (c[0].as_i64().unwrap() - expected_x).abs() <= 1 &&
            (c[1].as_i64().unwrap() - expected_y).abs() <= 2
    });
    let before = host.state()["cursor"].clone();
    host.ctl(serde_json::json!({"op":"queued_move", "dx":-30, "dy":20}));
    wait_until("captured tail reaches A once", Duration::from_secs(5), || {
        let c = host.state()["cursor"].clone();
        c[0].as_i64() == Some(before[0].as_i64().unwrap() - 30) &&
            c[1].as_i64() == Some(before[1].as_i64().unwrap() + 20)
    });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(host.state()["cursor"][0].as_i64(), Some(before[0].as_i64().unwrap() - 30));
}

#[test]
fn a_shared_entry_after_disconnect_does_not_freeze_capture() {
    let (mut host, client) = desk("offlineentry", 27620);
    give_panel_to_client(&mut host);
    drop(client);
    wait_until("peer disconnect is processed", Duration::from_secs(5), || {
        host.log_text().contains("client disconnected: simwin")
    });
    host.ctl(serde_json::json!({"op":"warp", "x":2400, "y":700}));
    std::thread::sleep(Duration::from_millis(40));
    host.ctl(serde_json::json!({"op":"warp", "x":2568, "y":700}));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!host.state()["forwarding"].as_bool().unwrap(), "offline entry stranded physical capture");
}

#[test]
fn client_releases_shared_monitors_until_the_host_reconnects() {
    let base = 29040;
    let (host, mut client) = desk("offline-client-screens", base);
    wait_until("client hides the host-owned shared copy", Duration::from_secs(5), || {
        client.state()["blocked_panels"].as_array().is_some_and(|panels| panels.len() == 1)
    });
    let host_dir = host.cfg_dir.clone();
    drop(host);
    wait_until("client recovers both local screens", Duration::from_secs(5), || {
        let state = client.state();
        state["blocked_panels"] == serde_json::json!([])
            && state["passive_notice"].is_null()
            && state["portals"] == serde_json::json!([])
            && state["navigation"]["surfaces"] == 2
            && state["navigation"]["layout"]["surfaces"].as_array().is_some_and(|screens| {
                screens.iter().all(|screen| screen["machine"] == "simwin")
            })
    });
    client.ctl(serde_json::json!({"op":"warp","x":700,"y":-20}));
    client.ctl(serde_json::json!({"op":"warp","x":700,"y":20}));
    let state = client.state();
    assert_eq!(state["forwarding"], false);
    assert_eq!(state["cursor"], serde_json::json!([700, 20]));
    assert!(client.config_text().contains(r#"last_owner = "simhost""#));

    let _host = Machine::spawn_in("host", host_dir, HOST_MONS, base + 1);
    wait_until("saved ownership is restored after reconnect", Duration::from_secs(10), || {
        client.state()["blocked_panels"].as_array().is_some_and(|panels| panels.len() == 1)
    });
}

#[test]
fn accepted_reconnection_clears_connection_lost_after_forwarding() {
    let (mut host, mut client) = desk("linkrecovery", 27920);
    give_panel_to_client(&mut host);
    host.ctl(serde_json::json!({"op":"warp", "x":2400, "y":700}));
    std::thread::sleep(Duration::from_millis(40));
    host.ctl(serde_json::json!({"op":"warp", "x":2568, "y":700}));
    wait_until("host forwards to peer", Duration::from_secs(5), || {
        client.state()["driven"] == true && host.state()["forwarding"] == true
    });
    let dir = client.cfg_dir.clone();
    drop(client);
    wait_until("disconnect reports lost connection", Duration::from_secs(5), || {
        host.ctl(serde_json::json!({"op":"status"}))["link_error"] == "connection lost"
    });
    let _client = Machine::spawn_in("client", dir, CLIENT_MONS, 27922);
    wait_until("accepted reconnection clears old error", Duration::from_secs(20), || {
        let status = host.ctl(serde_json::json!({"op":"status"}));
        status["peers"]["simwin"]["connected"] == true && status["link_error"].is_null()
    });
}

#[test]
fn return_preserves_motion_still_in_the_native_capture_queue() {
    let (mut host, mut client) = primary_windows_desk("capturetail", 27540);
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":300}));
    wait_until("local control returned", Duration::from_secs(5), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });
    let before = host.state()["cursor"].clone();
    host.ctl(serde_json::json!({"op":"queued_move", "dx":-60, "dy":140}));
    wait_until("swallowed capture tail reaches C exactly once", Duration::from_secs(5), || {
        let c = host.state()["cursor"].clone();
        c[0].as_i64() == Some(before[0].as_i64().unwrap() - 60) &&
            c[1].as_i64() == Some(before[1].as_i64().unwrap() + 140)
    });
    wait_until("peer has released driven input",Duration::from_secs(5),|| !client.state()["driven"].as_bool().unwrap());
    std::thread::sleep(Duration::from_millis(100));
    let after = host.state()["cursor"].clone();
    assert_eq!(after[1].as_i64(), Some(before[1].as_i64().unwrap() + 140));
}

#[test]
fn return_preserves_movement_already_in_flight() {
    let (mut host, mut client) = primary_windows_desk("carry", 27500);
    host.ctl(serde_json::json!({"op":"delay_shared_return", "ms":250}));
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":300}));
    wait_until("receiver has crossed before driver hears back", Duration::from_secs(5), || {
        !client.state()["driven"].as_bool().unwrap()
    });
    assert!(!host.state()["forwarding"].as_bool().unwrap(),"return must not wait for peer acknowledgement");
    host.ctl(serde_json::json!({"op":"input_move", "dx":-60, "dy":140}));
    wait_until("both crossing remainder and in-flight movement reach C", Duration::from_secs(5), || {
        let c = host.state()["cursor"].clone();
        !host.state()["forwarding"].as_bool().unwrap() &&
            c[0].as_i64().is_some_and(|x| (3536..3545).contains(&x)) &&
            c[1].as_i64().is_some_and(|y| (432..=442).contains(&y))
    });
}

#[test]
fn a_large_flick_crosses_the_panel_even_if_it_ends_beyond_it() {
    let (mut host, mut client) = primary_windows_desk("hugeflick", 27520);
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":2000}));
    wait_until("a coalesced flick crosses the seam", Duration::from_secs(5), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });
    wait_until("peer has released driven input",Duration::from_secs(5),|| !client.state()["driven"].as_bool().unwrap());
    assert_eq!(host.state()["cursor"][1], 1439, "remaining movement stops at C's real bottom wall");
}

#[test]
fn taskbar_seam_return_does_not_reenter_on_inward_motion() {
    let (mut host, mut client) = desk("seambounce", 27460);
    host.ctl(serde_json::json!({"op":"edge", "edge":"top", "ratio":3600.0/5120.0}));
    wait_until("Windows is driven above the panel", Duration::from_secs(5), || {
        client.state()["driven"].as_bool().unwrap()
    });
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":300}));
    wait_until("taskbar crossing hands control home", Duration::from_secs(5), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });
    let c = host.state()["cursor"].clone();
    assert!(c[1].as_i64().unwrap() >= 2, "returned onto an armed edge: {c}");
    // Native position can still report the seam
    // while the RAW movement is inward.
    std::thread::sleep(Duration::from_millis(350));
    host.ctl(serde_json::json!({"op":"capture_motion", "x":c[0], "y":0, "dx":20, "dy":2}));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!host.state()["forwarding"].as_bool().unwrap(), "inward return bounced back into Windows");
    wait_until("peer has released driven input",Duration::from_secs(5),|| !client.state()["driven"].as_bool().unwrap());
    // Reach the seam with real ordered movement, then push outward. A stale
    // native coordinate alone must not teleport a logical cursor 300px.
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":-400}));
    wait_until("outward motion can re-enter Windows", Duration::from_secs(5), || {
        client.state()["driven"].as_bool().unwrap()
    });
}

/// A fast flick consumes the movement up to the seam on Windows, then
/// carries the remainder onto the Mac panel in its native coordinates.
/// This desk is offset on both sides so origin assumptions cannot hide.
#[test]
fn returning_from_the_screen_above_preserves_movement_after_the_seam() {
    let port = 27360;
    let host_toml = format!(
        r#"name = "simhost"
mode = "host"
port = {port}
edge_dwell_ms = 0

[[peers]]
name = "simwin"
psk = "{PSK}"
os = "windows"

[[peers.screens]]
x = 300
y = 700
w = 2000
h = 1200

[[layout.links]]
from = "simhost"
edge = "right"
to = "simwin"

[shared_monitor]
local_index = 2
peer = "simwin"
peer_index = 0
hotkey = true

[shared_monitor.local_rect]
x = 1200
y = 0
w = 2000
h = 1200

[shared_monitor.peer_rect]
x = 300
y = 700
w = 2000
h = 1200
"#
    );
    let client_toml = format!(
        r#"name = "simwin"
mode = "client"
port = {port}

[[peers]]
name = "simhost"
psk = "{PSK}"
addr = "127.0.0.1:{port}"
"#
    );
    // host: A + the panel to its right. client: its copy of the panel with a
    // smaller screen ("C") sitting directly above it.
    let mut host = Machine::spawn("host", &host_toml, "0,0,1200,1000;1200,0,2000,1200", port + 1, "seam");
    let mut client = Machine::spawn("client", &client_toml, "300,700,2000,1200;400,-300,1000,1000", port + 2, "seam");
    wait_until("host sees the client", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });

    // The panel shows the HOST, so the client blocks its copy and C is the
    // only place beyond it. Cross up onto C.
    wait_until("host arms the top edge toward C", Duration::from_secs(10), || {
        host.state()["portals"].as_array().unwrap().iter().any(|e| e == "Top")
    });
    client.injected();
    host.ctl(serde_json::json!({ "op": "warp", "x": 1800, "y": 40 }));
    let r = host.ctl(serde_json::json!({ "op": "edge", "edge": "top", "ratio": 1800.0 / 3200.0 }));
    assert!(r["ok"].as_bool().unwrap_or(false), "top edge must cross to C: {r}");
    wait_until("client is driven onto C", Duration::from_secs(10), || {
        client
            .injected()
            .iter()
            .any(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0 && e["y"].as_i64().unwrap_or(0) < 700)
    });

    // Now ONE fast flick downward, far past the seam — as a real mouse does.
    host.ctl(serde_json::json!({ "op": "input_move", "dx": 0, "dy": 900 }));
    wait_until("control comes home off the panel", Duration::from_secs(10), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });

    // Only the unconsumed part of the 900px move belongs on this panel.
    // The ~49px before its top seam must not be applied a second time.
    let c = host.state()["cursor"].clone();
    let (x, y) = (c[0].as_i64().unwrap(), c[1].as_i64().unwrap());
    assert!(
        (1200..3200).contains(&x),
        "should land on the panel, got ({x},{y})"
    );
    assert!(
        (895..=900).contains(&y),
        "must carry only the movement AFTER the seam, got y={y}"
    );
}

/// Bug class #13: the peer's copy of the shared panel MOVES on its own —
/// Windows re-lands it at a slightly different origin after every KVM /
/// display event (seen drifting -638 → -335 → -300 on the real desk). Every
/// downstream number is anchored on that rect, so if kayiver keeps the stale
/// one: crossings land at the wrong spot ("I cross from the middle and come
/// out somewhere unrelated"), and the peer keeps BLOCKING the old rectangle,
/// so the notice it draws and the region the cursor skips are both in the
/// wrong place.
///
/// Deliberately a different desk shape from any real one here: an ultrawide
/// panel and an off-origin peer, so nothing can pass by matching one desk's
/// numbers.
#[test]
fn a_peer_panel_that_drifts_keeps_the_crossing_aligned() {
    let port = 27350;
    let host_toml = format!(
        r#"name = "simhost"
mode = "host"
port = {port}
edge_dwell_ms = 0

[[peers]]
name = "simwin"
psk = "{PSK}"
os = "windows"

[[peers.screens]]
x = 500
y = 300
w = 3440
h = 1440

[[layout.links]]
from = "simhost"
edge = "right"
to = "simwin"

[shared_monitor]
local_index = 2
peer = "simwin"
peer_index = 0
hotkey = true

[shared_monitor.local_rect]
x = 1600
y = 0
w = 3440
h = 1440

[shared_monitor.peer_rect]
x = 500
y = 300
w = 3440
h = 1440
"#
    );
    let client_toml = format!(
        r#"name = "simwin"
mode = "client"
port = {port}

[[peers]]
name = "simhost"
psk = "{PSK}"
addr = "127.0.0.1:{port}"
"#
    );
    // host: A (1600x1200) + the ultrawide panel to its right.
    let mut host = Machine::spawn("host", &host_toml, "0,0,1600,1200;1600,0,3440,1440", port + 1, "drift");
    // client: its copy of the panel, parked at an off-origin spot.
    let mut client = Machine::spawn("client", &client_toml, "500,300,3440,1440", port + 2, "drift");
    wait_until("host sees the client", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });
    give_panel_to_client(&mut host);

    // Cross onto the panel at a known height and note where it lands.
    let cross_at = |host: &mut Machine, client: &mut Machine, y: i64| -> (i64, i64) {
        client.injected();
        for (x, yy) in [(1200, y), (1560, y), (1610, y), (1650, y)] {
            host.ctl(serde_json::json!({ "op": "warp", "x": x, "y": yy }));
            std::thread::sleep(Duration::from_millis(40));
        }
        let mut landing = None;
        wait_until("client receives the EnterAt warp", Duration::from_secs(10), || {
            landing = client
                .injected()
                .iter()
                .find(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0)
                .map(|e| (e["x"].as_i64().unwrap(), e["y"].as_i64().unwrap()));
            landing.is_some()
        });
        landing.unwrap()
    };
    let before = cross_at(&mut host, &mut client, 600);
    // Entered halfway down a 1440-tall panel that starts at y=300 on the peer.
    assert!(
        (before.1 - (300 + 600)).abs() <= 8,
        "baseline landing should track the entry height, got {before:?}"
    );

    // The peer's panel DRIFTS to a new origin (same size), as a display event
    // would leave it.
    host.ctl(serde_json::json!({ "op": "warp", "x": 800, "y": 600 }));
    assert!(client.ctl(serde_json::json!({ "op": "set_monitors", "monitors": [[-260, 900, 3440, 1440]] }))["ok"]
        .as_bool()
        .unwrap());
    wait_until("host notices the peer panel moved", Duration::from_secs(10), || {
        host.log_text().contains("shared panel moved on simwin")
    });

    // Hand the panel to the HOST, so the CLIENT is the side that blocks its
    // copy — and it must block the NEW rectangle, not the old one. A stale
    // block is what puts the skipped region (and the "showing the other
    // machine" notice drawn on it) in the wrong place.
    assert!(host.ctl(serde_json::json!({ "op": "hotkey" }))["ok"].as_bool().unwrap());
    wait_until("client blocks the panel at its new origin", Duration::from_secs(10), || {
        client.state()["blocked"]
            .as_array()
            .map(|b| b[0].as_i64() == Some(-260) && b[1].as_i64() == Some(900))
            .unwrap_or(false)
    });

    // And the same crossing must land at the same RELATIVE spot on the panel,
    // now expressed in the panel's new coordinates.
    give_panel_to_client(&mut host);
    let after = cross_at(&mut host, &mut client, 600);
    assert!(
        (after.1 - (900 + 600)).abs() <= 8,
        "after the drift the landing must follow the panel, got {after:?} (stale rect would give {before:?})"
    );
}

/// Bug class #11: the editor's desk arrangement must reach the peer and
/// stick. The real desk: Windows keeps parking C BESIDE its copy of the panel
/// after every KVM switch, while C physically sits ABOVE it — so the panel's
/// top edge became a wall and the right edge led to a monitor that isn't
/// there. Dragging C above in the editor never persisted anywhere (positions
/// are derived from the peer's real geometry on every load). Now: Save pushes
/// the arrangement, the peer applies it to its OS and remembers it, and
/// re-applies it whenever the OS forgets — including across a restart that
/// starts out "beside".
#[test]
fn desk_arrangement_reaches_the_peer_and_survives_it_forgetting() {
    let (mut host, mut client) = desk("arrange", 27330);
    let beside = serde_json::json!([[0, 0, 2560, 1440], [2560, 0, 1920, 1080]]);
    let above = serde_json::json!([[0, 0, 2560, 1440], [636, -1080, 1920, 1080]]);
    let mons_of = |m: &mut Machine| m.state()["monitors"].clone();

    // The client's OS has C beside the panel.
    assert!(client.ctl(serde_json::json!({ "op": "set_monitors", "monitors": beside }))["ok"].as_bool().unwrap());
    wait_until("host learns the 'beside' geometry", Duration::from_secs(10), || {
        host.log_text().contains("simwin: geometry update")
    });

    // Editor Save on the host: C above.
    let r = host.ctl(serde_json::json!({ "op": "arrange", "machine": "simwin", "monitors": above }));
    assert!(r["ok"].as_bool().unwrap(), "{r}");
    wait_until("client's OS arrangement follows the editor", Duration::from_secs(10), || mons_of(&mut client) == above);
    wait_until("client remembers it", Duration::from_secs(5), || client.config_text().contains("[[arrangement]]"));
    wait_until("host sees C above", Duration::from_secs(10), || {
        host.log_text().contains("[Rect { x: 0, y: 0, w: 2560, h: 1440 }, Rect { x: 636, y: -1080, w: 1920, h: 1080 }]")
    });

    // The OS forgets (KVM switch): the client puts it back on its own.
    assert!(client.ctl(serde_json::json!({ "op": "set_monitors", "monitors": beside }))["ok"].as_bool().unwrap());
    wait_until("client re-applies after the OS forgot", Duration::from_secs(10), || mons_of(&mut client) == above);

    // And across a restart whose OS starts out "beside".
    let dir = client.cfg_dir.clone();
    drop(client);
    let mut client = Machine::spawn_in("client", dir, "0,0,2560,1440;2560,0,1920,1080", 27332);
    wait_until("restarted client applies the remembered arrangement", Duration::from_secs(10), || {
        mons_of(&mut client) == above
    });
}

/// Bug class #8: landing on a peer monitor BEYOND the shared panel must keep
/// a real margin off the panel's edge, not one that evaporates when the panel
/// and the peer's copy of it are different sizes.
///
/// The real desk hit this with a 2560-wide panel over a 1920-wide Windows
/// copy (scale 4/3): the landing point came out one peer pixel off the
/// boundary — enough on paper, but thin enough that the handover "crossed"
/// and then immediately bounced back, because the margin had been computed
/// as EDGE_INSET pixels on THIS side and only divided down to peer pixels
/// afterwards. This scenario uses a starker, differently-shaped desk — a 4x
/// scale between the panel and its peer copy — where that division rounds
/// the margin to exactly zero: the old landing sat AT the boundary instead of
/// past it.
#[test]
fn beyond_panel_landing_keeps_native_margin_across_scale() {
    let port = 27290;
    let host_toml = format!(
        r#"name = "simhost"
mode = "host"
port = {port}
edge_dwell_ms = 0

[[peers]]
name = "simwin"
psk = "{PSK}"
os = "windows"

[[peers.screens]]
x = 0
y = 0
w = 1200
h = 400

[[peers.screens]]
x = 1200
y = 0
w = 1200
h = 400

[[layout.links]]
from = "simhost"
edge = "right"
to = "simwin"

[shared_monitor]
local_index = 2
peer = "simwin"
peer_index = 0
hotkey = true

[shared_monitor.local_rect]
x = 1000
y = 0
w = 4800
h = 1600

[shared_monitor.peer_rect]
x = 0
y = 0
w = 1200
h = 400
"#
    );
    let client_toml = format!(
        r#"name = "simwin"
mode = "client"
port = {port}

[[peers]]
name = "simhost"
psk = "{PSK}"
addr = "127.0.0.1:{port}"
"#
    );

    // Host: a small main screen A + a panel B four times the size of its
    // peer copy in each axis. Client: B's real-size copy + C right beside it.
    let mut host = Machine::spawn("host", &host_toml, "0,0,1000,1600;1000,0,4800,1600", port + 1, "scale");
    let mut client = Machine::spawn("client", &client_toml, "0,0,1200,400;1200,0,1200,400", port + 2, "scale");
    wait_until("host sees the client", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });
    client.injected(); // drain
    host.ctl(serde_json::json!({ "op": "warp", "x": 5750, "y": 300 }));
    std::thread::sleep(Duration::from_millis(40));

    // Hit the desktop's right edge at y = 300 (ratio 300/1600), straight past
    // the panel onto C — same trigger the real capture layer sends when the
    // cursor is pushed off the physical screen edge.
    let r = host.ctl(serde_json::json!({ "op": "edge", "edge": "right", "ratio": 300.0 / 1600.0 }));
    assert!(r["ok"].as_bool().unwrap_or(false), "edge must be armed: {r}");

    let mut landing = None;
    wait_until("client receives the EnterAt warp", Duration::from_secs(10), || {
        let evs = client.injected();
        landing = evs
            .iter()
            .find(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0)
            .map(|e| (e["x"].as_i64().unwrap(), e["y"].as_i64().unwrap()));
        landing.is_some()
    });
    let (x, y) = landing.unwrap();
    // C starts at x=1200 on the peer; the landing must clear it by a full,
    // UNSCALED EDGE_INSET — not the ~0px that dividing the inset by a 4x
    // scale leaves. The old code landed exactly AT x=1200.
    assert_eq!(x,1200,"a seam crossing must not add an artificial inset");
    assert!((70..=80).contains(&y), "must keep the entry height (~75), got y={y}");
    assert!(
        host.log_text().contains("cursor control changed"),
        "must have crossed via shared geometry, not a wall or a stale link:\n{}",
        host.log_text()
    );
}

/// Bug class #9: landing on a peer monitor beyond the panel must NOT flip the
/// panel's owner. The physical panel is still showing this side; kayiver
/// cannot switch a monitor's input, only follow it. An earlier fix flipped
/// the owner "so the peer's blocked copy next to the cursor cannot bounce
/// the handover" — and desynced kayiver from reality on the real desk: the
/// panel kept showing the Mac while kayiver believed Windows had it, so
/// every later move onto the panel vanished into Windows and came straight
/// back. Physically, dipping from C back onto the panel IS a seam crossing
/// home, and that is exactly what must happen.
#[test]
fn beyond_panel_crossing_keeps_the_owner_and_dips_home_through_the_seam() {
    let port = 27300;
    let host_toml = format!(
        r#"name = "simhost"
mode = "host"
port = {port}
edge_dwell_ms = 0

[[peers]]
name = "simwin"
psk = "{PSK}"
os = "windows"

[[peers.screens]]
x = 0
y = 0
w = 1200
h = 400

[[peers.screens]]
x = 1200
y = 0
w = 1200
h = 400

[[layout.links]]
from = "simhost"
edge = "right"
to = "simwin"

[shared_monitor]
local_index = 2
peer = "simwin"
peer_index = 0
hotkey = true

[shared_monitor.local_rect]
x = 1000
y = 0
w = 4800
h = 1600

[shared_monitor.peer_rect]
x = 0
y = 0
w = 1200
h = 400
"#
    );
    let client_toml = format!(
        r#"name = "simwin"
mode = "client"
port = {port}

[[peers]]
name = "simhost"
psk = "{PSK}"
addr = "127.0.0.1:{port}"
"#
    );

    let mut host = Machine::spawn("host", &host_toml, "0,0,1000,1600;1000,0,4800,1600", port + 1, "noboun");
    let mut client = Machine::spawn("client", &client_toml, "0,0,1200,400;1200,0,1200,400", port + 2, "noboun");
    wait_until("host sees the client", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });
    // The panel starts owned by the host — never handed to the client — so
    // the client's copy of it is blocked when the crossing happens.
    wait_until("client's panel copy is blocked", Duration::from_secs(5), || {
        !client.state()["blocked"].is_null()
    });

    host.ctl(serde_json::json!({ "op": "warp", "x": 5750, "y": 300 }));
    std::thread::sleep(Duration::from_millis(40));
    let r = host.ctl(serde_json::json!({ "op": "edge", "edge": "right", "ratio": 300.0 / 1600.0 }));
    assert!(r["ok"].as_bool().unwrap_or(false), "edge must be armed: {r}");

    wait_until("client receives the EnterAt warp", Duration::from_secs(10), || {
        client.injected().iter().any(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0)
    });

    // Ownership stays where the monitor's input physically is: with the host.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!client.state()["blocked"].is_null(), "client's panel copy must stay blocked (owner unchanged)");
    assert!(!host.config_text().contains(r#"last_owner = "simwin""#), "owner must not follow the cursor past the panel");
    assert!(host.state()["forwarding"].as_bool().unwrap(), "host must still be forwarding to C");

    // Dip back toward the panel by more than any pixel margin. On the peer
    // that is a move from C onto its (blocked) copy of the panel — which is
    // showing the HOST — so control comes home onto the host's panel. A real
    // seam, not a bounce: the cursor lands where the user is looking.
    let r = host.ctl(serde_json::json!({ "op": "input_move", "dx": -120, "dy": 0 }));
    assert!(r["ok"].as_bool().unwrap(), "host must still be forwarding: {r}");
    wait_until("dip onto the panel brings control home", Duration::from_secs(5), || {
        !host.state()["forwarding"].as_bool().unwrap()
    });
    assert!(host.log_text().contains("cursor control changed"), "must come home through the panel seam:\n{}", host.log_text());
    assert!(!client.state()["blocked"].is_null(), "still the host's panel afterwards");
}

/// Bug class #5: heavy input traffic while the client's geometry watcher ticks
/// used to cancel a frame read mid-bytes and desync the Noise nonce ("decrypt
/// error" disconnect loop). Hammer the session and churn geometry; the session
/// must hold with zero decrypt errors.
#[test]
fn no_nonce_desync_under_load_and_geometry_churn() {
    let (mut host, mut client) = desk("load", 27240);
    give_panel_to_client(&mut host);
    let (_, _) = cross_diagonally(&mut host, &mut client);

    let start = Instant::now();
    let mut flip = false;
    let mut next_churn = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        let r = host.ctl(serde_json::json!({ "op": "input_move", "dx": 3, "dy": 1 }));
        assert!(r["ok"].as_bool().unwrap(), "forwarding dropped mid-stream: {r}");
        if Instant::now() >= next_churn {
            next_churn = Instant::now() + Duration::from_secs(1);
            flip = !flip;
            let c = if flip { 638 } else { 636 };
            client.ctl(serde_json::json!({
                "op": "set_monitors",
                "monitors": [[0, 0, 2560, 1440], [c, -1080, 1920, 1080]],
            }));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let host_log = host.log_text();
    let client_log = client.log_text();
    assert!(!client_log.contains("decrypt error"), "client hit decrypt errors:\n{client_log}");
    assert!(!host_log.contains("client disconnected"), "session dropped under load:\n{host_log}");
    let moves = client.injected().iter().filter(|e| e["kind"] == "mouse_to").count();
    assert!(moves > 200, "client should have received a steady stream of motion, got {moves}");
}

/// The plain crossing, and the one a user actually performs: push STRAIGHT
/// right off A's main screen onto the panel while the panel is showing B.
///
/// On any desk where the panel fills the desktop edge facing the peer, that
/// edge is a legitimate wall (`shared_edge_is_wall`) — so this seam is the ONLY
/// route from A to B, on every such desk, whatever the monitor sizes are. If it
/// needs a diagonal or a particular entry height to fire, the desk has no
/// usable A→B crossing at all and the user is left going the long way round.
#[test]
fn straight_push_onto_the_panel_hands_over() {
    let (mut host, mut client) = desk("straight", 27270);
    give_panel_to_client(&mut host);
    client.injected(); // drain

    // Dead horizontal: dy = 0 the whole way, crossing x = 2560.
    for (x, y) in [(2300, 700), (2450, 700), (2550, 700), (2600, 700)] {
        host.ctl(serde_json::json!({ "op": "warp", "x": x, "y": y }));
        std::thread::sleep(Duration::from_millis(40));
    }

    let mut landing = None;
    wait_until("client receives the EnterAt warp", Duration::from_secs(10), || {
        let evs = client.injected();
        landing = evs
            .iter()
            .find(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0)
            .map(|e| (e["x"].as_i64().unwrap(), e["y"].as_i64().unwrap()));
        landing.is_some()
    });
    let (x, y) = landing.unwrap();
    assert_eq!(x, 40, "40px remainder must reach the panel, got x={x}");
    assert!((695..=705).contains(&y), "must keep the entry height (~700), got y={y}");
    assert!(
        host.state()["forwarding"].as_bool().unwrap(),
        "host must be forwarding after the handover"
    );
}

/// Bug class #6: **the crossing rule must not be this desk's numbers.**
///
/// Every other scenario here runs on one shape — panel on the RIGHT, two
/// 2560x1440 screens, peer's copy at the origin — which is exactly the shape
/// that would let a hardcoded constant pass for a rule. So this one is
/// deliberately nothing like it and shares no number with it:
///
/// - the panel is on the **left**, not the right,
/// - it is a 3440x1440 ultrawide, and the main screen is 1920x1080,
/// - the host's desktop origin is negative,
/// - the peer's copy sits at a different origin with a 1280x1024 beside it.
///
/// Everything the handover needs — which edge is a wall, where the seam is,
/// where the cursor lands on the far side — has to fall out of the geometry.
/// If any of it were tuned to the other desk, this test is what says so.
#[test]
fn crossing_is_derived_from_geometry_not_from_one_desk() {
    let port = 27280;
    let host_toml = format!(
        r#"name = "simhost"
mode = "host"
port = {port}
edge_dwell_ms = 0

[[peers]]
name = "simwin"
psk = "{PSK}"
os = "windows"

[[peers.screens]]
x = 0
y = 0
w = 3440
h = 1440

[[peers.screens]]
x = 3440
y = -200
w = 1280
h = 1024

[[layout.links]]
from = "simhost"
edge = "left"
to = "simwin"

[shared_monitor]
local_index = 1
peer = "simwin"
peer_index = 0
hotkey = true

[shared_monitor.local_rect]
x = -3440
y = 0
w = 3440
h = 1440

[shared_monitor.peer_rect]
x = 0
y = 0
w = 3440
h = 1440
"#
    );
    let client_toml = format!(
        r#"name = "simwin"
mode = "client"
port = {port}

[[peers]]
name = "simhost"
psk = "{PSK}"
addr = "127.0.0.1:{port}"
"#
    );

    // Panel LEFT of a smaller main screen; peer's copy elsewhere entirely.
    let mut host = Machine::spawn("host", &host_toml, "-3440,0,3440,1440;0,0,1920,1080", port + 1, "geom");
    let mut client = Machine::spawn("client", &client_toml, "0,0,3440,1440;3440,-200,1280,1024", port + 2, "geom");
    wait_until("host sees the client", Duration::from_secs(15), || {
        host.log_text().contains("client connected: simwin")
    });

    give_panel_to_client(&mut host);
    client.injected();

    // Push LEFT off the 1920x1080 main screen, across x = 0, onto the panel.
    for (x, y) in [(300, 600), (150, 600), (30, 600), (-40, 600)] {
        host.ctl(serde_json::json!({ "op": "warp", "x": x, "y": y }));
        std::thread::sleep(Duration::from_millis(40));
    }

    let mut landing = None;
    wait_until("client receives the EnterAt warp", Duration::from_secs(10), || {
        let evs = client.injected();
        landing = evs
            .iter()
            .find(|e| e["kind"] == "mouse_to" && e["dx"] == 0 && e["dy"] == 0)
            .map(|e| (e["x"].as_i64().unwrap(), e["y"].as_i64().unwrap()));
        landing.is_some()
    });
    let (x, y) = landing.unwrap();
    // Entered through the panel's RIGHT side, so it must land just inside it —
    // near 3440, nowhere near the other desk's 2560.
    assert!((3395..3405).contains(&x), "must land just inside the panel's RIGHT edge, got x={x}");
    assert!((595..=605).contains(&y), "must keep the entry height (~600), got y={y}");
    assert!(
        host.state()["forwarding"].as_bool().unwrap(),
        "host must be forwarding after the handover"
    );
}

#[test]
fn a_hundred_immediate_roundtrips_keep_order_and_release_the_receiver() {
    let (mut host,mut client)=desk("rapid-contract",27900);
    give_panel_to_client(&mut host);
    host.ctl(serde_json::json!({"op":"warp","x":2550,"y":700}));
    for _ in 0..100 {
        host.ctl(serde_json::json!({"op":"input_move","dx":100,"dy":0}));
        host.ctl(serde_json::json!({"op":"input_move","dx":-100,"dy":0}));
    }
    wait_until("all ordered handoffs reach the router",Duration::from_secs(10),|| host.log_text().matches("cursor control changed").count()>=200);
    wait_until("ordered releases catch up",Duration::from_secs(10),|| !client.state()["driven"].as_bool().unwrap());
    assert!(!host.state()["forwarding"].as_bool().unwrap());
    assert_eq!(host.state()["cursor"],serde_json::json!([2550,700]));
    assert!(host.log_text().matches("cursor control changed").count()>=200);
}

#[test]
fn drag_and_modifier_holds_follow_both_handoffs() {
    let (mut host,mut client)=desk("held-contract",27920);
    give_panel_to_client(&mut host);
    host.ctl(serde_json::json!({"op":"warp","x":2550,"y":700}));
    host.ctl(serde_json::json!({"op":"input_key","key":0xe1,"pressed":true}));
    host.ctl(serde_json::json!({"op":"input_button","pressed":true}));
    host.ctl(serde_json::json!({"op":"input_move","dx":100,"dy":0}));
    wait_until("held input reaches peer",Duration::from_secs(5),||client.state()["driven"].as_bool().unwrap());
    let remote=client.injected();
    assert!(remote.iter().any(|e|e["kind"]=="key" && e["key"]==0xe1 && e["pressed"]==true),"{remote:?}");
    assert!(remote.iter().any(|e|e["kind"]=="button" && e["pressed"]==true),"{remote:?}");
    host.injected();
    host.ctl(serde_json::json!({"op":"input_move","dx":-100,"dy":0}));
    wait_until("peer releases held state",Duration::from_secs(5),||!client.state()["driven"].as_bool().unwrap());
    let local=host.injected();
    assert!(local.iter().any(|e|e["kind"]=="key" && e["pressed"]==true),"{local:?}");
    assert!(local.iter().any(|e|e["kind"]=="button" && e["pressed"]==true),"{local:?}");
    assert!(client.injected().iter().any(|e|e["kind"]=="release_all"));
}

#[test]
fn injection_failure_restores_a_visible_local_cursor() {
    let (mut host,mut client)=desk("injection-contract",27940);
    give_panel_to_client(&mut host);
    client.ctl(serde_json::json!({"op":"reject_injection","enabled":true}));
    host.ctl(serde_json::json!({"op":"warp","x":2550,"y":700}));
    host.ctl(serde_json::json!({"op":"input_move","dx":100,"dy":0}));
    wait_until("failed injection returns home",Duration::from_secs(5),||host.log_text().contains("cursor injection failed"));
    assert!(!host.state()["forwarding"].as_bool().unwrap());
    assert!(!client.state()["driven"].as_bool().unwrap());
    assert!(host.state()["cursor"][0].as_i64().unwrap()<2560);
}

#[test]
fn programmatic_warp_cannot_start_a_crossing() {
    let (mut host,mut client)=desk("warp-contract",27960);
    give_panel_to_client(&mut host);
    host.ctl(serde_json::json!({"op":"programmatic_move","x":3000,"y":700}));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!host.state()["forwarding"].as_bool().unwrap());
    assert!(!client.state()["driven"].as_bool().unwrap());
}

/// A standalone C surface has no connected edge. A clipped native report and
/// a stale logical reference must never inject a corner position or take input.
#[test]
fn empty_edges_leave_the_native_cursor_alone_in_all_four_directions() {
    let mut host=Machine::spawn("host", r#"name = "simhost"
mode = "host"
port = 27850
"#, "2560,0,2560,1440",27851,"emptyedges");
    wait_until("standalone C topology",Duration::from_secs(5),||host.state()["navigation"]["surfaces"]==1);
    for ((x,y),(dx,dy)) in [((3400,1439),(800,20)),((2560,700),(-100,800)),((3400,0),(800,-100)),((5119,700),(100,800))] {
        host.ctl(serde_json::json!({"op":"programmatic_move","x":x,"y":y}));
        host.ctl(serde_json::json!({"op":"capture_motion","x":5100,"y":1430,"dx":0,"dy":0}));
        host.injected();
        for _ in 0..100 {
            let r=host.ctl(serde_json::json!({"op":"capture_motion","x":x,"y":y,"dx":dx,"dy":dy}));
            assert_eq!(r["intervened"],false,"empty C edge intercepted a native report: {r}");
        }
        assert_eq!(host.state()["cursor"],serde_json::json!([x,y]));
        assert!(!host.state()["forwarding"].as_bool().unwrap());
        assert!(!host.injected().iter().any(|e|e["kind"]=="mouse_to"),"empty edge injected a cursor warp");
    }
}

/// A source return may warp synchronously, but must not also enqueue a zero
/// mouse event that can arrive after (and overwrite) fresh physical movement.
#[test]
fn return_does_not_enqueue_a_second_pointer_position() {
    let (mut host, mut client) = primary_windows_desk("return-no-post", 27870);
    host.injected();
    host.ctl(serde_json::json!({"op":"input_move", "dx":0, "dy":300}));
    wait_until("source returned",Duration::from_secs(5),||!host.state()["forwarding"].as_bool().unwrap());
    assert!(!host.injected().iter().any(|e|e["kind"]=="mouse_to"),"source return enqueued a synthetic pointer position");
    let before=host.state()["cursor"].clone();
    host.ctl(serde_json::json!({"op":"queued_move","dx":-60,"dy":140}));
    let after=host.state()["cursor"].clone();
    assert_eq!(after[0].as_i64(),Some(before[0].as_i64().unwrap()-60));
    assert_eq!(after[1].as_i64(),Some(before[1].as_i64().unwrap()+140));
    wait_until("peer released",Duration::from_secs(5),||!client.state()["driven"].as_bool().unwrap());
}

#[test]
fn native_source_drift_is_contained_without_losing_remote_motion_or_return() {
    let (mut host,mut client)=primary_windows_desk("native-drift",27890);
    let anchor=host.state()["cursor"].clone();
    wait_until("remote landing is applied",Duration::from_secs(5),||client.state()["cursor"][1].as_i64().is_some_and(|y|y>700));
    let remote_before=client.state()["cursor"].clone();
    client.injected();
    for i in 1..101 {
        host.ctl(serde_json::json!({"op":"native_drift","x":3000+i,"y":500+i,"dx":1,"dy":-1}));
        assert_eq!(host.state()["cursor"],anchor,"source cursor escaped while remotely controlling Windows");
        assert!(host.state()["forwarding"].as_bool().unwrap());
    }
    wait_until("remote consumes every report despite native drift",Duration::from_secs(5),|| {
        let p=client.state()["cursor"].clone();
        p[0].as_i64()==Some(remote_before[0].as_i64().unwrap()+100) && p[1].as_i64()==Some(remote_before[1].as_i64().unwrap()-100)
    });
    host.ctl(serde_json::json!({"op":"input_move","dx":0,"dy":600}));
    wait_until("local control returns",Duration::from_secs(5),||!host.state()["forwarding"].as_bool().unwrap());
    let before=host.state()["cursor"].clone();
    host.ctl(serde_json::json!({"op":"input_move","dx":30,"dy":60}));
    let after=host.state()["cursor"].clone();
    assert_eq!(after[0].as_i64(),Some(before[0].as_i64().unwrap()+30));
    assert_eq!(after[1].as_i64(),Some(before[1].as_i64().unwrap()+60));
}

#[test]
fn real_native_edge_reference_reenters_windows_without_hidden_travel() {
    let (mut host,mut client)=primary_windows_desk("native-edge-reference",28840);
    host.ctl(serde_json::json!({"op":"input_move","dx":0,"dy":300}));
    wait_until("returned locally",Duration::from_secs(5),||!host.state()["forwarding"].as_bool().unwrap());
    let x=host.state()["cursor"][0].as_i64().unwrap();
    host.ctl(serde_json::json!({"op":"programmatic_move","x":x,"y":0}));
    host.ctl(serde_json::json!({"op":"capture_motion","x":x,"y":0,"dx":0,"dy":-10}));
    host.ctl(serde_json::json!({"op":"capture_motion","x":x,"y":0,"dx":0,"dy":-6}));
    assert!(host.state()["forwarding"].as_bool().unwrap(),"real C edge must not wait for stale interior coordinates");
    wait_until("Windows receives reentry",Duration::from_secs(5),||client.state()["driven"].as_bool().unwrap());
}

/// The capture source is independent of panel ownership. Exercise each pair
/// over ordered TCP, and check containment while the other cursor is driven.
#[test]
fn both_input_sources_roundtrip_with_each_shared_owner() {
    let (mut host, mut client) = desk("source-owner-matrix", 28860);
    for owner_is_client in [false, true] {
        if owner_is_client {
            give_panel_to_client(&mut host);
        }
        wait_until("receiver has the same panel owner", Duration::from_secs(5), || {
            client.state()["blocked"].is_null() == owner_is_client
        });
        for source_is_client in [false, true] {
            let (source, receiver, x, y, dx, dy) = match (owner_is_client, source_is_client) {
                (false, false) => (&mut host, &mut client, 3800, 10, 0, -100),
                (false, true) => (&mut client, &mut host, 1240, -10, 0, 100),
                (true, false) => (&mut host, &mut client, 2550, 700, 100, 0),
                (true, true) => (&mut client, &mut host, 10, 700, -100, 0),
            };
            source.ctl(serde_json::json!({"op":"warp","x":x,"y":y}));
            let changes_before = source.log_text().matches("cursor control changed").count();
            receiver.injected();
            for turn in 0..100 {
                source.ctl(serde_json::json!({"op":"input_move","dx":dx,"dy":dy}));
                assert_eq!(source.state()["forwarding"], true, "owner={owner_is_client} source={source_is_client} turn={turn}");
                let parked = source.state()["cursor"].clone();
                source.ctl(serde_json::json!({"op":"native_drift","x":x+200,"y":y+200,"dx":0,"dy":0}));
                assert_eq!(source.state()["cursor"], parked, "remote source drift escaped containment");
                source.ctl(serde_json::json!({"op":"input_move","dx":-dx,"dy":-dy}));
                assert_eq!(source.state()["forwarding"], false);
                assert_eq!(source.state()["cursor"], serde_json::json!([x,y]), "roundtrip consumed distance incorrectly");
            }
            wait_until("all source-owner handoffs reach the router", Duration::from_secs(10), || {
                source.log_text().matches("cursor control changed").count() >= changes_before + 200
            });
            let mut releases = 0;
            wait_until("receiver consumes every handoff release", Duration::from_secs(10), || {
                releases += receiver.injected().iter().filter(|e| e["kind"] == "release_all").count();
                releases >= 100
            });
            assert_eq!(receiver.state()["driven"], false);
            assert!(!source.log_text().contains("restoring local cursor"), "normal roundtrips entered recovery");
        }
    }
}

#[test]
fn failed_source_containment_never_drives_the_peer_and_recovers_locally() {
    let (mut host, mut client) = desk("source-containment-failure", 28880);
    give_panel_to_client(&mut host);
    host.ctl(serde_json::json!({"op":"warp","x":2550,"y":700}));
    client.injected();
    host.ctl(serde_json::json!({"op":"reject_containment","enabled":true}));
    host.ctl(serde_json::json!({"op":"input_move","dx":100,"dy":0}));
    wait_until("source failure is recovered", Duration::from_secs(5), || host.log_text().contains("source cursor containment failed"));
    assert_eq!(host.state()["forwarding"], false);
    assert_eq!(client.state()["driven"], false);
    assert!(!client.injected().iter().any(|e|e["kind"]=="mouse_to"));
    host.ctl(serde_json::json!({"op":"reject_containment","enabled":false}));
    host.ctl(serde_json::json!({"op":"warp","x":2550,"y":700}));
    host.ctl(serde_json::json!({"op":"input_move","dx":100,"dy":0}));
    wait_until("later valid crossing still works", Duration::from_secs(5), || client.state()["driven"] == true);
}

#[test]
fn an_incoming_frame_cannot_steal_a_source_whose_router_notification_is_queued() {
    let (mut host, mut client) = desk("capture-router-claim", 28900);
    host.ctl(serde_json::json!({"op":"warp","x":3800,"y":10}));
    host.ctl(serde_json::json!({"op":"defer_motion","dx":0,"dy":-100}));
    assert_eq!(host.state()["navigation"]["control"], "remote");
    assert!(!host.log_text().contains("cursor control changed"), "router already saw deferred motion");
    client.ctl(serde_json::json!({"op":"warp","x":1240,"y":-10}));
    client.ctl(serde_json::json!({"op":"input_move","dx":0,"dy":100}));
    wait_until("competing source is rejected", Duration::from_secs(5), || client.log_text().contains("input control could not be acquired"));
    let source=host.state();
    assert_eq!(source["navigation"]["control"], "remote");
    assert_eq!(source["forwarding"], true);
    assert_eq!(source["driven"], false);
    host.ctl(serde_json::json!({"op":"flush_capture"}));
    wait_until("original source drives after router catches up", Duration::from_secs(5), || client.state()["driven"]==true);
    host.ctl(serde_json::json!({"op":"input_move","dx":0,"dy":100}));
    wait_until("original source returns normally", Duration::from_secs(5), || client.state()["driven"]==false);
    assert_eq!(host.state()["cursor"], serde_json::json!([3800,10]));
}

#[test]
fn receiver_parking_finishes_before_physical_capture_is_reenabled() {
    let (mut host,mut client)=primary_windows_desk("protected-release",28100);
    wait_until("receiver is driven",Duration::from_secs(5),||client.state()["driven"]==true);
    // An external programmatic position must not authorize receiver geometry.
    // On release its hidden-panel parking must still be capture-protected.
    client.ctl(serde_json::json!({"op":"programmatic_move","x":100,"y":1200}));
    host.ctl(serde_json::json!({"op":"input_move","dx":0,"dy":100}));
    wait_until("receiver releases control",Duration::from_secs(5),||client.state()["driven"]==false);
    let state=client.state();
    assert_eq!(state["cursor"],serde_json::json!([960,540]));
    assert_eq!(state["last_warp_driven"],true,"parking exposed an intermediate local cursor state: {state}");
    assert_eq!(state["navigation"]["control"],"local");
    assert_eq!(state["forwarding"],false);
}

#[test]
fn image_clipboard_is_bidirectional_chunked_and_never_echoes() {
    use std::hash::{Hash,Hasher};
    let (mut host,mut client)=desk("image-clipboard",7990);
    // Incompressible pixels cross multiple encrypted frames, including alpha.
    let (width,height)=(256usize,128usize);
    let mut seed=927u32;
    let rgba:Vec<u8>=(0..width*height*4).map(|_|{seed^=seed<<13;seed^=seed>>17;seed^=seed<<5;seed as u8}).collect();
    let mut hash=std::collections::hash_map::DefaultHasher::new();width.hash(&mut hash);height.hash(&mut hash);rgba.hash(&mut hash);
    let expected=hash.finish();
    host.ctl(serde_json::json!({"op":"set_clipboard_image","width":width,"height":height,"rgba":rgba}));
    wait_until("host image in client clipboard",Duration::from_secs(6),||client.ctl(serde_json::json!({"op":"clipboard_state"}))["image"]["fingerprint"].as_u64()==Some(expected));
    let host_sequence=host.ctl(serde_json::json!({"op":"clipboard_state"}))["sequence"].as_u64().unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(host.ctl(serde_json::json!({"op":"clipboard_state"}))["sequence"].as_u64(),Some(host_sequence),"received image must not echo to sender");
    client.ctl(serde_json::json!({"op":"set_clipboard_text","text":"between-images"}));
    wait_until("text after image",Duration::from_secs(4),||host.ctl(serde_json::json!({"op":"clipboard_state"}))["text"]=="between-images");
    client.ctl(serde_json::json!({"op":"set_clipboard_image","width":width,"height":height,"rgba":rgba}));
    wait_until("same image copied in reverse after text",Duration::from_secs(6),||host.ctl(serde_json::json!({"op":"clipboard_state"}))["image"]["fingerprint"].as_u64()==Some(expected));
    let client_sequence=client.ctl(serde_json::json!({"op":"clipboard_state"}))["sequence"].as_u64().unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(client.ctl(serde_json::json!({"op":"clipboard_state"}))["sequence"].as_u64(),Some(client_sequence));
}

#[test]
fn stationary_portal_stops_fast_pings_and_idle_clipboards_still_sync() {
    let (mut host,mut client)=desk("idle-resources",28180);
    // A is still local. Park just short of the shared-panel portal, rather
    // than crossing it; fresh approach movement should briefly prewarm.
    give_panel_to_client(&mut host);
    host.ctl(serde_json::json!({"op":"warp","x":2500,"y":700}));
    std::thread::sleep(Duration::from_millis(150));
    host.ctl(serde_json::json!({"op":"warp","x":2501,"y":700}));
    wait_until("approach starts fast heartbeats",Duration::from_secs(2),||
        host.ctl(serde_json::json!({"op":"status"}))["capture"]["heartbeat"]["fast"].as_u64().unwrap_or(0)>0);
    std::thread::sleep(Duration::from_millis(2600));
    let before=host.ctl(serde_json::json!({"op":"status"}));
    std::thread::sleep(Duration::from_millis(1200));
    let after=host.ctl(serde_json::json!({"op":"status"}));
    assert_eq!(before["capture"]["heartbeat"]["fast"],after["capture"]["heartbeat"]["fast"],"resting at a portal must become idle");
    assert!(after["capture"]["heartbeat"]["idle"].as_u64().unwrap()>before["capture"]["heartbeat"]["idle"].as_u64().unwrap(),"idle liveness must continue");
    host.ctl(serde_json::json!({"op":"set_clipboard_text","text":"copy-after-idle"}));
    for (key,pressed) in [(0xe3,true),(0x06,true),(0x06,false),(0xe3,false)] {
        host.ctl(serde_json::json!({"op":"input_key","key":key,"pressed":pressed}));
    }
    wait_until("copy after idle reaches the other clipboard",Duration::from_secs(2),||
        client.ctl(serde_json::json!({"op":"clipboard_state"}))["text"]=="copy-after-idle");
}

#[test]
fn slow_file_disk_does_not_block_motion_or_corrupt_transfer() {
    let (mut host,mut client)=desk("file-credit-slow-disk",8030);
    give_panel_to_client(&mut host);
    let bytes:Vec<u8>=(0..(3*8192+13)).map(|n|((n*71)%251) as u8).collect();
    let source=host.cfg_dir.join("credit-fixture.bin");std::fs::write(&source,&bytes).unwrap();
    client.ctl(serde_json::json!({"op":"set_file_write_delay","ms":800}));
    host.ctl(serde_json::json!({"op":"set_clipboard_text","text":source.to_str().unwrap()}));
    std::thread::sleep(Duration::from_millis(250));
    cross_diagonally(&mut host,&mut client);
    wait_until("file offer at recipient",Duration::from_secs(3),||!client.ctl(serde_json::json!({"op":"quickshare_state"})).is_null());
    assert_eq!(client.ctl(serde_json::json!({"op":"quickshare_accept"}))["ok"],true);
    wait_until("disk worker actively blocked",Duration::from_secs(3),||client.ctl(serde_json::json!({"op":"file_io_state"}))["active"]==true);
    client.injected();
    let motion_started=Instant::now();
    for _ in 0..20 {
        host.ctl(serde_json::json!({"op":"input_move","dx":100,"dy":0}));
        host.ctl(serde_json::json!({"op":"input_move","dx":-100,"dy":0}));
    }
    let mut events=Vec::new();
    wait_until("all reversals while disk is slow",Duration::from_millis(500),||{events.extend(client.injected());events.iter().filter(|e|e["kind"]=="mouse_to").count()>=40});
    println!("40 reversals applied during 800ms disk stall in {:?}",motion_started.elapsed());
    assert_eq!(client.ctl(serde_json::json!({"op":"file_io_state"}))["active"],true);
    assert_ne!(client.ctl(serde_json::json!({"op":"quickshare_state"}))["status"],"done","motion should arrive before the delayed disk finishes");
    let points:Vec<_>=events.iter().filter(|e|e["kind"]=="mouse_to").map(|e|e["x"].as_i64().unwrap()).collect();
    assert!(points.windows(2).all(|p|p[0]!=p[1]),"reversal must remain distinct");
    wait_until("accepted file completes",Duration::from_secs(8),||client.ctl(serde_json::json!({"op":"quickshare_state"}))["status"]=="done");
    assert_eq!(std::fs::read(client.cfg_dir.join("test-downloads/credit-fixture.bin")).unwrap(),bytes);
}

#[test]
fn accepting_a_file_after_disconnect_reports_failure() {
    let (mut host, mut client) = desk("file-accept-offline", 8040);
    give_panel_to_client(&mut host);
    let source = host.cfg_dir.join("offline-fixture.bin");
    std::fs::write(&source, b"quick share fixture").unwrap();
    host.ctl(serde_json::json!({"op":"set_clipboard_text","text":source.to_str().unwrap()}));
    std::thread::sleep(Duration::from_millis(250));
    cross_diagonally(&mut host, &mut client);
    wait_until("file offer arrives", Duration::from_secs(3), || !client.ctl(serde_json::json!({"op":"quickshare_state"})).is_null());
    drop(host);
    wait_until("peer disconnect is processed", Duration::from_secs(5), || client.log_text().contains("client disconnected: simhost"));
    assert_eq!(client.ctl(serde_json::json!({"op":"quickshare_accept"}))["ok"], true);
    wait_until("failed accept leaves a terminal error", Duration::from_secs(3), || client.ctl(serde_json::json!({"op":"quickshare_state"}))["status"] == "error");
    assert!(!client.cfg_dir.join("test-downloads/offline-fixture.bin").exists());
}
