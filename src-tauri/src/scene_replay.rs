use super::{scene_change, scene_change_ambiguous};
use crate::observation::{
    local_highres_border_diff, AnimationThrottle, PriorityEvent, ThrottleDecision,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use std::time::Instant;

fn paint(frame: &mut [u8], (x, y, w, h): (usize, usize, usize, usize)) {
    for row in y..y + h {
        frame[row * 64 + x..row * 64 + x + w].fill(224);
    }
}

fn percentile_us(samples: &mut [u128], p: f64) -> u128 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = (((samples.len() as f64) * p).ceil() as usize)
        .saturating_sub(1)
        .min(samples.len() - 1);
    samples[idx]
}

#[test]
fn fixed_transitions() {
    // Same annotated transitions as the offline package. A miss remains visible
    // in the confusion matrix even when the regression test passes.
    let cases: [(&str, bool, &[(usize, usize, usize, usize)]); 10] = [
        ("idle", false, &[]),
        ("sidebar-switch", true, &[(0, 24, 4, 4), (0, 30, 4, 4)]),
        ("middle-dialog", true, &[(24, 15, 17, 11)]),
        ("small-dialog", true, &[(28, 18, 8, 5)]),
        ("target-disabled", true, &[(50, 32, 6, 5)]),
        ("background-animation", false, &[(7, 0, 57, 14)]),
        ("scene-replaced", true, &[(0, 0, 64, 40)]),
        ("hover-highlight", false, &[(1, 25, 2, 2)]),
        ("sidebar-elsewhere", false, &[(0, 5, 4, 4)]),
        ("corner-overlay", true, &[(46, 22, 13, 8)]),
    ];
    let old = vec![32; 2560];
    let mut counts = [0; 4];
    for (id, label, boxes) in cases {
        let mut new = old.clone();
        for &rect in boxes {
            paint(&mut new, rect);
        }
        let reason = scene_change(&old, &new, Some((812.5, 850.)), &[(32, 650), (32, 800)]);
        let observed = reason.is_some();
        counts[match (label, observed) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        }] += 1;
        println!("{id} expected={label} reason={reason:?}");
        if matches!(id, "sidebar-switch" | "small-dialog" | "corner-overlay") {
            assert!(observed, "{id} must be detected");
        }
        if matches!(
            id,
            "hover-highlight" | "idle" | "sidebar-elsewhere" | "background-animation"
        ) {
            assert!(!observed, "{id} must not false-trigger");
        }
    }
    println!("TP FN FP TN = {:?}", counts);
    assert!(counts[1] <= 1 && counts[2] <= 1);
    assert_eq!(counts, [6, 0, 0, 4]);
}

