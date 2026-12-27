use crate::{agent::append_agent_log, AppState};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    Arc, Mutex,
};
use tauri::{AppHandle, Manager};
use tokio::sync::{Notify, OwnedMutexGuard};

static NEXT: AtomicU64 = AtomicU64::new(1);
static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn next_id() -> u64 {
    NEXT.fetch_add(1, SeqCst)
}

pub fn now_ms() -> u64 {
    EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

#[derive(Clone, Copy)]
pub(crate) enum Pause {
    Typing = 1,
    Voice = 2,
    Mouse = 4,
    Manual = 8,
}

// A worker may outlive its async parent. Keep the issuing revision, never
// recalculate it in the blocking thread after the user has taken over.
#[derive(Clone)]
pub(crate) struct InputPermit {
    job: Arc<Job>,
    revision: u64,
}

impl InputPermit {
    pub fn current(&self) -> bool {
        self.job.valid(self.revision)
    }

    pub fn check(&self) -> Result<(), String> {
        if self.current() {
            Ok(())
        } else {
            Err("stale_input".into())
        }
    }
}

pub struct Job {
    pub id: u64,
    pauses: std::sync::atomic::AtomicU8,
    speech: AtomicU64,
    pub cancel: Arc<AtomicBool>,
    pub revision: AtomicU64,
    cancelled_at_ms: AtomicU64,
    stopped: Notify,
    revised: Notify,
    mouse_settled: Notify,
    notes: Mutex<Vec<String>>,
    consumed: Mutex<Vec<String>>,
}

impl Job {
    pub(crate) fn new() -> Self {
        Self {
            id: next_id(),
            pauses: Default::default(),
            speech: AtomicU64::new(0),
            cancel: Arc::new(AtomicBool::new(false)),
            revision: AtomicU64::new(0),
            cancelled_at_ms: AtomicU64::new(0),
            stopped: Notify::new(),
            revised: Notify::new(),
            mouse_settled: Notify::new(),
            notes: Mutex::default(),
            consumed: Mutex::default(),
        }
    }
    pub fn stop(&self) {
        self.stop_at(now_ms());
    }
    pub(crate) fn stop_at(&self, ts_ms: u64) {
        let _ = self
            .cancelled_at_ms
            .compare_exchange(0, ts_ms.max(1), SeqCst, SeqCst);
        self.cancel.store(true, SeqCst);
        self.stopped.notify_one();
        self.revised.notify_waiters();
    }
    #[cfg(test)]
    pub(crate) fn cancelled_at_ms(&self) -> Option<u64> {
        let v = self.cancelled_at_ms.load(SeqCst);
        (v > 0).then_some(v)
    }
    pub fn changed(&self) {
        self.revision.fetch_add(1, SeqCst);
        self.revised.notify_waiters();
    }
    // Register before inspecting the revision so a correction cannot be lost between
    // the initial check and the first poll. Stopping a job has its own outer select.
    pub async fn until_change<F: std::future::Future>(
        &self,
        revision: u64,
        work: F,
    ) -> Option<F::Output> {
        let signal = self.revised.notified();
        if !self.valid(revision) {
            return None;
        }
        tokio::select! {
            biased;
            _=signal=>None,
            result=work=>self.valid(revision).then_some(result),
        }
    }
    pub fn steer(&self, note: String) {
        let mut notes = self.notes.lock().unwrap();
        self.changed();
        notes.push(note);
    }
    pub fn take_notes(&self) -> Vec<String> {
        let fresh = std::mem::take(&mut *self.notes.lock().unwrap());
        self.consumed.lock().unwrap().extend(fresh.iter().cloned());
        fresh
    }
    pub fn prior_notes(&self) -> Vec<String> {
        self.consumed.lock().unwrap().clone()
    }
    pub fn pending(&self) -> bool {
        !self.notes.lock().unwrap().is_empty()
    }
    // State changes are serialized under AppState.runtime, then runs.current.
    // Native input reads the atomic flags without taking either application lock.
    pub(crate) fn pause(&self, reason: Pause) -> bool {
        let bit = reason as u8;
        if self.pauses.fetch_or(bit, SeqCst) & bit != 0 {
            return false;
        }
        self.changed();
        true
    }

    pub(crate) fn unpause(&self, reason: Pause) -> bool {
        let bit = reason as u8;
        if self.pauses.fetch_and(!bit, SeqCst) & bit == 0 {
            return false;
        }
        self.changed();
        true
    }

    pub(crate) fn pause_reason(&self) -> Option<&'static str> {
        let flags = self.pauses.load(SeqCst);
        [
            (Pause::Mouse, "mouse"),
            (Pause::Manual, "manual"),
            (Pause::Voice, "voice"),
            (Pause::Typing, "typing"),
        ]
        .into_iter()
        .find_map(|(reason, name)| (flags & reason as u8 != 0).then_some(name))
    }

    pub(crate) fn paused(&self) -> bool {
        self.pauses.load(SeqCst) != 0
            || crate::win_native::mouse_pending(self.id)
            || crate::win_native::stop_pending()
    }

    pub(crate) fn mouse_settled(&self) {
        self.mouse_settled.notify_waiters();
    }

    pub(crate) async fn wait_for_resume(&self) -> bool {
        let mut waited = false;
        loop {
            let changed = self.revised.notified();
            let settled = self.mouse_settled.notified();
            if !self.paused() || self.cancel.load(SeqCst) {
                return waited;
            }
            waited = true;
            tokio::select! { _ = changed => (), _ = settled => () }
        }
    }

    pub(crate) fn resume_manual(&self) {
        self.unpause(Pause::Mouse);
        self.unpause(Pause::Manual);
    }

    pub(crate) fn steer_text(&self, note: String) {
        self.steer(note);
        self.speech.store(0, SeqCst);
        self.pauses.store(0, SeqCst);
        self.revised.notify_waiters();
    }

    pub(crate) fn start_speech(&self) -> u64 {
        let token = next_id();
        self.pause(Pause::Voice);
        self.speech.store(token, SeqCst);
        token
    }

    pub(crate) fn steer_voice(&self, token: u64, note: String) -> bool {
        if token == 0
            || self.cancel.load(SeqCst)
            || self
                .speech
                .compare_exchange(token, 0, SeqCst, SeqCst)
                .is_err()
        {
            return false;
        }
        self.steer(note);
        self.unpause(Pause::Manual);
        self.unpause(Pause::Voice);
        true
    }

    // Silence, a network error or an unrecognised correction must never
    // silently restart the old action. Leave a visible Resume control.
    pub(crate) fn finish_speech(&self) -> bool {
        if self.speech.swap(0, SeqCst) == 0 {
            return false;
        }
        self.pause(Pause::Manual);
        self.unpause(Pause::Voice);
        true
    }

    pub fn valid(&self, revision: u64) -> bool {
        !self.pending()
            && !self.cancel.load(SeqCst)
            && !self.paused()
            && self.revision.load(SeqCst) == revision
    }
}

