//! Значок трея на время скачивания обновления: вокруг иконки рисуется кольцо прогресса,
//! заполняющееся по мере загрузки, и бегущая по нему «искра» с хвостом. Для цветного значка
//! кольцо цветное, для монохромных — строго в цвет самого значка, чтобы не ломать тему панели.

use std::f32::consts::{PI, TAU};

use image::imageops::FilterType;
use image::RgbaImage;

pub const SIZE: u32 = 64;
pub const PROGRESS_FRAMES: u8 = 24;

const CENTER: f32 = SIZE as f32 / 2.0;
const BASE_SIZE: u32 = 48;
const RING_RADIUS: f32 = 27.4;
const RING_WIDTH: f32 = 4.6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Color,
    Light,
    Dark,
}

fn base_rgb(style: Style) -> [f32; 3] {
    match style {
        Style::Light => [252.0, 252.0, 252.0],
        Style::Dark => [35.0, 38.0, 41.0],
        Style::Color => [255.0, 79.0, 139.0],
    }
}

fn track_rgb(style: Style) -> [f32; 3] {
    match style {
        Style::Color => [139.0, 123.0, 255.0],
        Style::Light => base_rgb(style),
        Style::Dark => base_rgb(style),
    }
}

/// Палитра цветного кольца: розовый → фиолетовый → бирюзовый → розовый.
fn palette(t: f32) -> [f32; 3] {
    let stops = [
        (0.0, [255.0, 79.0, 139.0]),
        (0.45, [139.0, 123.0, 255.0]),
        (0.75, [31.0, 191.0, 132.0]),
        (1.0, [255.0, 79.0, 139.0]),
    ];
    let t = t.rem_euclid(1.0);
    for pair in stops.windows(2) {
        let (a, ca) = pair[0];
        let (b, cb) = pair[1];
        if t >= a && t <= b {
            let k = (t - a) / (b - a).max(f32::EPSILON);
            return [
                ca[0] + (cb[0] - ca[0]) * k,
                ca[1] + (cb[1] - ca[1]) * k,
                ca[2] + (cb[2] - ca[2]) * k,
            ];
        }
    }
    stops[0].1
}

fn arc_rgb(style: Style, fraction: f32) -> [f32; 3] {
    match style {
        Style::Color => palette(fraction),
        _ => base_rgb(style),
    }
}

fn lightened(rgb: [f32; 3], amount: f32) -> [f32; 3] {
    [
        rgb[0] + (255.0 - rgb[0]) * amount,
        rgb[1] + (255.0 - rgb[1]) * amount,
        rgb[2] + (255.0 - rgb[2]) * amount,
    ]
}

fn blend(canvas: &mut [u8], x: u32, y: u32, rgb: [f32; 3], alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let alpha = alpha.clamp(0.0, 1.0);
    let index = ((y * SIZE + x) * 4) as usize;
    let dst_alpha = canvas[index + 3] as f32 / 255.0;
    let out_alpha = alpha + dst_alpha * (1.0 - alpha);
    if out_alpha <= 0.0 {
        return;
    }
    for (offset, channel) in rgb.iter().enumerate() {
        let dst = canvas[index + offset] as f32;
        let value = (channel * alpha + dst * dst_alpha * (1.0 - alpha)) / out_alpha;
        canvas[index + offset] = value.round().clamp(0.0, 255.0) as u8;
    }
    canvas[index + 3] = (out_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn angle_fraction(dx: f32, dy: f32) -> f32 {
    // 0 — верх кольца, дальше по часовой стрелке.
    ((dy.atan2(dx) + PI / 2.0) / TAU).rem_euclid(1.0)
}

fn circle(canvas: &mut [u8], cx: f32, cy: f32, radius: f32, rgb: [f32; 3], alpha: f32) {
    let min_x = (cx - radius - 1.0).floor().max(0.0) as i32;
    let max_x = (cx + radius + 1.0).ceil().min(SIZE as f32 - 1.0) as i32;
    let min_y = (cy - radius - 1.0).floor().max(0.0) as i32;
    let max_y = (cy + radius + 1.0).ceil().min(SIZE as f32 - 1.0) as i32;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let distance = (dx * dx + dy * dy).sqrt();
            let coverage = (radius + 0.5 - distance).clamp(0.0, 1.0);
            blend(canvas, x as u32, y as u32, rgb, coverage * alpha);
        }
    }
}

