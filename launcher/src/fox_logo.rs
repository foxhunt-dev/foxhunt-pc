//! 14-polygon geometric low-poly sunset-copper emblem, rendered natively as vector geometry
//! with subtle feathered copper glow and rasterized to a 64x64 taskbar/window icon.

use egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, epaint::PathShape};

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// Paint the low-poly emblem inside `rect` (preserving 1:1 aspect ratio).
pub fn paint(painter: &Painter, rect: Rect, glow: bool) {
    let side = rect.width().min(rect.height());
    let origin = Pos2::new(
        rect.center().x - side * 0.5,
        rect.center().y - side * 0.5,
    );
    let pt = |x: f32, y: f32| Pos2::new(origin.x + (x / 200.0) * side, origin.y + (y / 200.0) * side);

    if glow {
        let steps = 16;
        for i in 0..steps {
            let t = 1.0 - (i as f32 / steps as f32);
            let radius = side * (0.28 + 0.44 * t);
            let alpha = ((1.0 - t * 0.72) * 3.5).round() as u8;
            painter.circle_filled(
                rect.center(),
                radius,
                Color32::from_rgba_unmultiplied(0xe7, 0x86, 0x46, alpha.max(1)),
            );
        }
    }

    let poly = |pts: &[(f32, f32)], fill: Color32| {
        let vertices: Vec<Pos2> = pts.iter().map(|&(x, y)| pt(x, y)).collect();
        painter.add(Shape::Path(PathShape::convex_polygon(vertices, fill, Stroke::NONE)));
    };

    poly(&[(8.0, 8.0), (23.0, 113.0), (65.0, 61.0)], rgb(0xff, 0xb7, 0x7a));
    poly(&[(8.0, 8.0), (65.0, 61.0), (100.0, 49.0)], rgb(0xc8, 0x5d, 0x33));
    poly(&[(192.0, 8.0), (177.0, 113.0), (135.0, 61.0)], rgb(0xe1, 0x80, 0x46));
    poly(&[(192.0, 8.0), (135.0, 61.0), (100.0, 49.0)], rgb(0xa4, 0x42, 0x28));

    poly(&[(23.0, 113.0), (65.0, 61.0), (100.0, 99.0), (62.0, 144.0)], rgb(0xdb, 0x78, 0x44));
    poly(&[(177.0, 113.0), (135.0, 61.0), (100.0, 99.0), (138.0, 144.0)], rgb(0xb7, 0x56, 0x31));
    poly(&[(65.0, 61.0), (100.0, 49.0), (135.0, 61.0), (100.0, 99.0)], rgb(0xef, 0x9d, 0x60));

    poly(&[(23.0, 113.0), (62.0, 144.0), (100.0, 192.0), (39.0, 144.0)], rgb(0xa7, 0x49, 0x2d));
    poly(&[(177.0, 113.0), (138.0, 144.0), (100.0, 192.0), (161.0, 144.0)], rgb(0xda, 0x79, 0x3f));
    poly(&[(62.0, 144.0), (100.0, 99.0), (138.0, 144.0), (100.0, 192.0)], rgb(0xff, 0xc1, 0x8a));

    poly(&[(37.0, 105.0), (83.0, 115.0), (68.0, 130.0)], rgb(0x11, 0x12, 0x16));
    poly(&[(163.0, 105.0), (117.0, 115.0), (132.0, 130.0)], rgb(0x11, 0x12, 0x16));

    poly(&[(45.0, 111.0), (74.0, 118.0), (65.0, 122.0)], rgb(0xff, 0xdf, 0xb1));
    poly(&[(155.0, 111.0), (126.0, 118.0), (135.0, 122.0)], rgb(0xff, 0xdf, 0xb1));

    poly(&[(87.0, 169.0), (113.0, 169.0), (100.0, 185.0)], rgb(0x20, 0x16, 0x12));
}

pub fn widget(ui: &mut egui::Ui, size: f32, glow: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    paint(ui.painter(), rect, glow);
}

