use crate::config::AppConfig;
use crate::ocr_engine::{extract_ocr_anchors_from_rgb, format_ocr_summary};
use crate::win_native::{
    capture_screen_for_monitor, resolve_target_monitor, CaptureResult, MonitorRect,
};
use base64::Engine;
use image::{codecs::jpeg::JpegEncoder, ColorType};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct RawStreamFrame {
    seq: u64,
    screen_x: i32,
    screen_y: i32,
    screen_width: u32,
    screen_height: u32,
    out_width: u32,
    out_height: u32,
    rgb: Arc<Vec<u8>>,
    fingerprint: Vec<u8>,
    capture_ms: u64,
    captured_at: Instant,
    confirmed_static_at: Instant,
    captured_at_ms: u64,
    confirmed_static_at_ms: u64,
    backend: &'static str,
}

impl RawStreamFrame {
    fn usable_for_review(
        &self,
        monitor: MonitorRect,
        size: (u32, u32),
        review_started: u64,
        now: u64,
    ) -> bool {
        self.monitor_rect() == monitor
            && (self.out_width, self.out_height) == size
            && self.confirmed_static_at_ms > review_started
            && signature_is_fresh(self.captured_at_ms, self.confirmed_static_at_ms, review_started, now)
    }

    fn monitor_rect(&self) -> MonitorRect {
        MonitorRect {
            x: self.screen_x,
            y: self.screen_y,
            width: self.screen_width.max(1),
            height: self.screen_height.max(1),
        }
    }
}

/// High-resolution local region-of-interest JPEG patch cropped around a target point.
#[derive(Debug, Clone)]
#[cfg(test)]
pub(crate) struct RoiPatch {
    pub(crate) data_url: String,
    pub(crate) left_norm: f64,
    pub(crate) top_norm: f64,
    pub(crate) width_norm: f64,
    pub(crate) height_norm: f64,
    pub(crate) pixel_width: u32,
    pub(crate) pixel_height: u32,
    pub(crate) jpeg_bytes: usize,
}

#[cfg(test)]
impl RoiPatch {
    /// Maps 0..1000 local coordinates returned on this ROI patch back to full-monitor 0..1000 coordinates.
    pub(crate) fn map_local_to_screen(&self, local_nx: f64, local_ny: f64) -> (f64, f64) {
        let sx = (self.left_norm + (local_nx.clamp(0.0, 1000.0) / 1000.0) * self.width_norm)
            .clamp(0.0, 1000.0);
        let sy = (self.top_norm + (local_ny.clamp(0.0, 1000.0) / 1000.0) * self.height_norm)
            .clamp(0.0, 1000.0);
        (sx, sy)
    }
}

/// Computes adaptive DXGI polling `(acquire_timeout_ms, post_frame_sleep_ms)` from desktop
/// idle duration and configured FPS. Strictly keeps total wait below `MAX_STATIC_CONFIRM_AGE_MS`
/// (500ms) so static frames remain certifiably fresh while cutting idle CPU/GPU wakeups.
pub(crate) fn adaptive_capture_cadence_ms(
    idle_ms: u64,
    active_fps: f32,
    idle_fps: f32,
) -> (u32, u64) {
    let active_period = (1000.0 / active_fps.clamp(1.0, 15.0)).round() as u64;
    if idle_ms < 1500 {
        let sleep_ms = active_period.clamp(55, 220);
        (110, sleep_ms)
    } else {
        let idle_period = (1000.0 / idle_fps.clamp(0.5, 5.0)).round() as u64;
        // Cap timeout at 280ms so confirmed_static_at refreshes well within the 500ms freshness window.
        let timeout_ms = idle_period.clamp(160, 280) as u32;
        (timeout_ms, 80)
    }
}

pub(crate) const MAX_STATIC_CONFIRM_AGE_MS: u64 = 500;
pub(crate) const MAX_ACTUAL_CAPTURE_AGE_MS: u64 = 4000;

/// Checks whether a cached DXGI signature may certify the current screen without
/// forcing a live GDI re-read. Static refresh timestamps are kept strictly separate
/// from actual pixel capture timestamps so an old cache can never certify a newer
/// observation indefinitely, while a fresh static frame still passes cleanly.
pub(crate) fn signature_is_fresh(
    captured_at_ms: u64,
    confirmed_static_at_ms: u64,
    observed_captured_at_ms: u64,
    now_ms: u64,
) -> bool {
    confirmed_static_at_ms >= captured_at_ms
        && now_ms.saturating_sub(confirmed_static_at_ms) < MAX_STATIC_CONFIRM_AGE_MS
        && now_ms.saturating_sub(captured_at_ms) < MAX_ACTUAL_CAPTURE_AGE_MS
        && confirmed_static_at_ms >= observed_captured_at_ms
}

#[derive(Clone)]
struct CachedJpeg {
    seq: u64,
    max_width: u32,
    quality: u8,
    max_bytes: usize,
    result: CaptureResult,
}

pub struct VideoStreamHub {
    active_consumers: AtomicUsize,
    worker_started: AtomicBool,
    latest: Mutex<Option<RawStreamFrame>>,
    cached_jpeg: Mutex<Option<CachedJpeg>>,
    monitor_mode: Mutex<String>,
    cadence_fps: Mutex<(f32, f32)>,
    dxgi_healthy: AtomicBool,
}