/// Кадр иконки трея с кольцом прогресса `percent` (0–100), стилем оформления и фазой анимации.
/// Возвращает RGBA 64×64 или `None`, если исходный PNG не удалось декодировать.
pub fn progress_frame(base_png: &[u8], style: Style, percent: u8, phase: u8) -> Option<Vec<u8>> {
    let base = image::load_from_memory(base_png).ok()?.to_rgba8();
    let scaled = image::imageops::resize(&base, BASE_SIZE, BASE_SIZE, FilterType::Lanczos3);
    let mut canvas = vec![0u8; (SIZE * SIZE * 4) as usize];
    let offset = (SIZE - BASE_SIZE) / 2;
    copy_base(&mut canvas, &scaled, offset);

    let percent = percent.min(100);
    let fraction = percent as f32 / 100.0;
    let edge = 0.9 / (TAU * RING_RADIUS);
    let track = track_rgb(style);

    // Дорожка кольца и заполненная дуга прогресса.
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 + 0.5 - CENTER;
            let dy = y as f32 + 0.5 - CENTER;
            let distance = (dx * dx + dy * dy).sqrt();
            let ring = (RING_WIDTH / 2.0 + 0.5 - (distance - RING_RADIUS).abs()).clamp(0.0, 1.0);
            if ring <= 0.0 {
                continue;
            }
            blend(&mut canvas, x, y, track, ring * 0.26);
            if percent == 0 {
                continue;
            }
            if percent >= 100 {
                blend(&mut canvas, x, y, arc_rgb(style, angle_fraction(dx, dy)), ring);
                continue;
            }
            let f = angle_fraction(dx, dy);
            let angular = (f / edge).clamp(0.0, 1.0).min(((fraction - f) / edge).clamp(0.0, 1.0));
            if angular > 0.0 {
                blend(&mut canvas, x, y, arc_rgb(style, f), ring * angular);
            }
        }
    }

    // Скруглённые концы дуги и точка в начале прогресса.
    if percent > 0 {
        let top = [CENTER, CENTER - RING_RADIUS];
        circle(&mut canvas, top[0], top[1], RING_WIDTH / 2.0, arc_rgb(style, 0.0), 1.0);
        if percent < 100 {
            let angle = -PI / 2.0 + fraction * TAU;
            let end = [CENTER + angle.cos() * RING_RADIUS, CENTER + angle.sin() * RING_RADIUS];
            circle(&mut canvas, end[0], end[1], RING_WIDTH / 2.0, arc_rgb(style, fraction), 1.0);
        }
    }

    // Бегущая по кольцу искра с пульсацией и хвостом: движение видно, даже если загрузка замерла.
    let frame = phase % PROGRESS_FRAMES;
    let phase_fraction = frame as f32 / PROGRESS_FRAMES as f32;
    let pulse = 0.5 + 0.5 * (phase_fraction * TAU).sin();
    let angle = -PI / 2.0 + phase_fraction * TAU;
    let head = [CENTER + angle.cos() * RING_RADIUS, CENTER + angle.sin() * RING_RADIUS];
    let head_rgb = match style {
        Style::Color => lightened(palette(phase_fraction), 0.35),
        _ => base_rgb(style),
    };
    circle(&mut canvas, head[0], head[1], 4.2 + 0.7 * pulse, head_rgb, 0.18 + 0.10 * pulse);
    for (step, radius, alpha) in [(0.20, 2.0, 0.55), (0.38, 1.6, 0.28)] {
        let tail_angle = angle - step;
        let tail = [
            CENTER + tail_angle.cos() * RING_RADIUS,
            CENTER + tail_angle.sin() * RING_RADIUS,
        ];
        circle(&mut canvas, tail[0], tail[1], radius, arc_rgb(style, phase_fraction - step / TAU), alpha);
    }
    circle(&mut canvas, head[0], head[1], 2.8 + 0.35 * pulse, head_rgb, 1.0);
    Some(canvas)
}

