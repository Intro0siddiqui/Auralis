//! Optional `fontdue`-backed TrueType/OpenType glyph rasterizer.
//!
//! Enabled via the `ttf-fonts` Cargo feature. Keeps `aur-ui` strictly `std`-only
//! with zero external dependencies when built with default features.
//!
//! Produces single-channel R8 (`0..=255`) coverage bitmaps directly for
//! [`crate::atlas::FontAtlas`] with zero RGBA conversion.

use crate::atlas::{FontAtlas, GlyphRasterizer, RasterizedGlyph};
use std::path::Path;

/// `fontdue`-backed [`GlyphRasterizer`] with optional fallback fonts and
/// configurable DPI scale factor.
pub struct FontdueRasterizer {
    primary: fontdue::Font,
    fallbacks: Vec<fontdue::Font>,
    scale_factor: f32,
}

impl FontdueRasterizer {
    /// Parses a TTF/OTF font from raw bytes using default `fontdue` settings.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        let primary = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())?;
        Ok(Self {
            primary,
            fallbacks: Vec::new(),
            scale_factor: 1.0,
        })
    }

    /// Reads and parses a TTF/OTF font from disk.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, String> {
        let bytes = std::fs::read(path.as_ref())
            .map_err(|e| format!("failed to read font '{}': {e}", path.as_ref().display()))?;
        Self::from_bytes(&bytes).map_err(|e| e.to_string())
    }

    /// Appends a fallback TTF/OTF font (e.g., for symbols, CJK, or emoji)
    /// consulted in order when the primary font lacks a glyph.
    pub fn with_fallback_bytes(mut self, bytes: &[u8]) -> Result<Self, &'static str> {
        let fb = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())?;
        self.fallbacks.push(fb);
        Ok(self)
    }

    /// Sets the DPI / density scale factor applied when rasterizing glyphs so
    /// high-DPI displays render at physical pixel resolution.
    pub fn with_scale_factor(mut self, scale: f32) -> Self {
        self.scale_factor = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        self
    }

    /// Returns the active primary or fallback font containing `ch`, or falls
    /// back to `self.primary` if no font covers `ch`.
    fn select_font(&self, ch: char) -> &fontdue::Font {
        if self.primary.lookup_glyph_index(ch) != 0 {
            return &self.primary;
        }
        for fb in &self.fallbacks {
            if fb.lookup_glyph_index(ch) != 0 {
                return fb;
            }
        }
        &self.primary
    }
}

impl GlyphRasterizer for FontdueRasterizer {
    fn rasterize(&mut self, ch: char, font_size: f32) -> RasterizedGlyph {
        let px = (font_size * self.scale_factor).max(1.0);
        let font = self.select_font(ch);
        let (metrics, bitmap) = font.rasterize(ch, px);

        RasterizedGlyph {
            width: metrics.width as u32,
            height: metrics.height as u32,
            bearing_x: metrics.xmin as f32,
            bearing_y: (metrics.ymin + metrics.height as i32) as f32,
            advance: metrics.advance_width,
            bitmap,
        }
    }

    fn line_metrics(&self, font_size: f32) -> (f32, f32) {
        let px = (font_size * self.scale_factor).max(1.0);
        if let Some(m) = self.primary.horizontal_line_metrics(px) {
            (m.ascent, m.new_line_size)
        } else {
            (px * 0.8, px * 1.25)
        }
    }
}

/// Convenience helper that constructs a [`FontAtlas`] backed by a
/// [`FontdueRasterizer`] parsed from TTF/OTF `bytes`.
pub fn atlas_from_ttf_bytes(
    width: u32,
    height: u32,
    bytes: &[u8],
) -> Result<FontAtlas, &'static str> {
    let rasterizer = FontdueRasterizer::from_bytes(bytes)?;
    Ok(FontAtlas::with_rasterizer(
        width,
        height,
        Box::new(rasterizer),
    ))
}
