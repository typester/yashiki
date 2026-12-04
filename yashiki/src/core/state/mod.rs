use std::collections::{HashMap, HashSet};
use std::time::Instant;

use super::{Config, Display, Rect, RulesEngine, Tag, Window, WindowId};
use crate::effect::Effect;
use crate::event::Event;
use crate::macos::DisplayId;
use crate::platform::WindowSystem;
use yashiki_ipc::{
    Direction, OutputDirection, OutputSpecifier, RuleAction, RuleMatcher, WindowRule,
};

/// Information about a window that was ignored by rule, tracked for re-evaluation.
#[derive(Debug, Clone)]
pub struct IgnoredWindowInfo {
    pub pid: i32,
    /// When this window was added to the ignored list.
    /// Used to protect managed windows during app transitions (e.g., native fullscreen).
    pub added_at: Instant,
    /// Window frame from CGWindowList.
    pub frame: Rect,
    /// Display ID where this window is located.
    pub display_id: DisplayId,
    /// Window layer level. Non-zero level windows (system dialogs, etc.) are not included
    /// in AXWindows attribute, so window_exists_in_ax check is skipped for them.
    pub window_level: i32,
}

/// Result of find_window_at_point.
#[derive(Debug, Clone, Copy)]
pub enum WindowAtPoint {
    Managed { window_id: WindowId, pid: i32 },
}

mod display;
mod focus;
mod layout;
mod rules;
mod sync;
mod tags;

use display::*;
use focus::*;
use layout::*;
use rules::*;
use sync::*;
use tags::*;

/// Result of handling display configuration changes
#[derive(Debug, Default)]
pub struct DisplayChangeResult {
    pub window_moves: Vec<WindowMove>,
    pub displays_to_retile: Vec<DisplayId>,
    pub added: Vec<Display>,
    pub removed: Vec<DisplayId>,
    pub new_window_ids: Vec<WindowId>,
}

/// Result of focus_output operation
#[derive(Debug, Clone, PartialEq)]
pub enum FocusOutputResult {
    Window { window_id: WindowId, pid: i32 },
    EmptyDisplay { display_id: DisplayId },
}

/// Result of send_to_output operation
#[derive(Debug)]
pub struct SendToOutputResult {
    pub source_display_id: DisplayId,
    pub target_display_id: DisplayId,
    pub window_moves: Vec<WindowMove>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowMove {
    pub window_id: WindowId,
    pub pid: i32,
    pub old_x: i32,
    pub old_y: i32,
    pub new_x: i32,
    pub new_y: i32,
}

#[derive(Debug, Clone)]
pub struct TrackedProcess {
    pub pid: u32,
    pub _command: String,
}

/// Tracks intentional focus operations to suppress spurious macOS focus changes.
/// When we intentionally focus a window, macOS may trigger unwanted focus changes
/// to other windows of the same app. This struct helps detect and suppress those.
#[derive(Debug, Clone)]
pub struct FocusIntent {
    pub window_id: WindowId,
    pub pid: i32,
    pub display_id: DisplayId,
    pub timestamp: Instant,
}

impl FocusIntent {
    /// Duration to suppress re-hide and external focus changes for the same app
    pub const SUPPRESSION_DURATION_MS: u128 = 200;
    /// Duration to suppress cross-display tag switches (longer, since cross-display
    /// focus redirect within this window is almost certainly spurious macOS behavior)
    pub const CROSS_DISPLAY_SUPPRESSION_DURATION_MS: u128 = 1000;

    pub fn new(window_id: WindowId, pid: i32, display_id: DisplayId) -> Self {
        Self {
            window_id,
            pid,
            display_id,
            timestamp: Instant::now(),
        }
    }

    /// Check if this intent is still active (within suppression window)
    pub fn is_active(&self) -> bool {
        self.timestamp.elapsed().as_millis() < Self::SUPPRESSION_DURATION_MS
    }

    /// Check if this intent is still active for cross-display suppression (longer window)
    pub fn is_active_for_cross_display(&self) -> bool {
        self.timestamp.elapsed().as_millis() < Self::CROSS_DISPLAY_SUPPRESSION_DURATION_MS
    }

    /// Check if a given pid matches this intent and is still active
    pub fn should_suppress_for_pid(&self, pid: i32) -> bool {
        self.pid == pid && self.is_active()
    }
}

/// State for auto-raise (focus follows mouse) feature.
/// Tracks which window the cursor is hovering over and when hover started.
#[derive(Debug, Clone, Default)]
pub struct AutoRaiseState {
    pub last_hovered: Option<WindowId>,
    pub hover_start: Option<Instant>,
    /// Display being hovered when no managed window is under cursor.
    pub last_hovered_display: Option<DisplayId>,
    pub display_hover_start: Option<Instant>,
}

/// Duration during which a programmatically-set window frame is trusted over
/// CGWindowList sync data. macOS's AX API moves are asynchronous, so the
/// observer's `AXWindowMoved` event can fire before the move has actually
/// taken effect, leaving CGWindowList returning the stale pre-move position.
/// Within this window, sync skips frame overwrites for the affected windows.
const FRAME_WRITE_SUPPRESS_MS: u128 = 500;

pub struct State {
    pub windows: HashMap<WindowId, Window>,
    pub displays: HashMap<DisplayId, Display>,
    pub focused: Option<WindowId>,
    pub focused_display: DisplayId,
    pub(crate) default_tag: Tag,
    pub default_layout: String,
    pub tag_layouts: HashMap<u8, String>,
    pub rules_engine: RulesEngine,
    pub tracked_processes: Vec<TrackedProcess>,
    pub config: Config,
    /// Windows that were ignored by rule, tracked for re-evaluation when attributes change.
    pub ignored_windows: HashMap<WindowId, IgnoredWindowInfo>,
    /// Saved visible_tags for disconnected displays, restored on reconnection.
    pub saved_display_tags: HashMap<DisplayId, Tag>,
    /// Tracks the last intentional focus operation to suppress spurious macOS focus changes.
    pub focus_intent: Option<FocusIntent>,
    /// State for auto-raise (focus follows mouse) feature.
    pub auto_raise_state: AutoRaiseState,
    /// Cached window z-order from CGWindowList (front-to-back).
    /// Updated on every sync operation. Contains both managed and ignored window IDs.
    pub window_z_order: Vec<WindowId>,
    /// Windows whose frames were programmatically set recently. Used to
    /// suppress sync's CGWindowList-based frame overwrite during the macOS AX
    /// catch-up window. See [`FRAME_WRITE_SUPPRESS_MS`].
    pub recent_frame_writes: HashMap<WindowId, Instant>,
    /// Displays currently showing a native fullscreen Space. yashiki leaves them alone.
    pub fullscreen_space_displays: HashSet<DisplayId>,
}

/// Displays that started or stopped showing a native fullscreen Space since the last update.
#[derive(Debug, PartialEq)]
pub struct SpaceTransitions {
    pub entered: Vec<DisplayId>,
    pub returned: Vec<DisplayId>,
}

impl State {
    pub fn new() -> Self {
        Self {
            windows: HashMap::new(),
            displays: HashMap::new(),
            focused: None,
            focused_display: 0,
            default_tag: Tag::new(1),
            default_layout: "tatami".to_string(),
            tag_layouts: HashMap::new(),
            rules_engine: RulesEngine::new(),
            tracked_processes: Vec::new(),
            config: Config::new(),
            ignored_windows: HashMap::new(),
            saved_display_tags: HashMap::new(),
            focus_intent: None,
            auto_raise_state: AutoRaiseState::default(),
            window_z_order: Vec::new(),
            recent_frame_writes: HashMap::new(),
            fullscreen_space_displays: HashSet::new(),
        }
    }

    /// Mark a window as having had its frame programmatically set right now.
    /// Subsequent CGWindowList-based sync within `FRAME_WRITE_SUPPRESS_MS` will
    /// skip overwriting this window's frame, protecting against the macOS AX
    /// catch-up race where stale positions would clobber our intended state.
    pub fn record_frame_write(&mut self, window_id: WindowId) {
        self.recent_frame_writes.insert(window_id, Instant::now());
    }

    pub fn should_suppress_frame_write(&self, window_id: WindowId) -> bool {
        self.recent_frame_writes
            .get(&window_id)
            .map(|ts| ts.elapsed().as_millis() < FRAME_WRITE_SUPPRESS_MS)
            .unwrap_or(false)
    }

    pub fn set_default_layout(&mut self, layout: String) {
        tracing::info!("Set default layout: {}", layout);
        self.default_layout = layout;
    }

    pub fn set_layout_on_display(
        &mut self,
        tags: Option<u32>,
        display_id: Option<DisplayId>,
        layout: String,
    ) {
        let target_display = display_id.unwrap_or(self.focused_display);

        match tags {
            Some(tags) => {
                let first_tag = Tag::from_mask(tags).first_tag().unwrap_or(1);
                tracing::info!("Set layout for tag {}: {}", first_tag, layout);
                self.tag_layouts.insert(first_tag as u8, layout);
            }
            None => {
                let Some(disp) = self.displays.get(&target_display) else {
                    return;
                };
                if let Some(current_tag) = disp.visible_tags.first_tag() {
                    tracing::info!(
                        "Set layout for current tag {} on display {}: {}",
                        current_tag,
                        target_display,
                        layout
                    );
                    self.tag_layouts.insert(current_tag as u8, layout.clone());
                }
                let disp = self.displays.get_mut(&target_display).unwrap();
                disp.previous_layout = disp.current_layout.take();
                disp.current_layout = Some(layout);
            }
        }
    }

    pub fn get_layout_on_display(&self, tags: Option<u32>, display_id: Option<DisplayId>) -> &str {
        let target_display = display_id.unwrap_or(self.focused_display);

        match tags {
            Some(tags) => {
                let first_tag = Tag::from_mask(tags).first_tag().unwrap_or(1);
                self.resolve_layout_for_tag(first_tag as u8)
            }
            None => self.current_layout_for_display(target_display),
        }
    }

    pub fn resolve_layout_for_tag(&self, tag: u8) -> &str {
        self.tag_layouts
            .get(&tag)
            .map(|s| s.as_str())
            .unwrap_or(&self.default_layout)
    }

    pub fn current_layout(&self) -> &str {
        self.displays
            .get(&self.focused_display)
            .and_then(|d| d.current_layout.as_deref())
            .unwrap_or(&self.default_layout)
    }

    pub fn current_layout_for_display(&self, display_id: DisplayId) -> &str {
        self.displays
            .get(&display_id)
            .and_then(|d| d.current_layout.as_deref())
            .unwrap_or(&self.default_layout)
    }

    pub fn visible_tags(&self) -> Tag {
        self.displays
            .get(&self.focused_display)
            .map(|d| d.visible_tags)
            .unwrap_or(Tag::new(1))
    }

    pub fn has_windows_for_pid(&self, pid: i32) -> bool {
        self.windows.values().any(|w| w.pid == pid)
    }

    /// Whether the display is showing a native fullscreen Space, which yashiki leaves alone.
    pub fn is_on_fullscreen_space(&self, display_id: DisplayId) -> bool {
        self.fullscreen_space_displays.contains(&display_id)
    }

