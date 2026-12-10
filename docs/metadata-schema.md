# Metadata schema

This document is the implementation-level source of truth for the SlateDB keyspace. The README is a summary; when they disagree, this file wins.

## Encoding rules

- All numeric values embedded in keys are **big-endian**, so lexicographic order equals numeric order and prefix scans work.
- Keys use the form `{table}/{field...}` where `{table}` is a single ASCII letter or a short word.
- Values are JSON unless explicitly stated otherwise. JSON keeps M0 debuggable; a compact binary encoding can be introduced via an ADR without changing key layout.

## Keyspace

| Key | Value | Purpose |
|---|---|---|
| `i/{inode_id:u64}` | `InodeRecord` | inode metadata (kind, parent, size, timestamps) |
| `d/{parent:u64}/{name}` | `u64` BE bytes | directory entry; the only authoritative name index |
| `c/{inode:u64}/{chunk:u32}` | `ChunkMap` | ordered slice list for one 64 MiB chunk; `chunk` is a u32 index, offsets inside are chunk-relative |
| `s/{slice_id:u128}` | `Vec<BlockRef>` | physical blocks belonging to a slice |
| `b/{block_id:32bytes}` | `BlockMeta` | object location, checksum, refcount, state |
| `x/{inode:u64}/{name}` | bytes | extended attributes (reserved) |
| `l/{inode:u64}` | string | symlink target (reserved) |
| `v/{inode:u64}/{version:u32}` | `VersionSnapshot` | version history (M5) |
| `trash/{inode:u64}` | `TrashEntry` | trash (M5) |
| `share/{token}` | `ShareEntry` | share links (M5) |
| `q/{uid:u64}` | `QuotaUsage` | quota (M5; v1 scope undecided) |
| `gen/epoch` | `u64` BE bytes | writer generation for fencing |
| `gen/next_inode` | `u64` BE bytes | inode id allocator |
| `gen/next_slice` | `u64` BE bytes | slice id allocator |
| `gen/next_seq` | `u64` BE bytes | GC sequence allocator |
| `gcq/{seq:u64}` | `GcTask` | delayed deletion queue |
| `journal/{txn_id}` | bytes | compensation journal (M1+) |

Root directory is inode `1`. It is created by `MetaStore::ensure_initialized` together with `gen/next_inode = 2`, `gen/next_slice = 1`, `gen/next_seq = 1`, and `gen/epoch = 1`.

## Invariants

1. Data objects are written before metadata pointers. A crash can only leave orphan objects; a pointer to a missing object is forbidden.
2. Block location is recorded only in `b/`. Moving or rebalancing a block updates `b/` and never `c/` or `s/`.
3. Deletion decrements `b/` refcount. When it reaches zero, the block enters `gcq/` with `not_before = now + 24h` and is not physically deleted before that time.
4. `d/{parent}/{name}` is the sole source of truth for name resolution; inode records copy `parent` only for fast traversal.
5. Only one writer holds the epoch. Startup must reject an epoch lower than `gen/epoch`.
6. A slice's `offset`/`len` are chunk-relative; `block_offset` is the offset of the slice's first byte inside its block (nonzero after compaction or when a slice covers only part of a block).
7. Reads take the newest slice (highest `slice_id`) covering each offset; never-written regions inside the file size read back as zeros.
8. New blocks are content-addressed by the BLAKE3 digest of the plaintext, so identical segments deduplicate across files; `BlockMeta.refcnt` counts live slices.

## M0 simplifications (superseded by M1)

- M0 stored each file as one block; M1 implements the full Chunk (64 MiB) → Slice → Block path, including multi-chunk writes, slice trimming, compaction, and an in-memory block cache.
- Compression (`zstd`, level 3) and encryption (XChaCha20-Poly1305, optional) are implemented in M1; the codec and per-block nonce are recorded in `BlockMeta`, and the checksum (`BLAKE3` of the plaintext) is verified after decode.
- A write that extends past EOF zero-fills the gap; reads of never-written regions return zeros instead of an error.
- No multi-tenant keyspace: single-user scope is an explicit M0 assumption awaiting confirmation.
