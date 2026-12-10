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
	pub id: u64,
	pub block_id: BlockId,
	pub offset: u64,
	pub len: u64,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcTask {
	pub block_id: BlockId,
	pub not_before: u64,
}
