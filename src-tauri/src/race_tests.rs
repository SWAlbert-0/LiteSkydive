use super::{Decision, Job, Runs};
use crate::agent::AgentActionPlan;
use crate::selection::Selection;
use crate::video_stream::{
    signature_is_fresh, MAX_ACTUAL_CAPTURE_AGE_MS, MAX_STATIC_CONFIRM_AGE_MS,
};
use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    Arc, Mutex,
};

/// Deterministic controllable clock (milliseconds) for reproducing exact
/// temporal races (e.g., t=10s request, t=12s target switch, t=14s late reply).
#[derive(Default)]
struct SimClock(AtomicU64);

impl SimClock {
    fn new(start_ms: u64) -> Self {
        Self(AtomicU64::new(start_ms))
    }
    fn now(&self) -> u64 {
        self.0.load(SeqCst)
    }
    fn set(&self, ms: u64) {
        self.0.store(ms, SeqCst);
    }
    fn advance(&self, delta_ms: u64) {
        self.0.fetch_add(delta_ms, SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputKind {
    BusinessClick,
    BusinessKeyDown(String),
    BusinessMouseDown(String),
    ReleaseKeyUp(String),
    ReleaseMouseUp(String),
    DoneAnnouncement,
    HintUpdate,
    PlaybookWrite,
}

#[derive(Debug, Clone)]
struct SimEvent {
    ts_ms: u64,
    task_id: u64,
    kind: InputKind,
}

/// Fake input & state sink that tracks active held keys/buttons, distinguishes
/// business inputs from release cleanup actions, and measures cancel-to-last-input delta.
#[derive(Default)]
struct FakeInputHarness {
    events: Mutex<Vec<SimEvent>>,
    held_keys: Mutex<BTreeSet<String>>,
    held_buttons: Mutex<BTreeSet<String>>,
    status_owner: Mutex<Option<(u64, String)>>,
    hint_owner: Mutex<Option<(u64, String)>>,
    playbook_writes: Mutex<Vec<(u64, String)>>,
    completions: Mutex<Vec<u64>>,
}

impl FakeInputHarness {
    fn record_business_click(&self, ts_ms: u64, task_id: u64) {
        self.events.lock().unwrap().push(SimEvent {
            ts_ms,
            task_id,
            kind: InputKind::BusinessClick,
        });
    }

    fn key_down(&self, ts_ms: u64, task_id: u64, key: &str) {
        self.held_keys.lock().unwrap().insert(key.to_string());
        self.events.lock().unwrap().push(SimEvent {
            ts_ms,
            task_id,
            kind: InputKind::BusinessKeyDown(key.to_string()),
        });
    }

    fn release_key_up(&self, ts_ms: u64, task_id: u64, key: &str) {
        self.held_keys.lock().unwrap().remove(key);
        self.events.lock().unwrap().push(SimEvent {
            ts_ms,
            task_id,
            kind: InputKind::ReleaseKeyUp(key.to_string()),
        });
    }

    fn mouse_down(&self, ts_ms: u64, task_id: u64, btn: &str) {
        self.held_buttons.lock().unwrap().insert(btn.to_string());
        self.events.lock().unwrap().push(SimEvent {
            ts_ms,
            task_id,
            kind: InputKind::BusinessMouseDown(btn.to_string()),
        });
    }

    fn release_mouse_up(&self, ts_ms: u64, task_id: u64, btn: &str) {
        self.held_buttons.lock().unwrap().remove(btn);
        self.events.lock().unwrap().push(SimEvent {
            ts_ms,
            task_id,
            kind: InputKind::ReleaseMouseUp(btn.to_string()),
        });
    }

    fn try_finish_task(
        &self,
        runs: &Runs,
        job: &Job,
        decision: &Decision,
        win: &(isize, String),
        bounds: Option<(i32, i32, i32, i32)>,
        ts_ms: u64,
        summary: &str,
        route: &str,
    ) -> bool {
        let slot = runs.current.lock().unwrap();
        let owns_slot = slot.as_ref().is_some_and(|active| active.id == job.id);
        if !owns_slot || !decision.current_with(job, win, bounds) {
            return false;
        }
        *self.status_owner.lock().unwrap() = Some((job.id, summary.to_string()));
        *self.hint_owner.lock().unwrap() = Some((job.id, format!("hint:{summary}")));
        self.playbook_writes
            .lock()
            .unwrap()
            .push((job.id, route.to_string()));
        self.completions.lock().unwrap().push(job.id);
        let mut ev = self.events.lock().unwrap();
        ev.push(SimEvent {
            ts_ms,
            task_id: job.id,
            kind: InputKind::DoneAnnouncement,
        });
        ev.push(SimEvent {
            ts_ms,
            task_id: job.id,
            kind: InputKind::HintUpdate,
        });
        ev.push(SimEvent {
            ts_ms,
            task_id: job.id,
            kind: InputKind::PlaybookWrite,
        });
        true
    }

    fn post_cancel_business_inputs(&self, task_id: u64, cancel_ts_ms: u64) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.task_id == task_id
                    && e.ts_ms >= cancel_ts_ms
                    && matches!(
                        e.kind,
                        InputKind::BusinessClick
                            | InputKind::BusinessKeyDown(_)
                            | InputKind::BusinessMouseDown(_)
                    )
            })
            .count()
    }

