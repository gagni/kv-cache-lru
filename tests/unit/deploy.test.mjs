// What scripts/deploy.mjs asks a host to run, with ssh replaced by a recorder.

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, beforeEach, test } from 'node:test'
import { fileURLToPath } from 'node:url'

const SCRIPT = fileURLToPath(new URL('../../scripts/deploy.mjs', import.meta.url))
const folder = mkdtempSync(join(tmpdir(), 'kv-cache-lru-deploy-'))
const sent = (what) => readFileSync(join(folder, what), 'utf8')
writeFileSync(join(folder, 'ssh'), `#!/bin/sh
for last; do :; done
printf '%s' "$last" > '${folder}/command'
cat > '${folder}/input'
`, { mode: 0o755 })

// keeps what it is given as the daemon would find it
writeFileSync(join(folder, 'docker'), `#!/bin/sh
case "$1" in
  create) while [ "$1" != --env-file ]; do shift; done; cp "$2" '${folder}/variables' ;;
  cp) cp "$3" '${folder}/settings' ;;
esac
`, { mode: 0o755 })

const own = Object.entries(process.env).filter(([name]) => !name.startsWith('KV_CACHE_LRU_'))
const env = { ...Object.fromEntries(own), PATH: `${folder}:${process.env.PATH}`, TAG: 'some-tag' }
const run = (variables, ...words) => spawnSync(process.execPath, [SCRIPT, ...words], { encoding: 'utf8', env: { ...env, ...variables } })
const deploy = (...words) => run({}, ...words)

beforeEach(() => rmSync(join(folder, 'command'), { force: true }))
after(() => rmSync(folder, { recursive: true }))

test('start gives the settings to the daemon and waits for its answer', () => {
  const settings = join(folder, 'settings.toml')
  writeFileSync(settings, '[ram]\nmax = "1GiB"\n')
  assert.equal(deploy('host', 'start', settings).status, 0)
  assert.equal(sent('input'), '[ram]\nmax = "1GiB"\n')
  const command = sent('command')
  const order = ['docker image inspect kv-cache-lru:some-tag', 'docker stop', 'docker create', 'docker cp', 'docker start', 'kv-cache-lru stats']
  const places = order.map((step) => command.indexOf(step))
  assert.ok(places.every((place, at) => place > (places[at - 1] ?? -1)), command)
  assert.match(command, /-v kv-cache-lru-run:\/run\/kv-cache-lru -v kv-cache-lru-store:\/var\/lib\/kv-cache-lru/)
  assert.match(command, /-p 127\.0\.0\.1:8888:8888/)
})

test('the variables that are set here reach the daemon, and no command line shows them', () => {
  const settings = join(folder, 'some.toml')
  writeFileSync(settings, '[s3]\nmax = "1GiB"')
  const url = 's3://KEY:SECRET@s3.example.com/?region=eu'
  const started = run({ KV_CACHE_LRU_S3_URL: url, KV_CACHE_LRU_KEY: 'KEY OF MINE' }, 'host', 'start', settings)
  assert.match(started.stdout, /^host: start .* with KV_CACHE_LRU_KEY, KV_CACHE_LRU_S3_URL\n$/)
  assert.doesNotMatch(started.stdout + sent('command'), /SECRET|OF MINE/)
  assert.equal(spawnSync('bash', ['-c', sent('command')], { input: sent('input'), env }).status, 0)
  assert.equal(sent('settings'), '[s3]\nmax = "1GiB"')
  assert.equal(sent('variables'), `KV_CACHE_LRU_KEY=KEY OF MINE\nKV_CACHE_LRU_S3_URL=${url}\n`)
})

test('the steps are shell a host can read', () => {
  for (const words of [['build'], ['start', SCRIPT], ['status'], ['stop']]) {
    assert.equal(deploy('host', ...words).status, 0)
    assert.equal(spawnSync('bash', ['-n'], { input: sent('command') }).status, 0, words[0])
  }
})

test('build sends the last commit', () => {
  assert.equal(deploy('host', 'build').status, 0)
  assert.match(sent('command'), /docker build -t kv-cache-lru:some-tag --label org\.opencontainers\.image\.revision=[0-9a-f]{40} -$/)
  const files = spawnSync('tar', ['-t'], { input: readFileSync(join(folder, 'input')), encoding: 'utf8' }).stdout.split('\n')
  assert.ok(files.includes('Dockerfile') && files.includes('Cargo.lock'), files.join(' '))
})

test('a request that does not hold together reaches no host', () => {
  for (const words of [[], ['host'], ['host', 'destroy'], ['host', 'start'], ['host', 'stop', 'settings.toml']]) {
    assert.equal(deploy(...words).status, 2)
  }
  assert.ok(!existsSync(join(folder, 'command')))
})
