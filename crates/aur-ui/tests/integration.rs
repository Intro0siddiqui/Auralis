use aur_ui::codegen::compile_to_rust;
use aur_ui::runtime::{
    flags, CachedTextMeasurer, EventSlot, Kind, RawHitEvent, UiFrame, UiInputState, UiNode,
    TEX_FONT_ATLAS, TEX_NONE,
};
use aur_ui::zgraphics_abi::{
    ui_sdf_vertex_attributes, ui_sdf_vertex_binding, PushConstants, UiSdfVertex, MODE_FONT_GLYPH,
    MODE_ROUNDED_BOX, MODE_TEXTURED_QUAD, VK_FORMAT_R32G32B32A32_SFLOAT, VK_FORMAT_R32G32_SFLOAT,
};

#[test]
fn zgraphics_abi_layout_matches_ui_sdf_shaders() {
    assert_eq!(std::mem::size_of::<UiSdfVertex>(), 80);
    assert_eq!(std::mem::size_of::<PushConstants>(), 20);
    assert_eq!(ui_sdf_vertex_binding().stride, 80);
    let attrs = ui_sdf_vertex_attributes();
    assert_eq!(attrs[0].format, VK_FORMAT_R32G32_SFLOAT);
    assert_eq!(attrs[0].offset, 0);
    assert_eq!(attrs[4].format, VK_FORMAT_R32G32B32A32_SFLOAT);
    assert_eq!(attrs[4].offset, 32);
    assert_eq!(attrs[6].offset, 64);
}

#[test]
fn layout_grow_distribution_and_batch_emission() {
    let mut f = UiFrame::new(800.0, 60.0, 1.0);
    let mut tm = CachedTextMeasurer::new();

    let root = f.push_node(UiNode {
        id: 1,
        kind: Kind::Row,
        pad: [8.0, 12.0, 8.0, 12.0],
        gap: 10.0,
        bg: 0x1414_18ff,
        radius: 8.0,
        flags: flags::HAS_BG,
        ..UiNode::default()
    });
    let img_idx = f.push_image(7);
    let img = f.push_node(UiNode {
        parent: root,
        id: 2,
        kind: Kind::Image,
        w: 44.0,
        h: 44.0,
        radius: 6.0,
        payload_idx: img_idx,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HAS_IMAGE | flags::OPAQUE_IMAGE,
        ..UiNode::default()
    });
    let mid = f.push_node(UiNode {
        parent: root,
        id: 3,
        kind: Kind::Col,
        grow: 1.0,
        ..UiNode::default()
    });
    let txt_idx = f.push_text("Auralis");
    let _txt = f.push_node(UiNode {
        parent: mid,
        id: 4,
        kind: Kind::Text,
        font_size: 14.0,
        payload_idx: txt_idx,
        flags: flags::HAS_TEXT,
        ..UiNode::default()
    });
    let right = f.push_node(UiNode {
        parent: root,
        id: 5,
        kind: Kind::Box,
        w: 60.0,
        h: 44.0,
        bg: 0x2222_33ff,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HAS_BG,
        ..UiNode::default()
    });

    f.layout(&mut tm);

    // inner_w = 800 - 24 = 776; fixed = 44 + 60 = 104; gaps = 20 -> grow = 652
    assert!((f.nodes[img as usize].x - 12.0).abs() < 0.01);
    assert!((f.nodes[mid as usize].w - 652.0).abs() < 0.01);
    assert!((f.nodes[right as usize].x - (12.0 + 44.0 + 10.0 + 652.0 + 10.0)).abs() < 0.01);

    let out = f.emit_batches();
    // 4 quads emitted: root bg (TEX_NONE), image (tex 7), text (TEX_FONT_ATLAS), right box (TEX_NONE)
    assert_eq!(out.vertices.len(), 24);
    assert_eq!(out.batches.len(), 4);
    assert_eq!(out.batches[0].tex_id, TEX_NONE);
    assert_eq!(out.batches[1].tex_id, 7);
    assert_eq!(out.batches[2].tex_id, TEX_FONT_ATLAS);
    assert_eq!(out.batches[3].tex_id, TEX_NONE);
    assert_eq!(out.vertices[0].params[2], MODE_ROUNDED_BOX);
    assert_eq!(out.vertices[6].params[2], MODE_TEXTURED_QUAD);
    assert_eq!(out.vertices[6].params[3], 1.0); // OPAQUE_IMAGE
    assert_eq!(out.vertices[12].params[2], MODE_FONT_GLYPH);
}

