// Local validation only. No model calls, screenshots, desktop input or soak runs.
import { spawn, spawnSync } from 'node:child_process'
import { existsSync } from 'node:fs'
import { randomUUID } from 'node:crypto'
import { performance } from 'node:perf_hooks'
import { resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const root = fileURLToPath(new URL('../', import.meta.url))
const manifest = 'src-tauri/Cargo.toml'
const capture = 'video_stream::tests::dxgi_video_stream_captures_frame'
const localEval = 'docs/iterations.local/eval/manifest.json'
const localReplay = 'docs/iterations.local/replay-sample.json'

// Inspect staged, unstaged and untracked files. Treat renames as removal + addition.
function changes() {
  const names = []
  for (const args of [
    ['diff', '--no-renames', '--name-only', '-z', 'HEAD', '--'],
    ['ls-files', '--others', '--exclude-standard', '-z'],
  ]) {
    const result = spawnSync('git', args, { cwd: root, encoding: 'utf8' })
    if (result.status !== 0) return []
    names.push(...result.stdout.split('\0').filter(Boolean))
  }
  return names
}

export function scope(files) {
  let ui = false, rust = false
  if (!files.length) return { ui: true, rust: true }
  for (const name of files) {
    if (/^(?:docs\/.*\.md$|README(?:\.[\w-]+)?\.md$|LICENSE$|assets\/.*\.(?:png|gif|jpg|webp)$)/i.test(name)) continue
    if (/^(?:src\/|[^/]+\.html$|tsconfig\.json$|vite\.config\.ts$)/.test(name)) ui = true
    else if (/^src-tauri\/(?:src\/|tests\/|Cargo\.(?:toml|lock)$|build\.rs$)/.test(name)) rust = true
    else return { ui: true, rust: true }
  }
  return { ui, rust }
}

export function rustTestCommands(manifest) {
  return [
    ['Realtime transport', ['test', '--offline', '--locked', '--manifest-path', manifest, '--test', 'realtime_transport', '--quiet']],
    ['Rust + built-in replays', ['test', '--offline', '--locked', '--manifest-path', manifest, '--lib', '--quiet', '--', '--skip', capture]],
  ]
}

function run(label, command, args, env, verify) {
  const t = performance.now()
  console.log(`→ ${label}`)
  return new Promise((accept) => {
    const child = spawn(command, args, { cwd: root, env, stdio: ['ignore', verify ? 'pipe' : 'inherit', 'inherit'] })
    let data = ''
    child.stdout?.setEncoding('utf8').on('data', part => { data += part })
    child.on('error', error => console.error(error.message))
    child.once('close', code => {
      let ok = code === 0
      if (verify && ok) {
        try { verify(data) } catch (error) { console.error(error.message); ok = false }
      }
      if (!ok && data) console.error(data.slice(-2400))
      console.log(`${ok ? '✓' : '✗'} ${label}  ${((performance.now() - t) / 1000).toFixed(2)}s`)
      accept(ok)
    })
  })
}

export function checkEval(text) {
  const report = JSON.parse(text)
  const cm = report.pass3_confusion_matrix
  if (report.mode !== 'offline_mock' || report.native_calls !== 0 || !report.dev_holdout_disjoint ||
      cm.fn_allowed_bad !== 0 || cm.fp_blocked_good !== 0 || !(cm.tp_blocked_bad > 0) ||
      !(cm.tn_allowed_good > 0) || report.label_conflicts.length || report.failed_sample_ids.length) {
    throw Error('Offline gate failed. Inspect scripts/Eval-LiteSkydive.mjs output.')
  }
  console.log(`  ${cm.tp_blocked_bad} blocked, ${cm.tn_allowed_good} allowed, 0 errors`)
}

export function checkReplay(text) {
  const { counts } = JSON.parse(text)
  if (counts.fn !== 0 || counts.fp !== 0 || !(counts.tp + counts.tn > 0)) throw Error('External replay regression')
  console.log(`  ${counts.tp + counts.tn} external pairs, 0 errors`)
}

async function main(args) {
  const dry = args.includes('--dry-run')
  const flags = args.filter(arg => arg !== '--dry-run')
  const mode = flags[0] ?? '--changed'
  if (mode === '--help') {
    console.log('pnpm check [--changed|--ui|--rust|--all|--release] [--dry-run]')
    console.log('Default: local changes. --all: full offline checks and web build. --release: also check production Rust. No EXE is replaced.')
    return true
  }
  if (flags.length > 1 || !['--changed', '--ui', '--rust', '--all', '--release'].includes(mode)) {
    console.error('Invalid options. Run pnpm check --help.')
    return false
  }
  const full = mode === '--all' || mode === '--release'
  const files = mode === '--changed' ? changes() : []
  const selected = mode === '--changed' ? scope(files) : { ui: full || mode === '--ui', rust: full || mode === '--rust' }
  const rustEnv = { ...process.env, APPDATA: resolve(root, 'src-tauri/target/check-' + randomUUID()), CARGO_NET_OFFLINE: 'true' }
  if (process.platform === 'win32' && !['CC','CXX','CC_PREFER_CLANG_CL_OVER_MSVC'].some(k => k in process.env)
      && spawnSync('where.exe', ['clang-cl.exe'], { stdio: 'ignore' }).status === 0) {
    rustEnv.CC = rustEnv.CXX = 'clang-cl'
  }
  const execute = (label, command, args, env = process.env, verify) => {
    if (!dry) return run(label, command, args, env, verify)
    console.log(`${label}  ${command === process.execPath ? 'node' : command} ${args.join(' ')}`)
    return Promise.resolve(true)
  }
  const start = performance.now()
  async function frontend() {
    if (!selected.ui) return true
    const types = await execute('TypeScript', process.execPath, ['node_modules/typescript/bin/tsc', '--noEmit', '--incremental', '--tsBuildInfoFile', 'node_modules/.cache/liteskydive.tsbuildinfo'])
    return types && (!full || execute('Vite', process.execPath, ['node_modules/vite/bin/vite.js', 'build']))
  }
  async function backend() {
    if (!selected.rust) return true
    for (const [label, args] of rustTestCommands(manifest)) {
      if (!await execute(label, 'cargo', args, rustEnv)) return false
    }
    if (!full) return true
    for (const [label, file, args, verify] of [
      ['Offline evaluation', localEval, ['scripts/Eval-LiteSkydive.mjs'], checkEval],
      ['External replay', localReplay, ['scripts/Replay-LiteSkydive.mjs', localReplay], checkReplay],
    ]) {
      if (!existsSync(resolve(root, file))) { console.log(`SKIP ${label} (local fixture missing)`); continue }
      if (!await execute(label, process.execPath, args, rustEnv, verify)) return false
    }
    return true
  }
  const checks = [frontend(), backend()]
  if (full || files.some(file => file.startsWith('scripts/Check-LiteSkydive') || file.startsWith('scripts/Bench-LiteSkydive'))) {
    checks.push(execute('Check runner & bench tests', process.execPath, ['--test', '--test-reporter=dot', 'scripts/Check-LiteSkydive.test.mjs', 'scripts/Bench-LiteSkydive.test.mjs']))
  }
  if (mode === '--changed' && !selected.rust && !selected.ui) {
    checks.push(execute('Documentation whitespace', 'git', ['diff', '--check', 'HEAD', '--']))
  }
  let ok = (await Promise.all(checks)).every(Boolean)
  if (ok && mode === '--release') {
    ok = await execute('Release check', 'cargo', ['check', '--offline', '--locked', '--manifest-path', manifest, '--release', '--features', 'custom-protocol'], rustEnv)
  }
  if (!dry) console.log(`${ok ? 'PASS' : 'FAIL'} ${mode}  ${((performance.now() - start) / 1000).toFixed(2)}s total`)
  return ok
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  if (!await main(process.argv.slice(2))) process.exitCode = 1
}