fn copy_base(canvas: &mut [u8], scaled: &RgbaImage, offset: u32) {
    for y in 0..BASE_SIZE {
        for x in 0..BASE_SIZE {
            let pixel = scaled.get_pixel(x, y).0;
            let dst = (((y + offset) * SIZE + (x + offset)) * 4) as usize;
            canvas[dst..dst + 4].copy_from_slice(&pixel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLOR_ICON: &[u8] = include_bytes!("../icons/tray/normal.png");
    const MONO_LIGHT_ICON: &[u8] = include_bytes!("../icons/tray/mono-light.png");
    const MONO_DARK_ICON: &[u8] = include_bytes!("../icons/tray/mono-dark.png");

    fn frame(style: Style, percent: u8, phase: u8) -> Vec<u8> {
        let base = match style {
            Style::Color => COLOR_ICON,
            Style::Light => MONO_LIGHT_ICON,
            Style::Dark => MONO_DARK_ICON,
        };
        progress_frame(base, style, percent, phase).expect("кадр")
    }

    fn opaque_pixels(canvas: &[u8]) -> Vec<[u8; 4]> {
        canvas.chunks_exact(4).filter(|p| p[3] > 200).map(|p| [p[0], p[1], p[2], p[3]]).collect()
    }

    #[test]
    fn frame_is_rgba_64x64_and_progress_changes_it() {
        let empty = frame(Style::Color, 0, 0);
        let half = frame(Style::Color, 50, 0);
        let full = frame(Style::Color, 100, 0);
        assert_eq!(empty.len(), (SIZE * SIZE * 4) as usize);
        assert_ne!(empty, half);
        assert_ne!(half, full);
    }

    #[test]
    fn progress_arc_grows_clockwise_from_top() {
        let style = Style::Color;
        let right_pixel = |canvas: &[u8]| {
            let idx = ((32 * SIZE + 59) * 4) as usize;
            [canvas[idx], canvas[idx + 1], canvas[idx + 2], canvas[idx + 3]]
        };
        let left_pixel = |canvas: &[u8]| {
            let idx = ((32 * SIZE + 4) * 4) as usize;
            [canvas[idx], canvas[idx + 1], canvas[idx + 2], canvas[idx + 3]]
        };
        let half = frame(style, 50, 0);
        assert!(right_pixel(&half)[3] > left_pixel(&half)[3], "справа дуга заполнена, слева только дорожка");
        let empty = frame(style, 0, 0);
        assert!(right_pixel(&empty)[3] < right_pixel(&half)[3]);
    }

    #[test]
    fn spark_animates_independently_of_progress() {
        let first = frame(Style::Color, 42, 0);
        let next = frame(Style::Color, 42, 6);
        assert_ne!(first, next, "искра перемещается по кольцу");
    }

    #[test]
    fn monochrome_styles_stay_monochrome() {
        for style in [Style::Light, Style::Dark] {
            let canvas = frame(style, 75, 5);
            for pixel in opaque_pixels(&canvas) {
                let spread = pixel[0].max(pixel[1]).max(pixel[2]) - pixel[0].min(pixel[1]).min(pixel[2]);
                assert!(spread <= 10, "{style:?}: {pixel:?}");
            }
        }
        let color = frame(Style::Color, 75, 5);
        assert!(opaque_pixels(&color).iter().any(|p| p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]) > 80));
    }
}
