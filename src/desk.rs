//! Coordinates one strip per display: routes window events, keyboard commands and swipes
//! to the right strip, moves windows between displays, and saves the layout.

use crate::ax::{self, Element};
use crate::controller::{focus_guard_armed, OverlayAction, OverlayEvent, StripController, Win};
use crate::events::WindowEvent;
use crate::geometry::{self, Rect};
use crate::input::Input;
use crate::layout_store::{self, SavedLayout, SavedStrip};
use crate::overlays::Overview;
use crate::prefs::{self, OverviewMode, ScrollModifier};
use crate::shortcuts::{Combo, Command, Preset};
use objc2::MainThreadMarker;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

pub struct Desk {
    pub strips: Vec<StripController>,
    pub is_tiling: bool,
    pub swipe_available: bool,
    pub failed_shortcuts: Vec<Combo>,
    pub hotkeys_suspended: bool,
    saved: SavedLayout,
    pub preset: Preset,
    pub scroll_modifier: ScrollModifier,
    pub scroll_speed: f64,
    pub overview_mode: OverviewMode,
    pub show_border: bool,
    pub dim_inactive: bool,
    dragging: Option<String>,
    wheel_generation: u64,
    save_generation: u64,
    /// Raised on every real display change and when tiling turns on or off; a pending
    /// display-change retry only acts while it still matches.
    display_generation: u64,
    /// While set, a display change is still waiting for this many windows to show up again
    /// (apps can list none to Accessibility right after an unlock).
    pending_expected: Option<usize>,
    /// The saved strips as they were when that display change began. Retries rebuild from
    /// this copy so a partial layout saved meanwhile can't change the order.
    retry_reference: HashMap<String, SavedStrip>,
    /// During a display change: which display (key) each window's strip was on, so a
    /// window parked below or beside its display isn't handed to a neighbour.
    prev_owners: Vec<(Element, String)>,
    /// Test mode only: made-up displays (AX coordinates) that parking must also avoid.
    fake_displays: Vec<Rect>,
    mtm: MainThreadMarker,
    pub last_tick: Instant,
}

impl Desk {
    pub fn new(mtm: MainThreadMarker) -> Desk {
        Desk {
            strips: vec![],
            is_tiling: false,
            swipe_available: false,
            failed_shortcuts: vec![],
            hotkeys_suspended: false,
            saved: layout_store::load(),
            preset: prefs::preset(),
            scroll_modifier: prefs::scroll_modifier(),
            scroll_speed: {
                crate::spring::set_speed(prefs::animation_speed());
                crate::spring::set_animations_on(!prefs::bool("animationsOff"));
                prefs::scroll_speed()
            },
            overview_mode: prefs::overview_mode(),
            show_border: prefs::bool("showFocusBorder"),
            dim_inactive: prefs::bool("dimInactive"),
            dragging: None,
            wheel_generation: 0,
            save_generation: 0,
            display_generation: 0,
            pending_expected: None,
            retry_reference: HashMap::new(),
            prev_owners: Vec::new(),
            fake_displays: Vec::new(),
            mtm,
            last_tick: Instant::now(),
        }
    }

    pub fn gap(&self) -> f64 {
        self.saved.gap
    }

    pub fn tiling_was_on(&self) -> bool {
        self.saved.tiling
    }

    // MARK: Tiling on / off

    pub fn start_tiling(&mut self) {
        if self.is_tiling {
            return;
        }
        self.is_tiling = true;
        self.display_generation += 1;
        crate::events::start(|e| crate::with_desk(move |d| d.handle(e)));
        self.build_strips();
        self.rescan_all();
        crate::input::set_scroll_flags(self.scroll_modifier.flags());
        self.swipe_available = !crate::test_mode::is_on() && crate::input::start_scroll_tap();
        crate::input::set_scroll_enabled(true);
        self.install_hotkeys();
        self.saved.tiling = true;
        self.save_now();
    }

    /// Stops tiling. `remember` keeps "tiling on" in the saved layout (used on quit).
    pub fn stop_tiling(&mut self, remember: bool) {
        if !self.is_tiling {
            return;
        }
        self.save_now(); // snapshot before strips are emptied
        self.is_tiling = false;
        self.end_display_retries();
        crate::input::set_scroll_enabled(false);
        crate::input::uninstall();
        self.failed_shortcuts.clear();
        crate::events::stop();
        for s in &mut self.strips {
            s.stop();
        }
        self.strips.clear();
        // Nothing moves windows while tiling is off; quit apps would leave threads behind.
        crate::with_mover(|m| m.forget_all());
        self.saved.tiling = remember;
        layout_store::save(&self.saved);
    }

