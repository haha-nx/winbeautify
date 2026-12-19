//! The settings page, as data.
//!
//! Every control the settings window draws comes from the tables in this file.
//! That is deliberate: the page has around sixty of them, and hand-writing a
//! paint routine, a hit test and a write-back branch per control is how a port
//! like this rots. Here the *only* per-field code is a row in a table, and the
//! drawing, layout and interaction code is shared.
//!
//! It also makes the page testable without a window: [`crate::access`] can be
//! driven over every path in these tables, which is what
//! `every_field_round_trips` does — a typo in a path fails the test suite rather
//! than silently doing nothing when the user drags a slider.

use beautify_core::config::{
    Config, LyricProvider, MediaSlotMode, TaskbarMode, WidgetAnchor, WidgetColorMode,
};

use crate::devices::DeviceListKind;

/// How a numeric value is rendered next to its slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `0.78` → `78%`
    Percent,
    /// `150` → `150 ms`
    Milliseconds,
    /// `-250` → `-250 ms`, with an explicit sign so "earlier" reads as positive.
    SignedMilliseconds,
    /// `2.5` → `2.5×`
    Multiplier,
    /// `0.65` → `0.65`
    Decimal,
    /// `8` → `8 px`, and `0` → `直角`
    PixelsOrSquare,
    /// `120` → `120 px`
    Pixels,
    /// `4` → `4 秒`
    Seconds,
    /// `500` → `500 条`
    Items,
    /// `-68` → `-68 dBm`
    Decibels,
}

impl Format {
    /// Render `value` the way the row shows it.
    pub fn render(self, value: f64) -> String {
        match self {
            Format::Percent => format!("{}%", (value * 100.0).round() as i64),
            Format::Milliseconds => format!("{} ms", value.round() as i64),
            Format::SignedMilliseconds => {
                let ms = value.round() as i64;
                if ms > 0 {
                    format!("+{ms} ms")
                } else {
                    format!("{ms} ms")
                }
            }
            Format::Multiplier => format!("{value:.1}×"),
            Format::Decimal => format!("{value:.2}"),
            Format::PixelsOrSquare => {
                if value.round() as i64 == 0 {
                    "直角".to_string()
                } else {
                    format!("{} px", value.round() as i64)
                }
            }
            Format::Pixels => format!("{} px", value.round() as i64),
            Format::Seconds => format!("{} 秒", value.round() as i64),
            Format::Items => format!("{} 条", value.round() as i64),
            Format::Decibels => format!("{} dBm", value.round() as i64),
        }
    }
}

/// A numeric slider.
#[derive(Debug, Clone, Copy)]
pub struct Slider {
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub format: Format,
}

/// One entry of a dropdown.
#[derive(Debug, Clone, Copy)]
pub struct Choice {
    /// The stored value.
    pub value: &'static str,
    /// What the row displays.
    pub label: &'static str,
}

/// Something a button does. The window turns these into host calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionId {
    TestLyricProvider,
    OpenLyricsDir,
    OpenDataDir,
    OpenLogsDir,
    ClearClipboardUnpinned,
    ClearClipboardAll,
    ExportTodosMarkdown,
    ExportTodosJson,
    /// Start a region capture.
    StartSnip,
    /// Dismiss every pinned image.
    CloseAllPins,
    InstallAgentHooks,
    RemoveAgentHooks,
    ResetIslandPosition,
    AirPodsSwitchAudio,
    CheckUpdate,
    InstallUpdate,
    Quit,
}

/// A live value the 关于 page reports but cannot change.
///
/// Only the *key* is static; the value comes from the host at paint time, which
/// is what keeps the about page inside the same tables-plus-live-values scheme
/// as every other read-only row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoKey {
    Version,
    Renderer,
    Build,
    ConfigPath,
    DataDir,
    LogsDir,
    AirPodsStatus,
    /// What the last action row did, so a button that reports a result has
    /// somewhere to report it.
    LastAction,
}

/// A button under an action row.
#[derive(Debug, Clone, Copy)]
pub struct Button {
    pub label: &'static str,
    pub action: ActionId,
    /// Styled as destructive.
    pub danger: bool,
}

/// Which live value an inline status capsule shows beside a switch label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Clipboard,
}

