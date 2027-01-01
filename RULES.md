# Rules for integrators

What an engine, an operator and a maintainer can rely on. Presentation and measures: [README.md](README.md).

## Public API

Three surfaces are public: the socket's messages, the C++ client (`clients/cpp/kv_cache_lru.hpp`), and the settings with the command
line (`kv-cache-lru.example.toml` lists every setting with its default). The Rust modules, the files under `dir` and the objects on
S3 are internal.

### Messages

One connection carries one request at a time; an engine opens as many as it needs. A frame is two unsigned 32-bit little-endian
lengths, a header of `name=value` lines, then a body. At most one file descriptor comes with its first bytes (`SCM_RIGHTS`). Tokens
are unsigned 32-bit little-endian integers. Durations are in seconds, `guaranteed_until` in milliseconds since 1970.

| `op` | Request | Answer |
| --- | --- | --- |
| `reserve` | `tokens`, `bytes` | `ticket`, and the file to write the content in |
| `commit` | `ticket`, `space`, `owner`, `shared` (1 or 0), `points` (separated by commas), `turn`, `keep`, `read_seconds`; body: the tokens | `id`, `guaranteed_until` (0: no guarantee) |
| `find` | `space`, `floor`, `limit`, `tokens_per_second`, `keep`; body: the prompt's tokens | `id`, `at`, `tokens`, `bytes`, `level`, `wait`; no `id`: nothing useful |
| `open` | `id`, `wait_ms` | `state`: `ready` with `bytes` and the file, `coming`, or `gone` |
| `forget` | `owner` | `forgotten`: how many entries |
| `stats` | | body: JSON |

A refusal answers `refused`: `too short`, `too large`, `no room` or `invalid request`.

- **`space`** names who can read a content: put the model, the build and every setting that changes the bytes in it. Nothing is ever
  found across two spaces. The daemon never looks inside a content.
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

### What an engine must do

- Treat every answer but `ready` as "not kept" and read the prompt. Without the daemon, an engine serves as if nothing were kept.
- Check a content before it uses it (its format, its tokens), as it would a file.
- Write the content in the reserved file before `commit`. A ticket belongs to its connection: closed, its room is given back.

## Operating it

- One daemon for each `dir`: a second one refuses to start. Several daemons can share a bucket, each with its own `s3.prefix`: **a daemon
  deletes the objects under its prefix that it does not know** when it starts.
- The socket has no password: whoever can open it can read every context. Keep its folder to the engines. `/metrics` names no user.
- Give the bucket a lifecycle rule that deletes objects at `max_age` and aborts incomplete uploads after a day: it covers a
  daemon that never comes back.
- Losing `KV_CACHE_LRU_KEY`, or changing it, loses the contents on disk and on S3: they are read again by the engines.
- Contexts kept for one person can speed up another one's prompt when both start with the same text. Someone who measures the wait for
  the first word can therefore tell that a text was read recently. Put the group in `space` where that matters.
- A guarantee holds against room, idle time and restarts, not against `max_age`, a lost disk, a `forget`, or a daemon killed before it
  wrote (a guaranteed context is written at once; the others after `write_after`).

## Versions

The version in `Cargo.toml` follows semantic versioning and is raised by the developer alone. Until 1.0, a minor version may break the
contract above and a patch may not.

Breaking, so to be agreed before it is done: removing or renaming an operation, a field, a setting or a metric; changing the meaning or
the unit of one; changing the frame; an incompatible change of the C++ client. Adding an optional field, a setting with a default or a
metric is not breaking: both sides ignore the fields they do not know. Metadata changes come with a migration in `migrations/`.
