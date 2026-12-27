import { test } from 'node:test'
import assert from 'node:assert/strict'
import { scope, checkEval, checkReplay, rustTestCommands } from './Check-LiteSkydive.mjs'

test('run the offline Realtime transport target before the Rust library suite', () => {
  assert.deepEqual(rustTestCommands('src-tauri/Cargo.toml'), [
    ['Realtime transport', [
      'test', '--offline', '--locked', '--manifest-path', 'src-tauri/Cargo.toml',
      '--test', 'realtime_transport', '--quiet',
    ]],
    ['Rust + built-in replays', [
      'test', '--offline', '--locked', '--manifest-path', 'src-tauri/Cargo.toml',
      '--lib', '--quiet', '--', '--skip', 'video_stream::tests::dxgi_video_stream_captures_frame',
    ]],
  ])
})

test('select the relevant local suites and default to both on uncertainty', () => {
  for (const [files, ui, rust] of [
    [['src/pill/PillApp.tsx'], true, false],
    [['src-tauri/src/lib.rs'], false, true],
    [['src-tauri/tests/realtime_transport/session.rs'], false, true],
    [['README.en.md', 'docs/ARCHITECTURE.md'], false, false],
    [[], true, true],
    [['src-tauri/src/realtime.rs', 'src/types.ts'], true, true],
    [['package.json'], true, true],
    [['src-tauri/tauri.conf.json'], true, true],
    [['scripts/Check-LiteSkydive.mjs'], true, true],
  ]) assert.deepEqual(scope(files), { ui, rust }, files.join(','))
})

test('reject unexpected online, native, unscorable and incorrect results', () => {
  const matrix = { fn_allowed_bad: 0, fp_blocked_good: 0, tp_blocked_bad: 17, tn_allowed_good: 11 }
  const valid = {
    mode: 'offline_mock', native_calls: 0, dev_holdout_disjoint: true,
    label_conflicts: [], failed_sample_ids: [], pass3_confusion_matrix: matrix,
  }
  checkEval(JSON.stringify(valid))
  for (const patch of [
    { native_calls: 1 }, { mode: 'online_live' }, { failed_sample_ids: ['test'] },
    { label_conflicts: [1] }, { dev_holdout_disjoint: false },
    ...Object.keys(matrix).map(key => ({
      pass3_confusion_matrix: { ...matrix, [key]: key.startsWith('f') ? 1 : 0 },
    })),
  ]) assert.throws(() => checkEval(JSON.stringify({ ...valid, ...patch })))
  checkReplay(JSON.stringify({ counts: { tp: 1, tn: 0, fp: 0, fn: 0 } }))
  for (const counts of [
    { tp: 0, tn: 0, fp: 0, fn: 0 }, { tp: 1, tn: 0, fp: 1, fn: 0 }, { tp: 1, tn: 0, fp: 0, fn: 1 },
  ]) assert.throws(() => checkReplay(JSON.stringify({ counts })))
})
