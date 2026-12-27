//! `done` is a claim about the current task, never an input permission.
use crate::{
    config::AppConfig,
    interaction::labels,
    lifecycle::{scene_change, Decision, Job},
    playbook::{consult_vision_supervisor, known_app},
    selection::{classify_window, effective_goal, CompletionGoal, WindowRole},
    win_native::{capture_screen_for_monitor, CaptureResult},
};

pub(crate) enum Verdict {
    Verified,
    Reobserve,
    Rejected {
        diagnosis: String,
        next_action: Option<crate::agent::AgentActionPlan>,
    },
    Unverified(String),
}

pub(crate) fn should_continue_after_done_rejection(rejections: u8) -> bool {
    rejections <= 2
}

pub(crate) fn launcher_only(task: &str, notes: &[String]) -> bool {
    let goal = notes
        .iter()
        .rev()
        .find(|note| {
            [
                "启动器",
                "开始游戏",
                "进入游戏",
                "启动游戏",
                "换成",
                "改成",
                "我说的是",
            ]
            .iter()
            .any(|s| note.contains(s))
        })
        .map(String::as_str)
        .unwrap_or(task);
    let goal = goal.trim_end_matches(['。', '！', ' ', '.', '!']);
    let Some((before, after)) = goal.rsplit_once("启动器") else {
        return false;
    };
    ["", "即可", "就行", "后停止", "就可以了"].contains(&after)
        && ["打开", "启动", "只开", "激活", "切换到"]
            .iter()
            .any(|s| before.contains(s))
        && ![
            "进入游戏",
            "开始游戏",
            "启动游戏",
            "登录",
            "日常",
            "然后",
            "不要打开",
        ]
        .iter()
        .any(|s| before.contains(s))
}

fn incompatible(task: &str, notes: &[String], title: &str, anchors: &str) -> bool {
    let text = anchors.replace(' ', "");
    if [
        "启动失败",
        "网络错误",
        "连接失败",
        "加载失败",
        "发生错误",
        "未响应",
        "重试",
        "权限不足",
        "无法启动",
    ]
    .iter()
    .any(|word| text.contains(word))
    {
        return true;
    }
    let role = classify_window(title, &text, task, notes);
    if matches!(role, WindowRole::WrongApp | WindowRole::Updater) {
        return true;
    }
    if launcher_only(task, notes) {
        return role != WindowRole::Launcher && !named_launcher(task, notes, title, anchors);
    }
    if known_app(task).is_none() && !notes.iter().any(|s| known_app(s).is_some()) {
        return false;
    }
    let goal = effective_goal(task, notes);
    match goal {
        // LoginScreen is inferred from text inside the target window. With no
        // OCR, defer that distinction to vision; the title must still match.
        CompletionGoal::ReachLogin => {
            role != WindowRole::LoginScreen
                && !(role == WindowRole::TargetApp && anchors.trim().is_empty())
        }
        CompletionGoal::ReachMainScreen => role != WindowRole::TargetApp,
        CompletionGoal::OpenWindow => {
            !matches!(role, WindowRole::TargetApp | WindowRole::LoginScreen)
        }
    }
}

// A local shortcut is used only for an unambiguous, explicitly named launcher.
// A button elsewhere on the desktop or a generic launcher title is insufficient.
fn named_launcher(task: &str, notes: &[String], title: &str, anchors: &str) -> bool {
    if !notes.is_empty() || !launcher_only(task, notes) {
        return false;
    }
    let title = title.trim();
    let name = title
        .strip_suffix("启动器")
        .unwrap_or(title)
        .trim_end_matches([' ', '-', '的']);
    if name.chars().count() < 2 || !task.contains(name) {
        return false;
    }
    crate::app_launch::direct_name(task).is_some_and(|requested| {
        requested.strip_suffix("启动器").unwrap_or(requested).trim() == name
    }) && labels(anchors)
        .iter()
        .any(|s| matches!(s.replace(' ', "").as_str(), "开始游戏" | "启动游戏"))
}