#[test]
fn reverse_z_order_hit_testing_and_slider_drag() {
    let mut f = UiFrame::new(400.0, 200.0, 1.0);
    let mut tm = CachedTextMeasurer::new();

    let root = f.push_node(UiNode {
        id: 1,
        kind: Kind::Stack,
        ..UiNode::default()
    });
    let ev_back = f.push_event(EventSlot {
        tag: 1,
        arg_u64: 10,
    });
    let _back = f.push_node(UiNode {
        parent: root,
        id: 10,
        kind: Kind::Box,
        w: 200.0,
        h: 100.0,
        event_idx: ev_back,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HIT_CLICK,
        ..UiNode::default()
    });
    let ev_front = f.push_event(EventSlot {
        tag: 2,
        arg_u64: 20,
    });
    let _front = f.push_node(UiNode {
        parent: root,
        id: 20,
        kind: Kind::Box,
        w: 100.0,
        h: 100.0,
        event_idx: ev_front,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HIT_CLICK,
        ..UiNode::default()
    });

    f.layout(&mut tm);

    let mut input = UiInputState {
        pointer_x: 50.0,
        pointer_y: 50.0,
        pointer_just_pressed: true,
        pointer_down: true,
        ..Default::default()
    };
    let mut hits = Vec::new();
    f.hit_test(&mut input, &mut hits);
    assert_eq!(input.active_id, 20); // front intercepts over back

    input.pointer_just_pressed = false;
    input.pointer_just_released = true;
    input.pointer_down = false;
    f.hit_test(&mut input, &mut hits);
    assert_eq!(
        hits,
        vec![RawHitEvent::Click(EventSlot {
            tag: 2,
            arg_u64: 20
        })]
    );

    // Slider drag clamping
    let mut f2 = UiFrame::new(200.0, 40.0, 1.0);
    let sl_root = f2.push_node(UiNode {
        id: 1,
        kind: Kind::Row,
        ..UiNode::default()
    });
    let sl_ev = f2.push_event(EventSlot { tag: 5, arg_u64: 0 });
    let sl_idx = f2.push_slider(0.25);
    let _sl = f2.push_node(UiNode {
        parent: sl_root,
        id: 99,
        kind: Kind::Slider,
        w: 100.0,
        h: 20.0,
        payload_idx: sl_idx,
        event_idx: sl_ev,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HIT_DRAG,
        ..UiNode::default()
    });
    f2.layout(&mut tm);

    let mut sin = UiInputState {
        pointer_x: 75.0,
        pointer_y: 10.0,
        pointer_just_pressed: true,
        pointer_down: true,
        ..Default::default()
    };
    let mut shits = Vec::new();
    f2.hit_test(&mut sin, &mut shits);
    assert_eq!(
        shits,
        vec![RawHitEvent::Slider {
            slot: EventSlot { tag: 5, arg_u64: 0 },
            value: 0.75
        }]
    );
}

#[test]
fn codegen_compiles_track_row_aui() {
    let src = include_str!("../examples/track_row.aui");
    let generated = compile_to_rust(src, "examples/track_row.aui").expect("valid .aui");
    assert!(generated.contains("pub enum UiEvent"));
    assert!(generated.contains("PlayTrack { id: u64 }"));
    assert!(generated.contains("pub fn build_track_row(f: &mut UiFrame, parent: NodeIdx, track: &TrackView, is_playing: bool) -> NodeIdx"));
    assert!(generated.contains("Kind::Row"));
    assert!(generated.contains("Kind::Image"));
    assert!(generated.contains("Kind::Text"));
}

#[test]
fn font_atlas_shelf_packing_r8_and_dirty_flag() {
    use aur_ui::atlas::FontAtlas;

    let mut atlas = FontAtlas::new(128, 128);
    assert!(atlas.is_dirty());
    assert_eq!(atlas.pixels().len(), 128 * 128);

    let g_a = atlas.glyph_or_insert('A', 12.0);
    assert!(g_a.width > 0.0 && g_a.height > 0.0);
    assert!(g_a.u0 >= 0.0 && g_a.u1 <= 1.0 && g_a.u0 < g_a.u1);
    assert!(g_a.v0 >= 0.0 && g_a.v1 <= 1.0 && g_a.v0 < g_a.v1);
    assert!(!atlas.overflowed());

    // Single-channel R8 coverage buffer (1 byte/pixel).
    assert!(
        atlas.pixels().iter().any(|&cov| cov > 0),
        "expected non-zero coverage pixels for 'A'"
    );

    atlas.mark_clean();
    assert!(!atlas.is_dirty());

    // Cache hit stays clean.
    let g_a2 = atlas.glyph_or_insert('A', 12.0);
    assert_eq!(g_a, g_a2);
    assert!(!atlas.is_dirty());

    // New glyph marks dirty again.
    let g_b = atlas.glyph_or_insert('B', 12.0);
    assert!(atlas.is_dirty());
    assert_ne!((g_a.u0, g_a.v0), (g_b.u0, g_b.v0));
}

