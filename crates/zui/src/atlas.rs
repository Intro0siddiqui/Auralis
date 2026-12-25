//! Shelf-packed RGBA8 font atlas with pluggable `GlyphRasterizer` trait and
//! a zero-dependency built-in 8x8 ASCII bitmap rasterizer.
//!
//! Pixel format note: `z-graphics` only exposes `R8G8B8A8_Unorm` for textures,
//! and `shaders/ui_sdf.frag` Mode 1 evaluates:
//! `float glyphAlpha = max(texSample.r, texSample.a);`
//! `float sharpAlpha = smoothstep(0.35, 0.65, glyphAlpha);`
//! Therefore every texel is stored as `[cov, cov, cov, cov]` (NOT
//! `[255, 255, 255, cov]`, which would force `max(r, a) == 1.0`).

use crate::runtime::TextMeasurer;
use std::collections::HashMap;

/// Rasterized single-glyph alpha coverage bitmap.
#[derive(Clone, Debug, PartialEq)]
pub struct RasterizedGlyph {
    pub width: u32,
    pub height: u32,
    /// Horizontal offset in pixels from pen position to left edge of bitmap.
    pub bearing_x: f32,
    /// Vertical offset in pixels from baseline (positive = upward) to top edge.
    pub bearing_y: f32,
    /// Horizontal pen advance in pixels.
    pub advance: f32,
    /// Row-major alpha coverage (`0..=255`), length `width * height`.
    pub bitmap: Vec<u8>,
}

/// Pluggable glyph rasterizer interface (implement for `fontdue`, `ab_glyph`, etc.).
pub trait GlyphRasterizer {
    fn rasterize(&mut self, ch: char, font_size: f32) -> RasterizedGlyph;
    /// Returns `(ascent, line_height)` in pixels for the requested `font_size`.
    fn line_metrics(&self, font_size: f32) -> (f32, f32);
}

/// Cached atlas placement and metrics for a `(char, font_size_bits)` key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphEntry {
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    pub width: f32,
    pub height: f32,
    pub bearing_x: f32,
    pub bearing_y: f32,
    pub advance: f32,
}

/// Positioned glyph quad emitted during text layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphQuad {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// `[u0, v0, u1, v1]` inside the atlas texture.
    pub uv: [f32; 4],
}

/// Shelf-packed RGBA8 font atlas.
pub struct FontAtlas {
    width: u32,
    height: u32,
    padding: u32,
    pixels: Vec<u8>,
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
    glyphs: HashMap<(char, u32), GlyphEntry>,
    rasterizer: Box<dyn GlyphRasterizer>,
    dirty: bool,
    overflowed: bool,
}

