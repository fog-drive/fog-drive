use serde::{Deserialize, Serialize};

pub type BlockId = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InodeKind {
	File,
	Dir,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InodeRecord {
	pub id: u64,
	pub kind: InodeKind,
	pub parent: u64,
	pub size: u64,
	pub mtime: u64,
	pub ctime: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceRef {
	pub id: u128,
	pub block_id: BlockId,
	/// Byte offset within the owning chunk (chunk-relative).
	pub offset: u64,
	pub len: u64,
	/// Byte offset of the first byte of this slice inside its block.
	pub block_offset: u64,
	pub written_at: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkMap {
	pub slices: Vec<SliceRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRef {
	pub block_id: BlockId,
	pub offset: u64,
	pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockState {
	Live,
	GcPending,
}

/// One physical copy of a block. Replicas are byte-identical: copying a block
/// between volumes copies the object payload, never re-encodes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockReplica {
	pub volume: String,
	pub object_key: String,
	/// A stale replica failed verification and must not be read before repair.
	#[serde(default)]
	pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockMeta {
	/// Primary replica volume. Mirrors `replicas[0].volume` for old readers.
	pub volume: String,
	/// Primary replica object key. Mirrors `replicas[0].object_key`.
	pub object_key: String,
	pub size: u64,
	pub checksum: BlockId,
	pub refcnt: u64,
	pub state: BlockState,
	/// Transform pipeline applied to this block: raw | zstd | zstd_enc.
	pub codec: String,
	/// XChaCha20-Poly1305 nonce (48 hex chars) when codec is zstd_enc.
	pub nonce: String,
	/// Physical copies. Empty on records written before M2; readers then fall
	/// back to the legacy `volume` + `object_key` pair.
	#[serde(default)]
	pub replicas: Vec<BlockReplica>,
}

impl BlockMeta {
	/// Physical replicas that may be read: legacy single copy when `replicas`
	/// is empty, otherwise every non-stale entry.
	pub fn live_replicas(&self) -> Vec<BlockReplica> {
		if self.replicas.is_empty() {
			return vec![BlockReplica {
				volume: self.volume.clone(),
				object_key: self.object_key.clone(),
				stale: false,
			}];
		}
		self.replicas.iter().filter(|replica| !replica.stale).cloned().collect()
	}

	pub fn replica_on(&self, volume: &str) -> Option<BlockReplica> {
		self.normalised_replicas()
			.into_iter()
			.find(|replica| replica.volume == volume)
	}

	/// Normalise to the multi-replica shape, materialising the legacy pair.
	pub fn normalised_replicas(&self) -> Vec<BlockReplica> {
		if self.replicas.is_empty() {
			vec![BlockReplica {
				volume: self.volume.clone(),
				object_key: self.object_key.clone(),
				stale: false,
			}]
		} else {
			self.replicas.clone()
		}
	}

	/// Rebuild the legacy primary fields from the replica list.
	pub fn sync_primary(&mut self) {
		if let Some(primary) = self.replicas.iter().find(|replica| !replica.stale) {
			self.volume = primary.volume.clone();
			self.object_key = primary.object_key.clone();
		}
	}

	pub fn has_volume(&self, volume: &str) -> bool {
		if self.replicas.is_empty() {
			return self.volume == volume;
		}
		self.replicas.iter().any(|replica| replica.volume == volume)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcTask {
	pub block_id: BlockId,
	pub not_before: u64,
}

/// The most recently committed upload segment and its resulting file offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadCheckpoint {
	pub path: String,
	pub inode: u64,
	pub mtime: u64,
	pub offset: u64,
	pub last_offset: u64,
	pub last_digest: BlockId,
}

/// Registry entry for one data volume. Lives in the keyspace so draining is a
/// metadata state change rather than a super-metadata rewrite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRecord {
	pub name: String,
	/// Draining volumes receive no new blocks and are migrated by rebalance.
	#[serde(default)]
	pub draining: bool,
	pub added_at: u64,
}