#[derive(Default)]
pub struct Runs {
    pub current: Mutex<Option<Arc<Job>>>,
    lane: Arc<tokio::sync::Mutex<()>>,
}

// A cancelled async future must not detach an in-flight native key hold into the next task.
tokio::task_local! {static LEASE:Arc<OwnedMutexGuard<()>>;}
pub fn input_worker<F: FnOnce() -> Result<(), String> + Send + 'static>(
    f: F,
) -> tokio::task::JoinHandle<Result<(), String>> {
    let lease = LEASE.with(Arc::clone);
    tokio::task::spawn_blocking(move || {
        let _guard = lease;
        f()
    })
}

impl Runs {
    pub fn stop(&self) {
        if let Some(job) = self.current.lock().unwrap().take() {
            job.stop();
        }
    }
}

pub(crate) enum Source {
    Keyboard(Option<u64>),
    Voice {
        speech: Option<u64>,
        stopped: Arc<AtomicBool>,
    },
}

impl Source {
    fn route(self, job: Option<&Job>, task: &str) -> Result<(), String> {
        match (self, job) {
            (Self::Voice { stopped, .. }, _) if stopped.load(SeqCst) => {
                Err("语音会话已结束".into())
            }
            (Self::Voice { speech: None, .. } | Self::Keyboard(None), None) => Ok(()),
            (
                Self::Voice {
                    speech: Some(token),
                    ..
                },
                Some(job),
            ) if job.steer_voice(token, task.into()) => Ok(()),
            (Self::Keyboard(Some(id)), Some(job)) if job.id == id => {
                job.steer_text(task.into());
                Ok(())
            }
            _ => Err("原任务已结束或已改向，请核对后重新提交".into()),
        }
    }
}

/// Distinguishes genuinely completed tasks from unverified, stopped, interrupted,
/// or limit-exhausted terminations when logging `[job] id=... end ok=...`.
pub(crate) fn job_outcome_ok(result: &Result<String, String>) -> bool {
    let Ok(summary) = result else {
        return false;
    };
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return false;
    }
    ![
        "未核实",
        "已停止",
        "已中断",
        "已被用户中断",
        "已达最大操作步数",
        "已自动暂停",
        "已拦截",
        "未能推进",
        "无法确认",
        "未确认",
    ]
    .iter()
    .any(|marker| trimmed.contains(marker))
}

