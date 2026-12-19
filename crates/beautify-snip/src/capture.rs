//! Grabbing pixels off the screen, and the pixel shuffling around it.
//!
//! A screen DC has no alpha channel — every pixel comes back opaque — so the
//! captured buffer is BGRA with `a = 0`. Anything presenting it through a layered
//! window has to fix that up, which is what [`opaque`] and [`dim`] are for.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    SRCCOPY,
};

/// A rectangle of pixels, top-down, BGRA.
#[derive(Clone)]
pub struct Shot {
    pub width: i32,
    pub height: i32,
    pub bgra: Vec<u8>,
}

impl Shot {
    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    /// A rectangle `(x, y, w, h)` inside this shot, clamped to its bounds.
    ///
    /// Clamping rather than refusing: a selection dragged past the edge of the
    /// screen is a normal thing to do, and the user means "as far as it goes".
    pub fn crop(&self, x: i32, y: i32, width: i32, height: i32) -> Option<Shot> {
        let left = x.clamp(0, self.width);
        let top = y.clamp(0, self.height);
        let right = (x + width).clamp(left, self.width);
        let bottom = (y + height).clamp(top, self.height);
        let (w, h) = (right - left, bottom - top);
        if w <= 0 || h <= 0 {
            return None;
        }

        let stride = self.stride();
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        for row in 0..h as usize {
            let src = (top as usize + row) * stride + left as usize * 4;
            let dst = row * w as usize * 4;
            bgra[dst..dst + w as usize * 4].copy_from_slice(&self.bgra[src..src + w as usize * 4]);
        }
        Some(Shot {
            width: w,
            height: h,
            bgra,
        })
    }

    /// Force every pixel opaque.
    pub fn opaque(&mut self) {
        for pixel in self.bgra.chunks_exact_mut(4) {
            pixel[3] = 0xFF;
        }
    }

    /// Premultiplied `(colour * factor, alpha = factor)`, for dimming.
    ///
    /// Premultiplied because that is what `UpdateLayeredWindow` expects: writing
    /// a straight colour with a low alpha produces a bright halo instead of a
    /// darker pixel.
    pub fn dim(&self, factor: f32) -> Shot {
        let factor = factor.clamp(0.0, 1.0);
        let alpha = (factor * 255.0).round() as u32;
        let mut bgra = self.bgra.clone();
        for pixel in bgra.chunks_exact_mut(4) {
            for channel in &mut pixel[..3] {
                *channel = ((*channel as u32 * alpha) / 255) as u8;
            }
            pixel[3] = alpha as u8;
        }
        Shot {
            width: self.width,
            height: self.height,
            bgra,
        }
    }

    /// Copy `patch` into this shot at `(x, y)`, replacing what is there.
    ///
    /// Used to punch the selection out of the dimmed overlay: the patch is the
    /// snapshot of the same region at full brightness.
    pub fn blit(&mut self, patch: &Shot, x: i32, y: i32) {
        let stride = self.stride();
        for row in 0..patch.height {
            let dst_y = y + row;
            if dst_y < 0 || dst_y >= self.height {
                continue;
            }
            let dst = dst_y as usize * stride + x.max(0) as usize * 4;
            let src = row as usize * patch.stride();
            let width = patch.width as usize * 4;
            if dst + width > self.bgra.len() || src + width > patch.bgra.len() {
                continue;
            }
            self.bgra[dst..dst + width].copy_from_slice(&patch.bgra[src..src + width]);
        }
    }

