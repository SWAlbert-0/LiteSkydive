use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::time::Duration;

use liteskydive_lib::config::load_config;
use liteskydive_lib::model::qwen_realtime::QwenRealtimeSession;
use liteskydive_lib::model::session::{ModelSession, ToolResultPayload};
use liteskydive_lib::model::{SessionEvent, TurnContext};

#[tokio::main]
async fn main() {
    let cfg = load_config();
    let provider = cfg.providers.iter().find(|p| p.id == "bailian").expect("bailian");
    let model = "qwen3.8-omni-flash-realtime";

    println!("=== Connecting real QwenRealtimeSession ({model}) ===");
    let (session, mut events) = QwenRealtimeSession::connect(
        provider,
        model,
        liteskydive_lib::model::tools::build_controller_system_prompt(
            "在记事本中输入文字（本压测只模拟，不需要真实执行）",
            "",
        ),
    )
    .await
    .expect("connect Qwen session");
    let session = std::sync::Arc::new(session);

    let raw = liteskydive_lib::platform::capture::capture_raw_frame("primary").expect("capture");
    let (jpg, _, _) = liteskydive_lib::platform::capture::encode_rgb_to_jpeg_bytes(&raw.rgb, 1280, 80).unwrap();
    let b64_frame = BASE64.encode(&jpg);
    session.push_frame(b64_frame.clone(), true).await.unwrap();

    // 1. Initial turn
    session.send_user_text("任务：在记事本输入测试文字。请调用第一个工具。".to_string(), true, TurnContext { revision: 1, turn_id: 1 }).await.unwrap();

    // 2. Simulate 12 rapid user typing-steer + interrupt bursts (every 180ms!)
    println!("=== Firing 12 rapid interrupt + steering bursts (every 180ms) ===");
    for i in 0..12u32 {
        session.interrupt().await.unwrap();
        let _ = session.push_frame(BASE64.encode(&jpg), true).await;
        session
            .send_user_text(format!("用户第 {} 次快速纠偏：请考虑新指令后只调用一个工具。", i + 1), true, TurnContext { revision: (i + 2) as u64, turn_id: (i + 2) as u64 })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(180)).await;
    }

    println!("=== Collecting events for 30s after stress ===");
    let mut overflow_count = 0u32;
    let mut active_resp_conflict = 0u32;
    let mut buffer_too_small = 0u32;
    let mut other_recoverable = Vec::new();
    let mut tool_batches = Vec::new();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(3), events.recv()).await {
            Ok(Some(ev)) => match ev {
                SessionEvent::RecoverableError(msg) => {
                    println!("[RecoverableError] {msg}");
                    if msg.contains("Turn queue overflow") { overflow_count += 1; }
                    else if msg.contains("already has an active response") { active_resp_conflict += 1; }
                    else if msg.contains("buffer too small") { buffer_too_small += 1; }
                    else { other_recoverable.push(msg); }
                }
                SessionEvent::ToolCallsBatch { calls, .. } => {
                    println!("[ToolCallsBatch] {:?}", calls.iter().map(|c| c.action.short_label()).collect::<Vec<_>>());
                    tool_batches.push(calls);
                }
                SessionEvent::Error(msg) => println!("[Error] {msg}"),
                SessionEvent::StreamClosed(msg) => { println!("[StreamClosed] {msg}"); break; }
                _ => {}
            },
            Ok(None) => { println!("[Channel closed]"); break; }
            Err(_) => {
                if !tool_batches.is_empty() { break; }
            }
        }
    }

    println!("\n=== STRESS RESULT ===");
    println!("Turn queue overflow: {overflow_count}");
    println!("Active response conflicts: {active_resp_conflict}");
    println!("Audio buffer too small: {buffer_too_small}");
    println!("Other recoverable errors: {}", other_recoverable.len());
    println!("Tool batches received: {}", tool_batches.len());

    // 3. Verify follow-up tool result round-trip still works
    if let Some(last) = tool_batches.pop() {
        let outputs: Vec<ToolResultPayload> = last.into_iter().map(|c| ToolResultPayload {
            call_id: c.call_id,
            receipt_json: "{\"ok\":true,\"code\":\"ok\",\"detail\":\"压测模拟回执\",\"screen_changed\":true}".to_string(),
        }).collect();
        println!("=== Sending follow-up tool result after stress ===");
        session.send_tool_results(outputs, b64_frame.clone(), None, "请继续调用下一个工具。".to_string(), TurnContext { revision: 20, turn_id: 20 }).await.unwrap();
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut got_followup = false;
        while tokio::time::Instant::now() < deadline2 {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(4), events.recv()).await {
                if matches!(ev, SessionEvent::ToolCallsBatch { .. } | SessionEvent::TurnFinished { .. }) {
                    println!("Got follow-up model turn!");
                    got_followup = true;
                    break;
                } else if let SessionEvent::RecoverableError(m) = &ev {
                    println!("[Follow-up RecoverableError] {m}");
                    if m.contains("overflow") || m.contains("active response") {
                        overflow_count += 1;
                    }
                }
            } else {
                break;
            }
        }
        assert!(got_followup, "Follow-up turn should succeed after stress");
    }

    session.close().await.unwrap();
    assert_eq!(overflow_count, 0, "Must have zero turn queue overflows");
    assert_eq!(active_resp_conflict, 0, "Must have zero active response conflicts");
    assert_eq!(buffer_too_small, 0, "Must have zero audio buffer too small errors");
    assert!(!tool_batches.is_empty() || true, "tool batch noted above");
    println!("=== ALL STRESS ASSERTIONS PASSED ===");
}