#[test]
fn emit_batches_with_atlas_emits_per_glyph_quads() {
    use aur_ui::atlas::FontAtlas;

    let mut atlas = FontAtlas::new(256, 256);
    let mut f = UiFrame::new(400.0, 60.0, 1.0);
    let root = f.push_node(UiNode {
        id: 1,
        kind: Kind::Row,
        ..UiNode::default()
    });
    let txt_idx = f.push_text("Hi A"); // 3 visible glyphs ('H', 'i', 'A'), 1 space skipped
    f.push_node(UiNode {
        parent: root,
        id: 2,
        kind: Kind::Text,
        font_size: 14.0,
        fg: 0xe6e6_ebff,
        payload_idx: txt_idx,
        flags: flags::HAS_TEXT,
        ..UiNode::default()
    });
    f.layout(&mut atlas);

    let out = f.emit_batches_with_atlas(&mut atlas);
    assert_eq!(out.batches.len(), 1); // coalesced under TEX_FONT_ATLAS + same scissor
    assert_eq!(out.batches[0].tex_id, TEX_FONT_ATLAS);
    assert_eq!(out.vertices.len(), 3 * 6);
    for chunk in out.vertices.chunks_exact(6) {
        assert_eq!(chunk[0].params[2], MODE_FONT_GLYPH);
        let [u0, v0] = chunk[0].tex_coord;
        let [u1, v1] = chunk[2].tex_coord;
        assert!(u0 < u1 && v0 < v1);
        assert!(u1 <= 1.0 && v1 <= 1.0);
    }
}

#[test]
fn renderer_loop_tracks_dirty_atlas_and_records_commands() {
    use aur_ui::atlas::FontAtlas;
    use aur_ui::renderer::{MockBackend, RecordedCmd, ZGraphicsRenderer};

    let mut atlas = FontAtlas::new(256, 256);
    let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
    renderer.set_opacity(0.9);
    let mut frame = UiFrame::new(640.0, 56.0, 2.0);

    let build = |f: &mut UiFrame, title: &str| {
        f.begin_frame(640.0, 56.0, 2.0);
        let row = f.push_node(UiNode {
            id: 1,
            kind: Kind::Row,
            h: 56.0,
            gap: 12.0,
            pad: [6.0, 12.0, 6.0, 12.0],
            bg: 0x2428_3bff,
            radius: 8.0,
            flags: flags::FIXED_H | flags::HAS_BG,
            ..UiNode::default()
        });
        let img = f.push_image(7);
        f.push_node(UiNode {
            parent: row,
            id: 2,
            kind: Kind::Image,
            w: 44.0,
            h: 44.0,
            payload_idx: img,
            flags: flags::FIXED_W | flags::FIXED_H | flags::HAS_IMAGE | flags::OPAQUE_IMAGE,
            ..UiNode::default()
        });
        let txt = f.push_text(title);
        f.push_node(UiNode {
            parent: row,
            id: 3,
            kind: Kind::Text,
            font_size: 14.0,
            fg: 0x7aa2_f7ff,
            payload_idx: txt,
            flags: flags::HAS_TEXT,
            ..UiNode::default()
        });
    };

    // Frame 1: atlas dirty -> upload once
    build(&mut frame, "Track");
    frame.layout(&mut atlas);
    let s1 = renderer.render_frame(&frame, &mut atlas).unwrap();
    assert!(s1.atlas_uploaded);
    assert_eq!(s1.batch_count, 3); // bg (TEX_NONE), image (7), text (TEX_FONT_ATLAS)
    assert_eq!(s1.draw_calls, 3);
    assert_eq!(renderer.backend.atlas_uploads, 1);

    let pc = renderer.backend.last_push_constants.unwrap();
    assert_eq!(pc.screen_width, 1280.0);
    assert_eq!(pc.screen_height, 112.0);
    assert!((pc.opacity - 0.9).abs() < 1e-6);

    assert!(renderer.backend.commands.iter().any(|c| matches!(
        c,
        RecordedCmd::UploadAtlas {
            width: 256,
            height: 256,
            byte_len: 65536
        }
    )));
    assert!(renderer
        .backend
        .commands
        .iter()
        .any(|c| matches!(c, RecordedCmd::BindPipeline)));
    assert!(renderer
        .backend
        .commands
        .iter()
        .any(|c| matches!(c, RecordedCmd::PushConstants(_))));
    assert_eq!(
        renderer.backend.commands.last(),
        Some(&RecordedCmd::EndFrame)
    );

    // Frame 2: same glyphs -> no atlas re-upload
    build(&mut frame, "Track");
    frame.layout(&mut atlas);
    let s2 = renderer.render_frame(&frame, &mut atlas).unwrap();
    assert!(!s2.atlas_uploaded);
    assert_eq!(renderer.backend.atlas_uploads, 1);

    // Frame 3: new glyph 'Z' -> atlas re-uploads once
    build(&mut frame, "TrackZ");
    frame.layout(&mut atlas);
    let s3 = renderer.render_frame(&frame, &mut atlas).unwrap();
    assert!(s3.atlas_uploaded);
    assert_eq!(renderer.backend.atlas_uploads, 2);
}

