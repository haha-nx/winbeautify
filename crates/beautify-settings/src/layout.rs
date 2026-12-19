//! Where everything goes.
//!
//! Pure arithmetic: it takes the window size, the DPI, the active section and the
//! scroll offset, and returns rectangles. Nothing here touches a device, which is
//! what lets the layout be tested on its own and keeps the painter and the hit
//! tester from ever disagreeing — they both read this.
//!
//! # Text measurement
//!
//! Row heights depend on how many lines a hint wraps to, which needs real font
//! metrics. Rather than reach for a device, the caller passes a measuring
//! closure; the window supplies one backed by DirectWrite and the tests supply a
//! fake. Everything else is arithmetic.

use beautify_core::config::Config;

use crate::devices::{self, DeviceListKind, DeviceRow, Devices};
use crate::geom::{clamp, Rect};
use crate::schema::{Card as CardSpec, Field, Kind, Section, SECTIONS};

/// Font size to line height, for every wrapped run of text on the page.
///
/// Shared with the painter: the layout reserves `lines * size * LINE_SPACING`
/// and the painter draws the lines at that pitch, so the two cannot drift into
/// a box that is a line too short.
pub const LINE_SPACING: f32 = 1.35;

/// Design constants, in 96-DPI units. Scaled once, here.
#[derive(Debug, Clone, Copy)]
pub struct Metrics {
    pub scale: f32,
}

impl Metrics {
    pub fn new(dpi: u32) -> Self {
        Self {
            scale: dpi as f32 / 96.0,
        }
    }

    pub(crate) fn px(&self, logical: f32) -> f32 {
        logical * self.scale
    }

    pub fn sidebar_width(&self) -> f32 {
        self.px(176.0)
    }

    pub fn titlebar_height(&self) -> f32 {
        self.px(38.0)
    }

    pub fn content_padding(&self) -> f32 {
        self.px(22.0)
    }

    pub fn nav_item_height(&self) -> f32 {
        self.px(32.0)
    }

    pub fn nav_item_gap(&self) -> f32 {
        self.px(2.0)
    }

    pub fn section_title_size(&self) -> f32 {
        self.px(19.0)
    }

    pub fn section_title_gap(&self) -> f32 {
        self.px(8.0)
    }

    /// Air above a section title. A title flush with the top edge of the content
    /// area reads as if it had been clipped by it, and every page starts with
    /// one.
    pub fn section_top_gap(&self) -> f32 {
        self.px(13.0)
    }

    pub fn description_size(&self) -> f32 {
        self.px(11.5)
    }

    pub fn description_gap(&self) -> f32 {
        self.px(16.0)
    }

    pub fn card_gap(&self) -> f32 {
        self.px(14.0)
    }

    pub fn card_radius(&self) -> f32 {
        self.px(8.0)
    }

    pub fn card_padding(&self) -> f32 {
        self.px(14.0)
    }

    pub fn card_title_size(&self) -> f32 {
        self.px(12.0)
    }

    pub fn card_title_gap(&self) -> f32 {
        self.px(6.0)
    }

    pub fn row_padding_v(&self) -> f32 {
        self.px(9.0)
    }

    pub fn row_padding_h(&self) -> f32 {
        self.px(12.0)
    }

    pub fn label_size(&self) -> f32 {
        self.px(12.5)
    }

    pub fn hint_size(&self) -> f32 {
        self.px(11.0)
    }

    pub fn hint_gap(&self) -> f32 {
        self.px(3.0)
    }

    /// Minimum height of a row, so rows without hints match rows with a short one.
    pub fn row_min_height(&self) -> f32 {
        self.px(38.0)
    }

    /// Width of the control column. Fixed so labels and controls line up down
    /// the whole page, which is most of what makes it look deliberate.
    pub fn control_width(&self) -> f32 {
        self.px(226.0)
    }

    pub fn control_gap(&self) -> f32 {
        self.px(16.0)
    }

    pub fn switch_width(&self) -> f32 {
        self.px(42.0)
    }

    pub fn switch_height(&self) -> f32 {
        self.px(23.0)
    }

    pub fn control_height(&self) -> f32 {
        self.px(28.0)
    }

    pub fn button_height(&self) -> f32 {
        self.px(28.0)
    }

    pub fn button_gap(&self) -> f32 {
        self.px(8.0)
    }

    pub fn scrollbar_width(&self) -> f32 {
        self.px(8.0)
    }

    /// Room reserved for a slider's numeric read-out (`-5000 ms`, `2000 条`, `-200 px`).
    pub fn slider_readout_width(&self) -> f32 {
        self.px(70.0)
    }

    /// Width of a colour swatch.
    pub fn color_swatch_width(&self) -> f32 {
        self.px(46.0)
    }

    /// Edge length of one swatch in an open colour palette.
    pub fn swatch_cell_size(&self) -> f32 {
        self.px(16.0)
    }

    /// Gap between two swatches, and around the palette's own edge.
    pub fn swatch_cell_gap(&self) -> f32 {
        self.px(3.0)
    }

