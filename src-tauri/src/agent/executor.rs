use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::RgbImage;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::agent::AgentController;
use crate::config::AppConfig;
use crate::model::{Action, ToolReceipt};
use crate::platform::capture::{self, MonitorInfo};
use crate::platform::hook;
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
    pub settled: bool,
}

/// Constant sanitized outbound receipt detail when an action is blocked by privacy blacklist (P0-02):
/// NEVER expose raw window titles or matched blacklist entries in `ToolReceipt` sent to remote models!
pub const SANITIZED_PRIVACY_RECEIPT_DETAIL: &str = "目标窗口受隐私保护，操作未执行";

fn inspect_point_targets_safety(
    points: &[(i32, i32)],
    blacklist: &[String],
    allow_privacy_once: bool,
    process_elevated: bool,
    my_pid: u32,
) -> Result<(), String> {
    let mut point_targets: Vec<privilege::ForegroundWindowInfo> = Vec::new();
    for &(px, py) in points {
        for win in privilege::windows_at_point(px, py) {
            if win.pid != my_pid {
                point_targets.push(win);
            }
        }
    }

    if !allow_privacy_once {
        let fg_opt = privilege::foreground_window_info();
        for win in fg_opt.iter().chain(point_targets.iter()) {
            if let Some(matched) = match_privacy_blacklist(win, blacklist) {
                return Err(format!("PRIVACY_HIT:{matched}"));
            }
        }
    }

    if !process_elevated {
        let uipi_hit = if !point_targets.is_empty() {
            point_targets.iter().find(|w| w.is_elevated).cloned()
        } else {
            privilege::foreground_window_info().filter(|w| w.is_elevated)
        };
        if let Some(target) = uipi_hit {
            let label = if !target.title.trim().is_empty() {
                target.title.clone()
            } else if !target.exe_name.trim().is_empty() {
                target.exe_name.clone()
            } else {
                "管理员权限窗口".to_string()
            };
            return Err(format!(
                "UIPI_BLOCK:目标窗口「{label}」({}) 处于管理员提权状态，当前普通权限无法注入输入（Windows UIPI 限制）；请勿盲目重试，需用户手动操作或以管理员身份重启 LiteSkydive",
                target.exe_name
            ));
        }
    }

    Ok(())
}

