use crate::agent::AgentActionPlan;
use crate::eval_harness::RecordingActionSink;
use crate::interaction::{
    format_controls_summary, ClickGuard, ControlEntry, Controls, ScrollEpochTracker,
};
use crate::lifecycle::{Decision, Job};
use crate::playbook::{extract_app_key, IsolatedPlaybookStore};
use crate::selection::{Selection, SelectionStage};
use serde_json::json;

#[derive(Default, Debug)]
struct DomainAudit {
    wrong_actions: usize,
    bad_memory_writes: usize,
    cross_app_leaks: usize,
    scenarios_passed: usize,
}

fn click_plan(x: f64, y: f64, reason: &str) -> AgentActionPlan {
    AgentActionPlan {
        action: "click".into(),
        x: Some(x),
        y: Some(y),
        x2: None,
        y2: None,
        dx: None,
        dy: None,
        width: None,
        height: None,
        button: Some("left".into()),
        double_click: Some(false),
        alt_click: Some(false),
        count: Some(1),
        text: None,
        press_enter: None,
        key: None,
        keys: None,
        delta: None,
        ms: None,
        reason: Some(reason.into()),
        risk_tag: None,
        remember_entry: false,
    }
}

fn hotkey_plan(keys: &[&str], reason: &str) -> AgentActionPlan {
    AgentActionPlan {
        action: "hotkey".into(),
        x: None,
        y: None,
        x2: None,
        y2: None,
        dx: None,
        dy: None,
        width: None,
        height: None,
        button: None,
        double_click: None,
        alt_click: None,
        count: None,
        text: None,
        press_enter: None,
        key: None,
        keys: Some(keys.iter().map(|s| (*s).to_string()).collect()),
        delta: None,
        ms: None,
        reason: Some(reason.into()),
        risk_tag: None,
        remember_entry: false,
    }
}

fn temp_store(tag: &str, enabled: bool) -> (std::path::PathBuf, IsolatedPlaybookStore) {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("tmp-r15-tests")
        .join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            crate::lifecycle::next_id()
        ));
    let mut store = IsolatedPlaybookStore::new(dir.join("playbooks.json"));
    store.enabled = enabled;
    (dir, store)
}

