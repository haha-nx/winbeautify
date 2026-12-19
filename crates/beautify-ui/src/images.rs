//! Album art decoding.
//!
//! The media module hands the snapshot a `data:image/...;base64,...` URL
//! because that is what the webview renderer needs. Decoding it here — base64,
//! then WIC — keeps both renderers fed from one model type.
//!
//! Decoding only happens when the track changes, so the cost is one image
//! decode per song rather than anything per-frame.

use std::sync::Arc;
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap, ID2D1RenderTarget};
use windows::Win32::Graphics::Imaging::{
    IWICImagingFactory, CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};

/// Maximum physical side length decoded for cached album artwork.
///
/// Covers render at 18–48 design px (up to ~173 px even at 180% island scale
/// and 200% DPI), so capping decoded bitmaps at 256 px keeps crisp quality
/// while preventing multi-megapixel art from occupying tens of megabytes of
/// uncompressed PBGRA memory.
const ARTWORK_MAX_SIDE: u32 = 256;

/// Split a `data:` URL into its MIME type and payload.
///
/// Splits on the `;base64,` marker rather than the first comma: a media app is
/// free to report a content type that contains commas, and splitting on the
/// first one would put the rest of the type into the payload.
pub fn split_data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(";base64,")?;
    let mime = meta
        .split([',', ';'])
        .map(str::trim)
        .find(|part| part.starts_with("image/"))
        .unwrap_or("image/png");
    (!payload.is_empty()).then_some((mime, payload))
}

/// Decode a data URL to raw bytes, whichever image format it wraps.
pub fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let (_, payload) = split_data_url(url)?;
    beautify_core::model::base64::decode(payload)
}

/// Build a Direct2D bitmap from encoded image bytes.
///
/// # Safety
///
/// The WIC factory must have been created on a COM-initialised thread, and the
/// render target must outlive the returned bitmap.
pub unsafe fn bitmap_from_bytes(
    target: &ID2D1RenderTarget,
    wic: &IWICImagingFactory,
    bytes: &[u8],
) -> Option<ID2D1Bitmap> {
    unsafe { bitmap_from_bytes_max_side(target, wic, bytes, 0) }
}