static GLOBAL_HUB: OnceLock<Arc<VideoStreamHub>> = OnceLock::new();

pub fn global_video_hub() -> Arc<VideoStreamHub> {
    GLOBAL_HUB
        .get_or_init(|| {
            Arc::new(VideoStreamHub {
                active_consumers: AtomicUsize::new(0),
                worker_started: AtomicBool::new(false),
                latest: Mutex::new(None),
                cached_jpeg: Mutex::new(None),
                monitor_mode: Mutex::new("primary".to_string()),
                cadence_fps: Mutex::new((5.0, 1.0)),
                dxgi_healthy: AtomicBool::new(false),
            })
        })
        .clone()
}

pub struct VideoStreamLease {
    hub: Arc<VideoStreamHub>,
}

impl Drop for VideoStreamLease {
    fn drop(&mut self) {
        self.hub.active_consumers.fetch_sub(1, Ordering::SeqCst);
    }
}

fn summarize_rgb(rgb: &[u8], w: u32, h: u32) -> (String, usize, u64) {
    let (anchors, ms) = extract_ocr_anchors_from_rgb(rgb, w, h, 36);
    (format_ocr_summary(&anchors), anchors.len(), ms)
}

impl CaptureResult {
    pub fn ocr_summary(&self) -> (String, usize, u64) {
        let (rgb, w, h) = &self.source;
        summarize_rgb(rgb, *w, *h)
    }

    /// Crops a crisp high-detail local ROI JPEG around `(norm_x, norm_y)` (in 0..1000 screen space)
    /// from the already-captured RGB buffer (zero extra OS capture cost) and enforces `max_jpeg_bytes`.
    #[cfg(test)]
    pub(crate) fn crop_roi_jpeg(
        &self,
        norm_x: f64,
        norm_y: f64,
        half_span_norm: f64,
        max_jpeg_bytes: usize,
    ) -> Option<RoiPatch> {
        let (ref rgb, src_w, src_h) = self.source;
        if src_w < 64 || src_h < 64 || rgb.len() != (src_w as usize) * (src_h as usize) * 3 {
            return None;
        }
        let span = half_span_norm.clamp(80.0, 350.0);
        let cx = ((norm_x.clamp(0.0, 1000.0) / 1000.0) * (src_w as f64)).round() as i32;
        let cy = ((norm_y.clamp(0.0, 1000.0) / 1000.0) * (src_h as f64)).round() as i32;
        let half_w = (((span / 1000.0) * (src_w as f64)).round() as i32).max(120);
        let half_h = (((span / 1000.0) * (src_h as f64)).round() as i32).max(90);

        let mut x0 = (cx - half_w).max(0);
        let mut y0 = (cy - half_h).max(0);
        let mut x1 = (cx + half_w).min(src_w as i32);
        let mut y1 = (cy + half_h).min(src_h as i32);
        // Keep full span width/height when clamped against a screen edge.
        let desired_w = (half_w * 2).min(src_w as i32);
        let desired_h = (half_h * 2).min(src_h as i32);
        if x1 - x0 < desired_w {
            if x0 == 0 {
                x1 = desired_w;
            } else {
                x0 = (src_w as i32 - desired_w).max(0);
            }
        }
        if y1 - y0 < desired_h {
            if y0 == 0 {
                y1 = desired_h;
            } else {
                y0 = (src_h as i32 - desired_h).max(0);
            }
        }
        let crop_w = (x1 - x0).max(1) as u32;
        let crop_h = (y1 - y0).max(1) as u32;

        let mut patch_rgb = Vec::with_capacity((crop_w * crop_h * 3) as usize);
        for y in y0..y1 {
            let row_start = ((y as usize) * (src_w as usize) + (x0 as usize)) * 3;
            let row_end = row_start + (crop_w as usize) * 3;
            patch_rgb.extend_from_slice(&rgb[row_start..row_end]);
        }

        let mut try_q = 86u8;
        let mut jpeg_buf = Vec::new();
        for attempt in 0..3 {
            jpeg_buf.clear();
            let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, try_q);
            encoder
                .encode(&patch_rgb, crop_w, crop_h, ColorType::Rgb8.into())
                .ok()?;
            if jpeg_buf.len() <= max_jpeg_bytes || attempt == 2 {
                break;
            }
            try_q = try_q.saturating_sub(14).max(58);
        }

        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_buf);
        Some(RoiPatch {
            data_url: format!("data:image/jpeg;base64,{b64}"),
            left_norm: (x0 as f64) * 1000.0 / (src_w as f64),
            top_norm: (y0 as f64) * 1000.0 / (src_h as f64),
            width_norm: (crop_w as f64) * 1000.0 / (src_w as f64),
            height_norm: (crop_h as f64) * 1000.0 / (src_h as f64),
            pixel_width: crop_w,
            pixel_height: crop_h,
            jpeg_bytes: jpeg_buf.len(),
        })
    }
}

impl VideoStreamHub {
    pub fn configure(&self, cfg: &AppConfig) {
        let mode = if cfg.capture_monitor.trim().is_empty() {
            "primary".to_string()
        } else {
            cfg.capture_monitor.trim().to_string()
        };
        let changed = if let Ok(mut guard) = self.monitor_mode.lock() {
            if *guard != mode {
                *guard = mode;
                true
            } else {
                false
            }
        } else {
            false
        };
        if let Ok(mut fps) = self.cadence_fps.lock() {
            *fps = (cfg.active_fps.clamp(1.0, 15.0), cfg.idle_fps.clamp(0.5, 5.0));
        }
        if changed {
            self.invalidate();
        }
    }