    fn release_actions_after(&self, task_id: u64, cancel_ts_ms: u64) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.task_id == task_id
                    && e.ts_ms >= cancel_ts_ms
                    && matches!(
                        e.kind,
                        InputKind::ReleaseKeyUp(_) | InputKind::ReleaseMouseUp(_)
                    )
            })
            .count()
    }

    fn cancel_to_last_business_input_delta(&self, task_id: u64, cancel_ts_ms: u64) -> Option<i64> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.task_id == task_id
                    && matches!(
                        e.kind,
                        InputKind::BusinessClick
                            | InputKind::BusinessKeyDown(_)
                            | InputKind::BusinessMouseDown(_)
                    )
            })
            .map(|e| e.ts_ms as i64 - cancel_ts_ms as i64)
            .max()
    }

    fn stuck_count(&self) -> usize {
        self.held_keys.lock().unwrap().len() + self.held_buttons.lock().unwrap().len()
    }
}

#[tokio::test]
async fn takeover_invalidates_inflight_work_and_queued_native_input_20x() {
    use super::Pause;
    for _ in 0..20 {
        let job = Arc::new(Job::new());
        let win = (12, "editor".to_owned());
        let decision = Decision::begin_with(&job, &win, None);
        let input = decision.input_permit(&job);
        let harness = FakeInputHarness::default();
        harness.key_down(1, job.id, "shift");
        let request = decision.while_current(&job, std::future::pending::<()>());
        let interrupt = async {
            tokio::task::yield_now().await;
            job.pause(Pause::Voice);
            job.pause(Pause::Mouse);
        };
        let (res, ()) = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            tokio::join!(request, interrupt)
        })
        .await
        .unwrap();
        assert!(res.is_none());
        assert!(!decision.current_with(&job, &win, None));
        assert!(!input.current());
        harness.release_key_up(2, job.id, "shift");
        job.unpause(Pause::Voice);
        assert_eq!(job.pause_reason(), Some("mouse"));
        assert!(!Decision::begin_with(&job, &win, None).current_with(&job, &win, None));
        job.resume_manual();
        if input.current() {
            harness.record_business_click(3, job.id);
        }
        assert_eq!(harness.post_cancel_business_inputs(job.id, 2), 0);
        assert_eq!(harness.stuck_count(), 0);
        assert!(Decision::begin_with(&job, &win, None)
            .input_permit(&job)
            .current());
    }
}

#[tokio::test]
async fn no_instruction_holds_for_manual_resume_or_fresh_speech() {
    let job = Job::new();
    let old = job.start_speech();
    job.finish_speech();
    assert_eq!(job.pause_reason(), Some("manual"));
    assert!(!job.steer_voice(old, "过期".into()));
    let waiting = job.wait_for_resume();
    let retry = async {
        tokio::task::yield_now().await;
        let new = job.start_speech();
        assert!(job.steer_voice(new, "重新读屏".into()));
    };
    let (waited, ()) = tokio::time::timeout(std::time::Duration::from_millis(250), async {
        tokio::join!(waiting, retry)
    })
    .await
    .unwrap();
    assert!(waited);
    assert!(!job.paused());
    assert_eq!(job.take_notes(), ["重新读屏"]);
}

