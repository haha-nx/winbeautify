//! The panel's window, message loop and input handling.
//!
//! The same shape as the settings window: the state lives in a thread local
//! owned by the pumping thread, the window handle is published back through an
//! atomic, and every input event runs the same three steps — ask
//! [`crate::layout`] what is under the pointer, ask nothing else, and act on the
//! row it came from. The difference is that the rows are re-read from the host
//! every frame, so there is no per-row state to keep in step with a database
//! that other modules also write to.
//!
//! # Why the panel is a popup
//!
//! It floats next to the taskbar, must not take the foreground from whatever the
//! user was doing, and must go away when they click elsewhere. That is a
//! `WS_EX_TOOLWINDOW | WS_EX_TOPMOST` popup, and "click elsewhere" falls out of
//! `WM_ACTIVATE`: losing the foreground *is* the click elsewhere.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT_NORMAL;
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow, ImmSetCompositionWindow,
    CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT,
    VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW,
    IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetCursor, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TranslateMessage,
    HTCLIENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_IBEAM, MSG, SWP_NOACTIVATE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE,
    WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_PAINT, WM_SETCURSOR, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::layout::{self, AirPodsControl, FooterAction, Hit, Metrics, RowTarget, Scene, Segment};
use crate::paint::{Icon, Interaction, Painter, Palette};
use crate::{AirPodsView, ClipFilter, ClipRow, Host, Tab, TodoPage, TodoRow};
use beautify_ui::scrollbar::ScrollDrag;

/// Posted to make the panel redraw.
pub const WM_APP_REFRESH: u32 = WM_APP + 91;
/// Posted to take the panel down from another thread.
pub const WM_APP_HIDE: u32 = WM_APP + 92;
/// Posted on re-show to sync remembered tab & monitor DPI.
pub const WM_APP_SHOW: u32 = WM_APP + 93;

/// The id of the timer that beats a scrollbar glide after a fast release.
const SCROLL_TIMER_ID: usize = 1;
/// Releases Direct2D target, thumbnails, and cached rows after the panel stays hidden.
const IDLE_RELEASE_TIMER_ID: usize = 2;
const IDLE_RELEASE_DELAY_MS: u32 = 8_000;

/// `WM_MOUSELEAVE` from `winuser.h`.
const WM_MOUSELEAVE: u32 = 0x02A3;

/// How many clipboard rows the panel will hold. Far more than fits on screen;
/// the rest are reached by searching.
const ROW_LIMIT: u32 = 400;

const CLASS_NAME: PCWSTR = w!("WinBeautify.Flyout");

/// The panel's size on screen for a logical size, at the DPI of the monitor the
/// point is on.
///
/// The config stores logical pixels and the window is created in physical ones.
/// Without this the panel opens at four fifths of its intended size on a 125%
/// display, and the columns look cramped for no visible reason.
pub fn scaled_size(x: i32, y: i32, logical: (i32, i32)) -> (i32, i32) {
    let scale = unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        dpi_x as f32 / 96.0
    };
    (
        (logical.0 as f32 * scale).round() as i32,
        (logical.1 as f32 * scale).round() as i32,
    )
}

/// Handle to the panel's window.
pub struct FlyoutWindow {
    /// The window, once it exists. Zero until it does.
    hwnd: Arc<AtomicIsize>,
    starting: Arc<AtomicBool>,
    host: Arc<dyn Host>,
}

impl FlyoutWindow {
    pub fn new(host: Arc<dyn Host>) -> Self {
        Self {
            hwnd: Arc::new(AtomicIsize::new(0)),
            starting: Arc::new(AtomicBool::new(false)),
            host,
        }
    }