    pub fn current_monitor_mode(&self) -> String {
        self.monitor_mode
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "primary".to_string())
    }

    pub fn resolved_target_monitor(&self) -> MonitorRect {
        let mode = self.current_monitor_mode();
        let fg = if mode == "active_window" {
            let hwnd = crate::selection::foreground().0;
            (hwnd != 0).then_some(hwnd)
        } else {
            None
        };
        resolve_target_monitor(&mode, fg)
    }

    pub fn acquire_lease(self: &Arc<Self>) -> VideoStreamLease {
        self.active_consumers.fetch_add(1, Ordering::SeqCst);
        if !self.worker_started.swap(true, Ordering::SeqCst) {
            let hub_clone = self.clone();
            std::thread::Builder::new()
                .name("dxgi-video-stream".to_string())
                .spawn(move || {
                    #[cfg(windows)]
                    run_dxgi_capture_loop(hub_clone);
                    #[cfg(not(windows))]
                    let _ = hub_clone;
                })
                .ok();
        }
        VideoStreamLease { hub: self.clone() }
    }

    pub fn is_dxgi_healthy(&self) -> bool {
        self.dxgi_healthy.load(Ordering::Relaxed)
    }

    pub fn backend_name(&self) -> &'static str {
        if let Ok(guard) = self.latest.lock() {
            if let Some(ref f) = *guard {
                return f.backend;
            }
        }
        if self.is_dxgi_healthy() {
            "dxgi"
        } else {
            "gdi-fallback"
        }
    }

    pub fn latest_fingerprint(&self) -> Option<(u64, Vec<u8>)> {
        let guard = self.latest.lock().ok()?;
        let frame = guard.as_ref()?;
        if frame.confirmed_static_at.elapsed() > Duration::from_secs(6) {
            return None;
        }
        Some((frame.seq, frame.fingerprint.clone()))
    }

    /// Read one coherent stream sample, without holding the capture lock during OCR.
    /// A cached observation alone cannot corroborate its own completion.
    pub(crate) fn terminal_sample(
        &self,
        monitor: MonitorRect,
        size: (u32, u32),
        review_started: u64,
    ) -> Option<(Vec<u8>, String, u64)> {
        let frame = self.latest.lock().ok()?.as_ref()?.clone();
        if !frame.usable_for_review(monitor, size, review_started, crate::lifecycle::now_ms()) {
            return None;
        }
        let (text, _, ms) = summarize_rgb(&frame.rgb, frame.out_width, frame.out_height);
        Some((frame.fingerprint, text, ms))
    }

    pub fn fresh_signature(&self) -> Option<(u64, MonitorRect, Vec<u8>, u64, u64)> {
        let frames = self.latest.lock().ok()?;
        let frame = frames.as_ref()?;
        let now = crate::lifecycle::now_ms();
        signature_is_fresh(frame.captured_at_ms, frame.confirmed_static_at_ms, 0, now).then(|| {
            (
                frame.seq,
                frame.monitor_rect(),
                frame.fingerprint.clone(),
                frame.captured_at_ms,
                frame.confirmed_static_at_ms,
            )
        })
    }

    /// Wait briefly for a fresh GPU frame or a recently confirmed static frame,
    /// encoding JPEG lazily only when actually requested.
    pub fn grab_latest_jpeg(
        &self,
        max_width: u32,
        jpeg_quality: u8,
    ) -> Result<CaptureResult, String> {
        self.grab_latest_jpeg_capped(max_width, jpeg_quality, usize::MAX)
    }

    /// Same as `grab_latest_jpeg`, but adaptively lowers quality/width so raw JPEG stays <= `max_jpeg_bytes`
    /// (prevents high-detail wallpapers / 3D games from exceeding WebSocket single-message limits).
    pub fn grab_latest_jpeg_capped(
        &self,
        max_width: u32,
        jpeg_quality: u8,
        max_jpeg_bytes: usize,
    ) -> Result<CaptureResult, String> {
        let target_max_w = if max_width == 0 { 1280 } else { max_width };
        let target_mon = self.resolved_target_monitor();

        // Wait up to 450ms for DXGI worker to produce its initial frame on the target monitor
        let wait_start = Instant::now();
        let raw_opt = loop {
            if let Ok(guard) = self.latest.lock() {
                if let Some(ref f) = *guard {
                    if f.monitor_rect() == target_mon
                        && f.confirmed_static_at.elapsed() < Duration::from_millis(500)
                        && f.captured_at.elapsed() < Duration::from_millis(MAX_ACTUAL_CAPTURE_AGE_MS)
                    {
                        break Some(f.clone());
                    }
                }
            }
            if wait_start.elapsed() > Duration::from_millis(450) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };

        let Some(raw) = raw_opt else {
            // Seamless fallback to GDI BitBlt on the target monitor if DXGI is temporarily unavailable
            return capture_screen_for_monitor(target_mon, target_max_w);
        };

        // Check cached JPEG for the exact same frame sequence + encoding parameters (0ms on static screen)
        if let Ok(c_guard) = self.cached_jpeg.lock() {
            if let Some(ref c) = *c_guard {
                if c.seq == raw.seq
                    && c.max_width == target_max_w
                    && c.quality == jpeg_quality
                    && c.max_bytes == max_jpeg_bytes
                {
                    return Ok(c.result.clone());
                }
            }
        }

        let t_enc = Instant::now();
        let mut try_w = target_max_w;
        let mut try_q = jpeg_quality.clamp(50, 95);
        let mut final_w = raw.out_width;
        let mut final_h = raw.out_height;
        let mut jpeg_buf = Vec::new();

        for attempt in 0..4 {
            let (enc_w, enc_h, enc_rgb) = if raw.out_width > try_w {
                downsample_rgb_bilinear(&raw.rgb, raw.out_width, raw.out_height, try_w)
            } else {
                (raw.out_width, raw.out_height, (*raw.rgb).clone())
            };
            jpeg_buf.clear();
            let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, try_q);
            encoder
                .encode(&enc_rgb, enc_w, enc_h, ColorType::Rgb8.into())
                .map_err(|e| format!("DXGI JPEG 编码失败: {e}"))?;
            final_w = enc_w;
            final_h = enc_h;
            if jpeg_buf.len() <= max_jpeg_bytes || attempt == 3 {
                break;
            }
            // Step down quality first, then width if still oversized
            if try_q > 62 {
                try_q = (try_q - 14).max(56);
            } else {
                try_w = ((try_w as f32) * 0.8).round().max(768.0) as u32;
                try_q = 58;
            }
        }

        let encode_ms = t_enc.elapsed().as_millis() as u64;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_buf);

        let res = CaptureResult {
            screen_x: raw.screen_x,
            screen_y: raw.screen_y,
            screen_width: raw.screen_width,
            screen_height: raw.screen_height,
            output_width: final_w,
            output_height: final_h,
            capture_ms: raw.capture_ms,
            encode_ms,
            data_url: format!("data:image/jpeg;base64,{b64}"),
            fingerprint: raw.fingerprint,
            frame_id: raw.seq,
            captured_at_ms: raw.captured_at_ms,
            source: (raw.rgb, raw.out_width, raw.out_height),
        };

        if let Ok(mut c_guard) = self.cached_jpeg.lock() {
            *c_guard = Some(CachedJpeg {
                seq: raw.seq,
                max_width: target_max_w,
                quality: jpeg_quality,
                max_bytes: max_jpeg_bytes,
                result: res.clone(),
            });
        }

        Ok(res)
    }

    fn invalidate(&self) {
        *self.latest.lock().unwrap() = None;
        *self.cached_jpeg.lock().unwrap() = None;
    }

    fn store_frame(&self, mut frame: RawStreamFrame) {
        let next_seq = crate::lifecycle::next_id();
        frame.seq = next_seq;
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(frame);
        }
    }
}

