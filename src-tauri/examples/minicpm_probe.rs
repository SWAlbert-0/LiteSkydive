use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use liteskydive_lib::model::minicpm_duplex::MiniCpmDuplexSession;
use liteskydive_lib::model::session::{ModelSession, ToolResultPayload};
use liteskydive_lib::model::tools::build_controller_system_prompt;
use liteskydive_lib::model::{SessionEvent, TurnContext};
use std::time::{Duration, Instant};

/// Generates a clean, zero-PII synthetic 960x600 JPEG test card so default probe runs
/// NEVER capture or upload real user desktop pixels (P1-06).
fn generate_synthetic_test_card_jpeg() -> Vec<u8> {
    let (w, h) = (960u32, 600u32);
    let mut img = image::RgbImage::from_pixel(w, h, image::Rgb([242, 245, 250]));
    // Subtle reference grid
    for y in (0..h).step_by(60) {
        for x in 0..w {
            img.put_pixel(x, y, image::Rgb([220, 226, 236]));
        }
    }
    for x in (0..w).step_by(96) {
        for y in 0..h {
            img.put_pixel(x, y, image::Rgb([220, 226, 236]));
        }
    }
    // Centered target box around normalized (500, 500) -> pixel (480, 300)
    for y in 260..340 {
        for x in 410..550 {
            let border = y < 264 || y >= 336 || x < 414 || x >= 546;
            let color = if border {
                image::Rgb([37, 99, 235])
            } else {
                image::Rgb([219, 234, 254])
            };
            img.put_pixel(x, y, color);
        }
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 75);
    enc.encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .expect("encode synthetic test card");
    buf.into_inner()
}