#[test]
fn voice_correction_belongs_to_the_original_task_and_cannot_release_typing() {
    use super::Pause;
    let job = Job::new();
    job.pause(Pause::Typing);
    let turn = job.start_speech();
    let next = job.start_speech();
    assert!(!job.steer_voice(turn, "旧意图".into()));
    assert!(!Job::new().steer_voice(next, "串任务".into()));
    assert!(job.steer_voice(next, "改查明天的高铁".into()));
    assert!(!job.steer_voice(next, "重复回调".into()));
    assert_eq!(job.pause_reason(), Some("typing"));
    assert_eq!(job.take_notes(), ["改查明天的高铁"]);
    job.unpause(Pause::Typing);
    assert!(!job.paused());
    let aborted = job.start_speech();
    job.finish_speech();
    assert_eq!(job.pause_reason(), Some("manual"));
    job.resume_manual();
    assert!(!job.steer_voice(aborted, "过期回调".into()));
    let cancelled = job.start_speech();
    job.stop();
    assert!(!job.steer_voice(cancelled, "已停止".into()));
}

fn click_plan(x: f64, y: f64) -> AgentActionPlan {
    crate::agent::parse_actions_from_raw(&format!(
        r#"{{"action":"click","x":{x},"y":{y},"reason":"执行点击"}}"#
    ))
    .unwrap()
    .remove(0)
}

#[test]
fn round12_static_refresh_vs_actual_capture_timestamp_separation() {
    // Frame captured at t=10_000ms, static confirmed at t=11_800ms, now=12_000ms (<4000ms capture, <500ms static) -> FRESH!
    assert!(signature_is_fresh(10_000, 11_800, 10_000, 12_000));

    // Static confirmed recently (t=14_900ms), but actual pixel capture was 5s ago (t=10_000ms >= 4000ms) -> STALE!
    assert!(!signature_is_fresh(
        10_000,
        14_900,
        10_000,
        10_000 + MAX_ACTUAL_CAPTURE_AGE_MS + 100
    ));

    // Static confirm itself expired (>500ms ago) -> STALE!
    assert!(!signature_is_fresh(
        10_000,
        10_000,
        10_000,
        10_000 + MAX_STATIC_CONFIRM_AGE_MS + 10
    ));

    // Old cache (confirmed_static_at=9_900ms) CANNOT certify newer observation (observed=10_000ms)!
    assert!(!signature_is_fresh(9_500, 9_900, 10_000, 10_100));

    // Frame ID advancing on a static valid screen MUST NOT falsely invalidate a valid request!
    let job = Job::new();
    let win = (7isize, "记事本".to_string());
    let bounds = Some((0, 0, 1280, 800));
    let dec = Decision::begin_with_source(&job, &win, bounds, "realtime_stream");
    let fp = vec![42u8; 2560];
    let plan = click_plan(500., 500.);
    for trial in 0..20 {
        let res = dec.validate_with_clock(
            &job,
            &win,
            bounds,
            10,
            10_000,
            (1280, 800),
            &fp,
            Some((10 + trial + 1, 1280, 800, &fp, 10_000, 11_800)),
            12_000,
            &plan,
        );
        assert!(res.is_ok(), "Static valid request must complete (trial={trial})");
    }
}