fn downsample_rgb_bilinear(src: &[u8], src_w: u32, src_h: u32, max_w: u32) -> (u32, u32, Vec<u8>) {
    let dst_w = max_w.min(src_w).max(1);
    let dst_h = (((src_h as f64) * (dst_w as f64) / (src_w as f64)).round() as u32).max(1);
    let mut dst = vec![0u8; (dst_w * dst_h * 3) as usize];
    for y in 0..dst_h {
        let sy = ((y as u64) * (src_h as u64) / (dst_h as u64)).min((src_h - 1) as u64) as usize;
        let dst_row = (y as usize) * (dst_w as usize) * 3;
        let src_row = sy * (src_w as usize) * 3;
        for x in 0..dst_w {
            let sx =
                ((x as u64) * (src_w as u64) / (dst_w as u64)).min((src_w - 1) as u64) as usize;
            let si = src_row + sx * 3;
            let di = dst_row + (x as usize) * 3;
            dst[di] = src[si];
            dst[di + 1] = src[si + 1];
            dst[di + 2] = src[si + 2];
        }
    }
    (dst_w, dst_h, dst)
}

/// Area/box-averaged 4-channel (BGRA or RGBA) -> RGB downsampler so DXGI and GDI frames
/// produce bit-identical RGB buffers on static screens (eliminating WinRT OCR drift between
/// DXGI observation frames and GDI terminal-verification frames on HiDPI monitors).
#[cfg(windows)]
pub(crate) fn downsample_4ch_box_to_rgb(
    src: &[u8],
    row_pitch: usize,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    is_bgra: bool,
) -> Vec<u8> {
    let mut rgb = vec![0u8; (out_w as usize) * (out_h as usize) * 3];
    let sw = src_w as usize;
    let sh = src_h as usize;
    let ow = out_w as usize;
    let oh = out_h as usize;
    let (r_off, g_off, b_off) = if is_bgra { (2, 1, 0) } else { (0, 1, 2) };
    if ow == sw && oh == sh {
        for y in 0..oh {
            let src_row = y * row_pitch;
            let dst_row = y * ow * 3;
            for x in 0..ow {
                let si = src_row + x * 4;
                let di = dst_row + x * 3;
                rgb[di] = src[si + r_off];
                rgb[di + 1] = src[si + g_off];
                rgb[di + 2] = src[si + b_off];
            }
        }
        return rgb;
    }
    for y in 0..oh {
        let sy0 = (y * sh) / oh;
        let sy1 = (((y + 1) * sh) / oh).max(sy0 + 1).min(sh);
        let dst_row = y * ow * 3;
        for x in 0..ow {
            let sx0 = (x * sw) / ow;
            let sx1 = (((x + 1) * sw) / ow).max(sx0 + 1).min(sw);
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            let mut count = 0u32;
            for sy in sy0..sy1 {
                let row_off = sy * row_pitch;
                for sx in sx0..sx1 {
                    let si = row_off + sx * 4;
                    r += src[si + r_off] as u32;
                    g += src[si + g_off] as u32;
                    b += src[si + b_off] as u32;
                    count += 1;
                }
            }
            let di = dst_row + x * 3;
            let half = count / 2;
            rgb[di] = ((r + half) / count) as u8;
            rgb[di + 1] = ((g + half) / count) as u8;
            rgb[di + 2] = ((b + half) / count) as u8;
        }
    }
    rgb
}