pub(crate) fn launch_button(anchors: &str) -> Option<(i32, i32)> {
    let mut found = None;
    for part in anchors.split('「').skip(1) {
        let (name, coords) = part.split_once("」(")?;
        if !matches!(name.replace(' ', "").as_str(), "开始游戏" | "启动游戏") {
            continue;
        }
        let (x, y) = coords.split_once(')')?.0.split_once(',')?;
        let (x, y) = (x.parse().ok()?, y.parse().ok()?);
        if found.is_some() || !(1..1000).contains(&x) || !(1..1000).contains(&y) {
            return None;
        }
        found = Some((x, y));
    }
    found
}

#[cfg(test)]
fn launcher_still_ready(old: &str, new: &str, old_fp: &[u8], new_fp: &[u8]) -> Option<(i32, i32)> {
    launcher_still_ready_with_options(old, new, old_fp, new_fp, false)
}

fn launcher_still_ready_with_options(
    old: &str,
    new: &str,
    old_fp: &[u8],
    new_fp: &[u8],
    mask_overlay_rim: bool,
) -> Option<(i32, i32)> {
    let (x, y) = launch_button(old)?;
    let (nx, ny) = launch_button(new)?;
    if x.abs_diff(nx) > 8 || y.abs_diff(ny) > 8 || labels(old) != labels(new) {
        return None;
    }
    if [
        "确定", "取消", "关闭", "登录", "确认", "更新", "错误", "失败",
    ]
    .iter()
    .any(|s| new.contains(s))
    {
        return None;
    }
    let masked;
    let cmp_fp = if mask_overlay_rim {
        masked = crate::lifecycle::mask_overlay_edge_rim(old_fp, new_fp);
        masked.as_slice()
    } else {
        new_fp
    };
    match scene_change(old_fp, cmp_fp, Some((nx as f64, ny as f64)), &[]) {
        None => Some((nx, ny)),
        // Only tolerate a broad background change. A compact central modal is ambiguous.
        Some("center_changed")
            if crate::win_native::frame_diff_ratio(old_fp, cmp_fp) > 0.18
                && crate::lifecycle::classify_change(
                    old_fp,
                    cmp_fp,
                    Some((nx as f64, ny as f64)),
                    &[],
                    false,
                )
                .is_none() =>
        {
            Some((nx, ny))
        }
        _ => None,
    }
}

#[cfg(test)]
fn same_outcome(old: &str, new: &str, old_fp: &[u8], new_fp: &[u8]) -> bool {
    same_outcome_with_options(old, new, old_fp, new_fp, false).is_ok()
}

