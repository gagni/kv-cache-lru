# Rules for integrators

What an engine, an operator and a maintainer can rely on. Presentation and measures: [README.md](README.md).

## Public API

Four surfaces are public: the socket's messages, the C++ client (`clients/cpp/kv_cache_lru.hpp`), the Python one
(`clients/python/kv_cache_lru`, with the options of its storage for SGLang), and the settings with the command line
(`kv-cache-lru.example.toml` lists every setting with its default, the README the variables of the environment). The Rust modules, the
files under `dir` and the objects on S3 are internal.

### Messages

One connection carries one request at a time; an engine opens as many as it needs. A frame is two unsigned 32-bit little-endian
lengths, a header of `name=value` lines, then a body. At most one file descriptor comes with its first bytes (`SCM_RIGHTS`). Tokens
are unsigned 32-bit little-endian integers. Durations are in seconds, `guaranteed_until` in milliseconds since 1970.

| `op` | Request | Answer |
| --- | --- | --- |
| `reserve` | `tokens`, `bytes` | `ticket`, and the file to write the content in |
| `commit` | `ticket`, `space`, `owner`, `shared` (1 or 0), `points` (separated by commas), `turn`, `keep`, `read_seconds`; body: the tokens | `id`, `guaranteed_until` (0: no guarantee) |
| `find` | `space`, `floor`, `limit`, `tokens_per_second`, `keep`; body: the prompt's tokens | `id`, `at`, `tokens`, `bytes`, `level`, `wait`; no `id`: nothing useful |
| `reserve_pages` | `space`, `before`, `bytes`; body: the digests of the pages before | `ticket`, and the file to write the pages in |
| `commit_pages` | `ticket`, `space`, `owner`, `before`, `tokens`, `keep`, `read_seconds`; body: the digests of the pages before, then the digest and the bytes of each page | `id`, `guaranteed_until` |
| `find_pages` | `space`, `before`, `page_tokens`, `tokens_per_second`, `keep`, `use`, `bring` (1 or 0); body: the digests of the pages before, then of those looked for | `pages`, `wait`; body: for each page looked for, the `id` of its content, where it starts there, its bytes (all 0: not there) |
| `open` | `id`, `wait_ms` | `state`: `ready` with `bytes` and the file, `coming`, or `gone` |
| `forget` | `owner` | `forgotten`: how many entries |
| `stats` | | body: JSON |

A refusal answers `refused`: `too short`, `too large`, `no room` or `invalid request`.

- **`space`** names who can read a content: put the model, the build and every setting that changes the bytes in it. Nothing is ever
  found across two spaces. The daemon never looks inside a content. Start with the name of the model and a `/`: on S3, what comes before
  the first `/` names the bucket.
- **`points`** are the positions the engine can start again from besides the end. `find` answers the furthest one where the prompt
  still has the same tokens, past `floor` (what the engine has already) and up to `limit`.
- **`turn`** is the point that tells a conversation: a later context of the same owner with the same tokens up to there replaces this
  one. Without it, only an identical context does.
- **`owner`** is any text that names a user. Without it nobody owns the context: it can be replaced by anyone's next turn, and
  `forget` does not reach it. `shared=1` is a start many people have in common: it has no owner, and only an identical one replaces it.
- **`keep`** is the guarantee asked for, limited by `guarantee.longest`; `guarantee.default` applies without it, to every context.
  `commit` says whether it was granted. Each use renews it, and the next turn of the conversation takes it over.
- **`read_seconds`** and **`tokens_per_second`** are the engine's own measures. Without them (0) nothing is worth the disk or S3.
- The file of `open` is for reading only. It stays valid while the engine holds it, even if the entry is deleted.

An engine that cuts its contexts in equal pages uses the operations with `_pages` instead of `reserve`, `commit` and `find`:

- A page is named by 16 bytes, a digest of its tokens and of all those before it in its context. In the bodies, the other numbers are
  unsigned 64-bit little-endian integers; `open` takes an `id` as 16 hexadecimal digits.
- **`before`** is the number of pages that come first in the same context: give them all. Pages kept in one `commit_pages` follow each other
  and leave together, and no later than the ones before them. `reserve_pages` answers `no room` rather than deleting those.