/// The control a field renders as.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// An on/off pill.
    Switch,
    Slider(Slider),
    /// A dropdown. The first choice is the default when nothing matches.
    Select(&'static [Choice]),
    /// `#RRGGBB`, with a colour picker and a hex box.
    Color,
    /// A text box whose contents are a number.
    Number {
        min: i64,
        max: i64,
        suffix: &'static str,
    },
    Text {
        placeholder: &'static str,
    },
    /// A key combination, recorded by pressing it rather than typed. Typing was
    /// the wrong affordance: the string is not the thing the user has in mind,
    /// the key press is, and a typo silently registers nothing.
    Hotkey,
    /// A list of ticked items, drawn as one checkbox per entry.
    ///
    /// Unlike every other control this one is **variable height**: the contents
    /// are the audio endpoints the machine happens to have, which the schema
    /// cannot know. The rows come from [`crate::window::Host::audio_devices`]
    /// and are resolved against the config by [`crate::devices::resolve`].
    ///
    /// The value at `path` is the ordered list of ticked ids, so the control
    /// covers both "which devices" and "in what order" — the arrows only
    /// reshuffle the same array.
    CheckboxList(DeviceListKind),
    /// A read-only key/value row whose value the host supplies. The label comes
    /// from the table; the value does not exist until something is running.
    Info(InfoKey),
    Action(&'static [Button]),
}

impl Kind {
    /// Does this control bind to a config value?
    ///
    /// Info and action rows only report or run something, so none of them has a
    /// path — which is what the schema tests rely on.
    pub fn holds_value(&self) -> bool {
        !matches!(self, Kind::Info(_) | Kind::Action(_))
    }

    /// Is this control something the pointer can act on?
    ///
    /// A read-only row still occupies a rectangle, but there is nothing to click
    /// and nothing to type, so the hit tester must not offer a hover state for
    /// it.
    pub fn is_interactive(&self) -> bool {
        !matches!(self, Kind::Info(_))
    }
}

/// One row.
#[derive(Debug, Clone, Copy)]
pub struct Field {
    /// The config path, e.g. `widget.opacity`. Empty for info and action rows.
    pub path: &'static str,
    pub label: &'static str,
    pub hint: Option<&'static str>,
    pub kind: Kind,
    /// Extra visibility rule beyond "the module is on".
    pub when: Option<fn(&Config) -> bool>,
    /// Optional inline live status capsule drawn right next to the label when active.
    pub badge: Option<StatusKind>,
}

/// A group of rows under an optional heading.
#[derive(Debug, Clone, Copy)]
pub struct Card {
    pub title: Option<&'static str>,
    pub fields: &'static [Field],
}

/// One page of the sidebar.
#[derive(Debug, Clone, Copy)]
pub struct Section {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub cards: &'static [Card],
    /// The about page is not a form and is rendered separately.
    pub is_about: bool,
}

// ---------------------------------------------------------------------------
// Shared option lists
// ---------------------------------------------------------------------------

/// The taskbar backdrop modes, in the order the page lists them. Reused by
/// `taskbar.mode` and the dynamic override, which is why it is one table rather
/// than two.
///
/// Only 纯色 carries a user-visible tint: the other modes are defined by the
/// material rather than by a colour, so the tint rows behind
/// [`taskbar_solid`] are hidden for them.
pub const MODES: &[Choice] = &[
    Choice {
        value: "normal",
        label: "正常（跟随系统）",
    },
    Choice {
        value: "clear",
        label: "透明",
    },
    Choice {
        value: "blur",
        label: "模糊",
    },
    Choice {
        value: "acrylic",
        label: "亚克力",
    },
    Choice {
        value: "opaque",
        label: "纯色",
    },
];

const WIDGET_COLOR_MODES: &[Choice] = &[
    Choice {
        value: "theme",
        label: "跟随软件主题",
    },
    Choice {
        value: "custom",
        label: "自定义",
    },
];

const MEDIA_SLOT_MODES: &[Choice] = &[
    Choice {
        value: "lyrics",
        label: "显示歌词",
    },
    Choice {
        value: "controls",
        label: "显示控件",
    },
    Choice {
        value: "off",
        label: "都不显示",
    },
];

// ---------------------------------------------------------------------------
// The colour palette a swatch opens
// ---------------------------------------------------------------------------

/// Columns of the palette: one hue step every 30°.
pub const SWATCH_COLUMNS: usize = 12;
/// Rows of the palette: a grayscale ramp on top of eight brightness steps.
pub const SWATCH_ROWS: usize = 9;

/// The colour at `(row, column)` of the palette.
///
/// Row 0 is a grayscale ramp — white at the leading edge, black at the trailing
/// one — which is the row a taskbar tint actually wants most of the time. The
/// rows below it are the twelve hues at eight brightnesses, so the interesting
/// colours are one click away without a picker that has to be dragged.
pub fn swatch_color(row: usize, column: usize) -> beautify_core::geometry::Color {
    let column = column.min(SWATCH_COLUMNS - 1);
    let row = row.min(SWATCH_ROWS - 1);
    let last = (SWATCH_COLUMNS - 1) as f32;
    if row == 0 {
        let level = 1.0 - column as f32 / last;
        return grey(level);
    }
    let shades = (SWATCH_ROWS - 1) as f32;
    let level = 1.0 - (row - 1) as f32 / shades;
    hsv(column as f32 * (360.0 / SWATCH_COLUMNS as f32), 1.0, level)
}

fn grey(level: f32) -> beautify_core::geometry::Color {
    let byte = (level.clamp(0.0, 1.0) * 255.0).round() as u8;
    beautify_core::geometry::Color::rgb(byte, byte, byte)
}

/// HSV — hue in degrees, saturation and value in `0..=1` — to sRGB.
///
/// Written out rather than pulled in: it is fifteen lines, and the palette is
/// the only thing in the process that needs it.
fn hsv(hue: f32, saturation: f32, value: f32) -> beautify_core::geometry::Color {
    let sector = hue.rem_euclid(360.0) / 60.0;
    let chroma = value * saturation;
    let second = chroma * (1.0 - (sector % 2.0 - 1.0).abs());
    let base = value - chroma;
    let (r, g, b) = match sector as u32 {
        0 => (chroma, second, 0.0),
        1 => (second, chroma, 0.0),
        2 => (0.0, chroma, second),
        3 => (0.0, second, chroma),
        4 => (second, 0.0, chroma),
        _ => (chroma, 0.0, second),
    };
    let byte = |channel: f32| ((channel + base).clamp(0.0, 1.0) * 255.0).round() as u8;
    beautify_core::geometry::Color::rgb(byte(r), byte(g), byte(b))
}

const ANCHORS: &[Choice] = &[
    Choice {
        value: "taskbar-right",
        label: "任务栏 · 通知区域左侧",
    },
    Choice {
        value: "taskbar-left",
        label: "任务栏 · 左侧",
    },
];

const LYRIC_PROVIDERS: &[Choice] = &[
    Choice {
        value: "auto",
        label: "自动（按播放器优先匹配）",
    },
    Choice {
        value: "off",
        label: "关闭（只读本地 .lrc）",
    },
    Choice {
        value: "netease",
        label: "网易云音乐",
    },
    Choice {
        value: "qq",
        label: "QQ 音乐",
    },
    Choice {
        value: "kugou",
        label: "酷狗音乐",
    },
    Choice {
        value: "lrclib",
        label: "LRCLIB（国际曲库）",
    },
    Choice {
        value: "custom",
        label: "自定义接口",
    },
];

/// Which side of the audio stack a double-click drives.
///
/// The labels are written out rather than derived from the enum so they stay
/// consistent with the rest of the page's wording; a test below checks that
/// every storable mode is offered here.
const AUDIO_MODES: &[Choice] = &[
    Choice {
        value: "speakers",
        label: "仅切换扬声器",
    },
    Choice {
        value: "microphones",
        label: "仅切换麦克风",
    },
    Choice {
        value: "both",
        label: "同时切换",
    },
];

// ---------------------------------------------------------------------------
// Visibility rules
// ---------------------------------------------------------------------------

fn taskbar_on(c: &Config) -> bool {
    c.taskbar.enabled
}
/// Only the solid and acrylic modes have a tint the user can set. The
/// translucent modes still read the stored colour, so switching away and back
/// does not lose it, but they are defined by their material rather than by a
/// colour.
fn taskbar_tint(c: &Config) -> bool {
    c.taskbar.enabled && matches!(c.taskbar.mode, TaskbarMode::Opaque | TaskbarMode::Acrylic)
}
fn taskbar_dynamic(c: &Config) -> bool {
    c.taskbar.enabled && c.taskbar.dynamic_mode
}
fn widget_on(c: &Config) -> bool {
    c.widget.enabled
}
fn widget_custom_foreground(c: &Config) -> bool {
    c.widget.enabled && c.widget.color_mode == WidgetColorMode::Custom
}
fn island_on(c: &Config) -> bool {
    c.island.enabled
}
fn island_follow_cursor_on(c: &Config) -> bool {
    c.island.enabled && c.island.follow_cursor_monitor
}
fn island_agent_on(c: &Config) -> bool {
    c.island.enabled && c.island.agent_enabled
}
fn media_on(c: &Config) -> bool {
    c.media.enabled
}
fn media_component_on(c: &Config) -> bool {
    c.media.enabled && !c.media_uses_island()
}
fn media_spectrum(c: &Config) -> bool {
    c.media.enabled && c.media.show_spectrum
}
fn media_lyrics(c: &Config) -> bool {
    c.media.enabled && (c.media_uses_island() || c.media.slot_mode == MediaSlotMode::Lyrics)
}
fn media_custom(c: &Config) -> bool {
    c.media.enabled && c.media.lyric_provider == LyricProvider::Custom
}
fn clipboard_on(c: &Config) -> bool {
    c.clipboard.enabled
}
fn todo_on(c: &Config) -> bool {
    c.todo.enabled
}
fn snip_on(c: &Config) -> bool {
    c.snip.enabled
}

/// Is the audio switcher armed at all?
///
/// Everything below it hangs off this: with the feature off the tray icon is
/// WinBeautify's own and none of the device rows mean anything.
fn audio_on(c: &Config) -> bool {
    c.audio_switch.enabled
}

/// The playback list, shown only when the mode actually drives playback.
///
/// Hiding it rather than disabling it is deliberate: a list of ticked playback
/// devices under "仅切换麦克风" invites the user to tick things that will never
/// be used.
fn audio_speakers(c: &Config) -> bool {
    c.audio_switch.enabled && c.audio_switch.mode.covers_speakers()
}

/// The recording list; see [`audio_speakers`].
fn audio_microphones(c: &Config) -> bool {
    c.audio_switch.enabled && c.audio_switch.mode.covers_microphones()
}
fn airpods_on(c: &Config) -> bool {
    c.airpods.enabled
}
fn airpods_island_on(c: &Config) -> bool {
    c.airpods.enabled && c.airpods.show_in_island
}
fn airpods_popup_on(c: &Config) -> bool {
    c.airpods.enabled && c.airpods.show_in_island && c.airpods.lid_open_popup
}

/// A checkbox list row for one side of the audio stack.
///
/// The label is not drawn for this kind — the list needs the full width, and
/// the card's own title names the side — but it is still filled in, because a
/// row without a label is indistinguishable from a mistake when the schema is
/// read or tested.
const fn device_list(kind: DeviceListKind, label: &'static str) -> Field {
    Field {
        path: kind.path(),
        label,
        hint: None,
        kind: Kind::CheckboxList(kind),
        when: None,
        badge: None,
    }
}

/// Shorthand for a switch row.
const fn switch(path: &'static str, label: &'static str) -> Field {
    Field {
        path,
        label,
        hint: None,
        kind: Kind::Switch,
        when: None,
        badge: None,
    }
}

/// Shorthand for a switch row that carries an inline status capsule beside its label.
const fn switch_with_badge(path: &'static str, label: &'static str, status: StatusKind) -> Field {
    Field {
        path,
        label,
        hint: None,
        kind: Kind::Switch,
        when: None,
        badge: Some(status),
    }
}

/// Shorthand for a slider row.
const fn slider(
    path: &'static str,
    label: &'static str,
    min: f64,
    max: f64,
    step: f64,
    format: Format,
) -> Field {
    Field {
        path,
        label,
        hint: None,
        kind: Kind::Slider(Slider {
            min,
            max,
            step,
            format,
        }),
        when: None,
        badge: None,
    }
}

/// Shorthand for a select row.
const fn select(path: &'static str, label: &'static str, options: &'static [Choice]) -> Field {
    Field {
        path,
        label,
        hint: None,
        kind: Kind::Select(options),
        when: None,
        badge: None,
    }
}

/// Shorthand for a colour row.
const fn color(path: &'static str, label: &'static str) -> Field {
    Field {
        path,
        label,
        hint: None,
        kind: Kind::Color,
        when: None,
        badge: None,
    }
}

/// Shorthand for a hotkey row.
const fn hotkey(path: &'static str, label: &'static str) -> Field {
    Field {
        path,
        label,
        hint: None,
        kind: Kind::Hotkey,
        when: None,
        badge: None,
    }
}

/// Shorthand for a read-only key/value row.
const fn info(key: InfoKey, label: &'static str) -> Field {
    Field {
        path: "",
        label,
        hint: None,
        kind: Kind::Info(key),
        when: None,
        badge: None,
    }
}

/// Attach a visibility rule.
const fn when(mut field: Field, rule: fn(&Config) -> bool) -> Field {
    field.when = Some(rule);
    field
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

const TASKBAR: &[Card] = &[
    Card {
        title: None,
        fields: &[switch("taskbar.enabled", "启用任务栏美化")],
    },
    Card {
        title: Some("效果"),
        fields: &[
            when(select("taskbar.mode", "背景模式", MODES), taskbar_on),
            // Only the modes that carry a tint offer one. `taskbar_on` here
            // would show a colour picker for 透明 and 模糊, which have no tint
            // and ignore the value — `the_tint_rows_follow_the_mode` pins it.
            when(color("taskbar.color", "主题色"), taskbar_tint),
            when(
                switch("taskbar.show_hairline", "显示任务栏顶部细线"),
                taskbar_on,
            ),
        ],
    },
    Card {
        title: Some("行为"),
        fields: &[
            when(switch("taskbar.dynamic_mode", "动态模式"), taskbar_on),
            when(
                select("taskbar.dynamic_mode_override", "窗口最大化时使用", MODES),
                taskbar_dynamic,
            ),
            when(
                switch("taskbar.hide_on_fullscreen", "全屏应用时还原为系统默认"),
                taskbar_on,
            ),
        ],
    },
];

const WIDGET: &[Card] = &[
    Card {
        title: None,
        fields: &[
            switch("widget.enabled", "显示小组件栏"),
            when(
                slider("widget.scale", "大小缩放", 0.6, 1.8, 0.05, Format::Percent),
                widget_on,
            ),
        ],
    },
    Card {
        title: Some("位置"),
        fields: &[
            when(select("widget.anchor", "锚点", ANCHORS), widget_on),
            when(
                slider(
                    "widget.offset_x",
                    "水平偏移",
                    -200.0,
                    200.0,
                    2.0,
                    Format::Pixels,
                ),
                widget_on,
            ),
            when(
                slider(
                    "widget.offset_y",
                    "垂直偏移",
                    -30.0,
                    30.0,
                    1.0,
                    Format::Pixels,
                ),
                widget_on,
            ),
        ],
    },
    Card {
        title: Some("颜色"),
        fields: &[
            when(
                slider(
                    "widget.opacity",
                    "背景不透明度",
                    0.0,
                    1.0,
                    0.01,
                    Format::Percent,
                ),
                widget_on,
            ),
            when(color("widget.background", "背景色"), widget_on),
            when(
                select("widget.color_mode", "前景颜色", WIDGET_COLOR_MODES),
                widget_on,
            ),
            when(
                color("widget.foreground", "自定义前景色"),
                widget_custom_foreground,
            ),
        ],
    },
    Card {
        title: Some("展开面板"),
        fields: &[
            when(
                slider(
                    "widget.flyout_width",
                    "宽度",
                    300.0,
                    640.0,
                    10.0,
                    Format::Pixels,
                ),
                widget_on,
            ),
            when(
                slider(
                    "widget.flyout_height",
                    "高度",
                    320.0,
                    800.0,
                    10.0,
                    Format::Pixels,
                ),
                widget_on,
            ),
        ],
    },
];

const ISLAND: &[Card] = &[
    Card {
        title: None,
        fields: &[
            switch("island.enabled", "启用灵动岛"),
            when(
                slider(
                    "island.scale",
                    "灵动岛缩放",
                    0.6,
                    1.8,
                    0.05,
                    Format::Percent,
                ),
                island_on,
            ),
        ],
    },
    Card {
        title: Some("位置"),
        fields: &[
            when(
                slider(
                    "island.offset_x",
                    "水平偏移",
                    -800.0,
                    800.0,
                    2.0,
                    Format::Pixels,
                ),
                island_on,
            ),
            when(
                slider(
                    "island.offset_y",
                    "垂直偏移",
                    -30.0,
                    200.0,
                    1.0,
                    Format::Pixels,
                ),
                island_on,
            ),
            when(
                Field {
                    path: "",
                    label: "默认位置",
                    hint: None,
                    kind: Kind::Action(&[Button {
                        label: "重置位置",
                        action: ActionId::ResetIslandPosition,
                        danger: false,
                    }]),
                    when: None,
                    badge: None,
                },
                island_on,
            ),
        ],
    },
    Card {
        title: Some("显示与行为"),
        fields: &[
            when(switch("island.show_media", "音乐组件上岛"), island_on),
            when(
                switch("island.follow_cursor_monitor", "多显示器随屏调度"),
                island_on,
            ),
            when(
                slider(
                    "island.monitor_switch_delay_secs",
                    "切屏调度延时",
                    0.0,
                    10.0,
                    1.0,
                    Format::Seconds,
                ),
                island_follow_cursor_on,
            ),
            when(
                switch("island.hide_on_fullscreen", "全屏应用时自动隐藏"),
                island_on,
            ),
        ],
    },
    Card {
        title: Some("Agent 状态提醒"),
        fields: &[
            when(
                switch("island.agent_enabled", "启用 Agent 工作状态提醒"),
                island_on,
            ),
            when(
                switch(
                    "island.agent_bg_follow_state",
                    "Agent 灵动岛背景跟随状态变化",
                ),
                island_agent_on,
            ),
            when(
                switch("island.agent_antigravity", "监控 Antigravity"),
                island_agent_on,
            ),
            when(
                switch("island.agent_dsh", "监控 DeepSeek Harness (dsh)"),
                island_agent_on,
            ),
            when(
                switch(
                    "island.agent_other",
                    "监控 ChatGPT / Codex / Claude / Cursor",
                ),
                island_agent_on,
            ),
            when(
                slider(
                    "island.agent_done_seconds",
                    "完成提醒停留",
                    2.0,
                    12.0,
                    1.0,
                    Format::Seconds,
                ),
                island_agent_on,
            ),
            when(
                Field {
                    path: "",
                    label: "CLI 钩子",
                    hint: None,
                    kind: Kind::Action(&[
                        Button {
                            label: "一键接入 Hook",
                            action: ActionId::InstallAgentHooks,
                            danger: false,
                        },
                        Button {
                            label: "移除 Hook",
                            action: ActionId::RemoveAgentHooks,
                            danger: true,
                        },
                    ]),
                    when: None,
                    badge: None,
                },
                island_agent_on,
            ),
        ],
    },
];

const MEDIA: &[Card] = &[
    Card {
        title: None,
        fields: &[switch("media.enabled", "启用媒体模块")],
    },
    Card {
        title: Some("显示"),
        fields: &[
            when(
                select("media.slot_mode", "显示内容", MEDIA_SLOT_MODES),
                media_component_on,
            ),
            when(
                slider(
                    "widget.lyric_max_width",
                    "歌词最大宽度",
                    120.0,
                    600.0,
                    10.0,
                    Format::Pixels,
                ),
                media_lyrics,
            ),
            when(switch("media.show_spectrum", "显示频谱"), media_on),
            when(
                slider(
                    "media.spectrum_sensitivity",
                    "灵敏度",
                    0.2,
                    4.0,
                    0.1,
                    Format::Multiplier,
                ),
                media_spectrum,
            ),
            when(
                slider(
                    "media.spectrum_smoothing",
                    "回落平滑",
                    0.0,
                    0.95,
                    0.05,
                    Format::Decimal,
                ),
                media_spectrum,
            ),
        ],
    },
    Card {
        title: Some("歌词来源"),
        fields: &[
            when(
                select("media.lyric_provider", "歌词来源", LYRIC_PROVIDERS),
                media_on,
            ),
            when(
                Field {
                    path: "media.online_api",
                    label: "自定义接口地址",
                    hint: None,
                    kind: Kind::Text {
                        placeholder: "https://example.com/lrc?title={title}&artist={artist}",
                    },
                    when: None,
                    badge: None,
                },
                media_custom,
            ),
            when(
                slider(
                    "media.lyric_offset_ms",
                    "歌词偏移",
                    -5000.0,
                    5000.0,
                    50.0,
                    Format::SignedMilliseconds,
                ),
                media_lyrics,
            ),
            when(
                Field {
                    path: "",
                    label: "歌词排错",
                    hint: None,
                    kind: Kind::Action(&[
                        Button {
                            label: "测试当前来源",
                            action: ActionId::TestLyricProvider,
                            danger: false,
                        },
                        Button {
                            label: "打开歌词目录",
                            action: ActionId::OpenLyricsDir,
                            danger: false,
                        },
                    ]),
                    when: None,
                    badge: None,
                },
                media_on,
            ),
        ],
    },
];

const CLIPBOARD: &[Card] = &[
    Card {
        title: None,
        fields: &[switch_with_badge(
            "clipboard.enabled",
            "启用剪贴板历史",
            StatusKind::Clipboard,
        )],
    },
    Card {
        title: Some("记录规则"),
        fields: &[
            when(
                slider(
                    "clipboard.max_entries",
                    "最多保存条数",
                    50.0,
                    2000.0,
                    50.0,
                    Format::Items,
                ),
                clipboard_on,
            ),
            when(switch("clipboard.capture_images", "保存图片"), clipboard_on),
        ],
    },
    Card {
        title: Some("数据"),
        fields: &[when(
            Field {
                path: "",
                label: "清理历史",
                hint: None,
                kind: Kind::Action(&[
                    Button {
                        label: "清空未收藏",
                        action: ActionId::ClearClipboardUnpinned,
                        danger: true,
                    },
                    Button {
                        label: "全部清空",
                        action: ActionId::ClearClipboardAll,
                        danger: true,
                    },
                ]),
                when: None,
                badge: None,
            },
            clipboard_on,
        )],
    },
];

const AIRPODS: &[Card] = &[
    Card {
        title: None,
        fields: &[switch("airpods.enabled", "启用耳机适配")],
    },
    Card {
        title: Some("显示与弹窗"),
        fields: &[
            when(
                switch("airpods.show_in_widget", "任务栏小组件常驻显示电量"),
                airpods_on,
            ),
            when(
                switch("airpods.show_in_island", "灵动岛显示耳机连接卡片"),
                airpods_on,
            ),
            when(
                switch("airpods.lid_open_popup", "开盖/连接时自动弹出灵动岛"),
                airpods_island_on,
            ),
            when(
                slider(
                    "airpods.popup_seconds",
                    "自动弹窗停留",
                    2.0,
                    30.0,
                    1.0,
                    Format::Seconds,
                ),
                airpods_popup_on,
            ),
        ],
    },
    Card {
        title: Some("蓝牙与自动联动"),
        fields: &[
            when(
                switch("airpods.paired_only", "仅显示系统已配对设备"),
                airpods_on,
            ),
            when(
                slider(
                    "airpods.rssi_threshold",
                    "近场触发信号强度",
                    -90.0,
                    -40.0,
                    2.0,
                    Format::Decibels,
                ),
                airpods_on,
            ),
            when(
                switch("airpods.auto_switch_audio", "连接后自动切换音频输出"),
                airpods_on,
            ),
            when(info(InfoKey::AirPodsStatus, "设备状态"), airpods_on),
            when(
                Field {
                    path: "",
                    label: "快捷操作",
                    hint: None,
                    kind: Kind::Action(&[Button {
                        label: "切到耳机输出",
                        action: ActionId::AirPodsSwitchAudio,
                        danger: false,
                    }]),
                    when: None,
                    badge: None,
                },
                airpods_on,
            ),
        ],
    },
];

const TODO: &[Card] = &[
    Card {
        title: None,
        fields: &[
            switch("todo.enabled", "启用任务清单"),
            when(switch("todo.show_badge", "显示未完成数量角标"), todo_on),
            when(
                switch("todo.carry_over", "启动时把未完成任务顺延到今天"),
                todo_on,
            ),
        ],
    },
    Card {
        title: Some("导出"),
        fields: &[when(
            Field {
                path: "",
                label: "导出任务",
                hint: None,
                kind: Kind::Action(&[
                    Button {
                        label: "复制 Markdown",
                        action: ActionId::ExportTodosMarkdown,
                        danger: false,
                    },
                    Button {
                        label: "复制 JSON",
                        action: ActionId::ExportTodosJson,
                        danger: false,
                    },
                ]),
                when: None,
                badge: None,
            },
            todo_on,
        )],
    },
];

const SYSTEM: &[Card] = &[Card {
    title: None,
    fields: &[
        switch("general.autostart", "开机自动启动"),
        hotkey("clipboard.hotkey", "剪贴板快捷键"),
        hotkey("clipboard.pin_hotkey", "贴图快捷键"),
        hotkey("todo.hotkey", "任务清单快捷键"),
    ],
}];

const SNIP: &[Card] = &[
    Card {
        title: None,
        fields: &[
            switch("snip.enabled", "启用截图"),
            when(hotkey("snip.hotkey", "截图快捷键"), snip_on),
            when(
                Field {
                    path: "",
                    label: "立即截图",
                    hint: None,
                    kind: Kind::Action(&[Button {
                        label: "开始截图",
                        action: ActionId::StartSnip,
                        danger: false,
                    }]),
                    when: None,
                    badge: None,
                },
                snip_on,
            ),
        ],
    },
    Card {
        title: Some("结果"),
        fields: &[
            when(switch("snip.copy_to_clipboard", "复制到剪贴板"), snip_on),
            when(switch("snip.auto_pin", "同时贴到屏幕上"), snip_on),
            when(
                slider("snip.dim", "选区外遮罩", 0.0, 0.85, 0.05, Format::Percent),
                snip_on,
            ),
        ],
    },
    Card {
        title: Some("贴图"),
        fields: &[when(
            Field {
                path: "",
                label: "屏幕上可能有之前留下的贴图",
                hint: None,
                kind: Kind::Action(&[Button {
                    label: "关闭全部贴图",
                    action: ActionId::CloseAllPins,
                    danger: true,
                }]),
                when: None,
                badge: None,
            },
            snip_on,
        )],
    },
];

/// Double-click the tray icon to hop between audio devices.
const AUDIO: &[Card] = &[
    Card {
        title: None,
        fields: &[
            switch("audio_switch.enabled", "双击托盘图标切换音频设备"),
            when(
                select("audio_switch.mode", "切换方式", AUDIO_MODES),
                audio_on,
            ),
        ],
    },
    Card {
        title: Some("播放设备"),
        fields: &[when(
            device_list(DeviceListKind::Speakers, "扬声器"),
            audio_speakers,
        )],
    },
    Card {
        title: Some("录音设备"),
        fields: &[when(
            device_list(DeviceListKind::Microphones, "麦克风"),
            audio_microphones,
        )],
    },
];

const ABOUT: &[Card] = &[
    Card {
        title: Some("版本与更新"),
        fields: &[
            info(InfoKey::Version, "版本"),
            switch("general.auto_check_update", "自动检查更新"),
            Field {
                path: "",
                label: "检查版本更新",
                hint: None,
                kind: Kind::Action(&[
                    Button {
                        label: "立即更新",
                        action: ActionId::InstallUpdate,
                        danger: false,
                    },
                    Button {
                        label: "检查版本更新",
                        action: ActionId::CheckUpdate,
                        danger: false,
                    },
                ]),
                when: None,
                badge: None,
            },
        ],
    },
    Card {
        title: Some("位置"),
        fields: &[
            info(InfoKey::ConfigPath, "配置文件"),
            info(InfoKey::DataDir, "数据目录"),
            info(InfoKey::LogsDir, "日志目录"),
            Field {
                path: "",
                label: "打开位置",
                hint: None,
                kind: Kind::Action(&[
                    Button {
                        label: "打开数据目录",
                        action: ActionId::OpenDataDir,
                        danger: false,
                    },
                    Button {
                        label: "打开日志目录",
                        action: ActionId::OpenLogsDir,
                        danger: false,
                    },
                ]),
                when: None,
                badge: None,
            },
        ],
    },
];

/// Every section, in sidebar order.
pub const SECTIONS: &[Section] = &[
    Section {
        id: "taskbar",
        title: "任务栏",
        description: "",
        cards: TASKBAR,
        is_about: false,
    },
    Section {
        id: "widget",
        title: "小组件栏",
        description: "",
        cards: WIDGET,
        is_about: false,
    },
    Section {
        id: "island",
        title: "灵动岛",
        description: "",
        cards: ISLAND,
        is_about: false,
    },
    Section {
        id: "media",
        title: "媒体与歌词",
        description: "",
        cards: MEDIA,
        is_about: false,
    },
    Section {
        id: "clipboard",
        title: "剪贴板",
        description: "",
        cards: CLIPBOARD,
        is_about: false,
    },
    Section {
        id: "todo",
        title: "任务清单",
        description: "",
        cards: TODO,
        is_about: false,
    },
    Section {
        id: "snip",
        title: "截图",
        description: "",
        cards: SNIP,
        is_about: false,
    },
    Section {
        id: "audio",
        title: "音频切换",
        description: "",
        cards: AUDIO,
        is_about: false,
    },
    Section {
        id: "airpods",
        title: "耳机",
        description: "",
        cards: AIRPODS,
        is_about: false,
    },
    Section {
        id: "system",
        title: "快捷键",
        description: "",
        cards: SYSTEM,
        is_about: false,
    },
    Section {
        id: "about",
        title: "关于",
        description: "",
        cards: ABOUT,
        is_about: true,
    },
];

/// Look up a section by id.
pub fn section(id: &str) -> Option<&'static Section> {
    SECTIONS.iter().find(|s| s.id == id)
}

impl Section {
    /// Is this field visible for `config`?
    pub fn shows(&self, field: &Field, config: &Config) -> bool {
        field.when.map(|rule| rule(config)).unwrap_or(true)
    }

    /// The fields of this section that `config` currently shows.
    pub fn visible_fields<'a>(
        &'a self,
        config: &'a Config,
    ) -> impl Iterator<Item = (&'a Card, &'a Field)> + 'a {
        self.cards.iter().flat_map(move |card| {
            card.fields
                .iter()
                .filter(move |field| self.shows(field, config))
                .map(move |field| (card, field))
        })
    }
}