    /// Find the topmost visible managed window at the given screen coordinates.
    /// Uses cached z-order (front-to-back) to return the window that is visually on top.
    /// Ignored windows are skipped so auto-raise doesn't try to focus them.
    pub fn find_window_at_point(&self, x: i32, y: i32) -> Option<WindowAtPoint> {
        // Find the display containing this point
        let display = self.displays.values().find(|d| {
            let f = &d.frame;
            x >= f.x && x < f.x + f.width as i32 && y >= f.y && y < f.y + f.height as i32
        });

        let Some(display) = display else {
            tracing::trace!("find_window_at_point({}, {}): no display found", x, y);
            return None;
        };

        // Iterate in z-order (front-to-back) to find topmost managed window at point
        for &window_id in &self.window_z_order {
            if let Some(window) = self.windows.get(&window_id) {
                if window.display_id == display.id
                    && window.tags.intersects(display.visible_tags)
                    && !window.is_hidden()
                {
                    let f = &window.frame;
                    if x >= f.x && x < f.x + f.width as i32 && y >= f.y && y < f.y + f.height as i32
                    {
                        return Some(WindowAtPoint::Managed {
                            window_id: window.id,
                            pid: window.pid,
                        });
                    }
                }
            }
        }

        let disp_id = display.id;
        let visible_mask = display.visible_tags.mask();
        let candidates: String = self
            .windows
            .values()
            .filter(|w| {
                w.display_id == disp_id && w.tags.intersects(display.visible_tags) && !w.is_hidden()
            })
            .map(|w| {
                format!(
                    "{}:({},{} {}x{})",
                    w.id, w.frame.x, w.frame.y, w.frame.width, w.frame.height
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        tracing::debug!(
            "find_window_at_point({}, {}): no window found on display {} (visible_tags={}, candidates: [{}])",
            x,
            y,
            disp_id,
            visible_mask,
            candidates
        );
        None
    }

    pub fn find_display_at_point(&self, x: i32, y: i32) -> Option<DisplayId> {
        self.displays
            .values()
            .find(|d| {
                let f = &d.frame;
                x >= f.x && x < f.x + f.width as i32 && y >= f.y && y < f.y + f.height as i32
            })
            .map(|d| d.id)
    }

    /// Set the focus intent when intentionally focusing a window.
    /// This helps suppress spurious macOS focus changes to other windows of the same app.
    pub fn set_focus_intent(&mut self, window_id: WindowId, pid: i32, display_id: DisplayId) {
        self.focus_intent = Some(FocusIntent::new(window_id, pid, display_id));
    }

    /// Move a window to the front of the z-order cache.
    /// Called when yashiki intentionally focuses a window, to keep cache in sync with actual z-order.
    pub fn move_to_front_in_z_order(&mut self, window_id: WindowId) {
        if let Some(pos) = self.window_z_order.iter().position(|&id| id == window_id) {
            self.window_z_order.remove(pos);
            self.window_z_order.insert(0, window_id);
        }
    }

    /// Check if re-hide should be suppressed for a window of the given pid.
    /// Returns true if we recently focused a window of this app.
    pub fn should_suppress_rehide(&self, pid: i32) -> bool {
        self.focus_intent
            .as_ref()
            .map(|intent| intent.should_suppress_for_pid(pid))
            .unwrap_or(false)
    }

    /// Check if an external focus change should be suppressed.
    /// Returns the intended window_id to refocus if suppression is needed.
    ///
    /// Suppresses focus change when:
    /// - New focused window is same PID as intended
    /// - New focused window is NOT the intended window
    /// - FocusIntent is active: 200ms for same-display, 500ms for cross-display
    pub fn check_spurious_focus_change(&self, new_focused_id: WindowId) -> Option<WindowId> {
        let intent = self.focus_intent.as_ref()?;

        let new_window = self.windows.get(&new_focused_id)?;
        if new_window.pid != intent.pid {
            return None;
        }

        if new_focused_id == intent.window_id {
            return None;
        }

        // Cross-display redirect uses longer suppression window (500ms)
        // because macOS takes longer to redirect focus across displays
        let is_cross_display = new_window.display_id != intent.display_id;
        let is_active = if is_cross_display {
            intent.is_active_for_cross_display()
        } else {
            intent.is_active()
        };

        if !is_active {
            return None;
        }

        tracing::debug!(
            "Detected spurious focus change: {} (intended: {}{})",
            new_focused_id,
            intent.window_id,
            if is_cross_display {
                ", cross-display"
            } else {
                ""
            }
        );
        Some(intent.window_id)
    }

    /// Check if automatic tag switching should be suppressed for cross-display focus redirect.
    /// Returns true if:
    /// - FocusIntent is active (within 500ms for cross-display)
    /// - New focused window has same PID as intended
    /// - New focused window is on a DIFFERENT display than intended
    ///
    /// This handles cases where macOS redirects focus to a different window of the same app
    /// on a different display, which would otherwise trigger unwanted tag switching.
    pub fn should_suppress_cross_display_tag_switch(&self, new_focused_id: WindowId) -> bool {
        let Some(intent) = self.focus_intent.as_ref() else {
            return false;
        };
        if !intent.is_active_for_cross_display() {
            return false;
        }

        let Some(new_window) = self.windows.get(&new_focused_id) else {
            return false;
        };

        // Different app - not spurious
        if new_window.pid != intent.pid {
            return false;
        }

        // Same app but different display - suppress tag switch
        if new_window.display_id != intent.display_id {
            tracing::debug!(
                "Suppressing cross-display tag switch: window {} on display {} (intended: display {})",
                new_focused_id,
                new_window.display_id,
                intent.display_id
            );
            return true;
        }

        false
    }

    /// Check if automatic tag switching should be suppressed for a hidden window
    /// that received focus while FocusIntent is active.
    ///
    /// This handles cross-PID spurious focus changes: when yashiki focuses window A
    /// and macOS redirects focus to a hidden window B of a DIFFERENT app within the
    /// suppression window. Without this, the auto-tag-switch would undo the tag switch.
    pub fn should_suppress_tag_switch_for_hidden_window(&self, new_focused_id: WindowId) -> bool {
        let Some(intent) = self.focus_intent.as_ref() else {
            return false;
        };
        if !intent.is_active() {
            return false;
        }

        // Don't suppress if focus went to the intended window (normal case)
        if new_focused_id == intent.window_id {
            return false;
        }

        // Same-PID cases are already handled by check_spurious_focus_change
        // and should_suppress_cross_display_tag_switch
        let Some(new_window) = self.windows.get(&new_focused_id) else {
            return false;
        };
        if new_window.pid == intent.pid {
            return false;
        }

        // Cross-PID focus change to a hidden window within suppression window
        // is almost certainly spurious macOS behavior
        if new_window.is_hidden() {
            tracing::debug!(
                "Suppressing cross-PID tag switch: window {} (pid {}) is hidden, intended: window {} (pid {})",
                new_focused_id,
                new_window.pid,
                intent.window_id,
                intent.pid
            );
            return true;
        }

        false
    }

    /// Remove all windows belonging to a terminated process.
    /// Used when AppTerminated event is received - bypasses AX API checks since
    /// the process is confirmed terminated via NSWorkspace notification.
    pub fn remove_windows_for_pid(&mut self, pid: i32) -> bool {
        let window_ids: Vec<WindowId> = self
            .windows
            .values()
            .filter(|w| w.pid == pid)
            .map(|w| w.id)
            .collect();

        // Also remove from ignored_windows
        let ignored_ids: Vec<WindowId> = self
            .ignored_windows
            .iter()
            .filter(|(_, info)| info.pid == pid)
            .map(|(id, _)| *id)
            .collect();

        for id in &ignored_ids {
            self.ignored_windows.remove(id);
        }

        if window_ids.is_empty() {
            return !ignored_ids.is_empty();
        }

        for id in &window_ids {
            let display_id = self.windows.get(id).map(|w| w.display_id);
            self.windows.remove(id);
            if let Some(display_id) = display_id {
                remove_from_tag_orders(self, *id, display_id);
            }
            if self.focused == Some(*id) {
                self.focused = None;
            }
        }

        true
    }

    pub fn resolve_output(&self, spec: &OutputSpecifier) -> Option<DisplayId> {
        match spec {
            OutputSpecifier::Id(id) => {
                if self.displays.contains_key(id) {
                    Some(*id)
                } else {
                    None
                }
            }
            OutputSpecifier::Name(name) => {
                let name_lower = name.to_lowercase();
                self.displays
                    .values()
                    .find(|d| d.name.to_lowercase().contains(&name_lower))
                    .map(|d| d.id)
            }
        }
    }

    /// Returns the effective focused display, considering FocusIntent.
    /// During cross-display suppression window (500ms), returns intent's display_id
    /// to prevent spurious macOS focus redirects from misdirecting commands.
    pub fn effective_focused_display(&self) -> DisplayId {
        if let Some(intent) = &self.focus_intent {
            if intent.is_active_for_cross_display() {
                return intent.display_id;
            }
        }
        self.focused_display
    }

    pub fn get_target_display(
        &self,
        output: Option<&OutputSpecifier>,
    ) -> Result<DisplayId, String> {
        match output {
            Some(spec) => self
                .resolve_output(spec)
                .ok_or_else(|| format!("Output not found: {:?}", spec)),
            None => Ok(self.effective_focused_display()),
        }
    }

    /// Record which displays are showing a native fullscreen Space. Displays that no longer exist are ignored.
    pub fn update_fullscreen_spaces(&mut self, now: HashSet<DisplayId>) -> SpaceTransitions {
        let now: HashSet<DisplayId> = now
            .into_iter()
            .filter(|id| self.displays.contains_key(id))
            .collect();
        let mut entered: Vec<DisplayId> = now
            .difference(&self.fullscreen_space_displays)
            .copied()
            .collect();
        let mut returned: Vec<DisplayId> = self
            .fullscreen_space_displays
            .difference(&now)
            .copied()
            .filter(|id| self.displays.contains_key(id))
            .collect();
        entered.sort_unstable();
        returned.sort_unstable();
        self.fullscreen_space_displays = now;
        SpaceTransitions { entered, returned }
    }

    // Display operations - delegated to state/display.rs

    pub fn handle_display_change<W: WindowSystem>(
        &mut self,
        ws: &W,
    ) -> Option<DisplayChangeResult> {
        handle_display_change(self, ws)
    }

    // Sync operations - delegated to state/sync.rs

    pub fn sync_all<W: WindowSystem>(&mut self, ws: &W) -> (Vec<WindowMove>, Vec<WindowId>) {
        sync_all(self, ws)
    }

    pub fn sync_focused_window<W: WindowSystem>(&mut self, ws: &W) -> (bool, Vec<WindowId>) {
        sync_focused_window(self, ws)
    }

    pub fn sync_focused_window_with_hint<W: WindowSystem>(
        &mut self,
        ws: &W,
        pid_hint: Option<i32>,
    ) -> (bool, Vec<WindowId>) {
        sync_focused_window_with_hint(self, ws, pid_hint)
    }

    pub fn sync_pid<W: WindowSystem>(
        &mut self,
        ws: &W,
        pid: i32,
    ) -> (bool, Vec<WindowId>, Vec<WindowMove>) {
        sync_pid(self, ws, pid)
    }

    pub fn sync_windows_for_display<W: WindowSystem>(
        &mut self,
        ws: &W,
        display_id: DisplayId,
    ) -> (bool, Vec<WindowId>, Vec<WindowMove>) {
        sync_windows_for_display(self, ws, display_id)
    }

    pub fn handle_event<W: WindowSystem>(
        &mut self,
        ws: &W,
        event: &Event,
    ) -> (bool, Vec<WindowId>, Vec<WindowMove>) {
        match event {
            Event::WindowCreated { pid } | Event::WindowDestroyed { pid } => {
                self.sync_pid(ws, *pid)
            }
            Event::WindowMoved { pid }
            | Event::WindowResized { pid }
            | Event::WindowMiniaturized { pid }
            | Event::WindowDeminiaturized { pid } => {
                // Return newly discovered IDs so process_new_windows() can apply
                // window rules. Apps often create a window and immediately move
                // or resize it, so this path can be the first sync that sees it.
                self.sync_pid(ws, *pid)
            }
            Event::FocusedWindowChanged => {
                let (changed, new_ids) = self.sync_focused_window(ws);
                (changed, new_ids, vec![])
            }
            Event::ApplicationActivated { pid } => {
                let (changed, new_ids) = self.sync_focused_window_with_hint(ws, Some(*pid));
                (changed, new_ids, vec![])
            }
            Event::ApplicationDeactivated | Event::ApplicationHidden | Event::ApplicationShown => {
                (false, vec![], vec![])
            }
        }
    }

    pub fn set_focused(&mut self, window_id: Option<WindowId>) {
        if self.focused == window_id {
            return;
        }
        tracing::info!("Focus changed: {:?} -> {:?}", self.focused, window_id);
        self.focused = window_id;

        // Record per-tag last-focused for restoration on tag switch.
        // We look up the window's display and tags, then write the entry for
        // every visible tag bit the window currently has. Skipped when the
        // window doesn't exist, has no display, or has no intersection with
        // visible_tags (e.g. transient hidden-window focus events).
        let Some(id) = window_id else { return };
        let Some((display_id, window_tags)) = self.windows.get(&id).map(|w| (w.display_id, w.tags))
        else {
            return;
        };
        let Some(display) = self.displays.get_mut(&display_id) else {
            return;
        };
        let intersect = Tag::from_mask(window_tags.mask() & display.visible_tags.mask());
        if intersect.mask() == 0 {
            return;
        }
        let now = Instant::now();
        for tag_bit in intersect.iter_bits() {
            display.last_focused_per_tag.insert(tag_bit, (id, now));
        }
    }

    // Tag operations - delegated to state/tags.rs

    pub fn view_tags(&mut self, tags: u32) -> Vec<WindowMove> {
        view_tags(self, tags)
    }

    pub fn view_tags_on_display(&mut self, tags: u32, display_id: DisplayId) -> Vec<WindowMove> {
        view_tags_on_display(self, tags, display_id)
    }

    pub fn toggle_tags_on_display(&mut self, tags: u32, display_id: DisplayId) -> Vec<WindowMove> {
        toggle_tags_on_display(self, tags, display_id)
    }

    pub fn view_tags_last(&mut self) -> Vec<WindowMove> {
        view_tags_last(self)
    }

    pub fn move_focused_to_tags(&mut self, tags: u32) -> Vec<WindowMove> {
        move_focused_to_tags(self, tags)
    }

    pub fn toggle_focused_window_tags(&mut self, tags: u32) -> Vec<WindowMove> {
        toggle_focused_window_tags(self, tags)
    }

    pub fn toggle_focused_fullscreen(&mut self) -> Option<(DisplayId, bool, u32, i32)> {
        toggle_focused_fullscreen(self)
    }

    pub fn toggle_focused_float(&mut self) -> Option<(DisplayId, bool, u32, i32)> {
        toggle_focused_float(self)
    }

    // Focus operations - delegated to state/focus.rs

    pub fn focus_window(&self, direction: Direction) -> Option<(WindowId, i32)> {
        focus_window(self, direction)
    }

    pub fn swap_window(&mut self, direction: Direction) -> Option<DisplayId> {
        swap_window(self, direction)
    }

    pub fn focus_output(&mut self, direction: OutputDirection) -> Option<FocusOutputResult> {
        focus_output(self, direction)
    }

    pub fn send_to_output(&mut self, direction: OutputDirection) -> Option<SendToOutputResult> {
        send_to_output(self, direction)
    }

    pub fn pick_focus_target(&self, display_id: DisplayId) -> Option<&Window> {
        pick_focus_target(self, display_id)
    }

    // Layout operations - delegated to state/layout.rs

    pub fn visible_windows_on_display(&self, display_id: DisplayId) -> Vec<&Window> {
        visible_windows_on_display(self, display_id)
    }

    pub fn focusable_windows_on_display(&self, display_id: DisplayId) -> Vec<&Window> {
        focusable_windows_on_display(self, display_id)
    }

    pub(crate) fn compute_layout_changes(&mut self, display_id: DisplayId) -> Vec<WindowMove> {
        compute_layout_changes(self, display_id)
    }

    // Rule operations - delegated to state/rules.rs

    pub fn add_rule(&mut self, rule: WindowRule) {
        add_rule(self, rule)
    }

    pub fn remove_rule(&mut self, matcher: &RuleMatcher, action: &RuleAction) -> bool {
        remove_rule(self, matcher, action)
    }

    #[cfg(test)]
    pub fn should_ignore_window(
        &self,
        app_name: &str,
        app_id: Option<&str>,
        title: &str,
        ax_id: Option<&str>,
        subrole: Option<&str>,
    ) -> bool {
        should_ignore_window(self, app_name, app_id, title, ax_id, subrole)
    }

    pub fn apply_rules_to_new_window(&mut self, window_id: WindowId) -> Vec<Effect> {
        apply_rules_to_new_window(self, window_id)
    }

    pub fn apply_rules_to_all_windows(&mut self) -> (Vec<DisplayId>, Vec<Effect>, Vec<WindowId>) {
        apply_rules_to_all_windows(self)
    }

    #[cfg(test)]
    pub fn apply_rules_to_window_extended(
        &self,
        app_name: &str,
        app_id: Option<&str>,
        title: &str,
        ext: &yashiki_ipc::ExtendedWindowAttributes,
    ) -> super::RuleApplicationResult {
        apply_rules_to_window_extended(self, app_name, app_id, title, ext)
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::platform::mock::{
        create_test_display, create_test_window, create_test_window_with_layer, MockWindowSystem,
    };
    use layout::compute_hide_position_for_display;
    use yashiki_ipc::{ButtonInfo, ExtendedWindowAttributes};

    /// Age all ignored windows so they're no longer protected by the grace period.
    /// Used in tests that need to verify window removal behavior.
    fn age_ignored_windows(state: &mut State) {
        let old_time = Instant::now() - Duration::from_secs(10);
        for info in state.ignored_windows.values_mut() {
            info.added_at = old_time;
        }
    }

    fn setup_mock_system() -> MockWindowSystem {
        MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 0.0, 0.0, 960.0, 1080.0),
                create_test_window(101, 1001, "Terminal", 960.0, 0.0, 960.0, 1080.0),
                create_test_window(102, 1002, "VSCode", 0.0, 0.0, 960.0, 540.0),
            ])
            .with_focused(Some(100))
    }

    #[test]
    fn test_sync_all_initializes_state() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.windows.len(), 3);
        assert_eq!(state.displays.len(), 1);
        assert_eq!(state.focused, Some(100));
        assert_eq!(state.focused_display, 1);
    }