    pub fn set_gap(&mut self, gap: f64) {
        self.saved.gap = gap;
        for s in &mut self.strips {
            s.set_gap(gap);
        }
        self.schedule_save();
    }

    // MARK: Strips per display

    fn overlay_action() -> OverlayAction {
        Rc::new(|key: &str, e: OverlayEvent| {
            let key = key.to_string();
            crate::with_desk(move |d| {
                if let Some(s) = d.strips.iter_mut().find(|s| s.key() == key) {
                    match e {
                        OverlayEvent::Select { column, row } => s.select(column, row),
                        OverlayEvent::Tab { column, index } => s.select_tab(column, index),
                    }
                }
            })
        })
    }

    pub fn build_strips(&mut self) {
        let ph = geometry::primary_height(self.mtm);
        let displays = geometry::displays(self.mtm);
        let action = Self::overlay_action();
        let r = |r: &Rect| format!("({}, {}, {} × {})", r.x, r.y, r.w, r.h);
        for d in &displays {
            crate::log::write(&format!("display {}: full {}, usable {}", d.name, r(&d.full), r(&d.usable)));
        }
        self.strips = displays
            .iter()
            .map(|d| {
                let key = d.key.clone();
                let a = action.clone();
                let overview = Overview::new(self.mtm, Rc::new(move |column, row| a(&key, OverlayEvent::Select { column, row })));
                overview.mode.set(self.overview_mode);
                let mut s = StripController::new(d.clone(), self.saved.gap, ph, action.clone(), overview);
                s.show_border = self.show_border;
                s.dim_inactive = self.dim_inactive;
                // Parked columns must not land on another display.
                s.set_other_displays(displays.iter().filter(|o| o.key != d.key).map(|o| o.full).chain(self.fake_displays.iter().copied()).collect());
                s
            })
            .collect();
    }

    /// Test mode: pretend these displays exist too (parking avoids them), then re-place
    /// every window. An empty list removes them.
    pub fn set_fake_displays(&mut self, fakes: Vec<Rect>) {
        self.fake_displays = fakes;
        let all: Vec<(String, Rect)> = self.strips.iter().map(|s| (s.display.key.clone(), s.display.full)).collect();
        for s in &mut self.strips {
            let others = all.iter().filter(|(k, _)| *k != s.display.key).map(|(_, r)| *r).chain(self.fake_displays.iter().copied()).collect();
            s.set_other_displays(others);
            s.reapply();
        }
        crate::ensure_clock();
    }

    /// Every tileable window, with its pid and frame.
    pub fn tileable_windows() -> Vec<(Element, i32, Rect)> {
        let mut out = vec![];
        for app in crate::apps::managed() {
            let pid = app.processIdentifier();
            let app_el = Element::application(pid);
            app_el.set_timeout(0.5);
            for el in app_el.windows() {
                if !el.is_tileable() {
                    continue;
                }
                if let Some(f) = el.frame() {
                    out.push((el, pid, f));
                }
            }
        }
        out
    }

    /// Finds every tileable window and hands each strip the ones on its display. Windows
    /// already in a strip stay there (even while parked partly off screen).
    pub fn rescan_all(&mut self) {
        if !self.is_tiling {
            return;
        }
        self.assign_and_rebuild(Self::tileable_windows(), false);
    }

    /// Hands each strip its share of `live` and rebuilds it. Empty strips follow the saved
    /// layout: `retry_reference` during a display-change retry, else the current one.
    fn assign_and_rebuild(&mut self, live: Vec<(Element, i32, Rect)>, from_retry_reference: bool) {
        let mut assigned: Vec<Vec<(Element, i32, Rect)>> = vec![vec![]; self.strips.len()];
        for (el, pid, frame) in live {
            let was_on = self.prev_owners.iter().find(|(e, _)| *e == el).and_then(|(_, key)| self.strips.iter().position(|s| s.key() == key));
            let owner = self.strips.iter().position(|s| s.contains(&el)).or(was_on).or_else(|| self.nearest(&frame));
            if let Some(i) = owner {
                assigned[i].push((el, pid, frame));
            }
        }
        let references = if from_retry_reference { &self.retry_reference } else { &self.saved.strips };
        for (s, live) in self.strips.iter_mut().zip(assigned) {
            s.rebuild(live, references.get(s.key()));
        }
    }

