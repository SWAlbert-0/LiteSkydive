use crate::ocr_engine::{extract_ocr_anchors_from_rgb, format_ocr_summary};
use image::{
    imageops::{self, FilterType},
    RgbaImage,
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

impl Area {
    #[cfg(test)]
    fn crop(w: u32, h: u32, rect: (i32, i32, i32, i32), x: f64, y: f64) -> Option<Self> {
        Self::crop_on_monitor(crate::win_native::MonitorRect::primary_fallback(w, h), rect, x, y)
    }
    fn crop_on_monitor(
        mon: crate::win_native::MonitorRect,
        rect: (i32, i32, i32, i32),
        x: f64,
        y: f64,
    ) -> Option<Self> {
        let (l, t, r, b) = mon.clip_window_local(rect)?;
        let (l, t, r, b) = (l as i32, t as i32, r as i32, b as i32);
        let x = (x * mon.width as f64 / 1000.).round() as i32;
        let y = (y * mon.height as f64 / 1000.).round() as i32;
        if !(l..r).contains(&x) || !(t..b).contains(&y) {
            return None;
        }
        let left = l.max(x - 300);
        let top = t.max(y - 105);
        Some(Self {
            left: left as u32,
            top: top as u32,
            width: (r.min(x + 300) - left) as u32,
            height: (b.min(y + 105) - top) as u32,
        })
    }
    fn map(self, x: i32, y: i32, w: u32, h: u32) -> (i32, i32) {
        (
            ((self.left * 1000 + self.width * x.clamp(0, 1000) as u32) / w) as i32,
            ((self.top * 1000 + self.height * y.clamp(0, 1000) as u32) / h) as i32,
        )
    }
}

#[derive(Clone)]
pub struct Patch {
    area: Area,
    hwnd: isize,
    pixels: Vec<u8>,
    pub anchors: String,
}
impl Patch {
    pub fn change(&self, next: &Self) -> Option<u32> {
        if self.hwnd != next.hwnd
            || self.area != next.area
            || self.pixels.len() != next.pixels.len()
        {
            return None;
        }
        let count = self
            .pixels
            .iter()
            .zip(&next.pixels)
            .filter(|(a, b)| a.abs_diff(**b) > 24)
            .count();
        Some((100 * count / self.pixels.len().max(1)) as u32)
    }
}

#[cfg(windows)]
pub async fn inspect(hwnd: isize, x: f64, y: f64) -> Option<Patch> {
    tokio::task::spawn_blocking(move || {
        if crate::selection::foreground().0 != hwnd {
            return None;
        }
        let rect = crate::win_native::get_window_rect(hwnd)?;
        let mon = crate::win_native::resolve_window_monitor(hwnd);
        let (w, h, pixels) = crate::win_native::capture_monitor_pixels(mon).ok()?;
        let area = Area::crop_on_monitor(mon, rect, x, y)?;
        let screen = RgbaImage::from_raw(w, h, pixels)?;
        let patch =
            imageops::crop_imm(&screen, area.left, area.top, area.width, area.height).to_image();
        let pixels = imageops::resize(&patch, 64, 24, FilterType::Triangle).into_raw();
        let zoom = imageops::resize(
            &patch,
            area.width * 2,
            area.height * 2,
            FilterType::Triangle,
        );
        let rgb = image::DynamicImage::ImageRgba8(zoom).into_rgb8();
        let (mut lines, _) =
            extract_ocr_anchors_from_rgb(rgb.as_raw(), rgb.width(), rgb.height(), 12);
        for line in &mut lines {
            (line.norm_x, line.norm_y) = area.map(line.norm_x, line.norm_y, w, h);
        }
        if crate::selection::foreground().0 != hwnd
            || crate::win_native::get_window_rect(hwnd) != Some(rect)
        {
            return None;
        }
        Some(Patch {
            area,
            hwnd,
            pixels,
            anchors: format_ocr_summary(&lines),
        })
    })
    .await
    .ok()
    .flatten()
}

#[cfg(not(windows))]
pub async fn inspect(_: isize, _: f64, _: f64) -> Option<Patch> {
    None
}

pub fn regions(hwnd: isize, mon: crate::win_native::MonitorRect) -> String {
    let Some(rect) = crate::win_native::get_window_rect(hwnd) else {
        return String::new();
    };
    let Some((l, t, r, b)) = mon.clip_window_local(rect) else {
        return String::new();
    };
    let xx = |n: u32| (n * 1000 / mon.width.max(1)).clamp(0, 1000);
    let yy = |n: u32| (n * 1000 / mon.height.max(1)).clamp(0, 1000);
    format!("\n前台窗口整屏坐标 ({},{}) 至 ({},{})。区分导航、展示、操作区；先从重复控件中定位选中框，再逐个悬停候选项。展示区文字只能辅助定位，勿当成当前对象。",xx(l),yy(t),xx(r),yy(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_crop_clips_to_offset_window_and_maps_to_screen() {
        let rect = (320, 260, 2240, 1340);
        let a = Area::crop(2560, 1600, rect, 145., 688.).unwrap();
        assert_eq!(a.left, 320);
        assert_eq!(a.map(0, 500, 2560, 1600), (125, 688));
        assert!(Area::crop(2560, 1600, rect, 23., 675.).is_none());
        let b = Area::crop(2560, 1600, rect, 870., 830.).unwrap();
        assert_eq!((b.left + b.width, b.top + b.height), (2240, 1340));

        // Negative-X secondary monitor (-1920..0, 1920x1080) with window at (-1720, 100, -120, 980)
        let left_mon = crate::win_native::MonitorRect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let sec_rect = (-1720, 100, -120, 980);
        let c = Area::crop_on_monitor(left_mon, sec_rect, 500., 500.).unwrap();
        assert_eq!(c.left, 660);
        assert_eq!(c.top, 435);
        assert_eq!(c.map(500, 500, left_mon.width, left_mon.height), (500, 500));
    }
    #[test]
    fn never_compare_different_windows() {
        let patch = |hwnd, c| Patch {
            hwnd,
            area: Area {
                left: 0,
                top: 0,
                width: 100,
                height: 50,
            },
            pixels: vec![c; 50],
            anchors: String::new(),
        };
        assert_eq!(patch(1, 0).change(&patch(2, 0)), None);
        assert_eq!(patch(1, 10).change(&patch(1, 12)), Some(0));
        assert_eq!(patch(1, 10).change(&patch(1, 150)), Some(100));
    }
}

// Repeated high-contrast blocks near a window edge are candidates for hovering only.
// Require a regular vertical rhythm so text rows or a single banner do not qualify.
fn rail(img: &RgbaImage) -> Vec<(u32, u32)> {
    let (w, h) = img.dimensions();
    if w < 280 || h < 240 {
        return Vec::new();
    }
    // A dense utility strip on the opposite edge must never displace the main rail.
    // Keep one non-overlapping run per edge. Geometry authorizes hovering only.
    let mut edges = [Vec::new(), Vec::new()];
    for scale in [40, 52, 68, 84] {
        let size = (h * scale / 1000).clamp(22, 94);
        for center in [size, size * 3 / 4, size * 5 / 4, w.saturating_sub(size)] {
            if center < size / 2 || center + size / 2 >= w {
                continue;
            }
            let mut blocks = Vec::new();
            let mut start = None;
            let mut last = 0;
            for y in 0..h {
                let mut min = 255;
                let mut max = 0;
                for x in (center - size / 2..center + size / 2).step_by(2) {
                    let [r, g, b, _] = img.get_pixel(x, y).0;
                    let gray = (r as u32 + 2 * g as u32 + b as u32) / 4;
                    min = min.min(gray);
                    max = max.max(gray);
                }
                if max - min > 70 {
                    start.get_or_insert(y);
                    last = y;
                }
                if let Some(top) = start {
                    if y - last > size / 9 || y == h - 1 {
                        let height = last - top + 1;
                        if height >= size * 2 / 3 && height <= size * 4 / 3 {
                            blocks.push((center, (last + top) / 2));
                        }
                        start = None;
                    }
                }
            }
            for i in 0..blocks.len().saturating_sub(2) {
                let step = blocks[i + 1].1 - blocks[i].1;
                if step < size || step > size * 5 / 2 {
                    continue;
                }
                let mut end = i + 2;
                while end < blocks.len()
                    && (blocks[end].1 - blocks[end - 1].1).abs_diff(step) <= size / 4
                {
                    end += 1;
                }
                let best = &mut edges[usize::from(center > w / 2)];
                if end - i >= 3 && end - i > best.len() {
                    *best = blocks[i..end].to_vec();
                }
            }
        }
    }
    edges
        .into_iter()
        .flat_map(|run| run.into_iter().take(10))
        .collect()
}

#[cfg(test)]
pub(crate) fn eval_patch(hwnd: isize, anchors: String) -> Patch {
    Patch {
        area: Area {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
        },
        hwnd,
        pixels: vec![0; 4],
        anchors,
    }
}

pub async fn navigation_candidates(hwnd: isize, mon: crate::win_native::MonitorRect) -> Vec<(i32, i32)> {
    tokio::task::spawn_blocking(move || {
        let rect = crate::win_native::get_window_rect(hwnd)?;
        let (l, t, r, b) = mon.clip_window_local(rect)?;
        let (w, h, pixels) = crate::win_native::capture_monitor_pixels(mon).ok()?;
        if r > w || b > h {
            return None;
        }
        let image = RgbaImage::from_raw(w, h, pixels)?;
        let window = imageops::crop_imm(&image, l, t, r - l, b - t).to_image();
        let points = rail(&window)
            .into_iter()
            .map(|(x, y)| (((x + l) * 1000 / w) as i32, ((y + t) * 1000 / h) as i32))
            .collect();
        (crate::selection::foreground().0 == hwnd).then_some(points)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// Tier-2 high-resolution local secondary sampler around target or navigation controls.
/// Escalated ONLY when Tier-1 64x40 fingerprint is ambiguous (e.g. thin 2-3px selection
/// border or subtle tab underline change that averages out in coarse 64x40 downsampling).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalBorderDiff {
    pub changed_high_contrast_pixels: usize,
    pub total_sampled_pixels: usize,
    pub detected_thin_border_change: bool,
}

#[cfg(test)]
pub fn local_highres_border_diff(
    before_rgb: &[u8],
    after_rgb: &[u8],
    width: u32,
    height: u32,
    norm_points: &[(f64, f64)],
    radius_px: u32,
) -> LocalBorderDiff {
    let expected_len = (width as usize) * (height as usize) * 3;
    if before_rgb.len() != expected_len
        || after_rgb.len() != expected_len
        || width == 0
        || height == 0
        || norm_points.is_empty()
    {
        return LocalBorderDiff {
            changed_high_contrast_pixels: 0,
            total_sampled_pixels: 0,
            detected_thin_border_change: false,
        };
    }

    let mut total_sampled = 0usize;
    let mut total_changed = 0usize;
    let mut points_with_edge_change = 0usize;
    let r = radius_px.max(8) as i32;

    for &(nx, ny) in norm_points {
        let cx = ((nx.clamp(0.0, 1000.0) / 1000.0) * (width as f64)).round() as i32;
        let cy = ((ny.clamp(0.0, 1000.0) / 1000.0) * (height as f64)).round() as i32;
        let x0 = (cx - r).max(0) as u32;
        let x1 = (cx + r).min(width as i32 - 1) as u32;
        let y0 = (cy - r).max(0) as u32;
        let y1 = (cy + r).min(height as i32 - 1) as u32;

        let mut local_changed = 0usize;
        let mut max_run_in_row_or_col = 0usize;
        for y in y0..=y1 {
            let mut run = 0usize;
            for x in x0..=x1 {
                let idx = ((y * width + x) * 3) as usize;
                let dr = before_rgb[idx].abs_diff(after_rgb[idx]) as u32;
                let dg = before_rgb[idx + 1].abs_diff(after_rgb[idx + 1]) as u32;
                let db = before_rgb[idx + 2].abs_diff(after_rgb[idx + 2]) as u32;
                total_sampled += 1;
                if (dr + 2 * dg + db) / 4 > 55 {
                    local_changed += 1;
                    total_changed += 1;
                    run += 1;
                    max_run_in_row_or_col = max_run_in_row_or_col.max(run);
                } else {
                    run = 0;
                }
            }
        }
        // Check vertical thin-pill border runs too (e.g. 3px x 30px Win11/launcher selection bar)
        for x in x0..=x1 {
            let mut run = 0usize;
            for y in y0..=y1 {
                let idx = ((y * width + x) * 3) as usize;
                let dr = before_rgb[idx].abs_diff(after_rgb[idx]) as u32;
                let dg = before_rgb[idx + 1].abs_diff(after_rgb[idx + 1]) as u32;
                let db = before_rgb[idx + 2].abs_diff(after_rgb[idx + 2]) as u32;
                if (dr + 2 * dg + db) / 4 > 55 {
                    run += 1;
                    max_run_in_row_or_col = max_run_in_row_or_col.max(run);
                } else {
                    run = 0;
                }
            }
        }
        // A coherent thin border line (>= 14px contiguous edge) indicates a genuine selection border change
        if local_changed >= 20 && max_run_in_row_or_col >= 14 {
            points_with_edge_change += 1;
        }
    }

    LocalBorderDiff {
        changed_high_contrast_pixels: total_changed,
        total_sampled_pixels: total_sampled,
        detected_thin_border_change: points_with_edge_change >= 1,
    }
}

/// High-priority events that must NEVER be throttled by animation cooldowns.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityEvent {
    NormalFrame,
    WindowSwitch,
    UserSteer,
    EmergencyStop,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleDecision {
    ProceedImmediate,
    WaitShortConfirm,
    ForceRecheckAfterMaxWait,
    SkipRedundantVisionCall,
}

/// Tier-3 short multi-frame confirmation & continuous animation guard.
/// Prevents both redundant vision calls during static/carousel frames AND infinite
/// waiting during continuous animations, while guaranteeing 0ms bypass for high-priority events.
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct AnimationThrottle {
    pub max_animation_wait_ms: u64,
    animation_started_ms: Option<u64>,
    stable_streak: u32,
    pub vision_calls_skipped: u64,
    pub vision_calls_allowed: u64,
}

#[cfg(test)]
impl Default for AnimationThrottle {
    fn default() -> Self {
        Self {
            max_animation_wait_ms: 2500,
            animation_started_ms: None,
            stable_streak: 0,
            vision_calls_skipped: 0,
            vision_calls_allowed: 0,
        }
    }
}

#[cfg(test)]
impl AnimationThrottle {
    pub fn evaluate(
        &mut self,
        now_ms: u64,
        priority: PriorityEvent,
        frame_changed_materially: bool,
        ambient_animation_only: bool,
    ) -> ThrottleDecision {
        if priority != PriorityEvent::NormalFrame {
            self.animation_started_ms = None;
            self.stable_streak = 0;
            self.vision_calls_allowed += 1;
            return ThrottleDecision::ProceedImmediate;
        }
        if frame_changed_materially {
            self.stable_streak = 0;
            let start = *self.animation_started_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(start) >= self.max_animation_wait_ms {
                self.animation_started_ms = Some(now_ms);
                self.vision_calls_allowed += 1;
                return ThrottleDecision::ForceRecheckAfterMaxWait;
            }
            self.vision_calls_skipped += 1;
            return ThrottleDecision::WaitShortConfirm;
        }
        if ambient_animation_only {
            self.vision_calls_skipped += 1;
            return ThrottleDecision::SkipRedundantVisionCall;
        }
        self.animation_started_ms = None;
        self.stable_streak += 1;
        if self.stable_streak == 1 {
            self.vision_calls_allowed += 1;
            ThrottleDecision::ProceedImmediate
        } else {
            self.vision_calls_skipped += 1;
            ThrottleDecision::SkipRedundantVisionCall
        }
    }
}

#[test]
fn icon_rail_moves_with_window_size_and_ignores_banner() {
    for scale in [1, 2] {
        let mut img =
            RgbaImage::from_pixel(800 * scale, 500 * scale, image::Rgba([36, 36, 36, 255]));
        for x in 100 * scale..750 * scale {
            for y in 30 * scale..250 * scale {
                img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
            }
        }
        assert!(rail(&img).is_empty());
        for i in 0..5 {
            for y in (210 + 40 * i) * scale..(235 + 40 * i) * scale {
                for x in 12 * scale..37 * scale {
                    let c = if x < 25 * scale { 230 } else { 40 };
                    img.put_pixel(x, y, image::Rgba([c, c, c, 255]));
                }
            }
        }
        let points = rail(&img);
        assert_eq!(points.len(), 5);
        assert!(points[3].1.abs_diff(342 * scale) <= 2);
        for i in 0..8 {
            for y in (40 + 40 * i) * scale..(65 + 40 * i) * scale {
                for x in 766 * scale..777 * scale {
                    img.put_pixel(x, y, image::Rgba([230, 230, 230, 255]));
                }
            }
        }
        let both = rail(&img);
        assert_eq!(&both[..5], &points);
        assert_eq!(both.len(), 13);
        assert!(both[5..].iter().all(|p| p.0 > 700 * scale));
        for y in 0..img.height() {
            for x in 0..90 * scale {
                img.put_pixel(x, y, image::Rgba([36, 36, 36, 255]));
            }
        }
        assert_eq!(rail(&img), both[5..]);
    }
}
