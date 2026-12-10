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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockMeta {
	pub object_key: String,
	pub volume: String,
	pub size: u64,
	pub checksum: BlockId,
	pub refcnt: u64,
	pub state: BlockState,
	/// Transform pipeline applied to this block: raw | zstd | zstd_enc.
	pub codec: String,
	/// XChaCha20-Poly1305 nonce (48 hex chars) when codec is zstd_enc.
	pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcTask {
	pub block_id: BlockId,
	pub not_before: u64,
}