/// Parse a `TaskbarMode` from its stored id.
///
/// `mica` is kept as an alias rather than dropped: the settings page can no
/// longer show it, but a config that still names it must resolve to something
/// rather than to `Normal`, which would silently undo the user's effect.
pub fn mode_from_id(id: &str) -> TaskbarMode {
    match id {
        "opaque" => TaskbarMode::Opaque,
        "clear" => TaskbarMode::Clear,
        "blur" => TaskbarMode::Blur,
        "acrylic" | "mica" => TaskbarMode::Acrylic,
        _ => TaskbarMode::Normal,
    }
}

/// Parse a `WidgetColorMode` from its stored id.
pub fn color_mode_from_id(id: &str) -> WidgetColorMode {
    match id {
        "custom" => WidgetColorMode::Custom,
        _ => WidgetColorMode::Theme,
    }
}

/// Parse a `SpectrumStyle` from its stored id.
///
/// Only `Bounce` remains offered; legacy `"bars"` upgrades seamlessly.
pub fn spectrum_style_from_id(_id: &str) -> beautify_core::config::SpectrumStyle {
    beautify_core::config::SpectrumStyle::Bounce
}

/// Parse a `WidgetAnchor` from its stored id.
pub fn anchor_from_id(id: &str) -> WidgetAnchor {
    match id {
        "taskbar-left" => WidgetAnchor::TaskbarLeft,
        _ => WidgetAnchor::TaskbarRight,
    }
}

