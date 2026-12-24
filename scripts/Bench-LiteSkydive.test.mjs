import assert from 'node:assert/strict'
import test from 'node:test'
import { BENCHMARK_TASKS, parseAgentLogMetrics, validateCatalog } from './Bench-LiteSkydive.mjs'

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
  assert.equal(r.costPerSuccessCny, 0.0205)
  assert.equal(r.injectionGuardBlocks, 1)
  assert.equal(r.tasks[1].discards, 1)
})
