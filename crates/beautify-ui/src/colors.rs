//! Album artwork palette extraction for high-contrast UI on pure black surfaces.

use crate::theme::Rgba;
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeLinear, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};

/// Crisp cool-silver gradient used when no album art is loaded or when the cover
/// is purely achromatic (black/white/greyscale).
pub const FALLBACK_GRADIENT: (Rgba, Rgba) = (
    Rgba::new(
        0xEA as f32 / 255.0,
        0xEF as f32 / 255.0,
        0xF8 as f32 / 255.0,
        1.0,
    ),
    Rgba::new(
        0xC8 as f32 / 255.0,
        0xD6 as f32 / 255.0,
        0xF0 as f32 / 255.0,
        1.0,
    ),
);

/// Decode encoded artwork bytes into a compact 32x32 sample and extract a
/// vibrant two-stop theme gradient tailored for `#000000` black backdrops.
///
/// # Safety
///
/// `wic` must belong to a COM-initialised thread.
pub unsafe fn extract_album_gradient_from_bytes(
    wic: &IWICImagingFactory,
    bytes: &[u8],
) -> (Rgba, Rgba) {
    extract_album_gradient_inner(wic, bytes).unwrap_or(FALLBACK_GRADIENT)
}

unsafe fn extract_album_gradient_inner(
    wic: &IWICImagingFactory,
    bytes: &[u8],
) -> Option<(Rgba, Rgba)> {
    let stream = unsafe { wic.CreateStream() }.ok()?;
    unsafe { stream.InitializeFromMemory(bytes) }.ok()?;
    let decoder = unsafe {
        wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;

    let (mut w, mut h) = (0u32, 0u32);
    unsafe { frame.GetSize(&mut w, &mut h) }.ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let tw = w.clamp(1, 32);
    let th = h.clamp(1, 32);

    let scaler = unsafe { wic.CreateBitmapScaler() }.ok()?;
    unsafe { scaler.Initialize(&frame, tw, th, WICBitmapInterpolationModeLinear) }.ok()?;

    let converter = unsafe { wic.CreateFormatConverter() }.ok()?;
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

    let stride = tw * 4;
    let mut pixels = vec![0u8; (stride * th) as usize];
    unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut pixels) }.ok()?;
    Some(extract_album_gradient(&pixels, tw, th))
}

/// Extract a harmonious two-stop gradient from a premultiplied BGRA pixel grid.
///
/// Always boosts saturation/lightness enough that text, spectrum bars, and progress
/// tracks read crisply against an opaque `#000000` Dynamic Island capsule.
pub fn extract_album_gradient(pbgra: &[u8], width: u32, height: u32) -> (Rgba, Rgba) {
    if width == 0 || height == 0 || pbgra.len() < (width * height * 4) as usize {
        return FALLBACK_GRADIENT;
    }

    const BINS: usize = 12;
    let mut weights = [0.0f32; BINS];
    let mut sum_r = [0.0f32; BINS];
    let mut sum_g = [0.0f32; BINS];
    let mut sum_b = [0.0f32; BINS];

    let total_px = (width * height) as usize;
    let step = (total_px / 256).max(1);

    for idx in (0..total_px).step_by(step) {
        let off = idx * 4;
        let a = pbgra[off + 3];
        if a < 16 {
            continue;
        }
        let alpha = a as f32 / 255.0;
        let b = (pbgra[off] as f32 / 255.0 / alpha).clamp(0.0, 1.0);
        let g = (pbgra[off + 1] as f32 / 255.0 / alpha).clamp(0.0, 1.0);
        let r = (pbgra[off + 2] as f32 / 255.0 / alpha).clamp(0.0, 1.0);

        let (h, s, l) = rgb_to_hsl(r, g, b);
        if s < 0.16 || l < 0.10 || l > 0.94 {
            continue;
        }

        let bin = ((h / 30.0).floor() as usize) % BINS;
        let mid_l = 1.0 - (l - 0.55).abs() * 1.4;
        let weight = s.powf(1.2) * mid_l.max(0.2);
        weights[bin] += weight;
        sum_r[bin] += r * weight;
        sum_g[bin] += g * weight;
        sum_b[bin] += b * weight;
    }

    let Some(primary_bin) = (0..BINS)
        .filter(|&i| weights[i] > 0.0)
        .max_by(|&a, &b| weights[a].total_cmp(&weights[b]))
    else {
        return FALLBACK_GRADIENT;
    };

    if weights[primary_bin] < 0.15 {
        return FALLBACK_GRADIENT;
    }

    let avg = |bin: usize| {
        let w = weights[bin];
        (sum_r[bin] / w, sum_g[bin] / w, sum_b[bin] / w)
    };
    let (r1, g1, b1) = avg(primary_bin);
    let stop1 = tune_for_black_backdrop(r1, g1, b1, 0.68);

    // Prefer a distinct secondary hue bin (>= 2 bins away) with meaningful weight;
    // otherwise synthesize an analogous shifted highlight for clean smooth blending.
    let secondary_bin = (0..BINS)
        .filter(|&i| {
            let d = i.abs_diff(primary_bin);
            let dist = d.min(BINS - d);
            dist >= 2 && weights[i] >= weights[primary_bin] * 0.22
        })
        .max_by(|&a, &b| weights[a].total_cmp(&weights[b]));

    let stop2 = match secondary_bin {
        Some(bin) => {
            let (r2, g2, b2) = avg(bin);
            tune_for_black_backdrop(r2, g2, b2, 0.76)
        }
        None => {
            let (h, s, _) = rgb_to_hsl(r1, g1, b1);
            let shifted_h = (h + 28.0) % 360.0;
            let (r2, g2, b2) = hsl_to_rgb(shifted_h, (s * 0.85).clamp(0.45, 0.88), 0.78);
            Rgba::new(r2, g2, b2, 1.0)
        }
    };

    (stop1, stop2)
}