/// Build a Direct2D bitmap from encoded image bytes, proportionally downscaling
/// via WIC when either dimension exceeds `max_side` (`0` keeps native size).
///
/// # Safety
///
/// Same preconditions as [`bitmap_from_bytes`].
pub unsafe fn bitmap_from_bytes_max_side(
    target: &ID2D1RenderTarget,
    wic: &IWICImagingFactory,
    bytes: &[u8],
    max_side: u32,
) -> Option<ID2D1Bitmap> {
    let stream = unsafe { wic.CreateStream() }.ok()?;
    unsafe { stream.InitializeFromMemory(bytes) }.ok()?;
    let decoder = unsafe {
        wic.CreateDecoderFromStream(
            &stream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;

    // Album art arrives as PNG, JPEG or occasionally BMP; normalising through a
    // format converter means the rest of the renderer only ever sees one
    // layout (premultiplied BGRA), which is also what the surface wants.
    let converter = unsafe { wic.CreateFormatConverter() }.ok()?;
    let mut src_w = 0u32;
    let mut src_h = 0u32;
    let need_scale = max_side > 0
        && unsafe { frame.GetSize(&mut src_w, &mut src_h) }.is_ok()
        && (src_w > max_side || src_h > max_side)
        && src_w > 0
        && src_h > 0;
    if need_scale {
        let ratio = (max_side as f64 / src_w as f64).min(max_side as f64 / src_h as f64);
        let dst_w = ((src_w as f64 * ratio).round() as u32).clamp(1, max_side);
        let dst_h = ((src_h as f64 * ratio).round() as u32).clamp(1, max_side);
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

pub type ImageCache = ArtworkCache;

/// Keeps the decoded bitmap for the track it belongs to.
///
/// Uses `Arc::ptr_eq` fast-path on unchanged artwork bytes, falling back to
/// byte-slice comparison only when a fresh `Arc` allocation arrives.
pub struct ArtworkCache {
    cached: Option<Arc<[u8]>>,
    generation: u64,
    bitmap: Option<ID2D1Bitmap>,
}

impl Default for ArtworkCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtworkCache {
    pub fn new() -> Self {
        Self {
            cached: None,
            generation: u64::MAX,
            bitmap: None,
        }
    }

    fn matches(&self, generation: u64, bytes: Option<&Arc<[u8]>>) -> bool {
        if self.generation != generation {
            return false;
        }
        match (self.cached.as_ref(), bytes) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref(),
            _ => false,
        }
    }

    /// The bitmap for `bytes`, decoding only when generation or content changed.
    pub fn get(
        &mut self,
        target: &ID2D1RenderTarget,
        wic: &IWICImagingFactory,
        generation: u64,
        bytes: Option<&Arc<[u8]>>,
    ) -> Option<&ID2D1Bitmap> {
        if !self.matches(generation, bytes) {
            self.cached = bytes.cloned();
            self.generation = generation;
            self.bitmap = bytes.and_then(|raw| unsafe {
                bitmap_from_bytes_max_side(target, wic, raw, ARTWORK_MAX_SIDE)
            });
            if self.bitmap.is_none() && bytes.is_some_and(|b| !b.is_empty()) {
                tracing::debug!("album art could not be decoded; using the fallback tile");
            }
        }
        self.bitmap.as_ref()
    }

    pub fn clear(&mut self) {
        self.cached = None;
        self.generation = u64::MAX;
        self.bitmap = None;
    }
}

/// Create the shared WIC factory.
pub fn create_wic_factory() -> windows::core::Result<IWICImagingFactory> {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_png_data_url() {
        let (mime, payload) = split_data_url("data:image/png;base64,AAAA").unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(payload, "AAAA");
    }

    #[test]
    fn splits_a_jpeg_data_url() {
        let (mime, _) = split_data_url("data:image/jpeg;base64,AAAA").unwrap();
        assert_eq!(mime, "image/jpeg");
    }

    #[test]
    fn rejects_urls_that_are_not_base64_data() {
        assert!(split_data_url("https://example.com/a.png").is_none());
        assert!(split_data_url("data:image/png,raw").is_none());
        assert!(split_data_url("data:image/png;base64,").is_none());
    }

    #[test]
    fn a_content_type_containing_commas_still_parses() {
        // QQ Music reports "image/jpeg,image/jpe,image/jpg"; splitting on the
        // first comma used to swallow the payload.
        let (mime, payload) =
            split_data_url("data:image/jpeg,image/jpe;base64,AAAA").unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(payload, "AAAA");
    }

    #[test]
    fn an_unusable_content_type_falls_back_to_png() {
        let (mime, _) = split_data_url("data:application/octet-stream;base64,AAAA").unwrap();
        assert_eq!(mime, "image/png");
    }

    #[test]
    fn decodes_the_payload() {
        let png = beautify_core::model::base64::encode(b"hello");
        let url = format!("data:image/png;base64,{png}");
        assert_eq!(decode_data_url(&url).unwrap(), b"hello");
    }

    #[test]
    fn a_cached_bitmap_is_dropped_when_the_track_changes() {
        let mut cache = ArtworkCache::new();
        let art: Arc<[u8]> = Arc::from(vec![1u8, 2, 3, 4]);
        cache.cached = Some(Arc::clone(&art));
        cache.generation = 1;
        assert!(cache.matches(1, Some(&art)));
        assert!(!cache.matches(2, Some(&art)));
        let same_content: Arc<[u8]> = Arc::from(vec![1u8, 2, 3, 4]);
        assert!(cache.matches(1, Some(&same_content)));
        cache.clear();
        assert_eq!(cache.generation, u64::MAX);
        assert!(cache.cached.is_none());
    }
}