/// Executes a single validated desktop primitive under deterministic guard fences:
/// 1. Revision fence (checked before & mid-motion)
/// 2. Privacy shield & sanitized foreground/point blacklist fence (P0-02, P1-05)
/// 3. Physical pill avoidance BEFORE point-level safety check, plus post-lead re-check (P0-03)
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

    // 2. Privacy shield & foreground blacklist fence (P0-02: sanitized outbound detail)
    if agent.snapshot().privacy_shield {
        return blocked_outcome("blocked_privacy_shield", "一键隐私遮蔽已开启，禁止执行", started);
    }
    if !allow_privacy_once {
        if let Some(fg) = privilege::foreground_window_info() {
            if let Some(matched) = match_privacy_blacklist(&fg, &cfg.privacy_blacklist) {
                let mut out = blocked_outcome(
                    "blocked_privacy",
                    SANITIZED_PRIVACY_RECEIPT_DETAIL,
                    started,
                );
                out.privacy_hit = Some(matched);
                return out;
            }
        }
    }

    // 3. UIPI check for non-coordinate keyboard/relative actions (coordinate actions check AFTER
    // own-window avoidance inside `spawn_blocking` AND re-check after `visual_lead` — P0-03).
    let process_elevated = privilege::is_process_elevated();
    let is_keyboard_or_relative = matches!(
        action,
        Action::TypeText { .. }
            | Action::PressKey { .. }
            | Action::Move { relative: true, .. }
    );
    if is_keyboard_or_relative && !process_elevated {
        if let Some(fg) = privilege::foreground_window_info() {
            if fg.is_elevated {
                let label = if !fg.title.trim().is_empty() {
                    fg.title.clone()
                } else if !fg.exe_name.trim().is_empty() {
                    fg.exe_name.clone()
                } else {
                    "管理员权限窗口".to_string()
                };
                return blocked_outcome(
                    "blocked_uipi",
                    &format!(
                        "目标窗口「{label}」({}) 处于管理员提权状态，当前普通权限无法注入输入（Windows UIPI 限制）；请勿盲目重试，需用户手动操作或以管理员身份重启 LiteSkydive",
                        fg.exe_name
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
    let hook_epoch_before = hook::global_interrupt_epoch();
    let privacy_blacklist_for_roi = cfg.privacy_blacklist.clone();
    let my_pid = std::process::id();

    let exec_res = tokio::task::spawn_blocking(move || -> Result<(String, Option<CursorTrail>, bool, Option<String>), String> {
        let is_cancelled = || {
            agent_clone.current_revision() != expected_revision
                || hook::global_interrupt_epoch() != hook_epoch_before
        };

        let verify_points_safe = |pts: &[(i32, i32)]| -> Result<(), String> {
            if agent_clone.snapshot().privacy_shield {
                return Err("一键隐私遮蔽已开启".to_string());
            }
            inspect_point_targets_safety(
                pts,
                &privacy_blacklist_for_roi,
                allow_privacy_once,
                process_elevated,
                my_pid,
            )
        };

        match action_clone {
            Action::Click {
                x,
                y,
                button,
                clicks,
            } => {
                let (px, py) = input::normalized_to_physical(&monitor_clone, x, y);
                // P0-03: Avoid own floating pill FIRST, then inspect the real target window underneath!
                let avoided = pill_hwnd
                    .map(|h| window::avoid_pill_if_needed(h, px, py, &monitor_clone.as_rect()))
                    .unwrap_or(false);
                if avoided {
                    input::sleep_interruptible(30, &is_cancelled)?;
                }
                verify_points_safe(&[(px, py)])?;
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

                    input::sleep_interruptible(lead_ms, &is_cancelled)?;
                    if is_cancelled() {
                        return Err("动作已取消".to_string());
                    }
                    // P0-03: Re-verify actual target window right after visual lead BEFORE physical injection!
                    verify_points_safe(&[(px, py)])?;
                    let trail = input::move_mouse_smooth(&monitor_clone, px, py, Some(0), &is_cancelled)?;
                    if is_cancelled() {
                        return Err("动作已取消".to_string());
                    }
                    input::click_mouse(&button, clicks, Some((px, py)), &is_cancelled)?;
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
                input::run_mouse_move_plan(&plan, &is_cancelled)?;
                if is_cancelled() {
                    return Err("动作已取消".to_string());
                }
                verify_points_safe(&[(px, py)])?;
                input::click_mouse(&button, clicks, Some((px, py)), &is_cancelled)?;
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
                    let avoided = pill_hwnd
                        .map(|h| window::avoid_pill_if_needed(h, px, py, &monitor_clone.as_rect()))
                        .unwrap_or(false);
                    if avoided {
                        input::sleep_interruptible(30, &is_cancelled)?;
                    }
                    verify_points_safe(&[(px, py)])?;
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
                let mut avoided = false;
                if let Some(h) = pill_hwnd {
                    avoided |= window::avoid_pill_if_needed(h, fx, fy, &monitor_clone.as_rect());
                    avoided |= window::avoid_pill_if_needed(h, tx, ty, &monitor_clone.as_rect());
                }
                if avoided {
                    input::sleep_interruptible(30, &is_cancelled)?;
                }
                verify_points_safe(&[(fx, fy), (tx, ty)])?;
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
                let trail = input::drag_mouse_smooth(
                    &monitor_clone,
                    fx,
                    fy,
                    tx,
                    ty,
                    &is_cancelled,
                    || verify_points_safe(&[(fx, fy), (tx, ty)]),
                )?;
                Ok((format!("dragged ({fx},{fy}) -> ({tx},{ty})"), Some(trail), true, None))
            }
            Action::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (px, py) = input::normalized_to_physical(&monitor_clone, x, y);
                let avoided = pill_hwnd
                    .map(|h| window::avoid_pill_if_needed(h, px, py, &monitor_clone.as_rect()))
                    .unwrap_or(false);
                if avoided {
                    input::sleep_interruptible(30, &is_cancelled)?;
                }
                verify_points_safe(&[(px, py)])?;
                let trail = if is_visual_lead {
                    let plan = input::plan_mouse_move(&monitor_clone, px, py, Some(90));
                    if let Some(cb) = &on_motion_start {
                        cb(plan.trail.clone(), false);
                    }
                    input::sleep_interruptible(90, is_cancelled)?;
                    verify_points_safe(&[(px, py)])?;
                    input::move_mouse_smooth(&monitor_clone, px, py, Some(0), is_cancelled)?
                } else {
                    let plan = input::plan_mouse_move(&monitor_clone, px, py, Some(110));
                    if let Some(cb) = &on_motion_start {
                        cb(plan.trail.clone(), false);
                    }
                    input::run_mouse_move_plan(&plan, is_cancelled)?;
                    verify_points_safe(&[(px, py)])?;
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
            Action::Wait { .. } => {
                // Actual waiting is performed by the adaptive settle stage below (change-then-stable detection)
                Ok(("adaptive-wait".to_string(), None, false, None))
            }
            Action::RequestZoom { x, y, w, h } => {
                if agent_clone.snapshot().privacy_shield {
                    return Err("隐私遮蔽已开启，禁止局部截图".to_string());
                }
                if !allow_privacy_once {
                    if let Some(fg) = privilege::foreground_window_info() {
                        if let Some(m) = match_privacy_blacklist(&fg, &privacy_blacklist_for_roi) {
                            return Err(format!("PRIVACY_HIT:{m}"));
                        }
                    }
                }
                let (jpeg, rw, rh) = capture::capture_roi_zoom_jpeg(&selector, x, y, w, h)?;
                // Post-capture privacy re-check (P0-03)
                if agent_clone.snapshot().privacy_shield {
                    return Err("隐私遮蔽已开启，已丢弃局部截图".to_string());
                }
                if !allow_privacy_once {
                    if let Some(fg) = privilege::foreground_window_info() {
                        if let Some(m) = match_privacy_blacklist(&fg, &privacy_blacklist_for_roi) {
                            return Err(format!("PRIVACY_HIT:{m}"));
                        }
                    }
                }
                let b64 = BASE64.encode(&jpeg);
                Ok((
                    format!("captured native ROI crop ({rw}x{rh}) for ({x:.0},{y:.0},{w:.0}x{h:.0})"),
                    None,
                    false,
                    Some(b64),
                ))
            }
            Action::AskUser { .. } | Action::Finish { .. } | Action::ConsultPlanner { .. } => {
                Ok(("control action handled by runner".to_string(), None, false, None))
            }
        }
    })
    .await;

    let act_ms = started.elapsed().as_millis() as u64;

    match exec_res {
        Ok(Ok((raw_detail, trail, click_ripple, roi_image_b64))) => {
            let is_roi = matches!(action, Action::RequestZoom { .. });
            if is_roi {
                return ExecutionOutcome {
                    guard_verdict: "allowed".to_string(),
                    receipt: ToolReceipt {
                        ok: true,
                        code: "ok".to_string(),
                        detail: raw_detail,
                        latency_ms: act_ms,
                        screen_changed: true,
                    },
                    trail,
                    click_ripple,
                    roi_image_b64,
                    frame_after_rgb: None,
                    frame_after_jpeg: None,
                    act_ms,
                    privacy_hit: None,
                    settled: true,
                };
            }

            // Adaptive settle parameters:
            // - For `wait`: treat model's `ms` as MAX budget; return early once screen stays stable for 350ms
            //   (minimum floor 250ms so screen can start reacting, hard cap 2500ms).
            // - For normal actions: lightweight settle (50~260ms) to catch updated pixels without wasted fixed sleep.
            let settle_params = match action {
                Action::Wait { ms, .. } => SettleParams {
                    min_ms: 250,
                    max_ms: (*ms).clamp(400, 2500),
                    stable_ms: 350,
                    fg_stable_ms: 180,
                    poll_ms: 80,
                    activity_thresh: 0.0022,
                },
                _ => SettleParams {
                    min_ms: 50,
                    max_ms: 260,
                    stable_ms: 60,
                    fg_stable_ms: 40,
                    poll_ms: 40,
                    activity_thresh: 0.0010,
                },
            };

            let settle_started = Instant::now();
            let sel = cfg.capture_monitor.clone();
            let max_w = cfg.capture_max_width;
            let agent_settle = agent.clone();
            let blacklist_settle = cfg.privacy_blacklist.clone();
            let settle_res = tokio::task::spawn_blocking(move || {
                let out = adaptive_settle_capture(&sel, max_w, frame_before.as_ref(), settle_params, || {
                    agent_settle.current_revision() != expected_revision
                        || hook::global_interrupt_epoch() != hook_epoch_before
                })?;
                // P0-03: post-action capture privacy re-check before returning pixels for disk or wire
                if agent_settle.snapshot().privacy_shield {
                    return Err(SettleError::PrivacyShield);
                }
                if !allow_privacy_once {
                    if let Some(fg) = privilege::foreground_window_info() {
                        if let Some(matched) = match_privacy_blacklist(&fg, &blacklist_settle) {
                            return Err(SettleError::PrivacyBlacklist(matched));
                        }
                    }
                }
                Ok(out)
            })
            .await;

            let settle_ms = settle_started.elapsed().as_millis() as u64;
            let is_wait_action = matches!(action, Action::Wait { .. });

            match settle_res {
                Ok(Ok(settle_out)) => {
                    if agent.current_revision() != expected_revision {
                        // P1-05: physical action ALREADY executed before interrupt!
                        return ExecutionOutcome {
                            guard_verdict: if is_wait_action {
                                "stale_revision".to_string()
                            } else {
                                "ok_interrupted_after_act".to_string()
                            },
                            receipt: ToolReceipt {
                                ok: !is_wait_action,
                                code: if is_wait_action {
                                    "stale_revision".to_string()
                                } else {
                                    "ok_interrupted_after_act".to_string()
                                },
                                detail: if is_wait_action {
                                    "等待已取消（收到用户接管或打断）".to_string()
                                } else {
                                    format!("物理动作已执行（{raw_detail}），随后在观察期收到用户接管或打断，请勿盲目重复执行")
                                },
                                latency_ms: act_ms,
                                screen_changed: settle_out.screen_changed,
                            },
                            trail,
                            click_ripple,
                            roi_image_b64,
                            frame_after_rgb: None,
                            frame_after_jpeg: None,
                            act_ms,
                            privacy_hit: None,
                            settled: false,
                        };
                    }

                    let detail = match action {
                        Action::Wait { ms, reason } => {
                            let settle_tag = if settle_out.settled {
                                "已稳定"
                            } else {
                                "画面可能仍在变化（settled=false）"
                            };
                            if settle_out.screen_changed {
                                format!("自适应等待完成（{settle_tag}；预算 {ms}ms，实际 {settle_ms}ms；原因：{reason}）")
                            } else {
                                format!("画面持续静态或已稳定，提前结束等待（预算 {ms}ms，实际 {settle_ms}ms；原因：{reason}）")
                            }
                        }
                        _ => raw_detail,
                    };

                    ExecutionOutcome {
                        guard_verdict: "allowed".to_string(),
                        receipt: ToolReceipt {
                            ok: true,
                            code: "ok".to_string(),
                            detail,
                            latency_ms: act_ms,
                            screen_changed: settle_out.screen_changed,
                        },
                        trail,
                        click_ripple,
                        roi_image_b64,
                        frame_after_rgb: settle_out.rgb,
                        frame_after_jpeg: settle_out.jpeg,
                        act_ms,
                        privacy_hit: None,
                        settled: settle_out.settled,
                    }
                }
                Ok(Err(SettleError::PrivacyBlacklist(matched))) => {
                    // P0-02: never leak matched blacklist entry or raw window title in outbound receipt
                    ExecutionOutcome {
                        guard_verdict: "blocked_privacy_after_act".to_string(),
                        receipt: ToolReceipt {
                            ok: !is_wait_action,
                            code: "ok_privacy_after_act".to_string(),
                            detail: "动作已执行，随后检测到隐私受保护窗口，已丢弃动作后截图并暂停画面共享".to_string(),
                            latency_ms: act_ms,
                            screen_changed: true,
                        },
                        trail,
                        click_ripple,
                        roi_image_b64: None,
                        frame_after_rgb: None,
                        frame_after_jpeg: None,
                        act_ms,
                        privacy_hit: Some(matched),
                        settled: false,
                    }
                }
                Ok(Err(SettleError::PrivacyShield)) => ExecutionOutcome {
                    guard_verdict: "blocked_privacy_shield".to_string(),
                    receipt: ToolReceipt {
                        ok: !is_wait_action,
                        code: "ok_privacy_shield_after_act".to_string(),
                        detail: format!("动作已执行（{raw_detail}），随后一键隐私遮蔽已开启，已丢弃动作后截图"),
                        latency_ms: act_ms,
                        screen_changed: false,
                    },
                    trail,
                    click_ripple,
                    roi_image_b64: None,
                    frame_after_rgb: None,
                    frame_after_jpeg: None,
                    act_ms,
                    privacy_hit: None,
                    settled: false,
                },
                Ok(Err(SettleError::Cancelled)) => {
                    if is_wait_action {
                        blocked_outcome("stale_revision", "等待已取消（自适应等待期间收到用户接管或打断）", started)
                    } else {
                        ExecutionOutcome {
                            guard_verdict: "ok_interrupted_after_act".to_string(),
                            receipt: ToolReceipt {
                                ok: true,
                                code: "ok_interrupted_after_act".to_string(),
                                detail: format!(
                                    "物理动作已执行（{raw_detail}），随后在动作后稳定观察期收到用户接管或打断，请勿重复执行该动作"
                                ),
                                latency_ms: act_ms,
                                screen_changed: false,
                            },
                            trail,
                            click_ripple,
                            roi_image_b64: None,
                            frame_after_rgb: None,
                            frame_after_jpeg: None,
                            act_ms,
                            privacy_hit: None,
                            settled: false,
                        }
                    }
                }
                Ok(Err(SettleError::CaptureFailed(err_msg))) => {
                    ExecutionOutcome {
                        guard_verdict: "ok_observation_failed".to_string(),
                        receipt: ToolReceipt {
                            ok: true,
                            code: "ok_observation_failed".to_string(),
                            detail: format!(
                                "物理动作已执行（{raw_detail}），但动作后截屏观察失败（{err_msg}）；严禁盲目重复执行该非幂等动作，请先观察最新画面确认状态"
                            ),
                            latency_ms: act_ms,
                            screen_changed: false,
                        },
                        trail,
                        click_ripple,
                        roi_image_b64: None,
                        frame_after_rgb: None,
                        frame_after_jpeg: None,
                        act_ms,
                        privacy_hit: None,
                        settled: false,
                    }
                }
                Err(join_err) => ExecutionOutcome {
                    guard_verdict: "ok_observation_failed".to_string(),
                    receipt: ToolReceipt {
                        ok: !is_wait_action,
                        code: "ok_observation_failed".to_string(),
                        detail: format!(
                            "物理动作已执行（{raw_detail}），但动作后观察线程异常（{join_err}）；请勿盲目重复执行"
                        ),
                        latency_ms: act_ms,
                        screen_changed: false,
                    },
                    trail,
                    click_ripple,
                    roi_image_b64: None,
                    frame_after_rgb: None,
                    frame_after_jpeg: None,
                    act_ms,
                    privacy_hit: None,
                    settled: false,
                },
            }
        }
        Ok(Err(err_msg)) => {
            if let Some(matched) = err_msg.strip_prefix("PRIVACY_HIT:") {
                // P0-02: sanitized outbound detail — keep `matched` strictly in `privacy_hit` for local prompt
                let mut out = blocked_outcome(
                    "blocked_privacy",
                    SANITIZED_PRIVACY_RECEIPT_DETAIL,
                    started,
                );
                out.privacy_hit = Some(matched.to_string());
                return out;
            }
            if let Some(uipi_detail) = err_msg.strip_prefix("UIPI_BLOCK:") {
                return blocked_outcome("blocked_uipi", uipi_detail, started);
            }
            let code = if err_msg.contains("已取消") {
                "stale_revision"
            } else if err_msg.contains("隐私遮蔽") {
                "blocked_privacy_shield"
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
                settled: false,
            }
        }
        Err(join_err) => blocked_outcome("exec_panic", &format!("执行线程异常: {join_err}"), started),
    }
}

#[derive(Debug, Clone, Copy)]
struct SettleParams {
    min_ms: u64,
    max_ms: u64,
    stable_ms: u64,
    fg_stable_ms: u64,
    poll_ms: u64,
    activity_thresh: f32,
}

struct SettleOutput {
    rgb: Option<RgbImage>,
    jpeg: Option<Vec<u8>>,
    screen_changed: bool,
    settled: bool,
}

#[derive(Debug)]
enum SettleError {
    Cancelled,
    CaptureFailed(String),
    PrivacyShield,
    PrivacyBlacklist(String),
}

/// Pure adaptive settle loop over an injected sample source `(rgb_frame, foreground_hwnd)`.
/// Signals tracked:
/// - Every foreground window handle change (e.g. A -> splash B -> main C) refreshes `fg_changed_ms`
///   and allows fast settle after `fg_stable_ms` (~180ms) (P2-03).
/// - Pixel change activity -> early return once stable for `stable_ms`.
/// - Static from start -> early return once past `min_ms` and `stable_ms`.
/// - Strict budget cap -> never sleeps beyond `max_ms` waiting for another capture tick.
fn adaptive_settle_with<F, S>(
    max_w: u32,
    baseline_rgb: Option<&RgbImage>,
    params: SettleParams,
    is_cancelled: F,
    mut sample_fn: S,
) -> Result<SettleOutput, SettleError>
where
    F: Fn() -> bool,
    S: FnMut() -> Result<(RgbImage, Option<isize>), String>,
{
    let started = Instant::now();
    let mut last_activity_ms: u64 = 0;
    let mut prev_sample: Option<RgbImage> = None;
    let mut last_fg: Option<Option<isize>> = None;
    let mut fg_changed = false;
    let mut fg_changed_ms: u64 = 0;

    loop {
        if is_cancelled() {
            return Err(SettleError::Cancelled);
        }

        let (curr_rgb, fg_hwnd) = sample_fn().map_err(SettleError::CaptureFailed)?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match last_fg {
            None => {
                last_fg = Some(fg_hwnd);
            }
            Some(prev_hwnd) if fg_hwnd != prev_hwnd => {
                // P2-03: refresh timer on EVERY foreground switch (not only the first switch)
                last_fg = Some(fg_hwnd);
                fg_changed = true;
                fg_changed_ms = elapsed_ms;
                last_activity_ms = elapsed_ms;
            }
            _ => {}
        }

        let sample_diff = prev_sample
            .as_ref()
            .map(|p| capture::frame_changed_ratio(p, &curr_rgb))
            .unwrap_or(0.0);
        if prev_sample.is_some() && sample_diff >= params.activity_thresh {
            last_activity_ms = elapsed_ms;
        }

        let stable_for_ms = elapsed_ms.saturating_sub(last_activity_ms);
        let fg_settled = fg_changed && elapsed_ms >= fg_changed_ms + params.fg_stable_ms.max(120);
        let pixels_settled = elapsed_ms >= params.min_ms && stable_for_ms >= params.stable_ms;
        let budget_reached = elapsed_ms >= params.max_ms.saturating_sub(params.poll_ms);

        if budget_reached || fg_settled || pixels_settled {
            let changed_vs_base = baseline_rgb
                .map(|b| capture::frame_changed_ratio(b, &curr_rgb) >= 0.0003)
                .unwrap_or(true);
            let (jpg, _, _) = capture::encode_rgb_to_jpeg_bytes(&curr_rgb, max_w, 78)
                .map_err(SettleError::CaptureFailed)?;
            return Ok(SettleOutput {
                rgb: Some(curr_rgb),
                jpeg: Some(jpg),
                screen_changed: changed_vs_base,
                // P2-01: accurately reflect pixel stability so fast-path completion verify isn't fooled by ongoing animation
                settled: pixels_settled && (!fg_changed || fg_settled),
            });
        }

        prev_sample = Some(curr_rgb);
        let remain_budget = params.max_ms.saturating_sub(started.elapsed().as_millis() as u64);
        let sleep_ms = params.poll_ms.min(remain_budget.max(5));
        std::thread::sleep(Duration::from_millis(sleep_ms));
    }
}

fn adaptive_settle_capture<F>(
    selector: &str,
    max_w: u32,
    baseline_rgb: Option<&RgbImage>,
    params: SettleParams,
    is_cancelled: F,
) -> Result<SettleOutput, SettleError>
where
    F: Fn() -> bool,
{
    adaptive_settle_with(
        max_w,
        baseline_rgb,
        params,
        is_cancelled,
        || -> Result<(RgbImage, Option<isize>), String> {
            let raw = capture::capture_raw_frame(selector).map_err(|e| format!("自适应采屏失败: {e}"))?;
            let fg = privilege::foreground_window_info().map(|f| f.hwnd);
            Ok((raw.rgb, fg))
        },
    )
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
        settled: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::privilege::WindowRect;

    #[test]
    fn adaptive_wait_static_screen_exits_early_and_budget_is_respected() {
        let params = SettleParams {
            min_ms: 40, max_ms: 500, stable_ms: 60, fg_stable_ms: 30, poll_ms: 10, activity_thresh: 0.002,
        };
        // 1. Completely static synthetic screen -> returns around 60ms, far below 500ms budget
        let black = RgbImage::new(160, 100);
        let start1 = Instant::now();
        let out1 = adaptive_settle_with(160, Some(&black), params, || false, || {
            Ok((RgbImage::new(160, 100), Some(1isize)))
        }).unwrap();
        let dt1 = start1.elapsed().as_millis();
        assert!(out1.rgb.is_some());
        assert!(!out1.screen_changed, "static screen should report screen_changed=false");
        assert!(out1.settled);
        assert!(dt1 < 250, "static screen must exit early (<250ms), took {dt1}ms");

        // 2. Animated screen that stops at ~90ms -> returns once stable ~60ms after stop (~150-230ms)
        let start2 = Instant::now();
        let out2 = adaptive_settle_with(160, Some(&black), params, || false, || {
            let elapsed = start2.elapsed().as_millis();
            let mut img = RgbImage::new(160, 100);
            if elapsed < 90 {
                // Change whole image each tick so activity is strongly detected
                let v = ((elapsed / 10) % 2) * 255;
                for p in img.pixels_mut() { *p = image::Rgb([v as u8, v as u8, v as u8]); }
            } else {
                // After animation stops, leave a white (changed vs black baseline) frame
                for p in img.pixels_mut() { *p = image::Rgb([255, 255, 255]); }
            }
            Ok((img, Some(1isize)))
        }).unwrap();
        let dt2 = start2.elapsed().as_millis();
        assert!(out2.rgb.is_some() && out2.screen_changed);
        assert!(dt2 >= 100 && dt2 < 400, "animated screen should settle after animation stops (~150ms), took {dt2}ms");
    }

    #[test]
    fn foreground_window_open_triggers_fast_settle_despite_background_motion() {
        // Even with continuous pixel changes (background video playing), foreground HWND change triggers quick exit
        let black = RgbImage::new(160, 100);
        let params = SettleParams {
            min_ms: 250, max_ms: 2500, stable_ms: 350, fg_stable_ms: 180, poll_ms: 15, activity_thresh: 0.01,
        };
        let start = Instant::now();
        let mut opened = false;
        let opened_at = Instant::now();
        let res = adaptive_settle_with(160, Some(&black), params, || false, || {
            if start.elapsed().as_millis() >= 40 { opened = true; }
            let fg = if opened { 222isize } else { 111isize };
            let mut img = RgbImage::new(160, 100);
            // Keep painting changing colors like a playing video in background
            let t = opened_at.elapsed().as_millis() as u8;
            for p in img.pixels_mut() { *p = image::Rgb([t, t.wrapping_mul(3), 255 - t]); }
            Ok((img, Some(fg)))
        }).unwrap();
        let dt = start.elapsed().as_millis();
        assert!(res.screen_changed, "changed should be true");
        assert!(dt >= 180 && dt < 600, "fg-window fast path should return ~250ms despite background motion, took {dt}ms");
    }

    #[test]
    fn second_foreground_switch_refreshes_settle_window_and_capture_err_is_distinguished() {
        // P2-03: splash screen (B at 30ms) -> main window (C at 120ms) should wait ~180ms AFTER C
        let black = RgbImage::new(160, 100);
        let params = SettleParams {
            min_ms: 250, max_ms: 2000, stable_ms: 400, fg_stable_ms: 160, poll_ms: 15, activity_thresh: 0.01,
        };
        let start = Instant::now();
        let res = adaptive_settle_with(160, Some(&black), params, || false, || {
            let ms = start.elapsed().as_millis();
            let fg = if ms < 30 { 1 } else if ms < 120 { 2 } else { 3 };
            let mut img = RgbImage::new(160, 100);
            let v = (ms % 255) as u8;
            for p in img.pixels_mut() { *p = image::Rgb([v, 255 - v, v]); }
            Ok((img, Some(fg)))
        }).unwrap();
        let dt = start.elapsed().as_millis();
        // P2-01: pixels were continuously changing during fg fast-exit -> settled must be false!
        assert!(!res.settled);
        assert!(dt >= 260, "second foreground switch at 120ms must refresh fg_stable_ms (+160ms), took {dt}ms");

        // P1-05: capture error must be distinguished from Cancelled
        let err = adaptive_settle_with(160, Some(&black), params, || false, || {
            Err("DXGI access lost".to_string())
        }).err().unwrap();
        assert!(matches!(err, SettleError::CaptureFailed(_)));
    }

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

        // P0-02: outbound privacy receipt detail must NEVER leak raw window titles or matched keywords
        let mut out = blocked_outcome("blocked_privacy", SANITIZED_PRIVACY_RECEIPT_DETAIL, Instant::now());
        out.privacy_hit = Some("1password".to_string());
        let wire_json = serde_json::to_string(&out.receipt).unwrap();
        assert!(!wire_json.contains("Vault"));
        assert!(!wire_json.contains("1Password"));
        assert!(!wire_json.contains("1password"));
        assert!(!wire_json.contains("KeePass"));
        assert!(wire_json.contains("blocked_privacy"));
    }
}