#[test]
fn custom_glyph_rasterizer_plugs_into_atlas() {
    use aur_ui::atlas::{FontAtlas, GlyphRasterizer, RasterizedGlyph};

    struct SolidBoxRasterizer;
    impl GlyphRasterizer for SolidBoxRasterizer {
        fn rasterize(&mut self, _ch: char, font_size: f32) -> RasterizedGlyph {
            let sz = font_size.round().max(4.0) as u32;
            RasterizedGlyph {
                width: sz,
                height: sz,
                bearing_x: 0.0,
                bearing_y: sz as f32,
                advance: (sz + 2) as f32,
                bitmap: vec![180; (sz * sz) as usize],
            }
        }
        fn line_metrics(&self, font_size: f32) -> (f32, f32) {
            (font_size, font_size * 1.2)
        }
    }

    let mut atlas = FontAtlas::with_rasterizer(64, 64, Box::new(SolidBoxRasterizer));
    let g = atlas.glyph_or_insert('x', 8.0);
    assert_eq!(g.width, 8.0);
    assert_eq!(g.advance, 10.0);
    assert!(atlas
        .pixels()
        .chunks_exact(4)
        .any(|px| px == [180, 180, 180, 180]));
}

#[test]
fn virtual_window_and_clamp_scroll_y_edge_cases() {
    use aur_ui::runtime::{clamp_scroll_y, virtual_window};

    // clamp_scroll_y edge cases
    assert_eq!(clamp_scroll_y(-20.0, 500.0, 200.0), 0.0);
    assert_eq!(clamp_scroll_y(120.0, 500.0, 200.0), 120.0);
    assert_eq!(clamp_scroll_y(400.0, 500.0, 200.0), 300.0);
    assert_eq!(clamp_scroll_y(50.0, 100.0, 200.0), 0.0); // content < viewport
    assert_eq!(clamp_scroll_y(f32::NAN, 500.0, 200.0), 0.0);
    assert_eq!(clamp_scroll_y(f32::INFINITY, 500.0, 200.0), 0.0);

    // virtual_window edge cases
    assert_eq!(virtual_window(0, 40.0, 0.0, 200.0, 2), 0..0);
    assert_eq!(virtual_window(10, 0.0, 0.0, 200.0, 2), 0..0);
    assert_eq!(virtual_window(10, -5.0, 0.0, 200.0, 2), 0..0);
    assert_eq!(virtual_window(10, 40.0, 0.0, 0.0, 2), 0..0);
    assert_eq!(virtual_window(100, 50.0, -30.0, 200.0, 2), 0..6);
    assert_eq!(virtual_window(100, 50.0, 250.0, 200.0, 1), 4..10);
    assert_eq!(virtual_window(100, 50.0, 5000.0, 200.0, 2), 100..100);
    assert_eq!(virtual_window(10, 50.0, 450.0, 200.0, 3), 6..10);
}

#[test]
fn scroll_container_offset_scissor_clipping_and_wheel_hit_test() {
    let mut f = UiFrame::new(300.0, 200.0, 1.0);
    let mut tm = CachedTextMeasurer::new();

    let scroll_ev = f.push_event(EventSlot {
        tag: 7,
        arg_u64: 42,
    });
    let scroll = f.push_node(UiNode {
        id: 100,
        kind: Kind::Scroll,
        w: 200.0,
        h: 100.0,
        pad: [10.0, 5.0, 10.0, 5.0],
        scroll_y: 40.0,
        event_idx: scroll_ev,
        flags: flags::FIXED_W | flags::FIXED_H | flags::CLIP | flags::HIT_SCROLL,
        ..UiNode::default()
    });
    let c0 = f.push_node(UiNode {
        parent: scroll,
        id: 101,
        kind: Kind::Box,
        w: 180.0,
        h: 60.0,
        bg: 0x3344_55ff,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HAS_BG,
        ..UiNode::default()
    });
    let c1 = f.push_node(UiNode {
        parent: scroll,
        id: 102,
        kind: Kind::Box,
        w: 180.0,
        h: 60.0,
        bg: 0x5566_77ff,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HAS_BG,
        ..UiNode::default()
    });
    let c2 = f.push_node(UiNode {
        parent: scroll,
        id: 103,
        kind: Kind::Box,
        w: 180.0,
        h: 60.0,
        bg: 0x7788_99ff,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HAS_BG,
        ..UiNode::default()
    });

    f.layout(&mut tm);

    // Child Y positions shifted by pad_top (10) - scroll_y (40) = -30.
    assert!((f.nodes[c0 as usize].y - (-30.0)).abs() < 0.01);
    assert!((f.nodes[c1 as usize].y - 30.0).abs() < 0.01);
    assert!((f.nodes[c2 as usize].y - 90.0).abs() < 0.01);

    // Children clipped to Scroll's content box (x=5, y=10, w=190, h=80).
    let n0 = f.nodes[c0 as usize];
    assert_eq!(
        (n0.clip_x, n0.clip_y, n0.clip_w, n0.clip_h),
        (5.0, 10.0, 190.0, 80.0)
    );

    let out = f.emit_batches();
    // c0 (y=-30..30) and c1 (y=30..90) overlap clip y=10..90; c2 (y=90..150) is culled.
    assert_eq!(out.batches.len(), 1); // coalesced under same scissor & TEX_NONE
    assert_eq!(out.batches[0].vertex_count, 12);
    assert_eq!(out.batches[0].scissor.x, 5);
    assert_eq!(out.batches[0].scissor.y, 10);
    assert_eq!(out.batches[0].scissor.w, 190);
    assert_eq!(out.batches[0].scissor.h, 80);

    // Wheel scroll event emitted on topmost HIT_SCROLL node under pointer.
    let mut input = UiInputState {
        pointer_x: 50.0,
        pointer_y: 50.0,
        scroll_delta_y: 25.0,
        ..Default::default()
    };
    let mut hits = Vec::new();
    f.hit_test(&mut input, &mut hits);
    assert_eq!(
        hits,
        vec![RawHitEvent::Scroll {
            slot: EventSlot {
                tag: 7,
                arg_u64: 42
            },
            delta_y: 25.0,
        }]
    );
    assert_eq!(f.scroll_offsets.get(&100).copied(), Some(25.0));
}

