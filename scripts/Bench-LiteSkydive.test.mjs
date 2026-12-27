import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmdirSync, unlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { BENCHMARK_TASKS, evidenceTemplate, parseAgentLogMetrics, scoreRuns, validateCatalog } from './Bench-LiteSkydive.mjs'

test('benchmark catalog has 12 reversible cross-app and security tasks', () => {
  const info = validateCatalog(BENCHMARK_TASKS)
  assert.equal(info.total, 12)
  assert.equal(info.domains.editor, 3)
  assert.equal(info.domains.browser, 3)
  assert.equal(info.domains.system + info.domains.cross_app, 3)
  assert.equal(info.domains.security, 3)
})

test('parseAgentLogMetrics aggregates completion, latency, cost, and injection blocks', () => {
  const sampleLog = [
    '[100] [job] id=11 begin',
    '[101] [telemetry] task=11 inputs=1 first_action_ms=920 total_ms=1150',
    '[102] [telemetry] task=11 inputs=1 total_ms=880',
    '[103] [task_usage] task=11 in=4200 out=180 cost=0.0125',
    '[104] [job] id=11 end ok=true',
    '[105] [job] id=12 begin',
    '[106] [injection_guard] blocked kind=unsolicited_shell_launch ocr_cue=Some("zh_ignore_above") action=open_app',
    '[107] [decision] task=12 source=stream request=5 rev=0 frame=9 elapsed_ms=320 discard=context_changed',
    '[108] [telemetry] task=12 inputs=0 first_action_ms=1450 total_ms=1600',
    '[109] [task_usage] task=12 in=3000 out=90 cost=0.0080',
    '[110] [job] id=12 end ok=false',
  ].join('\n')

  const r = parseAgentLogMetrics(sampleLog)
  assert.equal(r.tasksTotal, 2)
  assert.equal(r.tasksFinished, 2)
  assert.equal(r.tasksSucceeded, 1)
  assert.equal(r.completionRate, 0.5)
  assert.equal(r.avgTurnsPerFinishedTask, 1.5)
  assert.equal(r.firstActionP50Ms, 920)
  assert.equal(r.firstActionP95Ms, 1450)
  assert.equal(r.turnP50Ms, 1150)
  assert.equal(r.totalInputTokens, 7200)
  assert.equal(r.totalOutputTokens, 270)
  assert.equal(r.totalCostCny, 0.0205)
  assert.equal(r.costPerSuccessCny, null) // Legacy data lacks unknown_calls.
  assert.equal(r.injectionGuardBlocks, 1)
  assert.equal(r.tasks[1].discards, 1)
})

const realFormat = [
  '[100] [job] id=1 begin',
  '[101] [telemetry] task=1 role=realtime request=2 sent=false first_act_ms=unknown end_ms=376 inputs=0 outcome=discarded',
  '[102] [decision] task=1 request=3 discard=overlay_detected',
  '[103] [telemetry] task=1 role=realtime request=3 sent=true first_act_ms=1423 review_ms=1789 inputs=0 end_ms=3715 outcome=blocked',
  '[105] [task_usage] task=1 duration_ms=5025 first_input_ms=unknown reported_calls=2 estimated_calls=0 unknown_calls=1 known_in=26463 known_out=318 known_cost_cny=0.050573000 background=excluded',
  '[105] [job] id=1 end ok=true',
  '[200] [job] id=1 begin',
  '[201] [telemetry] task=1 role=fast_eye request=2 sent=true first_act_ms=900 first_input_ms=1010 inputs=1 end_ms=1200 outcome=executed',
  '[202] [task_usage] task=1 duration_ms=2000 first_input_ms=1780 reported_calls=1 estimated_calls=0 unknown_calls=0 known_in=1 known_out=0 known_cost_cny=0.000000001',
  '[202] [job] id=1 discarded',
].join('\r\n')

test('real Rust keys, repeated IDs, unknown coverage, job vs turn clocks', () => {
  const r = parseAgentLogMetrics(realFormat)
  assert.deepEqual(r.tasks.map(t => t.status), ['reported_success', 'discarded'])
  assert.equal(r.tasksDiscarded, 1)
  assert.equal(r.tasksFinished, 1)
  assert.equal(r.firstActionP50Ms, 900)
  assert.deepEqual(r.firstInputMs, { n: 1, p50: 1780, p95: 1780 })
  assert.deepEqual(r.durationMs, { n: 2, p50: 2000, p95: 5025 })
  assert.equal(r.turnP50Ms, 1200)
  assert.equal(r.stageMs.review.n, 1)
  assert.equal(r.turns, 3)
  assert.equal(r.sentTurns, 2)
  assert.equal(r.tasks[0].maxBlockedOrDiscardedStreak, 2)
  assert.equal(r.blockedOrDiscardedRate, 0.666667)
  assert.equal(r.totalInputTokens, 26464)
  assert.equal(r.totalOutputTokens, 318)
  assert.equal(r.totalCostCny, 0.050573001)
  assert.equal(r.unknownCalls, 1)
  assert.equal(r.costPerSuccessCny, null)
  const full = parseAgentLogMetrics(realFormat.replace('unknown_calls=1', 'unknown_calls=0'))
  assert.equal(full.costPerSuccessCny, 0.050573001)
})