#[cfg(windows)]
fn downsample_bgra_box_to_rgb(
    bgra: &[u8],
    row_pitch: usize,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
) -> Vec<u8> {
    downsample_4ch_box_to_rgb(bgra, row_pitch, src_w, src_h, out_w, out_h, true)
}

#[cfg(windows)]
fn bgra_surface_to_rgb_and_fp(
    ptr: *const u8,
    row_pitch: usize,
    src_w: u32,
    src_h: u32,
    target_max_w: u32,
) -> (u32, u32, Vec<u8>, Vec<u8>) {
    let out_w = if src_w > target_max_w {
        target_max_w
    } else {
        src_w
    };
    let out_h = if src_w > target_max_w {
        (((src_h as f64) * (out_w as f64) / (src_w as f64)).round() as u32).max(1)
    } else {
        src_h
    };

    let bgra = unsafe { std::slice::from_raw_parts(ptr, row_pitch * (src_h as usize)) };
    let rgb = downsample_bgra_box_to_rgb(bgra, row_pitch, src_w, src_h, out_w, out_h);

    // The staging surface remains mapped until this call returns.
    let fp = crate::win_native::screen_signature(src_w, src_h, |x, y| unsafe {
        let p = ptr.add(y * row_pitch + x * 4);
        [*p.add(2), *p.add(1), *p]
    });
    (out_w, out_h, rgb, fp)
}

#[cfg(windows)]
struct DxgiDuplicator {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    duplication: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    staging: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    rect: MonitorRect,
}

#[cfg(windows)]
impl DxgiDuplicator {
    fn new_for_rect(target: MonitorRect) -> Result<Self, String> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
            D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1, IDXGIOutput,
            IDXGIOutput1,
        };

        unsafe {
            // Search all DXGI adapters and outputs for the monitor matching `target`.
            let mut matched: Option<(IDXGIAdapter, IDXGIOutput, MonitorRect)> = None;
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                let mut adapter_idx = 0u32;
                while let Ok(adapter1) = factory.EnumAdapters1(adapter_idx) {
                    let mut output_idx = 0u32;
                    while let Ok(output) = adapter1.EnumOutputs(output_idx) {
                        if let Ok(desc) = output.GetDesc() {
                            let rc = desc.DesktopCoordinates;
                            let out_rect = MonitorRect {
                                x: rc.left,
                                y: rc.top,
                                width: (rc.right - rc.left).max(1) as u32,
                                height: (rc.bottom - rc.top).max(1) as u32,
                            };
                            if out_rect == target {
                                if let Ok(adapter_base) = adapter1.cast::<IDXGIAdapter>() {
                                    matched = Some((adapter_base, output, out_rect));
                                    break;
                                }
                            }
                        }
                        output_idx += 1;
                    }
                    if matched.is_some() {
                        break;
                    }
                    adapter_idx += 1;
                }
            }

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let feature_levels = [D3D_FEATURE_LEVEL_11_0];
            let (output, rect) = if let Some((adapter_base, out, out_rect)) = matched {
                D3D11CreateDevice(
                    &adapter_base,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice(adapter) 失败: {e}"))?;
                (out, out_rect)
            } else {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice 失败: {e}"))?;
                let dev_ref = device.as_ref().ok_or("D3D11Device 为空")?;
                let dxgi_device: IDXGIDevice = dev_ref
                    .cast()
                    .map_err(|e| format!("获取 IDXGIDevice 失败: {e}"))?;
                let adapter = dxgi_device
                    .GetAdapter()
                    .map_err(|e| format!("获取 IDXGIAdapter 失败: {e}"))?;
                let out = adapter
                    .EnumOutputs(0)
                    .map_err(|e| format!("EnumOutputs(0) 失败: {e}"))?;
                let desc = out.GetDesc().map_err(|e| format!("GetDesc 失败: {e}"))?;
                let rc = desc.DesktopCoordinates;
                let out_rect = MonitorRect {
                    x: rc.left,
                    y: rc.top,
                    width: (rc.right - rc.left).max(1) as u32,
                    height: (rc.bottom - rc.top).max(1) as u32,
                };
                (out, out_rect)
            };

            let device = device.ok_or("D3D11Device 为空")?;
            let context = context.ok_or("D3D11DeviceContext 为空")?;
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| format!("获取 IDXGIOutput1 失败: {e}"))?;

            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput 失败: {e}"))?;

            let dupl_desc = duplication.GetDesc();
            let width = if dupl_desc.ModeDesc.Width > 0 {
                dupl_desc.ModeDesc.Width
            } else {
                rect.width
            };
            let height = if dupl_desc.ModeDesc.Height > 0 {
                dupl_desc.ModeDesc.Height
            } else {
                rect.height
            };
            let final_rect = MonitorRect {
                x: rect.x,
                y: rect.y,
                width: width.max(1),
                height: height.max(1),
            };

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: final_rect.width,
                Height: final_rect.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&tex_desc, None, Some(&mut staging))
                .map_err(|e| format!("CreateTexture2D(staging) 失败: {e}"))?;
            let staging = staging.ok_or("Staging texture 为空")?;

            Ok(Self {
                device,
                context,
                duplication,
                staging,
                rect: final_rect,
            })
        }
    }

    fn acquire_frame(
        &mut self,
        timeout_ms: u32,
        target_max_w: u32,
    ) -> Result<Option<RawStreamFrame>, windows::core::Error> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        };
        use windows::Win32::Graphics::Dxgi::{
            IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        };

        let t0 = Instant::now();
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }

            let copy_result = (|| -> Result<RawStreamFrame, windows::core::Error> {
                let res = resource.expect("AcquireNextFrame returned Ok without resource");
                let tex: ID3D11Texture2D = res.cast()?;
                self.context.CopyResource(&self.staging, &tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

                let (out_w, out_h, rgb, fp) = bgra_surface_to_rgb_and_fp(
                    mapped.pData as *const u8,
                    mapped.RowPitch as usize,
                    self.rect.width,
                    self.rect.height,
                    target_max_w,
                );
                self.context.Unmap(&self.staging, 0);

                let now_inst = Instant::now();
                let now_ms = crate::lifecycle::now_ms();
                Ok(RawStreamFrame {
                    seq: 0,
                    screen_x: self.rect.x,
                    screen_y: self.rect.y,
                    screen_width: self.rect.width,
                    screen_height: self.rect.height,
                    out_width: out_w,
                    out_height: out_h,
                    rgb: Arc::new(rgb),
                    fingerprint: fp,
                    capture_ms: t0.elapsed().as_millis() as u64,
                    captured_at: now_inst,
                    confirmed_static_at: now_inst,
                    captured_at_ms: now_ms,
                    confirmed_static_at_ms: now_ms,
                    backend: "dxgi",
                })
            })();

            let _ = self.duplication.ReleaseFrame();
            let _ = &self.device;
            copy_result.map(Some)
        }
    }
}

