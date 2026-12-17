# ADR 0001: Metadata lives in a single SlateDB instance

- Status: accepted for M0
- Date: 2026-11-23

## Context

fog-drive needs a metadata store that requires no separate database process and can be backed up by copying an object-store prefix. SlateDB provides an LSM tree directly on object storage, a single-writer model, and atomic `WriteBatch`.

## Decision

All metadata is stored in one SlateDB database on exactly one object-store backend. Data volumes may be numerous; the metadata backend may not. `fog-drive-meta` is the only crate allowed to call SlateDB.

Writes use `WriteBatch` for atomicity. SlateDB's in-memory WAL/MemTable already coalesces durable flushes; M0 relies on that mechanism rather than adding a second user-space buffer. Explicit `flush()` / `WriteHandle::await_durable()` are exposed for tests and future `fsync` semantics.

Multi-process protection and multi-writer concurrency are deferred. `gen/epoch` and an epoch-check helper exist, but startup and write operations do not enforce writer fencing. Until coordination is implemented, operators must run only one process per store at a time.

## Consequences

- Metadata durability is eventually consistent within SlateDB's flush window. The default window remains a product decision (200 ms vs 20 ms); M0 keeps it configurable and does not claim POSIX `fsync`.
- Metadata write latency and request count are the primary cost drivers. A p99 measurement harness must be added before performance claims are made.
- SlateDB's API is unstable. Pinning version `0.18.1` and isolating all calls in `fog-drive-meta` limits blast radius.
