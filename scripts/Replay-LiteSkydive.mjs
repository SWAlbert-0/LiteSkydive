// Run from any directory with Node.js 20+. No network, model calls or native clicks.
import { createHash } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, unlinkSync, rmdirSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'

const [input, output] = process.argv.slice(2)
const cwd = fileURLToPath(new URL('../src-tauri/', import.meta.url))
function cargo(name, args, env = process.env) {
  const result = spawnSync('cargo', ['test', '--offline', '--lib', '--quiet', name, '--', ...args, '--nocapture'],
    { cwd, encoding: 'utf8', env, maxBuffer: 16 * 1024 * 1024 })
  if (result.stderr) process.stderr.write(result.stderr)
  if (result.error) throw result.error
  if (result.status !== 0 || !result.stdout.includes('1 passed')) throw Error(result.stdout)
  return result.stdout
}

if (!input) {
  console.log(cargo('lifecycle::scene_replay::fixed_transitions', ['--exact']))
  process.exit(0)
}
if (input === '--expanded') {
  console.log(cargo('lifecycle::scene_replay::round13_expanded_multi_app_two_dpi_and_tiered_timing', ['--exact']))
  process.exit(0)
}
const rows = JSON.parse(readFileSync(input, 'utf8').replace(/^\uFEFF/, ''))
if (!Array.isArray(rows) || !rows.length) throw Error('Empty dataset')
const ids = new Set()
const point = p => Array.isArray(p) && p.length === 2 &&
  p.every(v => Number.isFinite(v) && v >= 0 && v <= 1000)
const pairs = rows.map(({ id, before, after, expected, target, navigation }) => {
  if (typeof id !== 'string' || !id.trim() || ids.has(id) || typeof expected !== 'boolean')
    throw Error('Invalid ID or label')
  ids.add(id)
  for (const value of [before, after]) {
    const data = Buffer.from(value, 'base64')
    if (data.length !== 2560 || data.toString('base64') !== value) throw Error('Invalid fingerprint')
  }
  if (target !== undefined && target !== null && !point(target)) throw Error('Invalid target')
  if (navigation !== undefined && (!Array.isArray(navigation) ||
      !navigation.every(p => point(p) && p.every(Number.isInteger)))) throw Error('Invalid navigation')
  return { id, before, after, target: target === undefined ? [812.5, 850] : target, navigation: navigation ?? [] }
})
const digest = data => createHash('sha256').update(JSON.stringify(data)).digest('hex')
// The original offline scorer binds IDs, labels and decoded frames in this order.
const dataset = digest(rows.map(({ id, expected, before, after }) =>
  ({ id, expected, frames: [before, after].map(v => Buffer.from(v, 'base64')) })))
const geometry = digest(pairs.map(({ id, target, navigation }) => ({ id, target, navigation })))
const dir = mkdtempSync(join(tmpdir(), 'liteskydive-'))
const file = join(dir, 'pairs.json')
try {
  writeFileSync(file, JSON.stringify(pairs), { flag: 'wx' })
  const log = cargo('lifecycle::scene_replay::external_pairs', ['--ignored', '--exact'],
    { ...process.env, LITESKYDIVE_REPLAY_INPUT: file })
  const predictions = JSON.parse(log.match(/LITESKYDIVE_RESULT=(.*)/)[1])
  if (predictions.length !== rows.length) throw Error('Missing results')
  const counts = { tp: 0, fn: 0, fp: 0, tn: 0 }
  predictions.forEach(({ id, changed }, i) => {
    if (rows[i].id !== id || typeof changed !== 'boolean') throw Error('Unexpected result')
    counts[rows[i].expected ? (changed ? 'tp' : 'fn') : (changed ? 'fp' : 'tn')]++
  })
  const report = JSON.stringify({ dataset, geometry, counts, predictions }, null, 2)
  if (output) writeFileSync(output, report, { flag: 'wx' })
  console.log(report)
} finally {
  try { unlinkSync(file) } finally { rmdirSync(dir) }
}