#[test]
fn text_input_focus_editing_utf8_and_caret_emission() {
    use aur_ui::atlas::FontAtlas;
    use aur_ui::runtime::{KeyEvent, TextInputState};

    let key = |keysym: u32| KeyEvent {
        scancode: 0,
        keysym,
        pressed: true,
        modifiers: 0,
    };

    // UTF-8 editing + navigation + submit/escape
    let mut state = TextInputState::new("Search...");
    let r1 = state.apply_input("héllo 🚀", &[]);
    assert!(r1.changed && !r1.submitted && !r1.escaped);
    assert_eq!(state.text, "héllo 🚀");
    assert_eq!(state.cursor, state.text.len());
    assert!(state.text.is_char_boundary(state.cursor));

    // Backspace deletes whole multibyte emoji
    let r2 = state.apply_input("", &[key(0xff08)]);
    assert!(r2.changed);
    assert_eq!(state.text, "héllo ");

    // Home, Right, Right -> between 'é' and 'l', then Delete removes 'l'
    state.apply_input("", &[key(0xff50), key(0xff53), key(0xff53), key(0xffff)]);
    assert_eq!(state.text, "hélo ");

    // End + Return + Escape
    let r3 = state.apply_input("", &[key(0xff57), key(0xff0d), key(0xff1b)]);
    assert_eq!(state.cursor, state.text.len());
    assert!(r3.submitted && r3.escaped);

    // Left + insert multibyte in middle
    state.apply_input("", &[key(0xff51)]);
    state.apply_input("ñ", &[]);
    assert_eq!(state.text, "héloñ ");

    // clear_frame_deltas preserves persistent state
    let mut input = UiInputState {
        pointer_x: 40.0,
        pointer_y: 20.0,
        pointer_down: true,
        pointer_just_pressed: true,
        pointer_just_released: true,
        scroll_delta_y: 12.0,
        active_id: 9,
        focused_id: 55,
        text_input: "abc".into(),
        key_events: vec![key(0xff0d)],
        ..Default::default()
    };
    input.clear_frame_deltas();
    assert_eq!(input.pointer_x, 40.0);
    assert_eq!(input.pointer_y, 20.0);
    assert!(input.pointer_down);
    assert_eq!(input.active_id, 9);
    assert_eq!(input.focused_id, 55);
    assert!(!input.pointer_just_pressed);
    assert!(!input.pointer_just_released);
    assert_eq!(input.scroll_delta_y, 0.0);
    assert!(input.text_input.is_empty());
    assert!(input.key_events.is_empty());

    // Focus/blur hit-testing
    let mut f = UiFrame::new(300.0, 120.0, 1.0);
    let mut atlas = FontAtlas::new(256, 256);
    let root = f.push_node(UiNode {
        id: 1,
        kind: Kind::Col,
        ..UiNode::default()
    });
    let ev_focus = f.push_event(EventSlot {
        tag: 3,
        arg_u64: 55,
    });
    let inp_payload = f.push_input(&state.text, &state.placeholder);
    f.push_node(UiNode {
        parent: root,
        id: 55,
        kind: Kind::Input,
        w: 200.0,
        h: 36.0,
        pad: [6.0, 8.0, 6.0, 8.0],
        bg: 0x2428_3bff,
        border_w: 1.0,
        border_color: 0x4148_68ff,
        fg: 0xe6e6_ebff,
        font_size: 14.0,
        payload_idx: inp_payload,
        event_idx: ev_focus,
        flags: flags::FIXED_W
            | flags::FIXED_H
            | flags::HAS_BG
            | flags::HAS_BORDER
            | flags::HIT_FOCUS
            | flags::FOCUSED,
        ..UiNode::default()
    });
    f.layout(&mut atlas);

    let mut fin = UiInputState {
        pointer_x: 50.0,
        pointer_y: 18.0,
        pointer_just_pressed: true,
        pointer_down: true,
        ..Default::default()
    };
    let mut hits = Vec::new();
    f.hit_test(&mut fin, &mut hits);
    assert_eq!(fin.focused_id, 55);
    assert_eq!(
        hits,
        vec![RawHitEvent::Focus(EventSlot {
            tag: 3,
            arg_u64: 55
        })]
    );

    // Caret quad emitted (2px wide MODE_ROUNDED_BOX) when FOCUSED is set
    let out = f.emit_batches_with_atlas(&mut atlas);
    let has_caret = out.vertices.chunks_exact(6).any(|q| {
        let w = q[1].position[0] - q[0].position[0];
        (w - 2.0).abs() < 0.01 && q[0].params[2] == MODE_ROUNDED_BOX
    });
    assert!(has_caret, "expected 2px focused caret quad");

    // Clicking outside clears focused_id
    fin.pointer_y = 90.0;
    fin.pointer_just_pressed = true;
    hits.clear();
    f.hit_test(&mut fin, &mut hits);
    assert_eq!(fin.focused_id, 0);

    // Empty input emits dimmer placeholder
    let mut fe = UiFrame::new(300.0, 120.0, 1.0);
    let p_empty = fe.push_input("", "Type here");
    fe.push_node(UiNode {
        id: 77,
        kind: Kind::Input,
        w: 200.0,
        h: 36.0,
        pad: [6.0, 8.0, 6.0, 8.0],
        fg: 0xffff_ffff,
        font_size: 14.0,
        payload_idx: p_empty,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HIT_FOCUS,
        ..UiNode::default()
    });
    fe.layout(&mut atlas);
    let out_e = fe.emit_batches();
    let placeholder_quad = out_e
        .vertices
        .chunks_exact(6)
        .find(|q| q[0].params[2] == MODE_FONT_GLYPH)
        .expect("placeholder quad");
    assert!(placeholder_quad[0].color[3] < 0.75);
}