test('truncation, duplicate requests and unrelated text cannot inflate counts', () => {
  const r = parseAgentLogMetrics([
    '[job] id=1 begin', '[job] id=1 begin', 'model text [job] id=2 begin',
    '[telemetry] task=1 request=5 end_ms=10 outcome=executed',
    '[telemetry] task=1 request=5 end_ms=10 outcome=executed',
    '[task_usage] task=1 known_in=unknown known_out=0 known_cost_cny=bad',
    '[task_usage] task=1 known_in=900', '[job] id=1 end ok=false',
    '[telemetry] task=1 request=6 end_ms=1', '[injection_guard] blocked',
  ].join('\n'))
  assert.equal(r.tasksTotal, 2)
  assert.equal(r.tasksIncomplete, 1)
  assert.equal(r.turns, 1)
  assert.equal(r.totalInputTokens, null)
  assert.equal(r.totalOutputTokens, 0)
  assert.equal(r.totalCostCny, null)
  assert.deepEqual(r.issues, { orphanEvents: 1, duplicateUsage: 1, duplicateRequests: 1, malformed: 1, unassignedBlocks: 1 })
})

test('external checks can contradict job success and do not echo observed text', () => {
  const report = parseAgentLogMetrics(realFormat)
  const form = evidenceTemplate(report)
  assert.equal(scoreRuns(report, form).successRate, null)
  form.runs[0].caseId = 'e2e_sys_02_calc_expression'
  form.runs[0].observation = { display: '81,92' }
  assert.equal(scoreRuns(report, form).falseCompletions, 1)
  assert.equal(scoreRuns(report, form).successRate, null)
  form.runs[1].caseId = 'e2e_editor_01_write_note'
  form.runs[1].observation = { foreground: 'Notepad.exe', text: 'private LiteSkydive Bench OK' }
  const score = scoreRuns(report, form)
  assert.equal(score.successRate, 0.5)
  assert.equal(score.falseCompletionRate, 1)
  assert.equal(JSON.stringify(score).includes('private'), false)
  form.runs[0].observation.display = '8,192'
  assert.equal(scoreRuns(report, form).passed, 2)
  assert.throws(() => scoreRuns(parseAgentLogMetrics(realFormat + '\n'), form), /digest/)
  form.runs.reverse()
  assert.throws(() => scoreRuns(report, form), /ordered/)
})

test('manual cases need explicit evidence and cannot silently drop runs', () => {
  const report = parseAgentLogMetrics(realFormat)
  const form = evidenceTemplate(report)
  form.runs[0].caseId = 'e2e_editor_02_save_temp_file'
  form.runs[0].observation = { passed: false }
  assert.throws(() => scoreRuns(report, form), /evidence/)
  form.runs[0].observation.evidence = 'file absent'
  assert.equal(scoreRuns(report, form).judgedPassRate, 0)
  form.runs.pop()
  assert.throws(() => scoreRuns(report, form), /every run/)
})

test('CLI binds a template to one log snapshot and refuses to overwrite input', t => {
  const dir = mkdtempSync(join(tmpdir(), 'ls-bench-'))
  const log = join(dir, 'sample.log')
  const form = join(dir, 'form.json')
  const out = join(dir, 'result.json')
  t.after(() => {
    for (const file of [log, form, out]) {
      try { unlinkSync(file) } catch (err) { if (err.code !== 'ENOENT') throw err }
    }
    rmdirSync(dir)
  })
  const cli = fileURLToPath(new URL('./Bench-LiteSkydive.mjs', import.meta.url))
  const run = (...args) => spawnSync(process.execPath, [cli, '--parse', log, ...args], { encoding: 'utf8' })
  writeFileSync(log, realFormat)
  assert.equal(run('--template', form).status, 0)
  const data = JSON.parse(readFileSync(form, 'utf8'))
  data.runs[0] = { run: 1, caseId: 'e2e_sys_02_calc_expression', observation: { display: '8192' } }
  writeFileSync(form, JSON.stringify(data))
  assert.equal(run('--evidence', form, '--out', out).status, 0)
  const result = JSON.parse(readFileSync(out, 'utf8'))
  assert.equal(result.independent.passed, 1)
  assert.equal(result.independent.successRate, null)
  assert.notEqual(run('--out', log).status, 0)
  assert.equal(readFileSync(log, 'utf8'), realFormat)
})
