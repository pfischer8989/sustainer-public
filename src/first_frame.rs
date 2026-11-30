//! First-frame guard for the Linux (X11) editor.
//!
//! # The bug it works around
//!
//! The pinned AURA (`1e7a78a`, see `.github/workflows/ci.yml`) embeds the
//! editor with baseview 0.3.4. On X11, baseview only calls `on_frame` (where
//! AURA renders the Slint scene) while it believes the editor window *and every
//! ancestor* is mapped. It tracks that from `MapNotify` events, which it only
//! receives for windows whose parent it has already asked the X server to watch.
//!
//! REAPER on Linux hosts plugins in a SWELL "bridge" X window. When a plugin is
//! inserted before REAPER's own window exists, SWELL parks the bridge on the root
//! window, unmapped. Once the host window exists, SWELL reparents the bridge
//! into it and maps it straight away, in one flush. baseview starts watching the
//! new parent only after it reads the `ReparentNotify`, by which time the
//! bridge's `MapNotify` has already gone out. baseview then believes the bridge
//! is unmapped for the life of the window, never calls `on_frame`, and the
//! editor stays a blank grey box. Closing and reopening the editor builds a new
//! window under an already mapped host window, which is why the second open
//! works.
//!
//! baseview 0.4 dropped this ancestor tracking (RustAudio/baseview#331, #340),
//! and AURA moved to it in `4049b01` (together with Slint 1.19). Remove this
//! guard when Sustainer moves to that AURA.
//!
//! # What it does
//!
//! While an editor window is open and has not drawn its first frame, a small
//! thread polls the X server every 100 ms. If the server says the window is
//! viewable but no frame has been drawn for 300 ms, it reparents the window to
//! the parent it already has. The server then sends the window an unmap, a
//! `ReparentNotify` and a map. baseview handles the `ReparentNotify` by
//! re-reading the map state of every ancestor, so the stale "unmapped" entry is
//! replaced and drawing starts. The thread ends at the first frame, when the
//! editor closes, or after a few tries. It never touches the host's windows,
//! the audio thread or any parameter.

// Only Linux runs the guard; the detector still builds (and is tested) everywhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use aura::prelude::*;

/// How often the guard looks at the window, in milliseconds.
const POLL_MS: u64 = 100;
/// Polls in a row that must find the window viewable with no new frame before
/// the guard acts (300 ms; a healthy window draws every 15 ms).
const STALL_POLLS: u32 = 3;
/// Polls to wait after a nudge before judging again (1 s).
const COOLDOWN_POLLS: u32 = 10;
/// Nudges per open before the guard gives up, so a window that is stuck for
/// another reason is never reparented over and over.
const MAX_NUDGES: u32 = 3;

/// What the guard should do after one poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Keep watching.
    Wait,
    /// Reparent the window to its own parent.
    Nudge,
    /// A frame was drawn: the guard is done.
    Done,
    /// The window is gone or the guard is out of tries: stop watching.
    GiveUp,
}

/// Decides, poll by poll, when a window that never drew needs a nudge.
///
/// Pure logic, so it is tested without an X server.
#[derive(Debug)]
pub(crate) struct StallDetector {
    baseline: u64,
    stalled_polls: u32,
    cooldown: u32,
    nudges: u32,
}

impl StallDetector {
    /// `baseline` is the frame count read before the window opened.
    pub(crate) fn new(baseline: u64) -> Self {
        Self { baseline, stalled_polls: 0, cooldown: 0, nudges: 0 }
    }

    /// One poll. `frames` is the current frame count; `viewable` asks the X
    /// server whether the window is viewable (`None`: the window is gone or the
    /// server cannot be reached). It is only called when the answer matters.
    pub(crate) fn poll(&mut self, frames: u64, viewable: impl FnOnce() -> Option<bool>) -> Verdict {
        if frames != self.baseline {
            return Verdict::Done;
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return Verdict::Wait;
        }
        match viewable() {
            None => return Verdict::GiveUp,
            Some(false) => {
                // Hidden or not yet shown by the host: nothing should draw.
                self.stalled_polls = 0;
                return Verdict::Wait;
            }
            Some(true) => {}
        }
        self.stalled_polls += 1;
        if self.stalled_polls < STALL_POLLS {
            return Verdict::Wait;
        }
        if self.nudges >= MAX_NUDGES {
            return Verdict::GiveUp;
        }
        self.nudges += 1;
        self.stalled_polls = 0;
        self.cooldown = COOLDOWN_POLLS;
        Verdict::Nudge
    }
}

