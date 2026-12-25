use zui::codegen::compile_to_rust;
use zui::runtime::{
    flags, CachedTextMeasurer, EventSlot, Kind, RawHitEvent, UiFrame, UiInputState, UiNode,
    TEX_FONT_ATLAS, TEX_NONE,
};
use zui::zgraphics_abi::{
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
    let ev_back = f.push_event(EventSlot { tag: 1, arg_u64: 10 });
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
    let ev_front = f.push_event(EventSlot { tag: 2, arg_u64: 20 });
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
    assert_eq!(hits, vec![RawHitEvent::Click(EventSlot { tag: 2, arg_u64: 20 })]);

    // Slider drag clamping
    let mut f2 = UiFrame::new(200.0, 40.0, 1.0);
    let sl_root = f2.push_node(UiNode { id: 1, kind: Kind::Row, ..UiNode::default() });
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
    assert_eq!(shits, vec![RawHitEvent::Slider { slot: EventSlot { tag: 5, arg_u64: 0 }, value: 0.75 }]);
}

#[test]
fn codegen_compiles_track_row_zui() {
    let src = include_str!("../examples/track_row.zui");
    let generated = compile_to_rust(src, "examples/track_row.zui").expect("valid .zui");
    assert!(generated.contains("pub enum UiEvent"));
    assert!(generated.contains("PlayTrack { id: u64 }"));
    assert!(generated.contains("pub fn build_track_row(f: &mut UiFrame, parent: NodeIdx, track: &TrackView, is_playing: bool) -> NodeIdx"));
    assert!(generated.contains("Kind::Row"));
    assert!(generated.contains("Kind::Image"));
    assert!(generated.contains("Kind::Text"));
}
