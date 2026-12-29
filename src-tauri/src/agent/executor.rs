use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::RgbImage;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::agent::AgentController;
use crate::config::AppConfig;
use crate::model::{Action, ToolReceipt};
use crate::platform::capture::{self, MonitorInfo};
use crate::platform::input::{self, CursorTrail};
use crate::platform::privilege::{self, ForegroundWindowInfo};
use crate::platform::window;

/// Checks if foreground window's executable name or title matches any user privacy blacklist entry.
pub fn match_privacy_blacklist(
    fg: &ForegroundWindowInfo,
    blacklist: &[String],
) -> Option<String> {
    let exe_l = fg.exe_name.to_ascii_lowercase();
    let title_l = fg.title.to_ascii_lowercase();
    for item in blacklist {
        let needle = item.trim().to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        if exe_l.contains(&needle) || title_l.contains(&needle) {
            return Some(item.clone());
        }
    }
    None
}

pub struct ExecutionOutcome {
    pub guard_verdict: String,
    pub receipt: ToolReceipt,
    pub trail: Option<CursorTrail>,
    pub click_ripple: bool,
    pub roi_image_b64: Option<String>,
    pub frame_after_rgb: Option<RgbImage>,
    pub frame_after_jpeg: Option<Vec<u8>>,
    pub act_ms: u64,
    pub privacy_hit: Option<String>,
}