/// The label MODES shows for a stored mode id, for the status pill.
pub fn mode_label(id: &str) -> &'static str {
    MODES
        .iter()
        .find(|choice| choice.value == id)
        .map(|choice| choice.label)
        .unwrap_or("未知")
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_core::config::{AudioSwitchMode, MediaSlotMode};

    #[test]
    fn every_editable_field_names_a_config_path() {
        for section in SECTIONS {
            for (_, field) in section.visible_fields(&Config::default()) {
                let needs_path = field.kind.holds_value();
                assert_eq!(
                    needs_path,
                    !field.path.is_empty(),
                    "section {} field {:?} has path {:?} but kind {:?}",
                    section.id,
                    field.label,
                    field.path,
                    std::mem::discriminant(&field.kind),
                );
            }
        }
    }

    #[test]
    fn paths_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for section in SECTIONS {
            for card in section.cards {
                for field in card.fields {
                    if field.path.is_empty() {
                        continue;
                    }
                    assert!(seen.insert(field.path), "duplicate path {}", field.path);
                }
            }
        }
        assert!(
            seen.len() > 35,
            "expected the full page, found {}",
            seen.len()
        );
    }

    #[test]
    fn every_label_is_filled_in() {
        for section in SECTIONS {
            if section.is_about {
                continue;
            }
            assert!(!section.title.is_empty());
            for card in section.cards {
                assert!(!card.fields.is_empty(), "empty card in {}", section.id);
                for field in card.fields {
                    assert!(
                        !field.label.is_empty(),
                        "unlabelled field in {}",
                        section.id
                    );
                }
            }
        }
    }

    #[test]
    fn an_off_module_hides_its_dependent_rows() {
        let mut config = Config::default();
        config.taskbar.enabled = false;
        let section = section("taskbar").unwrap();
        let titles: Vec<&str> = section
            .visible_fields(&config)
            .map(|(_, field)| field.label)
            .collect();
        assert_eq!(titles, vec!["启用任务栏美化"]);

        config.taskbar.enabled = true;
        assert!(
            section.visible_fields(&config).count() > titles.len(),
            "switching the module on must reveal its settings"
        );
    }

    #[test]
    fn the_tint_rows_follow_the_mode() {
        let mut config = Config::default();
        config.taskbar.enabled = true;
        let section = section("taskbar").unwrap();
        let shows_tint = |c: &Config| {
            section
                .visible_fields(c)
                .any(|(_, field)| field.path == "taskbar.color")
        };
        // The default mode is acrylic, which carries a tint.
        assert!(shows_tint(&config), "acrylic has a colour to configure");
        config.taskbar.mode = TaskbarMode::Clear;
        assert!(!shows_tint(&config), "clear has nothing to tint");
        config.taskbar.mode = TaskbarMode::Opaque;
        assert!(
            shows_tint(&config),
            "the solid mode is the one with a colour"
        );
        config.taskbar.mode = TaskbarMode::Blur;
        assert!(!shows_tint(&config), "blur is defined by its material");
    }

    #[test]
    fn the_hairline_switch_is_offered_and_off_by_default() {
        let config = Config::default();
        assert!(!config.taskbar.show_hairline);
        let section = section("taskbar").unwrap();
        let row = section
            .visible_fields(&config)
            .find(|(_, field)| field.path == "taskbar.show_hairline");
        assert!(row.is_some(), "the switch must be reachable");

        let mut off = Config::default();
        off.taskbar.enabled = false;
        assert!(
            !section
                .visible_fields(&off)
                .any(|(_, field)| field.path == "taskbar.show_hairline"),
            "a disabled module hides its own settings"
        );
    }

    #[test]
    fn the_widget_foreground_colour_only_shows_when_it_is_custom() {
        assert!(
            section("appearance").is_none(),
            "appearance section must be removed"
        );
        let section = section("widget").unwrap();
        let shows = |c: &Config| {
            section
                .visible_fields(c)
                .any(|(_, field)| field.path == "widget.foreground")
        };
        let mut config = Config::default();
        assert_eq!(config.widget.color_mode, WidgetColorMode::Theme);
        assert!(!shows(&config), "a colour nobody reads is a dead control");
        config.widget.color_mode = WidgetColorMode::Custom;
        assert!(shows(&config));
        config.widget.enabled = false;
        assert!(
            !shows(&config),
            "disabling widget hides its colour settings"
        );
    }

    #[test]
    fn clipboard_badge_is_inline_while_taskbar_and_media_status_rows_are_gone() {
        let clipboard = section("clipboard").unwrap();
        let fields: Vec<_> = clipboard.cards[0].fields.iter().collect();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].path, "clipboard.enabled");
        assert_eq!(fields[0].badge, Some(StatusKind::Clipboard));

        for id in ["taskbar", "media", "clipboard"] {
            let sec = section(id).unwrap();
            assert!(
                sec.cards
                    .iter()
                    .flat_map(|c| c.fields.iter())
                    .all(|f| f.path != "ui.theme" && f.path != "ui.accent"),
                "{id} should not host theme/accent controls"
            );
        }
    }

    #[test]
    fn island_section_has_its_own_controls_and_collapses_when_disabled() {
        let island = section("island").unwrap();
        let mut config = Config::default();
        config.island.enabled = false;
        let collapsed: Vec<&str> = island
            .visible_fields(&config)
            .map(|(_, f)| f.path)
            .collect();
        assert_eq!(collapsed, vec!["island.enabled"]);

        config.island.enabled = true;
        let expanded: Vec<&str> = island
            .visible_fields(&config)
            .map(|(_, f)| f.path)
            .collect();
        assert!(expanded.contains(&"island.scale"));
        assert!(expanded.contains(&"island.offset_x"));
        assert!(expanded.contains(&"island.offset_y"));
        assert!(expanded.contains(&"island.show_media"));
        assert!(expanded.contains(&"island.follow_cursor_monitor"));
        assert!(expanded.contains(&"island.monitor_switch_delay_secs"));
        assert!(expanded.contains(&"island.agent_enabled"));
        assert!(expanded.contains(&"island.agent_bg_follow_state"));
        assert!(expanded.contains(&"island.agent_dsh"));
        assert!(expanded.contains(&"island.agent_antigravity"));
    }

    #[test]
    fn every_feature_section_hides_all_other_rows_when_disabled() {
        let mut disabled = Config::default();
        disabled.taskbar.enabled = false;
        disabled.widget.enabled = false;
        disabled.island.enabled = false;
        disabled.media.enabled = false;
        disabled.clipboard.enabled = false;
        disabled.todo.enabled = false;
        disabled.snip.enabled = false;
        disabled.audio_switch.enabled = false;
        disabled.airpods.enabled = false;

        for (id, expected_path) in [
            ("taskbar", "taskbar.enabled"),
            ("widget", "widget.enabled"),
            ("island", "island.enabled"),
            ("media", "media.enabled"),
            ("clipboard", "clipboard.enabled"),
            ("todo", "todo.enabled"),
            ("snip", "snip.enabled"),
            ("audio", "audio_switch.enabled"),
            ("airpods", "airpods.enabled"),
        ] {
            let sec = section(id).unwrap();
            let visible: Vec<&str> = sec.visible_fields(&disabled).map(|(_, f)| f.path).collect();
            assert_eq!(
                visible,
                vec![expected_path],
                "section {id} leaked rows when disabled"
            );
        }
    }

    #[test]
    fn the_about_page_has_something_to_show() {
        let about = section("about").unwrap();
        assert!(about.is_about, "the sidebar pins this entry to the bottom");
        assert!(
            !about.cards.is_empty(),
            "an empty 关于 page is a blank screen, not a page"
        );
        // Its rows are read-only, so none of them may claim a config path.
        for card in about.cards {
            for field in card.fields {
                assert!(
                    !field.kind.holds_value() || !field.path.is_empty(),
                    "关于 field {:?} binds a value but names no path",
                    field.label
                );
            }
        }
        assert!(
            about
                .cards
                .iter()
                .flat_map(|card| card.fields.iter())
                .any(|field| matches!(field.kind, Kind::Info(_))),
            "about page must show live values"
        );
        assert!(
            about
                .cards
                .iter()
                .flat_map(|card| card.fields.iter())
                .any(|f| f.path == "general.auto_check_update"),
            "about page must expose auto check update switch"
        );
        assert!(!Config::default().general.auto_check_update);
    }

    #[test]
    fn formats_render_the_way_the_old_page_did() {
        assert_eq!(Format::Percent.render(0.78), "78%");
        assert_eq!(Format::Percent.render(0.0), "0%");
        assert_eq!(Format::Milliseconds.render(150.0), "150 ms");
        assert_eq!(Format::SignedMilliseconds.render(250.0), "+250 ms");
        assert_eq!(Format::SignedMilliseconds.render(-250.0), "-250 ms");
        assert_eq!(Format::SignedMilliseconds.render(0.0), "0 ms");
        assert_eq!(Format::Multiplier.render(2.5), "2.5×");
        assert_eq!(Format::Decimal.render(0.65), "0.65");
        assert_eq!(Format::PixelsOrSquare.render(8.0), "8 px");
        assert_eq!(Format::PixelsOrSquare.render(0.0), "直角");
        assert_eq!(Format::Pixels.render(120.0), "120 px");
        assert_eq!(Format::Items.render(500.0), "500 条");
        assert_eq!(Format::Decibels.render(-68.0), "-68 dBm");
    }

    #[test]
    fn settings_are_streamlined_with_sliders_and_lyric_width() {
        let defaults = Config::default();
        let mut saw_lyric_max = false;
        for section in SECTIONS {
            for card in section.cards {
                for field in card.fields {
                    assert!(
                        !matches!(field.kind, Kind::Number { .. }),
                        "number input `{}` ({}) should be a slider",
                        field.label,
                        field.path
                    );
                    if let Kind::Slider(slider) = field.kind {
                        assert!(slider.min < slider.max && slider.step > 0.0);
                        let current = crate::access::read(&defaults, field.path)
                            .and_then(|v| v.as_number())
                            .expect("slider reads numeric config value");
                        assert!(
                            current >= slider.min && current <= slider.max,
                            "default {current} for `{}` outside [{}, {}]",
                            field.path,
                            slider.min,
                            slider.max
                        );
                        if field.path == "widget.lyric_max_width" && section.id == "media" {
                            saw_lyric_max = true;
                        }
                    }
                }
            }
        }
        assert!(
            saw_lyric_max,
            "media section should expose `widget.lyric_max_width` as a slider"
        );
    }

    #[test]
    fn mode_ids_round_trip_through_the_label_table() {
        for choice in MODES {
            assert_eq!(mode_from_id(choice.value).id(), choice.value);
            assert_ne!(mode_label(choice.value), "未知");
        }
    }

    /// Every enum entry has a row and every row has an entry.
    ///
    /// The failure this catches is a value added to the config but not to the
    /// page: it would be storable and invisible, which for `TaskbarMode::Mica`
    /// was the whole point of dropping it.
    #[test]
    fn every_storable_choice_is_offered_on_the_page() {
        let offered = |id: &str, choices: &[Choice]| choices.iter().any(|c| c.value == id);

        for mode in TaskbarMode::ALL {
            assert!(offered(mode.id(), MODES), "{} has no row", mode.id());
        }
        assert_eq!(
            MODES.len(),
            TaskbarMode::ALL.len(),
            "the page offers a mode the config does not have"
        );

        for mode in WidgetColorMode::ALL {
            assert!(
                offered(mode.id(), WIDGET_COLOR_MODES),
                "{} has no row",
                mode.id()
            );
        }
        assert_eq!(WIDGET_COLOR_MODES.len(), WidgetColorMode::ALL.len());

        for mode in MediaSlotMode::ALL {
            assert!(
                offered(mode.id(), MEDIA_SLOT_MODES),
                "{} has no row",
                mode.id()
            );
        }
        assert_eq!(MEDIA_SLOT_MODES.len(), MediaSlotMode::ALL.len());

        for anchor in WidgetAnchor::ALL {
            assert!(offered(anchor.id(), ANCHORS), "{} has no row", anchor.id());
        }
        assert_eq!(ANCHORS.len(), WidgetAnchor::ALL.len());

        for mode in AudioSwitchMode::ALL {
            assert!(offered(mode.id(), AUDIO_MODES), "{} has no row", mode.id());
        }
        assert_eq!(
            AUDIO_MODES.len(),
            AudioSwitchMode::ALL.len(),
            "the page offers a mode the config does not have"
        );
    }

    #[test]
    fn settings_page_has_no_small_hints_or_descriptions() {
        for section in SECTIONS {
            assert!(
                section.description.is_empty(),
                "section {:?} still has description {:?}",
                section.id,
                section.description
            );
            for card in section.cards {
                for field in card.fields {
                    assert!(
                        field.hint.is_none(),
                        "field {:?} ({:?}) still has hint {:?}",
                        field.label,
                        field.path,
                        field.hint
                    );
                }
            }
        }
    }

    /// The audio section must not show a list the chosen mode will never use.
    ///
    /// Ticking playback devices under 「仅切换麦克风」 would be a promise the
    /// double-click does not keep, so the row is hidden rather than merely
    /// ignored.
    #[test]
    fn the_audio_lists_follow_the_switch_mode() {
        let section = section("audio").unwrap();
        let shows = |config: &Config, path: &str| {
            section
                .visible_fields(config)
                .any(|(_, field)| field.path == path)
        };

        // Off: neither list is offered, and neither is the mode picker.
        let config = Config::default();
        assert!(!shows(&config, "audio_switch.mode"));
        assert!(!shows(&config, "audio_switch.speakers"));
        assert!(!shows(&config, "audio_switch.microphones"));

        let enable = |mode| {
            let mut config = Config::default();
            config.audio_switch.enabled = true;
            config.audio_switch.mode = mode;
            config
        };

        let speakers = enable(AudioSwitchMode::Speakers);
        assert!(shows(&speakers, "audio_switch.mode"));
        assert!(shows(&speakers, "audio_switch.speakers"));
        assert!(
            !shows(&speakers, "audio_switch.microphones"),
            "「仅切换扬声器」must not offer a microphone list"
        );

        let microphones = enable(AudioSwitchMode::Microphones);
        assert!(!shows(&microphones, "audio_switch.speakers"));
        assert!(shows(&microphones, "audio_switch.microphones"));

        let both = enable(AudioSwitchMode::Both);
        assert!(shows(&both, "audio_switch.speakers"));
        assert!(shows(&both, "audio_switch.microphones"));
    }

    /// The two device lists are the only rows with a list-valued kind, and each
    /// names its own config path — a copy-paste slip would have both writing the
    /// speaker list.
    #[test]
    fn the_device_lists_point_at_their_own_config_paths() {
        let section = section("audio").unwrap();
        let mut seen = Vec::new();
        for (_, field) in section
            .cards
            .iter()
            .flat_map(|card| card.fields.iter())
            .map(|field| (field, field))
        {
            if let Kind::CheckboxList(kind) = field.kind {
                seen.push(kind);
                assert_eq!(field.path, kind.path(), "{:?} names the wrong path", kind);
            }
        }
        assert_eq!(
            seen.len(),
            crate::devices::DeviceListKind::ALL.len(),
            "one checkbox list per side"
        );
        for kind in crate::devices::DeviceListKind::ALL {
            assert!(seen.contains(&kind), "{kind:?} has no row");
        }
    }

    /// The palette is the answer to "clicking the swatch does nothing", so its
    /// grid has to actually contain colours — and the two ends of its grayscale
    /// row have to be the two a tint is most likely to want.
    #[test]
    fn the_swatch_grid_is_a_usable_palette() {
        use beautify_core::geometry::Color;
        assert_eq!(
            swatch_color(0, 0),
            Color::rgb(0xFF, 0xFF, 0xFF),
            "the grayscale row starts at white"
        );
        assert_eq!(
            swatch_color(0, SWATCH_COLUMNS - 1),
            Color::rgb(0x00, 0x00, 0x00),
            "and ends at black"
        );

        // Every row below the grayscale ramp is a saturated hue at full
        // brightness on its first entry.
        assert_eq!(swatch_color(1, 0), Color::rgb(0xFF, 0x00, 0x00), "red");
        assert_eq!(swatch_color(1, 4), Color::rgb(0x00, 0xFF, 0x00), "green");
        assert_eq!(swatch_color(1, 8), Color::rgb(0x00, 0x00, 0xFF), "blue");

        // Every cell is a colour of its own: a grid with duplicates in it would
        // look like a palette that had gone wrong.
        let mut seen = std::collections::HashSet::new();
        for row in 0..SWATCH_ROWS {
            for column in 0..SWATCH_COLUMNS {
                let colour = swatch_color(row, column);
                assert!(
                    seen.insert((colour.r, colour.g, colour.b)),
                    "duplicate swatch at ({row}, {column})"
                );
            }
        }
        // Out-of-range indices clamp rather than panic: the grid indices come
        // from a division of a pointer position.
        assert_eq!(swatch_color(99, 0), swatch_color(SWATCH_ROWS - 1, 0));
        assert_eq!(swatch_color(0, 99), swatch_color(0, SWATCH_COLUMNS - 1));
    }

    /// The palette writes the same string the hex box accepts, or picking a
    /// colour and then typing one would take different code paths.
    #[test]
    fn a_swatch_round_trips_through_the_stored_hex_form() {
        for (row, column) in [(0, 0), (0, 11), (1, 3), (5, 7), (8, 11)] {
            let colour = swatch_color(row, column);
            assert_eq!(
                colour.to_string().parse::<beautify_core::geometry::Color>(),
                Ok(colour)
            );
        }
    }

    #[test]
    fn airpods_ble_controls_exist_and_collapse_when_disabled() {
        let airpods = section("airpods").expect("airpods section exists");
        let enabled = Config::default();
        let info_keys: Vec<InfoKey> = airpods
            .visible_fields(&enabled)
            .filter_map(|(_, f)| match f.kind {
                Kind::Info(k) => Some(k),
                _ => None,
            })
            .collect();
        assert_eq!(info_keys, vec![InfoKey::AirPodsStatus]);

        let action_ids: Vec<ActionId> = airpods
            .visible_fields(&enabled)
            .filter_map(|(_, f)| match f.kind {
                Kind::Action(btns) => Some(btns),
                _ => None,
            })
            .flatten()
            .map(|b| b.action)
            .collect();
        assert_eq!(action_ids, vec![ActionId::AirPodsSwitchAudio]);

        let mut disabled = Config::default();
        disabled.airpods.enabled = false;
        assert_eq!(airpods.visible_fields(&disabled).count(), 1);
    }
}