    /// Padding between a floating popup's border and its contents.
    pub fn popup_padding(&self) -> f32 {
        self.px(8.0)
    }

    /// Width of an action button.
    pub fn button_width(&self) -> f32 {
        self.px(112.0)
    }

    /// Height of one entry in an open dropdown.
    pub fn dropdown_row_height(&self) -> f32 {
        self.px(26.0)
    }

    /// Room taken by the minimize and close buttons.
    pub fn window_buttons_width(&self) -> f32 {
        self.px(58.0)
    }

    /// Height of one device line inside a checkbox list.
    pub fn device_row_height(&self) -> f32 {
        self.px(28.0)
    }

    /// Edge length of the checkbox square in a device line.
    pub fn checkbox_size(&self) -> f32 {
        self.px(16.0)
    }

    /// Edge length of the box a reorder arrow sits in.
    pub fn arrow_size(&self) -> f32 {
        self.px(22.0)
    }

    /// Gap between two device lines.
    pub fn device_row_gap(&self) -> f32 {
        self.px(2.0)
    }

    /// Gap between the hint above a checkbox list and its first line.
    pub fn device_list_gap(&self) -> f32 {
        self.px(6.0)
    }
}

/// One row, positioned.
#[derive(Debug, Clone)]
pub struct Row {
    /// The schema entry this came from, so the painter knows the control kind
    /// without being told separately.
    pub field: &'static Field,
    /// The whole row, including padding.
    pub rect: Rect,
    /// Where the label goes. Empty for status, action and checkbox-list rows.
    pub label: Rect,
    /// Where the hint goes. Empty when the field has none.
    pub hint: Rect,
    /// Where the control goes.
    pub control: Rect,
    /// For a [`Kind::CheckboxList`] row: the lines to draw, already resolved
    /// against the config. Empty for every other kind.
    ///
    /// Carried on the row rather than recomputed by the painter and the hit
    /// tester separately — those two must agree on which checkbox is at which
    /// rectangle, and the only way to guarantee that is for both to read the
    /// same resolved list.
    pub devices: Vec<DeviceRow>,
    /// Draw a divider above this row (false for the first row of a card).
    pub divider: bool,
}

impl Row {
    /// Is any of this row inside `viewport`?
    pub fn visible(&self, viewport: Rect) -> bool {
        !self.rect.clipped_to(viewport).is_empty()
    }
}

/// A card, positioned.
#[derive(Debug, Clone)]
pub struct Card {
    pub spec: &'static CardSpec,
    pub rect: Rect,
    pub title: Rect,
    pub rows: Vec<Row>,
}

/// The scrollable page.
#[derive(Debug, Clone)]
pub struct Content {
    /// The section's own heading, at the top of the page.
    pub title: Rect,
    pub cards: Vec<Card>,
    /// Height of the whole page, used to size the scrollbar.
    pub height: f32,
    /// Where the section's own explanation goes, between the heading and the
    /// first card. Empty when the section has none.
    pub description: Rect,
}

/// One sidebar entry.
#[derive(Debug, Clone, Copy)]
pub struct NavItem {
    pub section: &'static Section,
    pub rect: Rect,
    pub active: bool,
}

/// The full layout.
#[derive(Debug, Clone)]
pub struct Layout {
    pub nav: Vec<NavItem>,
    pub sidebar: Rect,
    pub titlebar: Rect,
    /// The part of the window the page scrolls inside.
    pub viewport: Rect,
    pub content: Content,
    pub scrollbar: Rect,
    pub scroll_max: f32,
    /// The scroll offset this layout was built with, **after** clamping.
    ///
    /// Reported rather than assumed: a wheel event can ask for an offset past
    /// the end, and the caller needs to know what it actually got before it
    /// draws a scrollbar thumb that disagrees with the page.
    pub scroll: f32,
}

impl Layout {
    /// Which row is under `(x, y)`, if any.
    ///
    /// Clipped to the viewport, so a row scrolled out from under the header is
    /// not clickable through it.
    pub fn row_at(&self, x: f32, y: f32) -> Option<&Row> {
        if !self.viewport.contains(x, y) {
            return None;
        }
        self.content
            .cards
            .iter()
            .flat_map(|card| card.rows.iter())
            .find(|row| row.rect.contains(x, y))
    }

    /// Which sidebar entry is under `(x, y)`.
    pub fn nav_at(&self, x: f32, y: f32) -> Option<&NavItem> {
        self.nav.iter().find(|item| item.rect.contains(x, y))
    }
}