    #[test]
    fn test_view_tags_switches_tags() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.visible_tags().mask(), 0b1);

        let moves = state.view_tags(0b10);
        assert_eq!(state.visible_tags().mask(), 0b10);

        assert_eq!(moves.len(), 3);
    }

    #[test]
    fn test_view_tags_last_toggles_back() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.view_tags(0b10);
        assert_eq!(state.visible_tags().mask(), 0b10);

        state.view_tags_last();
        assert_eq!(state.visible_tags().mask(), 0b1);
    }

    #[test]
    fn test_toggle_tags() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);
        let display_id = state.focused_display;

        state.toggle_tags_on_display(0b10, display_id);
        assert_eq!(state.visible_tags().mask(), 0b11);

        state.toggle_tags_on_display(0b01, display_id);
        assert_eq!(state.visible_tags().mask(), 0b10);
    }

    #[test]
    fn test_toggle_tags_prevents_empty() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);
        let display_id = state.focused_display;

        let moves = state.toggle_tags_on_display(0b01, display_id);
        assert_eq!(state.visible_tags().mask(), 0b1);
        assert!(moves.is_empty());
    }

    #[test]
    fn test_move_focused_to_tags() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        let moves = state.move_focused_to_tags(0b10);

        assert_eq!(state.windows.get(&100).unwrap().tags.mask(), 0b10);

        assert!(!moves.is_empty());
    }

    #[test]
    fn test_focus_window_next() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        let result = state.focus_window(Direction::Next);
        assert!(result.is_some());

        let (window_id, _pid) = result.unwrap();
        assert_eq!(window_id, 101);
    }

    #[test]
    fn test_focus_window_prev() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        let result = state.focus_window(Direction::Prev);
        assert!(result.is_some());

        let (window_id, _pid) = result.unwrap();
        assert_eq!(window_id, 102);
    }

    #[test]
    fn test_focus_window_next_follows_tag_order() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        // Override tag 1's order to differ from WindowId order
        // WindowId order: [100, 101, 102], tag_orders[1]: [102, 100, 101]
        let display = state.displays.get_mut(&state.focused_display).unwrap();
        display.tag_orders.insert(1, vec![102, 100, 101]);

        // focused=100 (index 1 in tag_orders[1]), Next → 101 (index 2)
        state.focused = Some(100);
        let result = state.focus_window(Direction::Next);
        assert_eq!(result.unwrap().0, 101);

        // focused=101 (index 2, last), Next → 102 (index 0, wrap)
        state.focused = Some(101);
        let result = state.focus_window(Direction::Next);
        assert_eq!(result.unwrap().0, 102);

        // focused=102 (index 0, first), Next → 100 (index 1)
        state.focused = Some(102);
        let result = state.focus_window(Direction::Next);
        assert_eq!(result.unwrap().0, 100);
    }

    #[test]
    fn test_focus_window_prev_follows_tag_order() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        // Override tag 1's order: [102, 100, 101]
        let display = state.displays.get_mut(&state.focused_display).unwrap();
        display.tag_orders.insert(1, vec![102, 100, 101]);

        // focused=102 (index 0, first), Prev → 101 (index 2, wrap)
        state.focused = Some(102);
        let result = state.focus_window(Direction::Prev);
        assert_eq!(result.unwrap().0, 101);

        // focused=100 (index 1), Prev → 102 (index 0)
        state.focused = Some(100);
        let result = state.focus_window(Direction::Prev);
        assert_eq!(result.unwrap().0, 102);

        // focused=101 (index 2), Prev → 100 (index 1)
        state.focused = Some(101);
        let result = state.focus_window(Direction::Prev);
        assert_eq!(result.unwrap().0, 100);
    }

    #[test]
    fn test_focus_window_directional() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        let result = state.focus_window(Direction::Right);
        assert!(result.is_some());

        let (window_id, _pid) = result.unwrap();
        assert_eq!(window_id, 101);
    }

    #[test]
    fn test_focus_window_directional_works_with_fullscreen_focused() {
        // Window 100 is fullscreen (frame = display-wide), 101 and 102 are tiled.
        // Direction::Right from 100 should still navigate to a window to the right.
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.windows.get_mut(&100).unwrap().is_fullscreen = true;
        // Give 100 a fullscreen-ish frame so its center is roughly the display center.
        state.windows.get_mut(&100).unwrap().frame = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        state.focused = Some(100);

        let result = state.focus_window(Direction::Right);
        assert!(
            result.is_some(),
            "directional focus from fullscreen should not be None"
        );
    }

    #[test]
    fn test_focus_window_next_includes_fullscreen_and_floating() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.windows.get_mut(&100).unwrap().is_fullscreen = true;
        state.windows.get_mut(&101).unwrap().is_floating = true;
        state.focused = Some(100);

        // Next from fullscreen 100 should land on one of the other visible windows
        let next = state.focus_window(Direction::Next).unwrap();
        assert!(next.0 == 101 || next.0 == 102);

        // Cycling continues to include the floating window
        state.focused = Some(next.0);
        let next2 = state.focus_window(Direction::Next).unwrap();
        // All three should be reachable via cycling
        let mut visited = std::collections::HashSet::new();
        visited.insert(100);
        visited.insert(next.0);
        visited.insert(next2.0);
        assert_eq!(visited.len(), 3);
    }

    #[test]
    fn test_focusable_windows_on_display_includes_all() {
        // focusable_windows_on_display includes tiled / floating / fullscreen,
        // while visible_windows_on_display only returns tiled.
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.windows.get_mut(&100).unwrap().is_fullscreen = true;
        state.windows.get_mut(&101).unwrap().is_floating = true;

        let visible_ids: std::collections::HashSet<_> = state
            .visible_windows_on_display(1)
            .iter()
            .map(|w| w.id)
            .collect();
        let focusable_ids: std::collections::HashSet<_> = state
            .focusable_windows_on_display(1)
            .iter()
            .map(|w| w.id)
            .collect();

        // visible: only tiled (102)
        assert_eq!(visible_ids, [102].into_iter().collect());
        // focusable: all three
        assert_eq!(focusable_ids, [100, 101, 102].into_iter().collect());
    }

    #[test]
    fn test_output_focus_restores_last_focused_per_tag() {
        // Two displays, two windows on display 2. Focus 202 on display 2, switch
        // back to display 1, then output-focus next → should restore 202, not 201.
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "A", 100.0, 100.0, 800.0, 600.0),
                create_test_window(201, 2001, "B", 2000.0, 100.0, 800.0, 600.0),
                create_test_window(202, 2002, "C", 2000.0, 700.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);

        // Visit display 2 and focus 202 (the second window on display 2)
        state.focused_display = 2;
        state.set_focused(Some(202));

        // Go back to display 1
        state.focused_display = 1;
        state.set_focused(Some(100));

        // output-focus next should pick last-focused on display 2 (202), not 201
        let result = state.focus_output(OutputDirection::Next);
        match result.unwrap() {
            FocusOutputResult::Window { window_id, .. } => assert_eq!(window_id, 202),
            FocusOutputResult::EmptyDisplay { .. } => panic!("Expected Window result"),
        }
    }

    #[test]
    fn test_output_focus_falls_back_when_no_record() {
        // Display 2 has windows but none was ever focused → fallback to first
        // in focusable order (== tag_orders order, which mirrors WindowID here
        // because sync_all inserts in ID order).
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "A", 100.0, 100.0, 800.0, 600.0),
                create_test_window(201, 2001, "B", 2000.0, 100.0, 800.0, 600.0),
                create_test_window(202, 2002, "C", 2000.0, 700.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);

        // Ensure display 2 has no per-tag focus record
        state
            .displays
            .get_mut(&2)
            .unwrap()
            .last_focused_per_tag
            .clear();

        let result = state.focus_output(OutputDirection::Next);
        match result.unwrap() {
            FocusOutputResult::Window { window_id, .. } => {
                // First in tag_orders on display 2 should be 201 (inserted first)
                assert_eq!(window_id, 201);
            }
            FocusOutputResult::EmptyDisplay { .. } => panic!("Expected Window result"),
        }
    }

    #[test]
    fn test_multi_display_focus_output() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.focused_display, 1);

        let result = state.focus_output(OutputDirection::Next);
        assert!(result.is_some());
        assert_eq!(state.focused_display, 2);

        match result.unwrap() {
            FocusOutputResult::Window { window_id, .. } => assert_eq!(window_id, 101),
            FocusOutputResult::EmptyDisplay { .. } => panic!("Expected Window result"),
        }
    }

    #[test]
    fn test_focus_output_empty_display() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.focused_display, 1);

        let result = state.focus_output(OutputDirection::Next);
        assert!(result.is_some());
        assert_eq!(state.focused_display, 2);

        match result.unwrap() {
            FocusOutputResult::EmptyDisplay { display_id } => assert_eq!(display_id, 2),
            FocusOutputResult::Window { .. } => panic!("Expected EmptyDisplay result"),
        }
    }

    #[test]
    fn test_sync_pid_adds_new_windows() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 1);

        ws.add_window(create_test_window(
            101, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
        ));

        let (changed, new_ids, rehide_moves) = state.sync_pid(&ws, 1000);
        assert!(changed);
        assert_eq!(state.windows.len(), 2);
        assert_eq!(new_ids, vec![101]);
        assert!(rehide_moves.is_empty());
    }

    #[test]
    fn test_handle_event_move_returns_new_windows() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 1);

        // Some apps create a window and move/resize it before the WindowCreated
        // event is observed. The move event is then the first sync that sees it.
        ws.add_window(create_test_window(
            101, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
        ));

        let (changed, new_ids, rehide_moves) =
            state.handle_event(&ws, &Event::WindowMoved { pid: 1000 });

        assert!(changed);
        assert_eq!(state.windows.len(), 2);
        assert_eq!(new_ids, vec![101]);
        assert!(rehide_moves.is_empty());
    }

    #[test]
    fn test_sync_pid_removes_closed_windows() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 2);

        ws.remove_window(101);

        let (changed, new_ids, rehide_moves) = state.sync_pid(&ws, 1000);
        assert!(changed);
        assert!(new_ids.is_empty());
        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&100));
        assert!(!state.windows.contains_key(&101));
        assert!(rehide_moves.is_empty());
    }

    #[test]
    fn test_sync_pid_clears_focused_when_focused_window_removed() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        state.focused = Some(101);

        ws.remove_window(101);
        let (changed, _, _) = state.sync_pid(&ws, 1000);

        assert!(changed);
        assert_eq!(state.focused, None);
    }

    #[test]
    fn test_sync_pid_skips_removal_when_ax_inaccessible() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 2);

        // Simulate window no longer appearing (e.g., on different Space)
        ws.remove_window(101);
        // Mark PID 1000 as AX inaccessible (like being on different macOS Space)
        ws.set_ax_accessible(1000, false);

        let (changed, new_ids, _) = state.sync_pid(&ws, 1000);

        // Window should NOT be removed because AX API is inaccessible
        assert!(!changed);
        assert!(new_ids.is_empty());
        assert_eq!(state.windows.len(), 2);
        assert!(state.windows.contains_key(&100));
        assert!(state.windows.contains_key(&101));
    }

    #[test]
    fn test_sync_pid_removes_window_when_ax_accessible() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 2);

        // Window is actually closed
        ws.remove_window(101);
        // AX API is accessible (default state in MockWindowSystem)
        assert!(ws.ax_accessible_pids.contains(&1000));

        let (changed, new_ids, _) = state.sync_pid(&ws, 1000);

        // Window should be removed because AX API confirms window is gone
        assert!(changed);
        assert!(new_ids.is_empty());
        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&100));
        assert!(!state.windows.contains_key(&101));
    }

    #[test]
    fn test_sync_pid_non_normal_layer_window_does_not_block_removal() {
        // Setup: PID 1000 has one managed window (layer=0) and one non-normal layer window (layer=3)
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Outlook", 0.0, 0.0, 800.0, 600.0),
                create_test_window_with_layer(101, 1000, "Outlook", 100.0, 100.0, 300.0, 50.0, 3),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        // Only the layer=0 window should be managed
        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&100));

        // Now the managed window disappears but the layer=3 notification window remains
        ws.remove_window(100);

        let (changed, new_ids, _) = state.sync_pid(&ws, 1000);

        // The managed window should be removed despite the non-normal layer window
        // still being on screen (it should NOT be treated as a "new untracked window")
        assert!(changed);
        assert!(new_ids.is_empty());
        assert_eq!(state.windows.len(), 0);
        assert!(!state.windows.contains_key(&100));
    }

    #[test]
    fn test_sync_with_window_infos_skips_removal_when_ax_inaccessible() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 100.0, 100.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 2);

        // Simulate both windows disappearing from get_on_screen_windows
        // (e.g., we're viewing a fullscreen window on another Space)
        ws.windows.clear();
        // Mark both PIDs as AX inaccessible
        ws.set_ax_accessible(1000, false);
        ws.set_ax_accessible(1001, false);

        let (_, new_window_ids) = state.sync_all(&ws);

        // Windows should NOT be removed because AX API is inaccessible
        assert!(new_window_ids.is_empty());
        assert_eq!(state.windows.len(), 2);
        assert!(state.windows.contains_key(&100));
        assert!(state.windows.contains_key(&101));
    }

    #[test]
    fn test_sync_with_window_infos_partial_removal_when_mixed_accessibility() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 100.0, 100.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 2);

        // Safari window disappears and is closed (AX accessible)
        // Terminal window disappears but might be on another Space (AX inaccessible)
        ws.windows.clear();
        ws.set_ax_accessible(1001, false);
        // Keep 1000 accessible (default)

        let (_, new_window_ids) = state.sync_all(&ws);

        // Only Safari (window 100) should be removed
        // Terminal (window 101) should remain because its PID is AX inaccessible
        assert!(new_window_ids.is_empty());
        assert_eq!(state.windows.len(), 1);
        assert!(!state.windows.contains_key(&100)); // Safari removed
        assert!(state.windows.contains_key(&101)); // Terminal kept
    }

    #[test]
    fn test_visible_windows_on_display() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        let visible = state.visible_windows_on_display(1);
        assert_eq!(visible.len(), 3);

        state.move_focused_to_tags(0b10);

        let visible = state.visible_windows_on_display(1);
        assert_eq!(visible.len(), 2);
    }

    #[test]
    fn test_handle_display_change_display_added() {
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);
        assert_eq!(state.displays.len(), 1);

        let ws2 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let result = state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        assert_eq!(result.added.len(), 1);
        assert_eq!(result.added[0].id, 2);
        assert!(result.removed.is_empty());
        assert_eq!(state.displays.len(), 2);
    }

    #[test]
    fn test_handle_display_change_unchanged_configuration_is_a_no_op() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Same configuration read again. `None` rather than an empty result: the
        // caller retiles exactly the displays it is handed, so an empty list would
        // still be a result to act on, and the distinction is the whole point.
        assert!(
            state.handle_display_change(&ws).is_none(),
            "an unchanged configuration must report no change at all"
        );
        assert_eq!(state.displays.len(), 2);
    }

    #[test]
    fn test_handle_display_change_moved_display_still_retiles() {
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);

        // Same display id, different frame: the menu bar appearing looks like this.
        let ws2 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 30.0, 1920.0, 1050.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let result = state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        assert!(!result.displays_to_retile.is_empty());
    }

    #[test]
    fn test_handle_display_change_display_removed() {
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);
        assert_eq!(state.displays.len(), 2);

        let ws2 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let result = state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        assert!(result.added.is_empty());
        assert_eq!(result.removed.len(), 1);
        assert_eq!(result.removed[0], 2);
        assert_eq!(state.displays.len(), 1);
    }

    #[test]
    fn test_handle_display_change_disconnect_retiles_all_remaining_displays() {
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
                create_test_display(3, 3840.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 3900.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);
        assert_eq!(state.displays.len(), 3);

        // Remove display 3 (rightmost). Display 1 has no orphan moves but its
        // coordinates may have shifted, so it must still appear in displays_to_retile.
        let ws2 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let result = state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        assert!(
            result.displays_to_retile.contains(&1),
            "display 1 must be retiled even though no window was orphaned onto it"
        );
        assert!(
            result.displays_to_retile.contains(&2),
            "display 2 (orphan target) must be retiled"
        );
    }

    #[test]
    fn test_handle_display_change_orphaned_windows() {
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);

        assert_eq!(state.windows.get(&101).unwrap().display_id, 2);

        let ws2 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let result = state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        assert_eq!(state.windows.get(&101).unwrap().display_id, 1);

        assert!(result.displays_to_retile.contains(&1));
    }

    #[test]
    fn test_should_ignore_window_with_ignore_rule() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: None,
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("AXUnknown")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        assert!(state.should_ignore_window("Firefox", None, "Menu", None, Some("AXUnknown")));

        assert!(!state.should_ignore_window(
            "Firefox",
            None,
            "Window",
            None,
            Some("AXStandardWindow")
        ));

        assert!(!state.should_ignore_window("Firefox", None, "Window", None, None));
    }

    #[test]
    fn test_should_ignore_window_with_app_specific_rule() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: None,
                app_id: Some(GlobPattern::new("org.mozilla.firefox")),
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("AXUnknown")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        assert!(state.should_ignore_window(
            "Firefox",
            Some("org.mozilla.firefox"),
            "Menu",
            None,
            Some("AXUnknown")
        ));

        assert!(!state.should_ignore_window(
            "Safari",
            Some("com.apple.Safari"),
            "Menu",
            None,
            Some("AXUnknown")
        ));

        assert!(!state.should_ignore_window(
            "Firefox",
            Some("org.mozilla.firefox"),
            "Window",
            None,
            Some("AXStandardWindow")
        ));
    }

    #[test]
    fn test_should_ignore_window_no_rules() {
        let state = State::new();

        assert!(!state.should_ignore_window("Firefox", None, "Window", None, Some("AXUnknown")));
        assert!(!state.should_ignore_window("Safari", None, "Window", None, None));
    }

    #[test]
    fn test_swap_window_next() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.focused = Some(100);

        let display = state.displays.get(&1).unwrap();
        let initial_order = display.tag_orders.get(&1).cloned().unwrap_or_default();

        let result = state.swap_window(Direction::Next);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), 1);

        let display = state.displays.get(&1).unwrap();
        let new_order = display.tag_orders.get(&1).cloned().unwrap_or_default();

        let old_100_idx = initial_order.iter().position(|&id| id == 100).unwrap();
        let new_100_idx = new_order.iter().position(|&id| id == 100).unwrap();

        assert_ne!(old_100_idx, new_100_idx);
    }

    #[test]
    fn test_swap_window_prev() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.focused = Some(101);

        let result = state.swap_window(Direction::Prev);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), 1);
    }

    #[test]
    fn test_swap_window_floating_does_nothing() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.windows.get_mut(&100).unwrap().is_floating = true;
        state.focused = Some(100);

        let result = state.swap_window(Direction::Next);
        assert!(result.is_none());
    }

    #[test]
    fn test_swap_window_fullscreen_does_nothing() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.windows.get_mut(&100).unwrap().is_fullscreen = true;
        state.focused = Some(100);

        let result = state.swap_window(Direction::Next);
        assert!(result.is_none());
    }

    #[test]
    fn test_swap_window_single_visible_does_nothing() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 0.0, 0.0, 960.0, 1080.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        let result = state.swap_window(Direction::Next);
        assert!(result.is_none());
    }

    #[test]
    fn test_swap_window_directional_right() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.focused = Some(100);

        let result = state.swap_window(Direction::Right);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), 1);

        let display = state.displays.get(&1).unwrap();
        let order = display.tag_orders.get(&1).unwrap();
        let idx_100 = order.iter().position(|&id| id == 100).unwrap();
        let idx_101 = order.iter().position(|&id| id == 101).unwrap();

        assert!(idx_101 < idx_100);
    }

    #[test]
    fn test_swap_persists_across_tag_switch() {
        // Regression test for issue #168: window-swap order must survive tag switches.
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        // All three windows (100, 101, 102) are on tag 1 by default
        state.focused = Some(100);
        // Swap 100 ↔ 101 in the stack (forward)
        let result = state.swap_window(Direction::Next);
        assert!(result.is_some());

        let order_after_swap = state
            .displays
            .get(&1)
            .unwrap()
            .tag_orders
            .get(&1)
            .cloned()
            .unwrap();
        // Find indices to verify 101 came before 100 after the swap
        let idx_100 = order_after_swap.iter().position(|&id| id == 100).unwrap();
        let idx_101 = order_after_swap.iter().position(|&id| id == 101).unwrap();
        assert!(idx_101 < idx_100);

        // Switch to tag 2 (empty), then back to tag 1
        state.view_tags(0b0010);
        state.view_tags(0b0001);

        // tag_orders[1] should be unchanged: swap persisted
        let order_after_round_trip = state
            .displays
            .get(&1)
            .unwrap()
            .tag_orders
            .get(&1)
            .cloned()
            .unwrap();
        assert_eq!(order_after_swap, order_after_round_trip);
    }

    #[test]
    fn test_swap_no_op_when_no_shared_tag() {
        // visible_tags = 0b011 (tags 1+2). Window 100 only on tag 1, window 101 only on tag 2.
        // They are both visible but share no tag → swap_window should be a no-op.
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "A", 0.0, 0.0, 960.0, 1080.0),
                create_test_window(101, 1001, "B", 960.0, 0.0, 960.0, 1080.0),
            ])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);

        // Reassign tags so they don't overlap
        state.windows.get_mut(&100).unwrap().tags = Tag::from_mask(0b0001);
        state.windows.get_mut(&101).unwrap().tags = Tag::from_mask(0b0010);
        // Rebuild tag_orders to reflect the new tag layout
        let display = state.displays.get_mut(&1).unwrap();
        display.tag_orders.clear();
        display.tag_orders.insert(1, vec![100]);
        display.tag_orders.insert(2, vec![101]);
        display.visible_tags = Tag::from_mask(0b0011);

        state.focused = Some(100);
        let result = state.swap_window(Direction::Next);
        assert!(result.is_none());
    }

    #[test]
    fn test_swap_in_multiple_shared_tags() {
        // Both windows are on tags 1 AND 2. Swap must be reflected in BOTH tag_orders.
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "A", 0.0, 0.0, 960.0, 1080.0),
                create_test_window(101, 1001, "B", 960.0, 0.0, 960.0, 1080.0),
            ])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);

        // Assign both windows to tags 1+2
        let combined = Tag::from_mask(0b0011);
        state.windows.get_mut(&100).unwrap().tags = combined;
        state.windows.get_mut(&101).unwrap().tags = combined;
        let display = state.displays.get_mut(&1).unwrap();
        display.tag_orders.clear();
        display.tag_orders.insert(1, vec![100, 101]);
        display.tag_orders.insert(2, vec![100, 101]);
        display.visible_tags = Tag::from_mask(0b0001);

        state.focused = Some(100);
        let result = state.swap_window(Direction::Next);
        assert!(result.is_some());

        let display = state.displays.get(&1).unwrap();
        assert_eq!(display.tag_orders.get(&1).unwrap(), &vec![101, 100]);
        assert_eq!(display.tag_orders.get(&2).unwrap(), &vec![101, 100]);
    }

    #[test]
    fn test_add_to_tag_orders_multi_tag_window() {
        // A window with tags 0b011 should appear in both tag_orders[1] and tag_orders[2].
        use layout::add_to_tag_orders;

        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)]);
        let mut state = State::new();
        state.sync_all(&ws);

        add_to_tag_orders(&mut state, 200, 1, Tag::from_mask(0b0011));

        let display = state.displays.get(&1).unwrap();
        assert!(display.tag_orders.get(&1).unwrap().contains(&200));
        assert!(display.tag_orders.get(&2).unwrap().contains(&200));
    }

    #[test]
    fn test_update_tag_orders_on_tag_change() {
        // move_focused_to_tags should remove the window from old tag_orders and append to new ones.
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "A", 0.0, 0.0, 960.0, 1080.0,
            )])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);

        // Initial: window 100 is on tag 1 (default)
        assert!(state
            .displays
            .get(&1)
            .unwrap()
            .tag_orders
            .get(&1)
            .unwrap()
            .contains(&100));

        // Move to tag 2 only
        state.move_focused_to_tags(0b0010);

        let display = state.displays.get(&1).unwrap();
        assert!(
            display.tag_orders.get(&1).is_none()
                || !display.tag_orders.get(&1).unwrap().contains(&100)
        );
        assert!(display.tag_orders.get(&2).unwrap().contains(&100));
    }

    #[test]
    fn test_visible_picks_up_stragglers() {
        // Resilience: a window present in state.windows that matches visible_tags
        // must appear in visible_windows_on_display even when it is NOT in tag_orders.
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        // Wipe tag_orders entirely to simulate inconsistent state
        state.displays.get_mut(&1).unwrap().tag_orders.clear();

        let visible = state.visible_windows_on_display(1);
        let visible_ids: Vec<WindowId> = visible.iter().map(|w| w.id).collect();
        // All three windows from setup_mock_system are on tag 1 and visible
        assert!(visible_ids.contains(&100));
        assert!(visible_ids.contains(&101));
        assert!(visible_ids.contains(&102));
    }

    #[test]
    fn test_swap_auto_registers_in_tag_orders() {
        // Resilience: even when neither focused nor target is in tag_orders,
        // swap_window must auto-register and perform the swap.
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        // Wipe tag_orders
        state.displays.get_mut(&1).unwrap().tag_orders.clear();

        state.focused = Some(100);
        let result = state.swap_window(Direction::Next);
        assert!(result.is_some());

        let order = state
            .displays
            .get(&1)
            .unwrap()
            .tag_orders
            .get(&1)
            .cloned()
            .unwrap();
        // 100 and the next stack window (find_swap_target_stack chooses by
        // tag-order; with empty tag_orders the visible list is WindowID-ascending,
        // so Next from 100 yields 101). Both must now be present in tag_orders
        // and 101 should precede 100 after the swap.
        assert!(order.contains(&100));
        assert!(order.contains(&101));
        let idx_100 = order.iter().position(|&id| id == 100).unwrap();
        let idx_101 = order.iter().position(|&id| id == 101).unwrap();
        assert!(idx_101 < idx_100);
    }

    #[test]
    fn test_rule_tag_change_window_visible_after_view_tags() {
        // Regression test for the issue observed in the daemon: a window whose
        // tags were mutated directly (as rules do) must still appear in
        // visible_windows_on_display after switching to the new tag.
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        // Simulate a rule mutating window.tags directly (no tag_orders sync).
        // Window 100 moved from tag 1 to tag 2.
        state.windows.get_mut(&100).unwrap().tags = Tag::from_mask(0b0010);

        // Switch the display to view tag 2.
        state.view_tags(0b0010);

        // Window 100 must be visible despite not being in tag_orders[2].
        let visible_ids: Vec<WindowId> = state
            .visible_windows_on_display(1)
            .iter()
            .map(|w| w.id)
            .collect();
        assert!(
            visible_ids.contains(&100),
            "window 100 should be visible on tag 2 (visible={:?})",
            visible_ids
        );
    }

    #[test]
    fn test_set_focused_records_last_focused_per_tag() {
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);
        // visible_tags defaults to tag 1; all windows have tag 1
        state.set_focused(Some(101));

        let entry = state
            .displays
            .get(&1)
            .unwrap()
            .last_focused_per_tag
            .get(&1)
            .copied();
        assert!(entry.is_some());
        assert_eq!(entry.unwrap().0, 101);
    }

    #[test]
    fn test_set_focused_multi_tag_intersection() {
        // Window with tags 1+2, display visible_tags 1+2 → record for both bits.
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        state.windows.get_mut(&101).unwrap().tags = Tag::from_mask(0b0011);
        state.displays.get_mut(&1).unwrap().visible_tags = Tag::from_mask(0b0011);

        state.set_focused(Some(101));

        let display = state.displays.get(&1).unwrap();
        let entry1 = display.last_focused_per_tag.get(&1).copied().unwrap();
        let entry2 = display.last_focused_per_tag.get(&2).copied().unwrap();
        assert_eq!(entry1.0, 101);
        assert_eq!(entry2.0, 101);
        // Timestamps recorded in the same call should be equal.
        assert_eq!(entry1.1, entry2.1);
    }

    #[test]
    fn test_set_focused_skips_when_no_intersection() {
        // Window tags don't intersect display.visible_tags → no entry written
        // for this specific focus event (existing entries unaffected).
        let ws = setup_mock_system();
        let mut state = State::new();
        state.sync_all(&ws);

        // Clear any entries written by sync_all -> set_focused(100).
        state
            .displays
            .get_mut(&1)
            .unwrap()
            .last_focused_per_tag
            .clear();

        // Window 101 only has tag 3; visible_tags stays at tag 1 (no intersect).
        state.windows.get_mut(&101).unwrap().tags = Tag::from_mask(0b0100);
        state.set_focused(Some(101));

        assert!(state
            .displays
            .get(&1)
            .unwrap()
            .last_focused_per_tag
            .is_empty());
    }

    #[test]
    fn test_record_frame_write_marks_window() {
        let mut state = State::new();
        assert!(!state.should_suppress_frame_write(42));
        state.record_frame_write(42);
        assert!(state.should_suppress_frame_write(42));
    }

    #[test]
    fn test_should_suppress_frame_write_returns_false_for_unrecorded() {
        let state = State::new();
        assert!(!state.should_suppress_frame_write(42));
    }

    #[test]
    fn test_should_suppress_frame_write_expires() {
        let mut state = State::new();
        // Backdate the entry beyond the suppression window
        state.recent_frame_writes.insert(
            42,
            Instant::now() - Duration::from_millis((FRAME_WRITE_SUPPRESS_MS + 100) as u64),
        );
        assert!(!state.should_suppress_frame_write(42));
    }

    #[test]
    fn test_sync_skips_frame_update_during_suppression() {
        // Set up: window 100 at (0,0). State expects new position (500, 500)
        // (programmatically set by us). macOS still reports (0,0).
        // After sync, state.frame should remain (500, 500), not regress to (0,0).
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "App", 0.0, 0.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);

        // Simulate retile: we just programmatically set the frame to (500, 500).
        state.windows.get_mut(&100).unwrap().frame = Rect {
            x: 500,
            y: 500,
            width: 800,
            height: 600,
        };
        state.record_frame_write(100);

        // macOS hasn't caught up — sync still sees the old (0, 0). Trigger sync.
        state.sync_all(&ws);

        // state.frame must NOT be reverted to (0, 0).
        let f = state.windows.get(&100).unwrap().frame;
        assert_eq!((f.x, f.y), (500, 500), "frame must remain at our value");
    }

    #[test]
    fn test_sync_updates_frame_after_suppression_expires() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "App", 0.0, 0.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);

        // Programmatically set frame to (500, 500) and backdate the record so
        // the suppression window has elapsed.
        state.windows.get_mut(&100).unwrap().frame = Rect {
            x: 500,
            y: 500,
            width: 800,
            height: 600,
        };
        state.recent_frame_writes.insert(
            100,
            Instant::now() - Duration::from_millis((FRAME_WRITE_SUPPRESS_MS + 100) as u64),
        );

        // macOS reports (0, 0). sync should now accept it.
        state.sync_all(&ws);

        let f = state.windows.get(&100).unwrap().frame;
        assert_eq!((f.x, f.y), (0, 0));
    }

    #[test]
    fn test_float_nofloat_first_match_wins() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: None,
                app_id: Some(GlobPattern::new("org.mozilla.firefox")),
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("AXStandardWindow")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::NoFloat,
        });

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: None,
                app_id: Some(GlobPattern::new("org.mozilla.firefox")),
                title: Some(GlobPattern::new("*")),
                ax_id: None,
                subrole: None,
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Float,
        });

        let ext = ExtendedWindowAttributes {
            ax_id: None,
            subrole: Some("AXStandardWindow".to_string()),
            window_level: 0,
            ..Default::default()
        };
        let result = state.apply_rules_to_window_extended(
            "Firefox",
            Some("org.mozilla.firefox"),
            "Some Title",
            &ext,
        );
        assert_eq!(result.is_floating, Some(false));

        let ext_unknown = ExtendedWindowAttributes {
            ax_id: None,
            subrole: Some("AXUnknown".to_string()),
            window_level: 0,
            ..Default::default()
        };
        let result_unknown = state.apply_rules_to_window_extended(
            "Firefox",
            Some("org.mozilla.firefox"),
            "Dropdown",
            &ext_unknown,
        );
        assert_eq!(result_unknown.is_floating, Some(true));
    }

    #[test]
    fn test_nofloat_rule_sets_floating_false() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Terminal")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::NoFloat,
        });

        let ext = ExtendedWindowAttributes::default();
        let result = state.apply_rules_to_window_extended("Terminal", None, "Window", &ext);

        assert_eq!(result.is_floating, Some(false));
    }

    #[test]
    fn test_no_float_rules_returns_none() {
        let state = State::new();

        let ext = ExtendedWindowAttributes::default();
        let result = state.apply_rules_to_window_extended("Safari", None, "Window", &ext);

        assert_eq!(result.is_floating, None);
    }

    #[test]
    fn test_non_normal_layer_window_not_managed_by_default() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window_with_layer(
                100, 1000, "Raycast", 100.0, 100.0, 800.0, 600.0, 8,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);

        assert!(state.windows.is_empty());
    }

    #[test]
    fn test_non_normal_layer_window_managed_with_float_rule() {
        use yashiki_ipc::{GlobPattern, WindowLevel, WindowLevelOther};

        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window_with_layer(
                100, 1000, "Raycast", 100.0, 100.0, 800.0, 600.0, 8,
            )]);

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Raycast")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: Some(WindowLevel::Other(WindowLevelOther::Other)),
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Float,
        });

        state.sync_all(&ws);
        state.apply_rules_to_new_window(100);

        assert_eq!(state.windows.len(), 1);
        let window = state.windows.get(&100).unwrap();
        assert!(window.is_floating);
    }

    #[test]
    fn test_non_normal_layer_window_managed_with_tags_rule() {
        use yashiki_ipc::{GlobPattern, WindowLevel, WindowLevelOther};

        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window_with_layer(
                100, 1000, "Raycast", 100.0, 100.0, 800.0, 600.0, 8,
            )]);

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Raycast")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: Some(WindowLevel::Other(WindowLevelOther::Other)),
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Tags { tags: 2 },
        });

        state.sync_all(&ws);
        state.apply_rules_to_new_window(100);

        assert_eq!(state.windows.len(), 1);
        let window = state.windows.get(&100).unwrap();
        assert!(window.is_floating);
        assert_eq!(window.tags.mask(), 2);
    }

    #[test]
    fn test_non_normal_layer_window_can_be_tiled_with_no_float() {
        use yashiki_ipc::{GlobPattern, WindowLevel, WindowLevelOther};

        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window_with_layer(
                100, 1000, "Raycast", 100.0, 100.0, 800.0, 600.0, 8,
            )]);

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Raycast")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: Some(WindowLevel::Other(WindowLevelOther::Other)),
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::NoFloat,
        });

        state.sync_all(&ws);
        state.apply_rules_to_new_window(100);

        assert_eq!(state.windows.len(), 1);
        let window = state.windows.get(&100).unwrap();
        assert!(!window.is_floating);
    }

    #[test]
    fn test_normal_layer_window_managed_as_usual() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.windows.len(), 1);
        let window = state.windows.get(&100).unwrap();
        assert!(!window.is_floating);
    }

    #[test]
    fn test_non_normal_layer_window_ignored_with_ignore_rule() {
        use yashiki_ipc::{GlobPattern, WindowLevel, WindowLevelOther};

        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window_with_layer(
                100, 1000, "Raycast", 100.0, 100.0, 800.0, 600.0, 8,
            )]);

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Raycast")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: Some(WindowLevel::Other(WindowLevelOther::Other)),
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Float,
        });
        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Raycast")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: Some(WindowLevel::Other(WindowLevelOther::Other)),
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);

        assert!(state.windows.is_empty());
    }

    #[test]
    fn test_non_normal_layer_window_not_matched_by_rule_without_window_level() {
        use yashiki_ipc::GlobPattern;

        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window_with_layer(
                100, 1000, "Ghostty", 100.0, 100.0, 800.0, 600.0, 3,
            )]);

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Ghostty")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Tags { tags: 1 },
        });

        state.sync_all(&ws);

        // Rule without --window-level should NOT match non-normal layer windows
        assert!(state.windows.is_empty());
    }

    #[test]
    fn test_apply_rules_defaults_to_float_for_non_normal_layer() {
        let state = State::new();

        let ext = ExtendedWindowAttributes {
            window_level: 8,
            ..Default::default()
        };
        let result = state.apply_rules_to_window_extended("Raycast", None, "Window", &ext);

        assert_eq!(result.is_floating, Some(true));
    }

    #[test]
    fn test_apply_rules_normal_layer_no_default_float() {
        let state = State::new();

        let ext = ExtendedWindowAttributes {
            window_level: 0,
            ..Default::default()
        };
        let result = state.apply_rules_to_window_extended("Safari", None, "Window", &ext);

        assert_eq!(result.is_floating, None);
    }

    #[test]
    fn test_send_to_output_visible_on_target() {
        // Window tags match target display's visible_tags
        // → Window should stay visible, no hide moves
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Both displays show tag 1 (default), window has tag 1
        assert_eq!(state.windows.get(&100).unwrap().tags.mask(), 1);
        assert_eq!(state.displays.get(&1).unwrap().visible_tags.mask(), 1);
        assert_eq!(state.displays.get(&2).unwrap().visible_tags.mask(), 1);

        let result = state.send_to_output(OutputDirection::Next);
        assert!(result.is_some());

        let result = result.unwrap();
        assert_eq!(result.source_display_id, 1);
        assert_eq!(result.target_display_id, 2);
        // Window should stay visible - no hide moves needed
        assert!(result.window_moves.is_empty());

        // Window should be on target display
        assert_eq!(state.windows.get(&100).unwrap().display_id, 2);
        // Window should not be hidden
        assert!(!state.windows.get(&100).unwrap().is_hidden());
    }

    #[test]
    fn test_send_to_output_hidden_on_target() {
        // Window tags don't match target display's visible_tags
        // → Window should be hidden (moves generated)
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Move window to tag 2
        state.windows.get_mut(&100).unwrap().tags = Tag::new(2);

        // Display 1 shows tag 2, Display 2 shows tag 1
        state.displays.get_mut(&1).unwrap().visible_tags = Tag::new(2);
        state.displays.get_mut(&2).unwrap().visible_tags = Tag::new(1);

        let result = state.send_to_output(OutputDirection::Next);
        assert!(result.is_some());

        let result = result.unwrap();
        assert_eq!(result.source_display_id, 1);
        assert_eq!(result.target_display_id, 2);
        // Window should be hidden - hide move generated
        assert_eq!(result.window_moves.len(), 1);
        assert_eq!(result.window_moves[0].window_id, 100);

        // Window should be on target display
        assert_eq!(state.windows.get(&100).unwrap().display_id, 2);
        // Window should be hidden (saved_frame is Some)
        assert!(state.windows.get(&100).unwrap().is_hidden());
    }

    #[test]
    fn test_send_to_output_updates_tag_orders() {
        // Verify tag_orders is updated on both displays
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        let in_tag_orders = |state: &State, display_id: DisplayId, window_id: WindowId| -> bool {
            state
                .displays
                .get(&display_id)
                .and_then(|d| d.tag_orders.get(&1))
                .map(|order| order.contains(&window_id))
                .unwrap_or(false)
        };

        // Window 100 is on display 1, window 101 is on display 2
        assert!(in_tag_orders(&state, 1, 100));
        assert!(in_tag_orders(&state, 2, 101));

        let result = state.send_to_output(OutputDirection::Next);
        assert!(result.is_some());

        // Window 100 should be removed from display 1's tag order and added to display 2's
        assert!(!in_tag_orders(&state, 1, 100));
        assert!(in_tag_orders(&state, 2, 100));
    }

    #[test]
    fn test_send_to_output_already_hidden_becomes_visible() {
        // Window is already hidden on source display, becomes visible on target display
        // → Window should be shown with correct target display position
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Window has tag 2, display 1 shows tag 1 → window is hidden
        state.windows.get_mut(&100).unwrap().tags = Tag::new(2);
        state.displays.get_mut(&1).unwrap().visible_tags = Tag::new(1);
        state.displays.get_mut(&2).unwrap().visible_tags = Tag::new(2);

        // Hide the window on display 1
        let _hide_moves = state.compute_layout_changes(1);
        assert!(state.windows.get(&100).unwrap().is_hidden());

        // Now send to output - target display shows tag 2, so window should become visible
        let result = state.send_to_output(OutputDirection::Next);
        assert!(result.is_some());

        let result = result.unwrap();
        // Window should be shown - show move generated
        assert_eq!(result.window_moves.len(), 1);
        let show_move = &result.window_moves[0];
        assert_eq!(show_move.window_id, 100);
        // The new position should be on target display (x >= 1920), not source display
        assert!(
            show_move.new_x >= 1920,
            "Window should be shown on target display (x={})",
            show_move.new_x
        );

        // Window should no longer be hidden
        assert!(!state.windows.get(&100).unwrap().is_hidden());
    }

    #[test]
    fn test_send_to_output_does_not_change_focused_display() {
        // send_to_output should NOT change focused_display (River-style)
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);
        state.focused_display = 1;

        let result = state.send_to_output(OutputDirection::Next);
        assert!(result.is_some());

        // Window moved to display 2
        assert_eq!(state.windows.get(&100).unwrap().display_id, 2);
        // But focused_display should remain on display 1
        assert_eq!(state.focused_display, 1);
    }

    #[test]
    fn test_per_display_hide_position_single_display() {
        // Single display should use bottom-right corner
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![]);

        let mut state = State::new();
        state.sync_all(&ws);

        // Test with 800x600 window
        let (x, y) = compute_hide_position_for_display(&state, 1, 800, 600);
        // Bottom-right corner: (1920-1, 1080-1) = (1919, 1079)
        // Window extends right & down from this point, staying off-screen
        assert_eq!(x, 1919);
        assert_eq!(y, 1079);
    }

    #[test]
    fn test_per_display_hide_position_horizontal_layout() {
        // Horizontal layout: display 1 (left), display 2 (right)
        // Display 1: has right-adjacent display, window at bottom-right would extend into display 2
        // Display 2: no right-adjacent display, bottom-right is safe
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![]);

        let mut state = State::new();
        state.sync_all(&ws);

        // Test with 800x600 window
        // Display 1 (left): has right-adjacent, so bottom-right is unsafe
        // Falls back to bottom-left: (0 - 800 + 1, 1079) = (-799, 1079)
        // Window extends right from -799, so only 1px (at x=0) is visible on display
        let (x1, y1) = compute_hide_position_for_display(&state, 1, 800, 600);
        assert_eq!(x1, -799); // Bottom-left x with offset
        assert_eq!(y1, 1079); // Bottom-left y

        // Display 2 (right): no right-adjacent, bottom-right (3839, 1079) is safe
        let (x2, y2) = compute_hide_position_for_display(&state, 2, 800, 600);
        assert_eq!(x2, 3839); // 1920 + 1920 - 1
        assert_eq!(y2, 1079);
    }

    #[test]
    fn test_per_display_hide_position_vertical_layout() {
        // Vertical layout: display 1 (top), display 2 (bottom)
        // Display 1: has bottom-adjacent display, window at bottom corners would extend into display 2
        // Display 2: no bottom-adjacent display, bottom-right is safe
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 0.0, 1080.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![]);

        let mut state = State::new();
        state.sync_all(&ws);

        // Test with 800x600 window
        // Display 1 (top): has bottom-adjacent, so bottom-right and bottom-left are unsafe
        // Falls back to top-right: (1919, 0 - 600 + 1) = (1919, -599)
        // Window extends down from -599, so only 1px (at y=0) is visible on display
        let (x1, y1) = compute_hide_position_for_display(&state, 1, 800, 600);
        assert_eq!(x1, 1919); // Top-right x
        assert_eq!(y1, -599); // Top-right y with offset

        // Display 2 (bottom): no bottom-adjacent, bottom-right (1919, 2159) is safe
        let (x2, y2) = compute_hide_position_for_display(&state, 2, 800, 600);
        assert_eq!(x2, 1919);
        assert_eq!(y2, 2159); // 1080 + 1080 - 1
    }

    #[test]
    fn test_per_display_hide_position_different_sizes() {
        // Main display (1920x1080), secondary display (1440x900) to the right
        // y ranges overlap (0-1080 vs 0-900), so they are adjacent
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1440.0, 900.0),
            ])
            .with_windows(vec![]);

        let mut state = State::new();
        state.sync_all(&ws);

        // Test with 800x600 window
        // Display 1: has right-adjacent (y ranges 0-1080 and 0-900 overlap)
        // bottom-right is unsafe, falls back to bottom-left: (0 - 800 + 1, 1079) = (-799, 1079)
        let (x1, y1) = compute_hide_position_for_display(&state, 1, 800, 600);
        assert_eq!(x1, -799); // Bottom-left x with offset
        assert_eq!(y1, 1079); // Bottom-left y

        // Display 2: no right-adjacent, bottom-right (3359, 899) is safe
        let (x2, y2) = compute_hide_position_for_display(&state, 2, 800, 600);
        assert_eq!(x2, 3359); // 1920 + 1440 - 1
        assert_eq!(y2, 899);
    }

    #[test]
    fn test_windows_hidden_to_their_own_display() {
        // Windows on different displays should be hidden to their respective display's hide position
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Window 100 is on display 1, window 101 is on display 2
        assert_eq!(state.windows.get(&100).unwrap().display_id, 1);
        assert_eq!(state.windows.get(&101).unwrap().display_id, 2);

        // Switch display 1 to tag 2 (windows have tag 1)
        let moves = state.view_tags_on_display(2, 1);

        // Only window 100 should be hidden (it's on display 1)
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].window_id, 100);
        // Should be hidden to display 1's hide position (-799, 1079) - bottom-left with offset
        // because display 1 has right-adjacent display 2
        // Window is 800x600, so offset x = 0 - 800 + 1 = -799
        assert_eq!(moves[0].new_x, -799);
        assert_eq!(moves[0].new_y, 1079);

        // Switch display 2 to tag 2
        let moves2 = state.view_tags_on_display(2, 2);

        // Window 101 should be hidden to display 2's hide position (3839, 1079)
        assert_eq!(moves2.len(), 1);
        assert_eq!(moves2[0].window_id, 101);
        assert_eq!(moves2[0].new_x, 3839);
        assert_eq!(moves2[0].new_y, 1079);
    }

    #[test]
    fn test_orphan_tracking_on_display_removal() {
        // When a display is removed, windows on that display should be orphaned
        // and their original display should be tracked in orphaned_from
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);

        // Window 101 is on display 2
        assert_eq!(state.windows.get(&101).unwrap().display_id, 2);
        assert_eq!(state.windows.get(&101).unwrap().orphaned_from, None);

        // Remove display 2
        let ws2 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        // Window 101 should now be on display 1 (fallback) with orphaned_from = Some(2)
        assert_eq!(state.windows.get(&101).unwrap().display_id, 1);
        assert_eq!(state.windows.get(&101).unwrap().orphaned_from, Some(2));

        // Window 100 should not be affected (was already on display 1)
        assert_eq!(state.windows.get(&100).unwrap().display_id, 1);
        assert_eq!(state.windows.get(&100).unwrap().orphaned_from, None);
    }

    #[test]
    fn test_orphan_restoration_on_display_return() {
        // When a display returns, orphaned windows should be restored to their original display
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);

        // Remove display 2
        let ws2 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 100.0, 100.0, 800.0, 600.0), // macOS moves it
            ])
            .with_focused(Some(100));

        state
            .handle_display_change(&ws2)
            .expect("display configuration changed");
        assert_eq!(state.windows.get(&101).unwrap().display_id, 1);
        assert_eq!(state.windows.get(&101).unwrap().orphaned_from, Some(2));

        // Bring display 2 back
        let ws3 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 100.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let result = state
            .handle_display_change(&ws3)
            .expect("display configuration changed");

        // Window 101 should be restored to display 2
        assert_eq!(state.windows.get(&101).unwrap().display_id, 2);
        assert_eq!(state.windows.get(&101).unwrap().orphaned_from, None);

        // Both displays should be retiled
        assert!(result.displays_to_retile.contains(&1));
        assert!(result.displays_to_retile.contains(&2));
    }

    #[test]
    fn test_visible_tags_restoration_on_display_return() {
        // When a display returns, its visible_tags should be restored
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![])
            .with_focused(None);

        let mut state = State::new();
        state.sync_all(&ws1);

        // Set display 2 to tag 4
        state.displays.get_mut(&2).unwrap().visible_tags = Tag::new(3); // tag 3

        // Remove display 2
        let ws2 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![])
            .with_focused(None);

        state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        // visible_tags should be saved
        assert_eq!(state.saved_display_tags.get(&2), Some(&Tag::new(3)));

        // Bring display 2 back
        let ws3 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![])
            .with_focused(None);

        state
            .handle_display_change(&ws3)
            .expect("display configuration changed");

        // visible_tags should be restored to tag 3
        assert_eq!(state.displays.get(&2).unwrap().visible_tags, Tag::new(3));
        // saved_display_tags should be cleared after restoration
        assert!(state.saved_display_tags.get(&2).is_none());
    }

    #[test]
    fn test_orphan_state_cleared_on_intentional_move() {
        // When user intentionally moves a window via send_to_output, orphan state should be cleared
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Manually set orphaned_from to simulate a previous orphan state
        state.windows.get_mut(&100).unwrap().orphaned_from = Some(2);

        // User sends window to next output
        let result = state.send_to_output(OutputDirection::Next);
        assert!(result.is_some());

        // orphaned_from should be cleared (user intentionally moved it)
        assert_eq!(state.windows.get(&100).unwrap().orphaned_from, None);
        assert_eq!(state.windows.get(&100).unwrap().display_id, 2);
    }

    #[test]
    fn test_rapid_display_reconnect_preserves_window_position() {
        // Simulates sleep/wake: display removed then quickly re-added
        // Window should end up on its original display
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);

        // Step 1: Sleep - display 2 disconnects
        let ws2 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 100.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        // Verify window 101 is orphaned
        assert_eq!(state.windows.get(&101).unwrap().display_id, 1);
        assert_eq!(state.windows.get(&101).unwrap().orphaned_from, Some(2));

        // Step 2: Wake - display 2 reconnects
        // Note: macOS might have moved the window to display 1 physically,
        // but the orphaned_from tracking should still restore it
        let ws3 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                // Window 101 is still physically on display 1 (macOS didn't move it back)
                create_test_window(101, 1001, "Terminal", 100.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let result = state
            .handle_display_change(&ws3)
            .expect("display configuration changed");

        // Window 101 should be restored to display 2
        assert_eq!(state.windows.get(&101).unwrap().display_id, 2);
        assert_eq!(state.windows.get(&101).unwrap().orphaned_from, None);

        // Both displays should need retiling
        assert!(result.displays_to_retile.contains(&1));
        assert!(result.displays_to_retile.contains(&2));
    }

    #[test]
    fn test_multi_stage_orphan_preserves_original_display() {
        // Tests that when a window is orphaned multiple times (e.g., multiple displays disconnect),
        // the original orphaned_from value is preserved
        let ws1 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
                create_test_display(3, 3840.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 4000.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws1);

        // Window is on display 3
        assert_eq!(state.windows.get(&100).unwrap().display_id, 3);
        assert_eq!(state.windows.get(&100).unwrap().orphaned_from, None);

        // Remove display 3 - window moves to display 2 (or 1 as fallback)
        // For this test, let's assume the main display is display 1
        let ws2 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        state
            .handle_display_change(&ws2)
            .expect("display configuration changed");

        // Window should be on fallback display (1) with orphaned_from = 3
        assert_eq!(state.windows.get(&100).unwrap().display_id, 1);
        assert_eq!(state.windows.get(&100).unwrap().orphaned_from, Some(3));

        // Now remove display 2 as well - this should NOT change orphaned_from
        // because the window is already orphaned from display 3
        let ws3 = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        state
            .handle_display_change(&ws3)
            .expect("display configuration changed");

        // Window is still on display 1, orphaned_from should still be 3 (not 1)
        assert_eq!(state.windows.get(&100).unwrap().display_id, 1);
        assert_eq!(state.windows.get(&100).unwrap().orphaned_from, Some(3));

        // When display 3 comes back, window should be restored
        let ws4 = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(3, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        state
            .handle_display_change(&ws4)
            .expect("display configuration changed");

        // Window should be restored to display 3
        assert_eq!(state.windows.get(&100).unwrap().display_id, 3);
        assert_eq!(state.windows.get(&100).unwrap().orphaned_from, None);
    }

    #[test]
    fn test_remove_windows_for_pid_removes_all_windows() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "App", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1000, "App", 100.0, 100.0, 800.0, 600.0),
                create_test_window(102, 1001, "Other", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 3);

        let changed = state.remove_windows_for_pid(1000);

        assert!(changed);
        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&102));
        assert!(!state.windows.contains_key(&100));
        assert!(!state.windows.contains_key(&101));
    }

    #[test]
    fn test_remove_windows_for_pid_clears_focus() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "App", 0.0, 0.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.focused, Some(100));

        state.remove_windows_for_pid(1000);

        assert_eq!(state.focused, None);
    }

    #[test]
    fn test_remove_windows_for_pid_returns_false_when_no_windows() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "App", 0.0, 0.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        let changed = state.remove_windows_for_pid(9999);

        assert!(!changed);
        assert_eq!(state.windows.len(), 1);
    }

    #[test]
    fn test_remove_windows_for_pid_updates_tag_orders() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "App", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1000, "App", 100.0, 100.0, 800.0, 600.0),
                create_test_window(102, 1001, "Other", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Verify initial tag_orders for default tag (1)
        let display = state.displays.get(&1).unwrap();
        let order = display.tag_orders.get(&1).cloned().unwrap_or_default();
        assert!(order.contains(&100));
        assert!(order.contains(&101));
        assert!(order.contains(&102));

        state.remove_windows_for_pid(1000);

        // Verify tag_orders is updated
        let display = state.displays.get(&1).unwrap();
        let order = display.tag_orders.get(&1).cloned().unwrap_or_default();
        assert!(!order.contains(&100));
        assert!(!order.contains(&101));
        assert!(order.contains(&102));
    }

    #[test]
    fn test_ignored_window_becomes_managed_when_attributes_change() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        // Setup: window with subrole=None matches ignore rule
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        // Set extended attributes with subrole=None to match ignore rule
        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                close_button: ButtonInfo::new(true, Some(true)),
                fullscreen_button: ButtonInfo::new(true, Some(true)),
                minimize_button: ButtonInfo::new(true, Some(true)),
                zoom_button: ButtonInfo::new(true, Some(true)),
                ..Default::default()
            },
        );

        let mut state = State::new();

        // Add rule: ignore Firefox windows with subrole=none
        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        // Initial sync - window should be ignored
        state.sync_all(&ws);

        assert!(state.windows.is_empty());
        assert!(state.ignored_windows.contains_key(&100));

        // Now change attributes - subrole becomes AXStandardWindow
        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: Some("AXStandardWindow".to_string()),
                window_level: 0,
                close_button: ButtonInfo::new(true, Some(true)),
                fullscreen_button: ButtonInfo::new(true, Some(true)),
                minimize_button: ButtonInfo::new(true, Some(true)),
                zoom_button: ButtonInfo::new(true, Some(true)),
                ..Default::default()
            },
        );

        // Sync again - window should now be managed
        let (changed, new_ids, _) = state.sync_pid(&ws, 1000);

        assert!(changed);
        assert!(new_ids.contains(&100));
        assert!(state.windows.contains_key(&100));
        assert!(!state.ignored_windows.contains_key(&100));
    }

    #[test]
    fn test_ignored_window_stays_ignored_if_rule_still_matches() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);

        assert!(state.windows.is_empty());
        assert!(state.ignored_windows.contains_key(&100));

        // Sync again without changing attributes
        let (changed, new_ids, _) = state.sync_pid(&ws, 1000);

        assert!(!changed);
        assert!(new_ids.is_empty());
        assert!(state.windows.is_empty());
        assert!(state.ignored_windows.contains_key(&100));
    }

    #[test]
    fn test_ignored_window_removed_when_closed() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);
        assert!(state.ignored_windows.contains_key(&100));

        // Age the ignored window past the grace period
        age_ignored_windows(&mut state);

        // Remove the window
        ws.remove_window(100);

        // Sync - ignored window should be removed
        let (changed, _, _) = state.sync_pid(&ws, 1000);

        assert!(!changed); // No managed windows changed
        assert!(state.ignored_windows.is_empty());
    }

    #[test]
    fn test_recently_ignored_window_protects_managed_window() {
        // Reproduces Firefox fullscreen transition issue:
        // 1. Firefox has a managed window (238)
        // 2. Fullscreen creates a new ignored window (8277) matching ignore rule
        // 3. On 2nd sync, managed window (238) disappears but ignored window still recent
        // 4. Managed window should NOT be removed (PID has recent ignored window)
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        // Setup: managed window and ignored window for same PID
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(238, 3902, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(8277, 3902, "Firefox", 0.0, 0.0, 1920.0, 1080.0),
            ]);

        // Window 238 has normal attributes (managed)
        ws.set_extended_attributes(
            238,
            ExtendedWindowAttributes {
                ax_id: Some("standard".to_string()),
                subrole: Some("AXStandardWindow".to_string()),
                window_level: 0,
                ..Default::default()
            },
        );

        // Window 8277 matches ignore rule (fullscreen window during transition)
        ws.set_extended_attributes(
            8277,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        // Add Firefox ignore rule for windows without ax_id and subrole
        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: Some(GlobPattern::new("none")),
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        // First sync: window 238 becomes managed, window 8277 becomes ignored
        state.sync_all(&ws);
        assert!(state.windows.contains_key(&238));
        assert!(state.ignored_windows.contains_key(&8277));

        // Simulate 2nd sync where managed window 238 disappears (fullscreen transition)
        // but ignored window 8277 is still recent (within grace period)
        ws.remove_window(238);

        // Sync - managed window 238 should NOT be removed because:
        // PID 3902 has a recently added ignored window (8277)
        let (changed, _, _) = state.sync_pid(&ws, 3902);

        // Window 238 should still exist (protected by grace period)
        assert!(state.windows.contains_key(&238));
        assert!(!changed); // No windows actually removed
    }

    #[test]
    fn test_ignored_window_not_removed_when_ax_inaccessible() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);
        assert!(state.ignored_windows.contains_key(&100));

        // Window disappears but AX is inaccessible (fullscreen transition)
        ws.remove_window(100);
        ws.set_ax_accessible(1000, false);

        // Sync - ignored window should NOT be removed
        let (_, _, _) = state.sync_pid(&ws, 1000);

        assert!(state.ignored_windows.contains_key(&100));
    }

    #[test]
    fn test_ignored_window_not_removed_when_ax_only() {
        // Window exists in AX API but not in get_on_screen_windows (transitioning)
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);
        assert!(state.ignored_windows.contains_key(&100));

        // Window disappears from on-screen list but still exists in AX API (transitioning)
        ws.remove_window(100);
        ws.add_ax_only_window(100, 1000);

        // Sync - ignored window should NOT be removed (exists in AX)
        let (_, _, _) = state.sync_pid(&ws, 1000);

        assert!(state.ignored_windows.contains_key(&100));
    }

    #[test]
    fn test_ignored_window_removed_when_truly_gone() {
        // Window does not exist in AX API and not in get_on_screen_windows (truly closed)
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);
        assert!(state.ignored_windows.contains_key(&100));

        // Age the ignored window past the grace period
        age_ignored_windows(&mut state);

        // Window disappears from both on-screen list and AX API (truly closed)
        ws.remove_window(100);
        // Not adding to ax_only_windows - window is truly gone

        // Sync - ignored window should be removed
        let (_, _, _) = state.sync_pid(&ws, 1000);

        assert!(!state.ignored_windows.contains_key(&100));
    }

    #[test]
    fn test_sync_with_window_infos_respects_window_level_ax_check_for_ignored() {
        // Test that sync_with_window_infos also respects window-level AX check for ignored windows
        use sync::sync_with_window_infos;
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Firefox", 200.0, 200.0, 800.0, 600.0),
            ]);

        // Both windows will be ignored
        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );
        ws.set_extended_attributes(
            101,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);
        assert!(state.ignored_windows.contains_key(&100));
        assert!(state.ignored_windows.contains_key(&101));

        // Age ignored windows past the grace period
        age_ignored_windows(&mut state);

        // Window 100 disappears but exists in AX, window 101 is truly closed
        ws.remove_window(100);
        ws.remove_window(101);
        ws.add_ax_only_window(100, 1000);

        // Get fresh window infos (empty now)
        let window_infos = ws.get_on_screen_windows();
        let (_, _) = sync_with_window_infos(&mut state, &ws, &window_infos);

        // Window 100 should remain (in AX), window 101 should be removed
        assert!(state.ignored_windows.contains_key(&100));
        assert!(!state.ignored_windows.contains_key(&101));
    }

    #[test]
    fn test_remove_windows_for_pid_also_removes_ignored() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 200.0, 200.0, 800.0, 600.0),
            ]);

        // Window 100 will be ignored, window 101 will be managed
        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: None,
                window_level: 0,
                ..Default::default()
            },
        );
        ws.set_extended_attributes(
            101,
            ExtendedWindowAttributes {
                ax_id: None,
                subrole: Some("AXStandardWindow".to_string()),
                window_level: 0,
                ..Default::default()
            },
        );

        let mut state = State::new();

        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("Firefox")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: Some(GlobPattern::new("none")),
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });

        state.sync_all(&ws);

        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&101));
        assert_eq!(state.ignored_windows.len(), 1);
        assert!(state.ignored_windows.contains_key(&100));

        // Process termination removes both
        let changed = state.remove_windows_for_pid(1000);

        assert!(changed);
        assert!(state.windows.is_empty());
        assert!(state.ignored_windows.is_empty());
    }

    #[test]
    fn test_window_not_removed_when_exists_in_ax_api() {
        // Simulates fullscreen transition: window disappears from on-screen list
        // but still exists in AX API
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&100));

        // Window disappears from on-screen list but still exists in AX API
        ws.remove_window(100);
        ws.add_ax_only_window(100, 1000);

        // Sync - window should NOT be removed (exists in AX API)
        let (changed, _, _) = state.sync_pid(&ws, 1000);

        assert!(!changed);
        assert!(state.windows.contains_key(&100));
    }

    #[test]
    fn test_window_removed_when_not_in_ax_api() {
        // Window truly closed: disappears from both on-screen list and AX API
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&100));

        // Window disappears from both on-screen list and AX API (truly closed)
        ws.remove_window(100);
        // Not adding to ax_only_windows - window is truly gone

        // Sync - window should be removed
        let (changed, _, _) = state.sync_pid(&ws, 1000);

        assert!(changed);
        assert!(state.windows.is_empty());
    }

    #[test]
    fn test_sync_with_window_infos_respects_window_level_ax_check() {
        use sync::sync_with_window_infos;

        // Test that sync_with_window_infos also respects window-level AX check
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Safari", 200.0, 200.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(state.windows.len(), 2);

        // Firefox window disappears but exists in AX, Safari window truly closed
        ws.remove_window(100);
        ws.remove_window(101);
        ws.add_ax_only_window(100, 1000);

        // Get fresh window infos (empty now)
        let window_infos = ws.get_on_screen_windows();
        let (_, _) = sync_with_window_infos(&mut state, &ws, &window_infos);

        // Firefox should remain (in AX), Safari should be removed
        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key(&100));
        assert!(!state.windows.contains_key(&101));
    }

    // FocusIntent tests

    impl FocusIntent {
        /// Create FocusIntent with a specified elapsed time (for testing)
        fn with_elapsed_ms(
            window_id: WindowId,
            pid: i32,
            display_id: DisplayId,
            elapsed_ms: u64,
        ) -> Self {
            Self {
                window_id,
                pid,
                display_id,
                timestamp: Instant::now() - Duration::from_millis(elapsed_ms),
            }
        }
    }

    #[test]
    fn test_check_spurious_focus_change_no_intent() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // No focus intent set
        assert!(state.focus_intent.is_none());

        // Should return None when no intent
        assert!(state.check_spurious_focus_change(100).is_none());
    }

    #[test]
    fn test_check_spurious_focus_change_expired() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set expired focus intent (>200ms)
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 250));

        // Should return None when expired
        assert!(state.check_spurious_focus_change(101).is_none());
    }

    #[test]
    fn test_check_spurious_focus_change_different_pid() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Safari", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set focus intent for Firefox (pid 1000)
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Focus change to Safari (pid 1001) - different app, not spurious
        assert!(state.check_spurious_focus_change(101).is_none());
    }

    #[test]
    fn test_check_spurious_focus_change_same_window() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set focus intent for window 100
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Focus change to same window - not spurious
        assert!(state.check_spurious_focus_change(100).is_none());
    }

    #[test]
    fn test_check_spurious_focus_change_suppresses() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set focus intent for window 100
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Focus change to different window of same app within 200ms - suppress
        let result = state.check_spurious_focus_change(101);
        assert_eq!(result, Some(100));
    }

    #[test]
    fn test_cross_display_suppression_no_intent() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // No focus intent set
        assert!(state.focus_intent.is_none());

        // Should return false when no intent
        assert!(!state.should_suppress_cross_display_tag_switch(101));
    }

    #[test]
    fn test_cross_display_suppression_expired() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set expired focus intent (>1000ms)
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 1050));

        // Should return false when expired
        assert!(!state.should_suppress_cross_display_tag_switch(101));
    }

    #[test]
    fn test_cross_display_suppression_different_pid() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Safari", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set focus intent for Firefox (pid 1000) on display 1
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Focus change to Safari (pid 1001) on display 2 - different app
        assert!(!state.should_suppress_cross_display_tag_switch(101));
    }

    #[test]
    fn test_cross_display_suppression_same_display() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set focus intent for window 100 on display 1
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Focus change to window 101 on same display - not cross-display
        assert!(!state.should_suppress_cross_display_tag_switch(101));
    }

    #[test]
    fn test_cross_display_suppression_suppresses() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set focus intent for window 100 on display 1
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Focus change to window 101 on display 2 - same app, cross-display
        assert!(state.should_suppress_cross_display_tag_switch(101));
    }

    #[test]
    fn test_cross_display_suppression_between_timeouts() {
        // Test that cross-display suppression works between 200ms and 500ms
        // (spurious focus check expires at 200ms, cross-display at 500ms)
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 2000.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set focus intent at 300ms ago (between 200ms and 500ms)
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 300));

        // check_spurious_focus_change should now catch cross-display (uses 500ms window)
        assert_eq!(state.check_spurious_focus_change(101), Some(100));

        // should_suppress_cross_display_tag_switch should also return true (still active at 500ms)
        assert!(state.should_suppress_cross_display_tag_switch(101));
    }

    // should_suppress_tag_switch_for_hidden_window tests

    #[test]
    fn test_suppress_hidden_window_no_intent() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Dia", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "cmux", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // No focus intent set
        assert!(state.focus_intent.is_none());
        assert!(!state.should_suppress_tag_switch_for_hidden_window(101));
    }

    #[test]
    fn test_suppress_hidden_window_expired() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Dia", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "cmux", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Make window 101 hidden
        state.windows.get_mut(&101).unwrap().saved_frame = Some(Rect {
            x: 200,
            y: 200,
            width: 800,
            height: 600,
        });

        // Set expired focus intent (>200ms)
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 250));

        assert!(!state.should_suppress_tag_switch_for_hidden_window(101));
    }

    #[test]
    fn test_suppress_hidden_window_same_pid() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Make window 101 hidden
        state.windows.get_mut(&101).unwrap().saved_frame = Some(Rect {
            x: 200,
            y: 200,
            width: 800,
            height: 600,
        });

        // Same PID - should be handled by check_spurious_focus_change instead
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        assert!(!state.should_suppress_tag_switch_for_hidden_window(101));
    }

    #[test]
    fn test_suppress_hidden_window_intended_window() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Dia", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Focus went to the intended window itself - normal case, don't suppress
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        assert!(!state.should_suppress_tag_switch_for_hidden_window(100));
    }

    #[test]
    fn test_suppress_hidden_window_cross_pid_visible() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Dia", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "cmux", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Window 101 is visible (no saved_frame) - don't suppress
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        assert!(!state.should_suppress_tag_switch_for_hidden_window(101));
    }

    #[test]
    fn test_suppress_hidden_window_cross_pid_hidden() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Dia", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "cmux", 200.0, 200.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Make window 101 hidden (simulates tag switch hiding cmux)
        state.windows.get_mut(&101).unwrap().saved_frame = Some(Rect {
            x: 200,
            y: 200,
            width: 800,
            height: 600,
        });

        // Cross-PID + hidden window within suppression window → suppress
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        assert!(state.should_suppress_tag_switch_for_hidden_window(101));
    }

    #[test]
    fn test_should_suppress_rehide_no_intent() {
        let state = State::new();

        // No focus intent set
        assert!(!state.should_suppress_rehide(1000));
    }

    #[test]
    fn test_should_suppress_rehide_expired() {
        let mut state = State::new();

        // Set expired focus intent (>200ms)
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 250));

        // Should return false when expired
        assert!(!state.should_suppress_rehide(1000));
    }

    #[test]
    fn test_should_suppress_rehide_different_pid() {
        let mut state = State::new();

        // Set focus intent for pid 1000
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Should return false for different pid
        assert!(!state.should_suppress_rehide(1001));
    }

    #[test]
    fn test_should_suppress_rehide_suppresses() {
        let mut state = State::new();

        // Set focus intent for pid 1000
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 0));

        // Should return true for same pid within suppression window
        assert!(state.should_suppress_rehide(1000));
    }

    // get_target_display tests

    #[test]
    fn test_get_target_display_uses_focus_intent_when_active() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![
                create_test_window(100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1000, "Firefox", 2020.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Simulate: FocusIntent was set for window 100 on display 1
        // but focused_display got spuriously changed to 2
        state.focus_intent = Some(FocusIntent::new(100, 1000, 1));
        state.focused_display = 2;

        // get_target_display should return intent's display_id (1), not focused_display (2)
        assert_eq!(state.get_target_display(None).unwrap(), 1);
    }

    #[test]
    fn test_get_target_display_uses_focused_display_when_intent_expired() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Set expired focus intent (1001ms > 1000ms cross-display threshold)
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 1001));
        state.focused_display = 2;

        // Should return focused_display since intent expired
        assert_eq!(state.get_target_display(None).unwrap(), 2);
    }

    #[test]
    fn test_get_target_display_explicit_output_ignores_intent() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![create_test_window(
                100, 1000, "Firefox", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        state.focus_intent = Some(FocusIntent::new(100, 1000, 1));
        state.focused_display = 1;

        // Explicit output specifier should be used, ignoring intent
        let output = OutputSpecifier::Id(2);
        assert_eq!(state.get_target_display(Some(&output)).unwrap(), 2);
    }

    #[test]
    fn test_get_target_display_no_intent() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![
                create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
                create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
            ])
            .with_windows(vec![])
            .with_focused(None);

        let mut state = State::new();
        state.sync_all(&ws);
        state.focused_display = 2;

        // No intent - should use focused_display
        assert!(state.focus_intent.is_none());
        assert_eq!(state.get_target_display(None).unwrap(), 2);
    }

    #[test]
    fn test_effective_focused_display_with_active_intent() {
        let mut state = State::new();
        state.focused_display = 2;
        state.focus_intent = Some(FocusIntent::new(100, 1000, 1));
        assert_eq!(state.effective_focused_display(), 1);
    }

    #[test]
    fn test_effective_focused_display_with_expired_intent() {
        let mut state = State::new();
        state.focused_display = 2;
        state.focus_intent = Some(FocusIntent::with_elapsed_ms(100, 1000, 1, 1001));
        assert_eq!(state.effective_focused_display(), 2);
    }

    #[test]
    fn test_effective_focused_display_no_intent() {
        let mut state = State::new();
        state.focused_display = 3;
        assert_eq!(state.effective_focused_display(), 3);
    }

    #[test]
    fn test_sync_pid_removes_window_when_process_dead() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100,
                1000,
                "SystemInfo",
                0.0,
                0.0,
                800.0,
                600.0,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 1);

        // Process dies without AppTerminated
        ws.remove_window(100);
        ws.set_ax_accessible(1000, false);
        ws.set_process_alive(1000, false);

        let (changed, new_ids, _) = state.sync_pid(&ws, 1000);

        assert!(changed);
        assert!(new_ids.is_empty());
        assert_eq!(state.windows.len(), 0);
    }

    #[test]
    fn test_sync_with_window_infos_removes_dead_process_keeps_alive() {
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "SystemInfo", 0.0, 0.0, 800.0, 600.0),
                create_test_window(101, 1001, "Terminal", 100.0, 100.0, 800.0, 600.0),
            ]);

        let mut state = State::new();
        state.sync_all(&ws);
        assert_eq!(state.windows.len(), 2);

        // Both windows disappear from screen
        ws.remove_window(100);
        ws.remove_window(101);
        // PID 1000: dead, AX inaccessible
        ws.set_ax_accessible(1000, false);
        ws.set_process_alive(1000, false);
        // PID 1001: alive but on different Space, AX inaccessible
        ws.set_ax_accessible(1001, false);
        // PID 1001 is alive (default)

        state.sync_all(&ws);

        // Dead process window removed, alive process window kept
        assert_eq!(state.windows.len(), 1);
        assert!(!state.windows.contains_key(&100));
        assert!(state.windows.contains_key(&101));
    }

    #[test]
    fn test_find_window_at_point_returns_managed_window() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )]);

        let mut state = State::new();
        state.sync_all(&ws);

        // Cursor inside window → returns Managed
        let result = state.find_window_at_point(400, 400);
        assert!(matches!(
            result,
            Some(WindowAtPoint::Managed {
                window_id: 100,
                pid: 1000
            })
        ));

        // Cursor outside window → None
        let result = state.find_window_at_point(1500, 800);
        assert!(result.is_none());
    }

    #[test]
    fn test_find_window_at_point_skips_ignored_window() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        // borders-like overlay: full-screen ignored window
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![create_test_window(
                100, 1000, "borders", 0.0, 0.0, 1920.0, 1080.0,
            )]);

        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                subrole: Some("AXUnknown".to_string()),
                ..Default::default()
            },
        );

        let mut state = State::new();
        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("borders")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });
        state.sync_all(&ws);

        assert!(state.windows.is_empty());
        assert!(state.ignored_windows.contains_key(&100));

        // Cursor inside ignored window → None (ignored windows are skipped)
        let result = state.find_window_at_point(500, 500);
        assert!(result.is_none());
    }

    #[test]
    fn test_find_window_at_point_finds_managed_behind_ignored() {
        use yashiki_ipc::{GlobPattern, RuleAction, RuleMatcher, WindowRule};

        // borders (z-order front, ignored) overlapping Teams (z-order back, managed)
        // with_windows order = CGWindowList order = z-order (front-to-back)
        let mut ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "borders", 0.0, 0.0, 1920.0, 1080.0),
                create_test_window(101, 1001, "Teams", 100.0, 100.0, 800.0, 600.0),
            ]);

        ws.set_extended_attributes(
            100,
            ExtendedWindowAttributes {
                subrole: Some("AXUnknown".to_string()),
                ..Default::default()
            },
        );

        let mut state = State::new();
        state.add_rule(WindowRule {
            matcher: RuleMatcher {
                app_name: Some(GlobPattern::new("borders")),
                app_id: None,
                title: None,
                ax_id: None,
                subrole: None,
                window_level: None,
                close_button: None,
                fullscreen_button: None,
                minimize_button: None,
                zoom_button: None,
            },
            action: RuleAction::Ignore,
        });
        state.sync_all(&ws);

        assert!(state.ignored_windows.contains_key(&100));
        assert!(state.windows.contains_key(&101));

        // Cursor in overlap area → finds managed Teams (skips ignored borders)
        let result = state.find_window_at_point(400, 400);
        assert!(matches!(
            result,
            Some(WindowAtPoint::Managed {
                window_id: 101,
                pid: 1001
            })
        ));
    }

    #[test]
    fn test_on_other_space_window_excluded_from_layout() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Firefox", 200.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Mark window 101 as on another Space
        state.windows.get_mut(&101).unwrap().on_other_space = true;

        let visible = layout::visible_windows_on_display(&state, 1);
        assert!(
            !visible.iter().any(|w| w.id == 101),
            "on_other_space window should be excluded from visible layout"
        );
        assert!(
            visible.iter().any(|w| w.id == 100),
            "normal window should be in visible layout"
        );
    }

    #[test]
    fn test_on_other_space_window_excluded_from_hide_show() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)])
            .with_windows(vec![
                create_test_window(100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0),
                create_test_window(101, 1001, "Firefox", 200.0, 100.0, 800.0, 600.0),
            ])
            .with_focused(Some(100));

        let mut state = State::new();
        state.sync_all(&ws);

        // Mark window 101 as on another Space
        state.windows.get_mut(&101).unwrap().on_other_space = true;

        // Switch tags so windows should be hidden
        state.displays.get_mut(&1).unwrap().visible_tags = Tag::new(2);
        let moves = layout::compute_layout_changes_for_display(&mut state, 1);

        // Window 100 should be hidden, but 101 (on other Space) should not be touched
        assert!(
            moves.iter().any(|m| m.window_id == 100),
            "normal window should be hidden on tag switch"
        );
        assert!(
            !moves.iter().any(|m| m.window_id == 101),
            "on_other_space window should not be hidden"
        );
    }

    fn transitions(entered: Vec<DisplayId>, returned: Vec<DisplayId>) -> SpaceTransitions {
        SpaceTransitions { entered, returned }
    }

    #[test]
    fn test_update_fullscreen_spaces_reports_transitions() {
        let ws = MockWindowSystem::new().with_displays(vec![
            create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
            create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
        ]);
        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(
            state.update_fullscreen_spaces(HashSet::from([2])),
            transitions(vec![2], vec![])
        );
        assert_eq!(
            state.update_fullscreen_spaces(HashSet::from([1, 2])),
            transitions(vec![1], vec![])
        );
        assert_eq!(
            state.update_fullscreen_spaces(HashSet::from([1, 2])),
            transitions(vec![], vec![])
        );
        assert_eq!(
            state.update_fullscreen_spaces(HashSet::new()),
            transitions(vec![], vec![1, 2])
        );
        assert!(state.fullscreen_space_displays.is_empty());
    }

    #[test]
    fn test_update_fullscreen_spaces_ignores_unknown_displays() {
        let ws = MockWindowSystem::new()
            .with_displays(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)]);
        let mut state = State::new();
        state.sync_all(&ws);

        assert_eq!(
            state.update_fullscreen_spaces(HashSet::from([1, 99])),
            transitions(vec![1], vec![])
        );
        assert!(!state.fullscreen_space_displays.contains(&99));

        // A display removed while on a fullscreen Space is not reported as returned
        state.displays.remove(&1);
        assert_eq!(
            state.update_fullscreen_spaces(HashSet::new()),
            transitions(vec![], vec![])
        );
    }

    fn state_with_window_on_display_1(displays: Vec<crate::macos::DisplayInfo>) -> State {
        let ws = MockWindowSystem::new()
            .with_displays(displays)
            .with_windows(vec![create_test_window(
                100, 1000, "Safari", 100.0, 100.0, 800.0, 600.0,
            )])
            .with_focused(Some(100));
        let mut state = State::new();
        state.sync_all(&ws);
        state
    }

    #[test]
    fn test_view_tags_ignored_on_fullscreen_space() {
        let mut state =
            state_with_window_on_display_1(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)]);
        state.fullscreen_space_displays.insert(1);

        assert!(state.view_tags_on_display(0b10, 1).is_empty());
        assert!(state.toggle_tags_on_display(0b10, 1).is_empty());
        assert_eq!(state.displays.get(&1).unwrap().visible_tags.mask(), 0b1);
    }

    #[test]
    fn test_compute_layout_changes_skips_display_on_fullscreen_space() {
        let mut state =
            state_with_window_on_display_1(vec![create_test_display(1, 0.0, 0.0, 1920.0, 1080.0)]);
        // Window 100 should be hidden on tag 2, but the display is away
        state.displays.get_mut(&1).unwrap().visible_tags = Tag::new(2);
        state.fullscreen_space_displays.insert(1);

        assert!(layout::compute_layout_changes_for_display(&mut state, 1).is_empty());
        assert!(!state.windows.get(&100).unwrap().is_hidden());
    }

    #[test]
    fn test_send_to_output_skips_target_on_fullscreen_space() {
        let mut state = state_with_window_on_display_1(vec![
            create_test_display(1, 0.0, 0.0, 1920.0, 1080.0),
            create_test_display(2, 1920.0, 0.0, 1920.0, 1080.0),
        ]);
        state.fullscreen_space_displays.insert(2);

        assert!(state.send_to_output(OutputDirection::Next).is_none());
        assert_eq!(state.windows.get(&100).unwrap().display_id, 1);
    }
}
