use crate::ocr_engine::{extract_ocr_anchors_from_rgb, format_ocr_summary};
use crate::win_native::{capture_primary_screen, CaptureResult};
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
    result: CaptureResult,
}

pub struct VideoStreamHub {
    active_consumers: AtomicUsize,
    worker_started: AtomicBool,
    latest: Mutex<Option<RawStreamFrame>>,
    cached_jpeg: Mutex<Option<CachedJpeg>>,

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

impl CaptureResult {
    pub fn ocr_summary(&self) -> (String, usize, u64) {
        let (rgb, w, h) = &self.source;
        let (anchors, ms) = extract_ocr_anchors_from_rgb(rgb, *w, *h, 36);
        (format_ocr_summary(&anchors), anchors.len(), ms)
    }
}

impl VideoStreamHub {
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

    pub fn fresh_signature(&self) -> Option<(u64, u32, u32, Vec<u8>, u64, u64)> {
        let frames = self.latest.lock().ok()?;
        let frame = frames.as_ref()?;
        let now = crate::lifecycle::now_ms();
        signature_is_fresh(frame.captured_at_ms, frame.confirmed_static_at_ms, 0, now).then(|| {
            (
                frame.seq,
                frame.screen_width,
                frame.screen_height,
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

        // Wait up to 450ms for DXGI worker to produce its initial frame after wake-up
        let wait_start = Instant::now();
        let raw_opt = loop {
            if let Ok(guard) = self.latest.lock() {
                if let Some(ref f) = *guard {
                    if f.confirmed_static_at.elapsed() < Duration::from_millis(500)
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
            // Seamless fallback to GDI BitBlt if DXGI is temporarily unavailable (e.g. UAC / RDP)
            return capture_primary_screen(target_max_w);
        };

        // Check cached JPEG for the exact same frame sequence + max_width (only when uncapped)
        if max_jpeg_bytes == usize::MAX {
            if let Ok(c_guard) = self.cached_jpeg.lock() {
                if let Some(ref c) = *c_guard {
                    if c.seq == raw.seq && c.max_width == target_max_w {
                        return Ok(c.result.clone());
                    }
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

        if max_jpeg_bytes == usize::MAX {
            if let Ok(mut c_guard) = self.cached_jpeg.lock() {
                *c_guard = Some(CachedJpeg {
                    seq: raw.seq,
                    max_width: target_max_w,
                    result: res.clone(),
                });
            }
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

    let mut rgb = vec![0u8; (out_w * out_h * 3) as usize];
    unsafe {
        for y in 0..out_h {
            let sy =
                ((y as u64) * (src_h as u64) / (out_h as u64)).min((src_h - 1) as u64) as usize;
            let src_row = ptr.add(sy * row_pitch);
            let dst_row = (y as usize) * (out_w as usize) * 3;
            for x in 0..out_w {
                let sx =
                    ((x as u64) * (src_w as u64) / (out_w as u64)).min((src_w - 1) as u64) as usize;
                let px = src_row.add(sx * 4);
                let di = dst_row + (x as usize) * 3;
                // BGRA -> RGB
                rgb[di] = *px.add(2);
                rgb[di + 1] = *px.add(1);
                rgb[di + 2] = *px;
            }
        }
    }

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
    width: u32,
    height: u32,
}

#[cfg(windows)]
impl DxgiDuplicator {
    fn new() -> Result<Self, String> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
            D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput1};

        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let feature_levels = [D3D_FEATURE_LEVEL_11_0];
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

            let device = device.ok_or("D3D11Device 为空")?;
            let context = context.ok_or("D3D11DeviceContext 为空")?;

            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("获取 IDXGIDevice 失败: {e}"))?;
            let adapter = dxgi_device
                .GetAdapter()
                .map_err(|e| format!("获取 IDXGIAdapter 失败: {e}"))?;
            let output = adapter
                .EnumOutputs(0)
                .map_err(|e| format!("EnumOutputs(0) 失败: {e}"))?;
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
                let desc = output.GetDesc().map_err(|e| format!("GetDesc 失败: {e}"))?;
                (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1) as u32
            };
            let height = if dupl_desc.ModeDesc.Height > 0 {
                dupl_desc.ModeDesc.Height
            } else {
                let desc = output.GetDesc().map_err(|e| format!("GetDesc 失败: {e}"))?;
                (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1) as u32
            };

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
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
                width,
                height,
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
                    self.width,
                    self.height,
                    target_max_w,
                );
                self.context.Unmap(&self.staging, 0);

                let now_inst = Instant::now();
                let now_ms = crate::lifecycle::now_ms();
                Ok(RawStreamFrame {
                    seq: 0,
                    screen_width: self.width,
                    screen_height: self.height,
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

        if dup.is_none() {
            match DxgiDuplicator::new() {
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

        if let Some(ref mut d) = dup {
            match d.acquire_frame(110, 1280) {
                Ok(Some(frame)) => {
                    if defer_initial_black(&mut first, &frame.fingerprint, &frame.rgb) {
                        crate::agent::append_agent_log("[capture] deferred_initial_black");
                        continue;
                    }
                    last_frame_at = Instant::now();
                    hub.store_frame(frame);
                    // Cap background capture at ~12 FPS (~80ms cadence) to stay super lightweight
                    std::thread::sleep(Duration::from_millis(55));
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
                            // seed once from GDI so caller never waits blindly on a static desktop!
                            drop(guard);
                            if let Ok(gdi) = capture_primary_screen(1280) {
                                if let Some(b64) =
                                    gdi.data_url.strip_prefix("data:image/jpeg;base64,")
                                {
                                    if let Ok(bytes) =
                                        base64::engine::general_purpose::STANDARD.decode(b64)
                                    {
                                        if let Ok(img) = image::load_from_memory(&bytes) {
                                            let rgb_img = img.to_rgb8();
                                            let now_inst = Instant::now();
                                            let now_ms = crate::lifecycle::now_ms();
                                            hub.store_frame(RawStreamFrame {
                                                seq: 0,
                                                screen_width: gdi.screen_width,
                                                screen_height: gdi.screen_height,
                                                out_width: rgb_img.width(),
                                                out_height: rgb_img.height(),
                                                rgb: Arc::new(rgb_img.into_raw()),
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
    }
}