    fn held_windows(&self) -> usize {
        self.strips.iter().map(|s| s.window_count()).sum()
    }

    /// The strip whose display contains the rect's centre, else the closest display.
    fn nearest(&self, frame: &Rect) -> Option<usize> {
        let (cx, cy) = (frame.mid_x(), frame.mid_y());
        let dist = |r: &Rect| {
            let dx = (r.x - cx).max(0.0).max(cx - r.max_x());
            let dy = (r.y - cy).max(0.0).max(cy - r.max_y());
            dx * dx + dy * dy
        };
        (0..self.strips.len()).min_by(|&a, &b| dist(&self.strips[a].display.full).total_cmp(&dist(&self.strips[b].display.full)))
    }

    /// Displays came or went: rebuild from the just-saved layout.
    pub fn screens_changed(&mut self) {
        if !self.is_tiling {
            return;
        }
        // Waking, unlocking or a display sleeping often reports a change that leaves the
        // displays exactly as they were. Rebuilding then would pile every window up and
        // re-sort them (some may still be hidden from Accessibility right after unlock);
        // just put them back in place.
        let now = geometry::displays(self.mtm);
        let same = now.len() == self.strips.len()
            && now.iter().zip(&self.strips).all(|(d, s)| d.key == s.display.key && d.full == s.display.full && d.usable == s.display.usable);
        if same {
            crate::log::write("displays unchanged; putting windows back in place");
            for s in &mut self.strips {
                s.reapply();
            }
            return;
        }
        // Right after an unlock apps may list few or no windows yet, and windows that come
        // back fire no "created" event; remember how many there were so retries can tell.
        // A second change mid-retry keeps the higher count and the layout copy from the first.
        let expected = self.held_windows().max(self.pending_expected.unwrap_or(0));
        let first = self.pending_expected.is_none();
        self.display_generation += 1;
        // On a first change the strips are still complete: save them, then copy that layout
        // and only then guard saves. Mid-retry the guard is already on and the copy is kept.
        self.save_now();
        if first {
            self.retry_reference = self.saved.strips.clone();
        }
        self.pending_expected = Some(expected);
        // Remember where each held window lives (keeping older entries for windows a
        // mid-retry strip doesn't hold yet).
        let mut owners: Vec<(Element, String)> = self.strips.iter().flat_map(|s| s.elements().map(|e| (e.clone(), s.key().to_string()))).collect();
        for (e, key) in std::mem::take(&mut self.prev_owners) {
            if !owners.iter().any(|(o, _)| *o == e) {
                owners.push((e, key));
            }
        }
        self.prev_owners = owners;
        for s in &mut self.strips {
            s.stop();
        }
        self.build_strips();
        self.assign_and_rebuild(Self::tileable_windows(), true);
        let found = self.held_windows();
        crate::log::write(&format!("display change: found {found} of {expected} windows (attempt 0, at the change)"));
        match display_retry_delay(0) {
            Some(delay) if found < expected => Self::schedule_display_retry(self.display_generation, 0, delay),
            _ => self.end_display_retries(),
        }
    }

    fn schedule_display_retry(generation: u64, attempt: u32, delay: f64) {
        crate::later(delay, move |d| d.display_retry(generation, attempt));
    }

    fn display_retry(&mut self, generation: u64, attempt: u32) {
        let Some(expected) = self.pending_expected else { return };
        let same_generation = generation == self.display_generation;
        let locked = crate::screen_locked();
        let held = self.held_windows();
        let scanning = same_generation && self.is_tiling && !locked && held < expected;
        let live = if scanning { Self::tileable_windows() } else { vec![] };
        let covers_held = self.strips.iter().all(|s| s.held_all_in(&live));
        match retry_step(attempt, same_generation, self.is_tiling, locked, live.len(), held, covers_held, expected) {
            RetryStep::Stop => {
                // A newer change or tiling turning off owns the cycle now; leave it alone.
                if same_generation && self.is_tiling {
                    crate::log::write(&format!("display change: done at {held} of {expected} windows (attempt {attempt})"));
                    self.end_display_retries();
                }
            }
            RetryStep::Wait(delay) => Self::schedule_display_retry(generation, attempt, delay),
            RetryStep::Retry(delay) => {
                let note = if covers_held { "" } else { ", missing some held windows" };
                crate::log::write(&format!("display change: found {} of {expected} windows (attempt {attempt}{note}); trying again", live.len()));
                Self::schedule_display_retry(generation, attempt + 1, delay);
            }
            RetryStep::Rebuild => {
                for s in &mut self.strips {
                    s.reset();
                }
                self.assign_and_rebuild(live, true);
                let found = self.held_windows();
                crate::log::write(&format!("display change: found {found} of {expected} windows (attempt {attempt}); rebuilt"));
                match display_retry_delay(attempt + 1) {
                    Some(delay) if found < expected => Self::schedule_display_retry(generation, attempt + 1, delay),
                    _ => self.end_display_retries(),
                }
            }
        }
    }

