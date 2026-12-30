use liteskydive_lib::telemetry::{TraceMeta, TraceStepRecord};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default)]
struct ModelBenchGroup {
    tasks: usize,
    completed: usize,
    total_steps: u64,
    total_duration_ms: u64,
    total_tokens: u64,
    total_cost_cny: f64,
    capture_ms: Vec<u64>,
    model_ms: Vec<u64>,
    act_ms: Vec<u64>,
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn mean(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let sum: u128 = values.iter().map(|&v| v as u128).sum();
    (sum / values.len() as u128) as u64
}

fn load_steps(trace_jsonl: &Path) -> Vec<TraceStepRecord> {
    let Ok(raw) = fs::read_to_string(trace_jsonl) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<TraceStepRecord>(l).ok())
        .collect()
}

fn main() {
    let base_dir: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            liteskydive_lib::storage::data_dir()
                .expect("cannot resolve LiteSkydive data dir")
                .join("traces")
        });

    if !base_dir.exists() {
        println!("Traces directory not found: {}", base_dir.display());
        return;
    }

    let mut metas: Vec<(PathBuf, TraceMeta)> = Vec::new();
    let mut skipped_running = 0usize;
    let mut skipped_corrupt = 0usize;

    if let Ok(entries) = fs::read_dir(&base_dir) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let meta_path = dir.join("meta.json");
            let Ok(raw) = fs::read_to_string(&meta_path) else {
                skipped_corrupt += 1;
                continue;
            };
            match serde_json::from_str::<TraceMeta>(&raw) {
                Ok(meta) => {
                    // P2-02: exclude unfinished / crashed `running` traces from scored pass rate & averages
                    if meta.finished_at.is_none() || meta.final_status == "running" {
                        skipped_running += 1;
                        continue;
                    }
                    metas.push((dir, meta));
                }
                Err(_) => {
                    skipped_corrupt += 1;
                }
            }
        }
    }

    if metas.is_empty() {
        println!(
            "No finished trace runs found in {} (skipped: running={}, corrupt={})",
            base_dir.display(),
            skipped_running,
            skipped_corrupt
        );
        return;
    }

    metas.sort_by(|a, b| b.1.started_at.cmp(&a.1.started_at));

    let mut groups: BTreeMap<(String, String), ModelBenchGroup> = BTreeMap::new();
    for (dir, meta) in &metas {
        let key = (
            meta.controller_protocol.clone(),
            meta.controller_model.clone(),
        );
        let g = groups.entry(key).or_default();
        g.tasks += 1;
        if meta.final_status == "completed" {
            g.completed += 1;
        }
        g.total_steps += meta.total_steps as u64;
        g.total_duration_ms += meta.total_duration_ms;
        g.total_tokens += meta.total_tokens;
        g.total_cost_cny += meta.estimated_cost_cny;

        for step in load_steps(&dir.join("trace.jsonl")) {
            g.capture_ms.push(step.capture_ms);
            g.model_ms.push(step.model_ms);
            g.act_ms.push(step.act_ms);
        }
    }

    println!("=== LiteSkydive Local Trace Benchmark ===");
    println!(
        "Source: {} ({} finished tasks; skipped running={}, corrupt={})\n",
        base_dir.display(),
        metas.len(),
        skipped_running,
        skipped_corrupt
    );
    println!(
        "{:<24} {:<30} {:>5} {:>6} {:>7} {:>9} {:>9} {:>9} {:>9} {:>8}",
        "Protocol",
        "Model",
        "Runs",
        "Pass%",
        "Steps",
        "Cap(avg)",
        "Mod(p50)",
        "Mod(p90)",
        "Act(avg)",
        "Cost/Run"
    );
    println!("{}", "-".repeat(134));

    for ((proto, model), mut g) in groups {
        g.capture_ms.sort_unstable();
        g.model_ms.sort_unstable();
        g.act_ms.sort_unstable();

        let pass_pct = if g.tasks > 0 {
            (g.completed as f64 / g.tasks as f64) * 100.0
        } else {
            0.0
        };
        let avg_steps = if g.tasks > 0 {
            g.total_steps as f64 / g.tasks as f64
        } else {
            0.0
        };
        let avg_cost = if g.tasks > 0 {
            g.total_cost_cny / g.tasks as f64
        } else {
            0.0
        };

        let proto_short: String = proto.chars().take(23).collect();
        let model_short: String = model.chars().take(29).collect();
        println!(
            "{:<24} {:<30} {:>5} {:>5.1}% {:>7.1} {:>7}ms {:>7}ms {:>7}ms {:>7}ms ¥{:>6.4}",
            proto_short,
            model_short,
            g.tasks,
            pass_pct,
            avg_steps,
            mean(&g.capture_ms),
            percentile(&g.model_ms, 0.50),
            percentile(&g.model_ms, 0.90),
            mean(&g.act_ms),
            avg_cost
        );
    }

    println!("\n=== Recent 10 Finished Tasks ===");
    for (_, m) in metas.iter().take(10) {
        let goal_preview: String = m.goal.chars().take(36).collect();
        println!(
            "[{}] {:<10} {:<26} steps={:<2} dur={:>5}ms tok={:>6} ¥{:.4} | {}",
            m.controller_protocol,
            m.final_status,
            m.controller_model,
            m.total_steps,
            m.total_duration_ms,
            m.total_tokens,
            m.estimated_cost_cny,
            goal_preview
        );
    }
}
