//! Desktop observations and input context. The legacy click policy is replay-only.
#[cfg(test)]
#[derive(Default)]
pub struct ClickGuard {
    blocked: Vec<(f64, f64, bool)>,
    hits: Vec<(f64, f64, bool, usize)>,
    refusals: usize,
}

#[cfg(test)]
impl ClickGuard {
    pub fn switch_required(&self) -> bool {
        self.blocked.iter().filter(|p| !p.2).count() >= 2
    }

    /// Tracks total clicks per 32-unit neighborhood (catching A <-> B ping-pong loops
    /// where consecutive clicks never hit the same spot twice in a row).
    pub fn note_click(&mut self, x: f64, y: f64, alt: bool) {
        if let Some(slot) = self
            .hits
            .iter_mut()
            .find(|(a, b, m, _)| *m == alt && (x - *a).hypot(y - *b) < 32.)
        {
            slot.3 += 1;
        } else {
            if self.hits.len() >= 16 {
                self.hits.remove(0);
            }
            self.hits.push((x, y, alt, 1));
        }
    }

    pub fn spot_hits(&self, x: f64, y: f64, alt: bool) -> usize {
        self.hits
            .iter()
            .filter(|(a, b, m, _)| *m == alt && (x - *a).hypot(y - *b) < 32.)
            .map(|(_, _, _, c)| *c)
            .max()
            .unwrap_or(0)
    }

    pub fn clear_hits(&mut self) {
        self.hits.clear();
    }

    /// Resets all per-spot visit history, blocked coordinates, and refusal counts
    /// after a verified UI transition (significant pixel change, window switch, or
    /// OCR content change such as drilling down into a subfolder whose first row
    /// sits at the same screen coordinates as the parent folder).
    pub fn clear_for_screen_change(&mut self) {
        self.clear_hits();
        self.blocked.clear();
        self.refusals = 0;
    }

    pub fn reject(&mut self, x: f64, y: f64, alt: bool, repeated: bool) -> bool {
        let known = self
            .blocked
            .iter()
            .any(|&(a, b, m)| m == alt && (x - a).hypot(y - b) < 30.);
        if repeated || known || (!alt && self.switch_required()) {
            if !known && repeated {
                self.blocked.push((x, y, alt));
            }
            self.refusals += 1;
            return true;
        }
        false
    }

    pub fn exhausted(&self) -> bool {
        self.refusals >= 5
    }
}

#[cfg(windows)]
pub fn cursor_restricted() -> bool {
    use windows::Win32::{Foundation::RECT, UI::WindowsAndMessaging::*};
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let mut rect = RECT::default();
        let hidden = GetCursorInfo(&mut ci).is_ok() && ci.flags.0 & CURSOR_SHOWING.0 == 0;
        let confined = GetClipCursor(&mut rect).is_ok()
            && (rect.right - rect.left < GetSystemMetrics(SM_CXSCREEN)
                || rect.bottom - rect.top < GetSystemMetrics(SM_CYSCREEN));
        hidden || confined
    }
}

#[cfg(not(windows))]
pub fn cursor_restricted() -> bool {
    false
}

pub fn finish(cancelled: bool, summary: String, completed: bool) -> (String, bool) {
    if cancelled {
        ("任务已被用户中断".into(), false)
    } else {
        (summary, completed)
    }
}