impl FontAtlas {
    /// Creates a new atlas using the built-in zero-dependency 8x8 ASCII rasterizer.
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_rasterizer(width, height, Box::new(BuiltinBitmapRasterizer))
    }

    /// Creates a new atlas using a caller-supplied [`GlyphRasterizer`].
    pub fn with_rasterizer(
        width: u32,
        height: u32,
        rasterizer: Box<dyn GlyphRasterizer>,
    ) -> Self {
        let w = width.max(16);
        let h = height.max(16);
        Self {
            width: w,
            height: h,
            padding: 1,
            pixels: vec![0u8; (w as usize) * (h as usize) * 4],
            cursor_x: 1,
            cursor_y: 1,
            shelf_h: 0,
            glyphs: HashMap::new(),
            rasterizer,
            dirty: true,
            overflowed: false,
        }
    }

    #[inline]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Raw RGBA8 pixels (`width * height * 4` bytes).
    #[inline]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[inline]
    pub fn mark_clean(&mut self) {
        self.dirty = false;
    }

    #[inline]
    pub fn glyph_count(&self) -> usize {
        self.glyphs.len()
    }

    #[inline]
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Returns cached glyph metrics/UVs, rasterizing and packing into the atlas on miss.
    pub fn glyph_or_insert(&mut self, ch: char, font_size: f32) -> GlyphEntry {
        let size_key = normalize_font_size(font_size);
        let key = (ch, size_key.to_bits());
        if let Some(&entry) = self.glyphs.get(&key) {
            return entry;
        }

        let glyph = self.rasterizer.rasterize(ch, size_key);
        let entry = if glyph.width == 0 || glyph.height == 0 {
            GlyphEntry {
                u0: 0.0,
                v0: 0.0,
                u1: 0.0,
                v1: 0.0,
                width: 0.0,
                height: 0.0,
                bearing_x: glyph.bearing_x,
                bearing_y: glyph.bearing_y,
                advance: glyph.advance,
            }
        } else {
            self.pack_glyph(&glyph)
        };

        self.glyphs.insert(key, entry);
        entry
    }

    fn pack_glyph(&mut self, glyph: &RasterizedGlyph) -> GlyphEntry {
        let gw = glyph.width;
        let gh = glyph.height;
        let pad = self.padding;

        if self.cursor_x + gw + pad > self.width {
            self.cursor_x = pad;
            self.cursor_y += self.shelf_h + pad;
            self.shelf_h = 0;
        }

        if self.cursor_x + gw + pad > self.width || self.cursor_y + gh + pad > self.height {
            self.overflowed = true;
            return GlyphEntry {
                u0: 0.0,
                v0: 0.0,
                u1: 0.0,
                v1: 0.0,
                width: 0.0,
                height: 0.0,
                bearing_x: glyph.bearing_x,
                bearing_y: glyph.bearing_y,
                advance: glyph.advance,
            };
        }

        let dst_x = self.cursor_x;
        let dst_y = self.cursor_y;

        for row in 0..gh {
            let src_start = (row * gw) as usize;
            let dst_row_offset = ((dst_y + row) * self.width + dst_x) as usize * 4;
            for col in 0..gw {
                let cov = glyph
                    .bitmap
                    .get(src_start + col as usize)
                    .copied()
                    .unwrap_or(0);
                let px = dst_row_offset + (col as usize) * 4;
                // Store [cov, cov, cov, cov] for ui_sdf.frag Mode 1: max(r, a).
                self.pixels[px] = cov;
                self.pixels[px + 1] = cov;
                self.pixels[px + 2] = cov;
                self.pixels[px + 3] = cov;
            }
        }

        self.cursor_x += gw + pad;
        if gh > self.shelf_h {
            self.shelf_h = gh;
        }
        self.dirty = true;

        let inv_w = 1.0 / self.width as f32;
        let inv_h = 1.0 / self.height as f32;
        GlyphEntry {
            u0: dst_x as f32 * inv_w,
            v0: dst_y as f32 * inv_h,
            u1: (dst_x + gw) as f32 * inv_w,
            v1: (dst_y + gh) as f32 * inv_h,
            width: gw as f32,
            height: gh as f32,
            bearing_x: glyph.bearing_x,
            bearing_y: glyph.bearing_y,
            advance: glyph.advance,
        }
    }

    /// Lays out `text` starting at top-left `(origin_x, origin_y)`, appending
    /// visible [`GlyphQuad`]s to `out` and returning `(total_w, total_h)`.
    pub fn layout_text(
        &mut self,
        text: &str,
        font_size: f32,
        origin_x: f32,
        origin_y: f32,
        out: &mut Vec<GlyphQuad>,
    ) -> (f32, f32) {
        let size = normalize_font_size(font_size);
        let (ascent, line_h) = self.rasterizer.line_metrics(size);

        let mut pen_x = origin_x;
        let mut baseline_y = origin_y + ascent;
        let mut max_w = 0.0f32;
        let mut lines = 1u32;

        for ch in text.chars() {
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                max_w = max_w.max(pen_x - origin_x);
                pen_x = origin_x;
                baseline_y += line_h;
                lines += 1;
                continue;
            }
            let entry = self.glyph_or_insert(ch, size);
            if entry.width > 0.0 && entry.height > 0.0 {
                out.push(GlyphQuad {
                    x: (pen_x + entry.bearing_x).round(),
                    y: (baseline_y - entry.bearing_y).round(),
                    w: entry.width,
                    h: entry.height,
                    uv: [entry.u0, entry.v0, entry.u1, entry.v1],
                });
            }
            pen_x += entry.advance;
        }
        max_w = max_w.max(pen_x - origin_x);
        (max_w, lines as f32 * line_h)
    }
}