#[test]
fn round13_expanded_multi_app_two_dpi_and_tiered_timing() {
    let old = vec![32u8; 2560];
    // Expanded holdout/dev scenes: non-launcher apps (File Explorer, Code Editor, Browser),
    // no-sidebar layouts, multi-quadrant overlays, background carousel, and click-point popup.
    let expanded: [(
        &str,
        &str,
        u32,
        bool,
        Option<(f64, f64)>,
        &[(i32, i32)],
        &[(usize, usize, usize, usize)],
    ); 9] = [
        // 1. Launcher holdout: background hero carousel (36% panoramic strip) -> ignore
        (
            "launcher-bg-carousel-144dpi",
            "launcher",
            144,
            false,
            Some((812.5, 850.)),
            &[(170, 405), (170, 528)],
            &[(14, 2, 48, 16)],
        ),
        // 2. Launcher holdout: single icon hover highlight -> ignore
        (
            "launcher-single-hover-144dpi",
            "launcher",
            144,
            false,
            Some((812.5, 850.)),
            &[(170, 405), (170, 528)],
            &[(10, 20, 2, 2)],
        ),
        // 3. Non-launcher (Code Editor, no sidebar, 96 DPI): top-right notification toast -> detect
        (
            "editor-top-right-toast-96dpi",
            "editor_no_sidebar",
            96,
            true,
            Some((300., 600.)),
            &[],
            &[(48, 2, 14, 7)],
        ),
        // 4. Non-launcher (File Explorer, no sidebar, 144 DPI): bottom-left Run dialog -> detect
        (
            "explorer-bottom-left-dialog-144dpi",
            "explorer_no_sidebar",
            144,
            true,
            Some((500., 400.)),
            &[],
            &[(0, 29, 16, 9)],
        ),
        // 5. Non-launcher (Browser, no sidebar, 96 DPI): popup directly covering click point -> detect
        (
            "browser-popup-over-target-96dpi",
            "browser_no_sidebar",
            96,
            true,
            Some((650., 220.)),
            &[],
            &[(38, 6, 12, 7)],
        ),
        // 6. Non-launcher (Browser, no sidebar, 144 DPI): ambient top promo banner -> ignore
        (
            "browser-ambient-banner-144dpi",
            "browser_no_sidebar",
            144,
            false,
            Some((500., 820.)),
            &[],
            &[(4, 0, 56, 12)],
        ),
        // 7. Non-launcher (Editor, no sidebar, 96 DPI): static idle frame -> ignore
        (
            "editor-idle-96dpi",
            "editor_no_sidebar",
            96,
            false,
            Some((420., 500.)),
            &[],
            &[],
        ),
        // 8. Combined: background carousel + corner overlay near target -> MUST STILL DETECT!
        (
            "launcher-carousel-plus-target-overlay-144dpi",
            "launcher",
            144,
            true,
            Some((812.5, 850.)),
            &[(170, 405), (170, 528)],
            &[(10, 0, 50, 12), (46, 22, 13, 8)],
        ),
        // 9. Non-launcher (File Explorer, 96 DPI): modal dialog in center -> detect
        (
            "explorer-center-modal-96dpi",
            "explorer_no_sidebar",
            96,
            true,
            Some((200., 200.)),
            &[],
            &[(22, 14, 18, 12)],
        ),
    ];

    let mut counts = [0usize; 4];
    let mut tier1_us = Vec::new();
    for (id, app, dpi, expected, target, nav, boxes) in expanded {
        let mut new = old.clone();
        for &rect in boxes {
            paint(&mut new, rect);
        }
        let mut reason = None;
        for _ in 0..25 {
            let t0 = Instant::now();
            reason = scene_change(&old, &new, target, nav);
            tier1_us.push(t0.elapsed().as_micros());
        }
        let observed = reason.is_some();
        counts[match (expected, observed) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        }] += 1;
        println!(
            "expanded:{id} app={app} dpi={dpi} expected={expected} reason={reason:?}"
        );
        assert_eq!(
            observed, expected,
            "Expanded case {id} mismatch (reason={reason:?})"
        );
    }

    // Tier-2 high-res thin single-edge selection border test across 2 DPI tiers:
    // 1920x1080 @ 96 DPI (scale=1) and 2560x1600 @ 144 DPI (scale=1.5)
    let mut tier2_us = Vec::new();
    for (w, h, dpi, bar_w, bar_h) in [(1920u32, 1080u32, 96u32, 3u32, 30u32), (2560, 1600, 144, 4, 44)] {
        let before = vec![24u8; (w * h * 3) as usize];
        let mut after = before.clone();
        // Paint ONLY a thin vertical white selection pill (3-4px wide) beside icon at norm (170, 528)
        let bx = (w * 162 / 1000).min(w - bar_w);
        let by = (h * 515 / 1000).min(h - bar_h);
        for y in by..by + bar_h {
            for x in bx..bx + bar_w {
                let i = ((y * w + x) * 3) as usize;
                after[i] = 255;
                after[i + 1] = 255;
                after[i + 2] = 255;
            }
        }
        // Subtle 64x40 delta triggers ambiguity gate -> escalates ONLY then to Tier-2
        let mut fp_after = old.clone();
        fp_after[21 * 64 + 10] = 48; // +16 sub-threshold delta
        assert_eq!(scene_change(&old, &fp_after, None, &[(170, 528)]), None);
        assert!(scene_change_ambiguous(&old, &fp_after, None, &[(170, 528)]));

        let t0 = Instant::now();
        let diff = local_highres_border_diff(&before, &after, w, h, &[(170.0, 528.0)], 40);
        tier2_us.push(t0.elapsed().as_micros());
        assert!(
            diff.detected_thin_border_change,
            "Tier-2 must detect thin selection border at {w}x{h} ({dpi} DPI)"
        );

        // Unchanged static patch must NOT trigger Tier-2
        let static_diff = local_highres_border_diff(&before, &before, w, h, &[(170.0, 528.0)], 40);
        assert!(!static_diff.detected_thin_border_change);
    }

    // Tier-3 animation throttle: continuous animation enforces max wait + forced recheck,
    // while WindowSwitch / UserSteer / EmergencyStop ALWAYS bypass throttle (0ms).
    let mut throttle = AnimationThrottle::default();
    assert_eq!(
        throttle.evaluate(0, PriorityEvent::NormalFrame, true, false),
        ThrottleDecision::WaitShortConfirm
    );
    assert_eq!(
        throttle.evaluate(1200, PriorityEvent::NormalFrame, true, false),
        ThrottleDecision::WaitShortConfirm
    );
    assert_eq!(
        throttle.evaluate(2600, PriorityEvent::NormalFrame, true, false),
        ThrottleDecision::ForceRecheckAfterMaxWait
    );
    for hp in [
        PriorityEvent::WindowSwitch,
        PriorityEvent::UserSteer,
        PriorityEvent::EmergencyStop,
    ] {
        assert_eq!(
            throttle.evaluate(2610, hp, true, true),
            ThrottleDecision::ProceedImmediate
        );
    }
    // Simulate 10 ambient carousel frames -> cheap frame-diff skips redundant vision calls
    for i in 0..10 {
        assert_eq!(
            throttle.evaluate(3000 + i * 200, PriorityEvent::NormalFrame, false, true),
            ThrottleDecision::SkipRedundantVisionCall
        );
    }
    assert!(throttle.vision_calls_skipped >= 12);

    println!(
        "ROUND13_SUMMARY={}",
        serde_json::json!({
            "expanded_counts": { "tp": counts[0], "fn": counts[1], "fp": counts[2], "tn": counts[3] },
            "tier1_p50_us": percentile_us(&mut tier1_us, 0.50),
            "tier1_p95_us": percentile_us(&mut tier1_us, 0.95),
            "tier2_p50_us": percentile_us(&mut tier2_us, 0.50),
            "tier2_p95_us": percentile_us(&mut tier2_us, 0.95),
            "throttle_vision_calls_skipped": throttle.vision_calls_skipped,
            "throttle_vision_calls_allowed": throttle.vision_calls_allowed,
        })
    );
    assert_eq!(counts, [5, 0, 0, 4]);
}