#[test]
fn codegen_compiles_search_list_aui() {
    let src = include_str!("../examples/search_list.aui");
    let generated = compile_to_rust(src, "examples/search_list.aui").expect("valid .aui");
    assert!(generated.contains("pub enum UiEvent"));
    assert!(generated.contains("FocusSearch,"));
    assert!(generated.contains("ScrollResults { delta_y: f32 },"));
    assert!(generated.contains("SelectTrack { id: u64 },"));
    assert!(generated.contains("Kind::Input"));
    assert!(generated.contains("Kind::Scroll"));
    assert!(generated.contains("f.push_input(query, \"Search tracks...\")"));
    assert!(generated.contains("scroll_y: (scroll_y) as f32"));
    assert!(generated.contains("flags::HIT_FOCUS"));
    assert!(generated.contains("flags::HIT_SCROLL"));
    assert!(generated.contains("RawHitEvent::Focus"));
    assert!(generated.contains("RawHitEvent::Scroll"));
}

#[test]
fn codegen_compiles_auralis_shell_aui() {
    let src = include_str!("../examples/auralis_shell.aui");
    let generated =
        compile_to_rust(src, "examples/auralis_shell.aui").expect("valid auralis_shell.aui");
    assert!(generated.contains(
        "pub fn build_auralis_shell(f: &mut UiFrame, parent: NodeIdx, app: &ShellView) -> NodeIdx"
    ));
    for ev in [
        "SelectNav { id: u64 }",
        "SelectPlaylist { id: u64 }",
        "FocusSearch",
        "ClearSearch",
        "ScrollTracks { delta_y: f32 }",
        "PlayTrack { id: u64 }",
        "ToggleLike",
        "ToggleShuffle",
        "PrevTrack",
        "TogglePlayPause",
        "NextTrack",
        "ToggleRepeat",
        "SeekTo { value: f32 }",
        "SetVolume { value: f32 }",
    ] {
        assert!(generated.contains(ev), "missing generated event: {ev}");
    }
}