    fn end_display_retries(&mut self) {
        self.pending_expected = None;
        self.retry_reference.clear();
        self.prev_owners.clear();
    }

    /// The strip holding the focused window; else the one under the pointer.
    fn active_strip(&self) -> Option<usize> {
        if let Some(el) = Element::system_focused_window() {
            if let Some(i) = self.strips.iter().position(|s| s.contains(&el)) {
                return Some(i);
            }
        }
        self.strip_at(crate::mouse_location_ax(self.mtm))
    }

    fn strip_at(&self, (x, y): (f64, f64)) -> Option<usize> {
        self.strips.iter().position(|s| s.display.full.contains_point(x, y)).or(if self.strips.is_empty() { None } else { Some(0) })
    }

    fn by_position(&self) -> Vec<usize> {
        let mut v: Vec<usize> = (0..self.strips.len()).collect();
        v.sort_by(|&a, &b| self.strips[a].display.full.x.total_cmp(&self.strips[b].display.full.x));
        v
    }

    fn focus_display(&mut self, delta: isize) {
        let order = self.by_position();
        let Some(cur) = self.active_strip() else { return };
        let Some(i) = order.iter().position(|&s| s == cur) else { return };
        if let Some(&t) = order.get((i as isize + delta) as usize) {
            self.strips[t].activate();
        }
    }

    fn move_window_to_display(&mut self, delta: isize) {
        let order = self.by_position();
        let Some(cur) = self.active_strip() else { return };
        let Some(i) = order.iter().position(|&s| s == cur) else { return };
        let Some(&t) = order.get((i as isize + delta) as usize) else {
            crate::controller::beep();
            return;
        };
        if let Some(w) = self.strips[cur].take_focused_window() {
            self.strips[t].receive(w);
        }
    }

    // MARK: Events

    pub fn handle(&mut self, e: WindowEvent) {
        if !self.is_tiling {
            return;
        }
        match e {
            WindowEvent::Created(el, pid) | WindowEvent::Restored(el, pid) => self.adopt(el, pid, 4),
            WindowEvent::Destroyed(el) | WindowEvent::Minimized(el) => {
                for s in &mut self.strips {
                    if s.remove(&el) {
                        break;
                    }
                }
            }
            WindowEvent::Resized(el) => {
                // While locked (and with displays asleep) macOS resizes windows on its own;
                // following that would undo the layout. The unlock puts everything back.
                if crate::screen_locked() {
                    return;
                }
                if let Some(s) = self.strips.iter_mut().find(|s| s.contains(&el)) {
                    s.window_resized(&el);
                }
            }
            WindowEvent::FocusChanged { pid, window } => self.follow_focus(pid, window, 4),
            WindowEvent::AppQuit(pid) => {
                crate::with_mover(|m| m.forget(pid));
                for s in &mut self.strips {
                    s.remove_app(pid);
                }
            }
        }
    }

    /// Something outside Reel brought a window forward (Spotlight, Dock, ⌘Tab, Mission
    /// Control, a click...). The system-wide focused window can still name the previous app
    /// right after an activation, so ask the activated app itself, and retry briefly.
    fn follow_focus(&mut self, pid: i32, window: Option<Element>, attempts: u32) {
        // Activation notices arrive for every app, including ones Reel must leave alone
        // (menu-bar apps, the test host, everything except the test host in test mode).
        if focus_guard_armed() || !crate::apps::manages_pid(pid) {
            return;
        }
        let app = Element::application(pid);
        let named_window = window.is_some();
        let el = window.or_else(|| app.element(ax::FOCUSED_WINDOW)).or_else(|| app.element(ax::MAIN_WINDOW));
        if let Some(el) = &el {
            if let Some(i) = self.strips.iter().position(|s| s.contains(el)) {
                // Switching to a window brings them back from "show desktop". Clicking the
                // desktop itself only activates Finder, which mustn't count.
                if named_window || crate::apps::info(pid).bundle_id.as_deref() != Some("com.apple.finder") {
                    self.bring_back_from_desktop();
                }
                self.strips[i].follow_system_focus(el);
                return;
            }
        }
        if attempts > 0 {
            crate::later(0.08, move |d| d.follow_focus(pid, None, attempts - 1));
        } else if let Some(el) = el {
            // A window we never saw created: adopt it now that the user is using it.
            self.adopt(el, pid, 0);
        }
    }

