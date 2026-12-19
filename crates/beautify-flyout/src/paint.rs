//! Drawing the panel.
//!
//! Same division as the settings window: everything positional comes from
//! [`crate::layout`], and this module only decides what a shape looks like given
//! its rectangle and its state.

use windows::core::Result;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1SolidColorBrush,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};

use beautify_ui::canvas::{Canvas, TextEngine};
use beautify_ui::theme::Rgba;
use beautify_ui::Rect;

use crate::layout::{
    AirPodsControl, FooterAction, Metrics, Row, RowTarget, Scene, Segment, LINE_SPACING,
};
use crate::{AirPodsModel, AirPodsView, ClipKind, ClipRow, Tab, TodoRow};

const LABEL_WEIGHT: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT_NORMAL;
const TITLE_WEIGHT: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT_SEMI_BOLD;

/// How many thumbnails to keep decoded at once.
///
/// A panel shows a handful of rows; keeping every image the user has ever copied
/// decoded would be hundreds of megabytes.
const THUMBNAIL_CACHE: usize = 24;

/// An icon drawn as geometry, so no icon font is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Star,
    Pin,
    Delete,
    /// What a clipboard entry is, drawn on its badge.
    ///
    /// Drawn rather than lettered: three letters in a 20-pixel square do not fit
    /// ("FILE" was wider than its own badge), and what a reader recognises here
    /// is the shape, not the word.
    Kind(ClipKind),
}

/// What the pointer and keyboard are doing.
#[derive(Debug, Clone, Default)]
pub struct Interaction {
    /// The row under the pointer.
    pub hover_row: Option<RowTarget>,
    /// The icon under the pointer, with the row it belongs to.
    pub hover_button: Option<(RowTarget, Icon)>,
    pub hover_tab: Option<Tab>,
    pub hover_close: bool,
    pub hover_footer: bool,
    /// The segmented button under the pointer.
    pub hover_segment: Option<Segment>,
    /// True while the pointer is over the check box of a task row.
    pub hover_checkbox: Option<usize>,
    /// The pointer is over the scrollbar thumb.
    pub hover_scrollbar: bool,
    /// Hovering an AirPods panel button or toggle.
    pub hover_airpods: Option<AirPodsControl>,
    /// The scrollbar thumb is being dragged.
    pub scrollbar_pressed: bool,
    /// The field has focus and is being typed into.
    pub editing: bool,
    pub editing_text: String,
    /// A row's title is being edited in place.
    pub editing_row: Option<RowTarget>,
}