/// Wrap the AURA editor in the first-frame guard (Linux).
#[cfg(target_os = "linux")]
pub(crate) fn guard(editor: Box<dyn Editor>, frames: Arc<AtomicU64>) -> Box<dyn Editor> {
    Box::new(FirstFrameGuard::new(editor, frames))
}

/// Other platforms keep the AURA editor untouched.
#[cfg(not(target_os = "linux"))]
pub(crate) fn guard(editor: Box<dyn Editor>, _frames: Arc<AtomicU64>) -> Box<dyn Editor> {
    editor
}

/// Wraps the AURA editor and runs the first-frame guard (Linux only).
///
/// Every other call goes straight to the wrapped editor, so sizes, scale,
/// show/hide and parameters behave exactly as before.
#[cfg(target_os = "linux")]
pub(crate) struct FirstFrameGuard {
    inner: Box<dyn Editor>,
    /// Bumped once per drawn frame by the editor's per-frame sync closure.
    frames: Arc<AtomicU64>,
    watchdog: Option<x11::Watchdog>,
}

#[cfg(target_os = "linux")]
impl FirstFrameGuard {
    pub(crate) fn new(inner: Box<dyn Editor>, frames: Arc<AtomicU64>) -> Self {
        Self { inner, frames, watchdog: None }
    }
}

#[cfg(target_os = "linux")]
impl Editor for FirstFrameGuard {
    fn size(&self) -> (u32, u32) {
        self.inner.size()
    }

    fn open(&mut self, parent: RawWindowHandle, context: PluginContext) {
        // Dropping a watchdog stops and joins its thread.
        self.watchdog = None;
        // Frames drawn by an earlier open must not count as this one's first.
        let baseline = self.frames.load(Ordering::Relaxed);
        self.inner.open(parent, context);
        if let Some(RawWindowHandle::X11(xid)) = self.inner.native_handle()
            && let Ok(xid) = u32::try_from(xid)
        {
            self.watchdog = x11::Watchdog::spawn(xid, Arc::clone(&self.frames), baseline);
        }
    }

    fn close(&mut self) {
        // Stop the guard before the window it watches is destroyed.
        self.watchdog = None;
        self.inner.close();
    }

    fn show(&mut self) {
        self.inner.show();
    }

    fn hide(&mut self) {
        self.inner.hide();
    }

    fn idle(&mut self) {
        self.inner.idle();
    }

    fn set_size(&mut self, width: u32, height: u32) -> bool {
        self.inner.set_size(width, height)
    }

    fn can_resize(&self) -> bool {
        self.inner.can_resize()
    }

    fn min_size(&self) -> (u32, u32) {
        self.inner.min_size()
    }

    fn max_size(&self) -> (u32, u32) {
        self.inner.max_size()
    }

    fn set_scale(&mut self, scale: f64) {
        self.inner.set_scale(scale);
    }

    fn state_changed(&mut self) {
        self.inner.state_changed();
    }

    fn native_handle(&self) -> Option<RawWindowHandle> {
        self.inner.native_handle()
    }
}

#[cfg(target_os = "linux")]
impl Drop for FirstFrameGuard {
    fn drop(&mut self) {
        self.watchdog = None;
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod x11 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, MapState, Window};

    use super::{StallDetector, Verdict, POLL_MS};

