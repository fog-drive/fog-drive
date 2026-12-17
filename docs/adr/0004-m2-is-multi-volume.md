# ADR 0004: M2 delivers multi-volume; the service layer moves to M3

- Status: accepted
- Date: 2026-12-13

## Context

The original roadmap ordered the milestones as M2 Service (HTTP/WebDAV/auth/event stream) then M3 Multi-volume. In practice the single-volume path is already reachable through the CLI, and the project's differentiator — one instance attaching many object-store volumes with online expansion and rebalancing — is blocked only by the placement layer, not by a network front end.

Shipping HTTP/WebDAV first would (a) freeze an API surface before placement semantics settle, and (b) leave the headline feature unproven for one more milestone.

## Decision

- **M2 = multi-volume**: multiple `Volume` entries per instance, replicated placement, online expansion, rebalancing, and scrub.
  - Definition of Done: a newly added volume starts receiving shards automatically, and a decommissioned volume migrates out with zero data loss.
- **M3 = service**: HTTP API, WebDAV, auth, event stream. The `fog-drive-server` crate is created in M3, not M2, and the CLI keeps talking to the engine directly until then.
- Cross-process protection is outside the current M2 scope. Until a coordination design is implemented, operators must run only one process per store at a time; the restriction is not enforced automatically.
- M4–M6+ are unchanged (desktop, cloud-drive features, erasure coding / S3 gateway / FUSE).

## Consequences

- All placement changes stay confined to `b/{block_id}` (invariant 4): adding, draining, or rebalancing a volume must never rewrite `c/` or `s/`.
- Volume add/remove is a super-metadata change committed together with the migration transaction, so `fsck` can still resolve every `BlockMeta.volume`.
- Rebalance and scrub are background work at P2 priority (below user I/O and repair, above GC) and must be rate-limited and pausable.
- The HTTP `?offset=` / `?length=` range-read surface planned for the service layer arrives in M3; the engine-side range read already exists from M1.
- The async GC/scheduler becomes relevant in M2+ because rebalancing needs it.

## Implementation (2026-12-13)

- `BlockMeta` gained `replicas: Vec<BlockReplica>` (`volume`, `object_key`, `stale`); the legacy `volume` / `object_key` pair is still written so pre-M2 records remain readable. `BlockMeta::live_replicas` / `normalised_replicas` bridge the two shapes.
- `fog-drive-storage::StoragePool` owns the attached volumes and implements placement: least-used volume first (local volumes report usage; S3 reports unknown and falls back to rotation), up to `[engine] replicas` distinct volumes.
- `Drive` now writes to a pool. `put_block` skips the object PUT on a dedup hit, which also fixes a latent bug where a second encrypted write of identical plaintext overwrote the ciphertext with a fresh nonce while the metadata kept the old nonce.
- Reads walk replicas in order and verify the plaintext checksum, so one damaged copy does not fail the read.
- `Drive::rebalance_volume` verifies a readable source, copies the raw object, verifies the destination, durably commits `b/`, then attempts to delete the source. When no free volume exists, it drops the source replica only after verifying a surviving copy; replica count may temporarily decrease.
- `Drive::scrub` verifies each replica, rewrites stale ones from a good copy, and replenishes missing slots best-effort. `Drive::reconcile_orphans` deletes `blocks/` objects not referenced by any `b/` record (`gc --orphans`).
- `vol/{name}` (`VolumeRecord`) carries the draining flag; the write path caches it so placement does not pay an extra metadata scan per block.
- CLI: `format --replicas`, `volumes`, `volume add|drain|undrain|remove`, `rebalance`, `scrub`, `gc --orphans`; `fsck` verifies every replica and that each replica's volume is attached.
- A volume cannot be removed while any block metadata, including a GC-pending block, references it, or if removing it would leave fewer configured volumes than the replica count. Pending blocks must pass the GC grace period and be collected first. A failed deletion of an old migrated object is reported and may leave an orphan.
