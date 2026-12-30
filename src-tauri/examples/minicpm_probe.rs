use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use liteskydive_lib::model::minicpm_duplex::MiniCpmDuplexSession;
use liteskydive_lib::model::session::{ModelSession, ToolResultPayload};
use liteskydive_lib::model::tools::build_controller_system_prompt;
use liteskydive_lib::model::{SessionEvent, TurnContext};
use std::time::{Duration, Instant};

/// Live end-to-end verification of `MiniCpmDuplexSession` (`minicpm-o-fc-duplex`)
/// through the exact `ModelSession` trait used by `agent/runner.rs` (does NOT move mouse).
#[tokio::main]
async fn main() {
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

    let raw = liteskydive_lib::platform::capture::capture_raw_frame("primary").expect("capture");
    let (jpeg, w, h) =
        liteskydive_lib::platform::capture::encode_rgb_to_jpeg_bytes(&raw.rgb, 960, 72)
            .expect("encode");
    let img_b64 = BASE64.encode(&jpeg);
    println!("[CAPTURE] {}x{} jpeg={} bytes", w, h, jpeg.len());

    let goal = "请先调用 click 工具点击屏幕中心 (500, 500)，收到回执后再调用 finish 工具完成任务。";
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
        .send_user_text(
            format!("请开始执行任务：{goal}"),
            true,
            turn1,
        )
        .await
        .expect("send_user_text");

    let mut first_call_id: Option<String> = None;
    let dl1 = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl1 {
        match tokio::time::timeout(Duration::from_secs(6), events.recv()).await {
            Ok(Some(SessionEvent::Subtitle(s))) => print!("[SUB1] {s}"),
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
                    println!("  -> call_id={} action={} reason={:?}", c.call_id, c.action.short_label(), c.reason);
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
                    receipt_json: "{\"ok\":true,\"code\":\"ok\",\"detail\":\"已模拟点击屏幕中心\",\"screenChanged\":true}".to_string(),
                }],
                img_b64,
                None,
                "上一步点击已执行成功，请立即调用 finish(status=\"completed\") 结束任务。".to_string(),
                turn2,
            )
            .await
            .expect("send_tool_results");

        let dl2 = Instant::now() + Duration::from_secs(12);
        while Instant::now() < dl2 {
            match tokio::time::timeout(Duration::from_secs(6), events.recv()).await {
                Ok(Some(SessionEvent::Subtitle(s))) => print!("[SUB2] {s}"),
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
                        println!("  -> call_id={} action={} reason={:?}", c.call_id, c.action.short_label(), c.reason);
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