    /// Nearest-neighbour scale into `bits`, a top-down BGRA buffer `width`
    /// pixels across and `height` rows tall.
    ///
    /// Written by hand rather than through `StretchDIBits`, for the reason
    /// recorded at `overlay::copy_rows`: measured on this machine, GDI's scaler
    /// reads a source DIB as large as a screen capture from the wrong
    /// scanlines. A pinned image is exactly that — a whole capture stretched to
    /// whatever zoom the wheel has reached — so it takes the same route, and
    /// this one is testable without a desktop.
    ///
    /// Nearest rather than a filter: the source is pixel art as often as it is a
    /// photograph, and a pixel that is a copy of its neighbour is what the user
    /// expects when they zoom into a screenshot to read small text.
    ///
    /// Integer arithmetic spreads the samples evenly over the source: a float
    /// factor would let rounding drift the last rows off the bottom of the
    /// image. A buffer too small for the request is left untouched rather than
    /// panicking — this runs inside a window procedure, where a panic cannot
    /// unwind.
    pub fn scale_into(&self, width: i32, height: i32, bits: &mut [u8]) {
        let (width, height) = (width.max(1), height.max(1));
        let stride = self.stride();
        let (source_width, source_height) = (self.width as usize, self.height as usize);
        if source_width == 0
            || source_height == 0
            || self.bgra.len() < stride * source_height
            || bits.len() < width as usize * 4 * height as usize
        {
            return;
        }

        let target_stride = width as usize * 4;
        for row in 0..height as usize {
            // Clamped, so a slight downscale cannot read past the last row.
            let source_row = (row * source_height / height as usize).min(source_height - 1);
            let source_base = source_row * stride;
            let target_base = row * target_stride;
            for column in 0..width as usize {
                let source_column = (column * source_width / width as usize).min(source_width - 1);
                let from = source_base + source_column * 4;
                let to = target_base + column * 4;
                bits[to..to + 4].copy_from_slice(&self.bgra[from..from + 4]);
            }
        }
    }

    /// Nearest-neighbour scale by a factor, as a new image.
    ///
    /// The allocating form of [`Shot::scale_into`], for callers that want the
    /// scaled pixels to keep rather than a buffer to fill.
    pub fn scaled(&self, factor: f32) -> Shot {
        let factor = factor.max(0.05);
        let width = ((self.width as f32 * factor).round() as i32).max(1);
        let height = ((self.height as f32 * factor).round() as i32).max(1);
        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        self.scale_into(width, height, &mut bgra);
        Shot {
            width,
            height,
            bgra,
        }
    }

