use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::RgbImage;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::time::Instant;

use crate::platform::privilege::{foreground_window_info, WindowRect};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub is_primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl MonitorInfo {
    pub fn as_rect(&self) -> WindowRect {
        WindowRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureResult {
    pub screen_x: i32,
    pub screen_y: i32,
    pub screen_width: u32,
    pub screen_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub capture_ms: u64,
    pub encode_ms: u64,
    pub backend: String,
    pub data_url: String,
}

pub struct RawFrame {
    pub monitor: MonitorInfo,
    pub rgb: RgbImage,
    pub capture_ms: u64,
    pub backend: &'static str,
}

#[cfg(windows)]
pub fn list_monitors() -> Vec<MonitorInfo> {
    use std::mem::size_of;
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut info as *mut _ as *mut _).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let raw_name = &info.szDevice;
            let end = raw_name.iter().position(|&c| c == 0).unwrap_or(raw_name.len());
            let name = String::from_utf16_lossy(&raw_name[..end]);
            list.push(MonitorInfo {
                index: list.len(),
                name,
                is_primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
            });
        }
        BOOL(1)
    }

    let mut monitors: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_proc),
            LPARAM(&mut monitors as *mut _ as isize),
        );
    }

    monitors.sort_by_key(|m| (!m.is_primary, m.x, m.y));
    for (idx, m) in monitors.iter_mut().enumerate() {
        m.index = idx;
    }
    monitors
}

/// Returns the true Windows desktop work area (`MONITORINFO.rcWork`, excluding bottom/top/side/
/// double-height taskbars) for the monitor nearest to physical screen coordinate `(x, y)` (P2-02).
#[cfg(windows)]
pub fn work_area_containing_point(x: i32, y: i32) -> Option<WindowRect> {
    use std::mem::size_of;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            let r = info.rcWork;
            return Some(WindowRect {
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(1),
                height: (r.bottom - r.top).max(1),
            });
        }
        None
    }
}

#[cfg(not(windows))]
pub fn work_area_containing_point(_x: i32, _y: i32) -> Option<WindowRect> {
    resolve_monitor("primary").ok().map(|m| m.as_rect())
}

#[cfg(not(windows))]
pub fn list_monitors() -> Vec<MonitorInfo> {
    vec![MonitorInfo {
        index: 0,
        name: "DISPLAY1".to_string(),
        is_primary: true,
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    }]
}

/// Resolves the active capture monitor according to `selector`:
/// `"primary"`, `"active_window"`, or `"monitor:<index>"`.
pub fn resolve_monitor(selector: &str) -> Result<MonitorInfo, String> {
    let monitors = list_monitors();
    if monitors.is_empty() {
        return Err("未检测到可用显示器".to_string());
    }

    if let Some(idx_str) = selector.strip_prefix("monitor:") {
        if let Ok(idx) = idx_str.parse::<usize>() {
            if let Some(m) = monitors.get(idx) {
                return Ok(m.clone());
            }
        }
    }

    if selector == "active_window" {
        if let Some(fg) = foreground_window_info() {
            let cx = fg.rect.x + fg.rect.width / 2;
            let cy = fg.rect.y + fg.rect.height / 2;
            if let Some(m) = monitors.iter().find(|m| {
                cx >= m.x && cx < m.x + m.width && cy >= m.y && cy < m.y + m.height
            }) {
                return Ok(m.clone());
            }
        }
    }

    Ok(monitors
        .iter()
        .find(|m| m.is_primary)
        .cloned()
        .unwrap_or_else(|| monitors[0].clone()))
}

/// Fast sampled check to detect completely black uninitialized DXGI textures.
fn is_frame_all_black(rgb: &RgbImage) -> bool {
    let raw = rgb.as_raw();
    if raw.is_empty() {
        return true;
    }
    // Sample every ~997 bytes (prime stride) across the entire frame to avoid false positives.
    let step = 997usize.min(raw.len()).max(1);
    let mut idx = 0usize;
    while idx < raw.len() {
        if raw[idx] != 0 {
            return false;
        }
        idx += step;
    }
    true
}