// Reserve synchronously. A correction can never start a second job or steer a replacement.
pub(crate) fn submit(
    app: AppHandle,
    task: String,
    source: Source,
) -> Result<impl std::future::Future<Output = Result<String, String>> + Send + 'static, String> {
    let reservation = {
        let state = app.state::<AppState>();
        let mut rt = state.runtime.lock().unwrap();
        let mut slot = state.runs.current.lock().unwrap();
        if rt.privacy_shield {
            return Err("请先关闭隐私遮蔽".into());
        }
        if crate::win_native::stop_pending() {
            return Err("正在紧急停止，请稍后重试".into());
        }
        source.route(slot.as_deref(), &task)?;
        state.clear_confirmation(&mut rt);
        if slot.is_some() {
            rt.status_message = format!("已收到中途纠偏：{task}");
            None
        } else {
            let job = Arc::new(Job::new());
            *slot = Some(job.clone());
            rt.active = true;
            rt.stop_generation = job.id;
            rt.current_task = Some(task.clone());
            rt.last_steps.clear();
            rt.status_message = format!("准备执行：{task}");
            Some(job)
        }
    };
    Ok(async move {
        let state = app.state::<AppState>();
        state.sync_runtime_and_ui(&app);
        let Some(job) = reservation else {
            return Ok("已将指令补充到当前任务".into());
        };
        let lease = Arc::new(state.runs.lane.clone().lock_owned().await);
        append_agent_log(&format!("[job] id={} begin", job.id));
        let result = crate::usage::task_scope(&app, job.id, &task, async {
            tokio::select! {
                biased;
                _=job.stopped.notified()=>Err("任务已中断".to_string()),
                result=LEASE.scope(lease,crate::agent::run_desktop_task(app.clone(),task.clone(),&job))=>result,
            }
        }).await;
        {
            let mut rt = state.runtime.lock().unwrap();
            let mut slot = state.runs.current.lock().unwrap();
            if !slot.as_ref().is_some_and(|active| active.id == job.id) {
                append_agent_log(&format!("[job] id={} discarded", job.id));
                return Err("任务已中断".into());
            }
            *slot = None;
            rt.active = false;
            rt.current_task = None;
            rt.pending_confirmation = None;
            state.confirm_tx.lock().unwrap().take();
            rt.status_message = match &result {
                Ok(summary) => summary.clone(),
                Err(e) => format!("执行失败：{e}"),
            };
        }
        append_agent_log(&format!(
            "[job] id={} end ok={}",
            job.id,
            job_outcome_ok(&result)
        ));
        state.sync_runtime_and_ui(&app);
        result
    })
}

pub struct Decision {
    navigation: Vec<(i32, i32)>,
    keep_navigation: AtomicBool,
    id: u64,
    task_id: u64,
    source: &'static str,
    revision: u64,
    window: (isize, String),
    bounds: Option<(i32, i32, i32, i32)>,
    started: std::time::Instant,
}

impl Decision {
    #[allow(dead_code)]
    pub fn begin(job: &Job, window: &(isize, String)) -> Self {
        Self::begin_with_source(
            job,
            window,
            crate::win_native::get_window_rect(window.0),
            "desktop",
        )
    }
    pub fn begin_for_source(job: &Job, window: &(isize, String), source: &'static str) -> Self {
        Self::begin_with_source(
            job,
            window,
            crate::win_native::get_window_rect(window.0),
            source,
        )
    }
    #[cfg(test)]
    pub(crate) fn begin_with(
        job: &Job,
        window: &(isize, String),
        bounds: Option<(i32, i32, i32, i32)>,
    ) -> Self {
        Self::begin_with_source(job, window, bounds, "eval")
    }
    pub(crate) fn begin_with_source(
        job: &Job,
        window: &(isize, String),
        bounds: Option<(i32, i32, i32, i32)>,
        source: &'static str,
    ) -> Self {
        Self {
            id: next_id(),
            task_id: job.id,
            source,
            navigation: Vec::new(),
            keep_navigation: AtomicBool::new(false),
            revision: job.revision.load(SeqCst),
            window: window.clone(),
            bounds,
            started: std::time::Instant::now(),
        }
    }
    pub fn request_id(&self) -> u64 {
        self.id
    }

    pub async fn while_current<F: std::future::Future>(
        &self,
        job: &Job,
        work: F,
    ) -> Option<F::Output> {
        if job.id != self.task_id {
            return None;
        }
        job.until_change(self.revision, work).await
    }

    // Do not drop an outstanding confirmation when the mouse is merely on its
    // way to the pill. A real pause revokes its sender under the runtime lock.
    pub(crate) async fn confirmation(
        &self,
        job: &Job,
        rx: tokio::sync::oneshot::Receiver<bool>,
    ) -> Option<bool> {
        let approved = rx.await.ok()?;
        if !approved {
            return Some(false);
        }
        job.wait_for_resume().await;
        self.valid_revision(job).then_some(true)
    }

    pub(crate) fn input_permit(&self, job: &Arc<Job>) -> InputPermit {
        debug_assert_eq!(self.task_id, job.id);
        InputPermit {
            job: job.clone(),
            revision: self.revision,
        }
    }

    pub fn valid_revision(&self, job: &Job) -> bool {
        self.task_id == job.id && job.valid(self.revision)
    }

