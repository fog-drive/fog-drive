# ADR 0003: M1 implements the full chunk/slice/block engine

- Status: accepted
- Date: 2026-12-10

## Context

ADR 0002 deferred the real storage model to keep M0's crash-safety and restart tests honest. M1 now needs the production path: files larger than one block, random writes, compression, optional encryption, compaction, and a block cache, while preserving the M0 invariant that data objects are written before metadata pointers.

## Decision

- **Chunking**: a file is addressed by 64 MiB chunks (`chunk_index = offset >> 26`). A write is split at chunk boundaries and into blocks of at most 4 MiB; each block has a slice in its logical chunk.
- **Upload**: distinct blocks within a write are uploaded concurrently, with concurrency based on available CPUs and capped at eight. A failed or 60-second-timed-out volume is skipped for that block and another eligible volume is tried; the configured number of replicas must be written before metadata is committed.
- **Overlapping slices**: a new write supersedes only the overlapping regions of older slices. Older slices survive as their non-overlapping prefix/suffix (splitting when the new segment is interior), so reads never lose data outside the write window.
- **Read resolution**: reads pick the slice with the highest `slice_id` covering each offset (ids are allocated from a monotonic counter, so they order correctly even when `written_at` ties). Gaps inside the file size read back as zeros.
- **Compaction**: `compact_chunk` merges overlapping slices of one chunk into disjoint slices, carrying `block_offset` forward so partial blocks stay readable, and retires superseded blocks through the refcounted GC path.
- **Codec pipeline**: segments are zstd-compressed (level 3, falling back to raw when expansion occurs) and, when a key is configured, encrypted with XChaCha20-Poly1305 using a fresh random 24-byte nonce per block. `BlockMeta` records the codec and nonce; the BLAKE3 checksum covers the plaintext and is verified after decode.
- **Dedup**: blocks are content-addressed by the plaintext digest, so identical segments share one object; `BlockMeta.refcnt` counts live references.
- **Crash safety**: unchanged from M0 — objects are PUT before the metadata batch commits; the injected crash test still asserts orphan-only outcomes.

## Consequences

- Slice records accumulate under random-write workloads until compaction runs; `ChunkMap` growth is bounded by compaction, which is intentionally still synchronous in M1 (an async GC/scheduler is M2+).
- The block cache is a single in-memory `HashMap` with capacity-based eviction; a three-tier cache (memory → local SSD → object store) is deferred.
- Compression is applied before encryption, so ciphertext of compressible data is still small; changing the codec of an existing block requires rewriting it (metadata is codec-agnostic).
- The HTTP API (M3) gains `?offset=` / `?length=` range reads to exercise the chunked read path.
