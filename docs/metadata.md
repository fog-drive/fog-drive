# Metadata design

Metadata is split into two layers with different owners:

| Layer | Owner | Answers | Location |
|---|---|---|---|
| **Super-metadata** | human / CLI bootstrap | *where* the store is | one small local file |
| **Keyspace records** | engine | *what* the store contains | SlateDB on object storage (`docs/metadata-schema.md`) |

The super-metadata (abbreviated **超元** / **SM**) exists because the bootstrap questions — which backend holds the metadata, which buckets hold the data — are tiny but fatal to lose. A few hundred bytes of TOML must live **outside** the store itself: without it the store is unreachable no matter how intact the data is.

## Super-metadata file

- Default path `./fd.sm`; overridable with `--super-meta` (`FOG_DRIVE_SUPER_META` env var).
- Written by `fd create metadata`, `fd create store`, `fd format` and the volume-management commands (`fd volume add` / `fd volume remove`).
- Format: TOML, human-editable, versioned.
- **It stores secrets.** The encryption key and S3 credentials live here so one
  file reaches and decrypts the whole store. Treat it as a secret file: keep it
  out of public backups, restrict its permissions, never paste it into chat.

```toml
schema_version = 1
store_id = "0000000000000000000001a25e995763"
created_at = 1796883437411

[meta]                          # where the SlateDB keyspace lives
type = "file"                   # "file" | "s3"
path = 'C:\stores\fog\meta'     # file backend only

[[volumes]]                     # data volumes; BlockMeta.volume names resolve here
type = "file"
name = "local"
path = 'D:\stores\fog\data'

[engine]
crypto_key = "my passphrase"    # verbatim in the file; hashed to the engine key with BLAKE3
zstd_level = 3
block_cache_capacity = 256
replicas = 1                    # copies of every block, each on a distinct volume
```

For an S3 metadata backend the `[meta]` section carries `name`, `endpoint`,
`bucket`, `prefix`, `region`, `access_key_id`, `secret_access_key` instead of
`path`; S3 data volumes carry the same fields per `[[volumes]]` entry.

Metadata can be configured independently before adding the first data volume:

```bash
fd create metadata --kind file --path ./meta
fd volume add 'file:local,./data'
fd get files /
```

For S3, use `--kind s3 --endpoint ... --bucket ... --region ...`, optionally
`--prefix`, and set `FOG_DRIVE_META_ACCESS_KEY` and `FOG_DRIVE_META_SECRET_ACCESS_KEY`.
Encryption is disabled by default; `--encrypt` requires `FOG_DRIVE_CRYPTO_KEY`.
Alternatively, run `fd create metadata -f metadata.yaml`:

```yaml
apiVersion: fog-drive.io/v1alpha1
kind: Metadata
spec:
  backend:
    type: file
    path: ./meta
  encryption: false
```

An S3 `backend` uses the fields described for the Store manifest below. Manifests
containing S3 credentials and the resulting `fd.sm` contain plaintext secrets;
restrict access and do not commit them. Metadata creation only writes the bootstrap
file and does not connect to S3. Commands that open the store require a data volume.
Existing `fd format` and `fd create store` remain available.

Creating a store in one step with named flags (missing settings or encryption choice are prompted):

```bash
fd create store --super-meta ./fd.sm \
  --meta-kind file --meta-path /path/to/meta \
  --volume file:/path/to/data          # name defaults to "default"
# s3 metadata: named flags (preferred)
fd create store --super-meta ./fd.sm \
  --meta-kind s3 --meta-endpoint s3.example.com --meta-bucket my-bucket \
  --meta-prefix fd --meta-region us-east-1 --meta-key AKIA... --meta-secret ...
# or the shorthand spec: --meta s3:endpoint,bucket,prefix,region,key,secret
# volumes: --volume file:<root> / file:<name>,<root> / s3:<name>,<endpoint>,...
# Missing metadata or volume configuration is prompted; incomplete --meta-* flags error.
# passphrase: prompted masked, or set FOG_DRIVE_CRYPTO_KEY for scripts
```

