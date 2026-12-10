# ADR 0002: M0 uses a single-block file path

- Status: accepted for M0; superseded by ADR 0003 (M1)
- Date: 2026-11-23

## Context

The target storage model is Chunk (64 MiB) → Slice → Block (4 MiB), with overlapping slices and asynchronous compaction. Implementing all layers before any end-to-end test would delay validation of the two critical properties: crash safety and metadata restart correctness.

## Decision

M0 stores each file as one block addressed by the BLAKE3 digest of its plaintext. The metadata records `c/`, `s/`, and `b/` keys from day one, but always with a single entry. Compression and encryption are deferred to M1.

## Consequences

- Files larger than the future block size cannot be represented efficiently in M0; this is acceptable because M0's DoD is correctness on MinIO plus restart recovery, not throughput.
- The metadata layout does not change in M1: only the number of entries per `ChunkMap` grows, plus codec fields in `BlockMeta`.
- Crash tests inject a failure between object storage PUT and the metadata batch commit. The expected result is an orphan object and no visible file.
