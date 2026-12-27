use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct OcrAnchor {
    pub text: String,
    pub norm_x: i32,
    pub norm_y: i32,
}

struct OcrRequest {
    rgb: Vec<u8>,
    width: u32,
    height: u32,
    max_anchors: usize,
    deadline: Instant,
    reply: mpsc::Sender<(Vec<OcrAnchor>, u64)>,
}

/// Timeout for local WinRT OCR per frame. Dense IDE / file-dialog screens often need
/// 650–900ms; paired with latest-wins queue draining, 1100ms avoids empty-anchor blackouts
/// without ever causing multi-turn backlog cascades.
const OCR_TIMEOUT_MS: u64 = 1100;

fn drain_latest_request<T>(first: T, rx: &mpsc::Receiver<T>) -> T {
    let mut latest = first;
    while let Ok(newer) = rx.try_recv() {
        latest = newer;
    }
    latest
}

static OCR_TX: OnceLock<Mutex<mpsc::Sender<OcrRequest>>> = OnceLock::new();

#[cfg(windows)]
fn ensure_ocr_worker() -> &'static Mutex<mpsc::Sender<OcrRequest>> {
    OCR_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<OcrRequest>();
        std::thread::Builder::new()
            .name("winrt-ocr-mta".to_string())
            .spawn(move || {
                use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
                let ro_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED).is_ok() };

                // Initialize OcrEngine ONCE on this dedicated MTA thread to eliminate per-frame cold start
                let engine = windows::Media::Ocr::OcrEngine::TryCreateFromUserProfileLanguages().ok();

                while let Ok(first_req) = rx.recv() {
                    // Latest-wins draining: never waste 600ms running OCR on a stale frame
                    // while a fresher request is already waiting in the channel.
                    let req = drain_latest_request(first_req, &rx);
                    if Instant::now() >= req.deadline {
                        continue;
                    }
                    let t0 = Instant::now();
                    let anchors = if let Some(ref eng) = engine {
                        run_ocr_with_engine(eng, &req.rgb, req.width, req.height, req.max_anchors)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let _ = req.reply.send((anchors, t0.elapsed().as_millis() as u64));
                }

                if ro_ok {
                    unsafe { RoUninitialize() };
                }
            })
            .ok();
        Mutex::new(tx)
    })
}

