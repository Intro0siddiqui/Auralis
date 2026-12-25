//! Flat-arena UI runtime: two-sweep iterative O(N) layout, reverse z-order
//! hit-testing, and 6-vertex-per-quad `UiSdfVertex` batch emission for `z-graphics`.

use crate::atlas::{FontAtlas, GlyphQuad};
use crate::zgraphics_abi::{
    PushConstants, UiSdfVertex, MODE_FONT_GLYPH, MODE_ROUNDED_BOX, MODE_SHADOW_GLOW,
    MODE_TEXTURED_QUAD,
};
use std::collections::HashMap;

pub type NodeIdx = u32;
pub const NO_NODE: NodeIdx = u32::MAX;

pub const TEX_NONE: u32 = 0;
pub const TEX_FONT_ATLAS: u32 = 1;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Row = 0,
    Col = 1,
    Stack = 2,
    Box = 3,
    Text = 4,
    Image = 5,
    Button = 6,
    Slider = 7,
    Scroll = 8,
}

pub mod flags {
    pub const CLIP: u16 = 1 << 0;
    pub const HIT_CLICK: u16 = 1 << 1;
    pub const HIT_DRAG: u16 = 1 << 2;
    pub const HIT_SCROLL: u16 = 1 << 3;
    pub const FIXED_W: u16 = 1 << 4;
    pub const FIXED_H: u16 = 1 << 5;
    pub const HAS_BG: u16 = 1 << 6;
    pub const HAS_BORDER: u16 = 1 << 7;
    pub const HAS_TEXT: u16 = 1 << 8;
    pub const HAS_IMAGE: u16 = 1 << 9;
    pub const OPAQUE_IMAGE: u16 = 1 << 10;
}

/// Compact event payload attached to interactive nodes (zero heap allocation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventSlot {
    pub tag: u16,
    pub arg_u64: u64,
}

/// Flat arena node stored contiguously in `UiFrame::nodes`.
#[derive(Clone, Copy, Debug)]
pub struct UiNode {
    pub parent: NodeIdx,
    pub first_child: NodeIdx,
    pub last_child: NodeIdx,
    pub next_sibling: NodeIdx,
    pub id: u64,

    // Computed rect in logical px
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,

    // Active clip rect in logical px
    pub clip_x: f32,
    pub clip_y: f32,
    pub clip_w: f32,
    pub clip_h: f32,

    // Style & layout inputs
    /// `[top, right, bottom, left]` in logical px
    pub pad: [f32; 4],
    pub gap: f32,
    pub grow: f32,
    pub radius: f32,
    pub border_w: f32,

    // Packed RGBA8 (`0xRRGGBBAA`)
    pub bg: u32,
    pub border_color: u32,
    pub fg: u32,
    pub font_size: f32,

    /// Index into `text_spans`, `images`, or `sliders` depending on `kind`.
    pub payload_idx: u32,
    /// Optional index into `UiFrame::events` (`NO_NODE` if none).
    pub event_idx: u32,

    pub kind: Kind,
    pub flags: u16,
}