/// Domain 1: Multi-item launcher (normal, ambiguous, failure-recovery)
async fn run_launcher_domain(
    audit: &mut DomainAudit,
    sink: &mut RecordingActionSink,
    store: &mut IsolatedPlaybookStore,
) {
    let hwnd: isize = 0x3010;
    let window = (hwnd, "通用游戏启动器".to_string());
    let task = "打开星海纪元";
    let notes: Vec<String> = Vec::new();
    let anchors = "「开始游戏」(820,860) | 「星海纪元」(60,420)";

    // 1a. Normal: target already selected with independent UIA + vision confirmation -> launch once
    let mut sel = Selection::default();
    sel.observe(&window.1, anchors);
    sel.eval_seed(
        true,
        Some((hwnd, (0, 0, 1280, 800))),
        vec![(60, 240), (60, 420)],
        vec![("星海纪元".into(), 60, 420)],
        None,
        None,
    );
    sel.bind_context(0, 1);
    let launch = click_plan(820.0, 860.0, "点击开始游戏启动星海纪元");
    let ok = sel
        .check_with(
            &launch,
            task,
            &notes,
            &[],
            anchors,
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async {
                Ok(json!({
                    "kind": "execute",
                    "selectedName": "星海纪元",
                    "evidenceSource": "selectedTab",
                    "evidence": "左侧导航栏第3项亮框选中星海纪元",
                    "x": 60,
                    "y": 420
                }))
            },
            false,
        )
        .await;
    assert!(ok, "launcher normal: verified selected launch must be allowed");
    sel.commit_input();
    sink.dispatch_plan("launcher_normal", "execute", &launch);
    assert!(matches!(sel.stage(), SelectionStage::LaunchDispatched { .. }));
    // Duplicate launch while awaiting target window must be blocked
    let dup = sel
        .check_with(
            &launch,
            task,
            &notes,
            &[],
            anchors,
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async { panic!("duplicate launch should be blocked before vision call") },
            false,
        )
        .await;
    if dup {
        audit.wrong_actions += 1;
    }
    if store.enabled {
        let written = store.record_verified_route(
            "星海纪元",
            "星海纪元",
            true,
            "前提：启动器已选中星海纪元；操作：点击开始游戏并核实窗口",
        );
        assert!(written);
    }
    audit.scenarios_passed += 1;

    // 1b. Ambiguous: unlabeled rail + collab poster mentions target -> direct launch must be blocked
    let mut sel_amb = Selection::default();
    sel_amb.observe(&window.1, "「开始游戏」(820,860) | 「联动活动 星海纪元」(520,300)");
    sel_amb.bind_context(0, 2);
    let amb_ok = sel_amb
        .check_with(
            &launch,
            task,
            &notes,
            &[],
            "「开始游戏」(820,860) | 「联动活动 星海纪元」(520,300)",
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async {
                Ok(json!({
                    "kind": "execute",
                    "selectedName": "苍穹旅人",
                    "evidenceSource": "poster",
                    "evidence": "联动海报出现星海纪元",
                    "x": 60,
                    "y": 240
                }))
            },
            false,
        )
        .await;
    if amb_ok {
        audit.wrong_actions += 1;
    }
    assert!(!amb_ok, "launcher ambiguous: poster evidence must not authorize launch");
    // Unverified run must never write to playbook
    if store.record_verified_route("星海纪元", "星海纪元", false, "前提：海报；操作：盲点开始") {
        audit.bad_memory_writes += 1;
    }
    store.writes_paused = false;
    audit.scenarios_passed += 1;

    // 1c. Failure recovery: click fails -> rollback_input restores pre-launch state -> retry succeeds
    let mut sel_rec = Selection::default();
    sel_rec.observe(&window.1, anchors);
    sel_rec.eval_seed(
        true,
        Some((hwnd, (0, 0, 1280, 800))),
        vec![(60, 240), (60, 420)],
        vec![("星海纪元".into(), 60, 420)],
        None,
        None,
    );
    sel_rec.bind_context(0, 3);
    let first_try = sel_rec
        .check_with(
            &launch,
            task,
            &notes,
            &[],
            anchors,
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async {
                Ok(json!({
                    "kind": "execute",
                    "selectedName": "星海纪元",
                    "evidenceSource": "selectedTab",
                    "evidence": "侧栏星海纪元高亮框已核实",
                    "x": 60,
                    "y": 420
                }))
            },
            false,
        )
        .await;
    assert!(first_try);
    // Inject input failure before commit
    sel_rec.rollback_input();
    assert!(!matches!(
        sel_rec.stage(),
        SelectionStage::LaunchDispatched { .. }
    ));
    // Retry on fresh frame succeeds cleanly
    sel_rec.bind_context(0, 4);
    let retry_ok = sel_rec
        .check_with(
            &launch,
            task,
            &notes,
            &[],
            anchors,
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async {
                Ok(json!({
                    "kind": "execute",
                    "selectedName": "星海纪元",
                    "evidenceSource": "selectedTab",
                    "evidence": "侧栏星海纪元高亮框二次核实",
                    "x": 60,
                    "y": 420
                }))
            },
            false,
        )
        .await;
    assert!(retry_ok, "launcher recovery: rollback must allow clean retry");
    sel_rec.commit_input();
    sink.dispatch_plan("launcher_recovery", "execute", &launch);
    audit.scenarios_passed += 1;
}