#[cfg(windows)]
fn run_ocr_with_engine(
    engine: &windows::Media::Ocr::OcrEngine,
    rgb: &[u8],
    width: u32,
    height: u32,
    max_anchors: usize,
) -> windows::core::Result<Vec<OcrAnchor>> {
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Storage::Streams::DataWriter;

    if width == 0 || height == 0 || rgb.len() < (width as usize * height as usize * 3) {
        return Ok(Vec::new());
    }

    let px_count = (width as usize) * (height as usize);
    let mut bgra = Vec::with_capacity(px_count * 4);
    for chunk in rgb.chunks_exact(3).take(px_count) {
        bgra.push(chunk[2]);
        bgra.push(chunk[1]);
        bgra.push(chunk[0]);
        bgra.push(255);
    }

    let writer = DataWriter::new()?;
    writer.WriteBytes(&bgra)?;
    let ibuf = writer.DetachBuffer()?;

    let sb = SoftwareBitmap::CreateCopyFromBuffer(
        &ibuf,
        BitmapPixelFormat::Bgra8,
        width as i32,
        height as i32,
    )?;

    let ocr_res = engine.RecognizeAsync(&sb)?.get()?;
    let lines = ocr_res.Lines()?;
    let line_count = lines.Size()?;

    let mut anchors = Vec::new();
    for i in 0..line_count {
        let line = lines.GetAt(i)?;
        let raw_text = line.Text()?.to_string();
        let trimmed = clean_ocr_line(&raw_text);
        if trimmed.is_empty() || trimmed.chars().count() > 26 || is_noisy_ocr_fragment(&trimmed) {
            continue;
        }

        let words = line.Words()?;
        let w_count = words.Size()?;
        if w_count == 0 {
            continue;
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for j in 0..w_count {
            let w = words.GetAt(j)?;
            let rect = w.BoundingRect()?;
            min_x = min_x.min(rect.X);
            min_y = min_y.min(rect.Y);
            max_x = max_x.max(rect.X + rect.Width);
            max_y = max_y.max(rect.Y + rect.Height);
        }
        if max_x <= min_x || max_y <= min_y {
            continue;
        }
        let cx = ((min_x + max_x) * 0.5 / (width as f32) * 1000.0).round() as i32;
        let cy = ((min_y + max_y) * 0.5 / (height as f32) * 1000.0).round() as i32;
        anchors.push(OcrAnchor {
            text: trimmed,
            norm_x: cx.clamp(0, 1000),
            norm_y: cy.clamp(0, 1000),
        });
        if anchors.len() >= max_anchors {
            break;
        }
    }
    Ok(anchors)
}

/// Runs 100% local, zero-cost Windows.Media.Ocr on a dedicated RoInitialize(MTA) worker thread
/// with latest-wins stale-frame draining and a bounded timeout so it can never block or pile up.
#[cfg(windows)]
pub fn extract_ocr_anchors_from_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    max_anchors: usize,
) -> (Vec<OcrAnchor>, u64) {
    if width == 0 || height == 0 || rgb.len() < (width as usize * height as usize * 3) {
        return (Vec::new(), 0);
    }
    let tx_lock = ensure_ocr_worker();
    let (reply_tx, reply_rx) = mpsc::channel();
    let timeout = Duration::from_millis(OCR_TIMEOUT_MS);
    let req = OcrRequest {
        rgb: rgb.to_vec(),
        width,
        height,
        max_anchors,
        deadline: Instant::now() + timeout,
        reply: reply_tx,
    };
    if let Ok(tx) = tx_lock.lock() {
        if tx.send(req).is_err() {
            return (Vec::new(), 0);
        }
    } else {
        return (Vec::new(), 0);
    }
    match reply_rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(_) => (Vec::new(), OCR_TIMEOUT_MS),
    }
}

#[cfg(not(windows))]
pub fn extract_ocr_anchors_from_rgb(
    _rgb: &[u8],
    _width: u32,
    _height: u32,
    _max_anchors: usize,
) -> (Vec<OcrAnchor>, u64) {
    (Vec::new(), 0)
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF)
}

/// Removes artificial spaces that Windows Chinese OCR inserts between CJK characters.
fn clean_ocr_line(raw: &str) -> String {
    let chars: Vec<char> = raw.trim().chars().collect();
    let mut out = String::with_capacity(raw.len());
    for i in 0..chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            let prev_cjk = i > 0 && is_cjk(chars[i - 1]);
            let next_cjk = i + 1 < chars.len() && is_cjk(chars[i + 1]);
            if prev_cjk || next_cjk {
                continue;
            }
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// Filters out garbled icon-misread fragments so OCR stays high-signal.
fn is_noisy_ocr_fragment(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return true;
    }
    if chars.len() == 1 && !chars[0].is_alphanumeric() && !is_cjk(chars[0]) {
        return true;
    }
    let sym_count = chars
        .iter()
        .filter(|&&c| {
            !c.is_alphanumeric()
                && !is_cjk(c)
                && c != ' '
                && c != ':'
                && c != '/'
                && c != '-'
                && c != '.'
        })
        .count();
    sym_count * 3 > chars.len()
}

pub fn format_ocr_summary(anchors: &[OcrAnchor]) -> String {
    if anchors.is_empty() {
        return String::new();
    }
    let items: Vec<String> = anchors
        .iter()
        .take(36)
        .map(|a| format!("「{}」({},{})", a.text, a.norm_x, a.norm_y))
        .collect();
    format!(
        "\n【本机OCR画面文字与精确坐标(0..1000)】{}",
        items.join(" | ")
    )
}

#[cfg(test)]
mod tests {
    use super::drain_latest_request;
    use std::sync::mpsc;

    #[test]
    fn ocr_queue_drains_stale_requests_and_keeps_latest() {
        let (tx, rx) = mpsc::channel();
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        tx.send(3).unwrap();
        let first = rx.recv().unwrap();
        assert_eq!(drain_latest_request(first, &rx), 3);
        assert!(rx.try_recv().is_err());
    }
}
