# fog-drive

> A self-hosted, general-purpose cloud drive engine: **metadata/data separation**, **multiple object stores per instance**, Rust core + Tauri desktop client.

[![status](https://img.shields.io/badge/status-design--phase-orange)]()
[![rust](https://img.shields.io/badge/rust-2024%20edition-dea584)](https://www.rust-lang.org/)
[![tauri](https://img.shields.io/badge/ui-tauri%202-24c8db)](https://tauri.app/)
[![license](https://img.shields.io/badge/license-AGPL--3.0-blue)](./LICENSE)

**English** | [简体中文](./README_ZH.md)

---

## Table of Contents

- [What This Is](#what-this-is)
- [Goals and Non-Goals](#goals-and-non-goals)
- [Architecture Overview](#architecture-overview)
- [Storage Model: File → Chunk → Slice → Block](#storage-model-file--chunk--slice--block)
- [Metadata Layer (SlateDB)](#metadata-layer-slatedb)
- [Multiple Object Stores and Storage Pools](#multiple-object-stores-and-storage-pools)
- [Read/Write Path and Crash Consistency](#readwrite-path-and-crash-consistency)
- [Performance Design](#performance-design)
- [Encryption and Compression](#encryption-and-compression)
- [Cloud Drive Features](#cloud-drive-features)
- [Interfaces and Clients](#interfaces-and-clients)
- [Workspace Layout](#workspace-layout)
- [Configuration Example](#configuration-example)
- [Comparison with Similar Systems](#comparison-with-similar-systems)
- [Key Decisions and Trade-offs](#key-decisions-and-trade-offs)
- [Internal Notes](#internal-notes)
- [Roadmap](#roadmap)
- [Development](#development)
- [License](#license)

---

## What This Is

`fog-drive` is a **self-hostable cloud drive backend plus client**. It does not manage physical disks directly; instead it treats object storage as the disk:

- **Data plane**: files are split into blocks, compressed and encrypted, then stored in one or more S3-compatible object stores (AWS S3, Cloudflare R2, Alibaba OSS, MinIO, RustFS, local directories, ...).
- **Metadata plane**: the file tree, inodes, permissions, block pointers, and reference counts live in [SlateDB](https://slatedb.io/) — an LSM tree built directly on object storage.
- **User plane**: a Rust server exposes HTTP / WebDAV / gRPC, while a Tauri desktop app and a web UI provide a cloud-drive experience.

The core differentiator is the **multi-object-store pool** described in [section 5](#multiple-object-stores-and-storage-pools): a single instance can attach volumes from multiple providers and buckets, new data automatically lands on volumes with free capacity, and you get online expansion, volume decommissioning, and data rebalancing — without downtime or a full migration.

### What This Is Not

- Not an aggregator client that logs into Baidu Drive / OneDrive / Google Drive simultaneously.
- Not a POSIX-conformant filesystem (we do not chase a green `xfstests` run). Semantics are designed for a **cloud drive**: file-level operations, versions, sharing, trash. This lets us drop a large amount of POSIX baggage in exchange for performance and implementation simplicity.
- Not an object storage server. Object storage is provided externally; this project only implements "cloud drive semantics + orchestration".

---

## Goals and Non-Goals

### Goals

| # | Goal |
|---|---|
| G1 | **Metadata/data separation**: metadata in SlateDB, data in object storage; both scale and back up independently |
| G2 | **Multiple backends**: one instance supports many object-store volumes; users expand capacity without downtime |
| G3 | **Cost-efficient expansion**: cold data on cheap backends, hot data on high-throughput backends |
| G4 | **Configurable redundancy**: single copy → cross-volume replication → erasure coding, per directory/tenant |
| G5 | **Crash safety**: no dangling pointers and no loss of acknowledged writes, at any point in time |
| G6 | **End-to-end encryption**: every block is encrypted server-side; keys never leave the server |
| G7 | **Single-binary deployment**: one `fog-drive` executable runs the whole service |
| G8 | **Desktop-first experience**: Tauri client talks directly to the server; the task queue can buffer offline |

### Non-Goals (Current Phase)

- Full POSIX semantics (hardlink limits, `mmap`, file locks, strict atomic `rename`)
- Multi-process access and multi-writer concurrency (deferred; use one process per store)
- Cross-region strongly consistent replication
- Built-in object storage service (we do not play RustFS's S3 gateway role)

---

## Architecture Overview

```mermaid
flowchart TB
  subgraph Clients["Client Layer"]
    Desktop["Tauri Desktop<br/>(file manager / transfer queue / pool admin)"]
    Web["Web UI"]
    WebDAV["WebDAV"]
    CLI["fog-drive CLI"]
  end

  subgraph Server["fog-drive-server (Rust, single process)"]
    API["API Layer<br/>HTTP + gRPC + WebDAV"]

    subgraph Core["fog-drive-core"]
      VFS["Namespace / VFS"]
      Chunk["Chunk / Slice Manager"]
      Cache["Cache Layer<br/>in-memory block cache + local disk cache"]
      Codec["Compression + Encryption"]
      Place["Placement Policy<br/>+ Rebalancer + GC"]
    end

    Meta["fog-drive-meta<br/>Metadata Engine (SlateDB)"]
  end

  subgraph Pool["Storage Pools (many per instance)"]
    V1["Volume A<br/>S3"]
    V2["Volume B<br/>R2 / OSS"]
    V3["Volume C<br/>local dir / MinIO"]
  end

  MStore[("Metadata Volume<br/>dedicated object-store prefix")]

  Desktop --> API
  Web --> API
  WebDAV --> API
  CLI --> API

  API --> VFS
  VFS --> Meta
  VFS --> Chunk
  Chunk --> Cache
  Chunk --> Codec
  Codec --> Place
  Place --> V1
  Place --> V2
  Place --> V3
  Meta --> MStore
```

**The critical boundary**: metadata always lives on exactly one backend (a SlateDB constraint: single writer + conditional writes), while data blocks can live on any number of volumes. This is the precondition for "data scales freely while metadata stays a single source of truth" — see [Metadata Layer](#metadata-layer-slatedb).

---

## Storage Model: File → Chunk → Slice → Block

We reuse JuiceFS's battle-tested four-layer structure, which resolves the tension between **random I/O on large files** and **the minimum write unit of object storage**.

```mermaid
flowchart LR
  F["File inode<br/>size = 150 MiB"] --> C0["Chunk 0<br/>0 – 64 MiB"]
  F --> C1["Chunk 1<br/>64 – 128 MiB"]
  F --> C2["Chunk 2<br/>128 – 150 MiB"]

  C1 --> S1["Slice #7<br/>overwrite 8 MiB @ +16 MiB"]
  C1 --> S2["Slice #3<br/>sequential 64 MiB"]

  S2 --> B1["Block 4 MiB"]
  S2 --> B2["Block 4 MiB"]
  S1 --> B3["Block 4 MiB"]
```

| Layer | Description | Decision |
|---|---|---|
| **Chunk** | Fixed-size split of a file (default 64 MiB), used **only for addressing**; never changes with writes | Immutable → O(1) offset lookup |
| **Slice** | The product of one contiguous write, belonging to a chunk, **may overlap**; reads take the "topmost" slice | Avoids in-place modification of object-store blocks |
| **Block** | Physical storage unit (default 4 MiB); becomes one object after compression + encryption | Small enough to upload concurrently, large enough to avoid API call explosion |
| **Object Key** | `blocks/{vol}/{sha256[0..2]}/{sha256[2..4]}/{block_id}` | Spreads prefixes to avoid hot partitions |

**Why slices may overlap**: object storage does not support in-place rewrites. Repeated writes to the same region stack up multiple slices; reads take the newest one, at the cost of fragmentation. Hence **asynchronous slice compaction**, which merges overlapping slices within a chunk into one new large object and then releases the old blocks (reference count drops to zero). This is JuiceFS's proven approach, borrowed directly.

**The small-file problem**: files smaller than 4 MiB produce objects smaller than a block, causing object-count explosion. Mitigations:

1. Write buffering (default 64 MiB, or flush after 5s idle) to coalesce small files into one large object.
2. **Small-file packing** inside each object: multiple small files share one physical object, with metadata recording `(object_id, offset, len)`.
3. A background `packer` task repacks fragmented blocks into full blocks.

---

## Metadata Layer (SlateDB)

[SlateDB](https://github.com/slatedb/slatedb) writes an LSM tree directly onto object storage: writes go to an in-memory WAL + MemTable and are periodically flushed as SSTs; reads use block caches, bloom filters, and local SST caches. It requires no separate database process — the main reason we chose it.

### Why SlateDB

| Pros | Costs |
|---|---|
| No separate metadata DB process; all state lives in object storage | Every PUT has tens to hundreds of milliseconds of latency |
| Unbounded capacity, inherent replication (object storage's own redundancy) | Billed per request; metadata write amplification directly becomes the bill |
| Same technical direction as ZeroFS; ecosystem maturing quickly | Single-writer model; requires epoch fencing |
| Apache-2.0 | API is not yet stable (breaking changes allowed) |

> **An honest trade-off**: SlateDB converts "metadata also lives in object storage" into **metadata write latency**. Cloud-drive metadata writes (rename, move, mkdir) are far more frequent than block writes, so the metadata layer must implement **write coalescing** (below), and `p99` must be validated continuously in both design and measurement. This is the single biggest technical risk of the whole design.

### Keyspace Design

All keys use **big-endian encoded numbers** so that lexicographic order equals numeric order, enabling range scans.

```
# inode
i/{inode_id:u64}                      -> InodeRecord{ kind, mode, uid, gid, size, nlink,
                                                   atime, mtime, ctime, crtime,
                                                   parent, ext{...} }

# directory entry (name -> inode)
d/{parent:u64}/{name}                 -> inode_id:u64

# block pointers (one per chunk, containing an ordered slice list)
c/{inode:u64}/{chunk:u32}             -> Vec<SliceRef{ slice_id, block_id, offset, len, block_offset, written_at }>
s/{slice_id:u128}                     -> Vec<BlockRef{ block_id, len, offset }>

# physical block (refcount + physical location)
b/{block_id:u128}                     -> BlockMeta{ volume, object_key, size, codec, nonce,
                                                   checksum, refcnt, state }

# extended attributes / symlinks
x/{inode:u64}/{name}                  -> bytes
l/{inode:u64}                         -> target: String

# cloud-drive semantics
v/{inode:u64}/{version:u32}           -> VersionSnapshot{ chunk_map_ref, size, mtime }
trash/{inode:u64}                     -> TrashEntry{ original_parent, original_name, deleted_at }
share/{token}                         -> ShareEntry{ inode, mode, expires_at, password_hash }
q/{uid:u32}                           -> QuotaUsage{ used_bytes, used_inodes }

# transactions and runtime
gen/epoch                             -> u64            # writer generation, for fencing
gcq/{seq:u64}                         -> GcTask{ block_id, not_before }
sess/{session_id}                     -> Session{ client, expires_at }
```

**Design notes**

- `d/{parent}/{name}` turns "list directory" into a single prefix scan, and `rename` into one `delete` + one `put`.
- The `b/` table is an **indirection layer**: blocks can move (volume decommission, rebalancing) by updating only this table, never `c/` or `s/`.
- `refcnt` enables block reuse and safe deletion; combined with `gcq` it gives delayed reclamation.

### Atomicity and Transactions

SlateDB provides `WriteBatch` (atomic within a batch). The key invariants of a cloud drive:

| Operation | Guarantee |
|---|---|
| Create file / directory | One batch writing `i/` + `d/` |
| Rename | One batch: `delete d/old` + `put d/new` + `put i/` to update parent |
| Commit write | **Write data objects first (idempotent keys), then commit the metadata batch** |
| Delete file | Batch deletes `i/` `d/` `c/` and moves blocks into `gcq` |
| Version snapshot | `v/` records pointers; chunk maps are immutable, giving natural MVCC |

Complex transactions spanning unrelated key trees (e.g. "move a whole directory + update quota + write audit log") may still be split. The v1 strategy: **only single-batch atomic operations are allowed; multi-step operations write a compensation journal** (`journal/{txn_id}`) that is replayed on startup. No distributed transactions.

### Write Coalescing (Reducing Metadata Cost)

```
metadata write -> in-memory write buffer -> (flush_interval / byte threshold / fsync) -> SlateDB WriteBatch
```

- Defaults: `flush_interval_ms = 200`, `max_unflushed_bytes = 64 MiB`.
- Only an explicit client `fsync` blocks until the WAL is durable.
- A crash may lose up to `flush_interval` worth of **metadata** updates. For a cloud drive this is usually acceptable (equivalent to "the last few seconds of operations roll back"). Tightening to 20ms buys stronger durability at the cost of more object-store requests.
- Conditional writes and an external-lock fallback are design considerations for future fencing; no external lock is currently implemented.

---

## Multiple Object Stores and Storage Pools

This is the capability that distinguishes the project from JuiceFS / ZeroFS.

### Concepts

```
StoragePool (many per instance)
└── Volume (data volume = one object-store bucket + prefix + credentials + weight)
     └── Blocks (physical data objects)
```

- **Volume**: the smallest unit of expansion. Can be S3, R2, OSS, MinIO, RustFS, a local directory, or even shared storage on another machine.
- **Pool**: a set of volumes sharing a redundancy policy. Different pools carry different data (e.g. `pool-hot` vs `pool-archive`).
- **Placement Policy**: decides which volumes a new block lands on.

### Volume Lifecycle

```mermaid
stateDiagram-v2
  [*] --> Pending
  Pending --> Active: connectivity check + write probe
  Active --> Draining: admin decommission / capacity exhausted
  Draining --> Sealed: all data migrated out
  Sealed --> [*]: removed
  Active --> Degraded: a replica unreachable
  Degraded --> Active: repair complete
```

- Only `Active` accepts new writes.
- `Draining` rejects new writes; a background job copies blocks to other `Active` volumes, then updates the `b/` table and deletes the old objects.
- `Sealed` is read-only (reserved for long-term archival data).

### Placement Policies

| Policy | Description | Use case |
|---|---|---|
| `single` | One copy per block | Development / cloud stores with strong redundancy |
| `replicated(n)` | n copies per block, spread across volumes (preferring different providers/regions) | Default |
| `ec(k,m)` | Erasure coding (k data + m parity) | Large cold data, later phase |

Weighted volume selection (`replicated`):

```
score(v) = w_weight(v) · free_ratio(v) · health(v) · locality(v) − recent_write_pressure(v)
```

- Never pick two volumes in the **same failure domain** (provider / region / account are failure-domain labels).
- High-throughput volumes take hot data first; cold data sinks according to `storage_class`.

### Online Expansion and Rebalancing

1. Add a volume → mark it `Active`; new writes benefit immediately (**zero-wait expansion**).
2. A background `rebalancer` migrates old blocks at low priority (rate-limited, pausable), targeting each volume's utilization within ±10% of the mean.
3. Migration is **copy first, switch pointers, then delete** — a full copy exists at all times, so migration can be interrupted at any point.
4. Decommissioning a volume = force rebalance to other volumes → `Sealed` → remove.

### Redundancy and Repair

Borrowing RustFS's approach: **every block has a desired replica count, and a background scanner continuously reconciles**.

- `scrubber`: periodically samples blocks, verifies checksums, and rebuilds from other replicas on corruption.
- `reconciler`: compares the `b/` table against actual object existence, restoring missing replicas and cleaning orphan objects.
- Repair tasks share bandwidth with user I/O via a priority queue (P0 user requests / P1 repair / P2 rebalance / P3 GC).

---

## Read/Write Path and Crash Consistency

### Write

```mermaid
sequenceDiagram
  participant C as Client
  participant S as Server
  participant V as Volume (object store)
  participant M as SlateDB

  C->>S: PUT content (offset, bytes)
  S->>S: append to in-memory write buffer
  S-->>C: 202 Accepted

  Note over S: flush triggered (size / time / fsync)
  S->>S: cut slice -> block, compress -> encrypt -> checksum
  S->>V: concurrent PUT (idempotent key, multipart)
  V-->>S: OK
  Note over S,V: data lands first, metadata commits after
  S->>M: WriteBatch: add slice / block pointers
  M-->>S: durable
  S->>C: event: persisted
```

**Invariant**: at any moment, blocks existing in object storage are a superset of blocks referenced by metadata. The reverse (metadata pointing at a missing object) is strictly forbidden, so the worst outcome after a crash is an **orphan object** (cleaned by the reconciler), never a **read error**.

### Read

```
offset -> chunk_index -> c/ fetch slice list (memory cache)
       -> pick the newest slice covering the offset
       -> s/ fetch block list -> block cache (memory -> local disk -> remote GET)
       -> decrypt -> decompress -> return
```

- **Sequential detection**: on a sequential pattern, prefetch subsequent blocks (default 4).
- **Replica reads**: under `replicated`, pick the fastest replica by RTT and retry others on failure.

### Delete and GC

1. Delete = remove references in metadata + decrement the block's `refcnt`.
2. Blocks with `refcnt == 0` enter `gcq` and are only truly `DELETE`d after a **delay of N hours** (default 24h). The delay window protects "delete then restore" and concurrent read/write races.
3. Files in `trash` do not decrement refcounts until they expire.

---

## Performance Design

Borrowing JuiceFS's proven experience plus targeted optimizations for object storage.

| Layer | Technique | Notes |
|---|---|---|
| Write | **Write buffer** | Batch large payloads to reduce small objects and API calls |
| Write | **Concurrent multipart** | Upload parts of a large block concurrently |
| Write | **Idempotent keys** | Block keys derived from content hashes, making retries safe |
| Metadata | **Write coalescing batch** | Compress N metadata changes into one SlateDB write |
| Metadata | **inode / dentry cache** | With TTL and invalidation notifications (`ls`, `stat` are hot) |
| Metadata | **Negative cache** | Cache "not found" to protect the backend from probe traffic |
| Read | **Three-tier cache** | Memory LRU-2Q → local disk (SSD optional) → remote GET |
| Read | **Prefetch** | Sequential pattern detection + configurable depth |
| Read | **Range GET coalescing** | Fetch adjacent small blocks in one GET (SlateDB has a similar idea) |
| Background | **Slice compaction** | Merge overlapping slices, reducing read amplification and object count |
| Background | **Small-file packing** | Raise average object size, lowering API cost |
| Background | **Rate-limited scheduling** | Background tasks never steal user I/O bandwidth |
| System | **io_uring (Linux)** | Local disk cache I/O via io_uring; `tokio::fs` elsewhere |
| System | **Zero-copy** | Avoid redundant memcpy inside the compression/encryption pipeline |

**Expected performance profile (to be measured, not promised)**

- Large sequential writes: bounded by object-store upload bandwidth and concurrency, approaching a single volume's ceiling.
- Small-file writes: depends on buffer hit rate; the goal is to keep 4 KiB write amplification at **1 metadata write + 1/N object writes**.
- Metadata-heavy operations: large-directory `ls` is this design's weak spot (prefix scan + pagination); it needs inode caching and directory sharding.

---

## Encryption and Compression

- **Compression**: `zstd` (default level 3) or `lz4`, **compress before encrypting**. The codec is recorded in `BlockMeta` and can be changed at any time without migration.
- **Encryption**: `XChaCha20-Poly1305` with a per-block nonce. The master key is derived from the user passphrase via `Argon2id`; data keys are wrapped by the master key.
- **Key hierarchy**: `KEK(user passphrase) → DEK(per pool/directory) → per-block nonce`. Rotating the KEK only re-wraps DEKs; data is not rewritten.
- **Integrity**: block contents are verified with `BLAKE3`, stored in `BlockMeta`; the scrubber samples periodically.
- **Deduplication (optional)**: when enabled, block keys use the first 16 bytes of the plaintext `BLAKE3` as content addresses, accepting the side-channel risk of "identical content shares a block" (off by default across tenants).

---

## Cloud Drive Features

These are the semantics a "cloud drive" has beyond a "filesystem". All of them build on immutable data + metadata versions, so they are cheap to implement.

| Feature | Implementation |
|---|---|
| **Trash** | `trash/` table + expiry; blocks are not released until cleanup |
| **Version history** | `v/{inode}/{version}` snapshots chunk pointers (immutable, natural MVCC) |
| **Share links** | `share/{token}`: read-only/writable, expiry, optional password, download limits |
| **Instant upload / dedup** | Client computes `BLAKE3` first; on a metadata hit, only a pointer is created (opt-in) |
| **Quota** | `q/{uid}` counters, checked on the write path, calibrated asynchronously |
| **Multi-tenancy** | Each tenant gets an independent top-level inode + independent pool policy |
| **Rate limiting** | Token bucket across user/tenant/IP dimensions |
| **Audit log** | Side-channel writes to a dedicated keyspace, exported asynchronously |

---

## Interfaces and Clients

| Interface | Purpose | Phase |
|---|---|---|
| **CLI (`fog-drive`)** | Primary interface in this phase: format/get/apply/delete/create/sync/gc/fsck/status, plus multi-volume `volumes` / `volume` / `rebalance` / `scrub` (kubectl-style verb+resource), talks to the engine directly | v1 (done) |
| **HTTP REST + JSON** | Service interface for desktop / web | v1 (M3, deferred) |
| **WS / SSE event stream** | Transfer progress, task status, change notifications | v1 |
| **WebDAV** | Mount directly from Finder / Explorer / third-party apps | v1 |
| **gRPC** | Service-to-service, future sync client | v2 |
| **S3 Gateway** | Access drive contents with S3 clients | v3 |
| **FUSE / WinFsp mount** | Use it like a local disk | v3 (evaluate POSIX cost) |

### Tauri Desktop Client

- File manager (grid/list, drag-and-drop upload, context menu, multi-select batch operations)
- Transfer center (queue, rate limit, resumable transfer, retry on failure)
- Storage pool panel (per-volume usage, health, migration progress)
- Local sync folder (later, see `fog-drive-sync`)
- Tray residency + system notifications

Stack: Rust backend (reuse read-only parts of `fog-drive-core` or go over HTTP) + Tauri 2 + frontend framework (TBD).

---

## Workspace Layout

```
fog-drive/
├── Cargo.toml                  # workspace
├── crates/
│   ├── fog-drive-core/         # namespace / VFS / chunk->slice->block mapping
│   ├── fog-drive-meta/         # SlateDB wrapper + keyspace schema + transactions
│   ├── fog-drive-storage/      # object_store adapters, Volume / Pool, placement
│   ├── fog-drive-codec/        # compression / encryption / checksums
│   ├── fog-drive-cache/        # in-memory block cache + local disk cache
│   ├── fog-drive-tasks/        # scheduler: compaction / rebalance / scrub / gc
│   ├── fog-drive-server/       # HTTP / WebDAV / event stream
│   ├── fog-drive-cli/          # operations CLI
│   └── fog-drive-sync/         # bidirectional sync client (later)
├── apps/
│   ├── desktop/                # Tauri app
│   └── web/                    # Web UI
├── docs/
│   ├── architecture.md
│   ├── metadata-schema.md
│   └── adr/                    # architecture decision records
└── benches/
```

Typical dependencies: `tokio`, `object_store`, `slatedb`, `zstd`, `chacha20poly1305`, `blake3`, `serde`, `axum`, `tonic`.

---

## Configuration Example

This is a future architecture example, not the current `fd.sm` format. In
particular, the 200 GiB disk cache below is not implemented; the planned
resumable upload cache has a separate default limit of 1 GiB. See
[metadata configuration](docs/metadata.md) for the current format.

```toml
[server]
listen = "0.0.0.0:8420"
data_dir = "/var/lib/fog-drive"

[filesystem]
chunk_size = "64MiB"
block_size = "4MiB"
max_file_size = "16TiB"

# -- Metadata: exactly one backend (SlateDB single writer) ----------
[meta]
scheme = "s3"
bucket = "fog-meta"
prefix = "cluster-main"
endpoint = "https://s3.us-east-1.amazonaws.com"
region = "us-east-1"
flush_interval_ms = 200
max_unflushed_bytes = "64MiB"
# Use an external lock when the backend lacks conditional PUT
# lock_url = "redis://127.0.0.1:6379"

[meta.credentials]
access_key_id = "${AWS_ACCESS_KEY_ID}"
secret_access_key = "${AWS_SECRET_ACCESS_KEY}"

# -- Cache ---------------------------------------------------------
[cache]
memory_size = "1GiB"
disk_dir = "/var/cache/fog-drive"
disk_size = "200GiB"

# -- Codec ---------------------------------------------------------
[codec]
compression = "zstd-3"
encryption = "xchacha20-poly1305"

# -- Storage pools (many allowed) ----------------------------------
[[pools]]
name = "pool-hot"
placement = "replicated"   # single | replicated | ec
copies = 2
failure_domains = ["provider", "region"]

[[pools.volumes]]
name = "vol-s3-a"
scheme = "s3"
bucket = "fog-data-a"
prefix = "blocks"
region = "us-east-1"
weight = 100
fault_domain = { provider = "aws", region = "us-east-1" }

[[pools.volumes]]
name = "vol-r2-b"
scheme = "s3"
endpoint = "https://<account>.r2.cloudflarestorage.com"
bucket = "fog-data-b"
prefix = "blocks"
weight = 100
fault_domain = { provider = "cloudflare", region = "auto" }

[[pools]]
name = "pool-archive"
placement = "single"
storage_class = "STANDARD_IA"

[[pools.volumes]]
name = "vol-local"
scheme = "file"
root = "/mnt/bigdisk/fog"
weight = 10
```

---

## Comparison with Similar Systems

| Dimension | JuiceFS | ZeroFS | RustFS | **fog-drive** |
|---|---|---|---|---|
| Positioning | General POSIX filesystem | POSIX filesystem on S3 | Object storage server | Self-hosted cloud drive engine |
| Metadata | Redis / TiKV / SQL | SlateDB | Custom EC format | **SlateDB** |
| Data volumes | Single bucket | Single bucket | Local disk pools | **Multiple object-store pools** ⭐ |
| Redundancy | Relies on underlying storage | leader/standby | EC + replication | Volume-level replication → EC |
| Access protocols | FUSE / SDK / S3GW | NFS / 9P / NBD | S3 API | HTTP / WebDAV / desktop |
| POSIX strictness | High | High | — | Relaxed (cloud-drive semantics) |
| Versions/sharing/trash | Partial | None | Object versioning | **First-class** |
| License | Apache-2.0 | AGPL-3.0 | Apache-2.0 | AGPL-3.0-only |

In one line: **ZeroFS's metadata approach + JuiceFS's chunking strategy + RustFS's multi-volume redundancy ideas, combined into an end-user cloud drive.**

---

## Key Decisions and Trade-offs

| # | Decision | Rationale | Cost / Risk |
|---|---|---|---|
| D1 | SlateDB for metadata | No separate DB process; all state in object storage; backup = copy the bucket | High metadata write latency and request billing; SlateDB API is unstable |
| D2 | Single metadata backend, multiple data backends | SlateDB's single-writer + conditional-write constraints | Metadata cannot scale by volume; relies on compaction and caching |
| D3 | Write data first, commit metadata after | Crashes produce orphans, never dangling pointers | Requires a reconciler to clean orphan objects |
| D4 | Four layers: Chunk/Slice/Block | Balances random writes on large files with object-store minimum units | Requires background compaction; high implementation complexity |
| D5 | Single-process operation; fencing deferred | Avoids concurrent access until coordination is designed | No automatic cross-process protection or failover |
| D6 | Drop strict POSIX | Cloud-drive semantics are simpler and faster | Cannot be mounted painlessly as a dev filesystem |
| D7 | Rust + Tauri | Memory safety, single binary, desktop reuses Rust | Tauri frontend ecosystem and packaging still need investment |
| D8 | Relaxed metadata durability (200ms window) | Significantly lowers metadata request cost | Power loss may roll back the last few seconds (configurable) |

---

## Internal Notes

Internal working notes — known risks, open questions, naming/trademark discussion, and the review checklist derived from this document — live in [`.github/agents/fog-drive-architect.agent.md`](./.github/agents/fog-drive-architect.agent.md). They are deliberately kept out of this README because they are decision-in-flight material rather than product documentation.

---

## Roadmap

| Milestone | Content | Definition of Done |
|---|---|---|
| **M0 Foundation** | Workspace skeleton, `Volume` abstraction, SlateDB keyspace, single-volume CRUD | Put/get/delete files against MinIO; metadata intact after restart |
| **M1 Engine** | chunk/slice/block, write buffer, compaction, three-tier cache | Correct random read/write on large files; crash recovery leaves no dangling pointers |
| **M2 Multi-volume** | Multiple volumes, replicated placement, online expansion, rebalancing, scrub | New volumes auto-shard; decommissioned volumes migrate with zero data loss |
| **M3 Service** | HTTP API, WebDAV, auth, event stream | Operate the drive with curl / Finder |
| **M4 Experience** | Tauri desktop, transfer center, pool panel | Daily upload/download and pool management from the desktop app |
| **M5 Enhancements** | Version history, sharing, trash, instant upload, quota | Complete cloud-drive feature set |
| **M6+** | Erasure coding, S3 Gateway, FUSE mount, sync client | As needed |

### Implementation status

- **M0** — done. Workspace, `Volume` abstraction, SlateDB keyspace, single-volume CRUD, crash/restart tests.
- **M1** — in progress. Done: multi-chunk writes, slice trimming on overlap, zstd compression with raw fallback, optional XChaCha20-Poly1305 encryption, compaction with refcounted block retirement, in-memory block cache, range reads. Pending: async write buffer, three-tier cache (memory → local SSD → object store).
- Uploads split writes into at most 4 MiB blocks, upload distinct blocks concurrently (2–8 tasks based on available CPUs), and retry failed or 60-second-timed-out writes on other eligible volumes. The CLI still reads the full source into memory; a persistent local upload cache and resume are not implemented yet. The planned default local upload cache limit is 1 GiB.
- **M2** — core done. Multi-volume pool with usage-aware placement, configurable replica count, `replicas[]` in `BlockMeta`, drain/rebalance with copy-then-commit ordering, replica-aware reads, `scrub` repair, and orphan reconciliation. CLI: `volumes`, `volume add|drain|undrain|remove`, `rebalance`, `scrub`, `gc --orphans`. Not yet validated against MinIO.
- **CLI** — done. `fog-drive-cli` (kubectl-style: format/get/apply/delete/create/sync/gc/fsck/status/volumes/volume/rebalance/scrub) talks to the engine directly; the HTTP server crate was removed for this phase and comes back in M3 with auth. Download a file with `fd get file /path --to local-path`.
- `fd get file /path` describes a file; `--to local-path` downloads it. Upload a file or directory with `fd apply -f local-path --dest /path`.
- Cross-process protection is deferred, not implemented. Run only one `fd` process per store at a time, including reads and maintenance; never run GC concurrently with other access. This restriction is not automatically enforced.
- Volume removal requires no remaining block references, including GC-pending blocks, and at least the configured number of replicas' worth of volumes. Invalid replica counts prevent opening the store rather than silently reducing redundancy; `fd volume add` remains available to restore a missing volume configuration. Rebalancing verifies data and durably commits its new location before removing the old copy; if deletion fails, an orphan may remain.

---

## Development

```bash
# Requirements
#   MSRV:      Rust 1.85+ (floor imposed by edition 2024 and tokio's MSRV)
#   Preferred: latest stable (1.100+ at time of writing)
git clone https://github.com/fog-drive/fog-drive.git
cd fog-drive

# Build
cargo build --workspace

# Test
cargo test --workspace

# Run a local MinIO as a data volume
docker run -d -p 9000:9000 -e MINIO_ROOT_USER=minioadmin \
  -e MINIO_ROOT_PASSWORD=minioadmin minio/minio server /data

# CLI (super-metadata fd.sm; talks to the engine directly, no HTTP in this phase)
cargo run -p fog-drive-cli -- create metadata --super-meta ./fd.sm --kind file --path ./meta
cargo run -p fog-drive-cli -- --super-meta ./fd.sm volume add file:local,./data
cargo run -p fog-drive-cli -- --super-meta ./fd.sm get files /
cargo run -p fog-drive-cli -- --super-meta ./fd.sm apply -f ./hello.txt --dest /docs/hello.txt
cargo run -p fog-drive-cli -- --super-meta ./fd.sm get file /docs/hello.txt

# s3 metadata backend with named flags instead of a comma-separated spec:
cargo run -p fog-drive-cli -- format \
  --meta-kind s3 --meta-endpoint s3.example.com --meta-bucket my-bucket \
  --meta-prefix fd --meta-region us-east-1 --meta-key AKIA... --meta-secret ...

# Encryption passphrase: prompted interactively (masked input), or for scripts:
# $env:FOG_DRIVE_CRYPTO_KEY = "my-secret-passphrase"   # PowerShell
# export FOG_DRIVE_CRYPTO_KEY="my-secret-passphrase"    # bash
```

---

## License

`fog-drive` is released solely under the **GNU Affero General Public License v3.0 only** ([AGPL-3.0-only](./LICENSE)).

```
Copyright (C) 2026 <copyright holder>

This program is free software: you can redistribute it and/or modify it under
the terms of version 3 of the GNU Affero General Public License as published by
the Free Software Foundation.

This program is distributed in the hope that it will be useful, but WITHOUT ANY
WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
PARTICULAR PURPOSE. See the GNU Affero General Public License for more details.
```

### What AGPL-3.0 means in practice

| You want to... | Allowed? | Obligation |
|---|---|---|
| Self-host it or use it internally | ✅ Yes | Comply with the license if you distribute it or modify it for network users |
| Keep modifications private | ✅ Yes | If users interact with the modified program over a network, offer them its corresponding source |
| Run a paid hosted service | ✅ Yes | If modified, offer network users the corresponding source under AGPL-3.0 |
| Distribute a combined product | ✅ Subject to AGPL-3.0 | Comply with the applicable source and licensing requirements |

AGPL §13 requires operators of modified versions to offer corresponding source
to users who interact with the program over a network. Refer to the
[license text](./LICENSE) for the complete terms.

### Why not a permissive license?

AGPL-3.0 preserves the freedom to use, modify, and share the project while
requiring source availability under its distribution and network-interaction terms.

### Third-party components

Dependencies are used under their own licenses, all compatible with AGPL-3.0:

| Crate | License |
|---|---|
| `slatedb` | Apache-2.0 |
| `object_store` | Apache-2.0 |
| `tokio` | MIT |
| `axum` / `tonic` | MIT |
| `zstd` | BSD-3-Clause / MIT |
| `chacha20poly1305` | Apache-2.0 / MIT |
| `blake3` | CC0-1.0 / Apache-2.0 |

Attributions are collected in [`NOTICE`](./NOTICE).

> ZeroFS is also AGPL-3.0. This project references its public design ideas only and does not copy its code.