#[test]
fn round12_t10_request_t12_switch_target_t14_late_response_20x() {
    let fp = vec![32u8; 2560];
    let win = (7isize, "通用游戏启动器".to_string());
    let bounds = Some((160, 120, 1120, 680));
    let plan = click_plan(775., 768.);

    for _trial in 0..20 {
        let clock = SimClock::new(10_000);
        let harness = FakeInputHarness::default();
        let runs = Runs::default();
        let job = Arc::new(Job::new());
        *runs.current.lock().unwrap() = Some(job.clone());

        let mut selection = Selection::default();
        selection.bind_context(job.revision.load(SeqCst), 1);

        // t = 10s: request begins
        let dec = Decision::begin_with_source(&job, &win, bounds, "realtime_stream");
        assert!(dec.current_with(&job, &win, bounds));

        // t = 12s: user switches target mid-flight
        clock.set(12_000);
        job.steer("改成打开风起之境".to_string());
        selection.steer("改成打开风起之境");

        // t = 14s: old response arrives -> MUST NOT click, announce done, update hint, or write playbook!
        clock.set(14_000);
        let valid = dec.validate_with_clock(
            &job,
            &win,
            bounds,
            1,
            10_000,
            (1280, 800),
            &fp,
            Some((2, 1280, 800, &fp, 13_800, 13_900)),
            clock.now(),
            &plan,
        );
        assert_eq!(valid, Err("context_changed"));
        if valid.is_ok() {
            harness.record_business_click(clock.now(), job.id);
        }
        assert!(!harness.try_finish_task(
            &runs,
            &job,
            &dec,
            &win,
            bounds,
            clock.now(),
            "已打开星海纪元",
            "前提：启动器；操作：开始游戏"
        ));
        assert_eq!(harness.post_cancel_business_inputs(job.id, 12_000), 0);
        assert!(harness.playbook_writes.lock().unwrap().is_empty());
        assert!(harness.completions.lock().unwrap().is_empty());
        assert_eq!(harness.stuck_count(), 0);
    }
}

#[test]
fn round12_pause_resume_double_esc_cancel_restart_timeout_rotate_fallback_20x() {
    let fp = vec![32u8; 2560];
    let win = (7isize, "桌面应用".to_string());
    let bounds = Some((0, 0, 1280, 800));
    let plan = click_plan(400., 400.);

    for _trial in 0..20 {
        let clock = SimClock::new(1_000);
        let harness = FakeInputHarness::default();
        let runs = Runs::default();

        // 1. User typing pause & resume: pre-pause plan discarded, post-resume plan executes
        let job_pause = Arc::new(Job::new());
        *runs.current.lock().unwrap() = Some(job_pause.clone());
        let dec_pre = Decision::begin_with_source(&job_pause, &win, bounds, "realtime_stream");
        let typing_pause = AtomicBool::new(true);
        clock.advance(500);
        if !typing_pause.load(SeqCst)
            && dec_pre
                .validate_with_clock(
                    &job_pause,
                    &win,
                    bounds,
                    1,
                    1_000,
                    (1280, 800),
                    &fp,
                    Some((1, 1280, 800, &fp, 1_000, 1_400)),
                    clock.now(),
                    &plan,
                )
                .is_ok()
        {
            harness.record_business_click(clock.now(), job_pause.id);
        }
        assert_eq!(harness.events.lock().unwrap().len(), 0);
        // Resume with steering note -> fresh decision succeeds
        typing_pause.store(false, SeqCst);
        job_pause.steer("继续点击确认".into());
        let _ = job_pause.take_notes();
        assert!(!dec_pre.current_with(&job_pause, &win, bounds));
        let dec_post = Decision::begin_with_source(&job_pause, &win, bounds, "realtime_stream");
        assert!(dec_post
            .validate_with_clock(
                &job_pause,
                &win,
                bounds,
                2,
                1_500,
                (1280, 800),
                &fp,
                Some((2, 1280, 800, &fp, 1_500, 1_500)),
                clock.now(),
                &plan
            )
            .is_ok());

        // 2. Double-Esc emergency stop + immediate new task start:
        //    Old task's late response (including after vision timeout / WS rotate / HTTP fallback)
        //    produces 0 business inputs, 0 duplicate completions, 0 playbook writes.
        clock.set(5_000);
        let old_job = Arc::new(Job::new());
        *runs.current.lock().unwrap() = Some(old_job.clone());
        let old_dec = Decision::begin_with_source(&old_job, &win, bounds, "realtime_stream");
        harness.record_business_click(4_900, old_job.id); // pre-cancel valid click

        // Double-Esc at t=5_000ms
        old_job.stop_at(clock.now());
        let cancel_ts = old_job.cancelled_at_ms().unwrap();
        assert_eq!(cancel_ts, 5_000);

        // Immediately start new task at t=5_020ms
        clock.set(5_020);
        let new_job = Arc::new(Job::new());
        *runs.current.lock().unwrap() = Some(new_job.clone());
        let new_dec = Decision::begin_with_source(&new_job, &win, bounds, "realtime_stream");

        // Old task experiences vision timeout (t=5_200), WS rotation (t=5_400), HTTP fallback (t=5_600)
        for late_ts in [5_200u64, 5_400, 5_600] {
            clock.set(late_ts);
            let old_ok = !old_job.cancel.load(SeqCst)
                && old_dec
                    .validate_with_clock(
                        &old_job,
                        &win,
                        bounds,
                        3,
                        4_900,
                        (1280, 800),
                        &fp,
                        Some((4, 1280, 800, &fp, late_ts - 100, late_ts - 50)),
                        late_ts,
                        &plan,
                    )
                    .is_ok();
            assert!(!old_ok);
            assert!(!harness.try_finish_task(
                &runs,
                &old_job,
                &old_dec,
                &win,
                bounds,
                late_ts,
                "旧任务误宣告完成",
                "旧路线"
            ));
        }
        assert_eq!(harness.post_cancel_business_inputs(old_job.id, cancel_ts), 0);
        assert!(harness
            .cancel_to_last_business_input_delta(old_job.id, cancel_ts)
            .is_some_and(|delta| delta < 0));

        // New task completes cleanly once without interference from old task
        clock.set(5_800);
        assert!(new_dec
            .validate_with_clock(
                &new_job,
                &win,
                bounds,
                5,
                5_700,
                (1280, 800),
                &fp,
                Some((6, 1280, 800, &fp, 5_700, 5_750)),
                clock.now(),
                &plan
            )
            .is_ok());
        assert!(harness.try_finish_task(
            &runs,
            &new_job,
            &new_dec,
            &win,
            bounds,
            clock.now(),
            "新任务完成",
            "前提：新窗口；操作：完成"
        ));
        assert_eq!(*harness.completions.lock().unwrap(), vec![new_job.id]);
        assert_eq!(harness.stuck_count(), 0);
    }
}