/// Build the layout for one section.
///
/// `measure_hint(text, width)` returns the height the hint needs when wrapped
/// into `width`. `devices` is what the machine currently offers, which is what
/// sizes the checkbox lists — they are the one control whose height the schema
/// cannot know.
pub fn layout(
    window: Rect,
    metrics: &Metrics,
    section: &'static Section,
    config: &Config,
    devices: &Devices,
    scroll: f32,
    measure_hint: &dyn Fn(&str, f32) -> f32,
) -> Layout {
    let titlebar = window.take_top(metrics.titlebar_height());
    let body = Rect::new(window.left, titlebar.bottom, window.right, window.bottom);
    let sidebar = body.take_left(metrics.sidebar_width());

    // The scrollbar lives in the content gutter, so the text never runs under it.
    let gutter = metrics.scrollbar_width() + metrics.content_padding() * 0.5;
    let viewport = Rect::new(
        sidebar.right,
        body.top,
        (body.right - gutter).max(sidebar.right),
        body.bottom,
    );

    let nav = layout_nav(sidebar, metrics, section);
    let content = layout_content(
        viewport,
        metrics,
        section,
        config,
        devices,
        scroll,
        measure_hint,
    );

    let scroll_max = (content.height - viewport.height()).max(0.0);
    let scroll = clamp(scroll, 0.0, scroll_max);
    let track = Rect::new(
        window.right - metrics.scrollbar_width(),
        body.top,
        window.right,
        body.bottom,
    );
    let thumb_height = if content.height <= 0.0 {
        track.height()
    } else {
        (track.height() * (viewport.height() / content.height).min(1.0)).max(metrics.px(24.0))
    };
    let thumb_top = if scroll_max <= 0.0 {
        track.top
    } else {
        track.top + (track.height() - thumb_height) * (scroll / scroll_max)
    };
    let scrollbar = Rect::new(track.left, thumb_top, track.right, thumb_top + thumb_height);

    Layout {
        nav,
        sidebar,
        titlebar,
        viewport,
        content,
        scrollbar,
        scroll_max,
        scroll,
    }
}

/// Sidebar entries, stacked from the top with the same spacing throughout —
/// the 关于 entry used to be pinned to the bottom by a spacer, which made its
/// gap to the entry above look like a different, unexplained rule.
fn layout_nav(sidebar: Rect, metrics: &Metrics, active: &Section) -> Vec<NavItem> {
    let height = metrics.nav_item_height();
    let gap = metrics.nav_item_gap();
    let mut top = sidebar.top + metrics.content_padding();

    SECTIONS
        .iter()
        .map(|section| {
            let rect = Rect::new(
                sidebar.left + metrics.content_padding() * 0.5,
                top,
                sidebar.right - metrics.content_padding() * 0.5,
                top + height,
            );
            top += height + gap;
            NavItem {
                section,
                rect,
                // Compared by id rather than by address: `SECTIONS` is a
                // `const`, so the array can be inlined separately at each use
                // site and two references to the same logical section need not
                // share an address.
                active: section.id == active.id,
            }
        })
        .collect()
}

