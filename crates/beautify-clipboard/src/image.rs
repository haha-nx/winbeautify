//! WIC PNG encoding and dual PNG/BMP decoding helpers for clipboard history.
//!
//! Clipboard images arrive from Windows as `CF_DIB`. Historically we saved
//! them as raw `.bmp` files, which can cost several megabytes per screenshot.
//! Encoding through Windows' built-in WIC PNG codec keeps history lossless at a
//! fraction of the disk footprint, while decoding handles both `.png` and
//! legacy `.bmp` files seamlessly.

use std::path::Path;
use windows::core::{Interface, HRESULT};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICBitmapFrameEncode, IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, GetHGlobalFromStream, IPropertyBag2,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IStream, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, STATFLAG_NONAME, STATSTG,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Initialises COM for the current thread when not already initialised and
/// uninitialises only if this guard performed the initialisation.
struct ComGuard(bool);

impl ComGuard {
    fn enter() -> Self {
        let hr: HRESULT = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn wic_factory() -> Option<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.ok()
}

fn encode_wic_source_to_png(
    wic: &IWICImagingFactory,
    source: &IWICBitmapSource,
) -> Option<Vec<u8>> {
    let (mut width, mut height) = (0u32, 0u32);
    unsafe { source.GetSize(&mut width, &mut height) }.ok()?;
    if width == 0 || height == 0 {
        return None;
    }

    let stream: IStream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }.ok()?;
    let encoder = unsafe { wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()) }.ok()?;
    unsafe { encoder.Initialize(&stream, WICBitmapEncoderNoCache) }.ok()?;

    let mut frame: Option<IWICBitmapFrameEncode> = None;
    unsafe { encoder.CreateNewFrame(&mut frame, std::ptr::null_mut()) }.ok()?;
    let frame = frame?;

    unsafe { frame.Initialize(None::<&IPropertyBag2>) }.ok()?;
    unsafe { frame.SetSize(width, height) }.ok()?;
    let mut format = GUID_WICPixelFormat32bppBGRA;
    unsafe { frame.SetPixelFormat(&mut format) }.ok()?;
    unsafe { frame.WriteSource(source, std::ptr::null()) }.ok()?;
    unsafe { frame.Commit() }.ok()?;
    unsafe { encoder.Commit() }.ok()?;

    let mut stat = STATSTG::default();
    unsafe { stream.Stat(&mut stat, STATFLAG_NONAME) }.ok()?;
    let len = usize::try_from(stat.cbSize).ok()?;
    if len == 0 {
        return None;
    }

    let hglobal = unsafe { GetHGlobalFromStream(&stream) }.ok()?;
    let alloc_len = unsafe { GlobalSize(hglobal) };
    let copy_len = len.min(alloc_len);
    if copy_len == 0 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    let out = unsafe { std::slice::from_raw_parts(ptr as *const u8, copy_len) }.to_vec();
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }

    out.starts_with(&PNG_MAGIC).then_some(out)
}

/// Encode top-down 32bpp `BGRA` pixels as lossless PNG bytes.
pub fn encode_bgra_to_png(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if width == 0 || height == 0 || bgra.len() < expected {
        return None;
    }

    let _com = ComGuard::enter();
    let wic = wic_factory()?;
    let stride = width.checked_mul(4)?;
    let bitmap = unsafe {
        wic.CreateBitmapFromMemory(
            width,
            height,
            &GUID_WICPixelFormat32bppBGRA,
            stride,
            &bgra[..expected],
        )
    }
    .ok()?;
    let source: IWICBitmapSource = bitmap.cast().ok()?;
    encode_wic_source_to_png(&wic, &source)
}

/// Transcode a stored BMP buffer (with its 14-byte `BITMAPFILEHEADER`) to PNG.
pub fn bmp_to_png(bmp: &[u8]) -> Option<Vec<u8>> {
    if !bmp.starts_with(b"BM") || bmp.len() <= 14 {
        return None;
    }

    let _com = ComGuard::enter();
    let wic = wic_factory()?;
    let stream = unsafe { wic.CreateStream() }.ok()?;
    unsafe { stream.InitializeFromMemory(bmp) }.ok()?;
    let decoder = unsafe {
        wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;
    let converter = unsafe { wic.CreateFormatConverter() }.ok()?;
    unsafe {
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .ok()?;
    let source: IWICBitmapSource = converter.cast().ok()?;
    encode_wic_source_to_png(&wic, &source)
}

/// Decode encoded image bytes (`.png`, `.bmp`, etc.) into `(width, height, top-down BGRA)`.
pub fn decode_image_bytes_to_bgra(bytes: &[u8]) -> Option<(i32, i32, Vec<u8>)> {
    if bytes.is_empty() {
        return None;
    }

    let _com = ComGuard::enter();
    let wic = wic_factory()?;
    let stream = unsafe { wic.CreateStream() }.ok()?;
    unsafe { stream.InitializeFromMemory(bytes) }.ok()?;
    let decoder = unsafe {
        wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;
    let (mut width, mut height) = (0u32, 0u32);
    unsafe { frame.GetSize(&mut width, &mut height) }.ok()?;
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return None;
    }

    let converter = unsafe { wic.CreateFormatConverter() }.ok()?;
    unsafe {
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .ok()?;

    let stride = width.checked_mul(4)?;
    let byte_len = (stride as usize).checked_mul(height as usize)?;
    let mut bgra = vec![0u8; byte_len];
    unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut bgra) }.ok()?;
    Some((width as i32, height as i32, bgra))
}

/// Decode an encoded image file (`.png` or legacy `.bmp`) into `(width, height, top-down BGRA)`.
pub fn decode_image_file_to_bgra(path: &Path) -> Option<(i32, i32, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    decode_image_bytes_to_bgra(&bytes)
}

/// Pack top-down 32bpp `BGRA` pixels as a bottom-up `CF_DIB` payload.
pub fn bgra_to_dib(width: i32, height: i32, bgra: &[u8]) -> Vec<u8> {
    if width <= 0 || height <= 0 {
        return Vec::new();
    }
    let stride = width as usize * 4;
    let total = stride.saturating_mul(height as usize);
    if bgra.len() < total {
        return Vec::new();
    }

    let header = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: total as u32,
        ..Default::default()
    };

    let mut dib = Vec::with_capacity(40 + total);
    dib.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            &header as *const BITMAPINFOHEADER as *const u8,
            std::mem::size_of::<BITMAPINFOHEADER>(),
        )
    });
    for row in (0..height as usize).rev() {
        dib.extend_from_slice(&bgra[row * stride..(row + 1) * stride]);
    }
    dib
}
