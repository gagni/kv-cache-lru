# kv-cache-lru

One manager, in Rust, for what language model servers have already read: the KV states of conversations and of the starts they
share (prefill, prefix and radix caches). It keeps them in RAM, on disk and on S3, each block of them once, decides which one stays
where, and deletes what is too old, unused or too large. The engines ask it before they read a prompt.

One daemon runs on each machine. An engine talks to it over a Unix socket and gets the contents as shared memory, without a copy
through the socket. The contexts outlive the engine, and those on disk or on S3 outlive the daemon.

| Engine | State |
| --- | --- |
| [Strata](https://github.com/Niko1221/Strata) (DeepSeek V4.1 Flash) | works in our own build, see [Measured](#measured); that change is not published |
| [SGLang](#sglang) | a storage for its HiCache, without a change to SGLang; tried on a card with the first layers of two models |
| [loco](https://github.com/gagni/loco) (Bienenelfe-Mini, LFM3, Qwen, on a processor) | an option of its server, `loco serve --store unix:<socket>`, see [Measured](#conversations-of-loco) |
| vLLM | not connected yet |

## What it does

- **Three levels.** RAM holds what was used a moment ago or is used often, the disk the rest, S3 what the disk has no room for. A
  content is copied lower ten seconds after it came (at once when it is guaranteed), so leaving RAM costs nothing.
- **Each block once.** A content is cut in blocks of about 16 KiB, whose edges follow the bytes, and a level keeps a block once
  however many contents have it. People on the same document, and the turns of one conversation, only take the room of what differs,
  and a new turn only writes what is new.
- **Nothing is copied while RAM has room.** The file an engine wrote is the one that the next engine reads (from 1 MiB up). When room is
  missing, RAM first gathers contents by their blocks, in the order in which they would leave, and only then sends some away.
- **Compression, if you ask for it.** `compression = "zstd"` for every level, or in the section of one; `compress_from` leaves the
  smaller contents as they are. A block that would not lose a sixteenth of its size stays as it is. RAM only compresses what it
  gathers. See [what it costs](#the-daemon-alone).
- **Who leaves first.** Each entry has one score that mixes how recent and how frequent its uses are: a use counts half after
  `half_life`. The lowest score leaves a full level first.
- **Limits.** A size for each level, a free space always left on the disk, a time without use for each level, and an age at which
  everything is deleted. What exceeds a limit is purged.
- **From how many tokens.** `min_tokens` for each level. Besides, a context is kept on disk or on S3, and taken back from there,
  only when that is `min_gain` times faster than reading its tokens again: the daemon measures each level when it starts and
  corrects the figure with each load; the engine says how fast it reads.
- **A user's guarantee.** A context can be promised for a time after its last use. It then goes down the levels if room is needed,
  to S3 at the lowest, and neither room nor idleness deletes it before that time. The promise is refused (the context is kept without it) once
  guaranteed contexts hold `share` of the level they would end in.
- **Conversations.** The next turn of a conversation replaces the previous one, and takes its guarantee over. A start common to
  many people belongs to nobody and is kept once.
- **Safety.** Each block is checked against its digest (BLAKE3) when it comes back to RAM. With `KV_CACHE_LRU_KEY` it is encrypted
  (AES-256-GCM), on disk and on S3; S3 is refused without a key unless the settings say so. A damaged content is given up and read
  again by the engine, never served. Users are stored as digests, prompts only as digests of their tokens.

## Run it

```bash
npm run build                                          # or cargo build --release: target/release/kv-cache-lru
cp kv-cache-lru.example.toml /etc/kv-cache-lru.toml    # every setting, with its default
kv-cache-lru serve                                     # the daemon; SIGTERM writes what is only in RAM (`farewell`), then stops it
kv-cache-lru stats                                     # what each level holds, as JSON
kv-cache-lru forget someone@example.com                # deletes every context of a user
```

With Docker, in a container of its own, so that it stays when an engine restarts:

```bash
docker build -t kv-cache-lru .
docker run -d --name kv-cache-lru --restart unless-stopped -v ./kv-cache-lru.toml:/etc/kv-cache-lru.toml:ro \
  -v kv-cache-lru-run:/run/kv-cache-lru -v kv-cache-lru-store:/var/lib/kv-cache-lru kv-cache-lru
```

Then mount `kv-cache-lru-run` in the engine's container; nothing else is shared (the contents are passed as open files). The daemon
runs there as user 10001: an engine that is not root needs that group to open the socket.

On a server reached over SSH, from a clone of this repository:

```bash
npm run deploy -- <host> build                     # the image of the last commit, built on the server
npm run deploy -- <host> start my-settings.toml    # also: status, stop
```

| Environment | What for |
| --- | --- |
| `KV_CACHE_LRU_KEY` | 64 hexadecimal digits: encrypts the disk and S3 |
| `KV_CACHE_LRU_S3_URL` | the [address of S3](#s3); wins over the one of the settings, and turns S3 on without an `[s3]` section |
| `KV_CACHE_LRU_S3_BUCKET` | one bucket for every model, when the address names none |

`deploy` gives the daemon those that are set where it runs.

`/metrics` (Prometheus) and `/health` are on port 8888: hits, misses and tokens by level, seconds of reading saved, bytes and
entries against their limits, what the contents would take without shared blocks (`content_bytes`), time of the moves, departures and
their reason, refusals.

### S3

One address says where S3 is and how to enter: `s3://KEY:SECRET@SERVICE/BUCKET/FOLDER`, in `s3.url` or in `KV_CACHE_LRU_S3_URL`. Without
a bucket, each model has its own, named after it, which the daemon makes with the first context it sends there.

| Address | Where the contexts of `deepseek-v4.1-flash` go |
| --- | --- |
| `s3://KEY:SECRET@s3.example.com/?region=eu` | the bucket `deepseek-v4-1-flash` of that service |
| `s3://KEY:SECRET@/?region=eu-west-3` | the same bucket at AWS, which an address without a service means |
| `s3://KEY:SECRET@s3.example.com/caches?region=eu` | the bucket `caches`, with those of every model; made if it is missing |
| `s3://KEY:SECRET@localhost:9000/?ssl=false` | a service without TLS |

- What comes before the first `/` is the service, never a bucket.
- In the key and in the secret, write `/`, `?` and `%` as `%2F`, `%3F` and `%25`. Temporary keys add `&session_token=...`.
- Nothing else is read, no `AWS_*` variable either. Without a key, the requests are not signed.
- Several machines can use the same address: each daemon writes in a folder of its own.

The rights that the key needs, and what happens when someone else has a bucket of that name: [RULES.md](RULES.md#s3).

## Inputs and outputs

An engine gives the tokens of a context with its content, the positions it can start again from, the time reading took, and
optionally the user and the guarantee. For a prompt, it gets the longest stored start worth loading: its position, its level, the
time to wait, then the content. The full contract is in [RULES.md](RULES.md).

The C++ client is one header, [`clients/cpp/kv_cache_lru.hpp`](clients/cpp/kv_cache_lru.hpp), without dependency:

```cpp
kv_cache_lru::Client client("/run/kv-cache-lru/kv.sock", "deepseek-v4.1-flash/build-and-settings");

kv_cache_lru::State state;          // after an answer: returns at once, a thread sends it
state.tokens = tokens;
state.points = {tokens.size() - 1}; // where the engine can start again from, besides the end
state.content = bytes;
state.read_s = 9.5;
state.owner = "someone", state.keep_s = 3600;   // sure to stay for an hour after its last use
client.keep(std::move(state));

kv_cache_lru::Found found;          // before a prompt is read
kv_cache_lru::Content content;
if (client.find(prompt, already_have, prompt.size() - 1, tokens_per_second, -1, found) &&
    client.open(found, 1000, content) == kv_cache_lru::Fetch::ready)
    load(content.data(), content.size(), found.at);
```

`client.keep(state, bytes, write)` does without the copy: `write` fills the daemon's memory itself, in the thread that calls, and the
call says whether the content is kept. `client.answers()` tells whether a daemon is there.

An engine that cuts its contexts in pages names each one by a digest of its tokens and of all those before, and asks which ones are
there and worth loading. The Python client, [`clients/python/kv_cache_lru`](clients/python/kv_cache_lru/client.py), needs the standard
library alone:

```python
client = Client('/run/kv-cache-lru/kv.sock')
client.keep_pages(space, [(digest, [buffer]), ...], before, tokens=..., read_seconds=...)   # those that follow `before`
found = client.find_pages(space, digests, page_tokens=64, tokens_per_second=5_000, use=True, bring=True)
for place, buffer in zip(found.places[:found.worth], buffers):
    client.read(place.content, [(place.at, [buffer])], wait=10)
```

### SGLang

[`kv_cache_lru.hicache`](clients/python/kv_cache_lru/hicache.py) is a storage that SGLang loads by itself. Put `clients/python` in its
`PYTHONPATH`, mount the daemon's socket, and add to its command line:

```bash
--enable-hierarchical-cache --hicache-mem-layout page_first_direct --hicache-io-backend direct \
--hicache-storage-backend dynamic --hicache-storage-backend-extra-config '{
  "backend_name": "kv-cache-lru", "module_path": "kv_cache_lru.hicache", "class_name": "KvCacheLru",
  "interface_v1": 1, "hicache_storage_pass_prefix_keys": true, "tokens_per_second": 5000}'
```

| Option | Default | What for |
| --- | --- | --- |
| `socket` | `/run/kv-cache-lru/kv.sock` | the daemon |
| `tokens_per_second` | 5000 | how fast this model reads a prompt: what is worth a place on the disk or S3, and a load from there |
| `keep` | | seconds for which a context is guaranteed after each use |
| `tag` | | what else changes the bytes of a page, as other weights under the same name |
| `readers` | 4 | threads that copy pages |

- It keeps the attention and what goes with it: sliding windows, states of linear attention, the pools of a draft. A context is found as
  far as all of them are there.
- SGLang has the recent pages in its own RAM already: a few GiB are enough for the daemon's, give it the disk.
- Without `hicache_storage_pass_prefix_keys`, each turn of a long conversation counts as a short context.
- `--hicache-write-policy write_through` keeps every context at once, so that it is there after a restart of SGLang; `write_back` keeps
  it when it leaves the card.
- `--page-size 64` for a model that SGLang cuts in pages of one token, as Muse Glimmer: 12,000 tokens come back in 651 ms instead of 1,217.
- With the other layouts, and for the states that SGLang gives whole (Qwen4's), each page goes through a copy.
- It refuses at the start the pools it cannot keep: those without bytes of their own, and with several cards the ones that each rank has for
  itself beside an attention they share (multi-head latent attention).

## Measured

### With an engine

On one A100 80 GB (2027-01-01), DeepSeek V4.1 Flash in Strata, 8 places of 131,072 tokens, no mark from the client. The daemon was
the version that kept each content as one file, not yet by blocks. Median wait for the first word; "before" is the same engine
without these changes. Finding the common starts is a change of the engine, useful
without the daemon too; the daemon adds the conversations that lost their place, and everything after a restart.

| Case | Before | The engine finds the common starts | The same, with kv-cache-lru |
| --- | ---: | ---: | ---: |
| a document of 30,000 tokens, first person | 10.4 s | 9.9 s | 10.3 s |
| the same document, 3 other people in turn | 8.1 s | 0.36 s | 0.39 s |
| 8 people at once on a document nobody has read | 61 s | 10.8 s | 11.9 s |
| instructions of 2,700 tokens, third use and after | 1.6 s | 0.14 s | 0.14 s |
| 12 conversations on 8 places, coming back | 1.9 s | 1.9 s | 0.17 s |
| a conversation of 106,000 tokens after a restart of the engine | 24 s | 24 s | 0.48 s |
| the same after a restart of the engine and of the daemon, from the disk | 24 s | 24 s | 0.62 s |
| a short question while a document of 110,000 tokens is read | 5.8 s | 5.9 s | 6.0 s |

12 people for 3 minutes, half of them on a text they share, who leave one time in four (RAM of the daemon limited to 300 MiB, daemon
restarted in the middle): 132 answers and a first word after 5.9 s (26 s at most), against 64 answers and 15.7 s (82 s at most)
before. No wrong answer, no failure.

The 24 s after a restart are what the same conversation took to be read the first time: without the daemon, it is read again.

### The daemon alone

On a busy 96-core server with NVMe disks (2027-01-01), with 11 real states of DeepSeek V4.1 Flash, 15 to 116 MB each, several of them
on the same text. The first column is the version that kept each content as one file. Medians; the disk was read past its cache.

| | One file each | By blocks | By blocks, `zstd` |
| --- | ---: | ---: | ---: |
| room on the disk for the 466 MB | 466 MB | 294 MB | 272 MB |
| 49 MB (33,000 tokens) from the disk | 50 ms | 17 ms | 19 ms |
| 116 MB from the disk | 92 ms | 37 ms | 43 ms |
| 321 MB (250,000 tokens of noise) from the disk | 240 ms | 85 ms | |
| 49 MB from RAM | 1.2 ms | 1.0 ms | 1.2 ms |
| the same once RAM had to gather it | | 10 ms | 13 ms |
| a prompt of 100,000 tokens looked up among 4,000 conversations | 5.3 ms | 0.4 ms | |
| processor time to keep the 466 MB and write them | 0.4 s | 0.7 s | 1.1 s |
| processor time to load them | 0.6 s | 0.5 s | 0.6 s |

**When to compress.** zstd saves 9 % of these states, whose numbers are dense already, for 1.5 s of one core for each new GB. A load
from the disk takes 7 to 16 % longer from 32 MB up, about a quarter longer under 16 MB, where there is little to save: hence
`compress_from = "16MiB"`. A higher zstd level saves no more. It is worth it on S3 first, where room is paid for and the network is
slower than zstd, then on a disk that is too small, and in RAM last. Other engines write other states: compare
`kv_cache_lru_bytes` with and without it.

`clients/cpp/speed.cpp` times a daemon from an engine's side.

### With the pages of SGLang

On the same server (2027-01-01), the storages called as SGLang's controller does, on pages of 64 tokens with the size of each model's
attention, full of noise. Medians of 5; `file` and `fast_file` are SGLang's own storages.

| 16,384 tokens, 256 pages | `file` | `fast_file` | `fast_file`, 4 readers | kv-cache-lru |
| --- | ---: | ---: | ---: | ---: |
| Muse Glimmer 1.5 30B (218 MB) from the disk | 712 ms | 596 ms | 169 ms | 89 ms |
| the same from memory | 122 ms | 46 ms | 20 ms | 24 ms |
| Qwen4 35B-A3B (268 MB) from the disk | 920 ms | 733 ms | 207 ms | 100 ms |
| the same from memory | 146 ms | 43 ms | 19 ms | 22 ms |
| 100,000 tokens looked up | 4.8 ms | 5.8 ms | 4.6 ms | 2.0 ms |

`tests/integration/sglang/speed.py` gives them.

On a card, an H100 that other programs shared (2027-01-01): SGLang with the first 8 layers of each model and its draft, prompts of
3,000 to 12,000 tokens, 24 tokens written.

- **Muse Glimmer 1.5 30B**: 12,000 tokens are read in 1.8 to 2.0 s, come back from SGLang's RAM in 627 ms and from the daemon in 651 ms,
  the writing included. The values of the first token are the same to the last digit from the card, SGLang's RAM and the daemon, and so are
  the answers: alone, four people at once, on the next turn of a conversation, after a restart of SGLang, and once the daemon was stopped
  (read again) then started again.
- **Qwen4 35B-A3B**: two readings of the same prompt already differ there. Over 500 tokens, the values after a context taken from the
  daemon are as far from a first reading (0.08 to 0.10 on average) as a second reading is (0.07 to 0.10); after a wrong context,
  0.22 to 0.26. The same after a restart of SGLang.
- Sending every context to the storage at once (`write_through`) instead of when it leaves the card (`write_back`) cost nothing
  measurable on Muse: 1.82 s in both cases for a prompt of 15,000 tokens, the pool full.

### Conversations of loco

Bienenelfe-Mini (experts in 2 bits, attention in 8) on 6 cores of the same server (2027-01-01), one conversation in the engine's
memory: each turn of 40 tokens comes after another conversation took its place. What it waits besides the reading of those 40
tokens: the state found, loaded and copied in the engine. Medians of 5; "its files" is loco's own store, a directory.

| | read again | its files, from memory | from the disk | kv-cache-lru, from memory | from the disk |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2,000 tokens | 2.5 s | 38 ms | 156 ms | 36 ms | 51 ms |
| 8,000 tokens | 9.7 s | 61 ms | 205 ms | 40 ms | 73 ms |
| 32,000 tokens | 61 s | 204 ms | 606 ms | 103 ms | 169 ms |
| room on the disk in the end | | | 2,245 MB | | 730 MB |

After a restart of the engine, they come back from the disk in the same time.

Not measured: S3 at a cloud provider. The S3 level was checked against two local servers, one of which checks the signatures.

## Develop

```bash
npm run test:ci                        # clippy, unit and integration tests (the C++ and Python clients included)
KV_CACHE_LRU=target/release/kv-cache-lru npm run test:sglang    # its storage, in an environment that has SGLang
npm run remote -- <host> [test|build]  # the same on another machine over SSH
KV_CACHE_LRU_TEST_S3_URL=s3://... npm run test:s3    # makes buckets of its own there, and deletes them
```

| Folder | What |
| --- | --- |
| `src/policy.rs`, `src/speed.rs` | the score, the limits, what is worth loading |
| `src/store/` | the entries, the room of each level, the moves, the cleaner |
| `src/blocks/` | how contents are cut, compressed, put together, and the table of the blocks and of their packs |
| `src/tiers/` | RAM (memfd), disk, S3, encryption |
| `src/server/`, `src/wire.rs` | the socket and its messages |
| `clients/` | the C++ and Python clients, and the storage for SGLang |
| `migrations/` | the SQLite metadata |
| `scripts/` | the checks and the daemon on another machine, over SSH |

## Licence

[MIT](LICENSE).