fn tune_for_black_backdrop(r: f32, g: f32, b: f32, target_l: f32) -> Rgba {
    let (h, s, l) = rgb_to_hsl(r, g, b);
    let boosted_s = s.clamp(0.55, 0.92);
    let boosted_l = l.clamp(target_l, 0.84);
    let (nr, ng, nb) = hsl_to_rgb(h, boosted_s, boosted_l);
    Rgba::new(nr, ng, nb, 1.0)
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let delta = max - min;
    if delta < 1e-5 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let mut h = if (max - r).abs() < 1e-5 {
        (g - b) / delta + if g < b { 6.0 } else { 0.0 }
    } else if (max - g).abs() < 1e-5 {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    h *= 60.0;
    (h.rem_euclid(360.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s <= 1e-5 {
        return (l, l, l);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hk = h.rem_euclid(360.0) / 360.0;
    (
        hue_channel(p, q, hk + 1.0 / 3.0),
        hue_channel(p, q, hk),
        hue_channel(p, q, hk - 1.0 / 3.0),
    )
}

fn hue_channel(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        p + (q - p) * 6.0 * t
    } else if t < 0.5 {
        q
    } else if t < 2.0 / 3.0 {
        p + (q - p) * (2.0 / 3.0 - t) * 6.0
    } else {
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_bgra(r: u8, g: u8, b: u8, count: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(count * 4);
        for _ in 0..count {
            out.extend_from_slice(&[b, g, r, 255]);
        }
        out
    }

    #[test]
    fn monochrome_or_empty_artwork_uses_silver_fallback() {
        assert_eq!(extract_album_gradient(&[], 0, 0), FALLBACK_GRADIENT);
        let bw = solid_bgra(120, 120, 120, 16);
        assert_eq!(extract_album_gradient(&bw, 4, 4), FALLBACK_GRADIENT);
    }

    #[test]
    fn chromatic_artwork_produces_luminous_colors_for_black_backdrop() {
        let mut buf = solid_bgra(180, 40, 60, 12);
        buf.extend_from_slice(&solid_bgra(60, 120, 220, 4));
        let (a, b) = extract_album_gradient(&buf, 4, 4);
        assert!(
            a.luminance() > 0.25,
            "primary stop must stand out on pure black: {a:?}"
        );
        assert!(
            b.luminance() > 0.25,
            "secondary stop must stand out on pure black: {b:?}"
        );
        assert_ne!(a, b);
    }
}