#[test]
fn anti_aliased_r8_grayscale_glyph_packs_losslessly() {
    use aur_ui::atlas::{FontAtlas, GlyphRasterizer, RasterizedGlyph};

    struct GrayscaleTestRasterizer;

    impl GlyphRasterizer for GrayscaleTestRasterizer {
        fn rasterize(&mut self, _ch: char, _font_size: f32) -> RasterizedGlyph {
            // 4x4 gradient containing subpixel/fractional R8 coverage values
            // across the full 0..=255 range (not just binary 0 or 255).
            let bitmap = vec![
                0, 32, 96, 128, 16, 64, 160, 192, 48, 112, 208, 224, 80, 144, 240, 255,
            ];
            RasterizedGlyph {
                width: 4,
                height: 4,
                bearing_x: 1.0,
                bearing_y: 4.0,
                advance: 6.0,
                bitmap,
            }
        }

        fn line_metrics(&self, font_size: f32) -> (f32, f32) {
            (font_size * 0.8, font_size * 1.25)
        }
    }

    let expected: [u8; 16] = [
        0, 32, 96, 128, 16, 64, 160, 192, 48, 112, 208, 224, 80, 144, 240, 255,
    ];

    let mut atlas = FontAtlas::with_rasterizer(32, 32, Box::new(GrayscaleTestRasterizer));
    let entry = atlas.glyph_or_insert('A', 16.0);
    assert!(!atlas.overflowed());
    assert_eq!(entry.width, 4.0);
    assert_eq!(entry.height, 4.0);
    assert_eq!(entry.bearing_x, 1.0);
    assert_eq!(entry.bearing_y, 4.0);
    assert_eq!(entry.advance, 6.0);

    // Atlas is 1 bpp (R8): total byte length == width * height.
    assert_eq!(
        atlas.pixels().len(),
        (atlas.width() * atlas.height()) as usize
    );

    let dst_x = (entry.u0 * atlas.width() as f32).round() as usize;
    let dst_y = (entry.v0 * atlas.height() as f32).round() as usize;
    let stride = atlas.width() as usize;

    let mut unpacked = Vec::with_capacity(16);
    for row in 0..4 {
        for col in 0..4 {
            unpacked.push(atlas.pixels()[(dst_y + row) * stride + dst_x + col]);
        }
    }
    assert_eq!(unpacked.as_slice(), &expected);
    assert!(unpacked.iter().any(|&v| v > 0 && v < 255));
}