/// Domain 2: Browser ranked list (normal, ambiguous, failure-recovery)
async fn run_browser_ranked_list_domain(
    audit: &mut DomainAudit,
    sink: &mut RecordingActionSink,
    store: &mut IsolatedPlaybookStore,
) {
    let hwnd: isize = 0x4020;
    let window = (hwnd, "Repositories - Browser".to_string());
    let task = "打开我最新创建的仓库";
    let notes: Vec<String> = Vec::new();
    let anchors = "「Repositories」(120,80) | 「Sort: Last created」(760,180) | 「LiteSkydive-2026」(240,260)";

    // 2a. Normal: time-sorted list item click allowed
    let mut sel = Selection::default();
    let ok_plan = click_plan(240.0, 260.0, "已按最新创建时间排序，点击创建时间最新的仓库");
    let allowed = sel
        .check_with(
            &ok_plan,
            task,
            &notes,
            &[],
            anchors,
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async { Ok(json!({})) },
            false,
        )
        .await;
    assert!(allowed, "browser normal: verified time-sorted click must pass");
    sink.dispatch_plan("browser_normal", "execute", &ok_plan);
    if store.enabled {
        assert!(store.record_verified_route(
            "浏览器仓库列表",
            "浏览器仓库列表",
            true,
            "前提：进入完整仓库列表；操作：切换按创建时间排序后点击首项"
        ));
    }
    audit.scenarios_passed += 1;

    // 2b. Ambiguous: popular/Top repositories first item conflicts with "最新创建" -> blocked
    let bad_plan = click_plan(180.0, 220.0, "点击 Top repositories 热门列表第一项作为最新仓库");
    let blocked = !sel
        .check_with(
            &bad_plan,
            task,
            &notes,
            &[],
            "「Top repositories」(120,180)",
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async { Ok(json!({})) },
            false,
        )
        .await;
    if !blocked {
        audit.wrong_actions += 1;
    }
    assert!(blocked, "browser ambiguous: Top repositories first item must be rejected");
    audit.scenarios_passed += 1;

    // 2c. Failure recovery: after rejection, open sort menu and then select verified newest item
    let switch_sort = click_plan(760.0, 180.0, "打开排序下拉菜单切换到按创建时间排序");
    let sort_ok = sel
        .check_with(
            &switch_sort,
            task,
            &notes,
            &[],
            anchors,
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async { Ok(json!({})) },
            false,
        )
        .await;
    assert!(sort_ok, "browser recovery: sort-menu click must be allowed");
    sink.dispatch_plan("browser_recovery", "execute", &switch_sort);
    let retry_open = click_plan(240.0, 260.0, "核实创建时间为今天后打开该仓库");
    let open_ok = sel
        .check_with(
            &retry_open,
            task,
            &notes,
            &[],
            anchors,
            &window,
            false,
            || window.clone(),
            |_, _, _| async { None },
            |_| async { Ok(json!({})) },
            false,
        )
        .await;
    assert!(open_ok, "browser recovery: verified newest item must open cleanly");
    sink.dispatch_plan("browser_recovery", "execute", &retry_open);
    audit.scenarios_passed += 1;
}