/// Captures a single frame from the target monitor.
/// Tries DXGI Desktop Duplication first (verifying an actual presented BGRA frame with
/// `LastPresentTime != 0` and non-black pixels), then falls back seamlessly to GDI BitBlt
/// (which handles completely static desktops and HDR tone-mapping, and honors `WDA_EXCLUDEFROMCAPTURE`).
#[cfg(windows)]
pub fn capture_raw_frame(selector: &str) -> Result<RawFrame, String> {
    let monitor = resolve_monitor(selector)?;
    let started = Instant::now();

    if let Ok(rgb) = capture_dxgi_once(&monitor) {
        if !is_frame_all_black(&rgb) {
            return Ok(RawFrame {
                monitor,
                rgb,
                capture_ms: started.elapsed().as_millis() as u64,
                backend: "dxgi",
            });
        }
        tracing::debug!("DXGI 首帧为空白全黑帧，自动回退 GDI BitBlt");
    }

    let rgb = capture_gdi_bitblt(&monitor)?;
    Ok(RawFrame {
        monitor,
        rgb,
        capture_ms: started.elapsed().as_millis() as u64,
        backend: "gdi",
    })
}

#[cfg(not(windows))]
pub fn capture_raw_frame(selector: &str) -> Result<RawFrame, String> {
    let monitor = resolve_monitor(selector)?;
    let rgb = RgbImage::new(monitor.width.max(1) as u32, monitor.height.max(1) as u32);
    Ok(RawFrame {
        monitor,
        rgb,
        capture_ms: 0,
        backend: "stub",
    })
}

#[cfg(windows)]
fn capture_dxgi_once(monitor: &MonitorInfo) -> Result<RgbImage, String> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, DXGI_OUTDUPL_FRAME_INFO,
    };

    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;

        let mut adapter_idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            adapter_idx += 1;
            let mut output_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(output_idx) {
                output_idx += 1;
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                let r = desc.DesktopCoordinates;
                if r.left != monitor.x
                    || r.top != monitor.y
                    || (r.right - r.left) != monitor.width
                    || (r.bottom - r.top) != monitor.height
                {
                    continue;
                }

                let mut device = None;
                let mut context = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;

                let device = device.ok_or("D3D11 device missing")?;
                let context = context.ok_or("D3D11 context missing")?;
                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| format!("cast IDXGIOutput1 failed: {e}"))?;
                let duplication = output1
                    .DuplicateOutput(&device)
                    .map_err(|e| format!("DuplicateOutput failed: {e}"))?;

                // DXGI Desktop Duplication often returns an initial metadata-only frame with
                // `LastPresentTime == 0` and an all-black surface immediately after `DuplicateOutput`.
                // Retry briefly for an actually presented frame; if the desktop is completely static,
                // return Err so caller falls back cleanly to GDI BitBlt.
                for attempt in 0..4u32 {
                    let timeout_ms = if attempt == 0 { 25 } else { 40 };
                    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut resource = None;
                    if duplication
                        .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
                        .is_err()
                    {
                        continue;
                    }

                    let has_desktop_image =
                        frame_info.LastPresentTime != 0 || frame_info.AccumulatedFrames > 0;
                    if !has_desktop_image {
                        let _ = duplication.ReleaseFrame();
                        continue;
                    }

                    let result = (|| -> Result<RgbImage, String> {
                        let desktop_tex: ID3D11Texture2D = resource
                            .ok_or("desktop resource missing")?
                            .cast()
                            .map_err(|e| format!("cast ID3D11Texture2D failed: {e}"))?;

                        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
                        desktop_tex.GetDesc(&mut tex_desc);

                        // HDR / 10-bit surfaces require tone mapping; let GDI handle non-BGRA8 formats cleanly.
                        if tex_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                            return Err(format!("非 8-bit BGRA 格式 ({:?})，回退 GDI", tex_desc.Format));
                        }

                        let staging_desc = D3D11_TEXTURE2D_DESC {
                            Width: tex_desc.Width,
                            Height: tex_desc.Height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: tex_desc.Format,
                            SampleDesc: tex_desc.SampleDesc,
                            Usage: D3D11_USAGE_STAGING,
                            BindFlags: 0,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            MiscFlags: 0,
                        };

                        let mut staging = None;
                        device
                            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                            .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
                        let staging = staging.ok_or("staging texture missing")?;

                        context.CopyResource(&staging, &desktop_tex);

                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        context
                            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                            .map_err(|e| format!("Map staging failed: {e}"))?;

                        let width = tex_desc.Width as usize;
                        let height = tex_desc.Height as usize;
                        let pitch = mapped.RowPitch as usize;
                        let src_ptr = mapped.pData as *const u8;
                        let mut rgb = vec![0u8; width * height * 3];

                        for y in 0..height {
                            let row = std::slice::from_raw_parts(src_ptr.add(y * pitch), width * 4);
                            let dst_row = &mut rgb[y * width * 3..(y + 1) * width * 3];
                            for x in 0..width {
                                let s = x * 4;
                                let d = x * 3;
                                dst_row[d] = row[s + 2];     // R
                                dst_row[d + 1] = row[s + 1]; // G
                                dst_row[d + 2] = row[s];     // B
                            }
                        }

                        context.Unmap(&staging, 0);
                        RgbImage::from_raw(tex_desc.Width, tex_desc.Height, rgb)
                            .ok_or_else(|| "构造 RGB 图像失败".to_string())
                    })();

                    let _ = duplication.ReleaseFrame();
                    return result;
                }

                return Err("DXGI 未收到新呈现帧（静止画面），回退 GDI".to_string());
            }
        }
    }

    Err("未找到匹配的 DXGI 输出".to_string())
}

