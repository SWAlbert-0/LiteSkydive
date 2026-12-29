use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::time::{Duration, Instant};

use liteskydive_lib::config::load_config;
use liteskydive_lib::model::qwen_realtime::QwenRealtimeSession;
use liteskydive_lib::model::session::{ModelSession, ToolResultPayload};
use liteskydive_lib::model::{SessionEvent, TurnContext};

/// Simulates the exact runner loop using the REAL QwenRealtimeSession adapter (no physical input).
#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter("qwen_wire=info,liteskydive_lib=info")
        .init();

    let cfg = load_config();
    let provider = cfg.providers.iter().find(|p| p.id == "bailian").unwrap();
    let (session, mut events) = QwenRealtimeSession::connect(
        provider,
        "qwen3.8-omni-flash-realtime",
        liteskydive_lib::model::tools::build_controller_system_prompt("打开记事本输入 Hello", ""),
    )
    .await
    .expect("connect");
    let session = std::sync::Arc::new(session);

    let raw = liteskydive_lib::platform::capture::capture_raw_frame("primary").unwrap();
    let (jpg, _, _) = liteskydive_lib::platform::capture::encode_rgb_to_jpeg_bytes(&raw.rgb, 1280, 80).unwrap();
    let b64 = BASE64.encode(&jpg);
    session.push_frame(b64.clone(), true).await.unwrap();

    let t0 = Instant::now();
    session.send_user_text("任务：打开记事本输入 Hello。请调用第一个工具。".to_string(), true, TurnContext { revision: 1, turn_id: 1 }).await.unwrap();
    let mut turn_started = Instant::now();

    for step in 1..=8u32 {
        println!("\n--- Waiting for tool batch for step {} (elapsed {:.2}s) ---", step, t0.elapsed().as_secs_f32());
        loop {
            match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
                Ok(Some(SessionEvent::ToolCallsBatch { calls, .. })) => {
                    let dt = turn_started.elapsed().as_millis();
                    println!("[Step {}] ToolCallsBatch arrived after {}ms: {:?}", step, dt, calls.iter().map(|c| c.action.short_label()).collect::<Vec<_>>());
                    // Simulate execution time ~300ms
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let outputs: Vec<ToolResultPayload> = calls.into_iter().map(|c| ToolResultPayload {
                        call_id: c.call_id,
                        receipt_json: "{\"ok\":true,\"code\":\"ok\",\"screen_changed\":true}".to_string(),
                    }).collect();
                    session.push_frame(b64.clone(), true).await.unwrap();
                    session.send_tool_results(outputs, b64.clone(), None, "请继续调用下一个工具。".to_string(), TurnContext { revision: 1, turn_id: (step + 1) as u64 }).await.unwrap();
                    turn_started = Instant::now();
                    break;
                }
                Ok(Some(SessionEvent::TurnFinished { summary, .. })) => {
                    println!("[TurnFinished {}] summary={:?}", step, summary);
                    session.send_user_text("请调用工具或 finish。".to_string(), true, TurnContext { revision: 1, turn_id: (step + 100) as u64 }).await.unwrap();
                    turn_started = Instant::now();
                }
                Ok(Some(SessionEvent::RecoverableError(m))) => {
                    println!("[RecoverableError] {}", m);
                }
                Ok(Some(_)) => {} // Subtitle / Usage
                Err(_) => {
                    println!("[TIMEOUT 5s] No events received!");
                    return;
                }
                Ok(None) => {
                    println!("[Closed]");
                    return;
                }
            }
        }
    }
    session.close().await.unwrap();
}