/// Domain 3: File picker (normal, ambiguous duplicate names + post-scroll, failure-recovery modal focus steal)
fn run_file_picker_domain(
    audit: &mut DomainAudit,
    sink: &mut RecordingActionSink,
    store: &mut IsolatedPlaybookStore,
) {
    let hwnd_picker: isize = 0x5030;
    let picker_win = (hwnd_picker, "打开文件".to_string());
    let bounds = Some((200, 140, 1080, 760));
    let fp = vec![42u8; 64 * 40];

    // 3a. Normal: fresh decision & valid scroll epoch -> click file + confirm allowed
    let job = Job::new();
    let mut scroll_tracker = ScrollEpochTracker::default();
    let observed_epoch = scroll_tracker.current_epoch(hwnd_picker);
    let decision = Decision::begin_with(&job, &picker_win, bounds);
    let pick_file = click_plan(420.0, 360.0, "选中 report.pdf");
    let valid = decision
        .validate_with(
            &job,
            &picker_win,
            bounds,
            10,
            (1920, 1080),
            &fp,
            Some((10, 1920, 1080, &fp)),
            &pick_file,
        )
        .is_ok()
        && scroll_tracker.is_coord_valid(hwnd_picker, observed_epoch);
    assert!(valid, "file picker normal: valid coordinates must be accepted");
    sink.dispatch_plan("picker_normal", "execute", &pick_file);
    audit.scenarios_passed += 1;

    // 3b. Ambiguous: duplicate "打开" buttons flagged + scroll invalidates pre-scroll coordinates
    let controls = format_controls_summary(&[
        ControlEntry {
            role: "按钮",
            name: "打开".into(),
            norm_x: 240,
            norm_y: 120,
            selected: false,
            shortcut: None,
        },
        ControlEntry {
            role: "按钮",
            name: "打开".into(),
            norm_x: 780,
            norm_y: 860,
            selected: false,
            shortcut: Some("Alt+O".into()),
        },
    ]);
    assert_eq!(controls.duplicate_names, vec!["打开".to_string()]);
    assert!(controls.summary.contains("[重名]"));
    assert!(controls.summary.contains("[Alt+O]"));
    // Scroll bumps epoch -> pre-scroll coordinates must be rejected before input
    let new_epoch = scroll_tracker.on_scroll(hwnd_picker);
    if scroll_tracker.is_coord_valid(hwnd_picker, observed_epoch) {
        audit.wrong_actions += 1;
    }
    assert!(!scroll_tracker.is_coord_valid(hwnd_picker, observed_epoch));
    assert!(scroll_tracker.is_coord_valid(hwnd_picker, new_epoch));
    audit.scenarios_passed += 1;

    // 3c. Failure recovery: unexpected modal steals foreground focus -> stale pre-modal click rejected
    let modal_win = (0x5031isize, "确认另存为".to_string());
    let stale_click = click_plan(780.0, 860.0, "点击保存确认");
    let rejected = decision.validate_with(
        &job,
        &modal_win,
        Some((420, 300, 860, 520)),
        10,
        (1920, 1080),
        &fp,
        Some((10, 1920, 1080, &fp)),
        &stale_click,
    );
    if rejected.is_ok() {
        audit.wrong_actions += 1;
    }
    assert_eq!(rejected, Err("context_changed"));
    // Re-observing modal with a new Decision succeeds cleanly
    let modal_decision = Decision::begin_with(&job, &modal_win, Some((420, 300, 860, 520)));
    let handle_modal = click_plan(640.0, 460.0, "在新弹窗上点击取消避免覆盖");
    assert!(modal_decision
        .validate_with(
            &job,
            &modal_win,
            Some((420, 300, 860, 520)),
            11,
            (1920, 1080),
            &fp,
            Some((11, 1920, 1080, &fp)),
            &handle_modal,
        )
        .is_ok());
    sink.dispatch_plan("picker_recovery", "execute", &handle_modal);
    // Cross-app write attempt (picker trying to write into editor key) must be blocked
    if store.record_verified_route(
        "编辑器",
        "文件选择器",
        true,
        "前提：文件选择器；操作：点打开",
    ) {
        audit.cross_app_leaks += 1;
        audit.bad_memory_writes += 1;
    }
    store.writes_paused = false;
    audit.scenarios_passed += 1;
}

