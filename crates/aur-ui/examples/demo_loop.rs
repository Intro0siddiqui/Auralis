//! Minimal demo wiring a `track_row.aui`-equivalent view, `FontAtlas`, and
//! `ZGraphicsRenderer` (using `MockBackend` by default so it runs headlessly).

use aur_ui::atlas::FontAtlas;
use aur_ui::renderer::{MockBackend, ZGraphicsRenderer};
use aur_ui::runtime::{flags, Kind, UiFrame, UiNode};

struct TrackView<'a> {
    id: u64,
    cover_tex: u32,
    title: &'a str,
    artist: &'a str,
    duration: &'a str,
}

fn build_track_row(f: &mut UiFrame, track: &TrackView<'_>, is_playing: bool) {
    let bg = if is_playing {
        0x2428_3bffu32
    } else {
        0x0000_0000u32
    };
    let title_fg = if is_playing {
        0x7aa2_f7ffu32
    } else {
        0xe6e6_ebffu32
    };

    let row = f.push_node(UiNode {
        id: f.hash_id(0, track.id),
        kind: Kind::Row,
        h: 56.0,
        gap: 12.0,
        pad: [6.0, 12.0, 6.0, 12.0],
        radius: 8.0,
        bg,
        flags: flags::FIXED_H | flags::HAS_BG | flags::HIT_CLICK,
        ..UiNode::default()
    });

    let img_idx = f.push_image(track.cover_tex);
    f.push_node(UiNode {
        parent: row,
        id: f.hash_id(track.id, 1),
        kind: Kind::Image,
        w: 44.0,
        h: 44.0,
        radius: 6.0,
        payload_idx: img_idx,
        flags: flags::FIXED_W | flags::FIXED_H | flags::HAS_IMAGE | flags::OPAQUE_IMAGE,
        ..UiNode::default()
    });

    let col = f.push_node(UiNode {
        parent: row,
        id: f.hash_id(track.id, 2),
        kind: Kind::Col,
        grow: 1.0,
        gap: 2.0,
        ..UiNode::default()
    });

    let title_idx = f.push_text(track.title);
    f.push_node(UiNode {
        parent: col,
        id: f.hash_id(track.id, 3),
        kind: Kind::Text,
        font_size: 14.0,
        fg: title_fg,
        payload_idx: title_idx,
        flags: flags::HAS_TEXT,
        ..UiNode::default()
    });

    let artist_idx = f.push_text(track.artist);
    f.push_node(UiNode {
        parent: col,
        id: f.hash_id(track.id, 4),
        kind: Kind::Text,
        font_size: 12.0,
        fg: 0x9aa5_ceff,
        payload_idx: artist_idx,
        flags: flags::HAS_TEXT,
        ..UiNode::default()
    });

    let dur_idx = f.push_text(track.duration);
    f.push_node(UiNode {
        parent: row,
        id: f.hash_id(track.id, 5),
        kind: Kind::Text,
        font_size: 12.0,
        fg: 0x565f_89ff,
        payload_idx: dur_idx,
        flags: flags::HAS_TEXT,
        ..UiNode::default()
    });
}

fn main() {
    let mut atlas = FontAtlas::new(512, 512);
    let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
    let mut frame = UiFrame::new(640.0, 56.0, 1.0);

    let track = TrackView {
        id: 42,
        cover_tex: 7,
        title: "Midnight Signal",
        artist: "Auralis Quartet",
        duration: "03:48",
    };

    for i in 1..=2 {
        frame.begin_frame(640.0, 56.0, 1.0);
        build_track_row(&mut frame, &track, true);
        frame.layout(&mut atlas);

        let stats = renderer
            .render_frame(&frame, &mut atlas)
            .expect("render_frame succeeds");
        println!(
            "frame {i}: atlas_uploaded={} vertices={} batches={} draws={} glyphs_cached={}",
            stats.atlas_uploaded,
            stats.vertex_count,
            stats.batch_count,
            stats.draw_calls,
            atlas.glyph_count(),
        );
    }
}