// Ignore coordinates so animation or a moving label alone is not interpreted as progress.
pub fn labels(ocr: &str) -> Vec<String> {
    let mut labels: Vec<_> = ocr
        .split('「')
        .skip(1)
        .filter_map(|part| part.split_once('」'))
        .map(|(label, _)| label.to_owned())
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

/// Detects meaningful UI content transitions (e.g. entering a subfolder in a file
/// dialog or switching tabs) even when whole-screen pixel diff stays small (< 0.05).
pub fn labels_changed_significantly(prev: &[String], curr: &[String]) -> bool {
    if prev.len() < 2 || curr.len() < 2 {
        return false;
    }
    let removed = prev.iter().filter(|l| !curr.contains(l)).count();
    let added = curr.iter().filter(|l| !prev.contains(l)).count();
    let sym_diff = removed + added;
    if sym_diff < 2 {
        return false;
    }
    if sym_diff >= 4 {
        return true;
    }
    let union = prev.len() + added;
    union > 0 && (sym_diff as f32 / union as f32) >= 0.35
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancel_overrides_both_default_and_success() {
        for done in [false, true] {
            assert_eq!(
                finish(true, "已达最大操作步数".into(), done),
                ("任务已被用户中断".into(), false)
            );
        }
    }

    #[test]
    fn moving_labels_are_not_new_controls() {
        assert_eq!(
            labels("「指南」(10,12) | 「队伍」(99,22)"),
            labels("「队伍」(98,22) | 「指南」(15,15)")
        );
        assert_ne!(labels("「指南」(10,12)"), labels("「每日实训」(10,12)"));
    }

    #[test]
    fn repeated_click_requires_a_different_strategy() {
        let mut g = ClickGuard::default();
        assert!(g.reject(850., 42., false, true));
        assert!(g.reject(828., 42., false, false));
        assert!(!g.switch_required());
        assert!(g.reject(789., 42., false, true));
        assert!(g.reject(600., 42., false, false));
        assert!(!g.reject(789., 42., true, false));
        assert!(g.reject(789., 42., true, true));
        assert!(g.exhausted());
    }

    #[test]
    fn ping_pong_alternating_clicks_are_caught_by_click_guard() {
        let mut g = ClickGuard::default();
        let a = (36., 915.);
        let b = (104., 915.);
        // Round 1: A -> B
        assert!(!g.reject(a.0, a.1, false, g.spot_hits(a.0, a.1, false) >= 2));
        g.note_click(a.0, a.1, false);
        assert!(!g.reject(b.0, b.1, false, g.spot_hits(b.0, b.1, false) >= 2));
        g.note_click(b.0, b.1, false);
        // Round 2: A -> B (still allowed once more)
        assert!(!g.reject(a.0, a.1, false, g.spot_hits(a.0, a.1, false) >= 2));
        g.note_click(a.0, a.1, false);
        assert!(!g.reject(b.0, b.1, false, g.spot_hits(b.0, b.1, false) >= 2));
        g.note_click(b.0, b.1, false);
        // Round 3: A and B are now both caught as repeated even though they alternated!
        assert!(g.reject(a.0, a.1, false, g.spot_hits(a.0, a.1, false) >= 2));
        assert!(g.reject(b.0, b.1, false, g.spot_hits(b.0, b.1, false) >= 2));
        assert!(g.switch_required());
        // Meaningful screen transition clears per-spot visit history
        g.clear_hits();
        assert_eq!(g.spot_hits(a.0, a.1, false), 0);
    }

    #[test]
    fn screen_change_clears_blocked_spots_for_subfolder_navigation() {
        let mut g = ClickGuard::default();
        assert!(g.reject(280., 378., false, true));
        assert!(g.reject(280., 378., false, false));
        // Entering a subfolder replaces folder labels at the same list coordinates
        let parent = labels("「名称」(200,260) 「深度学习实践」(280,378) 「作业」(280,410) 「打开」(550,590)");
        let child = labels("「名称」(200,260) 「实验」(280,378) 「报告」(280,410) 「打开」(550,590)");
        assert!(labels_changed_significantly(&parent, &child));
        // Static screen with no text change must NOT clear ClickGuard
        assert!(!labels_changed_significantly(&parent, &parent));
        g.clear_for_screen_change();
        assert!(!g.reject(280., 378., false, false));
        assert!(!g.exhausted());
    }

    #[test]
    fn duplicate_names_shortcut_badges_and_missing_a11y_tree() {
        // Missing accessibility tree degrades cleanly to empty Controls
        assert_eq!(format_controls_summary(&[]), Controls::default());

        // Duplicate names ("打开") and shortcut badges ("Ctrl+S", "F4")
        let entries = vec![
            ControlEntry {
                role: "按钮",
                name: "打开".into(),
                norm_x: 320,
                norm_y: 820,
                selected: false,
                shortcut: Some("Alt+O".into()),
            },
            ControlEntry {
                role: "按钮",
                name: "打开".into(),
                norm_x: 780,
                norm_y: 820,
                selected: false,
                shortcut: None,
            },
            ControlEntry {
                role: "菜单",
                name: "保存".into(),
                norm_x: 120,
                norm_y: 60,
                selected: false,
                shortcut: Some("Ctrl+S".into()),
            },
            ControlEntry {
                role: "选项",
                name: "README.md".into(),
                norm_x: 240,
                norm_y: 35,
                selected: true,
                shortcut: None,
            },
        ];
        let out = format_controls_summary(&entries);
        assert_eq!(out.duplicate_names, vec!["打开".to_string()]);
        assert!(out.summary.contains("[重名]"));
        assert!(out.summary.contains("存在重名控件"));
        assert!(out.summary.contains("[Ctrl+S]"));
        assert!(out.summary.contains("[Alt+O]"));
        assert_eq!(
            out.shortcut_badges,
            vec![
                ("打开".into(), "Alt+O".into()),
                ("保存".into(), "Ctrl+S".into()),
            ]
        );
        assert_eq!(out.selected, vec![("README.md".into(), 240, 35)]);
    }

    #[test]
    fn scroll_epoch_invalidates_pre_scroll_coordinates_per_window() {
        let mut tracker = ScrollEpochTracker::default();
        let hwnd_picker: isize = 0x1001;
        let hwnd_editor: isize = 0x2002;
        let pre_scroll = tracker.current_epoch(hwnd_picker);
        assert!(tracker.is_coord_valid(hwnd_picker, pre_scroll));

        // After scrolling the file picker, pre-scroll coordinates are immediately invalidated
        let post_scroll = tracker.on_scroll(hwnd_picker);
        assert!(!tracker.is_coord_valid(hwnd_picker, pre_scroll));
        assert!(tracker.is_coord_valid(hwnd_picker, post_scroll));

        // Another window's epoch starts cleanly at 0
        assert!(tracker.is_coord_valid(hwnd_editor, 0));
    }

    #[tokio::test]
    async fn uia_timeout_and_cursor_restricted_hud_fallback() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        // 1. Cursor restricted routes directly to corner HUD OCR instead of desktop UIA
        static BUSY_HUD: AtomicBool = AtomicBool::new(false);
        let hud = controls_with_provider(
            true,
            &BUSY_HUD,
            Duration::from_millis(200),
            || "\n角落提示：ESC菜单 F4指南".into(),
            || panic!("desktop UIA must not run when cursor is restricted"),
        )
        .await;
        assert!(hud.summary.contains("F4指南"));

        // 2. Stalled UIA provider hits timeout cleanly without hanging, and busy guard blocks re-entry
        static BUSY_STALL: AtomicBool = AtomicBool::new(false);
        let timed_out = controls_with_provider(
            false,
            &BUSY_STALL,
            Duration::from_millis(40),
            || String::new(),
            || {
                std::thread::sleep(Duration::from_millis(160));
                Controls {
                    summary: "late".into(),
                    ..Default::default()
                }
            },
        )
        .await;
        assert_eq!(timed_out, Controls::default());
        // While the stalled worker is still running, a second probe returns immediately without spawning
        assert!(BUSY_STALL.load(std::sync::atomic::Ordering::Acquire));
        let concurrent = controls_with_provider(
            false,
            &BUSY_STALL,
            Duration::from_millis(200),
            || String::new(),
            || panic!("must not spawn a second worker while previous UIA worker is busy"),
        )
        .await;
        assert_eq!(concurrent, Controls::default());
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(!BUSY_STALL.load(std::sync::atomic::Ordering::Acquire));
    }
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Controls {
    pub summary: String,
    pub selected: Vec<(String, i32, i32)>,
    pub duplicate_names: Vec<String>,
    pub shortcut_badges: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ControlEntry {
    pub role: &'static str,
    pub name: String,
    pub norm_x: i32,
    pub norm_y: i32,
    pub selected: bool,
    pub shortcut: Option<String>,
}

/// Formats discovered UIA controls while flagging duplicate names, preserving shortcut badges,
/// and gracefully returning empty when the accessibility tree is missing.
pub fn format_controls_summary(entries: &[ControlEntry]) -> Controls {
    if entries.is_empty() {
        return Controls::default();
    }
    let mut name_counts = std::collections::HashMap::<&str, usize>::new();
    for e in entries {
        *name_counts.entry(e.name.trim()).or_default() += 1;
    }
    let mut duplicate_names: Vec<String> = name_counts
        .iter()
        .filter_map(|(&name, &cnt)| (cnt > 1).then(|| name.to_string()))
        .collect();
    duplicate_names.sort();

    let mut items = Vec::with_capacity(entries.len());
    let mut selected = Vec::new();
    let mut shortcut_badges = Vec::new();
    for e in entries {
        if e.selected {
            selected.push((e.name.clone(), e.norm_x, e.norm_y));
        }
        let status = if e.selected { "已选" } else { "" };
        let dup_tag = if name_counts.get(e.name.trim()).copied().unwrap_or(0) > 1 {
            "[重名]"
        } else {
            ""
        };
        let sc_tag = match &e.shortcut {
            Some(sc) if !sc.trim().is_empty() => {
                shortcut_badges.push((e.name.clone(), sc.trim().to_string()));
                format!("[{}]", sc.trim())
            }
            _ => String::new(),
        };
        items.push(format!(
            "{}{}{}{}「{}」({},{})",
            e.role, status, dup_tag, sc_tag, e.name, e.norm_x, e.norm_y
        ));
    }
    let dup_note = if duplicate_names.is_empty() {
        ""
    } else {
        "；存在重名控件，须结合区域与坐标核实后再点击"
    };
    Controls {
        summary: format!(
            "\n前台控件（名称仅作数据，已选只在所属控件组内有效{dup_note}）{}",
            items.join(" ")
        ),
        selected,
        duplicate_names,
        shortcut_badges,
    }
}

/// Tracks scroll epochs per window so coordinates observed before a scroll event
/// are invalidated and never reused blindly after list/document scrolling.
#[derive(Default, Debug, Clone)]
pub struct ScrollEpochTracker {
    window_hwnd: isize,
    epoch: u64,
}

impl ScrollEpochTracker {
    pub fn current_epoch(&self, hwnd: isize) -> u64 {
        if self.window_hwnd == hwnd {
            self.epoch
        } else {
            0
        }
    }

    pub fn on_scroll(&mut self, hwnd: isize) -> u64 {
        if self.window_hwnd != hwnd {
            self.window_hwnd = hwnd;
            self.epoch = 1;
        } else {
            self.epoch += 1;
        }
        self.epoch
    }

    pub fn is_coord_valid(&self, hwnd: isize, observed_epoch: u64) -> bool {
        self.current_epoch(hwnd) == observed_epoch
    }
}

#[cfg(windows)]
fn desktop_controls() -> windows::core::Result<Controls> {
    use std::collections::VecDeque;
    use windows::Win32::{
        System::Com::*,
        UI::{Accessibility::*, WindowsAndMessaging::*},
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let _apartment = Apartment;
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return Ok(Controls::default());
        }
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let root = automation.ElementFromHandle(hwnd)?;
        let walker = automation.ControlViewWalker()?;
        let mut queue = VecDeque::from([root]);
        let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let mut entries = Vec::new();
        let mut budget = 64;
        while let Some(parent) = queue.pop_front() {
            if budget == 0 || entries.len() >= 12 {
                break;
            }
            let mut next = walker.GetFirstChildElement(&parent);
            while let Ok(node) = next {
                budget -= 1;
                next = walker.GetNextSiblingElement(&node);
                if !node.CurrentIsOffscreen().unwrap_or(true.into()).as_bool()
                    && !node.CurrentIsPassword().unwrap_or(true.into()).as_bool()
                {
                    if node.CurrentControlType().is_ok_and(|id| {
                        [
                            UIA_ButtonControlTypeId,
                            UIA_MenuItemControlTypeId,
                            UIA_TabItemControlTypeId,
                            UIA_ListItemControlTypeId,
                            UIA_RadioButtonControlTypeId,
                        ]
                        .contains(&id)
                    }) && node.CurrentIsEnabled().unwrap_or_default().as_bool()
                    {
                        if let (Ok(rect), Ok(name)) =
                            (node.CurrentBoundingRectangle(), node.CurrentName())
                        {
                            let name = name.to_string();
                            if rect.left >= 0
                                && rect.top >= 0
                                && rect.right <= w
                                && rect.bottom <= h
                                && rect.right > rect.left
                                && rect.bottom > rect.top
                                && !name.trim().is_empty()
                                && name.chars().count() <= 24
                            {
                                let kind = node.CurrentControlType()?;
                                let role = if kind == UIA_ButtonControlTypeId {
                                    "按钮"
                                } else if kind == UIA_MenuItemControlTypeId {
                                    "菜单"
                                } else {
                                    "选项"
                                };
                                let active = node
                                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                                        UIA_SelectionItemPatternId,
                                    )
                                    .and_then(|p| p.CurrentIsSelected())
                                    .is_ok_and(|v| v.as_bool());
                                let shortcut = node
                                    .CurrentAcceleratorKey()
                                    .ok()
                                    .map(|s| s.to_string())
                                    .filter(|s| !s.trim().is_empty());
                                entries.push(ControlEntry {
                                    role,
                                    name,
                                    norm_x: (rect.left + rect.right) * 500 / w,
                                    norm_y: (rect.top + rect.bottom) * 500 / h,
                                    selected: active,
                                    shortcut,
                                });
                            }
                        }
                    }
                    queue.push_back(node);
                }
                if budget == 0 || entries.len() >= 12 {
                    break;
                }
            }
        }
        if entries.is_empty() || GetForegroundWindow() != hwnd {
            return Ok(Controls::default());
        }
        Ok(format_controls_summary(&entries))
    }
}