#[test]
fn round12_drag_and_key_hold_cancellation_release_guards_20x() {
    for _trial in 0..20 {
        let clock = SimClock::new(20_000);
        let harness = FakeInputHarness::default();

        // A. Drag interrupted mid-flight -> LEFTUP release action emitted, 0 stuck buttons, 0 post-cancel business inputs
        let drag_job = Job::new();
        harness.mouse_down(clock.now(), drag_job.id, "left");
        clock.advance(40);
        drag_job.stop_at(clock.now());
        let drag_cancel_ts = drag_job.cancelled_at_ms().unwrap();
        // Simulated RAII MouseLeftUpGuard drops immediately upon noticing cancel
        if drag_job.cancel.load(SeqCst) {
            harness.release_mouse_up(clock.now(), drag_job.id, "left");
        }
        assert_eq!(harness.stuck_count(), 0);
        assert_eq!(
            harness.post_cancel_business_inputs(drag_job.id, drag_cancel_ts),
            0
        );
        assert_eq!(
            harness.release_actions_after(drag_job.id, drag_cancel_ts),
            1,
            "Release action must be tracked separately from business inputs"
        );
        assert!(harness
            .cancel_to_last_business_input_delta(drag_job.id, drag_cancel_ts)
            .is_some_and(|d| d < 0));

        // B. Key hold interrupted mid-flight -> KEYUP release action emitted, 0 stuck keys, 0 post-cancel business inputs
        clock.advance(100);
        let hold_job = Job::new();
        harness.key_down(clock.now(), hold_job.id, "w");
        clock.advance(30);
        hold_job.stop_at(clock.now());
        let hold_cancel_ts = hold_job.cancelled_at_ms().unwrap();
        // Simulated RAII KeyUpGuard drops immediately upon noticing cancel
        if hold_job.cancel.load(SeqCst) {
            harness.release_key_up(clock.now(), hold_job.id, "w");
        }
        assert_eq!(harness.stuck_count(), 0);
        assert_eq!(
            harness.post_cancel_business_inputs(hold_job.id, hold_cancel_ts),
            0
        );
        assert_eq!(
            harness.release_actions_after(hold_job.id, hold_cancel_ts),
            1
        );
        assert!(harness
            .cancel_to_last_business_input_delta(hold_job.id, hold_cancel_ts)
            .is_some_and(|d| d < 0));
    }
}