- **`tokens`** is what the context holds at the end of these pages: it decides at which levels they are kept, with those before them.
- **`pages`** is how many of the pages looked for, without a hole from the first one on, save the most time (`page_tokens` and
  `tokens_per_second`; with a speed of 0, all of them are worth it), and **`wait`** the seconds until they are in RAM. The places of the
  others are given too.
- **`use`**: those pages and the ones before them count as used, and `keep` guarantees them. **`bring`**: they start to come to RAM.

### What an engine must do

- Treat every answer but `ready` as "not kept" and read the prompt. Without the daemon, an engine serves as if nothing were kept.
- Check a content before it uses it (its format, its tokens), as it would a file.
- Write the content in the reserved file, and unmap it, before `commit`: from then on nobody can change it. One that is still mapped for
  writing is copied. A ticket belongs to its connection: closed, its room is given back.
- To share blocks, write what two contexts have in common as the same bytes in the same order, about 64 KiB of them at least. Where they
  are in the content does not matter.

## Operating it

- One daemon for each `dir`: a second one refuses to start.
- The socket has no password: whoever can open it can read every context. Keep its folder to the engines. `/metrics` names no user.
- Blocks are written in packs, one for each write. A pack is written again once an eighth of it is unused or at `max_age`, and deleted
  when nothing in it is used: a level holds it twice meanwhile, so leave the largest content free beyond `max`.
- Besides `ram.max`, the daemon takes about 1 % of the size of the three levels for its table (170 bytes for each block; `block = "64KiB"`
  divides that by four, and shares a little less), and the size of the contents that RAM gathered while engines read them.
- Changing `block` only applies to new contents; `compression` and `compress_from` to what is written from then on.
- `forget` deletes the entries of a user at once, and what was theirs alone in the packs within seconds (by `max_age` at the latest if the
  daemon stops before it is done).
- Losing `KV_CACHE_LRU_KEY`, or changing it, loses the contents on disk and on S3: they are read again by the engines. Change it before
  it has encrypted 2^32 blocks, about 64 TiB.
- An older version does not read the metadata of a newer one: to go back, empty `dir` first.
- Contexts kept for one person can speed up another one's prompt when both start with the same text. Someone who measures the wait for
  the first word can therefore tell that a text was read recently. Put the group in `space` where that matters.
- Guaranteed contexts count whole against `guarantee.share`, whatever they have in common.
- A guarantee holds against room, idle time and restarts, not against `max_age`, a lost disk, a `forget`, or a daemon killed before it
  wrote (a guaranteed context is written at once; the others after `write_after`, or when it is asked to stop, within `farewell`: give it
  longer on a slow disk, and more than that to what kills it, `docker stop -t` or `--stop-timeout`).

### S3

- **Folders.** Each daemon writes in a folder of its own in the buckets, `kv-cache-lru/<number>`, whose number is in its `dir`, or in the
  one that its address names. **When it starts, a daemon deletes the packs of its folder that it does not know**: never give the
  same folder to two daemons, nor start one on a copy of another one's `dir`.
- **Names.** The bucket of a model takes its name in lower case, with `-` in place of what is neither a letter nor a digit, and 63
  characters at most; `kv-cache-lru-` comes before a name of less than three.
- **Whose bucket.** A bucket that you name is used as it is, whoever made it. One that the daemon names has to belong to the account of
  the key: at most services the names are common to all customers, and anyone could be waiting behind the name of a model. Otherwise it is
  refused, the log says why, and S3 is left alone for a minute at a time, for every model. Name a bucket then.
- **Rights of the key.** List, read, write and delete objects. Make buckets, unless the one that you name exists. List the buckets, at
  the services that answer `BucketAlreadyExists` for those of the account too.
- **Lifecycle.** Give each bucket, those that the daemon makes too, a rule that deletes objects a day after `max_age` and aborts incomplete
  uploads after a day: it covers a daemon that never comes back, and the changes below.
- **Changing the address.** With another bucket, what was sent before is still read where it is. With another service or another folder it
  is lost (the engines read it again), and its objects stay until the rule deletes them.

## Versions

The version in `Cargo.toml` follows semantic versioning and is raised by the developer alone. Until 1.0, a minor version may break the
contract above and a patch may not.

Breaking, so to be agreed before it is done: removing or renaming an operation, a field, a setting or a metric; changing the meaning or
the unit of one; changing the frame; an incompatible change of the C++ client. Adding an optional field, a setting with a default or a
metric is not breaking: both sides ignore the fields they do not know. Metadata changes come with a migration in `migrations/`.
