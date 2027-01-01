// Runs this repository's build and checks on a remote host over SSH, so that they stay off the workstation. The local
// tree is the source of truth: it is synced first, and the host keeps nothing that cannot be rebuilt.
// Only Cargo.lock comes back, since the host is where the dependencies are resolved.
//
//   npm run remote -- <host> [test | build | <command...>]
//
// test (default): clippy, then every test; build: the release binary; anything else runs as a command in the synced
// tree, with cargo on the PATH. The host needs SSH access, curl and a C compiler; Rust is installed on first use.

import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

const TOOLCHAIN = '1.98'
const REMOTE_DIR = 'kv-cache-lru'
const ROOT = fileURLToPath(new URL('..', import.meta.url))
// the host is shared: few jobs, at a low priority
const CARGO = 'nice -n 10 cargo'

const STEPS = {
  test: [`${CARGO} clippy -j 12 --all-targets -- -D warnings`, `${CARGO} test -j 12`],
  build: [`${CARGO} build -j 12 --release`],
}

const quote = (word) => `'${word.replaceAll("'", "'\\''")}'`

function run(command, args, input) {
  const result = spawnSync(command, args, { stdio: [input === undefined ? 'inherit' : 'pipe', 'inherit', 'inherit'], input })
  return result.status ?? 1
}

const [host, ...rest] = process.argv.slice(2)
if (!host) {
  console.error('usage: npm run remote -- <host> [test | build | <command...>]')
  process.exit(2)
}
const what = rest.length === 0 ? 'test' : rest.join(' ')
const steps = STEPS[what] ?? [rest.length === 1 ? rest[0] : rest.map(quote).join(' ')]

const excluded = ['/target', '/.git', '/.claude', '/.cache', 'node_modules'].map((path) => `--exclude=${path}`)
const synced = run('rsync', ['-a', '--delete', ...excluded, `${ROOT}/`, `${host}:${REMOTE_DIR}/`])
if (synced !== 0) {
  process.exit(synced)
}

const script = [
  'set -e',
  'export PATH="$HOME/.cargo/bin:$PATH"',
  `if ! command -v cargo > /dev/null; then curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain ${TOOLCHAIN} --component clippy; fi`,
  `cd ~/${REMOTE_DIR}`,
  ...steps.map((step) => `echo ${quote(`+ ${step}`)} && ${step}`),
].join('\n')
const status = run('ssh', [host, 'bash -s'], script)
run('rsync', ['-a', `${host}:${REMOTE_DIR}/Cargo.lock`, `${ROOT}/Cargo.lock`])
process.exit(status)