impl TextMeasurer for FontAtlas {
    fn measure(&mut self, text: &str, font_size: f32) -> (f32, f32) {
        let size = normalize_font_size(font_size);
        let (_, line_h) = self.rasterizer.line_metrics(size);
        let mut line_w = 0.0f32;
        let mut max_w = 0.0f32;
        let mut lines = 1u32;

        for ch in text.chars() {
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                max_w = max_w.max(line_w);
                line_w = 0.0;
                lines += 1;
                continue;
            }
            line_w += self.glyph_or_insert(ch, size).advance;
        }
        max_w = max_w.max(line_w);
        (max_w, lines as f32 * line_h)
    }
}

#[inline]
fn normalize_font_size(font_size: f32) -> f32 {
    (font_size.clamp(6.0, 64.0) * 2.0).round() * 0.5
}

/// Zero-dependency built-in 8x8 ASCII bitmap font rasterizer.
///
/// Covers printable ASCII `0x20..=0x7E`; non-ASCII characters fall back to a
/// hollow 8x8 box glyph so missing codepoints remain visible.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinBitmapRasterizer;

impl GlyphRasterizer for BuiltinBitmapRasterizer {
    fn rasterize(&mut self, ch: char, font_size: f32) -> RasterizedGlyph {
        let target_h = font_size.round().clamp(6.0, 64.0) as u32;
        let target_w = target_h;
        let advance = (font_size * 0.75).round().max(4.0);

        if ch == ' ' {
            return RasterizedGlyph {
                width: 0,
                height: 0,
                bearing_x: 0.0,
                bearing_y: 0.0,
                advance,
                bitmap: Vec::new(),
            };
        }

        let rows = glyph_8x8(ch);
        let mut bitmap = vec![0u8; (target_w * target_h) as usize];

        for y in 0..target_h {
            let sy = ((y as usize) * 8 / (target_h as usize)).min(7);
            let row_bits = rows[sy];
            for x in 0..target_w {
                let sx = ((x as usize) * 8 / (target_w as usize)).min(7);
                if (row_bits & (0x80u8 >> sx)) != 0 {
                    bitmap[(y * target_w + x) as usize] = 255;
                }
            }
        }

        RasterizedGlyph {
            width: target_w,
            height: target_h,
            bearing_x: 0.0,
            bearing_y: target_h as f32,
            advance,
            bitmap,
        }
    }

    fn line_metrics(&self, font_size: f32) -> (f32, f32) {
        let ascent = font_size.round().max(6.0);
        let line_h = (font_size * 1.25).round().max(ascent);
        (ascent, line_h)
    }
}