/// The colours, resolved from the app's theme.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub panel: Rgba,
    pub header: Rgba,
    pub text: Rgba,
    pub text_dim: Rgba,
    pub text_faint: Rgba,
    pub accent: Rgba,
    pub on_accent: Rgba,
    pub control: Rgba,
    pub control_border: Rgba,
    pub hover: Rgba,
    pub divider: Rgba,
    pub favourite: Rgba,
    pub danger: Rgba,
    pub light: bool,
}

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Rgba {
    Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

impl Palette {
    /// Resolve for the Windows light/dark theme using a high-contrast opposite
    /// accent pair so every active highlight, checkbox tick, and focus ring
    /// stays crisp and readable.
    pub fn resolve(light: bool) -> Self {
        let (accent, on_accent) = beautify_ui::theme::accent_pair(light);
        if light {
            Self {
                // The window is translucent (DWM backdrop), so the panel colour
                // carries an alpha and the blur shows through it.
                panel: rgba(0xFF, 0xFF, 0xFF, 0.78),
                header: rgba(0x00, 0x00, 0x00, 0.04),
                text: rgba(0x1B, 0x1F, 0x2A, 1.0),
                text_dim: rgba(0x5A, 0x63, 0x76, 1.0),
                text_faint: rgba(0x8B, 0x93, 0xA5, 1.0),
                accent,
                on_accent,
                control: rgba(0xFF, 0xFF, 0xFF, 0.85),
                control_border: rgba(0x00, 0x00, 0x00, 0.14),
                hover: rgba(0x00, 0x00, 0x00, 0.07),
                divider: rgba(0x00, 0x00, 0x00, 0.07),
                favourite: rgba(0xE0, 0xA5, 0x1B, 1.0),
                danger: rgba(0xD1, 0x3B, 0x3B, 1.0),
                light: true,
            }
        } else {
            Self {
                panel: rgba(0x14, 0x16, 0x1C, 0.72),
                header: rgba(0xFF, 0xFF, 0xFF, 0.05),
                text: rgba(0xE9, 0xEB, 0xF2, 1.0),
                text_dim: rgba(0x9B, 0xA3, 0xB7, 1.0),
                text_faint: rgba(0x6E, 0x76, 0x88, 1.0),
                accent,
                on_accent,
                control: rgba(0xFF, 0xFF, 0xFF, 0.08),
                control_border: rgba(0xFF, 0xFF, 0xFF, 0.14),
                hover: rgba(0xFF, 0xFF, 0xFF, 0.09),
                divider: rgba(0xFF, 0xFF, 0xFF, 0.07),
                favourite: rgba(0xE8, 0xB3, 0x3B, 1.0),
                danger: rgba(0xE0, 0x5A, 0x5A, 1.0),
                light: false,
            }
        }
    }
}

/// Device-bound drawing state, rebuilt when the window is.
pub struct Painter {
    factory: ID2D1Factory,
    wic: IWICImagingFactory,
    target: Option<ID2D1HwndRenderTarget>,
    brush: Option<ID2D1SolidColorBrush>,
    pub text: TextEngine,
    /// Decoded thumbnails `(path, target_w, target_h, bitmap)`, oldest first.
    thumbnails: Vec<(String, u32, u32, ID2D1Bitmap)>,
}

impl Painter {
    pub fn new() -> Result<Self> {
        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        Ok(Self {
            factory,
            wic: beautify_ui::images::create_wic_factory()?,
            target: None,
            brush: None,
            text: TextEngine::new()?,
            thumbnails: Vec::new(),
        })
    }

    /// Attach to a window, or resize the existing target.
    pub fn attach(&mut self, hwnd: HWND, width: u32, height: u32) -> Result<()> {
        if let Some(target) = &self.target {
            let current = unsafe { target.GetPixelSize() };
            if current.width == width && current.height == height {
                return Ok(());
            }
            unsafe { target.Resize(&D2D_SIZE_U { width, height }) }?;
            return Ok(());
        }

        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            // Software WARP reuses the runtime already loaded by widget/island
            // and keeps GPU vendor D3D11 drivers out of the tray process while
            // preserving premultiplied alpha for the DWM transient backdrop.
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // The layout is already in physical pixels.
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let hwnd_properties = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U { width, height },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        let target = unsafe {
            self.factory
                .CreateHwndRenderTarget(&properties, &hwnd_properties)?
        };
        let brush = unsafe { target.CreateSolidColorBrush(&Rgba::TRANSPARENT.to_d2d(), None)? };
        self.target = Some(target);
        self.brush = Some(brush);
        // A bitmap belongs to the device that made it.
        self.thumbnails.clear();
        Ok(())
    }

    pub fn detach(&mut self) {
        self.target = None;
        self.brush = None;
        self.thumbnails.clear();
    }

    /// Draw one frame.
    ///
    /// The rows are passed alongside the scene rather than inside it: the scene
    /// is rectangles only, so the window can keep it for hit testing.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        scene: &Scene,
        clips: &[ClipRow],
        todos: &[TodoRow],
        airpods: Option<&AirPodsView>,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
        placeholder: &str,
        stats: (i64, i64),
        empty_text: &str,
    ) -> Result<()> {
        let (Some(target), Some(brush)) = (self.target.clone(), self.brush.clone()) else {
            return Ok(());
        };
        let canvas = Canvas::with_brush(&target, brush);
        // Direct2D only presents a frame when these two match; drawing outside
        // them is silently discarded.
        canvas.begin();
        let drawn = self.draw(
            &canvas,
            scene,
            clips,
            todos,
            airpods,
            metrics,
            palette,
            interaction,
            placeholder,
            stats,
            empty_text,
        );
        let presented = canvas.end();
        drawn?;
        presented
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        clips: &[ClipRow],
        todos: &[TodoRow],
        airpods: Option<&AirPodsView>,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
        placeholder: &str,
        stats: (i64, i64),
        empty_text: &str,
    ) -> Result<()> {
        canvas.clear(palette.panel);
        canvas.fill_rect(scene.header, palette.header);

        self.draw_header(canvas, scene, metrics, palette, interaction)?;
        if scene.tab == Tab::AirPods {
            if let (Some(ap_layout), Some(view)) = (scene.airpods.as_ref(), airpods) {
                canvas.clipped(scene.list, || {
                    self.draw_airpods_page(
                        canvas,
                        scene,
                        ap_layout,
                        view,
                        metrics,
                        palette,
                        interaction,
                    )
                })?;
                self.draw_footer(canvas, scene, metrics, palette, interaction, stats);
                self.draw_airpods_footer_button(canvas, ap_layout, metrics, palette, interaction)?;
            } else {
                self.draw_footer(canvas, scene, metrics, palette, interaction, stats);
            }
            self.draw_scrollbar(canvas, scene, metrics, palette, interaction);
            return Ok(());
        }
        self.draw_field(canvas, scene, metrics, palette, interaction, placeholder);
        self.draw_segments(canvas, scene, metrics, palette, interaction)?;

        canvas.clipped(scene.list, || {
            for row in &scene.rows {
                self.draw_row(
                    canvas,
                    scene,
                    clips,
                    todos,
                    row,
                    metrics,
                    palette,
                    interaction,
                );
            }
            if scene.rows.is_empty() {
                let format = self.text.format_aligned(
                    metrics.title_size(),
                    LABEL_WEIGHT,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                )?;
                let padded = scene.list.inset_by(metrics.padding(), metrics.padding());
                self.text_in(canvas, padded, empty_text, &format, palette.text_faint);
            }
            Ok::<(), windows::core::Error>(())
        })?;

        self.draw_footer(canvas, scene, metrics, palette, interaction, stats);
        self.draw_scrollbar(canvas, scene, metrics, palette, interaction);
        Ok(())
    }

    fn draw_header(
        &self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
    ) -> Result<()> {
        // Centred in their buttons: a tab is a button, and the text inside a
        // drawn box belongs in the middle of it.
        let format = self.text.format_aligned(
            metrics.title_size(),
            TITLE_WEIGHT,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        for (tab, rect) in &scene.tabs {
            let active = *tab == scene.tab;
            if active {
                canvas.fill_rounded(
                    *rect,
                    metrics.px(6.0),
                    palette
                        .accent
                        .with_alpha(if palette.light { 0.12 } else { 0.16 }),
                );
            } else if interaction.hover_tab == Some(*tab) {
                canvas.fill_rounded(*rect, metrics.px(6.0), palette.hover);
            }
            let colour = if active {
                palette.accent
            } else {
                palette.text_dim
            };
            self.text_in(canvas, *rect, tab.label(), &format, colour);
        }
        // The close button, with the same cross as the settings title bar.
        if interaction.hover_close {
            canvas.fill_rounded(scene.close, metrics.px(4.0), palette.danger);
        }
        self.draw_cross(
            canvas,
            scene.close,
            if interaction.hover_close {
                rgba(0xFF, 0xFF, 0xFF, 1.0)
            } else {
                palette.text_dim
            },
            metrics.px(4.5),
            metrics.px(1.4),
        )?;
        Ok(())
    }

    fn draw_field(
        &self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
        placeholder: &str,
    ) {
        let format = self.text.format(metrics.title_size(), LABEL_WEIGHT);
        canvas.fill_rounded(scene.field, metrics.px(6.0), palette.control);
        canvas.stroke_rounded(
            scene.field,
            metrics.px(6.0),
            if interaction.editing {
                palette.accent
            } else {
                palette.control_border
            },
            if interaction.editing { 2.0 } else { 1.0 },
        );
        let inner = scene.field.inset_by(metrics.px(9.0), 0.0);
        let Ok(format) = format else {
            return;
        };
        let (text, colour) = if interaction.editing || !interaction.editing_text.is_empty() {
            (interaction.editing_text.as_str(), palette.text)
        } else {
            (placeholder, palette.text_faint)
        };
        self.text_in(canvas, inner, text, &format, colour);

        // A caret, since these fields are drawn rather than being child
        // controls: there is no system caret to show where typing goes.
        if interaction.editing {
            let typed = self
                .text
                .measure(text, &format, inner.width())
                .min(inner.width());
            let x = (inner.left + typed).min(inner.right - metrics.px(1.0));
            canvas.fill_rect(
                Rect::new(
                    x,
                    inner.top + metrics.px(4.0),
                    x + metrics.px(1.5),
                    inner.bottom - metrics.px(4.0),
                ),
                palette.accent,
            );
        }
    }

    /// The row of segmented buttons under the field.
    ///
    /// Drawn like the tabs, because that is what they are: a small set of
    /// mutually exclusive choices, with the current one lit in the accent rather
    /// than filled like a button — five filled chips would outweigh the list
    /// they are filtering.
    fn draw_segments(
        &self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
    ) -> Result<()> {
        let format = self.text.format_aligned(
            metrics.meta_size(),
            LABEL_WEIGHT,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        for (segment, rect) in &scene.segments {
            let selected = match segment {
                Segment::Clip(filter) => scene.tab == Tab::Clipboard && scene.filter == *filter,
                Segment::Todo(page) => scene.tab == Tab::Todo && scene.page == *page,
            };
            if selected {
                canvas.fill_rounded(
                    *rect,
                    metrics.px(12.0),
                    palette
                        .accent
                        .with_alpha(if palette.light { 0.12 } else { 0.16 }),
                );
            } else if interaction.hover_segment == Some(*segment) {
                canvas.fill_rounded(*rect, metrics.px(12.0), palette.hover);
            }
            let colour = if selected {
                palette.accent
            } else {
                palette.text_dim
            };
            let label = match segment {
                Segment::Clip(filter) => filter.label(),
                Segment::Todo(page) => page.label(),
            };
            self.text_in(canvas, *rect, label, &format, colour);
        }
        Ok(())
    }

    /// The hairline between two rows, inset so the list reads as a list rather
    /// than as a table.
    fn divider(
        &self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        row: &Row,
        metrics: &Metrics,
        palette: &Palette,
    ) {
        if row.rect.top <= scene.list.top + 1.0 {
            return;
        }
        canvas.fill_rect(
            Rect::new(
                row.rect.left + metrics.padding(),
                row.rect.top,
                row.rect.right - metrics.padding(),
                row.rect.top + 1.0,
            ),
            palette.divider,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_row(
        &mut self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        clips: &[ClipRow],
        todos: &[TodoRow],
        row: &Row,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
    ) {
        if interaction.hover_row == Some(row.target) {
            canvas.fill_rect(row.rect, palette.hover);
        }
        self.divider(canvas, scene, row, metrics, palette);

        match row.target {
            RowTarget::Todo(index) => {
                self.draw_checkbox(canvas, row, todos.get(index), metrics, palette)
            }
            RowTarget::Clip(index) => {
                if let Some(badge) = row.badge {
                    let kind = clips.get(index).map(|entry| entry.kind);
                    if let Some(kind) = kind {
                        self.draw_badge(canvas, badge, kind, metrics, palette);
                    }
                }
                if let Some(entry) = clips.get(index) {
                    self.draw_thumbnail(canvas, row, entry, metrics, palette);
                }
            }
        }

        if let Err(e) = self.draw_row_text(canvas, clips, todos, row, metrics, palette, interaction)
        {
            tracing::debug!("a row could not be drawn: {e}");
        }

        for button in &row.buttons {
            let lit = interaction.hover_button == Some((row.target, button.icon));
            if lit {
                canvas.fill_rounded(button.rect, metrics.px(5.0), palette.hover);
            }
            let colour = match (button.icon, button.active) {
                (Icon::Kind(_), _) => palette.text_dim,
                (Icon::Star, true) => palette.favourite,
                (Icon::Pin, true) => palette.accent,
                (_, _) if lit => palette.text,
                // Always visible, always quiet: these were hover-only in the
                // webview panel, which made them something to find rather than
                // something to use.
                _ => palette.text_faint,
            };
            let _ = self.draw_icon(
                canvas,
                button.icon,
                button.rect,
                colour,
                metrics,
                button.active,
            );
        }
    }

    /// The tick box of a task row.
    fn draw_checkbox(
        &self,
        canvas: &Canvas<'_>,
        row: &Row,
        task: Option<&TodoRow>,
        metrics: &Metrics,
        palette: &Palette,
    ) {
        let Some(box_rect) = row.checkbox else {
            return;
        };
        let done = task.is_some_and(|task| task.done);
        if done {
            canvas.fill_rounded(box_rect, metrics.px(4.0), palette.accent);
            // A tick, not just a filled box: "done" has to be readable at a
            // glance down a list.
            let tick = [
                (box_rect.left + box_rect.width() * 0.24, box_rect.center_y()),
                (
                    box_rect.left + box_rect.width() * 0.44,
                    box_rect.bottom - box_rect.height() * 0.28,
                ),
                (
                    box_rect.right - box_rect.width() * 0.22,
                    box_rect.top + box_rect.height() * 0.3,
                ),
            ];
            let _ = canvas.stroke_polyline(
                &self.factory,
                &tick,
                (0.0, 0.0),
                palette.on_accent,
                metrics.px(1.8),
            );
        } else {
            canvas.fill_rounded(box_rect, metrics.px(4.0), palette.control);
            canvas.stroke_rounded(box_rect, metrics.px(4.0), palette.control_border, 1.0);
        }
    }

    /// An image's thumbnail, inside the box the layout made for it.
    fn draw_thumbnail(
        &mut self,
        canvas: &Canvas<'_>,
        row: &Row,
        entry: &ClipRow,
        metrics: &Metrics,
        palette: &Palette,
    ) {
        let Some(bounds) = row.thumbnail else {
            return;
        };
        let radius = metrics.px(5.0);
        canvas.fill_rounded(bounds, radius, palette.control);
        let max_w = (bounds.width().ceil() as u32).max(1);
        let max_h = (bounds.height().ceil() as u32).max(1);
        if let Some(bitmap) = self.thumbnail(&entry.image_path, max_w, max_h) {
            let size = unsafe { bitmap.GetSize() };
            let fitted = fit_into((size.width, size.height), bounds);
            // The image is letterboxed inside the box and clipped to it, so a
            // portrait screenshot reads as a picture rather than a smear.
            let _ = canvas.clipped(bounds, || {
                self.draw_bitmap(canvas, &bitmap, fitted, bounds, radius)
            });
        }
        canvas.stroke_rounded(bounds, radius, palette.control_border, 1.0);
    }

    /// The title, the recognised text and the meta line — or the in-place editor
    /// when a task is being renamed.
    #[allow(clippy::too_many_arguments)]
    fn draw_row_text(
        &mut self,
        canvas: &Canvas<'_>,
        clips: &[ClipRow],
        todos: &[TodoRow],
        row: &Row,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
    ) -> Result<()> {
        let editing = interaction.editing_row == Some(row.target);
        match row.target {
            RowTarget::Todo(index) => {
                let task = todos.get(index);
                let done = task.is_some_and(|task| task.done);
                let (text, colour) = if editing {
                    (interaction.editing_text.as_str(), palette.accent)
                } else {
                    (
                        task.map(|task| task.title.as_str()).unwrap_or_default(),
                        if done {
                            palette.text_faint
                        } else {
                            palette.text
                        },
                    )
                };
                self.text_block(
                    canvas,
                    row.title,
                    text,
                    metrics.todo_size(),
                    LABEL_WEIGHT,
                    colour,
                );
                Ok(())
            }
            RowTarget::Clip(index) => {
                let Some(entry) = clips.get(index) else {
                    return Ok(());
                };
                self.text_block(
                    canvas,
                    row.title,
                    &entry.title,
                    metrics.title_size(),
                    LABEL_WEIGHT,
                    palette.text,
                );
                if let Some(rect) = row.ocr {
                    self.text_block(
                        canvas,
                        rect,
                        &entry.ocr,
                        metrics.ocr_size(),
                        LABEL_WEIGHT,
                        palette.text_dim,
                    );
                }
                if let Some(rect) = row.meta {
                    let format = self.text.format(metrics.meta_size(), LABEL_WEIGHT)?;
                    self.text_in(canvas, rect, &entry.meta, &format, palette.text_faint);
                }
                Ok(())
            }
        }
    }

    /// The height a wrapped block of `text` needs, clamped to `max_lines`.
    ///
    /// The counterpart of [`Self::text_block`], and the reason the two cannot
    /// disagree: a block is either one line or every line the row allows, so the
    /// measurement is a single width comparison rather than a line-by-line wrap.
    /// That matters because the whole list is measured to size the scrollbar,
    /// and only the rows on screen are ever drawn.
    pub fn text_height(&self, text: &str, width: f32, px: f32, max_lines: usize) -> f32 {
        if text.is_empty() || width <= 0.0 {
            return 0.0;
        }
        let max = max_lines.max(1);
        // A hard line break is a line whatever the width says.
        let hard = text.matches('\n').count() + 1;
        let lines = if hard > 1 {
            hard
        } else {
            match self.text.format(px, DWRITE_FONT_WEIGHT_NORMAL) {
                Ok(format) if self.text.measure(text, &format, 4096.0) <= width => 1,
                _ => max,
            }
        };
        lines.min(max).max(1) as f32 * px * LINE_SPACING
    }

    /// A block of text that may take more than one line.
    ///
    /// Drawn with a wrapping format of its own rather than joined with newlines:
    /// word wrapping is the only thing that breaks Chinese text, which has no
    /// spaces to break at, and the block is top-aligned so a line too many is
    /// clipped cleanly at the bottom instead of at both ends.
    ///
    /// No trimming: the rectangle is exactly as tall as the lines the layout
    /// paid for, so anything past `max_lines` falls outside it and is dropped by
    /// the clip rather than drawn half a glyph high.
    #[allow(clippy::too_many_arguments)]
    fn text_block(
        &self,
        canvas: &Canvas<'_>,
        rect: Rect,
        text: &str,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        colour: Rgba,
    ) {
        if text.is_empty() || rect.is_empty() {
            return;
        }
        let Ok(format) = self.text.block_format(size, weight) else {
            return;
        };
        canvas.text(text, &format, rect, colour, 0.0);
    }

    /// The small badge that says what kind of entry a row is.
    fn draw_badge(
        &self,
        canvas: &Canvas<'_>,
        rect: Rect,
        kind: ClipKind,
        metrics: &Metrics,
        palette: &Palette,
    ) {
        canvas.fill_rounded(rect, metrics.px(5.0), palette.control);
        canvas.stroke_rounded(rect, metrics.px(5.0), palette.control_border, 1.0);
        let _ = self.draw_icon(
            canvas,
            Icon::Kind(kind),
            rect,
            palette.text_dim,
            metrics,
            false,
        );
    }

    fn draw_footer(
        &self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
        stats: (i64, i64),
    ) {
        let Ok(format) = self.text.format(metrics.meta_size(), LABEL_WEIGHT) else {
            return;
        };
        let text = match scene.tab {
            Tab::Clipboard => format!("{} 条 · 收藏 {}", stats.0, stats.1),
            // The task tab's state is in its two pages; the footer holds the
            // button that clears the finished ones.
            Tab::Todo => String::new(),
            Tab::AirPods => "BLE 实时监测".to_string(),
        };
        self.text_in(
            canvas,
            Rect::new(
                scene.footer.left + metrics.padding(),
                scene.footer.top,
                scene.footer.right - metrics.px(100.0),
                scene.footer.bottom,
            ),
            &text,
            &format,
            palette.text_faint,
        );

        if let Some((action, button)) = scene.footer_button {
            let lit = interaction.hover_footer;
            canvas.fill_rounded(
                button,
                metrics.px(5.0),
                palette.danger.with_alpha(if lit { 0.22 } else { 0.12 }),
            );
            // Centred in its button: text in a drawn box belongs in the middle.
            if let Ok(centred) = self.text.format_aligned(
                metrics.meta_size(),
                LABEL_WEIGHT,
                DWRITE_TEXT_ALIGNMENT_CENTER,
            ) {
                let label = match action {
                    FooterAction::ClearUnpinnedClips => "清空未收藏",
                    FooterAction::ClearCompletedTodos => "清空已完成",
                };
                self.text_in(canvas, button, label, &centred, palette.danger);
            }
        }
    }

    fn draw_scrollbar(
        &self,
        canvas: &Canvas<'_>,
        scene: &Scene,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
    ) {
        if scene.scroll_max <= 0.0 {
            return;
        }
        // Dragging lights the thumb up most and swells it a little — wider
        // only to the left, because the right edge is the window's. Hovering
        // lights it up less, hinting that the thumb is a handle; the wheel
        // and the track keep the old, dimmest look.
        let (alpha, swell) = if interaction.scrollbar_pressed {
            (0.95, metrics.px(1.5))
        } else if interaction.hover_scrollbar {
            (0.75, 0.0)
        } else {
            (0.5, 0.0)
        };
        let mut thumb = scene.scrollbar;
        thumb.left -= swell;
        canvas.fill_rounded(
            thumb,
            thumb.width() * 0.5,
            palette.text_faint.with_alpha(alpha),
        );
    }

    /// One icon, drawn with the primitives the canvas already has.
    fn draw_icon(
        &self,
        canvas: &Canvas<'_>,
        icon: Icon,
        rect: Rect,
        colour: Rgba,
        metrics: &Metrics,
        filled: bool,
    ) -> Result<()> {
        let centre = ((rect.left + rect.right) * 0.5, rect.center_y());
        let arm = metrics.px(6.0);
        let thin = metrics.px(1.15);
        match icon {
            // √2 × (arm + half the thickness) is the cross's ink: 7.7 puts
            // it at the 12 logical pixels the star and the pin are drawn to.
            Icon::Delete => self.draw_cross(canvas, rect, colour, metrics.px(6.0), thin)?,
            Icon::Star => {
                let points = star_points(centre, arm, arm * 0.42);
                // Filled draws fill *and* stroke over the same path, so the
                // silhouette is exactly the outlined one's: the stroke is
                // what puts thin/2 outside the path, and a bare fill loses
                // it — the star visibly shrank the moment it was pressed.
                if filled {
                    canvas.fill_polygon(&self.factory, &points, (0.0, 0.0), colour)?;
                }
                canvas.stroke_polygon(&self.factory, &points, (0.0, 0.0), colour, thin)?;
            }
            Icon::Pin => {
                // The source glyph is outline-style: filled it draws as the
                // solid pin, unfilled the inner contour hollows it into the
                // ring the SVG shows.
                let outer: Vec<(f32, f32)> = PIN_OUTER
                    .iter()
                    .map(|(x, y)| (centre.0 + x * arm, centre.1 + y * arm))
                    .collect();
                if filled {
                    canvas.fill_polygon(&self.factory, &outer, (0.0, 0.0), colour)?;
                } else {
                    let hole: Vec<(f32, f32)> = PIN_HOLE
                        .iter()
                        .map(|(x, y)| (centre.0 + x * arm, centre.1 + y * arm))
                        .collect();
                    canvas.fill_polygons(&self.factory, &[&outer, &hole], (0.0, 0.0), colour)?;
                }
            }
            Icon::Kind(kind) => self.draw_kind(canvas, kind, rect, colour, metrics)?,
        }
        Ok(())
    }

    /// The kind glyph, inside the badge it is drawn on.
    fn draw_kind(
        &self,
        canvas: &Canvas<'_>,
        kind: ClipKind,
        rect: Rect,
        colour: Rgba,
        metrics: &Metrics,
    ) -> Result<()> {
        let inner = rect.inset_by(metrics.px(5.5), metrics.px(5.5));
        let bar = (inner.height() * 0.16).max(1.0);
        match kind {
            // Three lines of text.
            ClipKind::Text => {
                for (index, width) in [1.0f32, 1.0, 0.6].into_iter().enumerate() {
                    let top = inner.top + inner.height() * (0.08 + 0.42 * index as f32);
                    canvas.fill_rect(
                        Rect::new(
                            inner.left,
                            top,
                            inner.left + inner.width() * width,
                            top + bar,
                        ),
                        colour,
                    );
                }
            }
            // A diagonal arrow leaving the corner: what a link does.
            ClipKind::Link => {
                let thickness = bar * 1.5;
                canvas.fill_polygon(
                    &self.factory,
                    &bar_points(
                        ((inner.left + inner.right) * 0.5, inner.center_y()),
                        inner.width() * 0.44,
                        thickness,
                        -1.0,
                    ),
                    (0.0, 0.0),
                    colour,
                )?;
                canvas.fill_polygon(
                    &self.factory,
                    &[
                        (inner.right, inner.top),
                        (inner.right - inner.width() * 0.60, inner.top),
                        (inner.right, inner.top + inner.height() * 0.60),
                    ],
                    (0.0, 0.0),
                    colour,
                )?;
            }
            // A folder: a tab on the left, an outlined body under it.
            ClipKind::Files => {
                canvas.fill_rounded(
                    Rect::new(
                        inner.left,
                        inner.top + inner.height() * 0.08,
                        inner.left + inner.width() * 0.46,
                        inner.top + inner.height() * 0.36,
                    ),
                    metrics.px(1.5),
                    colour,
                );
                canvas.stroke_rounded(
                    Rect::new(
                        inner.left,
                        inner.top + inner.height() * 0.28,
                        inner.right,
                        inner.bottom,
                    ),
                    metrics.px(1.5),
                    colour,
                    bar * 0.7,
                );
            }
            // A picture: a frame, a sun and a hill.
            ClipKind::Image => {
                canvas.stroke_rounded(inner, metrics.px(1.5), colour, bar * 0.8);
                let sun = bar * 1.6;
                canvas.fill_rounded(
                    Rect::new(
                        inner.left + inner.width() * 0.16,
                        inner.top + inner.height() * 0.16,
                        inner.left + inner.width() * 0.16 + sun,
                        inner.top + inner.height() * 0.16 + sun,
                    ),
                    sun * 0.5,
                    colour,
                );
                canvas.fill_polygon(
                    &self.factory,
                    &[
                        (inner.left + bar, inner.bottom - bar),
                        (
                            inner.left + inner.width() * 0.44,
                            inner.top + inner.height() * 0.46,
                        ),
                        (inner.right - bar, inner.bottom - bar),
                    ],
                    (0.0, 0.0),
                    colour,
                )?;
            }
        }
        Ok(())
    }

    /// A cross made of two rotated bars.
    fn draw_cross(
        &self,
        canvas: &Canvas<'_>,
        rect: Rect,
        colour: Rgba,
        arm: f32,
        thickness: f32,
    ) -> Result<()> {
        let centre = ((rect.left + rect.right) * 0.5, rect.center_y());
        for tilt in [-1.0f32, 1.0] {
            canvas.fill_polygon(
                &self.factory,
                &bar_points(centre, arm, thickness, tilt),
                (0.0, 0.0),
                colour,
            )?;
        }
        Ok(())
    }

    fn text_in(
        &self,
        canvas: &Canvas<'_>,
        rect: Rect,
        text: &str,
        format: &IDWriteTextFormat,
        colour: Rgba,
    ) {
        if text.is_empty() {
            return;
        }
        let offset = self.text.vertical_correction(format);
        canvas.text(text, format, rect, colour, offset);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_airpods_page(
        &self,
        canvas: &Canvas<'_>,
        _scene: &Scene,
        ap: &crate::layout::AirPodsPanelLayout,
        view: &AirPodsView,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
    ) -> Result<()> {
        let snap = &view.snapshot;
        let card_r = metrics.px(10.0);
        let pad = metrics.px(12.0);
        let title_fmt = self.text.format_aligned(
            metrics.px(14.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let sub_fmt = self.text.format_aligned(
            metrics.px(11.5),
            LABEL_WEIGHT,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let btn_fmt = self.text.format_aligned(
            metrics.px(12.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        let metric_val_fmt = self.text.format_aligned(
            metrics.px(16.0),
            DWRITE_FONT_WEIGHT_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;

        // 1. Device Status Card
        canvas.fill_rounded(ap.status_card, card_r, palette.control);
        canvas.stroke_rounded(ap.status_card, card_r, palette.control_border, 1.0);
        let icon_box = Rect::new(
            ap.status_card.left + pad,
            ap.status_card.top + metrics.px(9.0),
            ap.status_card.left + pad + metrics.px(28.0),
            ap.status_card.top + metrics.px(37.0),
        );
        let icon_color = if snap.any_charging() {
            rgba(0x2E, 0xCC, 0x71, 1.0)
        } else if snap.connected {
            palette.accent
        } else {
            palette.text_dim
        };
        draw_flyout_airpods_icon(canvas, icon_box, icon_color, snap.model);

        let name = if snap.is_active() || snap.paired {
            snap.display_name().to_string()
        } else {
            "未检测到耳机".to_string()
        };
        let status_line = {
            if snap.connecting {
                "正在连接蓝牙音频…".to_string()
            } else if snap.connected && snap.is_default_audio {
                format!("{} · 已连接 · 当前默认音频输出", snap.model.short_name())
            } else if snap.connected {
                format!("{} · 蓝牙已连接", snap.model.short_name())
            } else if snap.ble_visible && snap.paired {
                format!("{} · 已配对 · 在附近打开", snap.model.short_name())
            } else if snap.ble_visible {
                format!("{} · 在附近打开（尚未配对）", snap.model.short_name())
            } else if snap.paired {
                format!("{} · 已配对（未连接）", snap.model.short_name())
            } else {
                "请连接蓝牙耳机或打开耳机盒靠近电脑".to_string()
            }
        };
        let info_l = icon_box.right + metrics.px(10.0);
        let info_r = ap.status_card.right - pad;
        let name_r = Rect::new(
            info_l,
            ap.status_card.top + metrics.px(7.0),
            info_r,
            ap.status_card.top + metrics.px(25.0),
        );
        let sub_r = Rect::new(
            info_l,
            name_r.bottom,
            info_r,
            name_r.bottom + metrics.px(15.0),
        );
        self.text_in(canvas, name_r, &name, &title_fmt, palette.text);
        self.text_in(canvas, sub_r, &status_line, &sub_fmt, palette.text_dim);

        let conn_hover = interaction.hover_airpods == Some(AirPodsControl::ConnectOrDisconnect);
        let conn_bg = if snap.connecting {
            palette.accent.with_alpha(0.55)
        } else if snap.connected {
            palette
                .danger
                .with_alpha(if conn_hover { 0.22 } else { 0.12 })
        } else {
            palette
                .accent
                .with_alpha(if conn_hover { 0.96 } else { 0.86 })
        };
        let conn_fg = if snap.connected {
            palette.danger
        } else {
            palette.on_accent
        };
        let conn_label = if snap.connecting {
            "连接中…"
        } else if snap.connected {
            "断开连接"
        } else if snap.paired {
            "连接耳机"
        } else {
            "去系统配对"
        };
        canvas.fill_rounded(ap.connect_btn, metrics.px(6.0), conn_bg);
        self.text_in(canvas, ap.connect_btn, conn_label, &btn_fmt, conn_fg);

        let audio_hover = interaction.hover_airpods == Some(AirPodsControl::SwitchAudio);
        let audio_bg = if snap.is_default_audio {
            rgba(0x2E, 0xCC, 0x71, if audio_hover { 0.28 } else { 0.18 })
        } else if audio_hover {
            palette.hover
        } else {
            palette.control
        };
        let audio_fg = if snap.is_default_audio {
            rgba(0x2E, 0xCC, 0x71, 1.0)
        } else if snap.audio_endpoint_id.is_some() {
            palette.text
        } else {
            palette.text_faint
        };
        let audio_label = if snap.is_default_audio {
            "✓ 当前输出"
        } else if snap.audio_endpoint_id.is_some() {
            "切至此音频"
        } else {
            "等待音频就绪"
        };
        canvas.fill_rounded(ap.audio_btn, metrics.px(6.0), audio_bg);
        if !snap.is_default_audio {
            canvas.stroke_rounded(ap.audio_btn, metrics.px(6.0), palette.control_border, 1.0);
        }
        self.text_in(canvas, ap.audio_btn, audio_label, &btn_fmt, audio_fg);

        // 2. Adaptive 3 / 2 / 1 Battery Meters Row driven by shared `battery_slots()`.
        let raw_slots = snap.battery_slots();
        let display_slots: &[beautify_core::model::BatterySlotKind] = if raw_slots.is_empty() {
            &[beautify_core::model::BatterySlotKind::Overall]
        } else {
            raw_slots
        };
        for (i, &slot_kind) in display_slots.iter().take(3).enumerate() {
            let Some(cell) = ap.meters[i] else {
                continue;
            };
            canvas.fill_rounded(cell, card_r, palette.control);
            canvas.stroke_rounded(cell, card_r, palette.control_border, 1.0);
            let pod = if snap.is_active() {
                snap.slot_state(slot_kind)
            } else {
                Default::default()
            };
            let lbl_text = match slot_kind {
                beautify_core::model::BatterySlotKind::Left => "左耳",
                beautify_core::model::BatterySlotKind::Right => "右耳",
                beautify_core::model::BatterySlotKind::Case => "充电盒",
                beautify_core::model::BatterySlotKind::Overall => {
                    if snap.is_active() && snap.model.is_over_ear() {
                        snap.model.short_name()
                    } else {
                        "整机电量"
                    }
                }
            };
            let lbl_r = Rect::new(
                cell.left + metrics.px(10.0),
                cell.top + metrics.px(5.0),
                cell.right - metrics.px(10.0),
                cell.top + metrics.px(20.0),
            );
            let val_r = Rect::new(
                cell.left + metrics.px(10.0),
                lbl_r.bottom + metrics.px(1.0),
                cell.right - metrics.px(10.0),
                cell.bottom - metrics.px(12.0),
            );
            self.text_in(canvas, lbl_r, lbl_text, &sub_fmt, palette.text_dim);

            let val_color = if pod.charging {
                rgba(0x2E, 0xCC, 0x71, 1.0)
            } else if pod.battery.is_some_and(|p| p <= 20) {
                palette.danger
            } else {
                palette.text
            };
            let val_str = pod
                .battery
                .map(|p| {
                    if pod.charging {
                        format!("{p}% ⚡")
                    } else {
                        format!("{p}%")
                    }
                })
                .unwrap_or_else(|| "--".to_string());
            self.text_in(canvas, val_r, &val_str, &metric_val_fmt, val_color);

            let bar_track = Rect::new(
                cell.left + metrics.px(10.0),
                cell.bottom - metrics.px(9.0),
                cell.right - metrics.px(10.0),
                cell.bottom - metrics.px(4.0),
            );
            canvas.fill_rounded(
                bar_track,
                bar_track.height() * 0.5,
                palette.text.with_alpha(0.12),
            );
            if let Some(pct) = pod.battery {
                let fw =
                    (bar_track.width() * (pct.min(100) as f32 / 100.0)).max(bar_track.height());
                let fill = Rect::new(
                    bar_track.left,
                    bar_track.top,
                    (bar_track.left + fw).min(bar_track.right),
                    bar_track.bottom,
                );
                canvas.fill_rounded(fill, bar_track.height() * 0.5, val_color);
            }
        }

        // 3. Quick Toggles Card
        canvas.fill_rounded(ap.toggles_card, card_r, palette.control);
        canvas.stroke_rounded(ap.toggles_card, card_r, palette.control_border, 1.0);
        let toggle_values = [view.lid_open_popup, view.auto_switch_audio];
        for (idx, (kind, label, row_rect, sw_rect)) in ap.toggle_rows.into_iter().enumerate() {
            let on = toggle_values[idx];
            let hovered = interaction.hover_airpods == Some(AirPodsControl::Toggle(kind));
            if hovered {
                canvas.fill_rounded(row_rect, metrics.px(6.0), palette.hover);
            }
            let lbl_rect = Rect::new(
                row_rect.left + metrics.px(4.0),
                row_rect.top,
                sw_rect.left - metrics.px(8.0),
                row_rect.bottom,
            );
            self.text_in(canvas, lbl_rect, label, &sub_fmt, palette.text);
            let sw_r = sw_rect.height() * 0.5;
            let track_fill = if on {
                palette.accent
            } else {
                palette.text.with_alpha(0.18)
            };
            canvas.fill_rounded(sw_rect, sw_r, track_fill);
            let knob_d = sw_rect.height() - metrics.px(4.0);
            let kx = if on {
                sw_rect.right - metrics.px(2.0) - knob_d
            } else {
                sw_rect.left + metrics.px(2.0)
            };
            let knob = Rect::new(
                kx,
                sw_rect.center_y() - knob_d * 0.5,
                kx + knob_d,
                sw_rect.center_y() + knob_d * 0.5,
            );
            canvas.fill_rounded(
                knob,
                knob_d * 0.5,
                if on {
                    palette.on_accent
                } else {
                    palette.panel.with_alpha(0.95)
                },
            );
        }

        Ok(())
    }

    fn draw_airpods_footer_button(
        &self,
        canvas: &Canvas<'_>,
        ap: &crate::layout::AirPodsPanelLayout,
        metrics: &Metrics,
        palette: &Palette,
        interaction: &Interaction,
    ) -> Result<()> {
        let btn_fmt = self.text.format_aligned(
            metrics.meta_size(),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        let s_hover = interaction.hover_airpods == Some(AirPodsControl::OpenSettings);
        canvas.fill_rounded(
            ap.settings_btn,
            metrics.px(5.0),
            palette.accent.with_alpha(if s_hover { 0.22 } else { 0.12 }),
        );
        self.text_in(
            canvas,
            ap.settings_btn,
            "耳机设置",
            &btn_fmt,
            palette.accent,
        );
        Ok(())
    }

    /// The downsampled thumbnail for a stored image, loading it on first use.
    fn thumbnail(&mut self, path: &str, max_w: u32, max_h: u32) -> Option<ID2D1Bitmap> {
        if path.is_empty() {
            return None;
        }
        if let Some((_, _, _, bitmap)) = self
            .thumbnails
            .iter()
            .find(|(key, w, h, _)| key == path && *w == max_w && *h == max_h)
        {
            return Some(bitmap.clone());
        }
        let target = self.target.clone()?;
        let bytes = std::fs::read(path).ok()?;
        let bitmap = unsafe { scaled_bitmap_from_bytes(&target, &self.wic, &bytes, max_w, max_h) }?;
        if self.thumbnails.len() >= THUMBNAIL_CACHE {
            self.thumbnails.remove(0);
        }
        self.thumbnails
            .push((path.to_string(), max_w, max_h, bitmap.clone()));
        Some(bitmap)
    }

    /// Draw a bitmap into `rect`, clipped to a rounded `bounds`.
    fn draw_bitmap(
        &mut self,
        canvas: &Canvas<'_>,
        bitmap: &ID2D1Bitmap,
        rect: Rect,
        _bounds: Rect,
        radius: f32,
    ) -> Result<()> {
        canvas.fill_image_rounded(bitmap, rect, radius)
    }
}

/// A five-pointed star, as a closed polygon.
fn star_points(centre: (f32, f32), outer: f32, inner: f32) -> Vec<(f32, f32)> {
    let mut points = Vec::with_capacity(10);
    for step in 0..10 {
        // Start at the top and alternate outer and inner radii.
        let angle = -std::f32::consts::FRAC_PI_2 + step as f32 * std::f32::consts::PI / 5.0;
        let radius = if step % 2 == 0 { outer } else { inner };
        points.push((
            centre.0 + radius * angle.cos(),
            centre.1 + radius * angle.sin(),
        ));
    }
    points
}

/// A pushpin glyph, flattened from its source SVG path into straight runs.
///
/// Two contours in arm units around the glyph's centre: the outer edge, and
/// the inner one that hollows it into the outline look. The bounding box
/// spans 2.0 — 12 logical pixels at the usual arm — the ink the star and
/// the delete cross are measured to as well, so the three row buttons read
/// as one size. The needle points to the bottom left, the way a pin leans
/// when it is stuck into the page.
#[allow(clippy::approx_constant)]
const PIN_OUTER: [(f32, f32); 88] = [
    (0.9742, -0.3184),
    (0.3188, -0.9729),
    (0.3097, -0.9808),
    (0.2999, -0.9873),
    (0.2895, -0.9923),
    (0.2787, -0.9958),
    (0.2676, -0.998),
    (0.2563, -0.9987),
    (0.245, -0.998),
    (0.2338, -0.9958),
    (0.223, -0.9923),
    (0.2126, -0.9873),
    (0.2029, -0.9808),
    (0.1939, -0.9729),
    (-0.2346, -0.5448),
    (-0.2509, -0.5465),
    (-0.2672, -0.5478),
    (-0.2835, -0.5489),
    (-0.2998, -0.5496),
    (-0.3162, -0.55),
    (-0.3325, -0.5501),
    (-0.4297, -0.5448),
    (-0.5259, -0.5288),
    (-0.6202, -0.5022),
    (-0.7116, -0.4649),
    (-0.7992, -0.4169),
    (-0.8818, -0.3582),
    (-0.8992, -0.3398),
    (-0.9102, -0.318),
    (-0.9148, -0.2943),
    (-0.9128, -0.2703),
    (-0.9043, -0.2474),
    (-0.8891, -0.227),
    (-0.4058, 0.2555),
    (-0.9788, 0.8275),
    (-0.9821, 0.8311),
    (-0.9849, 0.8351),
    (-0.9872, 0.8394),
    (-0.989, 0.8439),
    (-0.9903, 0.8486),
    (-0.9911, 0.8535),
    (-1.0, 0.9524),
    (-0.9994, 0.9645),
    (-0.9956, 0.9755),
    (-0.989, 0.9849),
    (-0.9802, 0.9922),
    (-0.9696, 0.997),
    (-0.9578, 0.9987),
    (-0.9571, 0.9987),
    (-0.9564, 0.9986),
    (-0.9558, 0.9986),
    (-0.9551, 0.9986),
    (-0.9544, 0.9985),
    (-0.9537, 0.9984),
    (-0.8548, 0.9895),
    (-0.85, 0.9888),
    (-0.8452, 0.9875),
    (-0.8407, 0.9857),
    (-0.8365, 0.9833),
    (-0.8325, 0.9805),
    (-0.8288, 0.9772),
    (-0.2559, 0.405),
    (0.2274, 0.8875),
    (0.2365, 0.8954),
    (0.2462, 0.9019),
    (0.2566, 0.9069),
    (0.2674, 0.9105),
    (0.2785, 0.9126),
    (0.2898, 0.9133),
    (0.3027, 0.9124),
    (0.3153, 0.9096),
    (0.3274, 0.905),
    (0.3388, 0.8986),
    (0.3494, 0.8903),
    (0.3588, 0.8803),
    (0.4264, 0.7833),
    (0.4794, 0.6799),
    (0.5178, 0.5718),
    (0.5416, 0.4603),
    (0.5508, 0.3472),
    (0.5454, 0.2338),
    (0.9739, -0.194),
    (0.9884, -0.2127),
    (0.9971, -0.2338),
    (1.0, -0.2561),
    (0.9971, -0.2784),
    (0.9885, -0.2996),
    (0.9742, -0.3184),
];

const PIN_HOLE: [(f32, f32); 38] = [
    (0.4102, 0.099),
    (0.345, 0.1641),
    (0.3552, 0.2555),
    (0.3587, 0.3002),
    (0.3594, 0.3447),
    (0.3572, 0.389),
    (0.3521, 0.4331),
    (0.3442, 0.4769),
    (0.3335, 0.5202),
    (0.3258, 0.5453),
    (0.3173, 0.5699),
    (0.3079, 0.5941),
    (0.2976, 0.6179),
    (0.2865, 0.6413),
    (0.2744, 0.6642),
    (-0.6651, -0.274),
    (-0.6478, -0.2832),
    (-0.6303, -0.2919),
    (-0.6126, -0.3001),
    (-0.5946, -0.3077),
    (-0.5763, -0.3149),
    (-0.5578, -0.3216),
    (-0.5213, -0.333),
    (-0.4844, -0.3424),
    (-0.447, -0.3496),
    (-0.4091, -0.3548),
    (-0.371, -0.3579),
    (-0.3325, -0.3589),
    (-0.3197, -0.3588),
    (-0.3069, -0.3585),
    (-0.2941, -0.3579),
    (-0.2812, -0.3571),
    (-0.2684, -0.356),
    (-0.2556, -0.3546),
    (-0.1642, -0.3445),
    (0.2566, -0.7648),
    (0.7658, -0.2562),
    (0.4102, 0.099),
];

fn draw_flyout_airpods_icon(canvas: &Canvas<'_>, bounds: Rect, color: Rgba, model: AirPodsModel) {
    let side = bounds.width().min(bounds.height()) * 0.88;
    let cx = bounds.center_x();
    let cy = bounds.center_y();
    if model.is_over_ear() {
        let arch = Rect::new(
            cx - side * 0.36,
            cy - side * 0.40,
            cx + side * 0.36,
            cy + side * 0.16,
        );
        canvas.stroke_rounded(arch, side * 0.34, color, (side * 0.12).max(1.4));
        let cw = side * 0.22;
        let ch = side * 0.42;
        canvas.fill_rounded(
            Rect::new(
                cx - side * 0.44,
                cy - side * 0.04,
                cx - side * 0.44 + cw,
                cy - side * 0.04 + ch,
            ),
            cw * 0.46,
            color,
        );
        canvas.fill_rounded(
            Rect::new(
                cx + side * 0.44 - cw,
                cy - side * 0.04,
                cx + side * 0.44,
                cy - side * 0.04 + ch,
            ),
            cw * 0.46,
            color,
        );
    } else {
        let hw = side * 0.34;
        let hh = side * 0.31;
        let sw = (side * 0.14).max(1.6);
        let sh = side * 0.46;
        let gap = side * 0.08;
        let lh = Rect::new(
            cx - gap * 0.5 - hw,
            cy - side * 0.35,
            cx - gap * 0.5,
            cy - side * 0.35 + hh,
        );
        let ls = Rect::new(
            lh.right - sw,
            lh.top + hh * 0.5,
            lh.right,
            (lh.top + hh * 0.5 + sh).min(cy + side * 0.44),
        );
        let rh = Rect::new(
            cx + gap * 0.5,
            cy - side * 0.35,
            cx + gap * 0.5 + hw,
            cy - side * 0.35 + hh,
        );
        let rs = Rect::new(
            rh.left,
            rh.top + hh * 0.5,
            rh.left + sw,
            (rh.top + hh * 0.5 + sh).min(cy + side * 0.44),
        );
        canvas.fill_rounded(lh, hh * 0.46, color);
        canvas.fill_rounded(ls, sw * 0.48, color);
        canvas.fill_rounded(rh, hh * 0.46, color);
        canvas.fill_rounded(rs, sw * 0.48, color);
    }
}

/// The four corners of a thin bar through `centre`, tilted by `tilt`.
fn bar_points(centre: (f32, f32), arm: f32, thickness: f32, tilt: f32) -> [(f32, f32); 4] {
    let half = thickness * 0.5;
    let (ax, ay) = (1.0, tilt);
    let length = (ax * ax + ay * ay).sqrt();
    let (ux, uy) = (ax / length * arm, ay / length * arm);
    let (px, py) = (-ay / length * half, ax / length * half);
    [
        (centre.0 - ux + px, centre.1 - uy + py),
        (centre.0 + ux + px, centre.1 + uy + py),
        (centre.0 + ux - px, centre.1 + uy - py),
        (centre.0 - ux - px, centre.1 - uy - py),
    ]
}

pub(crate) fn fit_thumbnail_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return (0, 0);
    }
    if src_w <= max_w && src_h <= max_h {
        return (src_w, src_h);
    }
    let scale = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
    let w = (src_w as f64 * scale).round().max(1.0) as u32;
    let h = (src_h as f64 * scale).round().max(1.0) as u32;
    (w.min(max_w), h.min(max_h))
}

unsafe fn scaled_bitmap_from_bytes(
    target: &windows::Win32::Graphics::Direct2D::ID2D1RenderTarget,
    wic: &IWICImagingFactory,
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
) -> Option<ID2D1Bitmap> {
    let stream = unsafe { wic.CreateStream() }.ok()?;
    unsafe { stream.InitializeFromMemory(bytes) }.ok()?;
    let decoder = unsafe {
        wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;
    let mut src_w = 0u32;
    let mut src_h = 0u32;
    unsafe { frame.GetSize(&mut src_w, &mut src_h) }.ok()?;
    let (dst_w, dst_h) = fit_thumbnail_size(src_w, src_h, max_w, max_h);
    if dst_w == 0 || dst_h == 0 {
        return None;
    }

    let converter = unsafe { wic.CreateFormatConverter() }.ok()?;
    if dst_w < src_w || dst_h < src_h {
        let scaler = unsafe { wic.CreateBitmapScaler() }.ok()?;
        unsafe { scaler.Initialize(&frame, dst_w, dst_h, WICBitmapInterpolationModeFant) }.ok()?;
        unsafe {
            converter.Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .ok()?;
    } else {
        unsafe {
            converter.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .ok()?;
    }
    unsafe { target.CreateBitmapFromWicBitmap(&converter, None) }.ok()
}

/// Fit a `source` size inside `box`, keeping its aspect ratio.
fn fit_into(source: (f32, f32), container: Rect) -> Rect {
    if source.0 <= 0.0 || source.1 <= 0.0 {
        return container;
    }
    let scale = (container.width() / source.0).min(container.height() / source.1);
    let (width, height) = (source.0 * scale, source.1 * scale);
    let left = container.left + (container.width() - width) * 0.5;
    let top = container.top + (container.height() - height) * 0.5;
    Rect::new(left, top, left + width, top + height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_image_is_letterboxed_rather_than_squashed() {
        let box_rect = Rect::new(0.0, 0.0, 40.0, 40.0);
        let fitted = fit_into((400.0, 200.0), box_rect);
        assert!((fitted.width() - 40.0).abs() < 0.01);
        assert!(
            (fitted.height() - 20.0).abs() < 0.01,
            "the aspect ratio is kept"
        );
        assert!(
            (fitted.center_y() - box_rect.center_y()).abs() < 0.01,
            "centred"
        );
        // A tall image fills the height instead.
        let tall = fit_into((100.0, 400.0), box_rect);
        assert!((tall.height() - 40.0).abs() < 0.01);
        assert!((tall.width() - 10.0).abs() < 0.01);
    }

    #[test]
    fn a_star_has_ten_corners_alternating_radius() {
        let points = star_points((0.0, 0.0), 10.0, 4.0);
        assert_eq!(points.len(), 10);
        let radius = |(x, y): (f32, f32)| (x * x + y * y).sqrt();
        for (index, point) in points.iter().enumerate() {
            let expected = if index % 2 == 0 { 10.0 } else { 4.0 };
            assert!((radius(*point) - expected).abs() < 0.01);
        }
        // The first point is straight up.
        assert!((points[0].0).abs() < 0.01);
        assert!(points[0].1 < 0.0);
    }

    #[test]
    fn a_bar_is_as_thick_as_it_is_asked_to_be() {
        let points = bar_points((0.0, 0.0), 10.0, 2.0, 0.0);
        let width = points.iter().map(|p| p.0).fold(f32::MIN, f32::max)
            - points.iter().map(|p| p.0).fold(f32::MAX, f32::min);
        let height = points.iter().map(|p| p.1).fold(f32::MIN, f32::max)
            - points.iter().map(|p| p.1).fold(f32::MAX, f32::min);
        assert!((width - 20.0).abs() < 0.01, "armed ±10");
        assert!((height - 2.0).abs() < 0.01, "thickness");
    }

    #[test]
    fn thumbnail_scale_preserves_aspect_ratio_and_never_upscales() {
        assert_eq!(fit_thumbnail_size(3840, 2160, 160, 90), (160, 90));
        assert_eq!(fit_thumbnail_size(100, 50, 160, 90), (100, 50));
        assert_eq!(fit_thumbnail_size(400, 800, 160, 90), (45, 90));
        assert_eq!(fit_thumbnail_size(0, 100, 160, 90), (0, 0));
    }

    #[test]
    fn software_hwnd_render_target_attaches_without_loading_gpu_driver() {
        use windows::core::w;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        };

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("wb-test-flyout"),
                WS_POPUP,
                0,
                0,
                320,
                240,
                None,
                None,
                None,
                None,
            )
            .expect("create hidden test hwnd");

            let mut painter = Painter::new().expect("painter init");
            painter
                .attach(hwnd, 320, 240)
                .expect("software premultiplied HwndRenderTarget must attach");
            painter.detach();
            let _ = DestroyWindow(hwnd);

            assert!(
                GetModuleHandleW(w!("nvwgf2umx.dll")).is_err(),
                "software HwndRenderTarget should not load NVIDIA D3D11 driver"
            );
            assert!(
                GetModuleHandleW(w!("nvgpucomp64.dll")).is_err(),
                "software HwndRenderTarget should not load NVIDIA shader compiler"
            );
        }
    }
}