/// The page itself, laid out at `scroll`.
fn layout_content(
    viewport: Rect,
    metrics: &Metrics,
    section: &'static Section,
    config: &Config,
    devices: &Devices,
    scroll: f32,
    measure_hint: &dyn Fn(&str, f32) -> f32,
) -> Content {
    let padding = metrics.content_padding();
    let left = viewport.left + padding;
    let right = viewport.right - padding;
    let text_width = right - left;
    let control_width = metrics.control_width();
    // The label column ends where the control column begins. Measured against
    // the *inner* width — the part left after the row padding on both sides —
    // or the two columns overlap by exactly one padding.
    let inner_width = (text_width - 2.0 * metrics.row_padding_h()).max(0.0);
    let label_width = (inner_width - control_width - metrics.control_gap()).max(0.0);

    // Lay out from the top of the page, then shift by the scroll offset, so the
    // scroll position does not change any of the internal arithmetic. The page
    // opens with air above the title, not on it.
    let mut cursor = viewport.top + metrics.section_top_gap();
    let mut cards = Vec::new();

    let mut title_rect = Rect::new(left, cursor, right, cursor + metrics.section_title_size());
    cursor = title_rect.bottom + metrics.section_title_gap();

    let mut description_rect = Rect::EMPTY;
    if !section.description.is_empty() {
        // Measured with the same wrap the painter draws with, so the reserved
        // height is the height the text actually takes.
        let height = measure_hint(section.description, text_width);
        description_rect = Rect::new(left, cursor, right, cursor + height);
        cursor = description_rect.bottom;
    }
    cursor += metrics.description_gap();

    for spec in section.cards {
        let visible: Vec<&Field> = spec
            .fields
            .iter()
            .filter(|f| section.shows(f, config))
            .collect();
        if visible.is_empty() {
            continue;
        }
        let card_top = cursor;
        let card_padding = metrics.card_padding();
        let mut inner = card_top + card_padding;
        if spec.title.is_some() {
            inner += metrics.card_title_size() + metrics.card_title_gap();
        }

        let mut rows = Vec::with_capacity(visible.len());
        for field in visible {
            let row = layout_row(
                field,
                metrics,
                config,
                devices,
                left,
                right,
                inner,
                label_width,
                control_width,
                measure_hint,
                rows.is_empty(),
            );
            inner = row.rect.bottom;
            rows.push(row);
        }

        let card_bottom = inner + card_padding;
        let card_rect = Rect::new(left, card_top, right, card_bottom);
        let title = Rect::new(
            left + card_padding,
            card_top + card_padding * 0.75,
            right - card_padding,
            card_top + card_padding * 0.75 + metrics.card_title_size(),
        );
        cards.push(Card {
            spec,
            rect: card_rect,
            title,
            rows,
        });
        cursor = card_bottom + metrics.card_gap();
    }

    let height = (cursor - viewport.top).max(0.0);

    // Shift everything by the scroll offset now that the page height is known.
    let shift = |rect: Rect| rect.shifted(-scroll);
    title_rect = shift(title_rect);
    description_rect = shift(description_rect);
    for card in &mut cards {
        card.rect = shift(card.rect);
        card.title = shift(card.title);
        for row in &mut card.rows {
            row.rect = shift(row.rect);
            row.label = shift(row.label);
            row.hint = shift(row.hint);
            row.control = shift(row.control);
        }
    }

    Content {
        title: title_rect,
        cards,
        height,
        description: description_rect,
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_row(
    field: &'static Field,
    metrics: &Metrics,
    config: &Config,
    devices: &Devices,
    left: f32,
    right: f32,
    top: f32,
    label_width: f32,
    control_width: f32,
    measure_hint: &dyn Fn(&str, f32) -> f32,
    is_first: bool,
) -> Row {
    let padding_h = metrics.row_padding_h();
    let padding_v = metrics.row_padding_v();
    let label_size = metrics.label_size();
    // The text is drawn centred in its rectangle, so the rectangle has to be one
    // *line* tall: handing it the whole row would centre the label against a
    // box several lines high and drop it onto the hint below.
    let label_line = label_size * LINE_SPACING;

    // The lines of a checkbox list, resolved once here: the height below, the
    // painter and the hit tester all read this same vector.
    let device_rows = match field.kind {
        Kind::CheckboxList(kind) => {
            let ticked = match crate::access::read(config, field.path) {
                Some(crate::access::Value::List(ids)) => ids,
                // A list field whose value is missing is not worth failing the
                // whole page over; an empty list still draws every device,
                // unticked, which is exactly what the user can recover from.
                _ => Vec::new(),
            };
            devices::resolve(devices.of(kind), &ticked)
        }
        _ => Vec::new(),
    };

    let mut text_height = label_line;
    let mut hint_height = 0.0;
    if let Some(hint) = field.hint {
        hint_height = measure_hint(hint, label_width) + metrics.hint_gap();
        text_height += hint_height;
    }
    let control_height = control_height_for(&field.kind, metrics, config, &device_rows);
    // A checkbox list stacks its hint above its lines, so their heights add;
    // every other control sits beside its label, where the taller of the two
    // sets the height.
    let stacked = matches!(field.kind, Kind::CheckboxList(_));
    let content_height = if stacked {
        hint_height
            + if hint_height > 0.0 {
                metrics.device_list_gap()
            } else {
                0.0
            }
            + control_height
    } else {
        text_height.max(control_height)
    };
    let row_height = (content_height + padding_v * 2.0).max(metrics.row_min_height());
    let rect = Rect::new(left, top, right, top + row_height);

    // Status, action and checkbox-list rows put their control in the label
    // column: there is no value beside the label to describe, and the lists
    // need the full width to show a device name next to its box.
    let (label, control) = match field.kind {
        Kind::Action(_) => (
            Rect::EMPTY,
            Rect::new(
                left + padding_h,
                rect.top + padding_v,
                right - padding_h,
                rect.bottom - padding_v,
            ),
        ),
        // A read-only value gets the whole span between its label and the row's
        // right edge. The control column would clip long values — the config
        // path runs about a column and a half — and the painter right-aligns
        // whatever lands here, so the value still ends where every other
        // control ends.
        Kind::Info(_) => (
            Rect::new(
                left + padding_h,
                rect.top + padding_v,
                left + padding_h + label_width,
                rect.top + padding_v + label_line,
            ),
            Rect::new(
                left + padding_h + label_width + metrics.control_gap() * 0.5,
                rect.top + padding_v,
                right - padding_h,
                rect.bottom - padding_v,
            ),
        ),
        Kind::CheckboxList(_) => (
            Rect::EMPTY,
            // The hint is split off the top of this rectangle further down, so
            // the control simply fills the row's inner height here.
            Rect::new(
                left + padding_h,
                rect.top + padding_v,
                right - padding_h,
                rect.bottom - padding_v,
            ),
        ),
        _ => {
            let label = Rect::new(
                left + padding_h,
                rect.top + padding_v,
                left + padding_h + label_width,
                rect.top + padding_v + label_line,
            );
            let control = Rect::new(
                right - padding_h - control_width,
                rect.top + padding_v,
                right - padding_h,
                rect.top + padding_v + control_height,
            );
            (label, control)
        }
    };

    // A hint sits directly under the label: the label occupies the first line
    // of the text column, the hint the ones after it.
    let hint = if hint_height > 0.0 {
        Rect::new(
            label.left,
            label.top + label_line + metrics.hint_gap(),
            label.right,
            label.top + label_line + hint_height,
        )
    } else {
        Rect::EMPTY
    };

    // A checkbox list has no label column, so its hint goes in the list's own
    // rectangle, at the top, with the lines below it.
    let (hint, control) = if matches!(field.kind, Kind::CheckboxList(_)) && hint_height > 0.0 {
        let hint_rect = Rect::new(
            control.left,
            control.top,
            control.right,
            control.top + hint_height,
        );
        let shifted = Rect::new(
            control.left,
            hint_rect.bottom + metrics.device_list_gap(),
            control.right,
            control.bottom,
        );
        (hint_rect, shifted)
    } else {
        (hint, control)
    };

    Row {
        field,
        rect,
        label,
        hint,
        control,
        devices: device_rows,
        divider: !is_first,
    }
}

/// How tall the control of `kind` wants to be.
///
/// A checkbox list is the one kind that is variable: its height is one line per
/// device, which only the machine can say.
fn control_height_for(
    kind: &Kind,
    metrics: &Metrics,
    config: &Config,
    device_rows: &[DeviceRow],
) -> f32 {
    let _ = config;
    match kind {
        Kind::Switch => metrics.switch_height(),
        Kind::Action(_) => metrics.button_height(),
        Kind::CheckboxList(kind) => device_list_height(*kind, metrics, device_rows),
        _ => metrics.control_height(),
    }
}

/// The height the lines of a checkbox list need.
///
/// An empty machine still gets one line's worth, because the list says so in
/// words ("没有找到可用的播放设备") rather than drawing nothing at all — a blank
/// card reads as a bug.
pub fn device_list_height(
    _kind: DeviceListKind,
    metrics: &Metrics,
    device_rows: &[DeviceRow],
) -> f32 {
    let count = device_rows.len().max(1);
    let line = metrics.device_row_height();
    let gap = metrics.device_row_gap();
    count as f32 * line + (count.saturating_sub(1)) as f32 * gap
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for font metrics: one line per 20 characters, so wrapping is
    /// observable without a font.
    fn fake_measure(text: &str, width: f32) -> f32 {
        let per_line = ((width / 6.0) as usize).max(1);
        let lines = text.chars().count().div_ceil(per_line).max(1);
        lines as f32 * 14.0
    }

    fn window() -> Rect {
        Rect::new(0.0, 0.0, 900.0, 640.0)
    }

    fn build(section: &str, config: &Config, scroll: f32) -> Layout {
        build_with(section, config, &Devices::default(), scroll)
    }

    /// Build a page with a given audio-device catalogue.
    fn build_with(section: &str, config: &Config, devices: &Devices, scroll: f32) -> Layout {
        let metrics = Metrics::new(96);
        layout(
            window(),
            &metrics,
            crate::schema::section(section).unwrap(),
            config,
            devices,
            scroll,
            &fake_measure,
        )
    }

    fn device(id: &str) -> crate::devices::DeviceInfo {
        crate::devices::DeviceInfo {
            id: id.to_string(),
            name: format!("设备 {id}"),
            kind: "音箱".to_string(),
            is_default: false,
        }
    }

    /// The row for `path`, or `None` when the section does not show it.
    fn row_for<'a>(layout: &'a Layout, path: &str) -> Option<&'a Row> {
        layout
            .content
            .cards
            .iter()
            .flat_map(|card| card.rows.iter())
            .find(|row| row.field.path == path)
    }

    /// A checkbox list is the one control whose height the schema cannot know,
    /// so the row has to grow with the machine's device count. A fixed-height
    /// row would clip the list — and the clipped lines would remain
    /// hit-testable, so the clicks would land on devices nobody can see.
    #[test]
    fn a_checkbox_list_row_grows_with_the_device_count() {
        use beautify_core::config::AudioSwitchMode;

        let mut config = Config::default();
        config.audio_switch.enabled = true;
        config.audio_switch.mode = AudioSwitchMode::Speakers;

        let row_height = |count: usize| {
            let devices = Devices {
                speakers: (0..count).map(|i| device(&format!("s{i}"))).collect(),
                microphones: Vec::new(),
            };
            let layout = build_with("audio", &config, &devices, 0.0);
            row_for(&layout, "audio_switch.speakers")
                .map(|row| row.rect.height())
                .expect("the speaker list row must be laid out")
        };

        let one = row_height(1);
        let three = row_height(3);
        let six = row_height(6);

        assert!(
            three > one,
            "three devices must need more room than one ({three} vs {one})"
        );
        assert!(six > three, "and six more than three ({six} vs {three})");
        // The growth is one line per device, not something arbitrary.
        let metrics = Metrics::new(96);
        let per_device = metrics.device_row_height() + metrics.device_row_gap();
        assert!(
            ((six - three) - 3.0 * per_device).abs() < 0.01,
            "three extra devices should add exactly three lines"
        );
    }

    /// An empty machine still gets a line's worth of height, because the list
    /// says "nothing here" in words rather than drawing a blank card.
    #[test]
    fn an_empty_checkbox_list_still_has_room_for_its_message() {
        use beautify_core::config::AudioSwitchMode;

        let mut config = Config::default();
        config.audio_switch.enabled = true;
        config.audio_switch.mode = AudioSwitchMode::Speakers;

        let layout = build_with("audio", &config, &Devices::default(), 0.0);
        let row = row_for(&layout, "audio_switch.speakers")
            .expect("the row is laid out even with no hardware");
        assert!(
            row.control.height() > 0.0,
            "the message needs somewhere to go"
        );
        assert!(
            row.devices.is_empty(),
            "and there is genuinely nothing to tick"
        );
    }

    /// Build a synthetic page to exercise row hint placement cleanly even though
    /// production settings pages keep hints hidden.
    fn build_synthetic_section(
        section: &'static Section,
        config: &Config,
        devices: &Devices,
    ) -> Layout {
        let metrics = Metrics::new(96);
        layout(
            window(),
            &metrics,
            section,
            config,
            devices,
            0.0,
            &fake_measure,
        )
    }

    /// The hint must not be drawn through the first device line: the list has
    /// to start below it.
    #[test]
    fn the_checkbox_list_starts_below_its_hint() {
        use crate::devices::DeviceListKind;
        use crate::schema::{Card, Field, Kind, Section};
        use beautify_core::config::AudioSwitchMode;

        const CARDS: &[Card] = &[Card {
            title: Some("播放设备"),
            fields: &[Field {
                path: "audio_switch.speakers",
                label: "扬声器",
                hint: Some("合成测试说明。"),
                kind: Kind::CheckboxList(DeviceListKind::Speakers),
                when: None,
                badge: None,
            }],
        }];
        const SECTION: Section = Section {
            id: "audio",
            title: "音频切换",
            description: "",
            cards: CARDS,
            is_about: false,
        };

        let mut config = Config::default();
        config.audio_switch.enabled = true;
        config.audio_switch.mode = AudioSwitchMode::Speakers;
        let devices = Devices {
            speakers: vec![device("s0"), device("s1")],
            microphones: Vec::new(),
        };

        let layout = build_synthetic_section(&SECTION, &config, &devices);
        let row = row_for(&layout, "audio_switch.speakers").expect("the row");
        assert!(!row.hint.is_empty(), "the row has a hint to place");
        assert!(
            row.control.top >= row.hint.bottom - 0.01,
            "the list starts at {} but the hint ends at {}",
            row.control.top,
            row.hint.bottom
        );
        assert_eq!(row.devices.len(), 2);
    }

    #[test]
    fn every_page_opens_with_air_above_its_title() {
        // The title used to sit exactly on the top edge of the content area,
        // which reads as clipped rather than as a heading.
        for section in SECTIONS {
            let metrics = Metrics::new(96);
            let layout = layout(
                window(),
                &metrics,
                section,
                &Config::default(),
                &Devices::default(),
                0.0,
                &fake_measure,
            );
            let title = layout.content.title;
            assert!(
                title.top >= layout.viewport.top + metrics.section_top_gap() - 0.01,
                "{}: the title starts at {} in a viewport from {}",
                section.id,
                title.top,
                layout.viewport.top
            );
        }
    }

    #[test]
    fn every_section_lays_out_without_panicking() {
        for section in SECTIONS {
            let metrics = Metrics::new(96);
            let layout = layout(
                window(),
                &metrics,
                section,
                &Config::default(),
                &Devices::default(),
                0.0,
                &fake_measure,
            );
            assert_eq!(layout.nav.len(), SECTIONS.len());
            if !section.is_about {
                assert!(
                    !layout.content.cards.is_empty(),
                    "{} produced no cards",
                    section.id
                );
            }
        }
    }

    #[test]
    fn the_sidebar_spaces_every_entry_alike() {
        let layout = build("taskbar", &Config::default(), 0.0);
        for pair in layout.nav.windows(2) {
            assert_eq!(
                pair[1].rect.top - pair[0].rect.bottom,
                Metrics::new(96).nav_item_gap(),
                "the gap between {:?} and {:?} differs from the common one",
                pair[0].section.id,
                pair[1].section.id
            );
        }
    }

    #[test]
    fn rows_stack_without_gaps_or_overlap() {
        let layout = build("taskbar", &Config::default(), 0.0);
        for card in &layout.content.cards {
            for pair in card.rows.windows(2) {
                assert_eq!(
                    pair[0].rect.bottom, pair[1].rect.top,
                    "rows must meet exactly, or the divider lands in the wrong place"
                );
            }
            if let (Some(first), Some(last)) = (card.rows.first(), card.rows.last()) {
                assert!(first.rect.top >= card.rect.top);
                assert!(
                    last.rect.bottom <= card.rect.bottom,
                    "rows overflow their card"
                );
            }
        }
    }

    #[test]
    fn cards_do_not_overlap_and_leave_a_gap() {
        let metrics = Metrics::new(96);
        let layout = build("widget", &Config::default(), 0.0);
        for pair in layout.content.cards.windows(2) {
            assert_eq!(pair[0].rect.bottom + metrics.card_gap(), pair[1].rect.top);
        }
    }

    #[test]
    fn the_label_column_ends_where_the_control_column_begins() {
        let layout = build("widget", &Config::default(), 0.0);
        for card in &layout.content.cards {
            for row in &card.rows {
                if row.label.is_empty() || row.control.is_empty() {
                    continue;
                }
                assert!(
                    row.label.right < row.control.left,
                    "label {:?} collides with control {:?}",
                    row.label,
                    row.control
                );
                assert!(row.control.right <= card.rect.right);
            }
        }
    }

    #[test]
    fn a_row_with_a_hint_is_taller_than_one_without() {
        use crate::schema::{Card, Field, Kind, Section};

        const CARDS: &[Card] = &[Card {
            title: None,
            fields: &[
                Field {
                    path: "widget.enabled",
                    label: "开关 A",
                    hint: Some("合成提示"),
                    kind: Kind::Switch,
                    when: None,
                    badge: None,
                },
                Field {
                    path: "taskbar.enabled",
                    label: "开关 B",
                    hint: None,
                    kind: Kind::Switch,
                    when: None,
                    badge: None,
                },
            ],
        }];
        const SECTION: Section = Section {
            id: "test",
            title: "测试",
            description: "",
            cards: CARDS,
            is_about: false,
        };

        let config = Config::default();
        let layout = build_synthetic_section(&SECTION, &config, &Devices::default());
        let rows: Vec<&Row> = layout
            .content
            .cards
            .iter()
            .flat_map(|c| c.rows.iter())
            .collect();
        let with_hint = rows
            .iter()
            .find(|r| !r.hint.is_empty())
            .expect("a hinted row");
        let without = rows
            .iter()
            .find(|r| r.hint.is_empty())
            .expect("an unhinted row");
        assert!(with_hint.rect.height() > without.rect.height());
    }

    /// The label's box has to be exactly one line tall.
    ///
    /// Text is drawn centred in its rectangle, so a label handed the whole row
    /// gets centred against a box several lines high — which puts it on top of
    /// its own hint. This is the assertion that catches that.
    #[test]
    fn a_label_gets_one_line_and_its_hint_the_next() {
        use crate::schema::{Card, Field, Kind, Section};

        const CARDS: &[Card] = &[Card {
            title: None,
            fields: &[Field {
                path: "widget.enabled",
                label: "开关 A",
                hint: Some("合成提示"),
                kind: Kind::Switch,
                when: None,
                badge: None,
            }],
        }];
        const SECTION: Section = Section {
            id: "test",
            title: "测试",
            description: "",
            cards: CARDS,
            is_about: false,
        };

        let metrics = Metrics::new(96);
        let layout = build_synthetic_section(&SECTION, &Config::default(), &Devices::default());
        let line = metrics.label_size() * LINE_SPACING;
        let rows: Vec<&Row> = layout
            .content
            .cards
            .iter()
            .flat_map(|c| c.rows.iter())
            .collect();
        for row in rows.iter().filter(|row| !row.hint.is_empty()) {
            assert!(
                (row.label.height() - line).abs() < 0.01,
                "{:?} label box is {} tall, not one line ({line})",
                row.field.label,
                row.label.height()
            );
            assert!(
                (row.hint.top - row.label.bottom - metrics.hint_gap()).abs() < 0.01,
                "{:?} hint is not one gap below the label",
                row.field.label
            );
        }
    }

    #[test]
    fn action_rows_use_the_whole_width_and_clipboard_switch_keeps_badge_room() {
        let clipboard = build("clipboard", &Config::default(), 0.0);
        let switch_row = &clipboard.content.cards[0].rows[0];
        assert!(
            switch_row.label.width() > 300.0,
            "clipboard switch label column needs room for the inline capsule"
        );
        let action = clipboard
            .content
            .cards
            .iter()
            .flat_map(|c| c.rows.iter())
            .find(|r| matches!(r.field.kind, Kind::Action(_)))
            .expect("an action row");
        assert!(action.label.is_empty(), "action rows have no label column");
        assert!(action.control.width() > 400.0, "the control spans the row");
    }

    #[test]
    fn scrolling_moves_the_page_and_bounds_itself() {
        let config = Config::default();
        let top = build("media", &config, 0.0);
        assert!(top.scroll_max > 0.0, "the media page should overflow");
        let offset = (top.scroll_max * 0.5).floor().max(1.0);

        let scrolled = build("media", &config, offset);
        let first_top = top.content.cards[0].rows[0].rect.top;
        let first_scrolled = scrolled.content.cards[0].rows[0].rect.top;
        assert!(
            (first_top - first_scrolled - offset).abs() < 0.01,
            "scrolling by {offset} must move the page by exactly {offset}"
        );
        assert_eq!(
            scrolled.content.height, top.content.height,
            "the page height does not depend on the scroll offset"
        );
        assert_eq!(
            scrolled.scroll, offset,
            "an offset inside the range is kept"
        );

        // Past the end it clamps, so the scrollbar cannot be dragged off.
        let over = build("media", &config, 100_000.0);
        let last = over.content.cards.last().unwrap().rows.last().unwrap();
        assert!(
            last.rect.bottom <= over.viewport.bottom + 0.01,
            "clamped scrolling should stop at the end of the page"
        );
        assert_eq!(
            over.scroll, over.scroll_max,
            "the layout has to report the offset it clamped to, or the thumb lies"
        );
    }

    #[test]
    fn the_scrollbar_thumb_shrinks_with_a_longer_page() {
        let config = Config::default();
        let short = build("system", &config, 0.0);
        let long = build("media", &config, 0.0);
        assert!(long.content.height > short.content.height);
        assert!(
            long.scrollbar.height() <= short.scrollbar.height(),
            "a longer page gets a shorter thumb"
        );
        assert!(short.scrollbar.height() > 0.0);
    }

    #[test]
    fn a_narrow_window_does_not_produce_negative_columns() {
        let metrics = Metrics::new(96);
        let narrow = Rect::new(0.0, 0.0, 260.0, 400.0);
        let layout = layout(
            narrow,
            &metrics,
            crate::schema::section("widget").unwrap(),
            &Config::default(),
            &Devices::default(),
            0.0,
            &fake_measure,
        );
        for card in &layout.content.cards {
            assert!(card.rect.width() >= 0.0);
            for row in &card.rows {
                assert!(row.label.width() >= 0.0);
                assert!(row.control.width() >= 0.0);
            }
        }
    }

    #[test]
    fn disabled_sections_render_no_empty_cards() {
        let mut config = Config::default();
        config.taskbar.enabled = false;
        config.widget.enabled = false;
        config.island.enabled = false;
        config.media.enabled = false;
        config.clipboard.enabled = false;
        config.todo.enabled = false;
        config.snip.enabled = false;
        config.audio_switch.enabled = false;

        for id in [
            "taskbar",
            "widget",
            "island",
            "media",
            "clipboard",
            "todo",
            "snip",
            "audio",
        ] {
            let page = build(id, &config, 0.0);
            assert_eq!(
                page.content.cards.len(),
                1,
                "disabled section {id} should render only the master switch card"
            );
            assert_eq!(
                page.content.cards[0].rows.len(),
                1,
                "disabled section {id} should have only the master switch row"
            );
        }
    }

    #[test]
    fn hit_testing_respects_the_viewport() {
        let layout = build("media", &Config::default(), 0.0);
        let first = &layout.content.cards[0].rows[0];
        let center = (
            (first.rect.left + first.rect.right) * 0.5,
            (first.rect.top + first.rect.bottom) * 0.5,
        );
        assert!(layout.row_at(center.0, center.1).is_some());

        // A point over the sidebar is not a row, however the rows are laid out.
        assert!(layout.row_at(10.0, center.1).is_none());
        // Neither is one above the viewport.
        assert!(layout.row_at(center.0, layout.viewport.top - 5.0).is_none());
    }

    #[test]
    fn hit_testing_finds_the_active_nav_entry() {
        let layout = build("media", &Config::default(), 0.0);
        let active = layout.nav.iter().find(|item| item.active).unwrap();
        assert_eq!(active.section.id, "media");
        let center = (
            (active.rect.left + active.rect.right) * 0.5,
            (active.rect.top + active.rect.bottom) * 0.5,
        );
        assert_eq!(
            layout.nav_at(center.0, center.1).unwrap().section.id,
            "media"
        );
    }

    #[test]
    fn dpi_scales_every_dimension() {
        let config = Config::default();
        let normal = build("taskbar", &config, 0.0);
        let metrics = Metrics::new(192);
        let scaled = layout(
            Rect::new(0.0, 0.0, 1800.0, 1280.0),
            &metrics,
            crate::schema::section("taskbar").unwrap(),
            &config,
            &Devices::default(),
            0.0,
            &fake_measure,
        );
        let ratio = scaled.titlebar.height() / normal.titlebar.height();
        assert!(
            (ratio - 2.0).abs() < 0.01,
            "150%/200% DPI doubles the chrome"
        );
        assert!(scaled.sidebar.width() > normal.sidebar.width());
    }

    #[test]
    fn hidden_rows_take_no_space() {
        let mut config = Config::default();
        config.taskbar.enabled = true;
        let expanded = build("taskbar", &config, 0.0);
        config.taskbar.enabled = false;
        let collapsed = build("taskbar", &config, 0.0);
        assert!(
            collapsed.content.height < expanded.content.height,
            "hiding rows must shorten the page"
        );
    }
}