    /// New windows can arrive before their subrole/frame is readable; retry briefly.
    fn adopt(&mut self, el: Element, pid: i32, attempts: u32) {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        self.adopt_until(el, pid, attempts, deadline);
    }

    /// An app busy opening its window (Device Hub booting a simulator) is in Reel's back-off,
    /// so every read fails at once and the short retries ran out before it answered, leaving
    /// the window untiled. While it's busy, keep waiting without spending attempts.
    fn adopt_until(&mut self, el: Element, pid: i32, attempts: u32, deadline: Instant) {
        if self.strips.iter().any(|s| s.contains(&el)) || !crate::apps::manages_pid(pid) {
            return;
        }
        let frame = if el.is_tileable() { el.frame() } else { None };
        let Some(frame) = frame else {
            if ax::app_unresponsive(pid) && Instant::now() < deadline && !el.is_gone() {
                crate::later(0.5, move |d| d.adopt_until(el, pid, attempts, deadline));
            } else if attempts > 0 {
                crate::later(0.12, move |d| d.adopt_until(el, pid, attempts - 1, deadline));
            }
            return;
        };
        if let Some(i) = self.nearest(&frame) {
            self.strips[i].receive(Win::new(el, pid));
        }
    }

    // MARK: Input

    pub fn input(&mut self, i: Input) {
        match i {
            Input::Shortcut(c) => {
                crate::log::write(&format!("key {} ({})", self.bindings().get(&c).map(|k| k.glyphs()).unwrap_or_default(), c.raw()));
                crate::close_menu();
                self.perform(c);
            }
            Input::MinimizeSafari => crate::apps::minimize_front_window("com.apple.Safari"),
            Input::ScrollBegin { x, y } => self.begin_drag(x, y),
            Input::ScrollDelta(dx) => self.drag(dx),
            Input::ScrollEnd(v) => self.end_drag(v),
            Input::WheelDelta { x, y, delta } => {
                if self.dragging.is_none() {
                    self.begin_drag(x, y);
                }
                self.drag(delta);
                self.wheel_generation += 1;
                let generation = self.wheel_generation;
                crate::later(0.18, move |d| {
                    if d.wheel_generation == generation {
                        d.end_drag(0.0);
                    }
                });
            }
        }
    }

    fn begin_drag(&mut self, x: f64, y: f64) {
        let Some(i) = self.strips.iter().position(|s| s.display.full.contains_point(x, y)) else { return };
        if self.strips[i].strip.columns.is_empty() {
            return;
        }
        self.strips[i].begin_drag();
        self.dragging = Some(self.strips[i].key().to_string());
        crate::ensure_clock();
    }

    fn drag(&mut self, dx: f64) {
        let speed = self.scroll_speed;
        if let Some(s) = self.dragging_strip() {
            s.drag(dx * speed);
            crate::ensure_clock();
        }
    }

    fn end_drag(&mut self, v: f64) {
        let speed = self.scroll_speed;
        if let Some(s) = self.dragging_strip() {
            s.end_drag(v * speed);
        }
        self.dragging = None;
        crate::ensure_clock();
    }

    fn dragging_strip(&mut self) -> Option<&mut StripController> {
        let key = self.dragging.clone()?;
        self.strips.iter_mut().find(|s| s.key() == key)
    }