/// Rasterizes the 14-facet emblem onto a sharp 64x64 RGBA taskbar/window icon.
pub fn window_icon() -> egui::IconData {
    const SIZE: usize = 64;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    let tris: &[([(f32, f32); 3], [u8; 3])] = &[
        ([(8.0, 8.0), (23.0, 113.0), (65.0, 61.0)], [0xff, 0xb7, 0x7a]),
        ([(8.0, 8.0), (65.0, 61.0), (100.0, 49.0)], [0xc8, 0x5d, 0x33]),
        ([(192.0, 8.0), (177.0, 113.0), (135.0, 61.0)], [0xe1, 0x80, 0x46]),
        ([(192.0, 8.0), (135.0, 61.0), (100.0, 49.0)], [0xa4, 0x42, 0x28]),
        ([(23.0, 113.0), (65.0, 61.0), (100.0, 99.0)], [0xdb, 0x78, 0x44]),
        ([(23.0, 113.0), (100.0, 99.0), (62.0, 144.0)], [0xdb, 0x78, 0x44]),
        ([(177.0, 113.0), (135.0, 61.0), (100.0, 99.0)], [0xb7, 0x56, 0x31]),
        ([(177.0, 113.0), (100.0, 99.0), (138.0, 144.0)], [0xb7, 0x56, 0x31]),
        ([(65.0, 61.0), (100.0, 49.0), (135.0, 61.0)], [0xef, 0x9d, 0x60]),
        ([(65.0, 61.0), (135.0, 61.0), (100.0, 99.0)], [0xef, 0x9d, 0x60]),
        ([(23.0, 113.0), (62.0, 144.0), (100.0, 192.0)], [0xa7, 0x49, 0x2d]),
        ([(23.0, 113.0), (100.0, 192.0), (39.0, 144.0)], [0xa7, 0x49, 0x2d]),
        ([(177.0, 113.0), (138.0, 144.0), (100.0, 192.0)], [0xda, 0x79, 0x3f]),
        ([(177.0, 113.0), (100.0, 192.0), (161.0, 144.0)], [0xda, 0x79, 0x3f]),
        ([(62.0, 144.0), (100.0, 99.0), (138.0, 144.0)], [0xff, 0xc1, 0x8a]),
        ([(62.0, 144.0), (138.0, 144.0), (100.0, 192.0)], [0xff, 0xc1, 0x8a]),
        ([(37.0, 105.0), (83.0, 115.0), (68.0, 130.0)], [0x11, 0x12, 0x16]),
        ([(163.0, 105.0), (117.0, 115.0), (132.0, 130.0)], [0x11, 0x12, 0x16]),
        ([(45.0, 111.0), (74.0, 118.0), (65.0, 122.0)], [0xff, 0xdf, 0xb1]),
        ([(155.0, 111.0), (126.0, 118.0), (135.0, 122.0)], [0xff, 0xdf, 0xb1]),
        ([(87.0, 169.0), (113.0, 169.0), (100.0, 185.0)], [0x20, 0x16, 0x12]),
    ];

    let in_tri = |px: f32, py: f32, [a, b, c]: [(f32, f32); 3]| -> bool {
        let s1 = (px - b.0) * (a.1 - b.1) - (a.0 - b.0) * (py - b.1);
        let s2 = (px - c.0) * (b.1 - c.1) - (b.0 - c.0) * (py - c.1);
        let s3 = (px - a.0) * (c.1 - a.1) - (c.0 - a.0) * (py - a.1);
        let has_neg = s1 < 0.0 || s2 < 0.0 || s3 < 0.0;
        let has_pos = s1 > 0.0 || s2 > 0.0 || s3 > 0.0;
        !(has_neg && has_pos)
    };

    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut acc = [0u32; 3];
            for sy in 0..2 {
                for sx in 0..2 {
                    let u = (x as f32 + (sx as f32 + 0.5) * 0.5) / SIZE as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) * 0.5) / SIZE as f32;
                    let fx = (u - 0.1) / 0.8 * 200.0;
                    let fy = (v - 0.1) / 0.8 * 200.0;
                    let mut col = if x == 0 || y == 0 || x == SIZE - 1 || y == SIZE - 1 {
                        [0x2a, 0x2c, 0x38]
                    } else {
                        [0x0b, 0x0c, 0x12]
                    };
                    for &(tri, rgb) in tris {
                        if in_tri(fx, fy, tri) {
                            col = rgb;
                        }
                    }
                    acc[0] += u32::from(col[0]);
                    acc[1] += u32::from(col[1]);
                    acc[2] += u32::from(col[2]);
                }
            }
            let idx = (y * SIZE + x) * 4;
            rgba[idx] = (acc[0] / 4) as u8;
            rgba[idx + 1] = (acc[1] / 4) as u8;
            rgba[idx + 2] = (acc[2] / 4) as u8;
            rgba[idx + 3] = 255;
        }
    }

    egui::IconData {
        rgba,
        width: SIZE as u32,
        height: SIZE as u32,
    }
}
