use std::collections::HashSet;
use std::path::Path;

use crate::memory::{
    io_lock, load_memory_state_in, load_playbooks_in, load_preferences_in, load_workflows_in,
    now_ms, save_memory_state_in, save_playbooks_in, save_preferences_in, save_workflows_in,
    ExperienceStatus,
};
use crate::storage;

/// External / environmental causes that MUST NEVER penalize recalled memories (DESIGN.md §6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalFailureCause {
    None,
    NetworkError,
    UserCancelled,
    HumanTakeover,
    PrivacyPause,
    ModelError,
    UipiBlocked,
    NotLoggedIn,
    Unknown,
}

impl ExternalFailureCause {
    pub fn should_exempt_memory_penalty(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Deterministic outcome attribution for memories that were genuinely adopted during a task.
/// - Success: increments `success_count`, resets `consecutive_fails`, updates `last_verified_at`,
///   promotes `Candidate -> Verified`, `Demoted -> Verified`, and `Verified -> Stable` (>= 3 successes).
/// - Attributable failure (only when `external_cause == None` and `bypassed_ids` contains the item):
///   increments `fail_count` & `consecutive_fails`; `>= 2` -> `Demoted`, `>= 3` -> `Quarantined`.
/// - Returns `true` if any item transitioned into `Demoted` or `Quarantined` (conflict signal for Dreaming).
pub fn apply_attributed_outcomes(
    adopted_memory_ids: &HashSet<String>,
    bypassed_memory_ids: &HashSet<String>,
    task_succeeded: bool,
    external_cause: ExternalFailureCause,
) -> Result<bool, String> {
    if adopted_memory_ids.is_empty() && bypassed_memory_ids.is_empty() {
        return Ok(false);
    }
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    apply_attributed_outcomes_in(
        &dir,
        adopted_memory_ids,
        bypassed_memory_ids,
        task_succeeded,
        external_cause,
    )
}

pub(crate) fn apply_attributed_outcomes_in(
    dir: &Path,
    adopted_memory_ids: &HashSet<String>,
    bypassed_memory_ids: &HashSet<String>,
    task_succeeded: bool,
    external_cause: ExternalFailureCause,
) -> Result<bool, String> {
    let mut books = load_playbooks_in(dir)?;
    let mut wfs = load_workflows_in(dir)?;
    let mut prefs = load_preferences_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();

    let mut books_changed = false;
    let mut wfs_changed = false;
    let mut prefs_changed = false;
    let mut any_demoted_or_quarantined = false;

    for pb in books.values_mut() {
        let mut pb_dirty = false;
        for exp in &mut pb.experiences {
            let was_bypassed = bypassed_memory_ids.contains(&exp.id);
            let was_adopted = adopted_memory_ids.contains(&exp.id);
            if !was_bypassed && !was_adopted {
                continue;
            }

            if was_bypassed {
                if !external_cause.should_exempt_memory_penalty() {
                    exp.fail_count = exp.fail_count.saturating_add(1);
                    exp.consecutive_fails = exp.consecutive_fails.saturating_add(1);
                    exp.last_used_at = now;
                    exp.updated_at = now;
                    if exp.consecutive_fails >= 3 {
                        exp.status = ExperienceStatus::Quarantined;
                        any_demoted_or_quarantined = true;
                    } else if exp.consecutive_fails >= 2 {
                        exp.status = ExperienceStatus::Demoted;
                        any_demoted_or_quarantined = true;
                    }
                    pb_dirty = true;
                }
            } else if was_adopted && task_succeeded {
                exp.success_count = exp.success_count.saturating_add(1);
                exp.consecutive_fails = 0;
                exp.last_used_at = now;
                exp.last_verified_at = now;
                exp.updated_at = now;
                match exp.status {
                    ExperienceStatus::Candidate | ExperienceStatus::Demoted => {
                        exp.status = ExperienceStatus::Verified;
                    }
                    ExperienceStatus::Verified if exp.success_count >= 3 => {
                        exp.status = ExperienceStatus::Stable;
                    }
                    _ => {}
                }
                pb_dirty = true;
            }
        }
        if pb_dirty {
            pb.sync_legacy_routes();
            books_changed = true;
        }
    }

    for wf in &mut wfs {
        let was_bypassed = bypassed_memory_ids.contains(&wf.id);
        let was_adopted = adopted_memory_ids.contains(&wf.id);
        if was_adopted && !was_bypassed && task_succeeded {
            wf.success_count = wf.success_count.saturating_add(1);
            wf.last_verified_at = now;
            wf.updated_at = now;
            wfs_changed = true;
        }
    }

    for pref in &mut prefs {
        if adopted_memory_ids.contains(&pref.id) && task_succeeded {
            pref.last_used_at = now;
            pref.last_verified_at = now;
            if pref.status == ExperienceStatus::Candidate {
                pref.status = ExperienceStatus::Verified;
            }
            prefs_changed = true;
        }
    }

    if books_changed {
        save_playbooks_in(dir, &books)?;
    }
    if wfs_changed {
        save_workflows_in(dir, &wfs)?;
    }
    if prefs_changed {
        save_preferences_in(dir, &prefs)?;
    }
    if books_changed || wfs_changed || prefs_changed {
        st.memory_revision = st.memory_revision.saturating_add(1);
        save_memory_state_in(dir, &st)?;
    }

    Ok(any_demoted_or_quarantined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{new_uuid, ExperienceItem, ExperienceSource, PlaybookEntry, PlaybookMap};
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_health_{}_{}", tag, uuid::Uuid::new_v4()))
    }

    #[test]
    fn external_failures_never_penalize_good_memories_while_attributable_failures_demote_and_quarantine() {
        let dir = temp_dir("attr");
        fs::create_dir_all(&dir).unwrap();
        let exp_id = new_uuid();
        let mut books = PlaybookMap::new();
        books.insert(
            "微信".to_string(),
            PlaybookEntry {
                id: new_uuid(),
                app_key: "微信".to_string(),
                aliases: vec![],
                exe_names: vec!["WeChat.exe".to_string()],
                briefing: String::new(),
                verified_routes: vec![],
                user_tips: vec![],
                experiences: vec![ExperienceItem {
                    id: exp_id.clone(),
                    content: "Ctrl+F 搜索联系人".to_string(),
                    precondition: String::new(),
                    expected_signal: String::new(),
                    source: ExperienceSource::Distilled,
                    status: ExperienceStatus::Verified,
                    user_locked: false,
                    evidence_summary: String::new(),
                    evidence_task_ids: vec![],
                    success_count: 1,
                    fail_count: 0,
                    consecutive_fails: 0,
                    created_at: 100,
                    updated_at: 100,
                    last_used_at: 100,
                    last_verified_at: 100,
                    previous_content: None,
                    previous_precondition: None,
                    auto_updated_at: None,
                }],
                user_locked: false,
                updated_at: 100,
                route_stats: None,
                briefing_meta: None,
            },
        );
        save_playbooks_in(&dir, &books).unwrap();

        let mut bypassed = HashSet::new();
        bypassed.insert(exp_id.clone());

        // 1. Network error / user cancel / UIPI -> MUST NOT penalize
        for cause in [
            ExternalFailureCause::NetworkError,
            ExternalFailureCause::UserCancelled,
            ExternalFailureCause::UipiBlocked,
            ExternalFailureCause::HumanTakeover,
        ] {
            let hit = apply_attributed_outcomes_in(&dir, &HashSet::new(), &bypassed, false, cause)
                .unwrap();
            assert!(!hit);
            let b = load_playbooks_in(&dir).unwrap();
            assert_eq!(b["微信"].experiences[0].consecutive_fails, 0);
            assert_eq!(b["微信"].experiences[0].status, ExperienceStatus::Verified);
        }

        // 2. Two attributable failures -> Demoted; third -> Quarantined
        apply_attributed_outcomes_in(&dir, &HashSet::new(), &bypassed, false, ExternalFailureCause::None)
            .unwrap();
        let hit2 = apply_attributed_outcomes_in(
            &dir,
            &HashSet::new(),
            &bypassed,
            false,
            ExternalFailureCause::None,
        )
        .unwrap();
        assert!(hit2);
        assert_eq!(
            load_playbooks_in(&dir).unwrap()["微信"].experiences[0].status,
            ExperienceStatus::Demoted
        );

        let hit3 = apply_attributed_outcomes_in(
            &dir,
            &HashSet::new(),
            &bypassed,
            false,
            ExternalFailureCause::None,
        )
        .unwrap();
        assert!(hit3);
        assert_eq!(
            load_playbooks_in(&dir).unwrap()["微信"].experiences[0].status,
            ExperienceStatus::Quarantined
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopted_success_promotes_candidate_to_verified_and_stable() {
        let dir = temp_dir("promote");
        fs::create_dir_all(&dir).unwrap();
        let exp_id = new_uuid();
        let mut books = PlaybookMap::new();
        books.insert(
            "Excel".to_string(),
            PlaybookEntry {
                id: new_uuid(),
                app_key: "Excel".to_string(),
                aliases: vec![],
                exe_names: vec!["EXCEL.EXE".to_string()],
                briefing: String::new(),
                verified_routes: vec![],
                user_tips: vec![],
                experiences: vec![ExperienceItem {
                    id: exp_id.clone(),
                    content: "按 Esc 退出单元格编辑再执行快捷键".to_string(),
                    precondition: String::new(),
                    expected_signal: String::new(),
                    source: ExperienceSource::Distilled,
                    status: ExperienceStatus::Candidate,
                    user_locked: false,
                    evidence_summary: String::new(),
                    evidence_task_ids: vec![],
                    success_count: 0,
                    fail_count: 0,
                    consecutive_fails: 0,
                    created_at: 100,
                    updated_at: 100,
                    last_used_at: 0,
                    last_verified_at: 0,
                    previous_content: None,
                    previous_precondition: None,
                    auto_updated_at: None,
                }],
                user_locked: false,
                updated_at: 100,
                route_stats: None,
                briefing_meta: None,
            },
        );
        save_playbooks_in(&dir, &books).unwrap();

        let mut adopted = HashSet::new();
        adopted.insert(exp_id.clone());

        apply_attributed_outcomes_in(&dir, &adopted, &HashSet::new(), true, ExternalFailureCause::None)
            .unwrap();
        assert_eq!(
            load_playbooks_in(&dir).unwrap()["Excel"].experiences[0].status,
            ExperienceStatus::Verified
        );

        apply_attributed_outcomes_in(&dir, &adopted, &HashSet::new(), true, ExternalFailureCause::None)
            .unwrap();
        apply_attributed_outcomes_in(&dir, &adopted, &HashSet::new(), true, ExternalFailureCause::None)
            .unwrap();
        assert_eq!(
            load_playbooks_in(&dir).unwrap()["Excel"].experiences[0].status,
            ExperienceStatus::Stable
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