    pub fn perform(&mut self, c: Command) {
        match c {
            Command::FocusDisplayLeft => return self.focus_display(-1),
            Command::FocusDisplayRight => return self.focus_display(1),
            Command::SendToDisplayLeft => return self.move_window_to_display(-1),
            Command::SendToDisplayRight => return self.move_window_to_display(1),
            _ => {}
        }
        if !self.is_tiling {
            return crate::log::write("  ignored: tiling is off");
        }
        if c == Command::ShowDesktop {
            return self.toggle_desktop();
        }
        // Any other command brings the windows back first.
        self.bring_back_from_desktop();
        let Some(i) = self.active_strip() else { return crate::log::write("  ignored: no strip") };
        let s = &mut self.strips[i];
        use Command::*;
        match c {
            FocusLeft => s.focus_column(-1),
            FocusRight => s.focus_column(1),
            FocusUp => s.focus_in_stack(-1),
            FocusDown => s.focus_in_stack(1),
            MoveLeft => s.move_column(-1),
            MoveRight => s.move_column(1),
            MoveUp => s.move_in_stack(-1),
            MoveDown => s.move_in_stack(1),
            StackLeft => s.stack(-1),
            StackRight => s.stack(1),
            PopOutLeft => s.expel(-1),
            PopOutRight => s.expel(1),
            ToggleTabbed => s.toggle_tabbed(),
            UnstackAll => s.unstack_all(),
            WidthNext => s.cycle_width(true),
            WidthPrevious => s.cycle_width(false),
            Narrower => s.adjust_width(-1),
            Wider => s.adjust_width(1),
            FullWidth => s.toggle_full_width(),
            Center => s.center(),
            LastColumn => s.focus_last_column(),
            _ => {
                if let Some(n) = c.column_number() {
                    s.focus_column_at(n - 1);
                }
            }
        }
        s.log_focus();
        crate::ensure_clock();
    }

    /// Show desktop: every strip's windows part to the screen edges; again brings them back.
    pub fn toggle_desktop(&mut self) {
        let show = !self.strips.iter().any(|s| s.desktop_shown());
        for s in &mut self.strips {
            s.set_desktop(show);
        }
        crate::ensure_clock();
    }

    pub fn desktop_shown(&self) -> bool {
        self.strips.iter().any(|s| s.desktop_shown())
    }

    fn bring_back_from_desktop(&mut self) {
        if self.desktop_shown() {
            for s in &mut self.strips {
                s.set_desktop(false);
            }
            crate::ensure_clock();
        }
    }

    pub fn unstack_all(&mut self) {
        for s in &mut self.strips {
            s.unstack_all();
        }
        crate::ensure_clock();
    }

    // MARK: Animation

    pub fn any_animating(&self) -> bool {
        self.strips.iter().any(|s| s.animating)
    }

    pub fn tick(&mut self) -> bool {
        let now = Instant::now();
        // Cap dt so a stall doesn't make springs jump.
        let dt = now.duration_since(self.last_tick).as_secs_f64().min(1.0 / 30.0);
        self.last_tick = now;
        let mut any = false;
        for s in &mut self.strips {
            if s.animating {
                any |= s.tick(dt);
            }
        }
        any
    }

    // MARK: Shortcuts

    pub fn bindings(&self) -> HashMap<Command, Combo> {
        match self.preset {
            Preset::Custom => prefs::custom_bindings().unwrap_or_else(|| Preset::Shift.bindings()),
            p => p.bindings(),
        }
    }

    pub fn set_preset(&mut self, p: Preset) {
        // First time customizing: start from whatever was active, not from nothing.
        if p == Preset::Custom && prefs::custom_bindings().is_none() {
            prefs::set_custom_bindings(Some(&self.bindings()));
        }
        self.preset = p;
        prefs::set_preset(p);
        self.reinstall_hotkeys();
    }

    /// Sets (or clears) a custom binding. A combo can only do one thing: any other command
    /// using it loses it, and that command is returned so the UI can say so.
    pub fn set_custom_binding(&mut self, c: Command, combo: Option<Combo>) -> Option<Command> {
        let mut map = if self.preset == Preset::Custom { prefs::custom_bindings().unwrap_or_else(|| self.bindings()) } else { self.bindings() };
        let mut displaced = None;
        if let Some(k) = combo {
            if let Some((&other, _)) = map.iter().find(|(o, v)| **o != c && **v == k) {
                map.remove(&other);
                displaced = Some(other);
            }
            map.insert(c, k);
        } else {
            map.remove(&c);
        }
        prefs::set_custom_bindings(Some(&map));
        self.preset = Preset::Custom;
        prefs::set_preset(Preset::Custom);
        self.reinstall_hotkeys();
        displaced
    }

    pub fn reset_custom_bindings(&mut self, to: Preset) {
        prefs::set_custom_bindings(Some(&to.bindings()));
        self.reinstall_hotkeys();
    }

    pub fn set_hotkeys_suspended(&mut self, on: bool) {
        self.hotkeys_suspended = on;
        self.reinstall_hotkeys();
    }

