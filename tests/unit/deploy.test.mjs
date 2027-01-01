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

const deploy = (...words) => spawnSync(process.execPath, [SCRIPT, ...words], {
  encoding: 'utf8',
  env: { ...process.env, PATH: `${folder}:${process.env.PATH}`, TAG: 'some-tag' },
})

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