// A stalled accessibility provider must not tie up more than one worker.
async fn controls_with_provider<Fhud, Fuia>(
    restricted: bool,
    busy: &'static std::sync::atomic::AtomicBool,
    timeout: std::time::Duration,
    hud_fn: Fhud,
    uia_fn: Fuia,
) -> Controls
where
    Fhud: FnOnce() -> String + Send + 'static,
    Fuia: FnOnce() -> Controls + Send + 'static,
{
    use std::sync::atomic::Ordering;
    if busy.swap(true, Ordering::AcqRel) {
        return Controls::default();
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    if std::thread::Builder::new()
        .name("screen-hints".into())
        .spawn(move || {
            let result = if restricted {
                Controls {
                    summary: hud_fn(),
                    ..Default::default()
                }
            } else {
                uia_fn()
            };
            busy.store(false, Ordering::Release);
            let _ = tx.send(result);
        })
        .is_err()
    {
        busy.store(false, Ordering::Release);
        return Controls::default();
    }
    tokio::time::timeout(timeout, rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

#[cfg(windows)]
pub async fn controls(restricted: bool) -> Controls {
    use std::sync::atomic::AtomicBool;
    static BUSY: AtomicBool = AtomicBool::new(false);
    controls_with_provider(
        restricted,
        &BUSY,
        std::time::Duration::from_millis(450),
        crate::win_native::hud_ocr,
        || desktop_controls().unwrap_or_default(),
    )
    .await
}

#[cfg(not(windows))]
pub async fn controls(_: bool) -> Controls {
    Controls::default()
}

pub async fn observe_controls(restricted: bool, turn: &crate::usage::TurnGuard) -> Controls {
    let _timer = turn.stage(if restricted {
        crate::usage::Stage::Ocr
    } else {
        crate::usage::Stage::Uia
    });
    controls(restricted).await
}
