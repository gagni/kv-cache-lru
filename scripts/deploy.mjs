// Serves the daemon on a host that has Docker, over SSH. The host keeps the image, the container `kv-cache-lru` and two volumes:
// kv-cache-lru-run, the folder of the socket, to mount in the engines' containers, and kv-cache-lru-store, the disk level.
//
//   npm run deploy -- <host> build               the image of the last commit, built there
//   npm run deploy -- <host> start <settings>    (re)starts the daemon with this file, and with the variables below when they
//                                                are set here; the engines connect again by themselves
//   npm run deploy -- <host> status              the container, what each level holds, and what it has saved
//   npm run deploy -- <host> stop                writes what is only in RAM and removes the container; the volumes stay
//
// The image is named after the last commit; TAG names another one, to go back to it for instance.

import { execFileSync, spawnSync } from 'node:child_process'
import { readFileSync, statSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const ROOT = fileURLToPath(new URL('..', import.meta.url))
const VARIABLES = ['KV_CACHE_LRU_KEY', 'KV_CACHE_LRU_S3_URL', 'KV_CACHE_LRU_S3_BUCKET']
const git = (...words) => execFileSync('git', ['-C', ROOT, ...words], { maxBuffer: 1 << 28 })

const [host, action, settings] = process.argv.slice(2)
const image = `kv-cache-lru:${process.env.TAG ?? git('rev-parse', '--short', 'HEAD').toString().trim()}`
const given = VARIABLES.filter((name) => process.env[name])
// they hold secrets: they reach the host after the settings, in the input of ssh, and no command line shows them
const variables = Buffer.from(given.map((name) => `${name}=${process.env[name]}\n`).join(''))
const remove = '{ docker stop -t 15 kv-cache-lru && docker rm kv-cache-lru; } > /dev/null 2>&1 || true'

const ACTIONS = {
  build: () => ({
    input: git('archive', 'HEAD'),
    steps: [`docker build -t ${image} --label org.opencontainers.image.revision=${git('rev-parse', 'HEAD').toString().trim()} -`],
  }),
  start: () => ({
    input: Buffer.concat([readFileSync(settings), variables]),
    steps: [
      `docker image inspect ${image} > /dev/null`,
      'folder=$(mktemp -d)',
      `trap 'rm -r "$folder"' EXIT`,
      `head -c ${statSync(settings).size} > "$folder/settings" && cat > "$folder/variables"`,
      'chmod 644 "$folder/settings"',
      remove,
      `docker create --name kv-cache-lru --restart unless-stopped --env-file "$folder/variables" -p 127.0.0.1:8888:8888 \
        -v kv-cache-lru-run:/run/kv-cache-lru -v kv-cache-lru-store:/var/lib/kv-cache-lru \
        --log-opt max-size=20m --log-opt max-file=3 ${image} > /dev/null`,
      'docker cp -q "$folder/settings" kv-cache-lru:/etc/kv-cache-lru.toml',
      'docker start kv-cache-lru > /dev/null',
      'for _ in $(seq 50); do docker exec kv-cache-lru kv-cache-lru stats 2> /dev/null && exit; sleep 0.2; done',
      'docker logs --tail 20 kv-cache-lru >&2; exit 1',
    ],
  }),
  status: () => ({
    steps: [
      "docker ps -a --filter 'name=^kv-cache-lru$' --format '{{.Names}} {{.Image}} {{.Status}}'",
      'docker exec kv-cache-lru kv-cache-lru stats',
      "curl -fsS http://127.0.0.1:8888/metrics | grep -E '^kv_cache_lru_(hits|hit_tokens|misses|saved_seconds|refusals|failures)'",
    ],
  }),
  stop: () => ({ steps: [remove, 'echo stopped'] }),
}

if (!host || !Object.hasOwn(ACTIONS, action) || (action === 'start') !== (settings !== undefined)) {
  console.error('usage: npm run deploy -- <host> build | start <settings> | status | stop')
  process.exit(2)
}
const { steps, input = '' } = ACTIONS[action]()
console.log(`${host}: ${action} ${image}${action === 'start' && given.length > 0 ? ` with ${given.join(', ')}` : ''}`)
const { status } = spawnSync('ssh', ['-o', 'BatchMode=yes', host, ['set -e', ...steps].join('\n')], {
  input,
  stdio: ['pipe', 'inherit', 'inherit'],
})
process.exit(status ?? 1)