    /// Encode as a BMP: a `BITMAPFILEHEADER` in front of a `CF_DIB`.
    ///
    /// Built on top of [`beautify_clipboard::dib`] rather than duplicating the
    /// header layout, and top-down (negative height) to match how the pixels are
    /// already stored, so nothing has to be flipped.
    pub fn to_bmp(&self) -> Option<Vec<u8>> {
        let mut dib = Vec::with_capacity(40 + self.bgra.len());
        let header = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: self.width,
            biHeight: -self.height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: self.bgra.len() as u32,
            ..Default::default()
        };
        dib.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                &header as *const BITMAPINFOHEADER as *const u8,
                std::mem::size_of::<BITMAPINFOHEADER>(),
            )
        });
        dib.extend_from_slice(&self.bgra);
        beautify_clipboard::dib::dib_to_bmp(&dib).map(|(bmp, _, _)| bmp)
    }

    /// Decode a `CF_DIB` payload — what the clipboard hands over.
    ///
    /// Shared with the pin feature: pinning the clipboard's image means turning
    /// that payload back into pixels, and doing it here keeps the 24-vs-32-bit
    /// and top-down-vs-bottom-up handling in one place.
    pub fn from_dib(dib: &[u8]) -> Option<Self> {
        use beautify_clipboard::dib::{parse_header, pixel_offset, BITMAPFILEHEADER_SIZE};
        let header = parse_header(dib)?;
        if header.width <= 0 {
            return None;
        }
        let width = header.width;
        let height = header.height.unsigned_abs() as i32;
        if height == 0 {
            return None;
        }
        let top_down = header.height < 0;
        // `pixel_offset` speaks in .bmp-file terms, where a 14-byte file header
        // sits in front of the DIB.
        let start = pixel_offset(&header).checked_sub(BITMAPFILEHEADER_SIZE)?;

        let source_stride = match header.bit_count {
            32 => width as usize * 4,
            // Rows are padded to four bytes.
            24 => (width as usize * 3 + 3) & !3,
            _ => {
                tracing::debug!(bits = header.bit_count, "unsupported clipboard image depth");
                return None;
            }
        };
        if start + source_stride * height as usize > dib.len() {
            return None;
        }

        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        for row in 0..height as usize {
            // A bottom-up bitmap stores its last row first.
            let source_row = if top_down {
                row
            } else {
                height as usize - 1 - row
            };
            let source = start + source_row * source_stride;
            let destination = row * width as usize * 4;
            match header.bit_count {
                32 => bgra[destination..destination + width as usize * 4]
                    .copy_from_slice(&dib[source..source + width as usize * 4]),
                _ => {
                    for column in 0..width as usize {
                        let pixel = source + column * 3;
                        let out = destination + column * 4;
                        bgra[out] = dib[pixel];
                        bgra[out + 1] = dib[pixel + 1];
                        bgra[out + 2] = dib[pixel + 2];
                        bgra[out + 3] = 0xFF;
                    }
                }
            }
        }

        // A 32-bit `BI_RGB` DIB carries an alpha channel that most producers
        // leave at zero — a screen capture does — so an all-transparent image is
        // read as opaque rather than as nothing at all.
        if header.bit_count == 32 && bgra.chunks_exact(4).all(|pixel| pixel[3] == 0) {
            for pixel in bgra.chunks_exact_mut(4) {
                pixel[3] = 0xFF;
            }
        }

        Some(Self {
            width,
            height,
            bgra,
        })
    }

    /// A cheap content fingerprint, for matching a pinned image against a
    /// clipboard entry without keeping the pixels around.
    ///
    /// FNV-1a over the size and every fourth byte: enough to tell two different
    /// screenshots apart, and it does not have to survive an adversary.
    pub fn fingerprint(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut mix = |byte: u8| {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        };
        for byte in self
            .width
            .to_le_bytes()
            .iter()
            .chain(self.height.to_le_bytes().iter())
        {
            mix(*byte);
        }
        for byte in self.bgra.iter().step_by(4) {
            mix(*byte);
        }
        hash
    }

    /// Encode as a `CF_DIB` payload ready for the clipboard.
    ///
    /// Bottom-up (positive `biHeight`), unlike [`Self::to_bmp`]: `CF_DIB` is a
    /// Win32 interchange format and plenty of consumers still assume the
    /// original bottom-up layout. The rows are written in reverse rather than
    /// flipping the buffer, so the stored shot is untouched.
    pub fn to_dib(&self) -> Vec<u8> {
        let header = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: self.width,
            biHeight: self.height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: self.bgra.len() as u32,
            ..Default::default()
        };
        let mut dib = Vec::with_capacity(40 + self.bgra.len());
        dib.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                &header as *const BITMAPINFOHEADER as *const u8,
                std::mem::size_of::<BITMAPINFOHEADER>(),
            )
        });
        let stride = self.stride();
        for row in (0..self.height as usize).rev() {
            dib.extend_from_slice(&self.bgra[row * stride..(row + 1) * stride]);
        }
        dib
    }
}

/// Grab a rectangle of the screen.
///
/// `x`/`y` are in virtual-screen coordinates, so a secondary monitor at a
/// negative origin works. `None` when the DC could not be acquired or the
/// rectangle is empty.
pub fn grab(x: i32, y: i32, width: i32, height: i32) -> Option<Shot> {
    if width <= 0 || height <= 0 {
        return None;
    }

    unsafe {
        let screen: HDC = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let memory = CreateCompatibleDC(Some(screen));
        if memory.is_invalid() {
            ReleaseDC(None, screen);
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Negative height for a top-down DIB, matching the layered
                // window buffers this ends up in.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bitmap: HBITMAP =
            match CreateDIBSection(Some(memory), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) if !bits.is_null() => bitmap,
                _ => {
                    let _ = DeleteDC(memory);
                    ReleaseDC(None, screen);
                    return None;
                }
            };
        let previous: HGDIOBJ = SelectObject(memory, bitmap.into());

        // `CAPTUREBLT` is deliberately not set: it would pull in layered windows
        // (our own widget bar and pins) drawn on top of whatever is being
        // captured.
        let copied = BitBlt(memory, 0, 0, width, height, Some(screen), x, y, SRCCOPY).is_ok();

        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        if copied {
            std::ptr::copy_nonoverlapping(bits as *const u8, bgra.as_mut_ptr(), bgra.len());
        }

        SelectObject(memory, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);

        if !copied {
            return None;
        }
        Some(Shot {
            width,
            height,
            bgra,
        })
    }
}

