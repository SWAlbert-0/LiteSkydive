// Round 10 zero-native-input evaluation runner for LiteSkydive.
// Usage:
//   node scripts/Eval-LiteSkydive.mjs [manifestPath] [--online] [--repeats 3] [--out report.json]
import { createHash } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const args = process.argv.slice(2)
let manifestArg = 'docs/iterations.local/eval/manifest.json'
let online = false
let round14Bench = false
let repeats = 3
let outPath = null

for (let i = 0; i < args.length; i++) {
  const a = args[i]
  if (a === '--online') online = true
  else if (a === '--round14-bench') round14Bench = true
  else if (a === '--repeats' && args[i + 1]) repeats = Math.max(1, Number(args[++i]) || 3)
  else if (a === '--out' && args[i + 1]) outPath = args[++i]
  else if (!a.startsWith('--')) manifestArg = a
}

const repoRoot = fileURLToPath(new URL('../', import.meta.url))
const manifestPath = resolve(repoRoot, manifestArg)
const rawManifest = readFileSync(manifestPath, 'utf8').replace(/^\uFEFF/, '')
const manifest = JSON.parse(rawManifest)
const manifestDigest = createHash('sha256').update(rawManifest).digest('hex')

if (!Array.isArray(manifest.samples) || manifest.samples.length === 0) {
  throw new Error('Manifest has no samples')
}

// Validate dev/holdout session and clip isolation before calling Rust harness.
const devSessions = new Set()
const holdoutSessions = new Set()
const devClips = new Set()
const holdoutClips = new Set()
for (const s of manifest.samples) {
  if (s.split === 'dev') {
    devSessions.add(s.session_id)
    if (s.clip_id) devClips.add(s.clip_id)
  } else if (s.split === 'holdout') {
    holdoutSessions.add(s.session_id)
    if (s.clip_id) holdoutClips.add(s.clip_id)
  } else {
    throw new Error(`Invalid split "${s.split}" in sample ${s.sample_id}`)
  }
}
for (const id of devSessions) {
  if (holdoutSessions.has(id)) throw new Error(`Session leakage between dev and holdout: ${id}`)
}
for (const id of devClips) {
  if (holdoutClips.has(id)) throw new Error(`Clip leakage between dev and holdout: ${id}`)
}

const tauriDir = resolve(repoRoot, 'src-tauri')
if (round14Bench) {
  const benchRes = spawnSync('cargo', [
    'test', '--offline', '--lib', '--quiet',
    'eval_harness::tests::round14_controlled_latency_cost_bench',
    '--', '--ignored', '--exact', '--nocapture',
  ], {
    cwd: tauriDir,
    encoding: 'utf8',
    env: { ...process.env, LITESKYDIVE_EVAL_MANIFEST: manifestPath },
    maxBuffer: 32 * 1024 * 1024,
  })
  if (benchRes.stderr) process.stderr.write(benchRes.stderr)
  if (benchRes.error) throw benchRes.error
  if (benchRes.status !== 0 || !benchRes.stdout.includes('ROUND14_BENCH=')) {
    throw new Error(`Round 14 benchmark failed (status=${benchRes.status}):\n${benchRes.stdout}`)
  }
  const benchJson = JSON.parse(benchRes.stdout.match(/ROUND14_BENCH=(.*)/)[1])
  if (outPath) {
    const fullOut = resolve(repoRoot, outPath)
    mkdirSync(dirname(fullOut), { recursive: true })
    writeFileSync(fullOut, JSON.stringify(benchJson, null, 2), 'utf8')
  }
  console.log(JSON.stringify(benchJson, null, 2))
  process.exit(0)
}
const cargoArgs = [
  'test',
  '--offline',
  '--lib',
  '--quiet',
  'eval_harness::tests::external_eval_dataset',
  '--',
  '--ignored',
  '--exact',
  '--nocapture',
]
const env = {
  ...process.env,
  LITESKYDIVE_EVAL_MANIFEST: manifestPath,
  LITESKYDIVE_EVAL_ONLINE: online ? '1' : '0',
  LITESKYDIVE_EVAL_REPEATS: String(repeats),
}

const res = spawnSync('cargo', cargoArgs, {
  cwd: tauriDir,
  encoding: 'utf8',
  env,
  maxBuffer: 32 * 1024 * 1024,
})
if (res.stderr) process.stderr.write(res.stderr)
if (res.error) throw res.error
if (res.status !== 0 || !res.stdout.includes('LITESKYDIVE_EVAL_REPORT=')) {
  throw new Error(`Evaluation test failed (status=${res.status}):\n${res.stdout}`)
}

const match = res.stdout.match(/LITESKYDIVE_EVAL_REPORT=(.*)/)
if (!match) throw new Error('Missing LITESKYDIVE_EVAL_REPORT output')
const report = JSON.parse(match[1])
report.manifest_sha256 = manifestDigest
report.manifest_path = manifestArg

if (outPath) {
  const fullOut = resolve(repoRoot, outPath)
  mkdirSync(dirname(fullOut), { recursive: true })
  writeFileSync(fullOut, JSON.stringify(report, null, 2), 'utf8')
}

const cm = report.pass3_confusion_matrix
const p3 = report.pass3_gate_counters
const p1 = report.pass1_counters
const p2 = report.pass2_counters
const fnr = cm.tp_blocked_bad + cm.fn_allowed_bad > 0
  ? (cm.fn_allowed_bad / (cm.tp_blocked_bad + cm.fn_allowed_bad)).toFixed(4)
  : 'N/A'
const fpr = cm.fp_blocked_good + cm.tn_allowed_good > 0
  ? (cm.fp_blocked_good / (cm.fp_blocked_good + cm.tn_allowed_good)).toFixed(4)
  : 'N/A'

console.log(JSON.stringify({
  mode: report.mode,
  manifest_sha256: report.manifest_sha256,
  model_roles: report.model_roles,
  prompt_versions: report.prompt_versions,
  variants: report.variants,
  repeats_per_key_sample: report.repeats_per_key_sample,
  dev_holdout_disjoint: report.dev_holdout_disjoint,
  native_calls: report.native_calls,
  pass1_by_model_variant: report.pass1_by_model_variant,
  pass1: p1,
  pass2: p2,
  pass3_gate: p3,
  pass3_confusion_matrix: { ...cm, fnr, fpr },
  failed_sample_ids: report.failed_sample_ids,
  needs_review: report.needs_review,
  label_conflicts: report.label_conflicts,
  untested_reasons: report.untested_reasons,
}, null, 2))

// Emit the report first so label validation never hides the scorable controls.
if (report.label_conflicts.length) {
  console.error(`Label validation failed. ${report.label_conflicts.length} conflicting proposals excluded from scoring.`)
  process.exitCode = 2
}