    pub fn current(&self, job: &Job) -> bool {
        let fg = crate::selection::foreground();
        let rect = crate::win_native::get_window_rect(self.window.0);
        if let Some(field) = self.context_difference(job, &fg, rect) {
            self.trace(job, 0, &format!("context_difference={field}"));
            return false;
        }
        true
    }
    fn context_difference(
        &self,
        job: &Job,
        fg: &(isize, String),
        rect: Option<(i32, i32, i32, i32)>,
    ) -> Option<&'static str> {
        if self.task_id != job.id {
            Some("task")
        } else if job.cancel.load(SeqCst) {
            Some("cancelled")
        } else if job.paused() {
            Some("paused")
        } else if job.pending() {
            Some("steering")
        } else if job.revision.load(SeqCst) != self.revision {
            Some("revision")
        } else if fg.0 != self.window.0 {
            Some("hwnd")
        } else if fg.1 != self.window.1 {
            Some("title")
        } else if rect != self.bounds {
            Some("bounds")
        } else {
            None
        }
    }
    #[cfg(test)]
    pub(crate) fn current_with(
        &self,
        job: &Job,
        current_window: &(isize, String),
        current_bounds: Option<(i32, i32, i32, i32)>,
    ) -> bool {
        self.context_difference(job, current_window, current_bounds)
            .is_none()
    }
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_with(
        &self,
        job: &Job,
        current_window: &(isize, String),
        current_bounds: Option<(i32, i32, i32, i32)>,
        observed_frame_id: u64,
        observed_size: (u32, u32),
        observed_fp: &[u8],
        latest_sig: Option<(u64, u32, u32, &[u8])>,
        plan: &crate::agent::AgentActionPlan,
    ) -> Result<(), &'static str> {
        let latest_with_ts = latest_sig.map(|(id, w, h, fp)| (id, w, h, fp, 1000u64, 1000u64));
        self.validate_with_clock(
            job,
            current_window,
            current_bounds,
            observed_frame_id,
            1000,
            observed_size,
            observed_fp,
            latest_with_ts,
            1050,
            plan,
        )
    }
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_with_clock(
        &self,
        job: &Job,
        current_window: &(isize, String),
        current_bounds: Option<(i32, i32, i32, i32)>,
        observed_frame_id: u64,
        observed_captured_at_ms: u64,
        observed_size: (u32, u32),
        observed_fp: &[u8],
        latest_sig: Option<(u64, u32, u32, &[u8], u64, u64)>,
        now_ms: u64,
        plan: &crate::agent::AgentActionPlan,
    ) -> Result<(), &'static str> {
        if !self.current_with(job, current_window, current_bounds) {
            return Err("context_changed");
        }
        if matches!(
            plan.action.as_str(),
            "wait" | "open_app" | "open_launcher" | "inspect" | "done"
        ) {
            return Ok(());
        }
        let Some((id, w, h, fp, cap_ms, static_ms)) = latest_sig else {
            return Err("unconfirmed_screen");
        };
        if (w, h) != observed_size {
            return Err("resolution_changed");
        }
        if id < observed_frame_id
            || !crate::video_stream::signature_is_fresh(
                cap_ms,
                static_ms,
                observed_captured_at_ms,
                now_ms,
            )
        {
            return Err("stale_cache");
        }
        if id > observed_frame_id {
            if let Some(reason) =
                input_change(observed_fp, fp, plan.x.zip(plan.y), &self.navigation)
            {
                return Err(reason);
            }
        }
        if self.current_with(job, current_window, current_bounds) {
            Ok(())
        } else {
            Err("context_changed")
        }
    }
    pub fn trace(&self, job: &Job, frame: u64, event: &str) {
        append_agent_log(&format!(
            "[decision] task={} source={} request={} rev={} frame={} elapsed_ms={} {event}",
            job.id,
            self.source,
            self.id,
            self.revision,
            frame,
            self.started.elapsed().as_millis()
        ));
    }
    pub fn watch_navigation(&mut self, points: &[(i32, i32)]) {
        self.navigation = points.to_vec();
    }

    pub fn retain_navigation(&self, job: &Job) -> bool {
        self.keep_navigation.load(SeqCst) && self.current(job)
    }

    fn compare_scene(
        &self,
        old: &[u8],
        new: &[u8],
        target: Option<(f64, f64)>,
    ) -> Option<&'static str> {
        let reason = input_change(old, new, target, &self.navigation);
        self.keep_navigation.store(
            reason.is_none()
                && !self.navigation.is_empty()
                && navigation_stable(old, new, &self.navigation),
            SeqCst,
        );
        reason
    }

    // A cached stream frame may predate cursor movement. Re-read the desktop
    // immediately before dispatch when choosing from a detected navigation rail.
    pub fn validate_input(
        &self,
        job: &Job,
        cap: &crate::win_native::CaptureResult,
        plan: &crate::agent::AgentActionPlan,
    ) -> bool {
        if self.navigation.is_empty() {
            return self.validate(job, cap, plan);
        }
        self.current(job) && self.check_signature(job, cap, plan.x.zip(plan.y)) && self.current(job)
    }

    fn check_signature(
        &self,
        job: &Job,
        cap: &crate::win_native::CaptureResult,
        target: Option<(f64, f64)>,
    ) -> bool {
        let reason = match crate::win_native::capture_signature_for_monitor(cap.monitor_rect()) {
            Ok((mon, _)) if mon != cap.monitor_rect() => "resolution_changed",
            Ok((_, fp)) => match self.compare_scene(&cap.fingerprint, &fp, target) {
                Some(reason) => reason,
                None => return true,
            },
            Err(_) => "unconfirmed_screen",
        };
        self.trace(job, cap.frame_id, &format!("discard={reason}"));
        false
    }

    pub fn validate(
        &self,
        job: &Job,
        cap: &crate::win_native::CaptureResult,
        plan: &crate::agent::AgentActionPlan,
    ) -> bool {
        let target = plan.x.zip(plan.y);
        let reason = if !self.current(job) {
            Some("context_changed")
        } else if matches!(
            plan.action.as_str(),
            "wait" | "open_app" | "open_launcher" | "inspect" | "done"
        ) {
            None
        } else if let Some((id, mon, fp, cap_ms, static_ms)) =
            crate::video_stream::global_video_hub().fresh_signature()
        {
            if mon != cap.monitor_rect() {
                Some("resolution_changed")
            } else if id < cap.frame_id
                || !crate::video_stream::signature_is_fresh(
                    cap_ms,
                    static_ms,
                    cap.captured_at_ms,
                    now_ms(),
                )
            {
                return self.check_signature(job, cap, target) && self.current(job);
            } else if id > cap.frame_id {
                self.compare_scene(&cap.fingerprint, &fp, target)
            } else {
                None
            }
        } else {
            return self.check_signature(job, cap, target) && self.current(job);
        };
        if let Some(why) = reason {
            self.trace(job, cap.frame_id, &format!("discard={why}"));
            return false;
        }
        self.current(job)
    }
}