fn normalized_labels(ocr: &str) -> Vec<String> {
    let mut out: Vec<String> = labels(ocr)
        .into_iter()
        .map(|s| {
            s.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn char_bag_dice(a: &[String], b: &[String]) -> f64 {
    let mut counts_a: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
    let mut total_a = 0usize;
    for s in a {
        for c in s.chars() {
            *counts_a.entry(c).or_insert(0) += 1;
            total_a += 1;
        }
    }
    let mut total_b = 0usize;
    let mut overlap = 0usize;
    for s in b {
        for c in s.chars() {
            total_b += 1;
            if let Some(rem) = counts_a.get_mut(&c) {
                if *rem > 0 {
                    *rem -= 1;
                    overlap += 1;
                }
            }
        }
    }
    if total_a + total_b == 0 {
        return 1.0;
    }
    (2.0 * overlap as f64) / ((total_a + total_b) as f64)
}

fn same_outcome_with_options(
    old: &str,
    new: &str,
    old_fp: &[u8],
    new_fp: &[u8],
    mask_overlay_rim: bool,
) -> Result<(), &'static str> {
    let masked;
    let cmp_fp = if mask_overlay_rim {
        masked = crate::lifecycle::mask_overlay_edge_rim(old_fp, new_fp);
        masked.as_slice()
    } else {
        new_fp
    };
    if let Some(delta) = scene_change(old_fp, cmp_fp, None, &[]) {
        return Err(delta);
    }
    // Reject small but semantically significant page changes missed by the coarse fingerprint.
    let (a, b) = (normalized_labels(old), normalized_labels(new));
    if a.is_empty() || b.is_empty() {
        // The supervisor already accepted the observed image. Missing text is
        // not contradictory text. Allow low-amplitude capture noise, but don't
        // average away a new high-contrast control on an otherwise static page.
        let stable = crate::win_native::frame_diff_ratio(old_fp, cmp_fp) < 0.05
            && old_fp.iter().zip(cmp_fp).all(|(x, y)| x.abs_diff(*y) <= 46);
        return if stable {
            Ok(())
        } else {
            Err("visual_change_without_ocr")
        };
    }
    let same = a.iter().filter(|label| b.contains(label)).count();
    let max_len = a.len().max(b.len());
    if same * 4 >= max_len * 3 {
        return Ok(());
    }
    // WinRT OCR across DXGI vs GDI captures on HiDPI displays can introduce 1-char noise
    // (e.g. "条款" -> "东款") or split/merge lines on an otherwise identical static screen.
    // Once `scene_change` already confirmed no layout/modal transition, check character-bag
    // Dice similarity on multi-label screens so single-character OCR jitter never deadlocks `done`,
    // while genuine page switches or new dialogs still fail cleanly.
    let min_len = a.len().min(b.len());
    let total_chars: usize = a.iter().map(|s| s.chars().count()).sum::<usize>();
    if min_len >= 3
        && total_chars >= 12
        && crate::win_native::frame_diff_ratio(old_fp, cmp_fp) < 0.025
        && char_bag_dice(&a, &b) >= 0.78
    {
        return Ok(());
    }
    Err("ocr_labels_changed")
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn verify(
    cfg: &AppConfig,
    job: &Job,
    decision: &Decision,
    cap: &CaptureResult,
    title: &str,
    task: &str,
    notes: &[String],
    history: &[String],
    ocr: &str,
) -> Verdict {
    if !decision.current(job) {
        return Verdict::Reobserve;
    }
    if incompatible(task, notes, title, ocr) {
        return Verdict::Rejected {
            diagnosis: "当前窗口、错误提示或登录状态与目标不符，请先处理弹窗或切换到目标界面后再核实完成".into(),
            next_action: None,
        };
    }
    let local = named_launcher(task, notes, title, ocr)
        && launch_button(ocr).is_some()
        && ![
            "确定", "取消", "关闭", "登录", "确认", "更新", "错误", "失败",
        ]
        .iter()
        .any(|s| ocr.contains(s));
    let review_started = crate::lifecycle::now_ms();
    if !local {
        let verify_hint = if launcher_only(task, notes) {
            "仅核实任务要求的终态，必须有独立画面证据。用户只要求打开启动器，确认启动器就绪即可判完成，无需进入游戏。错误页或遮挡不得判完成。输出 completed 布尔值和 nextAction。"
        } else {
            "仅核实任务要求的终态，必须有独立画面证据。若当前画面仍停留在游戏启动器界面（可见「开始游戏/启动游戏/进入游戏」按钮或启动器主界面）而用户要求启动游戏，则尚未完成，必须输出 completed=false 并给出点击启动按钮的 nextAction！错误页或遮挡不得判完成。输出 completed 布尔值和 nextAction。"
        };
        let Some(review) = decision.while_current(job,consult_vision_supervisor(
            cfg, &cap.data_url, task, notes, history, ocr,
            verify_hint, &[],
        )).await else {return Verdict::Reobserve;};
        if !decision.current(job) {
            return Verdict::Reobserve;
        }
        match review {
            Some(a) if a.completed && a.action.as_ref().is_some_and(|p| p.action == "done") => (),
            Some(a) => {
                return Verdict::Rejected {
                    diagnosis: a.diagnosis,
                    next_action: a.action,
                }
            }
            None => return Verdict::Unverified("视觉复核不可用".into()),
        }
    }
    // Prefer the observation stream after review. A direct capture is still
    // required for the local launcher check or an unavailable/stale stream.
    let width = if cap.source.1 > 0 {
        cap.source.1
    } else if cfg.capture_max_width == 0 {
        1280
    } else {
        cfg.capture_max_width
    };
    let mon = cap.monitor_rect();
    let size = (cap.source.1, cap.source.2);
    let Ok(Ok((live_fp, text, ocr_ms, source))) = tokio::task::spawn_blocking(move || {
        if !local {
            if let Some((fp, text, ms)) = crate::video_stream::global_video_hub()
                .terminal_sample(mon, size, review_started)
            {
                return Ok((fp, text, ms, "stream"));
            }
        }
        let live = capture_screen_for_monitor(mon, width)?;
        if live.monitor_rect() != mon {
            return Err("monitor_changed".to_owned());
        }
        let (text, _, ms) = live.ocr_summary();
        Ok::<_, String>((live.fingerprint, text, ms, "gdi"))
    })
    .await
    else {
        return Verdict::Unverified("无法重新读取终态画面".into());
    };
    if !decision.current(job) {
        return Verdict::Reobserve;
    }
    let fp_diff = crate::win_native::frame_diff_ratio(&cap.fingerprint, &live_fp);
    decision.trace(job, cap.frame_id, &format!(
        "terminal_sample source={source} ocr_ms={ocr_ms} fp_diff={fp_diff:.4} labels={}/{}",
        labels(ocr).len(), labels(&text).len()
    ));
    if incompatible(task, notes, title, &text) {
        return Verdict::Unverified("复核期间出现错误或目标界面发生变化".into());
    }
    let mask_overlay_rim = !cfg.exclude_overlay_from_capture && cfg.show_edge_glow;
    let outcome_check: Result<(), &'static str> = if local {
        let hwnd = crate::selection::foreground().0;
        let ok = named_launcher(task, notes, title, &text)
            && launcher_still_ready_with_options(
                ocr,
                &text,
                &cap.fingerprint,
                &live_fp,
                mask_overlay_rim,
            )
            .is_some_and(|(x, y)| {
                let (px, py) = mon.norm_to_physical(x as f64, y as f64);
                crate::win_native::point_in_window(hwnd, px, py)
            });
        if ok { Ok(()) } else { Err("launcher_not_ready") }
    } else {
        same_outcome_with_options(ocr, &text, &cap.fingerprint, &live_fp, mask_overlay_rim)
    };
    if let Err(why) = outcome_check {
        let a = normalized_labels(ocr);
        let b = normalized_labels(&text);
        let line_same = a.iter().filter(|x| b.contains(x)).count();
        let char_sim = char_bag_dice(&a, &b);
        decision.trace(
            job,
            cap.frame_id,
            &format!(
                "discard=terminal_evidence_changed reason={why} fp_diff={fp_diff:.4} ocr_lines={line_same}/({},{}) char_sim={char_sim:.3}",
                a.len(),
                b.len()
            ),
        );
        return Verdict::Reobserve;
    }
    if !decision.current(job) {
        decision.trace(job, cap.frame_id, "discard=terminal_evidence_changed reason=context");
        return Verdict::Reobserve;
    }
    Verdict::Verified
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launcher_goal_is_distinct_from_starting_game() {
        let task = "找到银翼工坊的快捷方式，启动该游戏的启动器";
        let text = "「开始游戏」(700,800)";
        assert!(named_launcher(task, &[], "银翼工坊启动器", text));
        assert!(named_launcher(task, &[], "银翼工坊", text));
        assert!(launcher_still_ready(text, text, &[0; 2560], &[0; 2560]).is_some());
        assert!(launcher_still_ready(
            text,
            "「开始游戏」(700,800) 「确认」(150,150)",
            &[0; 2560],
            &[0; 2560]
        )
        .is_none());
        assert!(
            launcher_still_ready(text, "「开始游戏」(64,190)", &[0; 2560], &[0; 2560]).is_none()
        );
        assert!(!named_launcher(task, &[], "其他启动器", text));
        assert!(!launcher_only("打开启动器，启动星海纪元", &[]));
        assert!(!launcher_only(task, &["改成进入游戏".into()]));
        assert!(incompatible("启动星海纪元", &[], "通用游戏启动器", text));
        assert!(incompatible(
            "进入星海纪元主界面",
            &["别再点那个图标".into()],
            "星海纪元",
            "扫码登录"
        ));
        let base = vec![0; 2560];
        let mut animated = base.clone();
        for y in 12..25 {
            animated[y * 64 + 10..y * 64 + 54].fill(230);
        }
        assert_eq!(
            launcher_still_ready(text, text, &base, &animated),
            Some((700, 800))
        );
        let mut modal = base.clone();
        for y in 17..24 {
            modal[y * 64 + 25..y * 64 + 40].fill(230);
        }
        assert_eq!(launcher_still_ready(text, text, &base, &modal), None);
        assert!(incompatible("进入星海纪元主界面", &[], "星海纪元", "扫码登录"));
        assert!(incompatible(task, &[], "银翼工坊启动器", "启动失败"));
        assert!(!incompatible(task, &[], "银翼工坊启动器", text));
    }
    #[test]
    fn same_window_error_or_modal_cannot_inherit_success() {
        let a = vec![0; 2560];
        let mut b = a.clone();
        let ok = "「已打开」(22,88)";
        assert!(same_outcome(ok, ok, &a, &b));
        assert!(!same_outcome(ok, "「错误」(22,88)", &a, &b));
        for y in 15..26 {
            b[y * 64 + 25..y * 64 + 41].fill(200);
        }
        assert!(!same_outcome(ok, ok, &a, &b));
    }

    #[test]
    fn empty_ocr_defers_login_to_vision_only_in_the_target_window() {
        let task = "打开星穹铁道登录界面";
        assert!(!incompatible(task, &[], "星穹铁道", ""));
        assert!(incompatible(task, &[], "绝区零", ""));
        assert!(incompatible(task, &[], "星穹铁道", "「连接失败」(22,88)"));
        assert!(incompatible(task, &[], "星穹铁道", "「主界面」(22,88)"));
    }

    #[test]
    fn reviewed_done_survives_ocr_dropout_and_capture_noise() {
        let before = [100u8; 2560];
        let mut after = [110u8; 2560];
        after[..708].fill(111);
        let done = "「完成」(22,88)";
        // Synthetic replay of Bench #3's aggregate diff, not the original pixels.
        assert!((crate::win_native::frame_diff_ratio(&before, &after) - 0.0403).abs() < 0.0001);
        for frame in [&before, &after] {
            for (old, new) in [(done, ""), ("", done), ("", ""), (done, done)] {
                assert!(same_outcome(old, new, &before, frame));
            }
        }
        assert!(!same_outcome(done, "「失败」(22,88)", &before, &before));
    }

    #[test]
    fn missing_text_cannot_hide_visual_changes() {
        let before = [100u8; 2560];
        let done = "「完成」(22,88)";
        let mut popup = before;
        for y in 17..23 {
            popup[y * 64 + 28..y * 64 + 37].fill(220);
        }
        assert!(!same_outcome(done, "", &before, &popup));
        assert!(!same_outcome(done, "", &before, &[130; 2560]));
        assert!(!same_outcome(done, "", &before, &[]));
        let mut control = before;
        control[128..131].fill(220);
        assert!(!same_outcome(done, "", &before, &control));
    }

    #[test]
    fn visible_overlay_edge_glow_does_not_invalidate_stable_terminal_outcome() {
        let a = vec![24u8; 2560];
        let mut rim_pulsed = a.clone();
        // Simulate OverlayApp breathing blue glow along the 1-cell outer border
        for y in 0..40 {
            for x in 0..64 {
                if x == 0 || x == 63 || y == 0 || y == 39 {
                    rim_pulsed[y * 64 + x] = 140;
                }
            }
        }
        // Empty-OCR case: strict mode rejects rim diff; masked mode accepts stable interior
        assert!(same_outcome_with_options("", "", &a, &rim_pulsed, false).is_err());
        assert!(same_outcome_with_options("", "", &a, &rim_pulsed, true).is_ok());
        // Labeled page case: pulsing rim passes with mask enabled
        let ok = "「Issues」(180,190) 「New issue」(820,250)";
        assert!(same_outcome_with_options(ok, ok, &a, &rim_pulsed, true).is_ok());

        // Real corner toast/popup touching the edge MUST still fail even with rim mask enabled
        let mut corner_toast = rim_pulsed.clone();
        for y in 30..39 {
            for x in 48..63 {
                corner_toast[y * 64 + x] = 220;
            }
        }
        assert!(same_outcome_with_options(ok, ok, &a, &corner_toast, true).is_err());

        // Real center dialog MUST still fail even with rim mask enabled
        let mut center_dialog = rim_pulsed.clone();
        for y in 15..25 {
            for x in 24..40 {
                center_dialog[y * 64 + x] = 220;
            }
        }
        assert!(same_outcome_with_options(ok, ok, &a, &center_dialog, true).is_err());

        // OCR drift MUST still fail even with rim mask enabled
        assert!(same_outcome_with_options(ok, "「404 Not Found」(400,300)", &a, &rim_pulsed, true).is_err());
    }

    #[test]
    fn dense_static_page_tolerates_minor_ocr_whitespace_and_jitter_but_rejects_page_switch() {
        let fp = vec![42u8; 2560];
        let old = "「用量与模型」(100,100) 「5 小时额度」(120,200) 「周额度」(120,260) 「积分余额」(120,320) 「当前套餐」(120,380) 「MiniMax Code」(80,40) 「设置」(40,900) 「02:19」(960,980)";
        // Same static screen: whitespace split ("5小时额度"), case diff ("Minimax Code"), clock tick ("02:20"), one extra line
        let jitter = "「用量与模型」(100,100) 「5小时额度」(120,200) 「周额度」(120,260) 「积分余额」(120,320) 「当前套餐」(120,380) 「Minimax Code」(80,40) 「设置」(40,900) 「02:20」(960,980) 「刷新」(800,120)";
        assert!(same_outcome_with_options(old, jitter, &fp, &fp, false).is_ok());

        // Real page switch to unrelated content must STILL be rejected
        let switched = "「登录账号」(400,200) 「手机号」(400,280) 「验证码」(400,340) 「立即登录」(400,420) 「注册」(400,480) 「隐私协议」(400,540)";
        assert!(same_outcome_with_options(old, switched, &fp, &fp, false).is_err());

        // Single-char DXGI vs GDI WinRT OCR noise across many lines (exact line overlap < 50%,
        // fp_diff ~0.008) must pass via character-bag Dice similarity (>= 0.78)
        let mut slight_fp = fp.clone();
        for px in slight_fp.iter_mut() {
            *px = px.saturating_add(2); // diff ~ 2/255 = 0.0078
        }
        let noisy_dxgi = "「用量与模型页面详情」(100,100) 「当前套餐M Plan」(120,200) 「5小时限额剩余100%」(120,260) 「周限额剩余100%」(120,320) 「积分余额明细」(120,380)";
        let noisy_gdi = "「用量与模型页面详清」(100,100) 「当前套餮M Plan」(120,200) 「5小时限额刺余100%」(120,260) 「周限额剩余100%」(120,320) 「积分余额明绷」(120,380)";
        assert!(same_outcome_with_options(noisy_dxgi, noisy_gdi, &fp, &slight_fp, false).is_ok());

        // Premature done rejection allows up to 2 actionable retries, then stops
        assert!(should_continue_after_done_rejection(1));
        assert!(should_continue_after_done_rejection(2));
        assert!(!should_continue_after_done_rejection(3));
    }
}