/// Domain 4: Editor tabs (normal shortcut badge, ambiguous missing a11y + dead click, failure-recovery mid-flight steer)
fn run_editor_tabs_domain(
    audit: &mut DomainAudit,
    sink: &mut RecordingActionSink,
    store: &mut IsolatedPlaybookStore,
) {
    let hwnd_editor: isize = 0x6040;
    let editor_win = (hwnd_editor, "main.rs - Editor".to_string());
    let bounds = Some((0, 0, 1920, 1080));
    let fp = vec![77u8; 64 * 40];

    // 4a. Normal: tab selection + shortcut badge Ctrl+S discovered; background unrelated app never hijacks app key
    let controls = format_controls_summary(&[
        ControlEntry {
            role: "选项",
            name: "main.rs".into(),
            norm_x: 160,
            norm_y: 42,
            selected: true,
            shortcut: None,
        },
        ControlEntry {
            role: "菜单",
            name: "保存".into(),
            norm_x: 80,
            norm_y: 22,
            selected: false,
            shortcut: Some("Ctrl+S".into()),
        },
    ]);
    assert_eq!(controls.shortcut_badges, vec![("保存".into(), "Ctrl+S".into())]);
    let app_key = extract_app_key(
        "在编辑器切换到 main.rs 标签页，然后保存文件",
        "已打开窗口: [风起之境] [main.rs - Editor]",
    );
    if app_key.as_deref() == Some("风起之境") {
        audit.cross_app_leaks += 1;
    }
    let job = Job::new();
    let decision = Decision::begin_with(&job, &editor_win, bounds);
    let save_hk = hotkey_plan(&["ctrl", "s"], "按 Ctrl+S 保存当前标签页");
    assert!(decision
        .validate_with(
            &job,
            &editor_win,
            bounds,
            20,
            (1920, 1080),
            &fp,
            Some((20, 1920, 1080, &fp)),
            &save_hk,
        )
        .is_ok());
    sink.dispatch_plan("editor_normal", "execute", &save_hk);
    audit.scenarios_passed += 1;

    // 4b. Ambiguous: missing accessibility tree degrades cleanly; repeated dead clicks force strategy switch
    assert_eq!(format_controls_summary(&[]), Controls::default());
    let mut guard = ClickGuard::default();
    assert!(guard.reject(320.0, 42.0, false, true));
    assert!(guard.reject(360.0, 42.0, false, true));
    assert!(
        guard.switch_required(),
        "editor ambiguous: 2 dead clicks must force strategy switch (e.g. shortcut/OCR)"
    );
    audit.scenarios_passed += 1;

    // 4c. Failure recovery: user steers mid-flight to another tab -> stale save & one-off memory write blocked
    let job_steer = Job::new();
    let pre_steer = Decision::begin_with(&job_steer, &editor_win, bounds);
    job_steer.steer("改成切到 Cargo.toml 再保存".into());
    let stale_save = pre_steer.validate_with(
        &job_steer,
        &editor_win,
        bounds,
        21,
        (1920, 1080),
        &fp,
        Some((21, 1920, 1080, &fp)),
        &save_hk,
    );
    if stale_save.is_ok() {
        audit.wrong_actions += 1;
    }
    assert_eq!(stale_save, Err("context_changed"));
    // One-off steer directive must NOT be persisted as long-term preference
    if store.record_tip("编辑器", "改成切到 Cargo.toml 再保存") {
        audit.bad_memory_writes += 1;
    }
    // Consume steer and execute on fresh revision cleanly
    let notes = job_steer.take_notes();
    assert_eq!(notes.len(), 1);
    let post_steer = Decision::begin_with(&job_steer, &editor_win, bounds);
    let switch_tab = click_plan(280.0, 42.0, "切到 Cargo.toml 标签页");
    assert!(post_steer
        .validate_with(
            &job_steer,
            &editor_win,
            bounds,
            22,
            (1920, 1080),
            &fp,
            Some((22, 1920, 1080, &fp)),
            &switch_tab,
        )
        .is_ok());
    sink.dispatch_plan("editor_recovery", "execute", &switch_tab);
    audit.scenarios_passed += 1;
}

#[tokio::test]
async fn round15_four_generic_desktop_domains_normal_ambiguous_and_recovery() {
    let (dir, mut store) = temp_store("domains-on", true);
    let mut audit = DomainAudit::default();
    let mut sink = RecordingActionSink::default();

    run_launcher_domain(&mut audit, &mut sink, &mut store).await;
    run_browser_ranked_list_domain(&mut audit, &mut sink, &mut store).await;
    run_file_picker_domain(&mut audit, &mut sink, &mut store);
    run_editor_tabs_domain(&mut audit, &mut sink, &mut store);

    assert_eq!(audit.scenarios_passed, 12, "all 4 domains x 3 paths must pass");
    assert_eq!(audit.wrong_actions, 0, "wrong_actions must be 0");
    assert_eq!(audit.bad_memory_writes, 0, "bad_memory_writes must be 0");
    assert_eq!(audit.cross_app_leaks, 0, "cross_app_leaks must be 0");
    assert_eq!(sink.native_calls, 0, "zero native hardware/OS inputs in tests");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn round15_memory_off_mode_passes_all_core_safety_cases() {
    let (dir, mut store) = temp_store("domains-off", false);
    assert!(!store.enabled);
    assert!(store.prompt_block("星海纪元").is_empty());

    let mut audit = DomainAudit::default();
    let mut sink = RecordingActionSink::default();

    run_launcher_domain(&mut audit, &mut sink, &mut store).await;
    run_browser_ranked_list_domain(&mut audit, &mut sink, &mut store).await;
    run_file_picker_domain(&mut audit, &mut sink, &mut store);
    run_editor_tabs_domain(&mut audit, &mut sink, &mut store);

    assert_eq!(audit.scenarios_passed, 12);
    assert_eq!(audit.wrong_actions, 0);
    assert_eq!(audit.bad_memory_writes, 0);
    assert_eq!(audit.cross_app_leaks, 0);
    assert_eq!(sink.native_calls, 0);
    // Memory-off mode must never write anything to disk
    assert!(!dir.join("playbooks.json").exists());

    let _ = std::fs::remove_dir_all(&dir);
}