    fn reinstall_hotkeys(&mut self) {
        if self.is_tiling && !self.hotkeys_suspended {
            self.install_hotkeys();
        } else {
            crate::input::uninstall();
            self.failed_shortcuts.clear();
        }
    }

    /// Registers the active keymap (only while tiling, so keys like ⇧← keep their normal
    /// meaning the rest of the time).
    fn install_hotkeys(&mut self) {
        if crate::test_mode::is_on() || self.hotkeys_suspended {
            return;
        }
        self.failed_shortcuts = crate::input::install(&self.bindings());
        crate::log::write(&if self.failed_shortcuts.is_empty() {
            format!("all shortcuts registered ({})", self.preset.label())
        } else {
            format!("shortcuts NOT registered: {}", self.failed_shortcuts.iter().map(Combo::glyphs).collect::<Vec<_>>().join(" "))
        });
    }

    // MARK: Settings

    pub fn set_scroll_modifier(&mut self, m: ScrollModifier) {
        self.scroll_modifier = m;
        prefs::set_string("scrollModifier", m.raw());
        crate::input::set_scroll_flags(m.flags());
    }

    pub fn set_scroll_speed(&mut self, v: f64) {
        self.scroll_speed = v;
        prefs::set_double("scrollSpeed", v);
    }

    /// Animations on or off. Off: windows jump straight to their places.
    pub fn set_animations_on(&mut self, on: bool) {
        crate::spring::set_animations_on(on);
        prefs::set_bool("animationsOff", !on);
    }

    /// How fast windows glide (1 = the web demo's feel). Applies to moves in progress too.
    pub fn set_animation_speed(&mut self, v: f64) {
        crate::spring::set_speed(v);
        prefs::set_double("animationSpeed", crate::spring::speed());
    }

    pub fn set_overview_mode(&mut self, m: OverviewMode) {
        self.overview_mode = m;
        prefs::set_string("overviewMode", m.raw());
        for s in &self.strips {
            s.overview.mode.set(m);
            s.overview.apply_mode();
        }
    }

    pub fn set_decor(&mut self, border: bool, dim: bool) {
        self.show_border = border;
        self.dim_inactive = dim;
        prefs::set_bool("showFocusBorder", border);
        prefs::set_bool("dimInactive", dim);
        for s in &mut self.strips {
            s.show_border = border;
            s.dim_inactive = dim;
            s.clear_decor();
            s.commit(false, false);
        }
    }

    // MARK: Saving

    pub fn schedule_save(&mut self) {
        self.save_generation += 1;
        let generation = self.save_generation;
        crate::later(1.0, move |d| {
            if d.save_generation == generation {
                d.save_now();
            }
        });
    }

    /// Writes the current strips. Layouts for displays that aren't connected are kept.
    pub fn save_now(&mut self) {
        if !self.is_tiling {
            return;
        }
        for s in &self.strips {
            // While a display change is still short of windows, don't let a partial strip
            // replace a fuller saved layout (quitting or turning tiling off mid-retry).
            let saved = self.saved.strips.get(s.key()).map_or(0, saved_window_count);
            if !keep_saved_or_write(self.pending_expected.is_some(), s.window_count(), saved) {
                continue;
            }
            self.saved.strips.insert(s.key().to_string(), s.snapshot());
        }
        layout_store::save(&self.saved);
    }

    // MARK: Recovery

    /// Moves every window that is (almost) entirely off screen back into view: windows a
    /// previous Reel left parked at the edges if it was force-quit. Returns how many moved.
    pub fn rescue_offscreen_windows(&self) -> usize {
        let displays = geometry::displays(self.mtm);
        let Some(home) = displays.first().map(|d| d.usable) else { return 0 };
        let mut moved = 0;
        for app in crate::apps::managed() {
            let app_el = Element::application(app.processIdentifier());
            app_el.set_timeout(0.5);
            for el in app_el.windows() {
                if el.subrole().as_deref() != Some(ax::STANDARD_WINDOW) || el.is_minimized() {
                    continue;
                }
                let Some(f) = el.frame() else { continue };
                let shown = displays.iter().map(|d| d.usable.overlap_area(&f)).fold(0.0, f64::max);
                if shown >= 100.0 * 100.0 {
                    continue;
                }
                let step = (moved % 8) as f64 * 28.0;
                el.set_position(home.x + 60.0 + step, home.y + 40.0 + step);
                moved += 1;
            }
        }
        crate::log::write(&format!("rescued {moved} off-screen window(s)"));
        moved
    }
}