/// Returns an 8-row 1-bit bitmap (MSB = leftmost pixel) for printable ASCII.
fn glyph_8x8(ch: char) -> [u8; 8] {
    match ch as u32 {
        0x20 => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // ' '
        0x21 => [0x18, 0x3C, 0x3C, 0x18, 0x18, 0x00, 0x18, 0x00], // '!'
        0x22 => [0x66, 0x66, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00], // '"'
        0x23 => [0x6C, 0x6C, 0xFE, 0x6C, 0xFE, 0x6C, 0x6C, 0x00], // '#'
        0x24 => [0x18, 0x3E, 0x60, 0x3C, 0x06, 0x7C, 0x18, 0x00], // '$'
        0x25 => [0x00, 0xC6, 0xCC, 0x18, 0x30, 0x66, 0xC6, 0x00], // '%'
        0x26 => [0x38, 0x6C, 0x38, 0x76, 0xDC, 0xCC, 0x76, 0x00], // '&'
        0x27 => [0x18, 0x18, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00], // '\''
        0x28 => [0x0C, 0x18, 0x30, 0x30, 0x30, 0x18, 0x0C, 0x00], // '('
        0x29 => [0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x18, 0x30, 0x00], // ')'
        0x2A => [0x00, 0x66, 0x3C, 0xFF, 0x3C, 0x66, 0x00, 0x00], // '*'
        0x2B => [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00], // '+'
        0x2C => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30], // ','
        0x2D => [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00], // '-'
        0x2E => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00], // '.'
        0x2F => [0x06, 0x0C, 0x18, 0x30, 0x60, 0xC0, 0x80, 0x00], // '/'
        0x30 => [0x3C, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x3C, 0x00], // '0'
        0x31 => [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00], // '1'
        0x32 => [0x3C, 0x66, 0x06, 0x1C, 0x30, 0x66, 0x7E, 0x00], // '2'
        0x33 => [0x3C, 0x66, 0x06, 0x1C, 0x06, 0x66, 0x3C, 0x00], // '3'
        0x34 => [0x1C, 0x3C, 0x6C, 0xCC, 0xFE, 0x0C, 0x1E, 0x00], // '4'
        0x35 => [0x7E, 0x60, 0x7C, 0x06, 0x06, 0x66, 0x3C, 0x00], // '5'
        0x36 => [0x1C, 0x30, 0x60, 0x7C, 0x66, 0x66, 0x3C, 0x00], // '6'
        0x37 => [0x7E, 0x66, 0x06, 0x0C, 0x18, 0x18, 0x18, 0x00], // '7'
        0x38 => [0x3C, 0x66, 0x66, 0x3C, 0x66, 0x66, 0x3C, 0x00], // '8'
        0x39 => [0x3C, 0x66, 0x66, 0x3E, 0x06, 0x0C, 0x38, 0x00], // '9'
        0x3A => [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00], // ':'
        0x3B => [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x30], // ';'
        0x3C => [0x0C, 0x18, 0x30, 0x60, 0x30, 0x18, 0x0C, 0x00], // '<'
        0x3D => [0x00, 0x00, 0x7E, 0x00, 0x00, 0x7E, 0x00, 0x00], // '='
        0x3E => [0x30, 0x18, 0x0C, 0x06, 0x0C, 0x18, 0x30, 0x00], // '>'
        0x3F => [0x3C, 0x66, 0x0C, 0x18, 0x18, 0x00, 0x18, 0x00], // '?'
        0x40 => [0x3C, 0x66, 0x6E, 0x6E, 0x60, 0x62, 0x3C, 0x00], // '@'
        0x41 => [0x18, 0x3C, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x00], // 'A'
        0x42 => [0x7C, 0x66, 0x66, 0x7C, 0x66, 0x66, 0x7C, 0x00], // 'B'
        0x43 => [0x3C, 0x66, 0x60, 0x60, 0x60, 0x66, 0x3C, 0x00], // 'C'
        0x44 => [0x78, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0x78, 0x00], // 'D'
        0x45 => [0x7E, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x7E, 0x00], // 'E'
        0x46 => [0x7E, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x00], // 'F'
        0x47 => [0x3C, 0x66, 0x60, 0x6E, 0x66, 0x66, 0x3E, 0x00], // 'G'
        0x48 => [0x66, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00], // 'H'
        0x49 => [0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00], // 'I'
        0x4A => [0x1E, 0x0C, 0x0C, 0x0C, 0xCC, 0xCC, 0x78, 0x00], // 'J'
        0x4B => [0x66, 0x6C, 0x78, 0x70, 0x78, 0x6C, 0x66, 0x00], // 'K'
        0x4C => [0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7E, 0x00], // 'L'
        0x4D => [0xC6, 0xEE, 0xFE, 0xD6, 0xC6, 0xC6, 0xC6, 0x00], // 'M'
        0x4E => [0x66, 0x76, 0x7E, 0x7E, 0x6E, 0x66, 0x66, 0x00], // 'N'
        0x4F => [0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00], // 'O'
        0x50 => [0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x60, 0x00], // 'P'
        0x51 => [0x3C, 0x66, 0x66, 0x66, 0x6A, 0x6C, 0x36, 0x00], // 'Q'
        0x52 => [0x7C, 0x66, 0x66, 0x7C, 0x6C, 0x66, 0x66, 0x00], // 'R'
        0x53 => [0x3C, 0x66, 0x60, 0x3C, 0x06, 0x66, 0x3C, 0x00], // 'S'
        0x54 => [0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00], // 'T'
        0x55 => [0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00], // 'U'
        0x56 => [0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00], // 'V'
        0x57 => [0xC6, 0xC6, 0xC6, 0xD6, 0xFE, 0xEE, 0xC6, 0x00], // 'W'
        0x58 => [0x66, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x66, 0x00], // 'X'
        0x59 => [0x66, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x18, 0x00], // 'Y'
        0x5A => [0x7E, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x7E, 0x00], // 'Z'
        0x5B => [0x3C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3C, 0x00], // '['
        0x5C => [0xC0, 0x60, 0x30, 0x18, 0x0C, 0x06, 0x02, 0x00], // '\\'
        0x5D => [0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3C, 0x00], // ']'
        0x5E => [0x10, 0x38, 0x6C, 0xC6, 0x00, 0x00, 0x00, 0x00], // '^'
        0x5F => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00], // '_'
        0x60 => [0x30, 0x18, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00], // '`'
        0x61 => [0x00, 0x00, 0x3C, 0x06, 0x3E, 0x66, 0x3E, 0x00], // 'a'
        0x62 => [0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x00], // 'b'
        0x63 => [0x00, 0x00, 0x3C, 0x60, 0x60, 0x60, 0x3C, 0x00], // 'c'
        0x64 => [0x06, 0x06, 0x3E, 0x66, 0x66, 0x66, 0x3E, 0x00], // 'd'
        0x65 => [0x00, 0x00, 0x3C, 0x66, 0x7E, 0x60, 0x3C, 0x00], // 'e'
        0x66 => [0x1C, 0x30, 0x7C, 0x30, 0x30, 0x30, 0x30, 0x00], // 'f'
        0x67 => [0x00, 0x00, 0x3E, 0x66, 0x66, 0x3E, 0x06, 0x3C], // 'g'
        0x68 => [0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x00], // 'h'
        0x69 => [0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x3C, 0x00], // 'i'
        0x6A => [0x0C, 0x00, 0x1C, 0x0C, 0x0C, 0xCC, 0xCC, 0x78], // 'j'
        0x6B => [0x60, 0x60, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0x00], // 'k'
        0x6C => [0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00], // 'l'
        0x6D => [0x00, 0x00, 0xEC, 0xFE, 0xD6, 0xC6, 0xC6, 0x00], // 'm'
        0x6E => [0x00, 0x00, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x00], // 'n'
        0x6F => [0x00, 0x00, 0x3C, 0x66, 0x66, 0x66, 0x3C, 0x00], // 'o'
        0x70 => [0x00, 0x00, 0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60], // 'p'
        0x71 => [0x00, 0x00, 0x3E, 0x66, 0x66, 0x3E, 0x06, 0x06], // 'q'
        0x72 => [0x00, 0x00, 0x5C, 0x66, 0x60, 0x60, 0x60, 0x00], // 'r'
        0x73 => [0x00, 0x00, 0x3E, 0x60, 0x3C, 0x06, 0x7C, 0x00], // 's'
        0x74 => [0x30, 0x30, 0x7C, 0x30, 0x30, 0x30, 0x1C, 0x00], // 't'
        0x75 => [0x00, 0x00, 0x66, 0x66, 0x66, 0x66, 0x3E, 0x00], // 'u'
        0x76 => [0x00, 0x00, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00], // 'v'
        0x77 => [0x00, 0x00, 0xC6, 0xC6, 0xD6, 0xFE, 0x6C, 0x00], // 'w'
        0x78 => [0x00, 0x00, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x00], // 'x'
        0x79 => [0x00, 0x00, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x3C], // 'y'
        0x7A => [0x00, 0x00, 0x7E, 0x0C, 0x18, 0x30, 0x7E, 0x00], // 'z'
        0x7B => [0x0E, 0x18, 0x18, 0x70, 0x18, 0x18, 0x0E, 0x00], // '{'
        0x7C => [0x18, 0x18, 0x18, 0x00, 0x18, 0x18, 0x18, 0x00], // '|'
        0x7D => [0x70, 0x18, 0x18, 0x0E, 0x18, 0x18, 0x70, 0x00], // '}'
        0x7E => [0x76, 0xDC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // '~'
        _ => [0xFF, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0xFF],    // missing glyph box
    }
}