    /// Show the panel at `(x, y)` — screen coordinates, physical pixels.
    ///
    /// The window is created on first use and then reused: opening the panel is
    /// a click, and a click has to feel immediate.
    pub fn show(&self, x: i32, y: i32, width: i32, height: i32) {
        if let Some(hwnd) = self.handle() {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOZORDER,
                );
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = PostMessageW(Some(hwnd), WM_APP_SHOW, WPARAM(0), LPARAM(0));
            }
            return;
        }
        if self
            .starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let host = Arc::clone(&self.host);
        let slot = Arc::clone(&self.hwnd);
        let starting = Arc::clone(&self.starting);
        match std::thread::Builder::new()
            .name("wb-flyout".into())
            .spawn(move || {
                if let Err(e) = run(host, slot, Arc::clone(&starting), (x, y, width, height)) {
                    tracing::error!("flyout panel exited: {e}");
                }
                starting.store(false, Ordering::Release);
            }) {
            Ok(_) => {}
            Err(e) => {
                self.starting.store(false, Ordering::Release);
                tracing::error!("could not start the flyout panel thread: {e}");
            }
        }
    }

    /// Take the panel down. Posted to the owning thread so the scroll glide
    /// timer stops cleanly and `ShowWindow` runs on the window's own thread.
    pub fn hide(&self) {
        if let Some(hwnd) = self.handle() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_HIDE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Has the window been created? Not "is it visible" — the panel hides rather
    /// than closing, so the window outlives each opening.
    pub fn is_open(&self) -> bool {
        self.hwnd.load(Ordering::Acquire) != 0
    }

    /// Tell the panel its data changed.
    pub fn refresh(&self) {
        if let Some(hwnd) = self.handle() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_REFRESH, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Update position and dimensions of an already-shown panel without activating it.
    pub fn reposition(&self, x: i32, y: i32, width: i32, height: i32) {
        if let Some(hwnd) = self.handle() {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOZORDER,
                );
                let _ = PostMessageW(Some(hwnd), WM_APP_REFRESH, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn handle(&self) -> Option<HWND> {
        let raw = self.hwnd.load(Ordering::Acquire);
        (raw != 0).then_some(HWND(raw as *mut core::ffi::c_void))
    }
}

/// Everything the panel owns.
struct Panel {
    host: Arc<dyn Host>,
    hwnd: HWND,
    painter: Option<Painter>,
    metrics: Metrics,
    palette: Palette,
    tab: Tab,
    enabled_tabs: (bool, bool, bool),
    /// Which clipboard kinds are showing.
    filter: ClipFilter,
    /// Which half of the task list is showing.
    page: TodoPage,
    /// The search text on the clipboard tab, or the task being typed on the task
    /// tab. One field, two jobs, matching the layout.
    field_text: String,
    field_focused: bool,
    /// The task whose title is being edited in place, with the text so far.
    editing_todo: Option<(i64, String)>,
    /// Char offset within `interaction.editing_text`.
    editing_cursor: usize,
    /// True after Ctrl+A so the next edit replaces all text.
    editing_select_all: bool,
    scroll: f32,
    /// The scrollbar thumb drag, and the glide a fast release starts.
    scroll_drag: ScrollDrag,
    /// The last frame's rectangles, for hit testing.
    scene: Option<Scene>,
    interaction: Interaction,
    tracking_leave: bool,
    /// The rows the last frame was built from, so a click can be turned back
    /// into the entry it belongs to. Kept alongside the scene because the scene
    /// is rectangles only, while the identifiers live here.
    clips: Vec<ClipRow>,
    todos: Vec<TodoRow>,
    airpods: AirPodsView,
    stats: (i64, i64),
}

impl Panel {
    fn new(host: Arc<dyn Host>, hwnd: HWND, tab: Tab) -> Self {
        let enabled_tabs = host.enabled_tabs();
        Self {
            host,
            hwnd,
            painter: None,
            metrics: Metrics::new(unsafe { GetDpiForWindow(hwnd) }),
            // Replaced from the host on the first frame; this is only what the
            // window shows for the few milliseconds before that.
            palette: Palette::resolve(false),
            tab,
            enabled_tabs,
            filter: ClipFilter::default(),
            page: TodoPage::default(),
            field_text: String::new(),
            field_focused: false,
            editing_todo: None,
            editing_cursor: 0,
            editing_select_all: false,
            scroll: 0.0,
            scroll_drag: ScrollDrag::default(),
            scene: None,
            interaction: Interaction::default(),
            tracking_leave: false,
            clips: Vec::new(),
            todos: Vec::new(),
            airpods: AirPodsView::default(),
            stats: (0, 0),
        }
    }

    fn client_size(&self) -> (u32, u32) {
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut client);
        }
        (
            (client.right - client.left).max(1) as u32,
            (client.bottom - client.top).max(1) as u32,
        )
    }

    /// Re-read the rows and draw a frame.
    fn refresh(&mut self) {
        self.enabled_tabs = self.host.enabled_tabs();
        let Some(active) = resolve_active_tab(self.tab, self.enabled_tabs) else {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            return;
        };
        if active != self.tab {
            self.commit_edit();
            self.tab = active;
            self.field_text.clear();
            self.interaction.editing_text.clear();
            self.editing_cursor = 0;
            self.editing_select_all = false;
            self.field_focused = false;
            self.interaction.editing = false;
            self.scroll = 0.0;
            self.stop_scroll();
        }
        // The colours are read every frame, so changing the theme or the accent
        // shows up the moment the panel is redrawn — which the app asks for when
        // the configuration changes.
        self.palette = self.host.palette();
        let (width, height) = self.client_size();
        let (query, is_clip, is_todo, is_airpods) = match self.tab {
            Tab::Clipboard => (self.field_text.trim().to_string(), true, false, false),
            Tab::Todo => (String::new(), false, true, false),
            Tab::AirPods => (String::new(), false, false, true),
        };
        self.clips = if is_clip {
            self.host.clipboard_rows(&query, self.filter, ROW_LIMIT)
        } else {
            Vec::new()
        };
        self.todos = if is_todo {
            self.host.todo_rows()
        } else {
            Vec::new()
        };
        self.airpods = if is_airpods {
            self.host.airpods_view()
        } else {
            AirPodsView::default()
        };
        self.stats = self.host.clipboard_stats();

        let scene = layout::layout(
            beautify_ui::Rect::new(0.0, 0.0, width as f32, height as f32),
            &self.metrics,
            &layout::Rows::new(
                self.tab,
                &self.clips,
                &self.todos,
                self.filter,
                self.page,
                self.stats,
                &|text, width, px, max_lines| self.text_height(text, width, px, max_lines),
            )
            .with_enabled_tabs(self.enabled_tabs.0, self.enabled_tabs.1, self.enabled_tabs.2)
            .with_airpods(&self.airpods),
            self.scroll,
        );
        // The clamp inside the layout is authoritative, so the offset cannot
        // drift past the end of the list.
        self.scroll = scene.scroll;
        self.draw(&scene);
        self.scene = Some(scene);
    }

    /// Re-run pure layout against cached rows without re-querying SQLite.
    fn relayout_and_repaint(&mut self) {
        let (width, height) = self.client_size();
        let scene = layout::layout(
            beautify_ui::Rect::new(0.0, 0.0, width as f32, height as f32),
            &self.metrics,
            &layout::Rows::new(
                self.tab,
                &self.clips,
                &self.todos,
                self.filter,
                self.page,
                self.stats,
                &|text, width, px, max_lines| self.text_height(text, width, px, max_lines),
            )
            .with_enabled_tabs(self.enabled_tabs.0, self.enabled_tabs.1, self.enabled_tabs.2)
            .with_airpods(&self.airpods),
            self.scroll,
        );
        self.scroll = scene.scroll;
        self.draw(&scene);
        self.scene = Some(scene);
    }

    /// The height of a wrapped text block, measured with the font it is drawn in.
    ///
    /// Only two answers are ever needed, because every block is clamped: either
    /// it fits on one line, or it takes the maximum the row allows. That makes
    /// this one measurement per block instead of a line-by-line wrap, which
    /// matters because the whole list is measured to size the scrollbar.
    fn text_height(&self, text: &str, width: f32, px: f32, max_lines: usize) -> f32 {
        let line = px * layout::LINE_SPACING;
        let Some(painter) = self.painter.as_ref() else {
            return line;
        };
        painter.text_height(text, width, px, max_lines).max(line)
    }

    fn draw(&mut self, scene: &Scene) {
        let (width, height) = self.client_size();
        let (placeholder, empty) = match scene.tab {
            Tab::Clipboard => ("搜索剪贴板…", "还没有记录"),
            Tab::Todo => ("添加任务，回车确认", self.page.empty()),
            Tab::AirPods => ("", ""),
        };
        let Some(painter) = self.painter.as_mut() else {
            return;
        };
        if let Err(e) = painter.attach(self.hwnd, width, height) {
            tracing::warn!("flyout render target: {e}");
        }
        if let Err(e) = painter.render(
            scene,
            &self.clips,
            &self.todos,
            (scene.tab == Tab::AirPods).then_some(&self.airpods),
            &self.metrics,
            &self.palette,
            &self.interaction,
            placeholder,
            self.stats,
            empty,
        ) {
            if e.code() == D2DERR_RECREATE_TARGET {
                painter.detach();
                if painter.attach(self.hwnd, width, height).is_ok() {
                    if let Err(retry_err) = painter.render(
                        scene,
                        &self.clips,
                        &self.todos,
                        (scene.tab == Tab::AirPods).then_some(&self.airpods),
                        &self.metrics,
                        &self.palette,
                        &self.interaction,
                        placeholder,
                        self.stats,
                        empty,
                    ) {
                        tracing::warn!("flyout frame recovery failed: {retry_err}");
                    }
                }
            } else {
                tracing::warn!("flyout frame failed: {e}");
            }
        }
    }

    /// Redraw the frame that is already laid out.
    fn repaint(&mut self) {
        match self.scene.clone() {
            Some(scene) => self.draw(&scene),
            None => self.refresh(),
        }
    }

    /// Work out what a click landed on.
    fn hit_test(&self, x: f32, y: f32) -> Hit {
        let Some(scene) = self.scene.as_ref() else {
            return Hit::Nothing;
        };
        if scene.close.contains(x, y) {
            return Hit::Close;
        }
        if let Some(tab) = scene.tab_at(x, y) {
            return Hit::Tab(tab);
        }
        if scene.scroll_max > 0.0 {
            let track = beautify_ui::Rect::new(
                scene.scrollbar.left,
                scene.list.top,
                scene.scrollbar.right,
                scene.list.bottom,
            );
            if track.contains(x, y) {
                return Hit::Scrollbar {
                    y,
                    on_thumb: scene.scrollbar.contains(x, y),
                };
            }
        }
        if let Some(ap) = scene.airpods.as_ref() {
            if ap.settings_btn.contains(x, y) {
                return Hit::AirPods(AirPodsControl::OpenSettings);
            }
            if scene.list.contains(x, y) {
                if ap.connect_btn.contains(x, y) {
                    return Hit::AirPods(AirPodsControl::ConnectOrDisconnect);
                }
                if ap.audio_btn.contains(x, y) {
                    return Hit::AirPods(AirPodsControl::SwitchAudio);
                }
                for (toggle, _, row_rect, _) in ap.toggle_rows {
                    if row_rect.contains(x, y) {
                        return Hit::AirPods(AirPodsControl::Toggle(toggle));
                    }
                }
            }
            return Hit::Nothing;
        }
        if scene.field.contains(x, y) {
            return Hit::Field;
        }
        if scene.segments.iter().any(|(_, rect)| rect.contains(x, y)) {
            let (segment, _) = scene
                .segments
                .iter()
                .find(|(_, rect)| rect.contains(x, y))
                .expect("checked above");
            return Hit::Segment(*segment);
        }
        if scene
            .footer_button
            .is_some_and(|(_, rect)| rect.contains(x, y))
        {
            return Hit::FooterButton;
        }
        match scene.row_at(x, y) {
            Some(row) => {
                let target = row.target;
                if let Some(checkbox) = row.checkbox {
                    if checkbox.contains(x, y) {
                        if let RowTarget::Todo(index) = target {
                            return Hit::Checkbox(index);
                        }
                    }
                }
                for button in &row.buttons {
                    if button.rect.contains(x, y) {
                        return Hit::RowButton {
                            target,
                            icon: button.icon,
                        };
                    }
                }
                Hit::Row(target)
            }
            None => Hit::Nothing,
        }
    }

    fn click(&mut self, x: f32, y: f32) {
        match self.hit_test(x, y) {
            Hit::Close => self.hide(),
            Hit::Tab(tab) => self.switch_tab(tab),
            Hit::Field => {
                self.commit_edit();
                self.field_focused = true;
                self.interaction.editing = true;
                self.interaction.editing_text = self.field_text.clone();
                self.editing_cursor = self.field_text.chars().count();
                self.editing_select_all = false;
                self.place_ime();
                self.repaint();
            }
            Hit::Scrollbar { y, on_thumb } => self.scrollbar_press(y, on_thumb),
            Hit::Segment(segment) => self.select_segment(segment),
            Hit::FooterButton => {
                let action = self
                    .scene
                    .as_ref()
                    .and_then(|scene| scene.footer_button)
                    .map(|(action, _)| action);
                match action {
                    Some(FooterAction::ClearUnpinnedClips) => {
                        let removed = self.host.clear_unpinned_clips();
                        tracing::debug!(removed, "cleared unpinned clipboard entries");
                    }
                    Some(FooterAction::ClearCompletedTodos) => {
                        let removed = self.host.clear_completed_todos();
                        tracing::debug!(removed, "cleared completed tasks");
                    }
                    None => {}
                }
                self.refresh();
            }
            Hit::Checkbox(index) => {
                if let Some(task) = self.todos.get(index) {
                    self.host.set_todo_done(task.id, !task.done);
                }
                self.refresh();
            }
            Hit::RowButton { target, icon } => self.click_button(target, icon),
            Hit::Row(target) => self.click_row(target),
            Hit::AirPods(control) => {
                match control {
                    AirPodsControl::ConnectOrDisconnect => {
                        if self.airpods.snapshot.connected {
                            self.host.disconnect_airpods();
                        } else {
                            self.host.connect_airpods();
                        }
                    }
                    AirPodsControl::SwitchAudio => self.host.switch_airpods_audio(),
                    AirPodsControl::Toggle(toggle) => self.host.toggle_airpods_setting(toggle),
                    AirPodsControl::OpenSettings => {
                        self.hide();
                        self.host.open_airpods_settings();
                        return;
                    }
                }
                self.refresh();
            }
            Hit::Nothing => {
                self.commit_edit();
                self.repaint();
            }
        }
    }

    fn click_button(&mut self, target: RowTarget, icon: Icon) {
        match (target, icon) {
            (RowTarget::Clip(index), _) => {
                let Some(entry) = self.clips.get(index).cloned() else {
                    return;
                };
                match icon {
                    Icon::Star => self.host.set_favourite(entry.id, !entry.favourite),
                    Icon::Pin => {
                        let _ = self
                            .host
                            .toggle_pinned_to_screen(entry.id, &entry.image_path);
                    }
                    Icon::Delete => self.host.delete_clip(entry.id),
                    Icon::Kind(_) => return,
                }
            }
            (RowTarget::Todo(index), Icon::Delete) => {
                if let Some(task) = self.todos.get(index) {
                    self.host.delete_todo(task.id);
                }
            }
            _ => return,
        }
        self.refresh();
    }

    fn click_row(&mut self, target: RowTarget) {
        match target {
            RowTarget::Clip(index) => {
                let Some(entry) = self.clips.get(index).cloned() else {
                    return;
                };
                // Copying is the point of the panel; staying open would make the
                // user close it every single time.
                self.host.copy_clip(entry.id);
                self.commit_edit();
                self.hide();
            }
            // Clicking a task's title puts the caret in it. Done/not-done is the
            // check box, which is a deliberate target rather than the whole row.
            RowTarget::Todo(index) => {
                let Some(task) = self.todos.get(index).cloned() else {
                    return;
                };
                self.commit_edit();
                self.field_focused = false;
                self.interaction.editing = false;
                self.interaction.editing_row = Some(target);
                self.interaction.editing_text = task.title.clone();
                self.editing_cursor = task.title.chars().count();
                self.editing_select_all = false;
                self.editing_todo = Some((task.id, task.title));
                self.place_ime();
                self.repaint();
            }
        }
    }

    /// Show another slice of the list.
    fn select_segment(&mut self, segment: Segment) {
        match segment {
            Segment::Clip(filter) if self.filter != filter => {
                self.filter = filter;
                // The list is a different list now, so it starts at the top.
                self.scroll = 0.0;
                self.stop_scroll();
            }
            Segment::Todo(page) if self.page != page => {
                self.page = page;
                self.scroll = 0.0;
                self.stop_scroll();
            }
            _ => return,
        }
        self.commit_edit();
        self.refresh();
    }

    fn switch_tab(&mut self, tab: Tab) {
        let enabled = self.host.enabled_tabs();
        let allowed = match tab {
            Tab::Todo => enabled.0,
            Tab::Clipboard => enabled.1,
            Tab::AirPods => enabled.2,
        };
        if !allowed || self.tab == tab {
            return;
        }
        self.commit_edit();
        self.tab = tab;
        self.host.remember_tab(tab);
        // The field means something different on each tab, so it starts empty.
        self.field_text.clear();
        self.interaction.editing_text.clear();
        self.editing_cursor = 0;
        self.editing_select_all = false;
        self.field_focused = false;
        self.interaction.editing = false;
        self.scroll = 0.0;
        self.stop_scroll();
        self.refresh();
    }

    /// Write whatever is being edited back to the host.
    fn commit_edit(&mut self) {
        if let Some((id, title)) = self.editing_todo.take() {
            self.interaction.editing_row = None;
            let trimmed = title.trim().to_string();
            self.interaction.editing_text.clear();
            if !trimmed.is_empty() {
                self.host.set_todo_title(id, &trimmed);
            }
            self.refresh();
            return;
        }
        if self.field_focused {
            self.field_focused = false;
            self.interaction.editing = false;
            self.field_text = self.interaction.editing_text.trim().to_string();
            self.interaction.editing_text.clear();
            // The field filters the clipboard list; on the task tab it adds an
            // entry.
            if self.tab == Tab::Todo && !self.field_text.is_empty() {
                self.host.add_todo(&self.field_text);
                self.field_text.clear();
            }
            self.refresh();
        }
    }

    fn hide(&mut self) {
        // A glide ticking into a hidden list is work nobody sees; the list
        // starts where it stopped next time the panel opens.
        self.stop_scroll();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            SetTimer(Some(self.hwnd), IDLE_RELEASE_TIMER_ID, IDLE_RELEASE_DELAY_MS, None);
        }
        self.host.dismissed();
    }

    /// Release GPU/WIC surfaces and cached rows once the panel has remained hidden.
    fn release_idle_resources(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), IDLE_RELEASE_TIMER_ID);
        }
        if unsafe { IsWindowVisible(self.hwnd).as_bool() } {
            return;
        }
        if let Some(painter) = self.painter.as_mut() {
            painter.detach();
        }
        self.clips.clear();
        self.clips.shrink_to_fit();
        self.todos.clear();
        self.todos.shrink_to_fit();
        self.scene = None;
    }

    /// Highlight whatever is under the pointer. Returns whether anything moved.
    fn update_hover(&mut self, x: f32, y: f32, inside: bool) -> bool {
        let previous = (
            self.interaction.hover_row,
            self.interaction.hover_button,
            self.interaction.hover_tab,
            self.interaction.hover_close,
            self.interaction.hover_footer,
            self.interaction.hover_segment,
            self.interaction.hover_checkbox,
            self.interaction.hover_scrollbar,
            self.interaction.hover_airpods,
        );
        let hit = if inside {
            self.hit_test(x, y)
        } else {
            Hit::Nothing
        };
        self.interaction.hover_row = match hit {
            Hit::Row(target) | Hit::RowButton { target, .. } => Some(target),
            Hit::Checkbox(index) => Some(RowTarget::Todo(index)),
            _ => None,
        };
        self.interaction.hover_button = match hit {
            Hit::RowButton { target, icon } => Some((target, icon)),
            _ => None,
        };
        self.interaction.hover_checkbox = match hit {
            Hit::Checkbox(index) => Some(index),
            _ => None,
        };
        self.interaction.hover_tab = match hit {
            Hit::Tab(tab) => Some(tab),
            _ => None,
        };
        self.interaction.hover_close = hit == Hit::Close;
        self.interaction.hover_footer = hit == Hit::FooterButton;
        self.interaction.hover_segment = match hit {
            Hit::Segment(segment) => Some(segment),
            _ => None,
        };
        // The thumb lights up under the pointer, the same hint that it is a
        // handle the rest of the panel gives its targets.
        self.interaction.hover_scrollbar = matches!(hit, Hit::Scrollbar { on_thumb: true, .. });
        self.interaction.hover_airpods = match hit {
            Hit::AirPods(c) => Some(c),
            _ => None,
        };

        previous
            != (
                self.interaction.hover_row,
                self.interaction.hover_button,
                self.interaction.hover_tab,
                self.interaction.hover_close,
                self.interaction.hover_footer,
                self.interaction.hover_segment,
                self.interaction.hover_checkbox,
                self.interaction.hover_scrollbar,
                self.interaction.hover_airpods,
            )
    }

    /// Scroll by a number of notches.
    fn scroll_by(&mut self, notches: f32) {
        // The wheel takes over from any glide that is still running.
        self.stop_scroll();
        let Some(scene) = self.scene.as_ref() else {
            return;
        };
        if scene.scroll_max <= 0.0 {
            return;
        }
        let max = scene.scroll_max;
        // Rows are as tall as their content, so the step comes from a row that
        // is on screen rather than from a constant.
        let step = scene
            .rows
            .first()
            .map(|row| row.rect.height())
            .unwrap_or_else(|| self.metrics.nominal_row());
        // Two rows a notch: one is too slow to be worth a wheel.
        self.scroll = (self.scroll - notches * step * 2.0).clamp(0.0, max);
        self.relayout_and_repaint();
    }

    /// A press on the scrollbar: grab the thumb, or jump it under the press
    /// and grab it there.
    ///
    /// The grab is what makes dragging feel like dragging rather than like a
    /// jump every move: the offset between the pointer and the thumb's top
    /// edge is held for the whole drag, so the thumb never centres itself
    /// under the hand.
    fn scrollbar_press(&mut self, y: f32, on_thumb: bool) {
        let Some((track_top, track_height, thumb_height, thumb_top, scroll_max)) =
            self.scene.as_ref().and_then(|scene| {
                (scene.scroll_max > 0.0).then_some((
                    scene.list.top,
                    scene.list.height(),
                    scene.scrollbar.height(),
                    if on_thumb {
                        scene.scrollbar.top
                    } else {
                        (y - scene.scrollbar.height() * 0.5)
                            .clamp(scene.list.top, scene.list.bottom - scene.scrollbar.height())
                    },
                    scene.scroll_max,
                ))
            })
        else {
            return;
        };
        // Whatever a previous flick left moving stops: the hand is on the
        // thumb now.
        self.stop_scroll();
        if !on_thumb {
            self.scroll =
                (thumb_top - track_top) / (track_height - thumb_height).max(1.0) * scroll_max;
        }
        self.scroll_drag.begin(y, thumb_top);
        self.interaction.scrollbar_pressed = true;
        unsafe {
            let _ = SetCapture(self.hwnd);
        }
        self.relayout_and_repaint();
    }

    /// Follow a scrollbar drag to `y`.
    ///
    /// The offset the drag answers is already clamped to the list's range, so
    /// following the pointer out of the track parks the list at whichever end
    /// it ran into instead of overshooting it.
    fn scrollbar_drag_to(&mut self, y: f32) {
        let Some(scene) = self.scene.as_ref() else {
            return;
        };
        if scene.scroll_max <= 0.0 {
            return;
        }
        let (track_top, track_height, thumb_height, scroll_max) = (
            scene.list.top,
            scene.list.height(),
            scene.scrollbar.height(),
            scene.scroll_max,
        );
        let scroll = self
            .scroll_drag
            .drag_to(y, track_top, track_height, thumb_height, scroll_max);
        self.scroll = scroll;
        self.relayout_and_repaint();
    }

    /// Finish a scrollbar drag. A fast release hands its speed to the glide,
    /// which runs from a timer until it runs out of speed or range.
    fn end_scroll_drag(&mut self) {
        if !self.scroll_drag.is_dragging() {
            return;
        }
        self.interaction.scrollbar_pressed = false;
        if self.scroll_drag.release() {
            self.start_glide();
        }
        self.relayout_and_repaint();
    }

    /// Beat the glide from a timer. Each tick repaints while it moves.
    fn start_glide(&mut self) {
        unsafe {
            let _ = SetTimer(Some(self.hwnd), SCROLL_TIMER_ID, 16, None);
        }
    }

    /// Drop any scrollbar drag or glide, and its timer.
    fn stop_scroll(&mut self) {
        self.scroll_drag.stop();
        self.interaction.scrollbar_pressed = false;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), SCROLL_TIMER_ID);
        }
    }

    /// One beat of the glide.
    fn scroll_glide_tick(&mut self) {
        let max = self
            .scene
            .as_ref()
            .map(|scene| scene.scroll_max)
            .unwrap_or(0.0);
        let mut scroll = self.scroll;
        let moving = self.scroll_drag.tick(&mut scroll, max);
        if (scroll - self.scroll).abs() > 0.01 {
            self.scroll = scroll;
            self.relayout_and_repaint();
        }
        if !moving {
            self.stop_scroll();
        }
    }

    /// A key press that is not text.
    fn key(&mut self, key: u32, control: bool) {
        if self.editing_todo.is_some() || self.field_focused {
            match key {
                0x1B => {
                    self.editing_select_all = false;
                    self.editing_cursor = 0;
                    if self.editing_todo.take().is_some() {
                        self.interaction.editing_row = None;
                        self.interaction.editing_text.clear();
                        self.refresh();
                    } else {
                        self.field_focused = false;
                        self.interaction.editing = false;
                        self.interaction.editing_text.clear();
                        self.repaint();
                    }
                }
                0x0D => self.commit_edit(),
                0x08 => self.backspace(),
                k if k == VK_DELETE.0 as u32 => self.delete_forward(),
                k if k == VK_LEFT.0 as u32 => {
                    let len = self.interaction.editing_text.chars().count();
                    self.editing_cursor = self.editing_cursor.min(len).saturating_sub(1);
                    self.editing_select_all = false;
                    self.place_ime();
                }
                k if k == VK_RIGHT.0 as u32 => {
                    let len = self.interaction.editing_text.chars().count();
                    self.editing_cursor = (self.editing_cursor + 1).min(len);
                    self.editing_select_all = false;
                    self.place_ime();
                }
                k if k == VK_HOME.0 as u32 => {
                    self.editing_cursor = 0;
                    self.editing_select_all = false;
                    self.place_ime();
                }
                k if k == VK_END.0 as u32 => {
                    self.editing_cursor = self.interaction.editing_text.chars().count();
                    self.editing_select_all = false;
                    self.place_ime();
                }
                0x41 if control => {
                    self.editing_select_all = true;
                }
                0x43 if control => {
                    let text = self.interaction.editing_text.clone();
                    self.host.copy_text(&text);
                }
                0x56 if control => {
                    if let Some(pasted) = self.host.paste_text() {
                        let line = pasted.trim().lines().next().unwrap_or("");
                        if !line.is_empty() {
                            self.insert_str(line);
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        match key {
            k if k == VK_ESCAPE.0 as u32 => self.hide(),
            // The arrow keys walk the list, which is what a keyboard user
            // expects from a panel anchored to a bar.
            k if k == VK_DOWN.0 as u32 => self.scroll_by(-1.0),
            k if k == VK_UP.0 as u32 => self.scroll_by(1.0),
            k if k == VK_RETURN.0 as u32 => {
                // Enter copies the entry under the pointer, so the panel is
                // usable without reaching for the mouse.
                if let Some(row) = self.interaction.hover_row {
                    self.click_row(row);
                }
            }
            _ => {}
        }
    }

    /// The rectangle the text being typed goes in: the field, or the title of
    /// the task being renamed.
    fn editing_rect(&self) -> Option<beautify_ui::Rect> {
        let scene = self.scene.as_ref()?;
        if let Some(target) = self.interaction.editing_row {
            return scene.row(target).map(|row| row.title);
        }
        Some(scene.field.inset_by(self.metrics.px(9.0), 0.0))
    }

    /// Put the IME's composition string and candidate list at the caret.
    ///
    /// Both fields are *drawn*, so there is no edit control and nothing tells
    /// the IME where the text is going: the candidate list ends up wherever the
    /// IME last remembered, which is not under what you are typing. The caret is
    /// the same measurement the painter makes — the text so far, at the size it
    /// is drawn — so the two cannot disagree.
    fn place_ime(&self) {
        let Some(rect) = self.editing_rect() else {
            return;
        };
        let Some(painter) = self.painter.as_ref() else {
            return;
        };
        let Ok(format) = painter
            .text
            .format(self.metrics.title_size(), DWRITE_FONT_WEIGHT_NORMAL)
        else {
            return;
        };
        let typed = painter
            .text
            .measure(&self.interaction.editing_text, &format, rect.width())
            .min(rect.width());
        let at = POINT {
            x: (rect.left + typed) as i32,
            y: rect.bottom as i32,
        };
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if himc.is_invalid() {
                return;
            }
            let composition = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: at,
                rcArea: RECT::default(),
            };
            let _ = ImmSetCompositionWindow(himc, &composition);
            // The candidate list is a separate window with its own idea of where
            // it belongs; both have to be told, and the second one is the one
            // the user actually sees.
            let candidate = CANDIDATEFORM {
                dwIndex: 0,
                dwStyle: CFS_CANDIDATEPOS,
                ptCurrentPos: at,
                rcArea: RECT::default(),
            };
            let _ = ImmSetCandidateWindow(himc, &candidate);
            let _ = ImmReleaseContext(self.hwnd, himc);
        }
    }

    fn sync_edited_text(&mut self) {
        self.place_ime();
        if let Some((_, text)) = self.editing_todo.as_mut() {
            *text = self.interaction.editing_text.clone();
            self.repaint();
        } else {
            self.field_text = self.interaction.editing_text.clone();
            if self.tab == Tab::Clipboard {
                self.refresh();
            } else {
                self.repaint();
            }
        }
    }

    fn byte_index_at_char(s: &str, char_idx: usize) -> usize {
        s.char_indices()
            .nth(char_idx)
            .map(|(idx, _)| idx)
            .unwrap_or(s.len())
    }

    fn insert_str(&mut self, added: &str) {
        if self.editing_select_all {
            self.interaction.editing_text.clear();
            self.editing_cursor = 0;
            self.editing_select_all = false;
        }
        let len = self.interaction.editing_text.chars().count();
        self.editing_cursor = self.editing_cursor.min(len);
        let byte_pos = Self::byte_index_at_char(&self.interaction.editing_text, self.editing_cursor);
        self.interaction.editing_text.insert_str(byte_pos, added);
        self.editing_cursor += added.chars().count();
        self.sync_edited_text();
    }

    fn backspace(&mut self) {
        if self.editing_select_all {
            self.interaction.editing_text.clear();
            self.editing_cursor = 0;
            self.editing_select_all = false;
            self.sync_edited_text();
            return;
        }
        let len = self.interaction.editing_text.chars().count();
        self.editing_cursor = self.editing_cursor.min(len);
        if self.editing_cursor > 0 {
            let remove_at = Self::byte_index_at_char(&self.interaction.editing_text, self.editing_cursor - 1);
            self.interaction.editing_text.remove(remove_at);
            self.editing_cursor -= 1;
        }
        self.sync_edited_text();
    }

    fn delete_forward(&mut self) {
        if self.editing_select_all {
            self.interaction.editing_text.clear();
            self.editing_cursor = 0;
            self.editing_select_all = false;
            self.sync_edited_text();
            return;
        }
        let len = self.interaction.editing_text.chars().count();
        self.editing_cursor = self.editing_cursor.min(len);
        if self.editing_cursor < len {
            let remove_at = Self::byte_index_at_char(&self.interaction.editing_text, self.editing_cursor);
            self.interaction.editing_text.remove(remove_at);
            self.sync_edited_text();
        }
    }

    /// A typed character.
    fn character(&mut self, ch: char) {
        if ch.is_control() || (self.editing_todo.is_none() && !self.field_focused) {
            return;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        self.insert_str(s);
    }

    /// Answer one message. `None` means "not handled".
    fn handle(&mut self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match message {
            WM_PAINT => {
                // The render target draws the whole window, so this only has to
                // mark the region valid after the frame is pushed.
                let mut paint = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::BeginPaint(self.hwnd, &mut paint);
                }
                self.repaint();
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::EndPaint(self.hwnd, &paint);
                }
                Some(LRESULT(0))
            }
            windows::Win32::UI::WindowsAndMessaging::WM_ERASEBKGND => Some(LRESULT(1)),
            WM_MOUSEMOVE => {
                let (x, y) = point_of(lparam);
                if self.scroll_drag.is_dragging() {
                    self.scrollbar_drag_to(y);
                } else if self.update_hover(x, y, true) {
                    self.repaint();
                }
                if !self.tracking_leave {
                    // Asked for once per entry: without it the panel never learns
                    // that the pointer left, and the last row stays lit.
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut track);
                    }
                    self.tracking_leave = true;
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking_leave = false;
                if self.update_hover(0.0, 0.0, false) {
                    self.repaint();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let (x, y) = point_of(lparam);
                self.click(x, y);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                self.end_scroll_drag();
                let _ = unsafe { ReleaseCapture() };
                Some(LRESULT(0))
            }
            // Capture can be lost mid-drag — the panel deactivating, another
            // window taking the mouse — and the button-up never arrives. The
            // drag ends here instead, glide or no.
            WM_CAPTURECHANGED => {
                self.end_scroll_drag();
                Some(LRESULT(0))
            }
            WM_TIMER => {
                if wparam.0 == SCROLL_TIMER_ID {
                    self.scroll_glide_tick();
                    Some(LRESULT(0))
                } else if wparam.0 == IDLE_RELEASE_TIMER_ID {
                    self.release_idle_resources();
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_MOUSEWHEEL => {
                let notches = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0;
                self.scroll_by(notches);
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let control = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                self.key(wparam.0 as u32, control);
                Some(LRESULT(0))
            }
            WM_CHAR => {
                if let Some(ch) = char::from_u32(wparam.0 as u32) {
                    self.character(ch);
                }
                Some(LRESULT(0))
            }
            WM_SETCURSOR => {
                // Only the client area is ours; the frame is not drawn at all, so
                // there is nothing else to leave to Windows.
                if (lparam.0 & 0xFFFF) as u32 != HTCLIENT {
                    return None;
                }
                let id = if self.field_focused {
                    IDC_IBEAM
                } else if self.interaction.hover_button.is_some()
                    || self.interaction.hover_tab.is_some()
                    || self.interaction.hover_close
                    || self.interaction.hover_footer
                    || self.interaction.hover_segment.is_some()
                    || self.interaction.hover_checkbox.is_some()
                    || self.interaction.hover_scrollbar
                    || self.interaction.hover_airpods.is_some()
                {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                unsafe {
                    if let Ok(cursor) = LoadCursorW(None, id) {
                        SetCursor(Some(cursor));
                    }
                }
                Some(LRESULT(1))
            }
            // Losing the foreground is the "clicked elsewhere" that dismisses a
            // popup: `WM_ACTIVATE` with `WA_INACTIVE` in the low word.
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) == 0 {
                    self.hide();
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                self.metrics = Metrics::new(unsafe { GetDpiForWindow(self.hwnd) });
                self.painter = Painter::new().ok();
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    let rect = unsafe { *suggested };
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            None,
                            rect.left,
                            rect.top,
                            rect.right - rect.left,
                            rect.bottom - rect.top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                self.refresh();
                Some(LRESULT(0))
            }
            WM_APP_SHOW => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), IDLE_RELEASE_TIMER_ID);
                }
                self.metrics = Metrics::new(unsafe { GetDpiForWindow(self.hwnd) });
                let enabled = self.host.enabled_tabs();
                let Some(wanted) = resolve_active_tab(self.host.remembered_tab(), enabled) else {
                    unsafe {
                        let _ = ShowWindow(self.hwnd, SW_HIDE);
                    }
                    return Some(LRESULT(0));
                };
                if wanted != self.tab {
                    self.switch_tab(wanted);
                } else {
                    self.refresh();
                }
                unsafe {
                    let _ = SetForegroundWindow(self.hwnd);
                }
                Some(LRESULT(0))
            }
            WM_APP_REFRESH => {
                if unsafe { IsWindowVisible(self.hwnd).as_bool() } {
                    self.refresh();
                }
                Some(LRESULT(0))
            }
            WM_SETTINGCHANGE => {
                self.host.system_theme_changed();
                if unsafe { IsWindowVisible(self.hwnd).as_bool() } {
                    self.refresh();
                }
                Some(LRESULT(0))
            }
            WM_APP_HIDE | WM_CLOSE => {
                self.hide();
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

/// Create the window and pump its messages. Blocks the calling thread.
fn run(
    host: Arc<dyn Host>,
    slot: Arc<AtomicIsize>,
    starting: Arc<AtomicBool>,
    geometry: (i32, i32, i32, i32),
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let instance = unsafe { GetModuleHandleW(None)? };
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    // A second registration in the same process fails benignly.
    unsafe { RegisterClassExW(&class) };

    let (x, y, width, height) = geometry;
    let enabled = host.enabled_tabs();
    let Some(tab) = resolve_active_tab(host.remembered_tab(), enabled) else {
        return Ok(());
    };
    let hwnd = unsafe {
        CreateWindowExW(
            // No activation flag: the panel must not take the foreground from
            // whatever the user was doing.
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            CLASS_NAME,
            w!("WinBeautify"),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }?;

    let mut panel = Panel::new(host, hwnd, tab);
    panel.painter = Painter::new().ok();
    if panel.painter.is_none() {
        tracing::error!("Direct2D is unavailable; the panel cannot be drawn");
    }
    panel.refresh();
    PUMP.with(|pump| *pump.borrow_mut() = Some(panel));
    slot.store(hwnd.0 as isize, Ordering::Release);
    starting.store(false, Ordering::Release);

    unsafe {
        let preference: i32 = DWMWCP_ROUND.0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        // A translucent panel with the desktop blurred behind it, which is what
        // the webview version had: a system backdrop plus the client area
        // extended into the frame, so what the panel draws with an alpha
        // composites over the blur instead of over black.
        let backdrop: i32 = DWMSBT_TRANSIENTWINDOW.0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_SHOWWINDOW,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    let mut message = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            let _ = DispatchMessageW(&message);
        }
    }

    PUMP.with(|pump| *pump.borrow_mut() = None);
    slot.store(0, Ordering::Release);
    Ok(())
}

thread_local! {
    static PUMP: std::cell::RefCell<Option<Panel>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn should_dismiss_on_outside_click(
    rect: (i32, i32, i32, i32),
    pt: (i32, i32),
    on_widget_bar: bool,
) -> bool {
    let inside_flyout = pt.0 >= rect.0 && pt.0 < rect.2 && pt.1 >= rect.1 && pt.1 < rect.3;
    !inside_flyout && !on_widget_bar
}

/// Borrow the thread-local panel, if it can be borrowed.
///
/// A re-entrant message — Windows sends several synchronously from inside a
/// handler like `ShowWindow` — falls through to `DefWindowProc` instead of
/// panicking: a panic inside a window procedure cannot unwind and would abort the
/// whole process.
fn with_panel<R>(f: impl FnOnce(&mut Panel) -> R) -> Option<R> {
    PUMP.with(|pump| {
        let mut slot = pump.try_borrow_mut().ok()?;
        let panel = slot.as_mut()?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(panel))) {
            Ok(result) => Some(result),
            Err(_) => {
                tracing::error!(
                    "the panel hit a bug while handling a message; that message was skipped"
                );
                None
            }
        }
    })
}

/// The window coordinates in a mouse message.
fn point_of(lparam: LPARAM) -> (f32, f32) {
    (
        (lparam.0 & 0xFFFF) as i16 as f32,
        ((lparam.0 >> 16) & 0xFFFF) as i16 as f32,
    )
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Answered without the panel state: it arrives while the window is being
    // created, before the state exists. Returning 0 makes the client area the
    // whole window, which is what leaves room for the header drawn here.
    if message == WM_NCCALCSIZE {
        return LRESULT(0);
    }
    if message == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    match with_panel(|panel| panel.handle(message, wparam, lparam)) {
        Some(Some(result)) => result,
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn resolve_active_tab(requested: Tab, enabled: (bool, bool, bool)) -> Option<Tab> {
    let is_enabled = |tab| match tab {
        Tab::Todo => enabled.0,
        Tab::Clipboard => enabled.1,
        Tab::AirPods => enabled.2,
    };
    if is_enabled(requested) {
        Some(requested)
    } else if enabled.0 {
        Some(Tab::Todo)
    } else if enabled.1 {
        Some(Tab::Clipboard)
    } else if enabled.2 {
        Some(Tab::AirPods)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_class_name_is_namespaced() {
        let expected: Vec<u16> = "WinBeautify.Flyout\0".encode_utf16().collect();
        let actual = unsafe { std::slice::from_raw_parts(CLASS_NAME.as_ptr(), expected.len()) };
        assert_eq!(actual, expected.as_slice());
    }

    #[test]
    fn resolve_active_tab_falls_back_or_returns_none() {
        assert_eq!(
            resolve_active_tab(Tab::Clipboard, (true, true, true)),
            Some(Tab::Clipboard)
        );
        assert_eq!(
            resolve_active_tab(Tab::Clipboard, (true, false, false)),
            Some(Tab::Todo)
        );
        assert_eq!(
            resolve_active_tab(Tab::Todo, (false, true, false)),
            Some(Tab::Clipboard)
        );
        assert_eq!(
            resolve_active_tab(Tab::Todo, (false, false, true)),
            Some(Tab::AirPods)
        );
        assert_eq!(resolve_active_tab(Tab::Todo, (false, false, false)), None);
    }

    #[test]
    fn outside_click_hook_predicate_respects_flyout_bounds_and_widget_bar() {
        let rect = (100, 100, 480, 580);
        assert!(!should_dismiss_on_outside_click(rect, (200, 300), false));
        assert!(!should_dismiss_on_outside_click(rect, (50, 900), true));
        assert!(should_dismiss_on_outside_click(rect, (50, 300), false));
        assert!(should_dismiss_on_outside_click(rect, (480, 300), false));
    }
}
