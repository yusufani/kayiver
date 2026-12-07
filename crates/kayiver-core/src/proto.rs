//! Wire protocol messages.
//!
//! Key codes are USB HID keyboard usage IDs (page 0x07). Each platform
//! backend maps its native virtual key codes to/from HID usages, so the
//! wire format is platform-neutral. See `docs/PROTOCOL.md`.

use serde::{Deserialize, Serialize};

use crate::layout::Edge;

/// Bumped on incompatible changes. Peers with different versions refuse to talk.
pub const PROTOCOL_VERSION: u16 = 20;

/// A rectangle in a machine's own desktop coordinate space (bounding box of
/// all its monitors). Origin is top-left on every platform: platform backends
/// normalize (macOS's flipped global space is converted before it gets here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// Do two monitor rects refer to the same physical display? Position anchors
/// the identity; a small tolerance absorbs rounding / minor mode differences.
pub fn rects_match(a: Rect, b: Rect) -> bool {
    let near = |x: i32, y: i32| (x - y).abs() <= 8;
    near(a.x, b.x) && near(a.y, b.y) && near(a.w, b.w) && near(a.h, b.h)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Input events, host -> client. Mouse motion is always relative: the client
/// owns its cursor position, which is what makes crossing feel native and
/// avoids absolute-coordinate mismatch between different resolutions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    MouseMove { dx: i32, dy: i32 },
    MouseButton { button: MouseButton, pressed: bool },
    /// Wheel deltas in 1/120 notch units (Windows convention), positive = up/right.
    Wheel { dx: i32, dy: i32 },
    /// `key` is a USB HID keyboard usage ID.
    Key { key: u16, pressed: bool },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Msg {
    /// client -> host, first message after the secure handshake.
    Hello {
        version: u16,
        name: String,
        os: String,
        /// Bounding box of the whole desktop.
        screen: Rect,
        /// Individual physical displays (used by the layout editor).
        monitors: Vec<Rect>,
    },
    /// host -> client reply. `portal_edges` are the client's own desktop edges
    /// that lead somewhere in the layout; hitting one must emit `CursorLeft`.
    Welcome {
        version: u16,
        name: String,
        portal_edges: Vec<Edge>,
    },
    /// host -> client: the cursor is entering your screen through `edge` at
    /// `ratio` (0..1 along that edge). Warp your cursor there and start
    /// applying `Input` events.
    Enter { edge: Edge, ratio: f32 },
    /// host -> client: stop applying input (focus moved elsewhere).
    Leave,
    Input(InputEvent),
    /// client -> host: my cursor pushed through my `edge` at `ratio`.
    CursorLeft { edge: Edge, ratio: f32 },
    Ping(u64),
    Pong(u64),
    Bye,
    /// client -> host: my desktop geometry changed (e.g. a display was
    /// detached/attached), so the layout editor and crossing math use the
    /// current monitors instead of the ones from the initial `Hello`.
    Monitors { screen: Rect, monitors: Vec<Rect> },
    /// Either side -> other: for each of my monitors (same order as
    /// `monitors`), is it a built-in (laptop) panel? Lets the editor draw
    /// laptop screens as laptops without the user telling it.
    Builtin { flags: Vec<bool> },
    /// host -> client: reconnect to me at this address (the user picked a
    /// different path — Wi-Fi vs direct cable — in the editor). The client
    /// persists it as the peer's primary and drops the session; its reconnect
    /// loop dials the new address.
    UseAddr { addr: String },
    /// arbiter -> peer: put YOUR monitors at these positions (your own
    /// coordinates, matched by size). The editor's desk arrangement, pushed
    /// so the peer's OS layout matches the physical desk — and remembered by
    /// the peer, which re-applies it whenever its OS forgets (Windows drops
    /// the arrangement every time the shared panel's input is switched away).
    Arrange { monitors: Vec<Rect> },
    /// host -> client: the host's full editor view (machines with real
    /// monitor shapes, links, shared-monitor config) as JSON, plus live
    /// shared-panel state. The client's editor serves this instead of its
    /// own half-blind config, so both machines show the SAME map.
    StateSync { state: String, shared_configured: bool, owner: String },
    /// host -> client: treat `rect` as the shared monitor showing the OTHER
    /// machine. The cursor doesn't rest on it — moving onto it hands control to
    /// the machine it's displaying (see `SharedCross`). `None` clears it (you
    /// own the panel now). No display is ever detached.
    SharedBlock { rect: Option<Rect> },
    /// client -> host: my cursor moved onto the shared panel at relative
    /// position `(fx, fy)` in 0..1. The panel shows the host, so the host takes
    /// the cursor onto its own copy at the seam, then consumes the remaining
    /// native pixel movement (dx, dy) after that seam.
    SharedCross { fx: f32, fy: f32, dx: i32, dy: i32 },
    /// host -> client: warp your cursor to this absolute point and take input
    /// (used when control crosses onto your copy of the shared panel).
    EnterAt { x: i32, y: i32 },
    /// Either direction: the sender's clipboard changed — mirror this text into
    /// your own clipboard (shared clipboard). Echo-guarded on both ends.
    Clipboard { text: String },
    /// Either direction: open this URL in the default browser. Sent when a link
    /// is dragged across the boundary onto this machine.
    OpenUrl { url: String },
    /// Either direction: please make `owner` the machine the shared panel is
    /// showing ("toggle" flips it). Sent by the side that did NOT arbitrate the
    /// flip — the hotkey, the tray, the editor button and `kayiver monitor` all
    /// work on either machine, not just the one running the router.
    SharedRequest { owner: String },
    /// Either direction: announce a shareable link or file when the user crosses over.
    QuickShareOffer(QuickShareOffer),
    /// Either direction: accept and request an offered file transfer.
    QuickShareAccept { id: u64 },
    /// Either direction: chunk of file data during transfer (max 32 KiB).
    QuickShareChunk {
        id: u64,
        offset: u64,
        data: Vec<u8>,
        is_eof: bool,
    },
    /// Either direction: status of a file transfer (success/failure).
    QuickShareStatus {
        id: u64,
        success: bool,
        message: Option<String>,
    },
    /// Movement already in flight when the receiver handed the cursor back.
    SharedCarry { dx: i32, dy: i32 },
    /// Portal exit with movement remaining after reaching the desktop edge.
    CursorLeftCarry { edge: Edge, ratio: f32, dx: i32, dy: i32 },
    Navigation { topology: crate::motion::Topology },
    CursorFrame { stamp: crate::motion::Stamp, surface: String, x: i32, y: i32, keys:Vec<u16>, buttons:Vec<MouseButton> },
    CursorRelease { stamp: crate::motion::Stamp },
    ControlledInput {stamp:crate::motion::Stamp,event:InputEvent},
    NavigationRejected {stamp:crate::motion::Stamp, reason:String},
    MonitorIdentity { monitors: Vec<(String, Rect)> },
    /// Bounded PNG clipboard transfer. Separate from URL/file Quick Share.
    ClipboardImageBegin { id: u64, bytes: u32 },
    ClipboardImageChunk { id: u64, offset: u32, data: Vec<u8> },
    FileFrame { token:u64, id:u64, offset:u64, data:Vec<u8>, is_eof:bool },
    DataReceipt {token:u64,accepted:bool},
    ImageFrame {token:u64,id:u64,offset:u32,data:Vec<u8>},
    /// The arbiter sends the entire passive set in one update.
    SharedBlocks { rects: Vec<Rect> },
    MonitorDetails { displays: Vec<MonitorDetails> },
    SharedPreset { id: u64, request: String },
    SharedPresetResult { id: u64, error: Option<String> },
}

/// OS-reported information for a monitor in its desktop coordinate space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorDetails {
    pub rect: Rect,
    pub name: Option<String>,
    pub pixel_size: Option<(u32, u32)>,
    pub refresh_hz: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuickSharePayload {
    Url {
        url: String,
        title: Option<String>,
    },
    File {
        name: String,
        size: u64,
        source_path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickShareOffer {
    pub id: u64,
    pub payload: QuickSharePayload,
}

impl Msg {
    pub fn encode(&self) -> crate::Result<Vec<u8>> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(buf: &[u8]) -> crate::Result<Self> {
        Ok(postcard::from_bytes(buf)?)
    }
}

/// First frame a client sends on a fresh TCP connection, in plaintext, so the
/// host can select the right PSK before the Noise handshake. See SECURITY.md
/// for why the peer name is the only plaintext metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Intro {
    Session { name: String },
    Pair,
}

impl Intro {
    pub fn encode(&self) -> crate::Result<Vec<u8>> {
        Ok(postcard::to_allocvec(self)?)
    }
    pub fn decode(buf: &[u8]) -> crate::Result<Self> {
        Ok(postcard::from_bytes(buf)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_msg() {
        let msgs = vec![
            Msg::Hello {
                version: PROTOCOL_VERSION,
                name: "win-desktop".into(),
                os: "windows".into(),
                screen: Rect { x: 0, y: 0, w: 5120, h: 1440 },
                monitors: vec![
                    Rect { x: 0, y: 0, w: 2560, h: 1440 },
                    Rect { x: 2560, y: 0, w: 2560, h: 1440 },
                ],
            },
            Msg::Input(InputEvent::MouseMove { dx: -3, dy: 7 }),
            Msg::Input(InputEvent::Key { key: 0x04, pressed: true }),
            Msg::CursorLeft { edge: Edge::Left, ratio: 0.42 },
            Msg::CursorLeftCarry { edge: Edge::Left, ratio: 0.42, dx: -90, dy: 12 },
            Msg::SharedCarry { dx: -60, dy: 140 },
            Msg::Navigation {topology:crate::motion::Topology::default()},
            Msg::CursorFrame {stamp:crate::motion::Stamp {session:8,generation:3,sequence:99,revision:6},surface:"windows:stable-monitor".into(),x:-400,y:1080,keys:vec![0xe0],buttons:vec![MouseButton::Left]},
            Msg::CursorRelease {stamp:crate::motion::Stamp::default()},
            Msg::ControlledInput {stamp:crate::motion::Stamp::default(),event:InputEvent::Key{key:0x04,pressed:false}},
            Msg::NavigationRejected {stamp:crate::motion::Stamp::default(),reason:"display gone".into()},
            Msg::FileFrame {token:3,id:4,offset:8192,data:vec![1,2,3],is_eof:true},
            Msg::ImageFrame {token:5,id:6,offset:8192,data:vec![4,5,6]},
            Msg::DataReceipt {token:3,accepted:true},
            Msg::DataReceipt {token:4,accepted:false},
            Msg::MonitorIdentity {monitors:vec![("stable-id".into(),Rect{x:-100,y:0,w:100,h:100})]},
        ];
        for m in msgs {
            let bytes = m.encode().unwrap();
            assert_eq!(Msg::decode(&bytes).unwrap(), m);
        }
    }

    #[test]
    fn mouse_move_is_tiny_on_the_wire() {
        let bytes = Msg::Input(InputEvent::MouseMove { dx: 5, dy: -2 }).encode().unwrap();
        // Latency budget: a move event must fit in a handful of bytes.
        assert!(bytes.len() <= 8, "move event too big: {} bytes", bytes.len());
    }
}