/// Live end-to-end verification of `MiniCpmDuplexSession` (`minicpm-o-fc-duplex`)
/// through the exact `ModelSession` trait used by `agent/runner.rs` (does NOT move mouse).
///
/// Privacy default: uploads a synthetic test card image. Pass `--live-screen` explicitly
/// to capture the primary display (still guarded by `privacy_blacklist`).
#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("minicpm_wire=info")),
        )
        .try_init();
    let live_screen = std::env::args().any(|a| a == "--live-screen");
    let cfg = liteskydive_lib::config::load_config();
    let provider = cfg
        .providers
        .iter()
        .find(|p| p.id == "modelbest")
        .expect("modelbest provider not found in config");

    if provider.api_key.trim().is_empty() {
        eprintln!("modelbest API Key is empty. Please fill it in Settings -> 模型与接口 first.");
        return;
    }

    let (jpeg, mode_label) = if live_screen {
        if let Some(fg) = liteskydive_lib::platform::privilege::foreground_window_info() {
            if let Some(matched) = liteskydive_lib::agent::executor::match_privacy_blacklist(
                &fg,
                &cfg.privacy_blacklist,
            ) {
                eprintln!(
                    "[PRIVACY BLOCK] 前台窗口命中隐私黑名单 ({matched})，拒绝上传真实桌面截图。"
                );
                return;
            }
        }
        let raw = liteskydive_lib::platform::capture::capture_raw_frame("primary")
            .expect("capture");
        let (jpg, _, _) =
            liteskydive_lib::platform::capture::encode_rgb_to_jpeg_bytes(&raw.rgb, 960, 72)
                .expect("encode");
        (jpg, "live-screen")
    } else {
        (generate_synthetic_test_card_jpeg(), "synthetic-test-card")
    };
    let img_b64 = BASE64.encode(&jpeg);
    println!("[IMAGE] source={mode_label} jpeg={} bytes", jpeg.len());

    let goal = "请先调用 click 工具点击画面正中蓝色矩形 (500, 500)，收到回执后再调用 finish 工具完成任务。";
    let sys_prompt = build_controller_system_prompt(goal, "");

    let t_conn = Instant::now();
    let (session, mut events) =
        MiniCpmDuplexSession::connect(provider, "MiniCPM-o-5.5", sys_prompt)
            .await
            .expect("MiniCpmDuplexSession::connect failed");
    println!(
        "[CONNECTED] protocol={} in {}ms",
        session.protocol_id(),
        t_conn.elapsed().as_millis()
    );

    session
        .push_frame(img_b64.clone(), true)
        .await
        .expect("push_frame");

    // Turn 1: send_user_text
    let t1 = Instant::now();
    let turn1 = TurnContext {
        revision: 1,
        turn_id: 1,
    };
    session
        .send_user_text(format!("请开始执行任务：{goal}"), true, turn1)
        .await
        .expect("send_user_text");

    let mut first_call_id: Option<String> = None;
    let dl1 = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl1 {
        match tokio::time::timeout(Duration::from_secs(6), events.recv()).await {
            Ok(Some(SessionEvent::Subtitle(s))) => print!("[SUB1] {s}"),
            Ok(Some(SessionEvent::TurnProgress { .. })) => {}
            Ok(Some(SessionEvent::ToolCallsBatch {
                calls,
                model_note,
                turn,
                usage,
            })) => {
                println!(
                    "\n[TURN1 BATCH in {}ms] turn={:?} usage={:?} note={:?}",
                    t1.elapsed().as_millis(),
                    turn,
                    usage,
                    model_note
                );
                for c in &calls {
                    println!(
                        "  -> call_id={} action={} reason={:?}",
                        c.call_id,
                        c.action.short_label(),
                        c.reason
                    );
                }
                first_call_id = calls.first().map(|c| c.call_id.clone());
                break;
            }
            Ok(Some(other)) => {
                println!("\n[TURN1 EVENT] {:?}", other);
                if matches!(other, SessionEvent::StreamClosed(_) | SessionEvent::Error(_)) {
                    break;
                }
            }
            _ => {
                println!("\n[TURN1 TIMEOUT]");
                break;
            }
        }
    }

    // Turn 2: send_tool_results (simulated receipt, no mouse movement)
    if let Some(cid) = first_call_id {
        let t2 = Instant::now();
        let turn2 = TurnContext {
            revision: 1,
            turn_id: 2,
        };
        session
            .send_tool_results(
                vec![ToolResultPayload {
                    call_id: cid,
                    receipt_json: "{\"ok\":true,\"code\":\"ok\",\"detail\":\"已模拟点击画面中心\",\"screenChanged\":true}".to_string(),
                }],
                img_b64,
                None,
                "上一步点击已执行成功，请立即调用 finish(status=\"completed\") 结束任务。".to_string(),
                turn2,
            )
            .await
            .expect("send_tool_results");

        let mut nudged = false;
        let dl2 = Instant::now() + Duration::from_secs(12);
        while Instant::now() < dl2 {
            match tokio::time::timeout(Duration::from_secs(6), events.recv()).await {
                Ok(Some(SessionEvent::Subtitle(s))) => print!("[SUB2] {s}"),
                Ok(Some(SessionEvent::TurnProgress { .. })) => {}
                Ok(Some(SessionEvent::TurnFinished { .. })) if !nudged => {
                    nudged = true;
                    let turn3 = TurnContext {
                        revision: 1,
                        turn_id: 3,
                    };
                    let _ = session
                        .send_user_text(
                            "请立即调用 finish(status=\"completed\", summary=\"测试完成\") 工具结束任务。"
                                .to_string(),
                            true,
                            turn3,
                        )
                        .await;
                }
                Ok(Some(SessionEvent::ToolCallsBatch {
                    calls,
                    model_note,
                    turn,
                    usage,
                })) => {
                    println!(
                        "\n[TURN2 BATCH in {}ms] turn={:?} usage={:?} note={:?}",
                        t2.elapsed().as_millis(),
                        turn,
                        usage,
                        model_note
                    );
                    for c in &calls {
                        println!(
                            "  -> call_id={} action={} reason={:?}",
                            c.call_id,
                            c.action.short_label(),
                            c.reason
                        );
                    }
                    break;
                }
                Ok(Some(other)) => {
                    println!("\n[TURN2 EVENT] {:?}", other);
                    if matches!(other, SessionEvent::StreamClosed(_) | SessionEvent::Error(_)) {
                        break;
                    }
                }
                _ => {
                    println!("\n[TURN2 TIMEOUT]");
                    break;
                }
            }
        }
    }

    let _ = session.close().await;
    println!("\n[DONE] MiniCpmDuplexSession closed cleanly.");
}