    /// The guard thread for one open editor window. Dropping it stops the
    /// thread and waits for it, so it never acts on a closed window.
    pub(crate) struct Watchdog {
        stop: Option<mpsc::Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Watchdog {
        /// Watch the editor window `xid`. `None` if the thread cannot start.
        pub(crate) fn spawn(xid: Window, frames: Arc<AtomicU64>, baseline: u64) -> Option<Self> {
            let (stop, stopped) = mpsc::channel();
            let thread = thread::Builder::new()
                .name("sustainer-first-frame".into())
                .spawn(move || run(xid, &frames, baseline, &stopped))
                .ok()?;
            Some(Self { stop: Some(stop), thread: Some(thread) })
        }
    }

    impl Drop for Watchdog {
        fn drop(&mut self) {
            // Closing the channel wakes the thread at once.
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn run(xid: Window, frames: &AtomicU64, baseline: u64, stopped: &mpsc::Receiver<()>) {
        // Our own connection: errors come back as values, and no Xlib error
        // handler (which is process-wide) is touched.
        let Ok((conn, _screen)) = x11rb::connect(None) else {
            return;
        };
        let mut detector = StallDetector::new(baseline);
        loop {
            match stopped.recv_timeout(Duration::from_millis(POLL_MS)) {
                Err(RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            }
            let verdict =
                detector.poll(frames.load(Ordering::Relaxed), || is_viewable(&conn, xid));
            match verdict {
                Verdict::Wait => {}
                Verdict::Nudge => {
                    // A failed nudge is retried by the detector, up to its cap.
                    let _ = nudge(&conn, xid);
                }
                Verdict::Done | Verdict::GiveUp => return,
            }
        }
    }

    /// Whether the X server says `xid` is viewable (it and all its ancestors
    /// are mapped). `None` if the window is gone or the server is unreachable.
    pub(crate) fn is_viewable(conn: &impl Connection, xid: Window) -> Option<bool> {
        let attrs = conn.get_window_attributes(xid).ok()?.reply().ok()?;
        Some(attrs.map_state == MapState::VIEWABLE)
    }

    /// Reparent `xid` to the parent and position it already has. baseview
    /// sees a `ReparentNotify` for its own window and rebuilds its view of the
    /// ancestor windows from the server's current state.
    pub(crate) fn nudge(conn: &impl Connection, xid: Window) -> Result<(), Box<dyn std::error::Error>> {
        let tree = conn.query_tree(xid)?.reply()?;
        let geometry = conn.get_geometry(xid)?.reply()?;
        conn.reparent_window(xid, tree.parent, geometry.x, geometry.y)?.check()?;
        conn.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run polls with fixed answers; return the verdicts.
    fn run(frames: &[u64], viewable: &[Option<bool>]) -> Vec<Verdict> {
        let mut d = StallDetector::new(0);
        frames.iter().zip(viewable).map(|(&f, &v)| d.poll(f, || v)).collect()
    }

    #[test]
    fn a_window_that_draws_is_left_alone() {
        let mut d = StallDetector::new(5);
        assert_eq!(d.poll(6, || panic!("no X query once a frame is drawn")), Verdict::Done);
    }

    #[test]
    fn a_hidden_window_is_never_nudged() {
        let v = run(&[0; 20], &[Some(false); 20]);
        assert!(v.iter().all(|&x| x == Verdict::Wait), "{v:?}");
    }

    #[test]
    fn a_viewable_window_without_frames_is_nudged_after_three_polls() {
        let v = run(&[0; 3], &[Some(true); 3]);
        assert_eq!(v, [Verdict::Wait, Verdict::Wait, Verdict::Nudge]);
    }

    #[test]
    fn becoming_hidden_resets_the_stall_count() {
        let v = run(
            &[0; 5],
            &[Some(true), Some(true), Some(false), Some(true), Some(true)],
        );
        assert!(!v.contains(&Verdict::Nudge), "{v:?}");
    }

    #[test]
    fn a_nudge_is_followed_by_a_cooldown_without_x_queries() {
        let mut d = StallDetector::new(0);
        for _ in 0..2 {
            assert_eq!(d.poll(0, || Some(true)), Verdict::Wait);
        }
        assert_eq!(d.poll(0, || Some(true)), Verdict::Nudge);
        for _ in 0..COOLDOWN_POLLS {
            assert_eq!(d.poll(0, || panic!("queried during cooldown")), Verdict::Wait);
        }
        // Drawing starts after the nudge: done.
        assert_eq!(d.poll(1, || Some(true)), Verdict::Done);
    }

    #[test]
    fn the_guard_gives_up_after_its_nudge_cap() {
        let mut d = StallDetector::new(0);
        let mut nudges = 0;
        let mut last = Verdict::Wait;
        for _ in 0..1000 {
            last = d.poll(0, || Some(true));
            match last {
                Verdict::Nudge => nudges += 1,
                Verdict::GiveUp => break,
                _ => {}
            }
        }
        assert_eq!(last, Verdict::GiveUp);
        assert_eq!(nudges, MAX_NUDGES);
    }

    #[test]
    fn a_vanished_window_stops_the_guard() {
        assert_eq!(run(&[0], &[None]), [Verdict::GiveUp]);
    }
}

/// Reproduces the REAPER first-open race on a real X server and shows the
/// guard recovers from it. Needs `DISPLAY`; CI runs it under `xvfb-run`.
#[cfg(all(test, target_os = "linux"))]
mod x11_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use baseview::{Event, EventStatus, HandlerError, WindowSettings, WindowSize};
    use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, WindowHandle, XlibWindowHandle};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, MapState, Window, WindowClass};