/// Executes a single validated desktop primitive under deterministic guard fences:
/// 1. Revision fence (checked before & mid-motion)
/// 2. Privacy shield & foreground privacy blacklist fence
/// 3. Physical pill avoidance & UIPI privilege boundary check
/// 4. Smooth SendInput execution with ScanCode / Unicode / clipboard preservation
/// 5. Post-action frame diff for objective `screen_changed`
pub async fn execute_primitive(
    action: &Action,
    expected_revision: u64,
    cfg: &AppConfig,
    agent: &Arc<AgentController>,
    monitor: &MonitorInfo,
    pill_hwnd: Option<isize>,
    frame_before: Option<RgbImage>,
    allow_privacy_once: bool,
    on_motion_start: Option<Arc<dyn Fn(CursorTrail, bool) + Send + Sync>>,
) -> ExecutionOutcome {
    let started = Instant::now();

    // 1. Revision fence before acting
    if agent.current_revision() != expected_revision {
        return blocked_outcome("stale_revision", "动作提案已因用户接管、纠偏或急停而过期作废", started);
    }

    // 2. Privacy shield & blacklist fence
    if agent.snapshot().privacy_shield {
        return blocked_outcome("blocked_privacy_shield", "一键隐私遮蔽已开启，禁止执行", started);
    }
    if !allow_privacy_once {
        if let Some(fg) = privilege::foreground_window_info() {
            if let Some(matched) = match_privacy_blacklist(&fg, &cfg.privacy_blacklist) {
                let mut out = blocked_outcome(
                    "blocked_privacy",
                    &format!("前台窗口命中隐私黑名单「{matched}」({})", fg.title),
                    started,
                );
                out.privacy_hit = Some(matched);
                return out;
            }
        }
    }

    // 3. UIPI check for physical input actions (when not elevated and target window is elevated)
    let needs_physical_input = matches!(
        action,
        Action::Click { .. }
            | Action::Move { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::TypeText { .. }
            | Action::PressKey { .. }
    );
    if needs_physical_input && !privilege::is_process_elevated() {
        if let Some(fg) = privilege::foreground_window_info() {
            if fg.is_elevated {
                return blocked_outcome(
                    "blocked_uipi",
                    &format!(
                        "目标窗口「{}」({}) 处于管理员提权状态，当前普通权限无法注入输入；请勿盲目重试，可提醒用户提权或手动处理",
                        fg.title, fg.exe_name
                    ),
                    started,
                );
            }
        }
    }

    // 4. Execute primitive on blocking thread so tokio event loop stays responsive (< 100ms interrupt)
    let is_visual_lead = cfg.cursor_preview_mode != "sync_parallel";
    let action_clone = action.clone();
    let monitor_clone = monitor.clone();
    let selector = cfg.capture_monitor.clone();
    let agent_clone = agent.clone();

    let exec_res = tokio::task::spawn_blocking(move || -> Result<(String, Option<CursorTrail>, bool, Option<String>), String> {
        let is_cancelled = || agent_clone.current_revision() != expected_revision;

        match action_clone {
            Action::Click {
                x,
                y,
                button,
                clicks,
            } => {
                let (px, py) = input::normalized_to_physical(&monitor_clone, x, y);
                let avoided = pill_hwnd
                    .map(|h| window::avoid_pill_if_needed(h, px, py, &monitor_clone.as_rect()))
                    .unwrap_or(false);
                if avoided {
                    std::thread::sleep(Duration::from_millis(30));
                }
                if is_visual_lead {
                    // Plan 2 (视觉先行、落点再点): Overlay blue cursor leads first while physical cursor stays still;
                    // right when the lead animation lands (and ripple starts), physical cursor snaps to target and clicks.
                    let (cur_x, cur_y) = input::get_cursor_pos();
                    let dx = (px - cur_x) as f64;
                    let dy = (py - cur_y) as f64;
                    let dist = (dx * dx + dy * dy).sqrt();
                    let lead_ms: u64 = if dist < 8.0 {
                        30
                    } else {
                        ((dist / 4.8).clamp(110.0, 220.0)) as u64
                    };

                    if let Some(cb) = &on_motion_start {
                        let lead_trail = CursorTrail {
                            id: chrono::Utc::now().timestamp_millis() as u64,
                            from_x: (cur_x - monitor_clone.x) as f64,
                            from_y: (cur_y - monitor_clone.y) as f64,
                            ctrl_x: ((cur_x + px) as f64 * 0.5) - (monitor_clone.x as f64) + (-dy / dist.max(1.0)) * (dist * 0.06).min(30.0),
                            ctrl_y: ((cur_y + py) as f64 * 0.5) - (monitor_clone.y as f64) + (dx / dist.max(1.0)) * (dist * 0.06).min(30.0),
                            to_x: (px - monitor_clone.x) as f64,
                            to_y: (py - monitor_clone.y) as f64,
                            duration_ms: lead_ms,
                        };
                        cb(lead_trail, true);
                    }

                    input::sleep_interruptible(lead_ms, is_cancelled)?;
                    if is_cancelled() {
                        return Err("动作已取消".to_string());
                    }
                    let trail = input::move_mouse_smooth(&monitor_clone, px, py, Some(0), is_cancelled)?;
                    input::click_mouse(&button, clicks)?;
                    return Ok((
                        format!(
                            "clicked {button} x{clicks} at ({px},{py}) after {lead_ms}ms visual lead{}",
                            if avoided { " [pill avoided]" } else { "" }
                        ),
                        Some(trail),
                        true,
                        None,
                    ));
                }

                // Plan 1 (同步双驱动): shared clock for physical and overlay cursor
                let plan = input::plan_mouse_move(&monitor_clone, px, py, None);
                if let Some(cb) = &on_motion_start {
                    cb(plan.trail.clone(), true);
                }
                input::run_mouse_move_plan(&plan, is_cancelled)?;
                if is_cancelled() {
                    return Err("动作已取消".to_string());
                }
                input::click_mouse(&button, clicks)?;
                Ok((
                    format!(
                        "clicked {button} x{clicks} at ({px},{py}){}",
                        if avoided { " [pill avoided]" } else { "" }
                    ),
                    Some(plan.trail),
                    true,
                    None,
                ))
            }
            Action::Move { x, y, relative } => {
                if relative {
                    if is_cancelled() {
                        return Err("动作已取消".to_string());
                    }
                    input::move_mouse_relative(x.round() as i32, y.round() as i32)?;
                    Ok((format!("relative move ({:.0}, {:.0})", x, y), None, false, None))
                } else {
                    let (px, py) = input::normalized_to_physical(&monitor_clone, x, y);
                    if let Some(h) = pill_hwnd {
                        let _ = window::avoid_pill_if_needed(h, px, py, &monitor_clone.as_rect());
                    }
                    let plan = input::plan_mouse_move(&monitor_clone, px, py, None);
                    if let Some(cb) = &on_motion_start {
                        cb(plan.trail.clone(), false);
                    }
                    input::run_mouse_move_plan(&plan, is_cancelled)?;
                    Ok((format!("moved to ({px},{py})"), Some(plan.trail), false, None))
                }
            }
            Action::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => {
                let (fx, fy) = input::normalized_to_physical(&monitor_clone, from_x, from_y);
                let (tx, ty) = input::normalized_to_physical(&monitor_clone, to_x, to_y);
                if let Some(h) = pill_hwnd {
                    let _ = window::avoid_pill_if_needed(h, fx, fy, &monitor_clone.as_rect());
                    let _ = window::avoid_pill_if_needed(h, tx, ty, &monitor_clone.as_rect());
                }
                if let Some(cb) = &on_motion_start {
                    let preview = CursorTrail {
                        id: chrono::Utc::now().timestamp_millis() as u64,
                        from_x: (fx - monitor_clone.x) as f64,
                        from_y: (fy - monitor_clone.y) as f64,
                        ctrl_x: ((fx + tx) as f64 * 0.5) - (monitor_clone.x as f64),
                        ctrl_y: ((fy + ty) as f64 * 0.5) - (monitor_clone.y as f64),
                        to_x: (tx - monitor_clone.x) as f64,
                        to_y: (ty - monitor_clone.y) as f64,
                        duration_ms: 320,
                    };
                    cb(preview, false);
                }
                let trail = input::drag_mouse_smooth(&monitor_clone, fx, fy, tx, ty, is_cancelled)?;
                Ok((format!("dragged ({fx},{fy}) -> ({tx},{ty})"), Some(trail), true, None))
            }
            Action::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (px, py) = input::normalized_to_physical(&monitor_clone, x, y);
                if let Some(h) = pill_hwnd {
                    let _ = window::avoid_pill_if_needed(h, px, py, &monitor_clone.as_rect());
                }
                let trail = if is_visual_lead {
                    let plan = input::plan_mouse_move(&monitor_clone, px, py, Some(90));
                    if let Some(cb) = &on_motion_start {
                        cb(plan.trail.clone(), false);
                    }
                    input::sleep_interruptible(90, is_cancelled)?;
                    input::move_mouse_smooth(&monitor_clone, px, py, Some(0), is_cancelled)?
                } else {
                    let plan = input::plan_mouse_move(&monitor_clone, px, py, Some(110));
                    if let Some(cb) = &on_motion_start {
                        cb(plan.trail.clone(), false);
                    }
                    input::run_mouse_move_plan(&plan, is_cancelled)?;
                    plan.trail
                };
                if is_cancelled() {
                    return Err("动作已取消".to_string());
                }
                input::scroll_mouse(delta_x, delta_y)?;
                Ok((
                    format!("scrolled ({delta_x}, {delta_y}) at ({px},{py})"),
                    Some(trail),
                    false,
                    None,
                ))
            }
            Action::TypeText { text, submit } => {
                input::type_text(&text, submit, is_cancelled)?;
                Ok((
                    format!("typed {} chars{}", text.chars().count(), if submit { " + Enter" } else { "" }),
                    None,
                    false,
                    None,
                ))
            }
            Action::PressKey { keys, hold_ms } => {
                input::press_keys(&keys, hold_ms, is_cancelled)?;
                Ok((format!("pressed {}", keys.join("+")), None, false, None))
            }
            Action::Wait { ms, reason } => {
                let wait_started = Instant::now();
                let target = Duration::from_millis(ms.clamp(100, 10_000));
                while wait_started.elapsed() < target {
                    if is_cancelled() {
                        return Err("动作已取消".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                Ok((format!("waited {ms}ms ({reason})"), None, false, None))
            }
            Action::RequestZoom { x, y, w, h } => {
                let (jpeg, rw, rh) = capture::capture_roi_zoom_jpeg(&selector, x, y, w, h)?;
                let b64 = BASE64.encode(&jpeg);
                Ok((
                    format!("captured native ROI crop ({rw}x{rh}) for ({x:.0},{y:.0},{w:.0}x{h:.0})"),
                    None,
                    false,
                    Some(b64),
                ))
            }
            Action::AskUser { .. } | Action::Finish { .. } => {
                Ok(("control action handled by runner".to_string(), None, false, None))
            }
        }
    })
    .await;

    let act_ms = started.elapsed().as_millis() as u64;

    match exec_res {
        Ok(Ok((detail, trail, click_ripple, roi_image_b64))) => {
            // Brief settle pause after UI action so we can measure objective screen change
            // (measure for ALL actions including `wait`, not just physical mouse/keys)
            let is_roi = matches!(action, Action::RequestZoom { .. });
            if !is_roi && agent.current_revision() == expected_revision {
                tokio::time::sleep(Duration::from_millis(140)).await;
            }

            let (frame_after_rgb, frame_after_jpeg, screen_changed) = if is_roi {
                (None, None, true)
            } else {
                let sel = cfg.capture_monitor.clone();
                let max_w = cfg.capture_max_width;
                match tokio::task::spawn_blocking(move || -> Option<(RgbImage, Vec<u8>)> {
                    let f = capture::capture_raw_frame(&sel).ok()?;
                    let (jpg, _, _) = capture::encode_rgb_to_jpeg_bytes(&f.rgb, max_w, 78).ok()?;
                    Some((f.rgb, jpg))
                })
                .await
                {
                    Ok(Some((after_rgb, after_jpg))) => {
                        let changed = match &frame_before {
                            Some(prev) => capture::frame_changed_ratio(prev, &after_rgb) >= 0.0003,
                            None => true,
                        };
                        (Some(after_rgb), Some(after_jpg), changed)
                    }
                    _ => (None, None, false),
                }
            };

            ExecutionOutcome {
                guard_verdict: "allowed".to_string(),
                receipt: ToolReceipt {
                    ok: true,
                    code: "ok".to_string(),
                    detail,
                    latency_ms: act_ms,
                    screen_changed,
                },
                trail,
                click_ripple,
                roi_image_b64,
                frame_after_rgb,
                frame_after_jpeg,
                act_ms,
                privacy_hit: None,
            }
        }
        Ok(Err(err_msg)) => {
            let code = if err_msg.contains("已取消") {
                "stale_revision"
            } else if err_msg.contains("UIPI") {
                "blocked_uipi"
            } else {
                "exec_error"
            };
            ExecutionOutcome {
                guard_verdict: code.to_string(),
                receipt: ToolReceipt {
                    ok: false,
                    code: code.to_string(),
                    detail: err_msg,
                    latency_ms: act_ms,
                    screen_changed: false,
                },
                trail: None,
                click_ripple: false,
                roi_image_b64: None,
                frame_after_rgb: None,
                frame_after_jpeg: None,
                act_ms,
                privacy_hit: None,
            }
        }
        Err(join_err) => blocked_outcome("exec_panic", &format!("执行线程异常: {join_err}"), started),
    }
}

fn blocked_outcome(code: &str, detail: &str, started: Instant) -> ExecutionOutcome {
    let ms = started.elapsed().as_millis() as u64;
    ExecutionOutcome {
        guard_verdict: code.to_string(),
        receipt: ToolReceipt {
            ok: false,
            code: code.to_string(),
            detail: detail.to_string(),
            latency_ms: ms,
            screen_changed: false,
        },
        trail: None,
        click_ripple: false,
        roi_image_b64: None,
        frame_after_rgb: None,
        frame_after_jpeg: None,
        act_ms: ms,
        privacy_hit: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::privilege::WindowRect;

    #[test]
    fn privacy_blacklist_matches_exe_and_title_case_insensitively() {
        let fg = ForegroundWindowInfo {
            hwnd: 1,
            pid: 100,
            title: "Vault - 1Password".to_string(),
            exe_name: "KeePassXC.exe".to_string(),
            rect: WindowRect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            is_elevated: false,
        };
        let list = vec!["bitwarden".to_string(), "1password".to_string()];
        assert_eq!(match_privacy_blacklist(&fg, &list).as_deref(), Some("1password"));

        let list2 = vec!["keepass".to_string()];
        assert_eq!(match_privacy_blacklist(&fg, &list2).as_deref(), Some("keepass"));

        let list3 = vec!["支付宝".to_string()];
        assert!(match_privacy_blacklist(&fg, &list3).is_none());
    }
}
