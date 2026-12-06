//! The synchronous input decision point, shared by macOS, Windows and simulation.
use kayiver_core::motion::{Location, Point, Stamp, Topology};
use kayiver_core::proto::{InputEvent, MouseButton, Rect};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Frame {
    pub position: Point,
    pub local_delta: Point,
    pub stamp: Stamp,
    pub machine: String,
    pub surface: String,
    pub x: i32,
    pub y: i32,
    pub path: Vec<String>,
    pub wall: bool,
    /// True only when this report involves remote control. A local wall is
    /// observational data: it never authorizes a native cursor warp.
    pub handoff: bool,
    pub keys: Vec<u16>,
    pub buttons: Vec<MouseButton>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    Local,
    Remote(String),
    Driven(String),
    Recovering,
}
#[derive(Clone, Debug)]
pub struct Navigation {
    pub machine: String,
    pub topology: Topology,
    pub passive_routes: Vec<(Rect, String, Rect)>,
    pub location: Option<Location>,
    native_reference: Option<Point>,
    pub keys: HashSet<u16>,
    pub buttons: HashSet<MouseButton>,
    pub control: Control,
    pub session: u64,
    pub generation: u64,
    pub sequence: u64,
    claim_sequence: u64,
    recovery_notified: Option<u64>,
    pub corner_barrier_px: u32,
    pub fullscreen_locked: bool,
}
impl Default for Navigation {
    fn default() -> Self {
        Self {
            machine: String::new(),
            topology: Topology::default(),
            passive_routes: Vec::new(),
            location: None,
            native_reference: None,
            control: Control::Local,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            session: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64,
            generation: 1,
            sequence: 0,
            claim_sequence: 0,
            recovery_notified: None,
            corner_barrier_px: 0,
            fullscreen_locked: false,
        }
    }
}
impl Navigation {
    pub fn install(&mut self, machine: String, topology: Topology) {
        self.machine = machine;
        if self.topology != topology {
            self.generation += 1;
            self.native_reference=None;
            if self.location.as_ref().is_some_and(|l| {
                topology.surface(&l.surface).is_none_or(|s| {
                    l.point.x < s.rect.x as f64
                        || l.point.x > s.rect.right() as f64
                        || l.point.y < s.rect.y as f64
                        || l.point.y > s.rect.bottom() as f64
                })
            }) {
                self.location = None;
                self.control = Control::Recovering;
            }
            self.topology = topology;
        }
    }
    pub fn input(&mut self, event: InputEvent) -> (Stamp, Option<String>) {
        match event {
            InputEvent::Key { key, pressed } => {
                if pressed {
                    self.keys.insert(key);
                } else {
                    self.keys.remove(&key);
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
            }
            _ => {}
        }
        self.sequence += 1;
        let stamp = Stamp {
            session: self.session,
            generation: self.generation,
            sequence: self.sequence,
            revision: self.topology.revision,
        };
        let target = if let Control::Remote(peer) = &self.control {
            Some(peer.clone())
        } else {
            None
        };
        (stamp, target)
    }
    pub fn drive(&mut self, peer: Option<String>) {
        self.control = peer.map(Control::Driven).unwrap_or(Control::Local);
        self.location = None;
        self.native_reference=None;
        self.generation += 1;
    }
    pub fn begin_recovery(&mut self) {
        if self.control!=Control::Recovering {self.generation+=1;}
        self.control=Control::Recovering;self.location=None;self.native_reference=None;
    }
    pub fn take_recovery_request(&mut self) -> Option<u64> {
        if self.control==Control::Recovering && self.recovery_notified!=Some(self.generation) {
            self.recovery_notified=Some(self.generation);Some(self.generation)
        } else {None}
    }
    /// A delayed rejection belongs to its source claim, not a later return or
    /// reentry in the same session/layout generation.
    pub fn reject_control(&mut self, peer:&str, stamp:Stamp) -> bool {
        let current=self.session==stamp.session && self.generation==stamp.generation
            && self.topology.revision==stamp.revision && stamp.sequence>=self.claim_sequence
            && stamp.sequence<=self.sequence && matches!(&self.control,Control::Remote(p) if p==peer);
        if current {self.begin_recovery();}
        current
    }
    /// Incoming ownership cannot override a source crossing whose router
    /// notification is still queued. Call under capture's motion gate.
    pub fn try_drive(&mut self, peer: &str) -> bool {
        match &self.control {
            Control::Local => {self.drive(Some(peer.to_owned()));true},
            Control::Driven(current) if current==peer => true,
            _ => false,
        }
    }
    /// A programmatic local position updates the reference without consuming
    /// a physical movement or authorizing a handoff.
    pub fn native_reposition(&mut self, native:Point) {
        if matches!(self.control,Control::Local) {
            self.native_reference=Some(native);
            self.location=self.topology.locate(&self.machine,native);
        }
    }
    /// Native position is a reference only in Local mode; Remote mode advances
    /// the logical cursor, never a parked or detached OS cursor.
    pub fn sample(&mut self, native: (i32, i32), dx: i32, dy: i32) -> Option<Frame> {
        self.sample_precise(Point::new(native.0 as f64,native.1 as f64),Point::new(dx as f64,dy as f64))
    }
    /// Native movement wholly inside the current local screen cannot cross a
    /// seam. Update references in place: no geometry traversal, allocations,
    /// held-key sorting or router messages. Keep a border for OS clipping.
    /// Call under motion_gate, and never during a pending native return warp.
    pub fn local_interior(&mut self, native: Point) -> bool {
        if self.control != Control::Local || super::motion_trace::enabled() { return false; }
        let Some(previous) = self.native_reference else { return false; };
        let Some(at) = self.location.as_mut() else { return false; };
        let Some(surface) = self.topology.surface(&at.surface) else { return false; };
        if surface.machine != self.machine { return false; }
        let r = surface.rect;
        let inside = |p: Point| p.x > r.x as f64 + 1.0 && p.x < (r.right() - 2) as f64
            && p.y > r.y as f64 + 1.0 && p.y < (r.bottom() - 2) as f64;
        if !inside(previous) || !inside(at.point) || !inside(native) { return false; }
        at.point = native;
        self.native_reference = Some(native);
        self.sequence += 1;
        true
    }
    pub fn sample_precise(&mut self, native: Point, delta: Point) -> Option<Frame> {
        let dx=delta.x; let dy=delta.y;
        if self.machine.is_empty() || matches!(self.control, Control::Driven(_) | Control::Recovering) {
            return None;
        }
        let previous_native=self.native_reference;
        self.native_reference=if matches!(self.control,Control::Local) {Some(native)} else {None};
        let prev = Point::new(native.x - dx, native.y - dy);
        // A native cursor clipped by the OS outer boundary cannot describe the
        // report's starting point. Keep the logical reference for that report.
        let clipped = self
            .location
            .as_ref()
            .and_then(|l| self.topology.surface(&l.surface))
            .is_some_and(|s| {
                (dx < 0.0 && native.x <= s.rect.x as f64)
                    || (dx > 0.0 && native.x >= (s.rect.right() - 1) as f64)
                    || (dy < 0.0 && native.y <= s.rect.y as f64)
                    || (dy > 0.0 && native.y >= (s.rect.bottom() - 1) as f64)
            });
        if clipped && matches!(self.control, Control::Local) {
            // The preceding native sample is the actual local start, even
            // when acceleration or OS clipping differs from the model. A
            // parked remote cursor is never used as a movement reference.
            if let Some(reference)=previous_native {
                if let Some(location)=self.topology.locate(&self.machine,reference) {self.location=Some(location);}
            }
        }
        if self.location.is_none()
            || (matches!(self.control, Control::Local)
                && !clipped
                && self.location.as_ref().is_some_and(|l| {
                    (l.point.x - prev.x).abs() > 1.01 || (l.point.y - prev.y).abs() > 1.01
                }))
        {
            if let Some(at) = self.topology.locate(&self.machine, prev) {
                self.location = Some(at);
            }
        }
        // With every local panel switched to the other computer, the first
        // physical movement starts on the visible copy of its native panel.
        let mut beginning_on_peer = false;
        if self.location.is_none()
            && matches!(self.control, Control::Local)
            && !self.fullscreen_locked
            && (dx != 0.0 || dy != 0.0)
            && !self.topology.surfaces.iter().any(|s| s.machine == self.machine)
        {
            if let Some((local, peer, remote)) = self.passive_routes.iter().find(|(r, _, _)| {
                r.w > 0 && r.h > 0 && native.x >= r.x as f64 && native.x < r.right() as f64
                    && native.y >= r.y as f64 && native.y < r.bottom() as f64
            }) {
                let target = Point::new(
                    remote.x as f64 + (native.x - local.x as f64) * remote.w as f64 / local.w as f64,
                    remote.y as f64 + (native.y - local.y as f64) * remote.h as f64 / local.h as f64,
                );
                self.location = self.topology.locate(peer, target);
                beginning_on_peer = self.location.is_some();
            }
        }
        if self.location.is_none() {
            // A clipped first report or an external/programmatic position is
            // not a failed handoff. Establish a native reference, never warp.
            if matches!(self.control, Control::Local) {
                self.location = self.topology.locate(&self.machine, native);
            }
            return None;
        }
        let at = self.location.as_ref()?;
        let Some(step) = self.topology.advance_with_barrier(at, delta, self.corner_barrier_px as f64) else {
            self.control = Control::Recovering;
            self.location = None;
            self.generation += 1;
            return None;
        };
        let was_remote = matches!(self.control, Control::Remote(_));
        let crosses_remote = step
            .path
            .iter()
            .any(|id| self.topology.surface(id).is_some_and(|s| s.machine != self.machine));
        if !was_remote && self.fullscreen_locked && crosses_remote {
            self.location = self
                .topology
                .locate(&self.machine, native)
                .or_else(|| Some(at.clone()));
            return None;
        }
        super::motion_trace::record(&self.topology, at, delta, &step);
        let handoff = was_remote || crosses_remote || beginning_on_peer;
        let mut location = step.location;
        if step.wall && !handoff {
            // The OS clips local walls itself. Its native position, including
            // tangential movement along the edge, remains authoritative.
            if let Some(native_location) = self.topology.locate(&self.machine, native) {
                location = native_location;
            }
        }
        let surface = self.topology.surface(&location.surface)?;
        let next=if surface.machine==self.machine {Control::Local} else {Control::Remote(surface.machine.clone())};
        if self.control!=next {self.claim_sequence=self.sequence+1;}
        self.control=next;
        self.sequence += 1;
        let mut keys: Vec<_> = self.keys.iter().copied().collect();
        keys.sort_by_key(|key| (!(0xe0..=0xe7).contains(key), *key));
        let frame = Frame {
            position: location.point,
            local_delta: step.local_delta,
            stamp: Stamp {
                session: self.session,
                generation: self.generation,
                sequence: self.sequence,
                revision: self.topology.revision,
            },
            machine: surface.machine.clone(),
            surface: surface.id.clone(),
            x: (location.point.x.round() as i32)
                .clamp(surface.rect.x, surface.rect.right() - 1),
            y: (location.point.y.round() as i32)
                .clamp(surface.rect.y, surface.rect.bottom() - 1),
            path: step.path,
            wall: step.wall,
            handoff,
            keys,
            buttons: self.buttons.iter().copied().collect(),
        };
        self.location = Some(location);
        if matches!(self.control,Control::Remote(_)) {self.native_reference=None;}
        else if was_remote {self.native_reference=self.location.as_ref().map(|l|l.point);}
        if was_remote
            || step.wall
            || frame.path.len() > 1
            || matches!(self.control, Control::Remote(_))
        {
            Some(frame)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kayiver_core::{motion::Surface, proto::Rect};
    fn nav() -> Navigation {
        let mut t = Topology {
            revision: 1,
            surfaces: vec![
                Surface {
                    id: "A".into(),
                    machine: "mac".into(),
                    rect: Rect {
                        x: 0,
                        y: 0,
                        w: 2560,
                        h: 1440,
                    },
                },
                Surface {
                    id: "D".into(),
                    machine: "win".into(),
                    rect: Rect {
                        x: 0,
                        y: 0,
                        w: 2560,
                        h: 1440,
                    },
                },
            ],
            seams: vec![],
        };
        t.connect(
            "A",
            kayiver_core::layout::Edge::Right,
            0.0,
            1440.0,
            "D",
            kayiver_core::layout::Edge::Left,
            0.0,
            1440.0,
        );
        t.connect(
            "D",
            kayiver_core::layout::Edge::Left,
            0.0,
            1440.0,
            "A",
            kayiver_core::layout::Edge::Right,
            0.0,
            1440.0,
        );
        let mut n = Navigation::default();
        n.install("mac".into(), t);
        n
    }
    #[test]
    fn local_interior_keeps_flick_reference_and_held_input() {
        let mut n=nav();
        n.native_reposition(Point::new(1200.25,700.25));
        n.input(InputEvent::Key {key:0xe0,pressed:true});
        n.input(InputEvent::MouseButton {button:MouseButton::Left,pressed:true});
        assert!(n.local_interior(Point::new(2500.25,700.25)));
        // A single fast report reaches the OS-clipped edge. It must still
        // traverse the seam with the remaining distance and held inputs.
        assert!(!n.local_interior(Point::new(2559.0,700.25)));
        let f=n.sample_precise(Point::new(2559.0,700.25),Point::new(100.0,0.0)).unwrap();
        assert_eq!(f.machine,"win");
        assert!((f.position.x-40.25).abs()<0.001);
        assert_eq!(f.keys,vec![0xe0]);assert_eq!(f.buttons,vec![MouseButton::Left]);
        assert!(!n.local_interior(Point::new(1200.0,700.0)));
    }
    #[test]
    fn local_fast_path_refuses_boundaries_invalid_positions_and_changed_layout() {
        let mut n=nav();n.native_reposition(Point::new(1200.0,700.0));
        for point in [Point::new(0.0,700.0),Point::new(2559.0,700.0),Point::new(1200.0,0.0),
            Point::new(1200.0,1439.0),Point::new(f64::NAN,700.0),Point::new(3000.0,700.0)] {
            assert!(!n.local_interior(point));
            assert_eq!(n.location.as_ref().unwrap().point,Point::new(1200.0,700.0));
        }
        let mut topology=n.topology.clone();topology.revision+=1;
        n.install("mac".into(),topology);
        assert!(!n.local_interior(Point::new(1300.0,700.0)));
        n.drive(Some("win".into()));assert!(!n.local_interior(Point::new(1300.0,700.0)));
        n.begin_recovery();assert!(!n.local_interior(Point::new(1300.0,700.0)));
    }
    #[test]
    #[ignore = "manual release-mode comparison of local motion CPU cost"]
    fn local_motion_cost() {
        let mut baseline=nav();baseline.native_reposition(Point::new(1201.0,700.0));
        let mut fast=baseline.clone();
        let started=std::time::Instant::now();
        for i in 0..1_000_000 {let x=1200.0+(i%2) as f64;std::hint::black_box(baseline.sample_precise(Point::new(x,700.0),Point::new(if i%2==0 {-1.0}else{1.0},0.0)));}
        let full=started.elapsed();let started=std::time::Instant::now();
        for i in 0..1_000_000 {assert!(std::hint::black_box(fast.local_interior(Point::new(1200.0+(i%2) as f64,700.0))));}
        eprintln!("1M local reports: geometry={full:?}, interior={:?}",started.elapsed());
        assert_eq!(baseline.location,fast.location);
    }
    #[test]
    fn rapid_roundtrips_never_wait_or_lose_distance() {
        let mut n = nav();
        n.location = Some(Location {
            surface: "A".into(),
            point: Point::new(2550.25, 700.25),
        });
        for _ in 0..1000 {
            let f = n.sample((2559, 700), 100, 0).unwrap();
            assert_eq!(f.machine, "win");
            assert_eq!(f.x, 90);
            let f = n.sample((2559, 700), -100, 0).unwrap();
            assert_eq!(f.machine, "mac");
            assert_eq!(f.x, 2550);
        }
        assert!((n.location.unwrap().point.x - 2550.25).abs() < 0.001);
    }
    #[test]
    fn incoming_control_cannot_override_a_source_crossing_before_router_catches_up() {
        let mut n=Navigation::default();n.machine="mac".into();
        n.control=Control::Remote("win".into());
        let generation=n.generation;
        assert!(!n.try_drive("win"));
        assert!(matches!(n.control,Control::Remote(_)));assert_eq!(n.generation,generation);
        n.control=Control::Recovering;assert!(!n.try_drive("win"));
        n.control=Control::Local;assert!(n.try_drive("win"));
        let generation=n.generation;
        assert!(n.try_drive("win"));assert_eq!(n.generation,generation);
        assert!(!n.try_drive("another-peer"));assert_eq!(n.generation,generation);
    }
    #[test]
    fn old_rejections_cannot_recover_a_returned_or_reentered_source() {
        let mut n=nav();n.location=Some(Location{surface:"A".into(),point:Point::new(2550.0,700.0)});
        let first=n.sample((2565,700),100,0).unwrap();
        n.sample((2565,700),-100,0).unwrap();
        assert!(!n.reject_control("win",first.stamp));
        let second=n.sample((2565,700),100,0).unwrap();
        assert!(!n.reject_control("win",first.stamp));
        assert!(n.reject_control("win",second.stamp));
        let generation=n.take_recovery_request().unwrap();
        assert!(n.sample((2565,700),100,0).is_none());
        assert!(n.take_recovery_request().is_none());
        n.begin_recovery();assert_eq!(n.generation,generation);
    }
    #[test]
    fn captured_buttons_and_keys_cross_with_the_cursor() {
        let mut n = nav();
        n.location = Some(Location {
            surface: "A".into(),
            point: Point::new(2550.0, 700.0),
        });
        n.input(InputEvent::Key {
            key: 0xe0,
            pressed: true,
        });
        n.input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        let f = n.sample((2565, 700), 15, 0).unwrap();
        assert_eq!(f.keys, vec![0xe0]);
        assert_eq!(f.buttons, vec![MouseButton::Left]);
        let (s, target) = n.input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        });
        assert_eq!(target.as_deref(), Some("win"));
        assert!(s.sequence > f.stamp.sequence);
    }
    #[test]
    fn physical_input_cannot_steal_a_driven_desk() {
        let mut n = nav();
        n.drive(Some("win".into()));
        assert!(n.sample((2565, 700), 15, 0).is_none());
    }
    #[test]
    fn clipped_native_position_does_not_eat_the_flick_remainder() {
        let mut n = nav();
        n.location = Some(Location {
            surface: "A".into(),
            point: Point::new(2550.25, 700.25),
        });
        let f = n.sample((2559, 700), 100, 0).unwrap();
        assert_eq!(f.machine, "win");
        assert_eq!(f.x, 90);
    }
    #[test]
    fn snapshot_replacement_fences_queued_input() {
        let mut n = nav();
        let old = n.generation;
        let mut t = n.topology.clone();
        t.revision += 1;
        n.install("mac".into(), t);
        assert!(n.generation > old);
    }
    #[test]
    fn unconnected_local_edges_never_authorize_a_handoff_or_corner_warp() {
        let mut n=nav();
        n.topology.seams.clear();
        n.topology.surfaces.retain(|s|s.id=="A");
        let generation=n.generation;
        for (native, delta) in [((700,1439),(800,20)), ((0,700),(-100,800)), ((700,0),(800,-100)), ((2559,700),(100,800))] {
            n.location=Some(Location {surface:"A".into(),point:Point::new(2550.0,1430.0)});
            for _ in 0..100 {
                if let Some(frame)=n.sample(native,delta.0,delta.1) {
                    assert!(!frame.handoff);
                    assert_eq!((frame.x,frame.y),native);
                }
                assert!(matches!(n.control,Control::Local));
                assert_eq!(n.generation,generation);
            }
        }
    }
    #[test]
    fn clipped_first_report_establishes_native_reference_without_recovery() {
        let mut n=nav();
        assert!(n.sample((700,0),0,10000).is_none());
        assert!(matches!(n.control,Control::Local));
        assert_eq!(n.location.as_ref().unwrap().point,Point::new(700.0,0.0));
    }

    #[test]
    fn clipped_edge_rebases_stale_reference_without_waiting_for_hidden_distance() {
        let mut n=nav();
        assert!(n.sample((2500,700),100,0).is_none());
        // The OS travels 59px to its edge, while this report carries 10px.
        assert!(n.sample((2559,700),10,0).is_none());
        let f=n.sample((2559,700),6,0).expect("a native edge push must immediately cross its seam");
        assert_eq!(f.machine,"win");assert_eq!(f.x,5);assert!(f.handoff);
    }
    #[test]
    fn clipped_empty_edge_rebase_never_grabs_local_control() {
        let mut n=nav();n.topology.seams.clear();
        assert!(n.sample((2500,700),100,0).is_none());
        // The OS travels 59px to its edge, while this report carries 10px.
        assert!(n.sample((2559,700),10,0).is_none());
        let f=n.sample((2559,700),6,0).unwrap();
        assert!(!f.handoff);assert_eq!((f.x,f.y),(2559,700));assert!(matches!(n.control,Control::Local));
    }

    #[test]
    fn fractional_accelerated_motion_survives_remote_and_return_reports() {
        let mut n=nav();
        n.location=Some(Location {surface:"A".into(),point:Point::new(2550.25,700.25)});
        let f=n.sample_precise(Point::new(2650.75,700.25),Point::new(100.5,0.0)).unwrap();
        assert_eq!(f.position,Point::new(90.75,700.25));
        assert_eq!(f.local_delta,Point::new(90.75,0.0));
        for _ in 0..100 {
            n.sample_precise(Point::new(1280.125,720.0),Point::new(0.125,0.0));
        }
        assert_eq!(n.location.as_ref().unwrap().point.x,103.25);
        let f=n.sample_precise(Point::new(1169.5,720.0),Point::new(-110.5,0.0)).unwrap();
        assert_eq!(f.position.x,2552.75);
        assert_eq!(f.local_delta.x,-7.25);
        // Immediate direction reversal uses the real accelerated displacement.
        let f=n.sample_precise(Point::new(2563.25,700.25),Point::new(10.5,0.0)).unwrap();
        assert_eq!(f.machine,"win");assert_eq!(f.position.x,3.25);
    }

    #[test]
    fn programmatic_reposition_never_crosses_or_consumes_a_report() {
        let mut n=nav();let sequence=n.sequence;
        n.native_reposition(Point::new(2559.0,700.0));
        assert!(matches!(n.control,Control::Local));assert_eq!(n.sequence,sequence);
        let f=n.sample((2559,700),6,0).unwrap();
        assert_eq!(f.machine,"win");assert_eq!(f.x,5);
    }

    #[test]
    fn corner_barrier_and_fullscreen_lock_prevent_unintended_crossings() {
        let mut n = nav();
        n.corner_barrier_px = 40;
        n.location = Some(Location { surface: "A".into(), point: Point::new(2550.0, 20.0) });
        let f = n.sample((2559, 20), 25, 0).unwrap();
        assert!(!f.handoff);
        assert_eq!(f.machine, "mac");

        // Middle of the edge crosses when fullscreen_locked is false
        n.native_reposition(Point::new(2550.0, 700.0));
        n.fullscreen_locked = true;
        assert!(n.sample((2559, 700), 25, 0).is_none());
        assert!(matches!(n.control, Control::Local));

        n.fullscreen_locked = false;
        let f = n.sample((2559, 700), 25, 0).unwrap();
        assert!(f.handoff);
        assert_eq!(f.machine, "win");
    }

}