#[test]
fn adjacent_icons_at_observed_window_scale() {
    let old = vec![32; 2560];
    let mut new = old.clone();
    let rail = [(142, 572), (142, 625)];
    paint(&mut new, (8, 21, 2, 2));
    assert_eq!(scene_change(&old, &new, None, &rail), None);
    paint(&mut new, (8, 24, 2, 2));
    assert_eq!(
        scene_change(&old, &new, None, &rail),
        Some("navigation_changed")
    );
    assert_eq!(scene_change(&old, &new, None, &[(142, 572); 2]), None);
    assert_eq!(scene_change(&old, &new, None, &[]), None);
}

#[derive(Deserialize)]
struct Pair {
    id: String,
    before: String,
    after: String,
    target: Option<(f64, f64)>,
    #[serde(default)]
    navigation: Vec<(i32, i32)>,
}

#[test]
#[ignore = "read only the explicitly supplied offline dataset"]
fn external_pairs() {
    let bytes =
        std::fs::read(std::env::var_os("LITESKYDIVE_REPLAY_INPUT").expect("dataset")).unwrap();
    let pairs: Vec<Pair> = serde_json::from_slice(&bytes).unwrap();
    assert!(!pairs.is_empty());
    let mut predictions = Vec::new();
    for p in pairs {
        let a = STANDARD.decode(p.before).unwrap();
        let b = STANDARD.decode(p.after).unwrap();
        assert_eq!((a.len(), b.len()), (2560, 2560));
        let reason = scene_change(&a, &b, p.target, &p.navigation);
        predictions.push(serde_json::json!({"id":p.id,"changed":reason.is_some(),"reason":reason}));
    }
    println!("LITESKYDIVE_RESULT={}", serde_json::Value::Array(predictions));
}