// A new frame alone is not an invalidation. Prefer large coherent changes near
// the target or centre over animation confined to other parts of the screen.
#[cfg(test)]
fn changed(old: &[u8], new: &[u8], target: Option<(f64, f64)>) -> bool {
    scene_change(old, new, target, &[]).is_some()
}

pub(crate) fn navigation_stable(old: &[u8], new: &[u8], points: &[(i32, i32)]) -> bool {
    old.len() == 2560
        && new.len() == 2560
        && points.iter().all(|&(x, y)| {
            if !(0..=1000).contains(&x) || !(0..=1000).contains(&y) {
                return false;
            }
            let (cx, cy) = ((x * 64 / 1000).min(63), (y * 40 / 1000).min(39));
            let mut changed = 0;
            for yy in (cy - 1).max(0)..=cy {
                for xx in (cx - 1).max(0)..=cx {
                    let i = (yy * 64 + xx) as usize;
                    if old[i].abs_diff(new[i]) > 46 {
                        changed += 1;
                    }
                }
            }
            changed < 2
        })
}

// Input freshness concerns the destination, not the application's business state.
// Completion verification still uses the full scene classifier.
pub(crate) fn input_change(
    old: &[u8],
    new: &[u8],
    target: Option<(f64, f64)>,
    navigation: &[(i32, i32)],
) -> Option<&'static str> {
    classify_change(old, new, target, navigation, false)
}

pub(crate) fn scene_change(
    old: &[u8],
    new: &[u8],
    target: Option<(f64, f64)>,
    navigation: &[(i32, i32)],
) -> Option<&'static str> {
    classify_change(old, new, target, navigation, true)
}

/// Equalizes only the 1-cell outer border ring (x ∈ {0,63} or y ∈ {0,39}) of a 64x40
/// luminance signature so the pulsing Overlay edge glow does not trigger false
/// `terminal_evidence_changed` discards when `excludeOverlayFromCapture == false`.
/// The interior 62x38 cells (all real popups, modals, controls, and rails) remain untouched.
pub(crate) fn mask_overlay_edge_rim(old: &[u8], new: &[u8]) -> Vec<u8> {
    if old.len() != 2560 || new.len() != 2560 {
        return new.to_vec();
    }
    let mut masked = new.to_vec();
    for y in 0..40usize {
        for x in 0..64usize {
            if x == 0 || x == 63 || y == 0 || y == 39 {
                let i = y * 64 + x;
                masked[i] = old[i];
            }
        }
    }
    masked
}