/// The rectangle of the monitor containing a point, in virtual-screen
/// coordinates.
///
/// The hint and the magnifier are placed inside one monitor: centred across the
/// virtual desktop they land on the seam between two screens, which is what
/// "截图显示异常" looked like on a two-monitor desk.
pub fn monitor_rect_at(x: i32, y: i32) -> Option<RECT> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcMonitor)
}

/// The bounding box of every monitor, in virtual-screen coordinates.
pub fn virtual_screen() -> Option<Shot> {
    let rect = virtual_screen_rect()?;
    grab(
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    )
}

/// `(left, top, right, bottom)` of the whole desktop.
pub fn virtual_screen_rect() -> Option<RECT> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    let (left, top) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    let (width, height) = unsafe {
        (
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(width: i32, height: i32, fill: u8) -> Shot {
        Shot {
            width,
            height,
            bgra: vec![fill; width as usize * height as usize * 4],
        }
    }

    #[test]
    fn cropping_takes_the_requested_corner() {
        let mut source = shot(4, 3, 0);
        // Mark the pixel at (1, 1) so the crop can be checked.
        let stride = source.stride();
        source.bgra[stride + 4] = 0xAB;

        let cropped = source.crop(1, 1, 2, 2).unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(cropped.bgra[0], 0xAB, "top-left of the crop is (1,1)");
        assert_eq!(cropped.stride(), 8);
    }

    #[test]
    fn a_selection_dragged_off_screen_is_clamped() {
        let source = shot(4, 3, 7);
        let cropped = source.crop(-2, -1, 4, 4).unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 3));
        assert!(source.crop(4, 0, 5, 5).is_none(), "fully outside");
        assert!(source.crop(0, 0, 0, 5).is_none(), "empty");
    }

    #[test]
    fn dimming_is_premultiplied() {
        let source = shot(1, 1, 200);
        let dimmed = source.dim(0.5);
        // Colour and alpha both come down, so the composite is a darker pixel
        // rather than a bright ghost.
        assert_eq!(dimmed.bgra[3], 128);
        assert!(
            dimmed.bgra[0] <= 101 && dimmed.bgra[0] >= 99,
            "got {}",
            dimmed.bgra[0]
        );
    }

    #[test]
    fn scaling_doubles_and_keeps_the_corners() {
        let mut source = shot(2, 2, 0);
        let stride = source.stride();
        source.bgra[0] = 0x11; // (0,0)
        source.bgra[4] = 0x22; // (1,0)
        source.bgra[stride] = 0x33; // (0,1)

        let doubled = source.scaled(2.0);
        assert_eq!((doubled.width, doubled.height), (4, 4));
        let at = |x: usize, y: usize| doubled.bgra[y * doubled.stride() + x * 4];
        assert_eq!(at(0, 0), 0x11);
        assert_eq!(at(1, 1), 0x11, "nearest-neighbour repeats the source pixel");
        assert_eq!(at(2, 0), 0x22);
        assert_eq!(at(0, 2), 0x33);
    }

    #[test]
    fn scaling_never_produces_an_empty_image() {
        let scaled = shot(10, 10, 1).scaled(0.01);
        assert!(scaled.width >= 1 && scaled.height >= 1);
    }

    /// Every destination pixel of a scaled frame comes from the source pixel it
    /// is nearest to — the check for the pin's zoom, which used to ask GDI to do
    /// this and got scanlines from elsewhere in the capture.
    #[test]
    fn a_scaled_frame_samples_the_source_pixels_it_should() {
        // Each pixel carries its source column in blue and its row in green, so
        // the mapping can be read straight off the result.
        const W: i32 = 4;
        const H: i32 = 10;
        let mut source = Shot {
            width: W,
            height: H,
            bgra: vec![0; (W * H * 4) as usize],
        };
        for y in 0..H {
            for x in 0..W {
                let at = ((y * W + x) * 4) as usize;
                source.bgra[at] = x as u8;
                source.bgra[at + 1] = y as u8;
            }
        }

        // Zoomed in: the pixel under the pointer stays put and repeats.
        let mut up = vec![0u8; (8 * 20 * 4) as usize];
        source.scale_into(8, 20, &mut up);
        let at = |x: usize, y: usize| (up[(y * 8 + x) * 4], up[(y * 8 + x) * 4 + 1]);
        assert_eq!(at(0, 0), (0, 0));
        assert_eq!(
            at(1, 1),
            (0, 0),
            "nearest neighbour repeats the source pixel"
        );
        assert_eq!(at(2, 2), (1, 1));
        assert_eq!(
            at(7, 19),
            (3, 9),
            "the last destination pixel is the last source one"
        );

        // Zoomed out: the rows are spread evenly rather than drifting with a
        // float factor, which is what keeps the bottom of the picture at the
        // bottom of the window.
        let mut down = vec![0u8; (2 * 3 * 4) as usize];
        source.scale_into(2, 3, &mut down);
        let row = |y: usize| down[y * 2 * 4 + 1];
        assert_eq!((row(0), row(1), row(2)), (0, 3, 6));
    }

    #[test]
    fn scaling_into_a_buffer_that_is_too_small_does_nothing() {
        let source = shot(4, 4, 0xAA);
        let mut bits = vec![0u8; 16];
        source.scale_into(4, 4, &mut bits);
        assert!(
            bits.iter().all(|byte| *byte == 0),
            "not even a partial frame"
        );
    }

    #[test]
    fn opaque_fills_the_alpha_channel() {
        let mut source = shot(2, 2, 0);
        source.opaque();
        assert!(source.bgra.chunks_exact(4).all(|p| p[3] == 0xFF));
    }

    #[test]
    fn blitting_replaces_a_region() {
        let mut base = shot(4, 4, 10);
        let patch = shot(2, 2, 99);
        base.blit(&patch, 1, 1);

        let stride = base.stride();
        let at = |x: usize, y: usize| base.bgra[y * stride + x * 4];
        assert_eq!(at(0, 0), 10, "outside the patch");
        assert_eq!(at(1, 1), 99, "inside the patch");
        assert_eq!(at(2, 2), 99);
        assert_eq!(at(3, 3), 10);
    }

    #[test]
    fn the_bmp_header_describes_a_top_down_image() {
        let source = shot(3, 2, 0x40);
        let bmp = source.to_bmp().expect("a valid BMP");
        assert_eq!(&bmp[0..2], b"BM");
        // biHeight sits 8 bytes into the DIB header, which starts at offset 14.
        let height = i32::from_le_bytes(bmp[14 + 8..14 + 12].try_into().unwrap());
        assert_eq!(height, -2, "negative height means top-down");
        let width = i32::from_le_bytes(bmp[14 + 4..14 + 8].try_into().unwrap());
        assert_eq!(width, 3);
    }

    #[test]
    fn a_clipboard_dib_decodes_back_to_the_same_pixels() {
        // The round trip the pin feature depends on: what we write to the
        // clipboard has to come back as the image we took.
        let mut source = shot(3, 2, 0);
        source.bgra[0..4].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);
        source.bgra[4..8].copy_from_slice(&[0x44, 0x55, 0x66, 0xFF]);
        let back = Shot::from_dib(&source.to_dib()).expect("a decodable DIB");
        assert_eq!((back.width, back.height), (3, 2));
        assert_eq!(&back.bgra[0..4], &[0x11, 0x22, 0x33, 0xFF]);
        assert_eq!(&back.bgra[4..8], &[0x44, 0x55, 0x66, 0xFF]);
    }

    #[test]
    fn a_24_bit_dib_is_widened_to_bgra() {
        // Clipboard images from older applications are often 24-bit, with rows
        // padded to four bytes.
        let mut dib = Vec::new();
        let header = BITMAPINFOHEADER {
            biSize: 40,
            biWidth: 2,
            biHeight: 1,
            biPlanes: 1,
            biBitCount: 24,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        dib.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                &header as *const BITMAPINFOHEADER as *const u8,
                std::mem::size_of::<BITMAPINFOHEADER>(),
            )
        });
        // BGR plus two bytes of row padding.
        dib.extend_from_slice(&[1, 2, 3, 4, 5, 6, 0, 0]);

        let decoded = Shot::from_dib(&dib).expect("a decodable DIB");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(&decoded.bgra[0..4], &[1, 2, 3, 0xFF]);
        assert_eq!(&decoded.bgra[4..8], &[4, 5, 6, 0xFF]);
    }

    #[test]
    fn a_transparent_32_bit_dib_is_read_as_opaque() {
        // Screen captures arrive with alpha = 0 throughout; taken literally the
        // image would be invisible.
        let source = shot(2, 2, 0x40);
        let mut dib = source.to_dib();
        // Zero the alpha byte of every pixel.
        for pixel in dib[40..].chunks_exact_mut(4) {
            pixel[3] = 0;
        }
        let decoded = Shot::from_dib(&dib).expect("a decodable DIB");
        assert!(decoded.bgra.chunks_exact(4).all(|pixel| pixel[3] == 0xFF));
    }

    #[test]
    fn rubbish_is_refused_rather_than_guessed_at() {
        assert!(Shot::from_dib(&[]).is_none());
        assert!(Shot::from_dib(&[0u8; 40]).is_none(), "a zeroed header");
    }

    #[test]
    fn the_fingerprint_separates_different_images() {
        let a = shot(4, 4, 0x10);
        let b = shot(4, 4, 0x11);
        let c = shot(5, 4, 0x10);
        assert_eq!(a.fingerprint(), shot(4, 4, 0x10).fingerprint());
        assert_ne!(a.fingerprint(), b.fingerprint());
        assert_ne!(a.fingerprint(), c.fingerprint());
    }

    #[test]
    fn the_clipboard_dib_is_bottom_up() {
        let mut source = shot(2, 2, 0);
        let stride = source.stride();
        // Mark the top row and the bottom row differently.
        for byte in &mut source.bgra[0..stride] {
            *byte = 0x11;
        }
        for byte in &mut source.bgra[stride..2 * stride] {
            *byte = 0x22;
        }

        let dib = source.to_dib();
        let height = i32::from_le_bytes(dib[8..12].try_into().unwrap());
        assert_eq!(height, 2, "CF_DIB is stored bottom-up");
        assert_eq!(dib[40], 0x22, "the first row in the file is the bottom one");
        assert_eq!(dib[40 + stride], 0x11);
        // The header is the only thing in front of the pixels.
        assert_eq!(dib.len(), 40 + source.bgra.len());
    }

    /// Touches the real desktop. Excluded from the default run only because it
    /// needs an interactive session; it is safe and read-only.
    #[test]
    #[ignore = "requires an interactive desktop session"]
    fn the_desktop_can_be_captured() {
        let rect = virtual_screen_rect().expect("a virtual screen");
        let screen = grab(rect.left, rect.top, 320, 240).expect("a capture");
        assert_eq!((screen.width, screen.height), (320, 240));
        assert_eq!(screen.bgra.len(), 320 * 240 * 4);
        assert!(screen.to_bmp().is_some());
    }
}
