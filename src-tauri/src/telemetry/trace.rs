use chrono::Utc;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::model::{Action, ToolReceipt};
use crate::storage;
use crate::telemetry::{MemoryUsageRecord, TraceMeta, TraceStepRecord};

/// Model-agnostic local trace exporter mounted above `ModelSession`.
/// Writes `%APPDATA%/LiteSkydive/traces/<task-id>/{meta.json, trace.jsonl, frames/}`
/// and enforces rolling retention (`max_stored_traces`) + strict no-frame-on-privacy rule.
pub struct TraceRecorder {
    enabled: bool,
    dir: PathBuf,
    frames_dir: PathBuf,
    meta: TraceMeta,
}

impl TraceRecorder {
    pub fn start(
        enabled: bool,
        max_stored_traces: u32,
        task_label: String,
        goal: String,
        controller_provider: String,
        controller_model: String,
        controller_protocol: String,
        planner_model: Option<String>,
        screen_width: u32,
        screen_height: u32,
    ) -> Self {
        let base_traces = storage::data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("LiteSkydive"))
            .join("traces");
        Self::start_in_dir(
            base_traces,
            enabled,
            max_stored_traces,
            task_label,
            goal,
            controller_provider,
            controller_model,
            controller_protocol,
            planner_model,
            screen_width,
            screen_height,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_in_dir(
        base_traces: PathBuf,
        enabled: bool,
        max_stored_traces: u32,
        task_label: String,
        goal: String,
        controller_provider: String,
        controller_model: String,
        controller_protocol: String,
        planner_model: Option<String>,
        screen_width: u32,
        screen_height: u32,
    ) -> Self {
        let dir = base_traces.join(&task_label);
        let frames_dir = dir.join("frames");
        let meta = TraceMeta {
            task_id: task_label,
            goal,
            controller_provider,
            controller_model,
            controller_protocol,
            planner_model,
            screen_width,
            screen_height,
            started_at: Utc::now().timestamp_millis(),
            finished_at: None,
            final_status: "running".to_string(),
            total_steps: 0,
            total_duration_ms: 0,
            total_tokens: 0,
            estimated_cost_cny: 0.0,
            // P0-01: running / crashed traces default to FALSE; ONLY finalize() can mark true!
            learning_eligible: false,
            privacy_touched: false,
            involved_apps: Vec::new(),
            memory_usage: Vec::new(),
        };

        if enabled {
            let _ = fs::create_dir_all(&frames_dir);
            let _ = Self::write_meta(&dir, &meta);
            prune_old_traces(&base_traces, max_stored_traces.max(5) as usize);
        }

        Self {
            enabled,
            dir,
            frames_dir,
            meta,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Saves a keyframe JPEG unless privacy protection is active (hard privacy invariant).
    pub fn save_keyframe(&self, name: &str, jpeg_bytes: &[u8], privacy_blocked: bool) -> Option<String> {
        if !self.enabled || privacy_blocked || jpeg_bytes.is_empty() {
            return None;
        }
        let path = self.frames_dir.join(name);
        if fs::write(&path, jpeg_bytes).is_ok() {
            Some(format!("frames/{name}"))
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_step(
        &mut self,
        step: u32,
        revision: u64,
        thought_summary: String,
        action: Action,
        guard_verdict: String,
        receipt: ToolReceipt,
        capture_ms: u64,
        model_ms: u64,
        act_ms: u64,
        frame_before: Option<String>,
        frame_after: Option<String>,
    ) {
        self.meta.total_steps = self.meta.total_steps.max(step);
        if !self.enabled {
            return;
        }
        let rec = TraceStepRecord {
            step,
            revision,
            timestamp: Utc::now().timestamp_millis(),
            thought_summary,
            action,
            guard_verdict,
            receipt,
            capture_ms,
            model_ms,
            act_ms,
            frame_before,
            frame_after,
        };
        if let Ok(line) = serde_json::to_string(&rec) {
            let trace_path = self.dir.join("trace.jsonl");
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(trace_path) {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    /// Irreversibly disqualifies this trace from automatic learning or Dreaming (DESIGN.md §6.6).
    pub fn mark_privacy_touched(&mut self) {
        self.meta.privacy_touched = true;
        self.meta.learning_eligible = false;
    }

    pub fn set_memory_context(
        &mut self,
        involved_apps: Vec<String>,
        memory_usage: Vec<MemoryUsageRecord>,
    ) {
        self.meta.involved_apps = involved_apps;
        self.meta.memory_usage = memory_usage;
    }

    pub fn finalize(&mut self, final_status: &str, total_tokens: u64, estimated_cost_cny: f64) {
        let now = Utc::now().timestamp_millis();
        self.meta.finished_at = Some(now);
        self.meta.final_status = final_status.to_string();
        self.meta.total_duration_ms = now.saturating_sub(self.meta.started_at) as u64;
        self.meta.total_tokens = total_tokens;
        self.meta.estimated_cost_cny = estimated_cost_cny;
        // P0-01: ONLY cleanly finalized non-privacy traces become learning_eligible
        self.meta.learning_eligible = !self.meta.privacy_touched && final_status != "running";
        if self.enabled {
            let _ = Self::write_meta(&self.dir, &self.meta);
        }
    }

    fn write_meta(dir: &Path, meta: &TraceMeta) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(meta)
            .map_err(|e| format!("序列化 trace meta 失败: {e}"))?;
        storage::write_atomic(&dir.join("meta.json"), &bytes)
    }
}

/// Removes oldest trace directories beyond `keep` so disk usage stays bounded.
pub fn prune_old_traces(base_traces: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(base_traces) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (mtime, e.path())
        })
        .collect();

    if dirs.len() <= keep {
        return;
    }
    // Newest first
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old_path) in dirs.into_iter().skip(keep) {
        let _ = fs::remove_dir_all(old_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_recorder_writes_schema_and_blocks_privacy_frames() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_traces_{}", uuid::Uuid::new_v4()));

        let mut rec = TraceRecorder::start_in_dir(
            base.clone(),
            true,
            50,
            "task-test-1".to_string(),
            "打开设置并检查版本".to_string(),
            "bailian".to_string(),
            "qwen3.8-omni-flash-realtime".to_string(),
            "qwen-omni-realtime-ws".to_string(),
            Some("MiniMax-M4".to_string()),
            1920,
            1080,
        );

        let f_ok = rec.save_keyframe("step-001-before.jpg", b"fakejpeg", false);
        assert_eq!(f_ok.as_deref(), Some("frames/step-001-before.jpg"));

        // Privacy blocked frame must NEVER be written to disk
        let f_priv = rec.save_keyframe("step-001-secret.jpg", b"secretjpeg", true);
        assert!(f_priv.is_none());
        assert!(!rec.dir().join("frames/step-001-secret.jpg").exists());

        rec.record_step(
            1,
            2,
            "点击开始菜单".to_string(),
            Action::Click {
                x: 20.0,
                y: 980.0,
                button: "left".to_string(),
                clicks: 1,
            },
            "allowed".to_string(),
            ToolReceipt {
                ok: true,
                code: "ok".to_string(),
                detail: "clicked".to_string(),
                latency_ms: 45,
                screen_changed: true,
            },
            18,
            320,
            45,
            f_ok,
            None,
        );
        rec.finalize("completed", 1500, 0.012);

        let meta_txt = fs::read_to_string(rec.dir().join("meta.json")).unwrap();
        assert!(meta_txt.contains("\"finalStatus\": \"completed\""));
        let jsonl = fs::read_to_string(rec.dir().join("trace.jsonl")).unwrap();
        assert!(jsonl.contains("\"guardVerdict\":\"allowed\""));

        let _ = fs::remove_dir_all(&base);
    }
}