    use super::x11;

    /// A baseview handler that only counts frames.
    struct CountFrames(Arc<AtomicU64>);

    impl baseview::WindowHandler for CountFrames {
        fn on_frame(&self) -> Result<(), HandlerError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn resized(&self, _new_size: WindowSize) -> Result<(), HandlerError> {
            Ok(())
        }

        fn on_event(&self, _event: Event) -> EventStatus {
            EventStatus::Ignored
        }
    }

    /// The host's bridge window, as baseview's parent.
    struct XlibParent(Window);

    impl HasWindowHandle for XlibParent {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let handle = RawWindowHandle::Xlib(XlibWindowHandle::new(self.0.into()));
            // SAFETY: the window outlives the baseview window built on it.
            Ok(unsafe { WindowHandle::borrow_raw(handle) })
        }
    }

    fn create_window(conn: &impl Connection, parent: Window, size: u16) -> Window {
        let id = conn.generate_id().expect("window id");
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            id,
            parent,
            0,
            0,
            size,
            size,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .expect("create_window")
        .check()
        .expect("create_window reply");
        id
    }

    fn wait_for(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    /// REAPER's first-open race, set up for real on the X server: an editor
    /// (a bare baseview window that counts frames) built on a bridge window
    /// that SWELL parked on the root, then the bridge moved into the mapped
    /// host window and mapped, in one flush.
    struct Race {
        host: x11rb::rust_connection::RustConnection,
        host_window: Window,
        bridge: Window,
        /// The baseview window: the editor, the bridge's only child.
        editor: Window,
        frames: Arc<AtomicU64>,
        window: Option<baseview::Window>,
    }

    impl Race {
        fn start() -> Self {
            let (host, screen) = x11rb::connect(None).expect("X server (is DISPLAY set?)");
            let root = host.setup().roots[screen].root;

            // REAPER's window exists and is mapped...
            let host_window = create_window(&host, root, 400);
            host.map_window(host_window).unwrap().check().unwrap();
            // ...but SWELL parked the plugin's bridge window on the root, unmapped.
            let bridge = create_window(&host, root, 300);
            host.flush().unwrap();

            let frames = Arc::new(AtomicU64::new(0));
            let counter = Arc::clone(&frames);
            let parent = XlibParent(bridge);
            let window = baseview::Window::create(
                WindowSettings::new()
                    .with_title("first-frame test")
                    .with_size(baseview::dpi::PhysicalSize::new(200_u32, 200_u32))
                    .with_parent(Some(&parent)),
                move |_ctx| Ok(CountFrames(counter)),
            )
            .expect("baseview window");
            window.show().expect("show");
            let editor = host.query_tree(bridge).unwrap().reply().unwrap().children[0];

            // SWELL then moves the bridge into REAPER's window and maps it, in
            // one flush. No round trip in between: that gap is the race.
            let _ = host.reparent_window(bridge, host_window, 0, 0).unwrap();
            let _ = host.map_window(bridge).unwrap();
            host.flush().unwrap();

            assert!(
                wait_for(Duration::from_secs(2), || {
                    host.get_window_attributes(editor).unwrap().reply().unwrap().map_state
                        == MapState::VIEWABLE
                }),
                "the X server should report the editor window viewable"
            );
            Self { host, host_window, bridge, editor, frames, window: Some(window) }
        }

        fn frames(&self) -> u64 {
            self.frames.load(Ordering::Relaxed)
        }

        /// Wait a moment and check baseview has drawn nothing.
        fn assert_stuck(&self) {
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(
                self.frames(),
                0,
                "baseview should be stuck here (the grey-box bug); if it draws, the race no longer \
                 reproduces and the guard may be obsolete"
            );
        }

        /// Resize the editor as a host and AURA do on `set_size`: the host
        /// resizes its bridge window, and AURA resizes the editor window.
        fn resize(&self, width: u16, height: u16) {
            self.host
                .configure_window(
                    self.bridge,
                    &ConfigureWindowAux::new().width(u32::from(width)).height(u32::from(height)),
                )
                .unwrap()
                .check()
                .unwrap();
            self.window
                .as_ref()
                .expect("baseview window")
                .resize(baseview::dpi::PhysicalSize::new(u32::from(width), u32::from(height)))
                .expect("resize the editor window");
        }

        /// The editor window's size, as the X server has it.
        fn editor_size(&self) -> (u16, u16) {
            let geometry = self.host.get_geometry(self.editor).unwrap().reply().unwrap();
            (geometry.width, geometry.height)
        }

        fn spawn_guard(&self) -> x11::Watchdog {
            x11::Watchdog::spawn(self.editor, Arc::clone(&self.frames), 0).expect("guard thread")
        }
    }

    impl Drop for Race {
        fn drop(&mut self) {
            // The editor goes first, as when a host closes the plugin window.
            drop(self.window.take());
            let _ = self.host.destroy_window(self.bridge);
            let _ = self.host.destroy_window(self.host_window);
            let _ = self.host.flush();
        }
    }

    #[test]
    #[ignore = "needs an X server: CI runs it under Xvfb (see README, Linux editor)"]
    fn editor_draws_after_the_host_reparents_and_maps_its_bridge_window() {
        let race = Race::start();
        race.assert_stuck();

        let guard = race.spawn_guard();
        assert!(
            wait_for(Duration::from_secs(5), || race.frames() > 0),
            "the guard should get baseview drawing"
        );
        drop(guard);
    }

    #[test]
    #[ignore = "needs an X server: CI runs it under Xvfb (see README, Linux editor)"]
    fn a_resized_editor_still_gets_its_first_frame_and_keeps_drawing() {
        let race = Race::start();

        // The host sizes the editor while it is stuck, before its first frame
        // (as when a host restores a saved window size on open). A resize
        // changes geometry only, so baseview stays stuck, and the guard still
        // has to get it drawing.
        race.resize(350, 450);
        assert!(
            wait_for(Duration::from_secs(2), || race.editor_size() == (350, 450)),
            "the editor window should take the new size"
        );
        race.assert_stuck();
        let guard = race.spawn_guard();
        assert!(
            wait_for(Duration::from_secs(5), || race.frames() > 0),
            "the guard should get a resized editor drawing"
        );
        drop(guard);

        // Once it draws, the user drags the plugin window bigger: it keeps
        // drawing at the new size, with no guard running.
        race.resize(1400, 1800);
        assert!(
            wait_for(Duration::from_secs(2), || race.editor_size() == (1400, 1800)),
            "the editor window should take the new size"
        );
        let before = race.frames();
        assert!(
            wait_for(Duration::from_secs(2), || race.frames() > before + 5),
            "the editor should keep drawing after a resize"
        );
    }
}
