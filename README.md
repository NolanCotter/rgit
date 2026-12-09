# rgit

A Rust reimplementation of Git's core command paths, built for two things:
a much smaller binary than C Git on the operations developers run all day
(`init` / `add` / `commit`), and much faster bulk workflows through an
opt-in persistent batch mode.

**Status: experimental prototype.** The hot paths are real, tested against
system Git byte-for-byte where it matters, and fast — but this is not yet
a complete Git replacement. Feedback, bug reports, and testers welcome.

## Architecture

Two binaries:

- **`rgit`** — the hot binary (~400–460 KB depending on opt level).
  Dependency-free Rust implementations of `init`, `add`, `commit`, and
  `batch`: SHA-1, pack writing *and reading* (index v2, ofs/ref-delta),
  index v2 with TREE cache-tree, hooks execution, clean filters.
  Anything outside the deliberately small hot subset falls back
  *before* mutating state.
- **`rgit-full`** — the full implementation built on
  [gix](https://github.com/GitoxideLabs/gix) (status, log,
  clone/fetch, hooks/filters, …).

The hot binary `execvp`s a sibling/system `rgit-full` for anything else,
and system `git` if none is found — so `rgit` never has to be a complete
Git to be useful day to day. Push is currently delegated to system git
(gix 0.91 has no send-pack).

Repositories are real `.git` directories throughout: everything rgit
writes passes `git fsck --strict`, and system Git reads rgit's packs,
index, and cache-tree without complaint.

## Batch mode

`rgit batch` reads a NUL-separated argv stream from stdin and executes a
sequence of hot commands in **one process** — no process startup per
command:

```sh
printf 'add\0.\0\0commit\0-m\0import\0\0' | rgit batch
```

Sequences of `add` + `commit` run transactionally in memory: files are
scanned, hashed, and packed by worker threads (parallel scan, then chunked prepare), the
bulk pack is written by a background thread while trees are built, and
the result publishes as bulk+final packs, one index write, one ref update, and a
batched reflog append. If anything falls back or fails partway, nothing
is published. Unsupported shapes execute the literal command loop
in-process.

## Performance

Measured on one Linux host (8-core VM, shared/loaded — treat absolutes
with care, ratios are the point), medians of 5 runs, release builds:

| workload | git | rgit | ratio |
|---|---:|---:|---:|
| add+commit, 2,000 files in 20 dirs | 880.7 ms | 38.8 ms | 23× |
| add+commit ×100, one file each (batch mode) | 2,310.1 ms | 19.6 ms | 118× |
| binary size | 4,066,232 B (`/usr/bin/git`) | 404,408 B | 10.1× smaller |

The hot binary is linked with `opt-level = "z"` by `scripts/build-hot.sh`
to stay near a tenth of Git's size; the default release profile keeps
`opt-level = 3` for speed. `rgit batch` also reuses unchanged subtrees
between commits, so long commit streams over large indexes cost far less
than one full tree rebuild per commit.

`scripts/bench.sh` reproduces these numbers (git runs one process per
command; rgit runs the same command stream through `batch` — that
execution-model difference is exactly what batch mode exists to remove).

## Build & test

Requires Rust 1.95+ (edition 2024). The hot binary links system `libz`;
`rgit-full` is pure Rust via gix.

```sh
scripts/build-hot.sh   # builds rgit + rgit-full, prints binary sizes
cargo test             # parity suite: rgit vs system git, byte-compared
scripts/bench.sh --runs 5
```

## Limitations

- SHA-1 repositories only. The hot path refuses SHA-256, partial-clone,
  sparse-index, split-index, and index-v4 repositories (and delegates).
- The hot path is intentionally conservative: hooks, filters/CRLF/LFS
  shapes it doesn't understand, submodules, worktrees, signing, etc.
  delegate to `rgit-full`/system git rather than being approximated.
- Not yet a drop-in replacement for all of Git. It is a fast, small
  core for the everyday `init`/`add`/`commit` loop plus a batch mode
  for bulk imports, with the long tail delegated.

## License

GPL-2.0-only. See [LICENSE](LICENSE).