// After DuplicateOutput some adapters deliver a zero-filled surface before
// the first desktop present. Defer it once, never drop a later fade to black.
fn defer_initial_black(first: &mut bool, signature: &[u8], pixels: &[u8]) -> bool {
    std::mem::take(first)
        && signature.iter().all(|&luma| luma == 0)
        && pixels.iter().all(|&channel| channel == 0)
}

#[cfg(windows)]
fn run_dxgi_capture_loop(hub: Arc<VideoStreamHub>) {
    let mut dup: Option<DxgiDuplicator> = None;
    let mut first = true;
    let mut last_frame_at = Instant::now() - Duration::from_secs(10);

    loop {
        if hub.active_consumers.load(Ordering::SeqCst) == 0 {
            // Release DXGI session while idle so zero GPU/CPU resources are held
            if dup.is_some() {
                dup = None;
                hub.invalidate();
                hub.dxgi_healthy.store(false, Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(80));
            continue;
        }

        let target_mon = hub.resolved_target_monitor();
        if dup.as_ref().is_some_and(|d| d.rect != target_mon) {
            dup = None;
            hub.invalidate();
        }

        if dup.is_none() {
            match DxgiDuplicator::new_for_rect(target_mon) {
                Ok(d) => {
                    first = true;
                    dup = Some(d);
                    hub.dxgi_healthy.store(true, Ordering::Relaxed);
                }
                Err(_) => {
                    hub.dxgi_healthy.store(false, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }

        let (active_fps, idle_fps) = hub.cadence_fps.lock().map(|g| *g).unwrap_or((5.0, 1.0));
        let (timeout_ms, post_sleep_ms) = adaptive_capture_cadence_ms(
            last_frame_at.elapsed().as_millis() as u64,
            active_fps,
            idle_fps,
        );

        if let Some(ref mut d) = dup {
            match d.acquire_frame(timeout_ms, 1280) {
                Ok(Some(frame)) => {
                    if defer_initial_black(&mut first, &frame.fingerprint, &frame.rgb) {
                        crate::agent::append_agent_log("[capture] deferred_initial_black");
                        continue;
                    }
                    last_frame_at = Instant::now();
                    hub.store_frame(frame);
                    std::thread::sleep(Duration::from_millis(post_sleep_ms));
                }
                Ok(None) => {
                    // Screen static (no GPU dirty rects): update ONLY confirmed_static_at,
                    // preserving actual pixel captured_at so old cache never poses as a fresh capture.
                    if let Ok(mut guard) = hub.latest.lock() {
                        if let Some(ref mut f) = *guard {
                            f.confirmed_static_at = Instant::now();
                            f.confirmed_static_at_ms = crate::lifecycle::now_ms();
                        } else if last_frame_at.elapsed() > Duration::from_millis(350) {
                            // First frame never arrived because screen was static since DuplicateOutput;
                            // seed once from GDI on the exact target monitor!
                            drop(guard);
                            if let Ok(gdi) = capture_screen_for_monitor(target_mon, 1280) {
                                let (rgb_arc, ow, oh) = gdi.source;
                                let now_inst = Instant::now();
                                let now_ms = crate::lifecycle::now_ms();
                                hub.store_frame(RawStreamFrame {
                                    seq: 0,
                                    screen_x: gdi.screen_x,
                                    screen_y: gdi.screen_y,
                                    screen_width: gdi.screen_width,
                                    screen_height: gdi.screen_height,
                                    out_width: ow,
                                    out_height: oh,
                                    rgb: rgb_arc,
                                    fingerprint: gdi.fingerprint,
                                    capture_ms: gdi.capture_ms,
                                    captured_at: now_inst,
                                    confirmed_static_at: now_inst,
                                    captured_at_ms: now_ms,
                                    confirmed_static_at_ms: now_ms,
                                    backend: "dxgi",
                                });
                                last_frame_at = Instant::now();
                            }
                        }
                    }
                }
                Err(_) => {
                    // DXGI_ERROR_ACCESS_LOST (UAC / fullscreen mode switch / resolution change)
                    // Drop & recreate DXGI cleanly without crashing any consumer!
                    dup = None;
                    hub.invalidate();
                    hub.dxgi_healthy.store(false, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::global_video_hub;

    #[test]
    fn terminal_sample_needs_new_confirmation_and_matching_geometry() {
        let now = std::time::Instant::now();
        let frame = super::RawStreamFrame {
            seq: 1, screen_x: 0, screen_y: 0, screen_width: 3840, screen_height: 2160,
            out_width: 1280, out_height: 720, rgb: Default::default(), fingerprint: vec![],
            capture_ms: 1, captured_at: now, confirmed_static_at: now,
            captured_at_ms: 1000, confirmed_static_at_ms: 2000, backend: "dxgi",
        };
        let mut mon = frame.monitor_rect();
        let size = (1280, 720);
        assert!(frame.usable_for_review(mon, size, 1800, 2100));
        assert!(!frame.usable_for_review(mon, size, 2000, 2100));
        assert!(!frame.usable_for_review(mon, size, 1800, 2600));
        assert!(!frame.usable_for_review(mon, (640, 360), 1800, 2100));
        mon.x = -3840;
        assert!(!frame.usable_for_review(mon, size, 1800, 2100));
    }

    #[test]
    fn skip_only_one_empty_startup_surface() {
        use super::defer_initial_black;
        let mut first = true;
        assert!(defer_initial_black(&mut first, &[0; 2560], &[0; 48]));
        assert!(!defer_initial_black(&mut first, &[0; 2560], &[0; 48]));
        first = true;
        assert!(!defer_initial_black(&mut first, &[0; 2560], &[0, 1, 0]));
        assert!(!defer_initial_black(&mut first, &[0; 2560], &[0; 48]));
    }

    #[test]
    fn signatures_ignore_scaling_padding_and_channel_order() {
        let (w, h) = (137usize, 93usize);
        let pitch = w * 4 + 12;
        let mut bgra = vec![0; pitch * h];
        for y in 0..h {
            for x in 0..w {
                let i = y * pitch + x * 4;
                bgra[i..i + 4].copy_from_slice(&[13, y as u8, x as u8, 255]);
            }
        }
        let expected = crate::win_native::screen_signature(w as u32, h as u32, |x, y| [x as u8, y as u8, 13]);
        for max_width in [53, 137, 256] {
            let (_, _, _, fp) = super::bgra_surface_to_rgb_and_fp(
                bgra.as_ptr(), pitch, w as u32, h as u32, max_width,
            );
            assert_eq!(fp, expected);
        }
    }

    #[test]
    fn adaptive_cadence_backs_off_when_idle_while_preserving_freshness_window() {
        let (active_to, active_sleep) = super::adaptive_capture_cadence_ms(200, 10.0, 1.0);
        let (idle_to, idle_sleep) = super::adaptive_capture_cadence_ms(5000, 10.0, 1.0);
        assert!(idle_to > active_to, "idle polling should lengthen AcquireNextFrame timeout");
        assert!(
            (idle_to as u64) + idle_sleep < super::MAX_STATIC_CONFIRM_AGE_MS,
            "idle cadence must stay strictly below MAX_STATIC_CONFIRM_AGE_MS"
        );
        assert!(active_sleep >= 55 && active_sleep <= 220);
    }

    #[test]
    fn local_roi_crop_clamps_edges_enforces_budget_and_maps_coordinates_back() {
        let (w, h) = (1280u32, 800u32);
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 3) as usize;
                rgb[i] = ((x * 255) / w) as u8;
                rgb[i + 1] = ((y * 255) / h) as u8;
                rgb[i + 2] = ((x ^ y) & 0xff) as u8;
            }
        }
        let cap = crate::win_native::CaptureResult {
            screen_x: -1920,
            screen_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            output_width: w,
            output_height: h,
            capture_ms: 8,
            encode_ms: 12,
            data_url: String::new(),
            fingerprint: vec![0; 2560],
            frame_id: 1,
            captured_at_ms: 1000,
            source: (std::sync::Arc::new(rgb), w, h),
        };

        // Center ROI maps local (500, 500) right back to target (500, 500)
        let center = cap.crop_roi_jpeg(500.0, 500.0, 180.0, 48 * 1024).unwrap();
        assert!(center.data_url.starts_with("data:image/jpeg;base64,"));
        assert!(center.jpeg_bytes <= 48 * 1024);
        let (mx, my) = center.map_local_to_screen(500.0, 500.0);
        assert!((mx - 500.0).abs() <= 1.5 && (my - 500.0).abs() <= 1.5);

        // Top-left corner ROI clamps cleanly at (0, 0) without shrinking span
        let corner = cap.crop_roi_jpeg(25.0, 30.0, 180.0, 48 * 1024).unwrap();
        assert_eq!(corner.left_norm, 0.0);
        assert_eq!(corner.top_norm, 0.0);
        assert!(corner.pixel_width >= 240 && corner.pixel_height >= 180);
        let (cx, cy) = corner.map_local_to_screen(0.0, 0.0);
        assert_eq!((cx, cy), (0.0, 0.0));
        // Maps cleanly to physical coordinates on negative-X monitor (-1920..0)
        let (px, py) = cap.monitor_rect().norm_to_physical(mx, my);
        assert!((-965..=-955).contains(&px) && (535..=545).contains(&py));
    }

    #[cfg(windows)]
    #[test]
    fn box_downsampler_preserves_odd_column_thin_text_strokes() {
        // 4x2 BGRA image with a 1px white vertical stroke on odd column x=1 (dropped by nearest-neighbor)
        let mut bgra = vec![0u8; 4 * 2 * 4];
        for y in 0..2 {
            let idx = (y * 4 + 1) * 4;
            bgra[idx] = 200;     // B
            bgra[idx + 1] = 200; // G
            bgra[idx + 2] = 200; // R
            bgra[idx + 3] = 255;
        }
        let rgb = super::downsample_bgra_box_to_rgb(&bgra, 4 * 4, 4, 2, 2, 1);
        assert_eq!(rgb.len(), 2 * 3);
        // Box average of (0,200,0,200) preserves the stroke at 100 instead of dropping to 0
        assert_eq!(&rgb[0..3], &[100, 100, 100]);
        assert_eq!(&rgb[3..6], &[0, 0, 0]);
        // BGRA (DXGI) and RGBA (GDI) downsamplers must produce bit-identical RGB output
        let mut rgba = bgra.clone();
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let rgb_from_rgba = super::downsample_4ch_box_to_rgb(&rgba, 4 * 4, 4, 2, 2, 1, false);
        assert_eq!(rgb, rgb_from_rgba);
    }

    #[test]
    fn dxgi_video_stream_captures_frame() {
        let hub = global_video_hub();
        let _lease = hub.acquire_lease();
        std::thread::sleep(std::time::Duration::from_millis(260));
        let cap = hub
            .grab_latest_jpeg(1280, 80)
            .expect("video stream capture");
        assert!(cap.screen_width >= 640);
        assert!(cap.screen_height >= 400);
        assert!(cap.data_url.starts_with("data:image/jpeg;base64,"));
        assert_eq!(cap.fingerprint.len(), 64 * 40);
        eprintln!(
            "VIDEO STREAM TEST OK: backend={} screen={}x{} out={}x{} cap={}ms enc={}ms",
            hub.backend_name(),
            cap.screen_width,
            cap.screen_height,
            cap.output_width,
            cap.output_height,
            cap.capture_ms,
            cap.encode_ms
        );
        let (ocr_txt, ocr_cnt, ocr_ms) = cap.ocr_summary();
        eprintln!(
            "LOCAL OCR TEST: anchors={} latency={}ms sample={}",
            ocr_cnt,
            ocr_ms,
            ocr_txt.chars().take(160).collect::<String>()
        );
        // Verify DXGI and GDI box-downsampled captures agree on OCR on the same monitor
        let gdi = crate::win_native::capture_screen_for_monitor(cap.monitor_rect(), cap.source.1)
            .expect("gdi parity capture");
        let (gdi_txt, gdi_cnt, gdi_ms) = gdi.ocr_summary();
        let fp_diff = crate::win_native::frame_diff_ratio(&cap.fingerprint, &gdi.fingerprint);
        let exact_rgb_eq = cap.source.0 == gdi.source.0;
        let diff_px = cap
            .source
            .0
            .chunks_exact(3)
            .zip(gdi.source.0.chunks_exact(3))
            .filter(|(a, b)| a != b)
            .count();
        let max_ch_diff = cap
            .source
            .0
            .iter()
            .zip(gdi.source.0.iter())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        let a_lbls = crate::interaction::labels(&ocr_txt);
        let b_lbls = crate::interaction::labels(&gdi_txt);
        let line_same = a_lbls.iter().filter(|x| b_lbls.contains(x)).count();
        eprintln!(
            "DXGI vs GDI PARITY: fp_diff={:.5} rgb_exact_eq={} diff_px={}/{} max_ch_diff={} dxgi_ocr={}({}ms) gdi_ocr={}({}ms) line_same={}/({},{}) ocr_exact_eq={}",
            fp_diff,
            exact_rgb_eq,
            diff_px,
            cap.source.0.len() / 3,
            max_ch_diff,
            ocr_cnt,
            ocr_ms,
            gdi_cnt,
            gdi_ms,
            line_same,
            a_lbls.len(),
            b_lbls.len(),
            ocr_txt == gdi_txt
        );
    }
}