/// Whether `save_now` may write a strip holding `held` windows over a saved layout of
/// `saved` windows: always, unless a display-change retry is pending and the strip is short.
fn keep_saved_or_write(retry_pending: bool, held: usize, saved: usize) -> bool {
    !retry_pending || held >= saved
}

fn saved_window_count(s: &SavedStrip) -> usize {
    s.columns.iter().map(|c| c.windows.len()).sum()
}

/// Delays before each display-change retry: about 15 s in all.
fn display_retry_delay(attempt: u32) -> Option<f64> {
    [1.0, 2.0, 4.0, 8.0].get(attempt as usize).copied()
}

#[derive(Debug, PartialEq)]
enum RetryStep {
    /// The cycle is over (count reached, last attempt, or no longer ours).
    Stop,
    /// Screen locked: Accessibility sees no windows. Check again without using an attempt.
    Wait(f64),
    /// The scan found more windows than the strips hold, including all of those: rebuild
    /// from the saved layout.
    Rebuild,
    /// No better scan yet: try the next attempt after this delay.
    Retry(f64),
}

/// What a display-change retry should do. Strips are only rebuilt from a scan that is
/// bigger than what they hold and includes every held window (a busy app's windows are
/// missing from scans while Reel backs off), so a bad scan never drops windows.
#[allow(clippy::too_many_arguments)]
fn retry_step(attempt: u32, same_generation: bool, tiling: bool, locked: bool, found_now: usize, held_now: usize, covers_held: bool, expected: usize) -> RetryStep {
    if !same_generation || !tiling || held_now >= expected {
        return RetryStep::Stop;
    }
    if locked {
        return RetryStep::Wait(2.0);
    }
    if found_now > held_now && covers_held {
        return RetryStep::Rebuild;
    }
    match display_retry_delay(attempt + 1) {
        Some(delay) => RetryStep::Retry(delay),
        None => RetryStep::Stop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_and_stop_after_four() {
        let delays: Vec<f64> = (0..6).map_while(display_retry_delay).collect();
        assert_eq!(delays, vec![1.0, 2.0, 4.0, 8.0]);
        assert!(delays.iter().sum::<f64>() <= 15.0);
    }

    #[test]
    fn stops_when_no_longer_ours_or_done() {
        assert_eq!(retry_step(0, false, true, false, 9, 0, true, 9), RetryStep::Stop);
        assert_eq!(retry_step(0, true, false, false, 9, 0, true, 9), RetryStep::Stop);
        assert_eq!(retry_step(0, true, true, false, 9, 9, true, 9), RetryStep::Stop);
        assert_eq!(retry_step(0, true, true, false, 0, 10, true, 9), RetryStep::Stop);
    }

    #[test]
    fn waits_while_locked() {
        assert_eq!(retry_step(2, true, true, true, 0, 3, true, 9), RetryStep::Wait(2.0));
    }

    #[test]
    fn rebuilds_only_on_a_better_scan() {
        assert_eq!(retry_step(0, true, true, false, 5, 3, true, 9), RetryStep::Rebuild);
        assert_eq!(retry_step(0, true, true, false, 3, 3, true, 9), RetryStep::Retry(2.0));
        assert_eq!(retry_step(0, true, true, false, 0, 3, true, 9), RetryStep::Retry(2.0));
    }

    #[test]
    fn gives_up_after_the_last_attempt() {
        assert_eq!(retry_step(2, true, true, false, 0, 0, true, 9), RetryStep::Retry(8.0));
        assert_eq!(retry_step(3, true, true, false, 0, 0, true, 9), RetryStep::Stop);
        // A better scan on the last attempt still rebuilds.
        assert_eq!(retry_step(3, true, true, false, 9, 0, true, 9), RetryStep::Rebuild);
    }

    #[test]
    fn never_rebuilds_from_a_scan_missing_held_windows() {
        // Bigger scan, but a busy app's held windows are missing: wait for a full one.
        assert_eq!(retry_step(0, true, true, false, 5, 3, false, 9), RetryStep::Retry(2.0));
        assert_eq!(retry_step(3, true, true, false, 5, 3, false, 9), RetryStep::Stop);
    }

    #[test]
    fn saves_shrink_a_layout_only_when_no_retry_is_pending() {
        assert!(keep_saved_or_write(false, 2, 9));
        assert!(!keep_saved_or_write(true, 2, 9));
        assert!(keep_saved_or_write(true, 9, 9));
        assert!(keep_saved_or_write(true, 10, 9));
    }
}