Alternatively, create a store non-interactively with `fd create store -f store.yaml`:

```yaml
apiVersion: fog-drive.io/v1alpha1
kind: Store
spec:
  meta:
    type: file
    path: ./meta
  volumes:
    - type: file
      name: local
      path: ./data
  replicas: 1
  zstdLevel: 3
  encryption: false
```

For S3, use `type: s3` with `endpoint`, `bucket`, `region`, `access_key_id`,
`secret_access_key`, and optionally `prefix`; volumes also require a unique `name`.
Protect manifests containing credentials and do not commit them. With `encryption: true`,
set `FOG_DRIVE_CRYPTO_KEY`; the passphrase and S3 credentials are stored in plaintext
in the super-metadata. `-f` conflicts with configuration flags, but `--super-meta` and
`--force` remain available. Existing `fd format` and interactive usage remain supported.
Creation writes super-metadata only; the keyspace is initialized when the store is opened,
and S3 connectivity is not checked at creation time.

### Fields

| Field | Meaning |
|---|---|
| `schema_version` | Super-metadata format version; readers reject a higher version than they support |
| `store_id` | Stable identity of the store; never reused even after restore to a new location |
| `created_at` | Store creation time |
| `[meta]` | Address of the SlateDB keyspace (the metadata backend) |
| `[[volumes]]` | Ordered list of data volumes; names map `BlockMeta.volume` to addresses |
| `[engine]` | Write defaults and capability flags |

### Rules

1. **The super-metadata stores secrets.** The encryption key and S3 credentials
   live in the file so that one file reaches and decrypts the whole store. Protect
   it like a secret: keep it out of public backups, restrict file permissions,
   never paste it into chat. Losing it means losing the ability to read
   encrypted data — losing the addresses alone would only mean re-pointing a
   store.
2. **Names must resolve.** Every replica in `BlockMeta.replicas[]` must match a
   `[[volumes]]` `name`; `fsck` enforces this. Adding a volume is
   `fd volume add` (super-metadata entry) followed by `fd rebalance` when
   draining an old one; the keyspace `vol/{name}` record tracks the draining
   flag so a running engine stops placing blocks without a restart.
3. **Forward compatible.** Readers ignore unknown fields; adding fields is a
   non-breaking change. Removing or reinterpreting fields requires a version bump.
4. **`format` refuses to overwrite** an existing super-metadata unless forced; the
   super-metadata is the root of trust and must not be silently replaced.
5. **Moving a store** (new disks, new buckets) is a super-metadata rewrite plus data
   migration — never a metadata rewrite. The keyspace never stores backend
   addresses; only object keys relative to a named volume.

## Lifecycle

```
create   → writes super-metadata; opening the store initializes the keyspace
any cmd  → reads super-metadata → opens [meta] backend → opens [[volumes]] → runs
volume add/drain → super-metadata rewrite (add) + vol/{name} draining flag (drain)
rebalance → copy replica to another volume → commit b/{block_id} → delete old object
backup  → super-metadata + metadata backend + volume objects (super-metadata = manifest)
restore → rewrite super-metadata to point at restored locations; store_id preserved
```

## Relationship to the keyspace

| Keyspace record | Depends on super-metadata |
|---|---|
| `b/{block_id}` (`BlockMeta.replicas[].volume/object_key`) | `[[volumes]]` name → address |
| `vol/{name}` (`VolumeRecord`) | `[[volumes]]` name → address; the record itself is keyspace state |
| everything else | indirect: reads walk `d/` → `i/` → `c/` → `s/` → `b/` |

No keyspace record stores a full backend address; the super-metadata is the single
place addresses live, so a volume migration touches exactly one file.

## Open questions

- Mirroring the super-metadata into the keyspace (`meta/super-metadata` record) would let
  a store be rediscovered when only the backend address is remembered; deferred
  until multi-machine operation is real (M3+).
- Super-metadata signing (HMAC over the file with a local key) is deferred; users
  must restrict the file's permissions.
