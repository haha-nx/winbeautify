//! Shared Direct2D / DirectWrite / layered-window UI building blocks.

pub mod canvas;
pub mod colors;
pub mod geom;
pub mod images;
pub mod scrollbar;
pub mod surface;
pub mod theme;
pub mod win32;

pub use canvas::{Canvas, OwnedLayerParams, TextEngine};
pub use colors::{extract_album_gradient, extract_album_gradient_from_bytes, FALLBACK_GRADIENT};
pub use geom::Rect;
pub use images::{
    bitmap_from_bytes, bitmap_from_bytes_max_side, create_wic_factory, ArtworkCache, ImageCache,
};
pub use scrollbar::ScrollDrag;
pub use surface::LayeredSurface;
pub use theme::{follows_light_theme_with, Rgba, Theme};
pub use win32::{ComApartment, OwnedHook};