pub(crate) fn classify_change(
    old: &[u8],
    new: &[u8],
    target: Option<(f64, f64)>,
    navigation: &[(i32, i32)],
    check_center: bool,
) -> Option<&'static str> {
    if old.len() != 2560 || new.len() != 2560 {
        return Some("invalid_signature");
    }
    let region = |cx: i32, cy: i32, rx: i32, ry: i32| {
        let (mut changed, mut total) = (0, 0);
        for y in (cy - ry).max(0)..=(cy + ry).min(39) {
            for x in (cx - rx).max(0)..=(cx + rx).min(63) {
                let i = (64 * y + x) as usize;
                total += 1;
                if old[i].abs_diff(new[i]) > 46 {
                    changed += 1
                }
            }
        }
        changed * 100 >= total * 60
    };
    if let Some((x, y)) = target {
        if !(0.0..=1000.).contains(&x) || !(0.0..=1000.).contains(&y) {
            return Some("invalid_target");
        }
        if region((x * 0.064) as i32, (y * 0.04) as i32, 2, 2) {
            return Some("target_changed");
        }
    }
    if check_center && (region(32, 20, 7, 4) || region(32, 20, 3, 2)) {
        return Some("center_changed");
    }
    // One changing icon may just be a hover. Require two disjoint patches.
    let mut previous = Vec::new();
    for &(x, y) in navigation {
        if !(0..=1000).contains(&x) || !(0..=1000).contains(&y) {
            continue;
        }
        let (cx, cy) = ((x * 64 / 1000).min(63), (y * 40 / 1000).min(39));
        // Neighbouring icons may be only two fingerprint rows apart.
        let mut n = 0;
        let mut total = 0;
        for yy in (cy - 1).max(0)..=cy {
            for xx in (cx - 1).max(0)..=cx {
                let i = (yy * 64 + xx) as usize;
                total += 1;
                if old[i].abs_diff(new[i]) > 46 {
                    n += 1;
                }
            }
        }
        if n >= 2 && 5 * n >= 3 * total {
            if previous
                .iter()
                .any(|&(a, b): &(i32, i32)| (a - cx).abs() >= 2 || (b - cy).abs() >= 2)
            {
                return Some("navigation_changed");
            }
            previous.push((cx, cy));
        }
    }
    // Detect a compact rectangular UI overlay/toast/dialog near the target even when
    // ambient background animation occurs simultaneously, without hardcoding any corner.
    let compact_block = |x0: i32, y0: i32, x1: i32, y1: i32| -> bool {
        let (mut count, mut min_x, mut min_y, mut max_x, mut max_y) = (0i32, 64, 40, -1, -1);
        for y in y0.max(0)..=y1.min(39) {
            for x in x0.max(0)..=x1.min(63) {
                let i = (64 * y + x) as usize;
                if old[i].abs_diff(new[i]) > 46 {
                    count += 1;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if count < 48 || count > 420 || max_x < min_x || max_y < min_y {
            return false;
        }
        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        let bbox_area = bw * bh;
        // A target-local crop can turn a wide carousel into a seemingly compact
        // rectangle. Check whether its edges continue outside the crop. This only
        // affects the overlay classification; a changed input target still fails.
        let dirty = |x: i32, y: i32| {
            let index = (y * 64 + x) as usize;
            old[index].abs_diff(new[index]) > 46
        };
        if !check_center
            && ((min_x == x0
                && min_x > 0
                && (min_y..=max_y).filter(|&y| dirty(min_x - 1, y)).count() * 4 >= bh as usize * 3)
                || (max_x == x1
                    && max_x < 63
                    && (min_y..=max_y).filter(|&y| dirty(max_x + 1, y)).count() * 4
                        >= bh as usize * 3))
        {
            return false;
        }
        bw >= 6
            && bw <= 28
            && bh >= 5
            && bh <= 20
            && count * 100 >= bbox_area * 65
            && bw * 10 <= bh * 32
            && bh * 10 <= bw * 32
    };

    if let Some((x, y)) = target {
        let (tx, ty) = ((x * 0.064) as i32, (y * 0.04) as i32);
        if compact_block(tx - 10, ty - 12, tx + 10, ty + 12) {
            return Some("overlay_near_target");
        }
    }
    if compact_block(0, 0, 63, 39) {
        return Some("overlay_detected");
    }

    // Full-scene replacement threshold raised above typical wide background banners/carousels
    // (25%–38%) because target, center, navigation rail, and compact overlays are guarded above.
    (crate::win_native::frame_diff_ratio(old, new) > 0.45).then_some("scene_changed")
}

/// Returns true only when Tier-1 64x40 `scene_change` returned `None` yet subtle
/// sub-threshold deltas appeared near the target or navigation rail (e.g. a thin
/// 2–3px selection border change), signaling escalation to Tier-2 high-res local sampling.
#[cfg(test)]
pub(crate) fn scene_change_ambiguous(
    old: &[u8],
    new: &[u8],
    target: Option<(f64, f64)>,
    navigation: &[(i32, i32)],
) -> bool {
    if old.len() != 2560 || new.len() != 2560 {
        return false;
    }
    let has_subtle = |cx: i32, cy: i32, rx: i32, ry: i32| {
        let mut subtle = 0;
        for y in (cy - ry).max(0)..=(cy + ry).min(39) {
            for x in (cx - rx).max(0)..=(cx + rx).min(63) {
                let d = old[(64 * y + x) as usize].abs_diff(new[(64 * y + x) as usize]);
                if d >= 10 {
                    subtle += 1;
                }
            }
        }
        subtle >= 1
    };
    if let Some((x, y)) = target {
        if has_subtle((x * 0.064) as i32, (y * 0.04) as i32, 2, 2) {
            return true;
        }
    }
    navigation
        .iter()
        .any(|&(x, y)| has_subtle((x * 64 / 1000).min(63), (y * 40 / 1000).min(39), 1, 1))
}

#[cfg(test)]
#[path = "scene_replay.rs"]
mod scene_replay;

#[cfg(test)]
#[path = "race_tests.rs"]
mod race_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_freshness_and_navigation_identity_are_independent() {
        let job = Job::new();
        let win = (7, "launcher".to_string());
        let mut decision = Decision::begin_with(&job, &win, None);
        decision.watch_navigation(&[(142, 625), (142, 677)]);
        let old = vec![0; 2560];
        let mut live = old.clone();
        for y in 16..25 {
            live[y * 64 + 25..y * 64 + 40].fill(200);
        }
        assert_eq!(
            decision.compare_scene(&old, &live, Some((756., 706.))),
            Some("overlay_detected")
        );
        assert!(
            !decision.keep_navigation.load(SeqCst),
            "compact modal may obscure the target"
        );
        for y in 16..25 {
            live[y * 64 + 15..y * 64 + 52].fill(200);
        }
        assert_eq!(
            decision.compare_scene(&old, &live, Some((756., 706.))),
            None
        );
        assert!(decision.keep_navigation.load(SeqCst));
        live[25 * 64 + 8..25 * 64 + 10].fill(255);
        assert_eq!(
            decision.compare_scene(&old, &live, Some((756., 706.))),
            None
        );
        assert!(!decision.keep_navigation.load(SeqCst));
    }

    #[test]
    fn unrelated_motion_preserves_actions_but_moving_a_target_invalidates_old_coordinates() {
        let old = vec![32; 2560];
        let mut frame = old.clone();
        for y in 12..24 {
            frame[y * 64 + 9..y * 64 + 55].fill(220);
        }
        for point in [
            Some((115., 850.)),
            Some((745., 700.)),
            Some((912., 80.)),
            None,
        ] {
            assert_eq!(input_change(&old, &frame, point, &[]), None);
        }
        assert_eq!(
            input_change(&old, &frame, Some((510., 450.)), &[]),
            Some("target_changed")
        );
        assert_eq!(
            input_change(&old, &frame, Some((1001., 450.)), &[]),
            Some("invalid_target")
        );
        assert_eq!(
            scene_change(&old, &frame, None, &[]),
            Some("center_changed")
        );
    }

    #[test]
    fn slow_done_requires_valid_task_and_window_even_after_five_seconds() {
        let job = Job::new();
        let win = (7, "launcher".to_string());
        let bounds = Some((0, 0, 1280, 800));
        let decision = Decision::begin_with(&job, &win, bounds);
        let done = crate::agent::parse_actions_from_raw(r#"{"action":"done"}"#)
            .unwrap()
            .remove(0);
        let valid = || {
            decision.validate_with_clock(
                &job,
                &win,
                bounds,
                1,
                1000,
                (1280, 800),
                &[],
                None,
                6100,
                &done,
            )
        };
        assert!(valid().is_ok());
        assert_eq!(
            decision.context_difference(&job, &(7, "changed".into()), bounds),
            Some("title")
        );
        assert_eq!(
            decision.context_difference(&job, &(8, win.1.clone()), bounds),
            Some("hwnd")
        );
        assert_eq!(
            decision.context_difference(&job, &win, None),
            Some("bounds")
        );
        job.steer("改目标".into());
        assert_eq!(valid(), Err("context_changed"));
        assert_eq!(
            decision.context_difference(&job, &win, bounds),
            Some("steering")
        );
        job.take_notes();
        assert_eq!(
            decision.context_difference(&job, &win, bounds),
            Some("revision")
        );
        job.stop();
        assert_eq!(
            decision.context_difference(&job, &win, bounds),
            Some("cancelled")
        );
    }

    #[tokio::test]
    async fn steering_interrupts_inflight_work_before_completion() {
        let job = Job::new();
        let win = (7, "App".to_owned());
        let decision = Decision::begin_with(&job, &win, None);
        let pending = decision.while_current(&job, std::future::pending::<bool>());
        let steer = async {
            tokio::task::yield_now().await;
            job.steer("通过其他入口".into());
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_millis(200), async {
            tokio::join!(pending, steer)
        })
        .await
        .expect("correction should wake the pending review");
        assert!(result.is_none());
        job.take_notes();
        assert!(decision.while_current(&job, async { true }).await.is_none());
        assert_eq!(job.until_change(1, async { true }).await, Some(true));
    }

    #[tokio::test]
    async fn in_flight_approval_is_invalidated_even_after_immediate_resume() {
        let job = Job::new();
        let decision = Decision::begin_with(&job, &(1, "test".into()), None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let approval = decision.confirmation(&job, rx);
        let change = async {
            tokio::task::yield_now().await;
            job.pause(Pause::Mouse);
            tx.send(true).unwrap();
            tokio::task::yield_now().await;
            job.resume_manual();
        };
        let (answer, ()) = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            tokio::join!(approval, change)
        })
        .await
        .unwrap();
        assert_eq!(answer, None);
    }

    #[test]
    fn stopped_voice_and_stale_steering_cannot_start_or_modify_a_job() {
        let job = Job::new();
        let stopped = Arc::new(AtomicBool::new(false));
        let voice = |speech| Source::Voice {
            speech,
            stopped: stopped.clone(),
        };
        assert!(voice(None).route(None, "首次语音任务").is_ok());
        assert!(voice(None).route(Some(&job), "过期首轮").is_err());
        let speech = job.start_speech();
        assert!(voice(Some(speech)).route(None, "原任务已结束").is_err());
        assert!(voice(Some(speech))
            .route(Some(&Job::new()), "串任务")
            .is_err());
        assert!(Source::Keyboard(Some(job.id))
            .route(Some(&job), "改用键盘")
            .is_ok());
        assert!(voice(Some(speech)).route(Some(&job), "迟到的语音").is_err());
        let speech = job.start_speech();
        stopped.store(true, SeqCst);
        assert!(voice(Some(speech)).route(Some(&job), "旧会话").is_err());
        assert!(voice(None).route(None, "已停止").is_err());
        assert_eq!(job.take_notes(), ["改用键盘"]);
    }

    #[tokio::test]
    async fn confirmation_is_revoked_on_pause_and_an_old_approval_never_resumes_input() {
        let job = Job::new();
        let decision = Decision::begin_with(&job, &(1, "test".into()), None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(true).unwrap();
        job.pause(Pause::Mouse);
        job.resume_manual();
        assert_eq!(decision.confirmation(&job, rx).await, None);
        let decision = Decision::begin_with(&job, &(1, "test".into()), None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(tx);
        assert_eq!(decision.confirmation(&job, rx).await, None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(false).unwrap();
        assert_eq!(decision.confirmation(&job, rx).await, Some(false));
    }

    #[test]
    fn restart_never_revives_cancelled_owner() {
        let runs = Runs::default();
        let a = Arc::new(Job::new());
        *runs.current.lock().unwrap() = Some(a.clone());
        runs.stop();
        let b = Arc::new(Job::new());
        *runs.current.lock().unwrap() = Some(b.clone());
        assert!(!a.valid(0));
        assert_ne!(a.id, b.id);
        assert!(b.valid(0));
    }
    #[test]
    fn consumed_correction_still_invalidates_response() {
        let job = Job::new();
        job.steer("改选另一个项目".into());
        assert_eq!(job.take_notes().len(), 1);
        assert_eq!(job.prior_notes(), vec!["改选另一个项目"]);
        assert!(!job.valid(0));
        assert!(job.valid(1));
        job.changed();
        assert!(!job.valid(1));
    }
    #[test]
    fn replay_scene_changes() {
        let base = vec![30; 2560];
        let mut new = base.clone();
        let target = Some((750., 750.));
        assert!(!changed(&base, &new, target));
        new[..320].fill(220);
        assert!(!changed(&base, &new, target));
        for y in 28..=32 {
            new[y * 64 + 46..y * 64 + 51].fill(180);
        }
        assert!(changed(&base, &new, target));
        new.fill(30);
        for y in 16..=24 {
            new[y * 64 + 25..y * 64 + 40].fill(190);
        }
        assert!(changed(&base, &new, target));
        assert!(changed(&base, &[], target));
    }
    #[tokio::test]
    async fn worker_holds_lane_after_parent_is_cancelled() {
        let runs = Runs::default();
        let lease = Arc::new(runs.lane.clone().lock_owned().await);
        let (release, wait) = std::sync::mpsc::channel();
        let worker = LEASE
            .scope(lease, async {
                input_worker(move || {
                    wait.recv_timeout(std::time::Duration::from_secs(3))
                        .unwrap();
                    Ok(())
                })
            })
            .await;
        assert!(runs.lane.try_lock().is_err());
        release.send(()).unwrap();
        worker.await.unwrap().unwrap();
        assert!(runs.lane.try_lock().is_ok());
    }
    #[tokio::test]
    async fn cancel_before_poll_is_not_lost() {
        let job = Job::new();
        job.stop();
        tokio::time::timeout(std::time::Duration::from_millis(50), job.stopped.notified())
            .await
            .unwrap();
    }
    #[test]
    fn job_outcome_marks_unverified_aborted_and_exhausted_runs_not_ok() {
        assert!(job_outcome_ok(&Ok("已打开页面并确认额度为 120 元".into())));
        assert!(job_outcome_ok(&Ok("已在屏幕高亮目标：设置按钮".into())));
        assert!(!job_outcome_ok(&Err("网络错误".into())));
        assert!(!job_outcome_ok(&Ok("".into())));
        for non_ok in [
            "完成情况未核实，已停止：视觉复核不可用",
            "未确认启动窗口，已停止重复操作",
            "任务已被用户中断",
            "已达最大操作步数",
            "已连续等待加载超过 2 分钟仍未进入下一步，已自动暂停",
            "隐私保护已停止操作：当前窗口命中黑名单「1Password」",
            "多次尝试未能推进，已停止。请补充入口或当前界面信息。",
        ] {
            assert!(
                !job_outcome_ok(&Ok(non_ok.into())),
                "expected ok=false for: {non_ok}"
            );
        }
    }
}
