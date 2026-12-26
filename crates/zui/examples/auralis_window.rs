//! Auralis window example demonstrating `WindowEventQueue` (default headless
//! 3-frame dry-run with `MockBackend`) and `ZgWindowRunner` (`--features link-zgraphics`).

use zui::atlas::FontAtlas;
use zui::runtime::{flags, Kind, UiFrame, UiNode};
use zui::window::{WindowEvent, XKB_KEY_BACKSPACE};

fn build_auralis_demo(f: &mut UiFrame, text: &str, click_count: u32) {
    let root = f.push_node(UiNode {
        id: f.hash_id(0, 1),
        kind: Kind::Col,
        gap: 12.0,
        pad: [20.0, 20.0, 20.0, 20.0],
        bg: 0x1619_22ff,
        flags: flags::HAS_BG,
        ..UiNode::default()
    });

    let title = format!("Auralis Window Demo — input: \"{text}\"");
    let title_idx = f.push_text(&title);
    f.push_node(UiNode {
        parent: root,
        id: f.hash_id(1, 2),
        kind: Kind::Text,
        font_size: 18.0,
        fg: 0xe6e6_ebff,
        payload_idx: title_idx,
        flags: flags::HAS_TEXT,
        ..UiNode::default()
    });

    let label = format!("Clicks: {click_count}");
    let btn_idx = f.push_text(&label);
    let btn = f.push_node(UiNode {
        parent: root,
        id: f.hash_id(1, 3),
        kind: Kind::Row,
        h: 40.0,
        pad: [10.0, 16.0, 10.0, 16.0],
        radius: 8.0,
        bg: 0x2428_3bff,
        flags: flags::FIXED_H | flags::HAS_BG | flags::HIT_CLICK,
        ..UiNode::default()
    });
    f.push_node(UiNode {
        parent: btn,
        id: f.hash_id(1, 4),
        kind: Kind::Text,
        font_size: 14.0,
        fg: 0x7aa2_f7ff,
        payload_idx: btn_idx,
        flags: flags::HAS_TEXT,
        ..UiNode::default()
    });
}

fn apply_events(events: &[WindowEvent], text: &mut String, click_count: &mut u32) {
    for ev in events {
        match ev {
            WindowEvent::TextInput(s) => text.push_str(s),
            WindowEvent::Key {
                keysym: XKB_KEY_BACKSPACE,
                pressed: true,
                ..
            } => {
                text.pop();
            }
            WindowEvent::PointerButton { pressed: true, .. } => {
                *click_count += 1;
            }
            _ => {}
        }
    }
}

#[cfg(not(feature = "link-zgraphics"))]
fn main() {
    use zui::renderer::{MockBackend, ZGraphicsRenderer};
    use zui::runtime::UiInputState;
    use zui::window::{WindowConfig, WindowEventQueue};

    let cfg = WindowConfig::default();
    let mut width = cfg.width;
    let mut height = cfg.height;
    let mut atlas = FontAtlas::new(512, 512);
    let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
    renderer.set_clear_color(cfg.clear_rgba);
    let mut frame = UiFrame::new(width as f32, height as f32, 1.0);
    let mut input = UiInputState::default();
    let mut queue = WindowEventQueue::new();
    let mut text = String::new();
    let mut click_count = 0u32;

    for i in 1..=3 {
        match i {
            1 => {
                queue.push(WindowEvent::Resize {
                    width: 1280,
                    height: 720,
                });
            }
            2 => {
                queue.push(WindowEvent::TextInput(String::from("Auralis")));
                queue.push(WindowEvent::Key {
                    scancode: 14,
                    keysym: XKB_KEY_BACKSPACE,
                    pressed: true,
                    modifiers: 0,
                });
            }
            3 => {
                queue.push(WindowEvent::PointerMove { x: 100.0, y: 40.0 });
                queue.push(WindowEvent::PointerButton {
                    x: 100.0,
                    y: 40.0,
                    button: 272,
                    pressed: true,
                });
                queue.push(WindowEvent::PointerButton {
                    x: 100.0,
                    y: 40.0,
                    button: 272,
                    pressed: false,
                });
            }
            _ => {}
        }

        let events = queue.drain_into_input(&mut input);
        for ev in &events {
            if let WindowEvent::Resize {
                width: w,
                height: h,
            } = *ev
            {
                width = w;
                height = h;
            }
        }
        apply_events(&events, &mut text, &mut click_count);

        frame.begin_frame(width as f32, height as f32, 1.0);
        build_auralis_demo(&mut frame, &text, click_count);
        frame.layout(&mut atlas);

        let stats = renderer
            .render_frame(&frame, &mut atlas)
            .expect("render_frame succeeds");
        println!(
            "frame {i}: size={width}x{height} text=\"{text}\" clicks={click_count} \
             atlas_uploaded={} vertices={} batches={} draws={} ptr=({:.0},{:.0})",
            stats.atlas_uploaded,
            stats.vertex_count,
            stats.batch_count,
            stats.draw_calls,
            input.pointer_x,
            input.pointer_y,
        );
    }
}

#[cfg(feature = "link-zgraphics")]
fn main() {
    use std::env;
    use std::fs;
    use zui::window::{WindowConfig, ZgWindowRunner};

    let mut args = env::args().skip(1);
    let vert_path = args.next().unwrap_or_else(|| {
        eprintln!("usage: auralis_window <ui_sdf.vert.spv> <ui_sdf.frag.spv>");
        std::process::exit(2);
    });
    let frag_path = args.next().unwrap_or_else(|| {
        eprintln!("usage: auralis_window <ui_sdf.vert.spv> <ui_sdf.frag.spv>");
        std::process::exit(2);
    });

    let vert_spv = fs::read(&vert_path).expect("failed to read vertex SPIR-V");
    let frag_spv = fs::read(&frag_path).expect("failed to read fragment SPIR-V");

    let mut atlas = FontAtlas::new(512, 512);
    let mut runner = ZgWindowRunner::open(WindowConfig::default(), &vert_spv, &frag_spv)
        .expect("failed to open z-graphics window");

    let mut text = String::new();
    let mut click_count = 0u32;

    runner
        .run(&mut atlas, |frame, events, _scale| {
            apply_events(events, &mut text, &mut click_count);
            build_auralis_demo(frame, &text, click_count);
        })
        .expect("window loop failed");
}