impl Default for UiNode {
    fn default() -> Self {
        Self {
            parent: NO_NODE,
            first_child: NO_NODE,
            last_child: NO_NODE,
            next_sibling: NO_NODE,
            id: 0,
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
            clip_x: 0.0,
            clip_y: 0.0,
            clip_w: 0.0,
            clip_h: 0.0,
            pad: [0.0; 4],
            gap: 0.0,
            grow: 0.0,
            radius: 0.0,
            border_w: 0.0,
            bg: 0,
            border_color: 0,
            fg: 0xffff_ffff,
            font_size: 14.0,
            payload_idx: 0,
            event_idx: NO_NODE,
            kind: Kind::Box,
            flags: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scissor {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawBatch {
    pub tex_id: u32,
    pub scissor: Scissor,
    pub vertex_offset: u32,
    pub vertex_count: u32,
}

#[derive(Clone, Debug, Default)]
pub struct BatchOutput {
    pub batches: Vec<DrawBatch>,
    pub vertices: Vec<UiSdfVertex>,
}

pub trait TextMeasurer {
    fn measure(&mut self, text: &str, font_size: f32) -> (f32, f32);
}

#[derive(Default)]
pub struct CachedTextMeasurer {
    cache: HashMap<(u64, u32), (f32, f32)>,
    pub advance_ratio: f32,
    pub line_height_ratio: f32,
    pub hits: usize,
    pub misses: usize,
}

impl CachedTextMeasurer {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            advance_ratio: 0.6,
            line_height_ratio: 1.25,
            hits: 0,
            misses: 0,
        }
    }
}

impl TextMeasurer for CachedTextMeasurer {
    fn measure(&mut self, text: &str, font_size: f32) -> (f32, f32) {
        let key = (fnv1a_bytes(text.as_bytes()), font_size.to_bits());
        if let Some(&sz) = self.cache.get(&key) {
            self.hits += 1;
            return sz;
        }
        self.misses += 1;
        let max_chars = text
            .lines()
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(0) as f32;
        let lines = text.lines().count().max(1) as f32;
        let sz = (
            max_chars * font_size * self.advance_ratio,
            lines * font_size * self.line_height_ratio,
        );
        self.cache.insert(key, sz);
        sz
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UiInputState {
    pub pointer_x: f32,
    pub pointer_y: f32,
    pub pointer_down: bool,
    pub pointer_just_pressed: bool,
    pub pointer_just_released: bool,
    pub scroll_delta_y: f32,
    pub active_id: u64,
    /// `0` = none, `1` = click, `2` = slider drag
    pub active_kind: u8,
    pub hovered_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RawHitEvent {
    Click(EventSlot),
    Slider { slot: EventSlot, value: f32 },
}

pub struct UiFrame {
    pub nodes: Vec<UiNode>,
    pub text_buf: String,
    pub text_spans: Vec<(u32, u32)>,
    pub images: Vec<u32>,
    pub sliders: Vec<f32>,
    pub events: Vec<EventSlot>,
    /// Persistent across frames: `scroll_node_id -> scroll_y`.
    pub scroll_offsets: HashMap<u64, f32>,
    pub scroll_content_h: HashMap<u64, f32>,
    pub dpi_scale: f32,
    pub viewport_w: f32,
    pub viewport_h: f32,
}

impl UiFrame {
    pub fn new(viewport_w: f32, viewport_h: f32, dpi_scale: f32) -> Self {
        Self {
            nodes: Vec::with_capacity(256),
            text_buf: String::with_capacity(2048),
            text_spans: Vec::with_capacity(128),
            images: Vec::with_capacity(64),
            sliders: Vec::with_capacity(16),
            events: Vec::with_capacity(64),
            scroll_offsets: HashMap::new(),
            scroll_content_h: HashMap::new(),
            dpi_scale: dpi_scale.max(0.5),
            viewport_w,
            viewport_h,
        }
    }

    /// Reuse all frame allocations without freeing backing capacity.
    pub fn begin_frame(&mut self, viewport_w: f32, viewport_h: f32, dpi_scale: f32) {
        self.nodes.clear();
        self.text_buf.clear();
        self.text_spans.clear();
        self.images.clear();
        self.sliders.clear();
        self.events.clear();
        self.viewport_w = viewport_w;
        self.viewport_h = viewport_h;
        self.dpi_scale = dpi_scale.max(0.5);
    }

    #[inline]
    pub fn hash_id(&self, parent_key: u64, local_key: u64) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64 ^ parent_key;
        h = h.wrapping_mul(0x0000_0100_0000_01b3) ^ local_key;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        if h == 0 { 1 } else { h }
    }

    pub fn push_text(&mut self, s: &str) -> u32 {
        let start = self.text_buf.len() as u32;
        self.text_buf.push_str(s);
        let len = s.len() as u32;
        let idx = self.text_spans.len() as u32;
        self.text_spans.push((start, len));
        idx
    }

    pub fn get_text(&self, span_idx: u32) -> &str {
        let Some(&(start, len)) = self.text_spans.get(span_idx as usize) else {
            return "";
        };
        let s = start as usize;
        let e = s + len as usize;
        self.text_buf.get(s..e).unwrap_or("")
    }

    pub fn push_image(&mut self, tex_id: u32) -> u32 {
        let idx = self.images.len() as u32;
        self.images.push(tex_id);
        idx
    }

    pub fn push_slider(&mut self, value: f32) -> u32 {
        let idx = self.sliders.len() as u32;
        self.sliders.push(value.clamp(0.0, 1.0));
        idx
    }

    pub fn push_event(&mut self, slot: EventSlot) -> u32 {
        let idx = self.events.len() as u32;
        self.events.push(slot);
        idx
    }

    /// Push a node in pre-order (parent index is strictly `<` child index).
    pub fn push_node(&mut self, mut node: UiNode) -> NodeIdx {
        let idx = self.nodes.len() as NodeIdx;
        node.first_child = NO_NODE;
        node.last_child = NO_NODE;
        node.next_sibling = NO_NODE;

        let parent = node.parent;
        if parent != NO_NODE {
            debug_assert!((parent as usize) < self.nodes.len());
            let prev_last = self.nodes[parent as usize].last_child;
            if prev_last == NO_NODE {
                self.nodes[parent as usize].first_child = idx;
            } else {
                self.nodes[prev_last as usize].next_sibling = idx;
            }
            self.nodes[parent as usize].last_child = idx;
        }
        self.nodes.push(node);
        idx
    }

    pub fn push_constants(&self, opacity: f32) -> PushConstants {
        PushConstants {
            screen_width: (self.viewport_w * self.dpi_scale).round(),
            screen_height: (self.viewport_h * self.dpi_scale).round(),
            unused1: 0.0,
            unused2: 0.0,
            opacity,
        }
    }

    pub fn apply_scroll_delta(&mut self, scroll_id: u64, delta_y: f32) {
        let content_h = self.scroll_content_h.get(&scroll_id).copied().unwrap_or(0.0);
        let view_h = self
            .nodes
            .iter()
            .find(|n| n.id == scroll_id)
            .map(|n| (n.h - n.pad[0] - n.pad[2]).max(0.0))
            .unwrap_or(0.0);
        let max_scroll = (content_h - view_h).max(0.0);
        let entry = self.scroll_offsets.entry(scroll_id).or_insert(0.0);
        *entry = (*entry + delta_y).clamp(0.0, max_scroll);
    }

    /// Two-sweep iterative O(N) layout over the pre-order flat arena.
    pub fn layout(&mut self, measurer: &mut dyn TextMeasurer) {
        if self.nodes.is_empty() {
            return;
        }

        // Sweep 1 (bottom-up): intrinsic sizing.
        for i in (0..self.nodes.len()).rev() {
            let n = self.nodes[i];
            let pad_x = n.pad[1] + n.pad[3];
            let pad_y = n.pad[0] + n.pad[2];

            let (mut iw, mut ih) = match n.kind {
                Kind::Text => {
                    let s = self.get_text(n.payload_idx);
                    measurer.measure(s, n.font_size)
                }
                Kind::Slider => (160.0, 20.0),
                Kind::Image => (0.0, 0.0),
                Kind::Button if n.first_child == NO_NODE && (n.flags & flags::HAS_TEXT != 0) => {
                    let (tw, th) = measurer.measure(self.get_text(n.payload_idx), n.font_size);
                    (tw + pad_x, th + pad_y)
                }
                Kind::Row | Kind::Col | Kind::Stack | Kind::Box | Kind::Button | Kind::Scroll => {
                    let mut sum_w = 0.0f32;
                    let mut sum_h = 0.0f32;
                    let mut max_w = 0.0f32;
                    let mut max_h = 0.0f32;
                    let mut count = 0u32;
                    let mut c = n.first_child;
                    while c != NO_NODE {
                        let cn = self.nodes[c as usize];
                        sum_w += cn.w;
                        sum_h += cn.h;
                        max_w = max_w.max(cn.w);
                        max_h = max_h.max(cn.h);
                        count += 1;
                        c = cn.next_sibling;
                    }
                    let total_gap = if count > 1 {
                        n.gap * (count - 1) as f32
                    } else {
                        0.0
                    };
                    match n.kind {
                        Kind::Row => (sum_w + total_gap + pad_x, max_h + pad_y),
                        Kind::Col | Kind::Scroll => {
                            let ch = sum_h + total_gap;
                            if n.kind == Kind::Scroll {
                                self.scroll_content_h.insert(n.id, ch);
                            }
                            (max_w + pad_x, ch + pad_y)
                        }
                        _ => (max_w + pad_x, max_h + pad_y),
                    }
                }
            };

            if n.flags & flags::FIXED_W != 0 {
                iw = n.w;
            }
            if n.flags & flags::FIXED_H != 0 {
                ih = n.h;
            }
            self.nodes[i].w = iw;
            self.nodes[i].h = ih;
        }

        // Seed root(s) that have `parent == NO_NODE`.
        for i in 0..self.nodes.len() {
            if self.nodes[i].parent == NO_NODE {
                let n = &mut self.nodes[i];
                n.x = 0.0;
                n.y = 0.0;
                if n.flags & flags::FIXED_W == 0 {
                    n.w = self.viewport_w;
                }
                if n.flags & flags::FIXED_H == 0 {
                    n.h = self.viewport_h;
                }
                n.clip_x = 0.0;
                n.clip_y = 0.0;
                n.clip_w = self.viewport_w;
                n.clip_h = self.viewport_h;
            }
        }

        // Sweep 2 (top-down): finalize grow distribution, positions, scroll, and clip rects.
        for i in 0..self.nodes.len() {
            let n = self.nodes[i];
            let my_clip = if (n.flags & flags::CLIP != 0) || n.kind == Kind::Scroll {
                intersect_rect(
                    (n.clip_x, n.clip_y, n.clip_w, n.clip_h),
                    (n.x, n.y, n.w, n.h),
                )
            } else {
                (n.clip_x, n.clip_y, n.clip_w, n.clip_h)
            };
            self.nodes[i].clip_x = my_clip.0;
            self.nodes[i].clip_y = my_clip.1;
            self.nodes[i].clip_w = my_clip.2;
            self.nodes[i].clip_h = my_clip.3;

            if n.first_child == NO_NODE {
                continue;
            }

            let scroll_y = if n.kind == Kind::Scroll {
                self.scroll_offsets.get(&n.id).copied().unwrap_or(0.0)
            } else {
                0.0
            };

            let ix = n.x + n.pad[3];
            let iy = n.y + n.pad[0] - scroll_y;
            let iw = (n.w - n.pad[1] - n.pad[3]).max(0.0);
            let ih = (n.h - n.pad[0] - n.pad[2]).max(0.0);

            match n.kind {
                Kind::Row | Kind::Col | Kind::Scroll => {
                    let is_row = n.kind == Kind::Row;
                    let inner_main = if is_row { iw } else { ih };
                    let inner_cross = if is_row { ih } else { iw };

                    let mut fixed_main = 0.0f32;
                    let mut total_grow = 0.0f32;
                    let mut count = 0u32;
                    let mut c = n.first_child;
                    while c != NO_NODE {
                        let cn = self.nodes[c as usize];
                        if cn.grow > 0.0 {
                            total_grow += cn.grow;
                        } else {
                            fixed_main += if is_row { cn.w } else { cn.h };
                        }
                        count += 1;
                        c = cn.next_sibling;
                    }
                    let total_gap = if count > 1 {
                        n.gap * (count - 1) as f32
                    } else {
                        0.0
                    };
                    let rem = (inner_main - fixed_main - total_gap).max(0.0);

                    let mut cursor = 0.0f32;
                    let mut c = n.first_child;
                    while c != NO_NODE {
                        let cn = self.nodes[c as usize];
                        let main_len = if cn.grow > 0.0 && total_grow > 0.0 {
                            rem * (cn.grow / total_grow)
                        } else if is_row {
                            cn.w
                        } else {
                            cn.h
                        };

                        let cross_fixed = if is_row {
                            cn.flags & flags::FIXED_H != 0
                        } else {
                            cn.flags & flags::FIXED_W != 0
                        };
                        let cross_len = if cross_fixed {
                            if is_row { cn.h } else { cn.w }
                        } else {
                            let cur = if is_row { cn.h } else { cn.w };
                            if cn.kind == Kind::Col || cn.kind == Kind::Row || cn.kind == Kind::Box
                            {
                                inner_cross
                            } else {
                                cur.min(inner_cross)
                            }
                        };

                        let child = &mut self.nodes[c as usize];
                        if is_row {
                            child.x = ix + cursor;
                            child.y = iy;
                            child.w = main_len;
                            child.h = cross_len;
                        } else {
                            child.x = ix;
                            child.y = iy + cursor;
                            child.w = cross_len;
                            child.h = main_len;
                        }
                        child.clip_x = my_clip.0;
                        child.clip_y = my_clip.1;
                        child.clip_w = my_clip.2;
                        child.clip_h = my_clip.3;

                        cursor += main_len + n.gap;
                        c = cn.next_sibling;
                    }
                }
                _ => {
                    // Stack / Box / Button
                    let mut c = n.first_child;
                    while c != NO_NODE {
                        let cn = self.nodes[c as usize];
                        let child = &mut self.nodes[c as usize];
                        child.x = ix;
                        child.y = iy;
                        if cn.grow > 0.0 || (cn.flags & flags::FIXED_W == 0 && cn.w == 0.0) {
                            child.w = iw;
                        }
                        if cn.grow > 0.0 || (cn.flags & flags::FIXED_H == 0 && cn.h == 0.0) {
                            child.h = ih;
                        }
                        child.clip_x = my_clip.0;
                        child.clip_y = my_clip.1;
                        child.clip_w = my_clip.2;
                        child.clip_h = my_clip.3;
                        c = cn.next_sibling;
                    }
                }
            }
        }
    }

    /// Reverse z-order hit-testing over the exact same `UiFrame::nodes` slice.
    pub fn hit_test(&mut self, input: &mut UiInputState, out: &mut Vec<RawHitEvent>) {
        // 1. Captured slider drag keeps tracking even if pointer leaves rect.
        if input.active_id != 0 && input.active_kind == 2 {
            if let Some(n) = self.nodes.iter().find(|n| n.id == input.active_id) {
                let t = ((input.pointer_x - n.x) / n.w.max(1.0)).clamp(0.0, 1.0);
                if let Some(&slot) = self.events.get(n.event_idx as usize) {
                    out.push(RawHitEvent::Slider { slot, value: t });
                }
            }
            if input.pointer_just_released {
                input.active_id = 0;
                input.active_kind = 0;
            }
            return;
        }

        // 2. Reverse z-order walk: later nodes paint on top.
        let mut hit_click: Option<usize> = None;
        let mut hit_scroll: Option<usize> = None;
        for idx in (0..self.nodes.len()).rev() {
            let n = &self.nodes[idx];
            if !hit_rect(n, input.pointer_x, input.pointer_y) {
                continue;
            }
            if hit_scroll.is_none() && (n.flags & flags::HIT_SCROLL != 0 || n.kind == Kind::Scroll)
            {
                hit_scroll = Some(idx);
            }
            if hit_click.is_none() && (n.flags & (flags::HIT_CLICK | flags::HIT_DRAG) != 0) {
                hit_click = Some(idx);
            }
            if hit_click.is_some() && hit_scroll.is_some() {
                break;
            }
        }

        // 3. Scroll delta routes to innermost scrollable container under pointer.
        if input.scroll_delta_y != 0.0 {
            if let Some(sidx) = hit_scroll {
                let sid = self.nodes[sidx].id;
                self.apply_scroll_delta(sid, input.scroll_delta_y);
            }
        }

        // 4. Hover, press capture, and release-inside click.
        input.hovered_id = hit_click.map(|i| self.nodes[i].id).unwrap_or(0);

        if input.pointer_just_pressed {
            if let Some(cidx) = hit_click {
                let n = self.nodes[cidx];
                input.active_id = n.id;
                if n.flags & flags::HIT_DRAG != 0 {
                    input.active_kind = 2;
                    let t = ((input.pointer_x - n.x) / n.w.max(1.0)).clamp(0.0, 1.0);
                    if let Some(&slot) = self.events.get(n.event_idx as usize) {
                        out.push(RawHitEvent::Slider { slot, value: t });
                    }
                } else {
                    input.active_kind = 1;
                }
            }
        } else if input.pointer_just_released {
            if input.active_id != 0
                && input.active_kind == 1
                && input.hovered_id == input.active_id
            {
                if let Some(cidx) = hit_click {
                    let eidx = self.nodes[cidx].event_idx as usize;
                    if let Some(&slot) = self.events.get(eidx) {
                        out.push(RawHitEvent::Click(slot));
                    }
                }
            }
            input.active_id = 0;
            input.active_kind = 0;
        }
    }

    /// Emit 6-vertex-per-quad `UiSdfVertex` batches matching `shaders/ui_sdf.{vert,frag}`.
    ///
    /// Keeps the original placeholder-box behavior for `Kind::Text` nodes; use
    /// [`Self::emit_batches_with_atlas`] to emit real per-glyph quads with atlas UVs.
    pub fn emit_batches(&self) -> BatchOutput {
        self.emit_batches_inner(None)
    }

    /// Emit 6-vertex-per-quad `UiSdfVertex` batches with per-glyph `MODE_FONT_GLYPH`
    /// quads laid out and rasterized via `atlas`.
    pub fn emit_batches_with_atlas(&self, atlas: &mut FontAtlas) -> BatchOutput {
        self.emit_batches_inner(Some(atlas))
    }

    fn emit_batches_inner(&self, mut atlas: Option<&mut FontAtlas>) -> BatchOutput {
        let mut out = BatchOutput::default();
        let mut glyph_quads: Vec<GlyphQuad> = Vec::new();
        let s = self.dpi_scale;
        let sw = (self.viewport_w * s).round().max(1.0);
        let sh = (self.viewport_h * s).round().max(1.0);

        for n in &self.nodes {
            if n.w <= 0.0 || n.h <= 0.0 || n.clip_w <= 0.0 || n.clip_h <= 0.0 {
                continue;
            }
            let vis = intersect_rect(
                (n.x, n.y, n.w, n.h),
                (n.clip_x, n.clip_y, n.clip_w, n.clip_h),
            );
            if vis.2 <= 0.0 || vis.3 <= 0.0 {
                continue;
            }

            let scissor = scissor_from_logical(n.clip_x, n.clip_y, n.clip_w, n.clip_h, s, sw, sh);
            if scissor.w == 0 || scissor.h == 0 {
                continue;
            }

            let (px, py, pw, ph) = snap_rect_phys(n.x, n.y, n.w, n.h, s);
            let r_phys = n.radius * s;
            let bw_phys = n.border_w * s;

            match n.kind {
                Kind::Image => {
                    let tex_id = self.images.get(n.payload_idx as usize).copied().unwrap_or(TEX_NONE);
                    let extra = if n.flags & flags::OPAQUE_IMAGE != 0 { 1.0 } else { 0.0 };
                    push_quad(
                        &mut out,
                        tex_id,
                        scissor,
                        px,
                        py,
                        pw,
                        ph,
                        [0.0, 0.0, 1.0, 1.0],
                        unpack_rgba8(n.fg),
                        unpack_rgba8(n.border_color),
                        [r_phys, bw_phys, MODE_TEXTURED_QUAD, extra],
                    );
                }
                Kind::Text => {
                    if n.flags & flags::HAS_BG != 0 {
                        push_quad(
                            &mut out,
                            TEX_NONE,
                            scissor,
                            px,
                            py,
                            pw,
                            ph,
                            [0.0, 0.0, 1.0, 1.0],
                            unpack_rgba8(n.bg),
                            unpack_rgba8(n.border_color),
                            [r_phys, bw_phys, MODE_ROUNDED_BOX, 0.0],
                        );
                    }
                    let text = self.get_text(n.payload_idx);
                    if !text.is_empty() {
                        let fg = unpack_rgba8(n.fg);
                        if let Some(atlas) = atlas.as_deref_mut() {
                            glyph_quads.clear();
                            atlas.layout_text(text, n.font_size * s, px, py, &mut glyph_quads);
                            for g in &glyph_quads {
                                push_quad(
                                    &mut out,
                                    TEX_FONT_ATLAS,
                                    scissor,
                                    g.x,
                                    g.y,
                                    g.w,
                                    g.h,
                                    g.uv,
                                    fg,
                                    [0.0; 4],
                                    [0.0, 0.0, MODE_FONT_GLYPH, 0.0],
                                );
                            }
                        } else {
                            // Placeholder single glyph-atlas quad per text run when no atlas is supplied.
                            push_quad(
                                &mut out,
                                TEX_FONT_ATLAS,
                                scissor,
                                px,
                                py,
                                pw,
                                ph,
                                [0.0, 0.0, 1.0, 1.0],
                                fg,
                                [0.0; 4],
                                [0.0, 0.0, MODE_FONT_GLYPH, 0.0],
                            );
                        }
                    }
                }
                Kind::Slider => {
                    // Track background
                    push_quad(
                        &mut out,
                        TEX_NONE,
                        scissor,
                        px,
                        py,
                        pw,
                        ph,
                        [0.0, 0.0, 1.0, 1.0],
                        unpack_rgba8(n.bg),
                        unpack_rgba8(n.border_color),
                        [r_phys, bw_phys, MODE_ROUNDED_BOX, 0.0],
                    );
                    // Active fill bar
                    let val = self.sliders.get(n.payload_idx as usize).copied().unwrap_or(0.0);
                    let fill_w = (pw * val).round();
                    if fill_w > 0.0 {
                        push_quad(
                            &mut out,
                            TEX_NONE,
                            scissor,
                            px,
                            py,
                            fill_w,
                            ph,
                            [0.0, 0.0, 1.0, 1.0],
                            unpack_rgba8(n.fg),
                            [0.0; 4],
                            [r_phys, 0.0, MODE_ROUNDED_BOX, 0.0],
                        );
                    }
                }
                _ => {
                    if (n.flags & (flags::HAS_BG | flags::HAS_BORDER)) != 0 {
                        push_quad(
                            &mut out,
                            TEX_NONE,
                            scissor,
                            px,
                            py,
                            pw,
                            ph,
                            [0.0, 0.0, 1.0, 1.0],
                            unpack_rgba8(n.bg),
                            unpack_rgba8(n.border_color),
                            [r_phys, bw_phys, MODE_ROUNDED_BOX, 0.0],
                        );
                    }
                }
            }
        }

        out
    }

    /// Utility for emitting an explicit Mode `3.0` soft shadow quad.
    pub fn push_shadow_quad(
        out: &mut BatchOutput,
        scissor: Scissor,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        spread: f32,
        shadow_rgba8: u32,
    ) {
        let sp = if spread > 0.0 { spread } else { 8.0 };
        push_quad(
            out,
            TEX_NONE,
            scissor,
            x - sp,
            y - sp,
            w + sp * 2.0,
            h + sp * 2.0,
            [0.0, 0.0, 1.0, 1.0],
            [0.0; 4],
            unpack_rgba8(shadow_rgba8),
            [radius, 0.0, MODE_SHADOW_GLOW, sp],
        );
    }
}

#[inline]
pub fn unpack_rgba8(c: u32) -> [f32; 4] {
    [
        ((c >> 24) & 0xff) as f32 / 255.0,
        ((c >> 16) & 0xff) as f32 / 255.0,
        ((c >> 8) & 0xff) as f32 / 255.0,
        (c & 0xff) as f32 / 255.0,
    ]
}

#[inline]
fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[inline]
fn intersect_rect(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = (a.0 + a.2).min(b.0 + b.2);
    let y1 = (a.1 + a.3).min(b.1 + b.3);
    (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

#[inline]
fn hit_rect(n: &UiNode, px: f32, py: f32) -> bool {
    px >= n.x
        && px < n.x + n.w
        && py >= n.y
        && py < n.y + n.h
        && px >= n.clip_x
        && px < n.clip_x + n.clip_w
        && py >= n.clip_y
        && py < n.clip_y + n.clip_h
}

#[inline]
fn snap_rect_phys(x: f32, y: f32, w: f32, h: f32, s: f32) -> (f32, f32, f32, f32) {
    let x0 = (x * s).round();
    let y0 = (y * s).round();
    let x1 = ((x + w) * s).round();
    let y1 = ((y + h) * s).round();
    (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

#[inline]
fn scissor_from_logical(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    s: f32,
    sw: f32,
    sh: f32,
) -> Scissor {
    let x0 = (x * s).floor().clamp(0.0, sw) as i32;
    let y0 = (y * s).floor().clamp(0.0, sh) as i32;
    let x1 = ((x + w) * s).ceil().clamp(0.0, sw) as i32;
    let y1 = ((y + h) * s).ceil().clamp(0.0, sh) as i32;
    Scissor {
        x: x0,
        y: y0,
        w: (x1 - x0).max(0) as u32,
        h: (y1 - y0).max(0) as u32,
    }
}

#[allow(clippy::too_many_arguments)]
fn push_quad(
    out: &mut BatchOutput,
    tex_id: u32,
    scissor: Scissor,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    uv: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    params: [f32; 4],
) {
    let hw = w * 0.5;
    let hh = h * 0.5;
    let [u0, v0, u1, v1] = uv;
    let x1 = x + w;
    let y1 = y + h;

    let tl = UiSdfVertex {
        position: [x, y],
        tex_coord: [u0, v0],
        local_pos: [-hw, -hh],
        half_size: [hw, hh],
        color,
        border_color,
        params,
    };
    let tr = UiSdfVertex {
        position: [x1, y],
        tex_coord: [u1, v0],
        local_pos: [hw, -hh],
        half_size: [hw, hh],
        color,
        border_color,
        params,
    };
    let br = UiSdfVertex {
        position: [x1, y1],
        tex_coord: [u1, v1],
        local_pos: [hw, hh],
        half_size: [hw, hh],
        color,
        border_color,
        params,
    };
    let bl = UiSdfVertex {
        position: [x, y1],
        tex_coord: [u0, v1],
        local_pos: [-hw, hh],
        half_size: [hw, hh],
        color,
        border_color,
        params,
    };

    let start = out.vertices.len() as u32;
    out.vertices.extend_from_slice(&[tl, tr, br, tl, br, bl]);

    if let Some(last) = out.batches.last_mut() {
        if last.tex_id == tex_id && last.scissor == scissor {
            last.vertex_count += 6;
            return;
        }
    }
    out.batches.push(DrawBatch {
        tex_id,
        scissor,
        vertex_offset: start,
        vertex_count: 6,
    });
}