#[cfg(windows)]
fn capture_gdi_bitblt(monitor: &MonitorInfo) -> Result<RgbImage, String> {
    use std::mem::size_of;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };

    let width = monitor.width.max(1);
    let height = monitor.height.max(1);

    unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return Err("GetDC 失败".to_string());
        }

        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            ReleaseDC(HWND::default(), screen_dc);
            return Err("CreateCompatibleDC 失败".to_string());
        }

        let bmp = CreateCompatibleBitmap(screen_dc, width, height);
        if bmp.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(HWND::default(), screen_dc);
            return Err("CreateCompatibleBitmap 失败".to_string());
        }

        let old_obj = SelectObject(mem_dc, bmp);
        let blt_res = BitBlt(
            mem_dc,
            0,
            0,
            width,
            height,
            screen_dc,
            monitor.x,
            monitor.y,
            SRCCOPY,
        );

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };

        let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
        let lines = if blt_res.is_ok() {
            GetDIBits(
                mem_dc,
                bmp,
                0,
                height as u32,
                Some(bgra.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(HWND::default(), screen_dc);

        if blt_res.is_err() || lines == 0 {
            return Err("GDI BitBlt 截屏失败".to_string());
        }

        let pixel_count = (width as usize) * (height as usize);
        let mut rgb = vec![0u8; pixel_count * 3];
        for i in 0..pixel_count {
            let s = i * 4;
            let d = i * 3;
            rgb[d] = bgra[s + 2];     // R
            rgb[d + 1] = bgra[s + 1]; // G
            rgb[d + 2] = bgra[s];     // B
        }

        RgbImage::from_raw(width as u32, height as u32, rgb)
            .ok_or_else(|| "构造 GDI RGB 图像失败".to_string())
    }
}

/// Encodes an RGB frame to JPEG bytes, resizing proportionally if wider than `max_width`.
pub fn encode_rgb_to_jpeg_bytes(
    rgb: &RgbImage,
    max_width: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32), String> {
    let screen_width = rgb.width();
    let screen_height = rgb.height();
    let max_w = max_width.max(320);

    let owned_resized;
    let target: &RgbImage = if screen_width > max_w {
        let new_h = ((screen_height as f64) * (max_w as f64 / screen_width as f64))
            .round()
            .max(1.0) as u32;
        owned_resized = image::DynamicImage::ImageRgb8(rgb.clone())
            .resize_exact(max_w, new_h, FilterType::Triangle)
            .into_rgb8();
        &owned_resized
    } else {
        rgb
    };

    let output_width = target.width();
    let output_height = target.height();

    let mut jpeg_buf = Cursor::new(Vec::with_capacity(64 * 1024));
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, quality.clamp(40, 95));
    encoder
        .encode(
            target.as_raw(),
            output_width,
            output_height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;

    Ok((jpeg_buf.into_inner(), output_width, output_height))
}

/// Captures a high-resolution native crop (ROI) for normalized `0..1000` coordinates
/// without downscaling the region, allowing models to read tiny text or pure icons.
pub fn capture_roi_zoom_jpeg(
    selector: &str,
    nx: f64,
    ny: f64,
    nw: f64,
    nh: f64,
) -> Result<(Vec<u8>, u32, u32), String> {
    let frame = capture_raw_frame(selector)?;
    let full_w = frame.rgb.width().max(1);
    let full_h = frame.rgb.height().max(1);

    let x0 = ((nx.clamp(0.0, 990.0) / 1000.0) * full_w as f64).floor() as u32;
    let y0 = ((ny.clamp(0.0, 990.0) / 1000.0) * full_h as f64).floor() as u32;
    let rw = ((nw.clamp(20.0, 1000.0) / 1000.0) * full_w as f64)
        .round()
        .max(64.0) as u32;
    let rh = ((nh.clamp(20.0, 1000.0) / 1000.0) * full_h as f64)
        .round()
        .max(64.0) as u32;

    let crop_w = rw.min(full_w.saturating_sub(x0)).max(1);
    let crop_h = rh.min(full_h.saturating_sub(y0)).max(1);

    let cropped = image::imageops::crop_imm(&frame.rgb, x0, y0, crop_w, crop_h).to_image();
    encode_rgb_to_jpeg_bytes(&cropped, 1600, 90)
}

/// Fast sampled pixel difference ratio in `[0.0, 1.0]` between two frames of equal dimensions.
/// Returns `1.0` if dimensions differ (e.g., monitor/resolution change).
pub fn frame_changed_ratio(prev: &RgbImage, curr: &RgbImage) -> f32 {
    if prev.dimensions() != curr.dimensions() {
        return 1.0;
    }
    let a = prev.as_raw();
    let b = curr.as_raw();
    if a.len() < 3 {
        return 0.0;
    }
    let pixel_count = a.len() / 3;
    // Sample ~64,000 pixels (stride ~63) so small text changes (~3000 pixels) register reliably.
    let stride = (pixel_count / 64_000).max(1);
    let mut sampled = 0u32;
    let mut changed = 0u32;
    let mut p = 0usize;
    while p < pixel_count {
        let i = p * 3;
        let dr = a[i].abs_diff(b[i]) as u16;
        let dg = a[i + 1].abs_diff(b[i + 1]) as u16;
        let db = a[i + 2].abs_diff(b[i + 2]) as u16;
        if dr + dg + db > 24 {
            changed += 1;
        }
        sampled += 1;
        p += stride;
    }
    if sampled == 0 {
        0.0
    } else {
        changed as f32 / sampled as f32
    }
}

/// Captures the configured monitor, resizes proportionally to `max_width`,
/// encodes as JPEG, and returns a data URL + timing metrics.
pub fn capture_screen_jpeg(selector: &str, max_width: u32, quality: u8) -> Result<CaptureResult, String> {
    let frame = capture_raw_frame(selector)?;
    let screen_width = frame.rgb.width();
    let screen_height = frame.rgb.height();

    let encode_started = Instant::now();
    let (jpeg_bytes, output_width, output_height) =
        encode_rgb_to_jpeg_bytes(&frame.rgb, max_width, quality)?;
    let b64 = BASE64.encode(&jpeg_bytes);
    let encode_ms = encode_started.elapsed().as_millis() as u64;

    Ok(CaptureResult {
        screen_x: frame.monitor.x,
        screen_y: frame.monitor.y,
        screen_width,
        screen_height,
        output_width,
        output_height,
        capture_ms: frame.capture_ms,
        encode_ms,
        backend: frame.backend.to_string(),
        data_url: format!("data:image/jpeg;base64,{b64}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_monitors_and_capture_jpeg_smoke_test() {
        let monitors = list_monitors();
        assert!(!monitors.is_empty(), "should detect at least one monitor");
        assert!(monitors[0].width > 0 && monitors[0].height > 0);

        let raw = capture_raw_frame("primary").expect("capture primary raw frame");
        assert!(
            !is_frame_all_black(&raw.rgb),
            "captured frame should not be solid black (backend={})",
            raw.backend
        );

        let res = capture_screen_jpeg("primary", 1280, 82).expect("capture primary screen");
        assert!(res.output_width <= 1280 && res.output_width > 0);
        assert!(res.output_height > 0);
        assert!(res.data_url.starts_with("data:image/jpeg;base64,"));
        eprintln!(
            "capture smoke ok: {}x{} -> {}x{} ({}) capture={}ms encode={}ms",
            res.screen_width,
            res.screen_height,
            res.output_width,
            res.output_height,
            res.backend,
            res.capture_ms,
            res.encode_ms
        );
    }
}