#[test]
fn android_touch_drag_scroll_and_ime_visibility_transitions() {
    use aur_ui::atlas::FontAtlas;
    use aur_ui::runtime::{clamp_scroll_y, virtual_window, KeyEvent, TextInputState};
    use aur_ui::window::{ImeVisibilityTracker, XKB_KEY_ESCAPE};
    use aur_ui::zgraphics_abi::{
        ZG_TOUCH_ACTION_CANCEL, ZG_TOUCH_ACTION_DOWN, ZG_TOUCH_ACTION_MOVE, ZG_TOUCH_ACTION_UP,
    };

    assert_eq!(ZG_TOUCH_ACTION_DOWN, 0);
    assert_eq!(ZG_TOUCH_ACTION_UP, 1);
    assert_eq!(ZG_TOUCH_ACTION_MOVE, 2);
    assert_eq!(ZG_TOUCH_ACTION_CANCEL, 3);

    const TOTAL_ITEMS: usize = 50;
    const ROW_H: f32 = 40.0;
    const VIEWPORT_H: f32 = 160.0;
    const CONTENT_H: f32 = TOTAL_ITEMS as f32 * ROW_H;

    let mut scroll_y = 0.0f32;
    let mut drag_active = false;
    let mut last_y = 0.0f32;
    let mut dispatch_touch = |action: u32, y: f32, sy: &mut f32| match action {
        ZG_TOUCH_ACTION_DOWN => {
            drag_active = true;
            last_y = y;
        }
        ZG_TOUCH_ACTION_MOVE if drag_active => {
            // Finger moving up (negative dy) scrolls content down (positive scroll_y).
            let delta_scroll = last_y - y;
            last_y = y;
            *sy = clamp_scroll_y(*sy + delta_scroll, CONTENT_H, VIEWPORT_H);
        }
        ZG_TOUCH_ACTION_UP | ZG_TOUCH_ACTION_CANCEL => {
            drag_active = false;
        }
        _ => {}
    };

    // Initial virtual window
    let win0 = virtual_window(TOTAL_ITEMS, ROW_H, scroll_y, VIEWPORT_H, 1);
    assert_eq!(win0, 0..5);

    // Touch drag down then swipe up 240px -> scroll_y = 240, window shifts forward
    dispatch_touch(ZG_TOUCH_ACTION_DOWN, 300.0, &mut scroll_y);
    dispatch_touch(ZG_TOUCH_ACTION_MOVE, 180.0, &mut scroll_y);
    dispatch_touch(ZG_TOUCH_ACTION_MOVE, 60.0, &mut scroll_y);
    dispatch_touch(ZG_TOUCH_ACTION_UP, 60.0, &mut scroll_y);
    assert!((scroll_y - 240.0).abs() < 0.01);
    let win1 = virtual_window(TOTAL_ITEMS, ROW_H, scroll_y, VIEWPORT_H, 1);
    assert!(win1.start > win0.start && win1.end > win0.end);
    assert_eq!(win1, 5..11);

    // Overscroll past bottom clamps to content_h - viewport_h
    dispatch_touch(ZG_TOUCH_ACTION_DOWN, 2000.0, &mut scroll_y);
    dispatch_touch(ZG_TOUCH_ACTION_MOVE, -500.0, &mut scroll_y);
    dispatch_touch(ZG_TOUCH_ACTION_CANCEL, -500.0, &mut scroll_y);
    assert!((scroll_y - (CONTENT_H - VIEWPORT_H)).abs() < 0.01);

    // Build Kind::Input + Kind::Scroll frame and verify IME visibility transitions
    let mut atlas = FontAtlas::new(256, 256);
    let mut ime = ImeVisibilityTracker::new();
    let mut search = TextInputState::new("Search...");
    let mut input = UiInputState::default();
    let mut hits = Vec::new();

    let build_scene = |f: &mut UiFrame, text: &str, focused: bool, sy: f32| {
        f.begin_frame(320.0, 220.0, 1.0);
        let root = f.push_node(UiNode {
            id: 1,
            kind: Kind::Col,
            gap: 8.0,
            ..UiNode::default()
        });
        let inp_payload = f.push_input(text, "Search...");
        let inp_ev = f.push_event(EventSlot {
            tag: 1,
            arg_u64: 10,
        });
        f.push_node(UiNode {
            parent: root,
            id: 10,
            kind: Kind::Input,
            w: 300.0,
            h: 36.0,
            payload_idx: inp_payload,
            event_idx: inp_ev,
            flags: flags::FIXED_W
                | flags::FIXED_H
                | flags::HIT_FOCUS
                | if focused { flags::FOCUSED } else { 0 },
            ..UiNode::default()
        });
        let scroll = f.push_node(UiNode {
            parent: root,
            id: 20,
            kind: Kind::Scroll,
            w: 300.0,
            h: VIEWPORT_H,
            scroll_y: sy,
            flags: flags::FIXED_W | flags::FIXED_H | flags::CLIP | flags::HIT_SCROLL,
            ..UiNode::default()
        });
        for i in 0..4u64 {
            f.push_node(UiNode {
                parent: scroll,
                id: 100 + i,
                kind: Kind::Box,
                w: 300.0,
                h: ROW_H,
                flags: flags::FIXED_W | flags::FIXED_H,
                ..UiNode::default()
            });
        }
    };

    let mut frame = UiFrame::new(320.0, 220.0, 1.0);

    // 1. Tap Kind::Input -> focus -> IME show transition
    input.clear_frame_deltas();
    input.pointer_x = 100.0;
    input.pointer_y = 18.0;
    input.pointer_down = true;
    input.pointer_just_pressed = true;
    build_scene(&mut frame, &search.text, false, scroll_y);
    frame.layout(&mut atlas);
    frame.hit_test(&mut input, &mut hits);
    assert_eq!(input.focused_id, 10);
    assert_eq!(ime.sync_ime_visibility(input.focused_id != 0), Some(true));

    // 2. Stay focused -> no-op
    assert_eq!(ime.sync_ime_visibility(input.focused_id != 0), None);

    // 3. Tap outside -> blur -> IME hide transition
    input.clear_frame_deltas();
    input.pointer_x = 100.0;
    input.pointer_y = 120.0;
    input.pointer_down = true;
    input.pointer_just_pressed = true;
    build_scene(&mut frame, &search.text, true, scroll_y);
    frame.layout(&mut atlas);
    hits.clear();
    frame.hit_test(&mut input, &mut hits);
    assert_eq!(input.focused_id, 0);
    assert_eq!(ime.sync_ime_visibility(input.focused_id != 0), Some(false));

    // 4. Tap Kind::Input again, then Escape -> hide transition
    input.clear_frame_deltas();
    input.pointer_x = 100.0;
    input.pointer_y = 18.0;
    input.pointer_down = true;
    input.pointer_just_pressed = true;
    build_scene(&mut frame, &search.text, false, scroll_y);
    frame.layout(&mut atlas);
    hits.clear();
    frame.hit_test(&mut input, &mut hits);
    assert_eq!(input.focused_id, 10);
    assert_eq!(ime.sync_ime_visibility(input.focused_id != 0), Some(true));

    let res = search.apply_input(
        "q",
        &[KeyEvent {
            scancode: 1,
            keysym: XKB_KEY_ESCAPE,
            pressed: true,
            modifiers: 0,
        }],
    );
    assert!(res.escaped);
    if res.escaped {
        input.focused_id = 0;
    }
    assert_eq!(ime.sync_ime_visibility(input.focused_id != 0), Some(false));
    assert_eq!(ime.transition_count(), 4);
}
