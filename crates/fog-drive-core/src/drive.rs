use crate::CoreError;
use crate::path::components;
use crate::path::parent_and_name;
use fog_drive_meta::GC_DELAY_MILLIS;
use fog_drive_meta::MetaStore;
use fog_drive_meta::MutationBatch;
use fog_drive_meta::keys;
use fog_drive_meta::now_millis;
use fog_drive_meta::record::BlockId;
use fog_drive_meta::record::BlockMeta;
use fog_drive_meta::record::BlockRef;
use fog_drive_meta::record::BlockReplica;
use fog_drive_meta::record::BlockState;
use fog_drive_meta::record::ChunkMap;
use fog_drive_meta::record::GcTask;
use fog_drive_meta::record::InodeKind;
use fog_drive_meta::record::InodeRecord;
use fog_drive_meta::record::SliceRef;
use fog_drive_meta::record::UploadCheckpoint;
use fog_drive_meta::record::VolumeRecord;
use fog_drive_storage::Codec;
use fog_drive_storage::PoolOptions;
use fog_drive_storage::StoragePool;
use fog_drive_storage::Volume;
use fog_drive_storage::VolumeStatus;
use fog_drive_storage::block_object_key;
use fog_drive_storage::compress;
use fog_drive_storage::decompress;
use fog_drive_storage::decrypt;
use fog_drive_storage::digest_of;
use fog_drive_storage::encrypt;
use futures::{StreamExt, TryStreamExt, stream};
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

/// Log2 of the logical chunk size used for offset addressing (64 MiB).
const CHUNK_SHIFT: u32 = 26;
/// Logical chunk size in bytes.
const CHUNK_MASK: u64 = (1u64 << CHUNK_SHIFT) - 1;
/// Highest valid chunk index (chunk addressing is u32).
const CHUNK_INDEX_MASK: u32 = u32::MAX;
/// Maximum plaintext size of a stored block.
const BLOCK_SIZE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub enum CrashPoint {
	None,
	AfterDataBeforeMeta,
}

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
	pub name: String,
	pub kind: InodeKind,
	pub size: u64,
	pub mtime: u64,
}

#[derive(Debug, Clone)]
pub struct DriveOptions {
	/// 32-byte XChaCha20-Poly1305 key; None disables encryption.
	pub crypto_key: Option<[u8; 32]>,
	/// zstd compression level; 0 or negative disables compression.
	pub zstd_level: i32,
	/// Maximum blocks kept in the in-memory block cache.
	pub block_cache_capacity: usize,
}

impl Default for DriveOptions {
	fn default() -> Self {
		Self {
			crypto_key: None,
			zstd_level: 3,
			block_cache_capacity: 256,
		}
	}
}

/// Summary of one `rebalance` run over a draining volume.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct RebalanceReport {
	/// Blocks whose replica was copied to another volume.
	pub moved: u64,
	/// Blocks whose doomed replica was dropped because another live copy
	/// already existed and no extra volume was available.
	pub dropped: u64,
	pub skipped: u64,
	pub failed: u64,
}

/// Summary of one `scrub` pass.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct ScrubReport {
	pub blocks: u64,
	pub replicas: u64,
	pub repaired: u64,
	pub corrupt: u64,
}

/// A freshly encoded block, or a note that the content already exists.
struct BlockWrite {
	digest: BlockId,
	/// `None` means dedup hit: the block is already durable and referenced.
	encoded: Option<EncodedBlock>,
}

struct EncodedBlock {
	codec: String,
	nonce: String,
	size: u64,
	replicas: Vec<BlockReplica>,
}

pub struct Drive {
	meta: Arc<MetaStore>,
	pool: Arc<StoragePool>,
	options: DriveOptions,
	/// block_id -> decoded plaintext (checksum already verified).
	blocks: Mutex<HashMap<BlockId, Arc<Vec<u8>>>>,
	/// Volumes that must not receive new blocks. Cached so the write path does
	/// not pay an extra metadata scan per block.
	draining: Mutex<HashSet<String>>,
}

impl Drive {
	pub fn new(meta: Arc<MetaStore>, volume: Arc<dyn Volume>) -> Self {
		Self::with_options(meta, volume, DriveOptions::default())
	}

	pub fn with_options(meta: Arc<MetaStore>, volume: Arc<dyn Volume>, options: DriveOptions) -> Self {
		let pool = StoragePool::new(PoolOptions::default(), vec![volume])
			.expect("a single-volume pool is always valid");
		Self::with_pool(meta, Arc::new(pool), options)
	}

	/// Multi-volume entry point: the pool decides where every block lands.
	pub fn with_pool(meta: Arc<MetaStore>, pool: Arc<StoragePool>, options: DriveOptions) -> Self {
		let capacity = options.block_cache_capacity;
		Self {
			meta,
			pool,
			options,
			blocks: Mutex::new(HashMap::with_capacity(capacity)),
			draining: Mutex::new(HashSet::new()),
		}
	}

	pub fn pool(&self) -> &Arc<StoragePool> {
		&self.pool
	}

	/// Read-only handle for maintenance tooling and tests (`fsck`, `scrub`).
	pub fn meta(&self) -> &Arc<MetaStore> {
		&self.meta
	}

	pub async fn init(&self) -> Result<(), CoreError> {
		self.meta.ensure_initialized().await?;
		self.register_volumes().await?;
		Ok(())
	}

	/// Make the keyspace volume registry match the attached pool. Unknown
	/// volumes gain a record; records for detached volumes are left in place so
	/// a missing volume shows up in `fsck` instead of silently disappearing.
	async fn register_volumes(&self) -> Result<(), CoreError> {
		let mut batch = MutationBatch::new();
		let mut draining = HashSet::new();
		for volume in self.pool.volumes() {
			let key = keys::volume_key(volume.name());
			match self.meta.get_json::<VolumeRecord>(&key).await? {
				Some(record) => {
					if record.draining {
						draining.insert(record.name.clone());
					}
				}
				None => {
					let record = VolumeRecord {
						name: volume.name().to_string(),
						draining: false,
						added_at: now_millis(),
					};
					batch.put(key, MetaStore::encode(&record)?);
				}
			}
		}
		if !batch.is_empty() {
			self.meta.apply(batch).await?;
		}
		*self.draining.lock().expect("draining poisoned") = draining;
		Ok(())
	}

	/// Placement wrapper: never chooses a draining volume.
	async fn choose_targets(&self, exclude: &[String]) -> Result<Vec<String>, CoreError> {
		let drained: Vec<String> = self
			.draining
			.lock()
			.expect("draining poisoned")
			.iter()
			.cloned()
			.collect();
		let mut excluded = exclude.to_vec();
		excluded.extend(drained);
		Ok(self.pool.choose(&excluded).await?)
	}

	/// Wait until all pending metadata writes are durable in object storage.
	pub async fn flush(&self) -> Result<(), CoreError> {
		self.meta.flush().await?;
		self.blocks.lock().expect("cache poisoned").clear();
		Ok(())
	}

	/// List physical objects across every attached volume; used by the
	/// reconciler to find orphans.
	pub async fn list_objects(&self) -> Result<Vec<String>, CoreError> {
		let mut seen = HashSet::new();
		let mut out = Vec::new();
		for volume in self.pool.volumes() {
			for key in volume.list().await? {
				if seen.insert(key.clone()) {
					out.push(key);
				}
			}
		}
		Ok(out)
	}

	/// Per-volume usage plus the draining flag from the keyspace.
	pub async fn volume_status(&self) -> Result<Vec<VolumeStatus>, CoreError> {
		let mut status = self.pool.status().await?;
		for row in &mut status {
			if let Some(record) = self
				.meta
				.get_json::<VolumeRecord>(&keys::volume_key(&row.name))
				.await?
			{
				row.draining = record.draining;
			}
		}
		Ok(status)
	}

	/// Mark a volume draining (no new blocks) or active again.
	pub async fn set_volume_draining(&self, volume: &str, draining: bool) -> Result<(), CoreError> {		self.pool
			.get(volume)
			.ok_or_else(|| CoreError::Storage(fog_drive_storage::StorageError::VolumeNotFound(volume.to_string())))?;
		let key = keys::volume_key(volume);
		let mut record = self
			.meta
			.get_json::<VolumeRecord>(&key)
			.await?
			.unwrap_or(VolumeRecord {
				name: volume.to_string(),
				draining: false,
				added_at: now_millis(),
			});
		record.draining = draining;
		self.meta.put_json(key, &record).await?;
		let mut cache = self.draining.lock().expect("draining poisoned");
		if draining {
			cache.insert(volume.to_string());
		} else {
			cache.remove(volume);
		}
		Ok(())
	}

	/// Drop a volume's registry entry after it has been detached from the
	/// super-metadata. Refuses while any block still points at it.
	pub async fn forget_volume(&self, volume: &str) -> Result<(), CoreError> {
		if !self.volume_is_empty(volume).await? {
			return Err(CoreError::InvalidPath(format!(
				"volume {volume} still holds block references"
			)));
		}
		let mut batch = MutationBatch::new();
		batch.delete(keys::volume_key(volume));
		self.meta.apply(batch).await?;
		self.draining.lock().expect("draining poisoned").remove(volume);
		Ok(())
	}

	pub async fn stat(&self, path: &str) -> Result<InodeRecord, CoreError> {
		let id = self
			.inode_at(path)
			.await?
			.ok_or_else(|| CoreError::NotFound(path.to_string()))?;
		self.get_inode(id).await
	}

	pub async fn create_file(&self, path: &str) -> Result<u64, CoreError> {
		let _guard = self.meta.lock_mutations().await;
		self.create(path, InodeKind::File).await
	}

	pub async fn create_dir(&self, path: &str) -> Result<u64, CoreError> {
		let _guard = self.meta.lock_mutations().await;
		self.create(path, InodeKind::Dir).await
	}

	pub async fn list(&self, path: &str) -> Result<Vec<Entry>, CoreError> {
		let dir = self.resolve_dir(components(path)?).await?;
		let rows = self.meta.scan_prefix(&keys::dentry_prefix(dir)).await?;
		let mut entries = Vec::with_capacity(rows.len());
		for (key, value) in rows {
			let name = keys::dentry_name(&key)
				.ok_or_else(|| CoreError::InvalidPath(format!("bad dentry key: {:?}", key)))?
				.to_string();
			let inode = decode_u64(&value)?;
			let record = self.get_inode(inode).await?;
			entries.push(Entry {
				name,
				kind: record.kind,
				size: record.size,
				mtime: record.mtime,
			});
		}
		Ok(entries)
	}

	/// Read the whole file. Reads take the newest slice covering each offset.
	pub async fn read_file(&self, path: &str) -> Result<Vec<u8>, CoreError> {
		let (_inode, size) = self.read_size(path).await?;
		self.read_range(path, 0, size).await
	}

	/// Read `[offset, offset + len)` of a file.
	pub async fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>, CoreError> {
		let (inode, size) = self.read_size(path).await?;
		if offset > size {
			return Err(CoreError::OffsetOutOfBounds { offset, size });
		}
		let end = offset
			.checked_add(len)
			.ok_or_else(|| CoreError::RangeOutOfBounds { offset, len, size })?;
		if end > size {
			return Err(CoreError::RangeOutOfBounds { offset, len, size });
		}
		self.read_range_inner(inode, offset, end).await
	}

	async fn read_range_inner(&self, inode: u64, from: u64, to: u64) -> Result<Vec<u8>, CoreError> {
		let mut out = Vec::with_capacity((to - from) as usize);
		let mut cursor = from;
		while cursor < to {
			let index = (cursor >> CHUNK_SHIFT) as u32 & CHUNK_INDEX_MASK;
			let local = cursor & CHUNK_MASK;
			let chunk: ChunkMap = self
				.meta
				.get_json(&keys::chunk_key(inode, index))
				.await?
				.ok_or_else(|| CoreError::NotFound(format!("chunk {} of inode {}", index, inode)))?;
			// Slice offsets are chunk-relative; pick the newest segment covering local.
			// Slice ids grow monotonically, so the highest id is the newest write.
			// Bytes never written read back as zeros up to the next slice.
			let Some(slice) = chunk
				.slices
				.iter()
				.filter(|slice| slice.offset <= local && local < slice.offset + slice.len)
				.max_by_key(|slice| slice.id)
			else {
				let next = chunk
					.slices
					.iter()
					.map(|slice| slice.offset)
					.filter(|offset| *offset > local)
					.min()
					.unwrap_or(CHUNK_MASK + 1);
				let take = (next - local).min(to - cursor);
				out.extend(repeat_zero(take as usize));
				cursor += take;
				continue;
			};
			let block = self.block(&slice.block_id).await?;
			let within = local - slice.offset;
			let take = (slice.len - within).min(to - cursor);
			let block_offset = slice.block_offset + within;
			if block_offset + take > block.len() as u64 {
				return Err(CoreError::ChecksumMismatch(format!(
					"block {:?} too short",
					slice.block_id
				)));
			}
			out.extend_from_slice(&block[block_offset as usize..(block_offset + take) as usize]);
			cursor += take;
		}
		Ok(out)
	}

	/// Append / overwrite at an absolute offset. Slices may overlap; reads
	/// resolve to the newest slice covering each byte.
	pub async fn write_file(&self, path: &str, data: &[u8]) -> Result<(), CoreError> {
		self.write_file_at(path, data, 0, CrashPoint::None).await
	}

	/// Crash injection point for the consistency test.
	pub async fn write_file_at(
		&self,
		path: &str,
		data: &[u8],
		offset: u64,
		crash: CrashPoint,
	) -> Result<(), CoreError> {
		let _guard = self.meta.lock_mutations().await;
		self.write_file_at_locked(path, data, offset, crash, None).await
	}

	/// Return the durable progress associated with an upload ID.
	pub async fn upload_checkpoint(&self, id: &str) -> Result<Option<UploadCheckpoint>, CoreError> {
		validate_upload_id(id)?;
		Ok(self.meta.get_json(&keys::upload_key(id)).await?)
	}

	/// Commit one sequential segment and its checkpoint as one metadata batch.
	pub async fn write_upload_segment(
		&self, id: &str, path: &str, data: &[u8], offset: u64,
	) -> Result<u64, CoreError> {
		validate_upload_id(id)?;
		if data.is_empty() {
			return Err(CoreError::InvalidPath("upload segment must not be empty".to_string()));
		}
		let _guard = self.meta.lock_mutations().await;
		let key = keys::upload_key(id);
		let digest = digest_of(data);
		if let Some(checkpoint) = self.meta.get_json::<UploadCheckpoint>(&key).await? {
			if checkpoint.path != path {
				return Err(CoreError::InvalidPath("upload ID belongs to another path".to_string()));
			}
			let inode = self.inode_at(path).await?
				.ok_or_else(|| CoreError::NotFound(format!("upload staging file {path}")))?;
			let record = self.get_inode(inode).await?;
			if inode != checkpoint.inode || record.mtime != checkpoint.mtime || record.size != checkpoint.offset {
				return Err(CoreError::InvalidPath("upload staging file changed since checkpoint".to_string()));
			}
			let end = offset.checked_add(data.len() as u64)
				.ok_or_else(|| CoreError::InvalidPath("upload offset overflow".to_string()))?;
			if offset == checkpoint.last_offset && end == checkpoint.offset && digest == checkpoint.last_digest {
				self.meta.flush().await?;
				return Ok(end);
			}
			if offset != checkpoint.offset {
				return Err(CoreError::InvalidPath("upload offset does not match checkpoint".to_string()));
			}
		} else {
			if offset != 0 {
				return Err(CoreError::InvalidPath("new upload must start at offset zero".to_string()));
			}
			if self.inode_at(path).await?.is_some() {
				return Err(CoreError::AlreadyExists(path.to_string()));
			}
		}
		let end = offset.checked_add(data.len() as u64)
			.ok_or_else(|| CoreError::InvalidPath("upload offset overflow".to_string()))?;
		let checkpoint = UploadCheckpoint {
			path: path.to_string(), inode: 0, mtime: 0, offset: end, last_offset: offset, last_digest: digest,
		};
		self.write_file_at_locked(path, data, offset, CrashPoint::None, Some((key, checkpoint))).await?;
		self.meta.flush().await?;
		Ok(end)
	}

	async fn write_file_at_locked(
		&self, path: &str, data: &[u8], offset: u64, crash: CrashPoint,
		checkpoint: Option<(Vec<u8>, UploadCheckpoint)>,
	) -> Result<(), CoreError> {
		if data.is_empty() {
			return Ok(());
		}
		let mut initial_entry = None;
		let (inode, mut record) = match self.inode_at(path).await? {
			Some(inode) => (inode, self.get_inode(inode).await?),
			None if checkpoint.is_some() => {
				let (parents, name) = parent_and_name(path)?;
				let parent = self.resolve_dir(parents).await?;
				let inode = self.meta.next_counter(keys::NEXT_INODE_KEY, 2).await?;
				let now = now_millis();
				let record = InodeRecord {
					id: inode, kind: InodeKind::File, parent, size: 0, mtime: now, ctime: now,
				};
				initial_entry = Some(keys::dentry_key(parent, &name));
				(inode, record)
			}
			None => {
				let inode = self.create(path, InodeKind::File).await?;
				(inode, self.get_inode(inode).await?)
			}
		};
		if record.kind != InodeKind::File {
			return Err(CoreError::InvalidPath(format!("{} is a directory", path)));
		}
		// A write past the end extends the file; the gap reads back as zeros.
		let end = offset
			.checked_add(data.len() as u64)
			.ok_or_else(|| CoreError::RangeOutOfBounds {
				offset,
				len: data.len() as u64,
				size: record.size,
			})?;
		let now = now_millis();

		let mut batch = MutationBatch::new();
		if let Some(key) = initial_entry {
			batch.put(key, inode.to_be_bytes().to_vec());
		}
		let mut cursor = offset;
		let mut chunks: HashMap<u32, ChunkMap> = HashMap::new();
		let mut original_chunks: HashMap<u32, ChunkMap> = HashMap::new();
		let mut blocks: HashMap<BlockId, BlockMeta> = HashMap::new();
		let mut segments = Vec::new();
		let mut unique: HashMap<BlockId, (usize, usize)> = HashMap::new();
		while cursor < end {
			let index = ((cursor >> CHUNK_SHIFT) as u32) & CHUNK_INDEX_MASK;
			let chunk_base = (index as u64) << CHUNK_SHIFT;
			let chunk_end = ((index as u64) + 1) << CHUNK_SHIFT;
			let segment_start = cursor.max(chunk_base);
			let segment_end = end.min(chunk_end).min(segment_start.saturating_add(BLOCK_SIZE));
			let data_lo = segment_start.saturating_sub(offset) as usize;
			let data_hi = segment_end.saturating_sub(offset) as usize;
			let block_id = digest_of(&data[data_lo..data_hi]);
			unique.entry(block_id).or_insert((data_lo, data_hi));
			segments.push((index, chunk_base, segment_start, segment_end, block_id));
			cursor = segment_end;
		}
		let concurrency = std::thread::available_parallelism()
			.map(|count| count.get().clamp(2, 8))
			.unwrap_or(4);
		let uploads: Vec<(BlockId, BlockWrite)> = stream::iter(unique.into_iter().map(|(id, (lo, hi))| async move {
			self.put_block(&data[lo..hi]).await.map(|write| (id, write))
		}))
		.buffer_unordered(concurrency)
		.try_collect()
		.await?;
		let mut uploads: HashMap<BlockId, BlockWrite> = uploads.into_iter().collect();
		for (index, chunk_base, segment_start, segment_end, block_id) in segments {
			let segment_len = segment_end - segment_start;
			if let Some(block) = blocks.get_mut(&block_id) {
				block.refcnt += 1;
			} else {
				let write = uploads.remove(&block_id)
					.ok_or_else(|| CoreError::InvalidPath("missing uploaded block".to_string()))?;
				blocks.insert(block_id, self.register_block(&write).await?);
			}
			let slice_id = self.meta.next_counter(keys::NEXT_SLICE_KEY, 1).await?;
			let slice = SliceRef {
				id: slice_id as u128,
				block_id,
				offset: segment_start & CHUNK_MASK,
				len: segment_len,
				block_offset: 0,
				written_at: now,
			};
			let block_refs = vec![BlockRef {
				block_id,
				offset: 0,
				len: segment_len,
			}];
			if !chunks.contains_key(&index) {
				let chunk = self
					.meta
					.get_json::<ChunkMap>(&keys::chunk_key(inode, index))
					.await?
					.unwrap_or_default();
				original_chunks.insert(index, chunk.clone());
				chunks.insert(index, chunk);
			}
			let chunk = chunks.get_mut(&index).expect("chunk was inserted");
			// A new write supersedes overlapping regions of older slices; older
			// slices survive only as the non-overlapping prefix/suffix regions.
			let seg_lo_local = segment_start & CHUNK_MASK;
			let seg_hi_local = segment_end - chunk_base;
			let mut trimmed: Vec<SliceRef> = Vec::with_capacity(chunk.slices.len() + 1);
			for existing in std::mem::take(&mut chunk.slices) {
				let lo = existing.offset;
				let hi = existing.offset + existing.len;
				if hi <= seg_lo_local || lo >= seg_hi_local {
					trimmed.push(existing);
					continue;
				}
				let prefix_len = seg_lo_local.saturating_sub(lo);
				let suffix_len = hi.saturating_sub(seg_hi_local).min(hi - lo - prefix_len);
				if prefix_len > 0 {
					trimmed.push(SliceRef {
						block_id: existing.block_id,
						offset: lo,
						len: prefix_len,
						block_offset: existing.block_offset,
						id: existing.id,
						written_at: existing.written_at,
					});
				}
				if suffix_len > 0 {
					trimmed.push(SliceRef {
						block_id: existing.block_id,
						offset: seg_hi_local,
						len: suffix_len,
						// The surviving bytes start this far into the block.
						block_offset: existing.block_offset + (seg_hi_local - existing.offset),
						id: existing.id,
						written_at: existing.written_at,
					});
				}
			}
			trimmed.push(slice.clone());
			chunk.slices = trimmed;
			batch.put(keys::slice_key(slice.id), MetaStore::encode(&block_refs)?);
		}
		let mut removed = Vec::new();
		for (index, original) in &original_chunks {
			let updated = chunks.get(index).expect("loaded chunk remains present");
			let remaining: HashSet<u128> = updated.slices.iter().map(|slice| slice.id).collect();
			let mut seen = HashSet::new();
			for slice in &original.slices {
				if !remaining.contains(&slice.id) && seen.insert(slice.id) {
					removed.push(slice.block_id);
					batch.delete(keys::slice_key(slice.id));
				}
			}
		}
		if !removed.is_empty() {
			let counts = self.reference_counts().await?;
			let mut removed_counts = HashMap::new();
			for block_id in removed {
				*removed_counts.entry(block_id).or_insert(0u64) += 1;
			}
			for (block_id, removed_count) in removed_counts {
				let previous = counts.get(&block_id).copied().unwrap_or(0);
				let additions = segments_for_block(&chunks, &original_chunks, &block_id);
				let remaining = previous.checked_sub(removed_count)
					.ok_or_else(|| CoreError::InvalidPath("inconsistent block references".to_string()))?
					+ additions;
				let block = match blocks.remove(&block_id) {
					Some(block) => block,
					None => self.meta.get_json::<BlockMeta>(&keys::block_key(&block_id)).await?
						.ok_or_else(|| CoreError::NotFound(format!("block {:?}", block_id)))?,
				};
				self.set_reference_count(&mut batch, block_id, block, remaining).await?;
			}
		}
		for (index, chunk) in chunks {
			batch.put(keys::chunk_key(inode, index), MetaStore::encode(&chunk)?);
		}
		for (block_id, block) in blocks {
			batch.put(keys::block_key(&block_id), MetaStore::encode(&block)?);
		}

		record.size = record.size.max(end);
		record.mtime = now.max(record.mtime.saturating_add(1));
		batch.put(keys::inode_key(inode), MetaStore::encode(&record)?);
		if let Some((key, mut checkpoint)) = checkpoint {
			checkpoint.inode = inode;
			checkpoint.mtime = record.mtime;
			batch.put(key, MetaStore::encode(&checkpoint)?);
		}

		if matches!(crash, CrashPoint::AfterDataBeforeMeta) {
			self.meta.flush().await?;
			return Err(CoreError::InjectedCrash);
		}

		self.meta.apply(batch).await?;
		Ok(())
	}

	/// Merge overlapping slices of one chunk into a single slice, retiring
	/// superseded blocks. Idempotent: a compacted chunk has disjoint slices.
	pub async fn compact_chunk(&self, inode: u64, chunk_index: u32) -> Result<(), CoreError> {
		let _guard = self.meta.lock_mutations().await;
		let chunk_key = keys::chunk_key(inode, chunk_index);
		let mut chunk = self.meta.get_json::<ChunkMap>(&chunk_key).await?.unwrap_or_default();
		if chunk.slices.len() <= 1 {
			return Ok(());
		}
		// Newest slice wins for every covered byte.
		let mut merged = Vec::new();
		let mut cursor = chunk.slices.iter().map(|slice| slice.offset).min().unwrap_or(0);
		let width = chunk
			.slices
			.iter()
			.map(|slice| slice.offset + slice.len)
			.max()
			.expect("non-empty slices");
		while cursor < width {
			let Some(slice) = chunk
				.slices
				.iter()
				.filter(|slice| slice.offset <= cursor && cursor < slice.offset + slice.len)
				.max_by_key(|slice| slice.id)
			else {
				// Never-written gap: reads return zeros, nothing to merge.
				match chunk
					.slices
					.iter()
					.map(|slice| slice.offset)
					.filter(|offset| *offset > cursor)
					.min()
				{
					Some(next) => cursor = next,
					None => break,
				}
				continue;
			};
			let take = (slice.offset + slice.len - cursor).min(width - cursor);
			merged.push(SliceRef {
				id: slice.id,
				block_id: slice.block_id,
				offset: cursor,
				len: take,
				block_offset: slice.block_offset + (cursor - slice.offset),
				written_at: slice.written_at,
			});
			cursor += take;
		}
		let mut seen = HashSet::new();
		let superseded: Vec<(u128, BlockId)> = chunk
			.slices
			.iter()
			.filter(|slice| {
				!merged
					.iter()
					.any(|kept| kept.block_id == slice.block_id && kept.id == slice.id)
			})
			.filter(|slice| seen.insert(slice.id))
			.map(|slice| (slice.id, slice.block_id))
			.collect();

		let mut batch = MutationBatch::new();
		chunk.slices = merged;
		batch.put(chunk_key, MetaStore::encode(&chunk)?);
		let mut removed = Vec::new();
		for (slice_id, block_id) in superseded {
			batch.delete(keys::slice_key(slice_id));
			removed.push(block_id);
		}
		self.retire_blocks(&mut batch, &removed).await?;
		self.meta.apply(batch).await?;
		Ok(())
	}

	pub async fn delete_file(&self, path: &str) -> Result<(), CoreError> {
		let _guard = self.meta.lock_mutations().await;
		let (parents, name) = parent_and_name(path)?;
		let parent = self.resolve_dir(parents).await?;
		let value = self
			.meta
			.get_raw(&keys::dentry_key(parent, &name))
			.await?
			.ok_or_else(|| CoreError::NotFound(path.to_string()))?;
		let inode = decode_u64(&value)?;
		let record = self.get_inode(inode).await?;

		let mut batch = MutationBatch::new();
		if record.kind == InodeKind::File {
			let prefix = keys::chunk_prefix(inode);
			let rows = self.meta.scan_prefix(&prefix).await?;
			let mut removed = Vec::new();
			for (key, value) in rows {
				let chunk: ChunkMap = serde_json::from_slice(&value)
					.map_err(|error| fog_drive_meta::MetaError::Corrupt(format!("invalid chunk: {error}")))?;
				let mut seen = HashSet::new();
				for slice in chunk.slices {
					if seen.insert(slice.id) {
						batch.delete(keys::slice_key(slice.id));
						removed.push(slice.block_id);
					}
				}
				batch.delete(key);
			}
			self.retire_blocks(&mut batch, &removed).await?;
		} else if !self.list(path).await?.is_empty() {
			return Err(CoreError::InvalidPath(format!("{} is not empty", path)));
		}
		batch.delete(keys::dentry_key(parent, &name));
		batch.delete(keys::inode_key(inode));
		self.meta.apply(batch).await?;
		Ok(())
	}

	// --- multi-volume maintenance ---

	/// Copy every block that still has a replica on `from` to another volume.
	///
	/// Ordering preserves invariant 1: the copy is PUT to the target first,
	/// then `b/{block_id}` is committed, then the source object is deleted. A
	/// crash at any point leaves at worst an orphan copy on the target.
	pub async fn rebalance_volume(&self, from: &str) -> Result<RebalanceReport, CoreError> {
		let _guard = self.meta.lock_mutations().await;
		self.pool.require(from)?;
		let mut report = RebalanceReport::default();
		for (key, value) in self.meta.scan_prefix(b"b/").await? {
			let mut block: BlockMeta = serde_json::from_slice(&value)
				.map_err(|error| fog_drive_meta::MetaError::Corrupt(format!("invalid block: {error}")))?;
			if key != keys::block_key(&block.checksum) {
				return Err(fog_drive_meta::MetaError::Corrupt("block key and checksum differ".to_string()).into());
			}
			let Some(source) = block.replica_on(from) else {
				continue;
			};
			// Queued-for-GC blocks are removed by `gc`, not migrated.
			if block.state != BlockState::Live {
				report.skipped += 1;
				continue;
			}
			let exclude: Vec<String> = block
				.normalised_replicas()
				.iter()
				.map(|replica| replica.volume.clone())
				.collect();
			let has_candidate = {
				let draining = self.draining.lock().expect("draining poisoned");
				self.pool.volumes().iter().any(|volume| {
					!exclude.iter().any(|name| name == volume.name())
						&& !draining.contains(volume.name())
				})
			};
			let target = if has_candidate {
				let targets = self.choose_targets(&exclude).await?;
				Some(targets.into_iter().next().ok_or_else(|| {
					CoreError::Storage(fog_drive_storage::StorageError::Pool("placement returned no target".to_string()))
				})?)
			} else {
				None
			};
			let target = match target {
				Some(target) => target,
				None => {
					// No free volume, but the block may already have a live
					// copy elsewhere: dropping the doomed replica loses nothing.
					let survivors = block
						.normalised_replicas()
						.into_iter()
						.filter(|replica| replica.volume != from)
						.collect::<Vec<_>>();
					let mut verified = false;
					for replica in &survivors {
						if !replica.stale && self.read_replica_raw(&block, replica).await.is_ok() {
							verified = true;
							break;
						}
					}
					if !verified {
						eprintln!("rebalance: block on {from} has no verified surviving replica");
						report.failed += 1;
						continue;
					}
					block.replicas = survivors;
					block.sync_primary();
					self.meta.put_json(key, &block).await?;
					self.meta.flush().await?;
					if let Err(error) = self.pool.require(from)?.delete(&source.object_key).await {
						eprintln!("rebalance: old object on {from} could not be deleted: {error}");
					}
					report.dropped += 1;
					continue;
				}
			};
			let target_key = block_object_key(&target, &block.checksum);
			let mut raw = None;
			for replica in block.normalised_replicas().iter().filter(|replica| !replica.stale) {
				if let Ok((_, bytes)) = self.read_replica_raw(&block, replica).await {
					raw = Some(bytes);
					break;
				}
			}
			let Some(raw) = raw else {
				eprintln!("rebalance: block on {from} has no verified readable replica");
				report.failed += 1;
				continue;
			};
			// Replicas are byte-identical copies, so move the raw object.
			if let Err(error) = self.pool.require(&target)?.put(&target_key, &raw).await {
				eprintln!("rebalance: upload to {target} failed: {error}");
				report.failed += 1;
				continue;
			}
			let new_replica = BlockReplica { volume: target.clone(), object_key: target_key.clone(), stale: false };
			match self.read_replica_raw(&block, &new_replica).await {
				Ok((_, uploaded)) if uploaded == raw => {}
				Ok(_) => {
					eprintln!("rebalance: object on {target} differs from the source");
					report.failed += 1;
					continue;
				}
				Err(error) => {
					eprintln!("rebalance: verification on {target} failed: {error}");
					report.failed += 1;
					continue;
				}
			}
			let mut replicas = block.normalised_replicas();
			for replica in &mut replicas {
				if replica.volume == from {
					replica.volume = target.clone();
					replica.object_key = target_key.clone();
					replica.stale = false;
				}
			}
			block.replicas = replicas;
			block.sync_primary();
			// Commit the new location before deleting the old object.
			self.meta.put_json(key, &block).await?;
			self.meta.flush().await?;
			if let Err(error) = self.pool.require(from)?.delete(&source.object_key).await {
				eprintln!("rebalance: old object on {from} could not be deleted: {error}");
			}
			report.moved += 1;
		}
		Ok(report)
	}

	/// True when no block, including one pending GC, points at `volume`.
	pub async fn volume_is_empty(&self, volume: &str) -> Result<bool, CoreError> {
		self.pool.require(volume)?;
		for (key, value) in self.meta.scan_prefix(b"b/").await? {
			let block: BlockMeta = serde_json::from_slice(&value)
				.map_err(|error| fog_drive_meta::MetaError::Corrupt(format!("invalid block: {error}")))?;
			if key != keys::block_key(&block.checksum) {
				return Err(fog_drive_meta::MetaError::Corrupt("block key and checksum differ".to_string()).into());
			}
			if block.has_volume(volume) {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// Delete expired, unreferenced blocks, retaining metadata on any failure.
	pub async fn gc(&self) -> Result<u64, CoreError> {
		let _guard = self.meta.lock_mutations().await;
		let counts = self.reference_counts().await?;
		let mut tasks: HashMap<BlockId, Vec<(Vec<u8>, GcTask)>> = HashMap::new();
		for (key, value) in self.meta.scan_prefix(b"gcq/").await? {
			let task: GcTask = serde_json::from_slice(&value)
				.map_err(|error| fog_drive_meta::MetaError::Corrupt(format!("invalid GC task: {error}")))?;
			tasks.entry(task.block_id).or_default().push((key, task));
		}
		self.meta.flush().await?;
		let mut deleted = 0;
		for (block_id, entries) in tasks {
			let Some(block) = self.meta.get_json::<BlockMeta>(&keys::block_key(&block_id)).await? else {
				if counts.contains_key(&block_id) {
					return Err(fog_drive_meta::MetaError::Corrupt("referenced block metadata is missing".to_string()).into());
				}
				continue;
			};
			if block.checksum != block_id {
				return Err(fog_drive_meta::MetaError::Corrupt("block key and checksum differ".to_string()).into());
			}
			if block.state != BlockState::GcPending {
				continue;
			}
			if block.refcnt != 0 || counts.contains_key(&block_id) {
				return Err(fog_drive_meta::MetaError::Corrupt("GC-pending block still has references".to_string()).into());
			}
			if entries.iter().any(|(_, task)| task.not_before > now_millis()) {
				continue;
			}
			for replica in block.normalised_replicas() {
				self.pool.require(&replica.volume)?.delete(&replica.object_key).await?;
			}
			let mut batch = MutationBatch::new();
			batch.delete(keys::block_key(&block_id));
			for (key, _) in entries {
				batch.delete(key);
			}
			self.meta.apply(batch).await?;
			deleted += 1;
		}
		Ok(deleted)
	}

	/// Verify every replica of every live block, copy a good copy over stale
	/// ones, and replenish missing replicas up to the pool's replica count.
	pub async fn scrub(&self) -> Result<ScrubReport, CoreError> {
		let _guard = self.meta.lock_mutations().await;
		let mut report = ScrubReport::default();
		for (key, value) in self.meta.scan_prefix(b"b/").await? {
			let mut block: BlockMeta = match serde_json::from_slice(&value) {
				Ok(block) => block,
				Err(_) => continue,
			};
			if block.state != BlockState::Live {
				continue;
			}
			report.blocks += 1;
			let replicas = block.normalised_replicas();
			let mut good_raw: Option<Vec<u8>> = None;
			let mut mutable = replicas.clone();
			for replica in &mut mutable {
				report.replicas += 1;
				match self.read_replica_raw(&block, replica).await {
					Ok((_plaintext, raw)) => {
						if good_raw.is_none() {
							good_raw = Some(raw);
						}
						replica.stale = false;
					}
					Err(_) => {
						replica.stale = true;
					}
				}
			}
			let Some(raw) = good_raw else {
				// Every copy failed: report, never delete. Restoring from backup
				// is the only safe action.
				report.corrupt += 1;
				continue;
			};

			// Rewrite stale copies from the good bytes, then fill missing slots.
			let mut changed = false;
			for replica in mutable.iter_mut() {
				if !replica.stale {
					continue;
				}
				let target = replica.volume.clone();
				if self.pool.get(&target).is_none() {
					continue;
				}
				if self.pool.require(&target)?.put(&replica.object_key, &raw).await.is_ok() {
					replica.stale = false;
					report.repaired += 1;
					changed = true;
				}
			}
			if mutable.len() < self.pool.replica_count() {
				let exclude: Vec<String> = mutable.iter().map(|replica| replica.volume.clone()).collect();
				// Replenishment is best effort: with every other volume draining
				// there is nowhere to place the extra copy.
				let targets = self.choose_targets(&exclude).await.unwrap_or_default();
				for target in targets {
					if mutable.len() >= self.pool.replica_count() {
						break;
					}
					let object_key = block_object_key(&target, &block.checksum);
					if self.pool.require(&target)?.put(&object_key, &raw).await.is_ok() {
						mutable.push(BlockReplica {
							volume: target,
							object_key,
							stale: false,
						});
						report.repaired += 1;
						changed = true;
					}
				}
			}
			if changed {
				block.replicas = mutable;
				block.sync_primary();
				self.meta.put_json(key, &block).await?;
			}
		}
		Ok(report)
	}

	/// Delete `blocks/` objects that no `b/` record references. Covers orphans
	/// left by a crash between the data PUT and the metadata commit.
	pub async fn reconcile_orphans(&self) -> Result<u64, CoreError> {
		let _guard = self.meta.lock_mutations().await;
		let counts = self.reference_counts().await?;
		let mut referenced: HashSet<(String, String)> = HashSet::new();
		let mut known_blocks = HashSet::new();
		for (key, value) in self.meta.scan_prefix(b"b/").await? {
			let block: BlockMeta = serde_json::from_slice(&value)
				.map_err(|error| fog_drive_meta::MetaError::Corrupt(format!("invalid block: {error}")))?;
			if key != keys::block_key(&block.checksum) {
				return Err(fog_drive_meta::MetaError::Corrupt("block key and checksum differ".to_string()).into());
			}
			known_blocks.insert(block.checksum);
			for replica in block.normalised_replicas() {
				referenced.insert((replica.volume, replica.object_key));
			}
		}
		if counts.keys().any(|block_id| !known_blocks.contains(block_id)) {
			return Err(fog_drive_meta::MetaError::Corrupt("referenced block metadata is missing".to_string()).into());
		}
		self.meta.flush().await?;
		let mut deleted = 0u64;
		for volume in self.pool.volumes() {
			for key in volume.list().await? {
				if !key.starts_with("blocks/") {
					continue;
				}
				if referenced.contains(&(volume.name().to_string(), key.clone())) {
					continue;
				}
				volume.delete(&key).await?;
				deleted += 1;
			}
		}
		Ok(deleted)
	}

	// --- internal helpers ---

	async fn read_size(&self, path: &str) -> Result<(u64, u64), CoreError> {
		let inode = self
			.inode_at(path)
			.await?
			.ok_or_else(|| CoreError::NotFound(path.to_string()))?;
		let record = self.get_inode(inode).await?;
		if record.kind != InodeKind::File {
			return Err(CoreError::InvalidPath(format!("{} is a directory", path)));
		}
		Ok((inode, record.size))
	}

	/// Store one segment of plaintext on every chosen volume; returns the block
	/// digest plus the replica layout. Falls back to raw when compression would
	/// expand the payload. Existing content is not rewritten (dedup).
	async fn put_block(&self, data: &[u8]) -> Result<BlockWrite, CoreError> {
		let digest = digest_of(data);
		if let Some(existing) = self.meta.get_json::<BlockMeta>(&keys::block_key(&digest)).await? {
			// A block is only "already present" while it is live and has at
			// least one readable replica; a GC-pending record may be resurrected.
			if existing.state == BlockState::Live && !existing.live_replicas().is_empty() {
				return Ok(BlockWrite { digest, encoded: None });
			}
			if existing.state == BlockState::GcPending && self.reference_counts().await?.contains_key(&digest) {
				return Err(fog_drive_meta::MetaError::Corrupt("GC-pending block still has references".to_string()).into());
			}
		}
		let codec = if self.options.crypto_key.is_some() {
			Codec::ZstdEnc
		} else if self.options.zstd_level > 0 {
			Codec::Zstd
		} else {
			Codec::Raw
		};
		let compressed = compress(data, codec, self.options.zstd_level)?;
		let (codec, payload, nonce) = if codec == Codec::Zstd && compressed.len() >= data.len() {
			(Codec::Raw, data.to_vec(), String::new())
		} else if self.options.crypto_key.is_some() {
			let (ciphertext, nonce) = encrypt(&compressed, self.options.crypto_key.as_ref().unwrap())?;
			(codec, ciphertext, hex::encode(nonce))
		} else {
			(codec, compressed, String::new())
		};

		// Data objects are always written before the metadata that points at
		// them: a crash here can only leave orphans.
		let mut replicas = Vec::with_capacity(self.pool.replica_count());
		let mut attempted = Vec::new();
		let mut last_error = None;
		while replicas.len() < self.pool.replica_count() {
			let name = match self.choose_targets(&attempted).await {
				Ok(names) => match names.into_iter().next() {
					Some(name) => name,
					None => break,
				},
				Err(error) => {
					if last_error.is_none() {
						last_error = Some(error.to_string());
					}
					break;
				}
			};
			attempted.push(name.clone());
			let object_key = block_object_key(&name, &digest);
			let volume = self.pool.require(&name)?;
			match tokio::time::timeout(std::time::Duration::from_secs(60), volume.put(&object_key, &payload)).await {
				Ok(Ok(())) => replicas.push(BlockReplica { volume: name, object_key, stale: false }),
				Ok(Err(error)) => {
					eprintln!("block upload to volume {name:?} failed: {error}; trying another volume");
					last_error = Some(error.to_string());
				}
				Err(_) => {
					eprintln!("block upload to volume {name:?} timed out after 60 seconds; trying another volume");
					last_error = Some(format!("volume {name:?} timed out"));
				}
			}
		}
		if replicas.len() < self.pool.replica_count() {
			return Err(CoreError::Storage(fog_drive_storage::StorageError::Pool(
				format!("could not write {} required replica(s): {}", self.pool.replica_count(), last_error.unwrap_or_else(|| "no eligible volume".to_string())),
			)));
		}
		Ok(BlockWrite {
			digest,
			encoded: Some(EncodedBlock {
				codec: codec.as_str().to_string(),
				nonce,
				size: data.len() as u64,
				replicas,
			}),
		})
	}

	/// Record one reference to a content-addressed block: create the metadata
	/// with refcnt 1 on first sight, increment on every later reference (dedup).
	async fn register_block(&self, write: &BlockWrite) -> Result<BlockMeta, CoreError> {
		let key = keys::block_key(&write.digest);
		if let Some(mut block) = self.meta.get_json::<BlockMeta>(&key).await? {
			block.refcnt += 1;
			if block.state == BlockState::GcPending {
				if let Some(encoded) = &write.encoded {
					let primary = encoded.replicas.first().ok_or_else(|| {
						CoreError::InvalidPath("new block has no replicas".to_string())
					})?;
					block.volume = primary.volume.clone();
					block.object_key = primary.object_key.clone();
					block.size = encoded.size;
					block.codec = encoded.codec.clone();
					block.nonce = encoded.nonce.clone();
					block.replicas = encoded.replicas.clone();
				}
				block.state = BlockState::Live;
			}
			return Ok(block);
		}
		let encoded = write
			.encoded
			.as_ref()
			.ok_or_else(|| CoreError::InvalidPath("dedup hit without an existing record".to_string()))?;
		let primary = &encoded.replicas[0];
		Ok(BlockMeta {
			volume: primary.volume.clone(),
			object_key: primary.object_key.clone(),
			size: encoded.size,
			checksum: write.digest,
			refcnt: 1,
			state: BlockState::Live,
			codec: encoded.codec.clone(),
			nonce: encoded.nonce.clone(),
			replicas: encoded.replicas.clone(),
		})
	}

	/// Read, decode and verify one block; served from cache when possible.
	/// Replicas are tried in order, so one damaged copy does not fail the read.
	async fn block(&self, block_id: &BlockId) -> Result<Arc<Vec<u8>>, CoreError> {
		{
			let blocks = self.blocks.lock().expect("cache poisoned");
			if let Some(block) = blocks.get(block_id) {
				return Ok(Arc::clone(block));
			}
		}
		let meta: BlockMeta = self
			.meta
			.get_json(&keys::block_key(block_id))
			.await?
			.ok_or_else(|| CoreError::NotFound(format!("block {:?}", block_id)))?;
		let replicas = meta.live_replicas();
		if replicas.is_empty() {
			return Err(CoreError::NotFound(format!("block {:?} has no live replica", block_id)));
		}
		// Missing key is a configuration error, not a corrupt replica: report it
		// before touching the volumes.
		if Codec::parse(&meta.codec) == Some(Codec::ZstdEnc) && self.options.crypto_key.is_none() {
			return Err(CoreError::InvalidPath("encrypted block without key".to_string()));
		}
		let mut failures = Vec::new();
		for replica in &replicas {
			match self.read_replica(&meta, replica).await {
				Ok(data) => {
					let mut blocks = self.blocks.lock().expect("cache poisoned");
					if blocks.len() >= self.options.block_cache_capacity {
						blocks.clear();
					}
					let block = Arc::new(data);
					blocks.insert(*block_id, Arc::clone(&block));
					return Ok(block);
				}
				Err(error) => failures.push(format!("{}: {error}", replica.volume)),
			}
		}
		Err(CoreError::ChecksumMismatch(format!(
			"no readable replica for block {:?} ({})",
			block_id,
			failures.join("; ")
		)))
	}

	/// Fetch and verify one replica, returning the raw object bytes as well so
	/// scrub/repair can copy them without re-encoding.
	async fn read_replica(&self, meta: &BlockMeta, replica: &BlockReplica) -> Result<Vec<u8>, CoreError> {
		let (plaintext, _raw) = self.read_replica_raw(meta, replica).await?;
		Ok(plaintext)
	}

	async fn read_replica_raw(
		&self,
		meta: &BlockMeta,
		replica: &BlockReplica,
	) -> Result<(Vec<u8>, Vec<u8>), CoreError> {
		let volume = self
			.pool
			.get(&replica.volume)
			.ok_or_else(|| CoreError::NotFound(format!("volume {}", replica.volume)))?;
		let raw = volume
			.get(&replica.object_key)
			.await?
			.ok_or_else(|| CoreError::NotFound(format!("object {}", replica.object_key)))?;
		let codec = Codec::parse(&meta.codec).unwrap_or(Codec::Raw);
		let compressed = if codec == Codec::ZstdEnc {
			let nonce: [u8; 24] = hex::decode(&meta.nonce)
				.map_err(|_| CoreError::ChecksumMismatch("bad nonce".to_string()))?
				.try_into()
				.map_err(|_| CoreError::ChecksumMismatch("bad nonce".to_string()))?;
			let key = self
				.options
				.crypto_key
				.ok_or_else(|| CoreError::InvalidPath("encrypted block without key".to_string()))?;
			decrypt(&raw, &nonce, &key)?
		} else {
			raw.clone()
		};
		// Checksum covers the plaintext, so it is verified after decoding.
		let data = decompress(&compressed, codec)?;
		if digest_of(&data) != meta.checksum {
			return Err(CoreError::ChecksumMismatch(replica.object_key.clone()));
		}
		Ok((data, raw))
	}

	async fn reference_counts(&self) -> Result<HashMap<BlockId, u64>, CoreError> {
		let mut counts = HashMap::new();
		let mut seen_ids = HashSet::new();
		for (key, value) in self.meta.scan_prefix(b"c/").await? {
			if key.len() != 14 {
				return Err(fog_drive_meta::MetaError::Corrupt("invalid chunk key".to_string()).into());
			}
			let chunk: ChunkMap = serde_json::from_slice(&value)
				.map_err(|error| fog_drive_meta::MetaError::Corrupt(format!("invalid chunk: {error}")))?;
			let mut slices = HashMap::new();
			for slice in chunk.slices {
				if let Some(previous) = slices.insert(slice.id, slice.block_id) {
					if previous != slice.block_id {
						return Err(fog_drive_meta::MetaError::Corrupt("slice references multiple blocks".to_string()).into());
					}
				}
			}
			for (id, block_id) in slices {
				if !seen_ids.insert(id) {
					return Err(fog_drive_meta::MetaError::Corrupt("slice ID belongs to multiple chunks".to_string()).into());
				}
				*counts.entry(block_id).or_insert(0) += 1;
			}
		}
		Ok(counts)
	}

	async fn set_reference_count(
		&self, batch: &mut MutationBatch, block_id: BlockId, mut block: BlockMeta, count: u64,
	) -> Result<(), CoreError> {
		block.refcnt = count;
		if count == 0 {
			block.state = BlockState::GcPending;
			let seq = self.meta.next_counter(keys::NEXT_SEQ_KEY, 1).await?;
			let task = GcTask { block_id, not_before: now_millis() + GC_DELAY_MILLIS };
			batch.put(keys::gcq_key(seq), MetaStore::encode(&task)?);
		} else {
			if block.state != BlockState::Live {
				return Err(fog_drive_meta::MetaError::Corrupt("referenced block is not live".to_string()).into());
			}
		}
		batch.put(keys::block_key(&block_id), MetaStore::encode(&block)?);
		Ok(())
	}

	async fn retire_blocks(&self, batch: &mut MutationBatch, removed: &[BlockId]) -> Result<(), CoreError> {
		if removed.is_empty() {
			return Ok(());
		}
		let counts = self.reference_counts().await?;
		let mut removed_counts = HashMap::new();
		for block_id in removed {
			*removed_counts.entry(*block_id).or_insert(0u64) += 1;
		}
		for (block_id, removed_count) in removed_counts {
			let remaining = counts.get(&block_id).copied().unwrap_or(0).checked_sub(removed_count)
				.ok_or_else(|| fog_drive_meta::MetaError::Corrupt("inconsistent block references".to_string()))?;
			let block = self.meta.get_json::<BlockMeta>(&keys::block_key(&block_id)).await?
				.ok_or_else(|| CoreError::NotFound(format!("block {:?}", block_id)))?;
			self.set_reference_count(batch, block_id, block, remaining).await?;
		}
		Ok(())
	}

	async fn create(&self, path: &str, kind: InodeKind) -> Result<u64, CoreError> {
		let (parents, name) = parent_and_name(path)?;
		let parent = self.resolve_dir(parents).await?;
		if self.meta.get_raw(&keys::dentry_key(parent, &name)).await?.is_some() {
			return Err(CoreError::AlreadyExists(path.to_string()));
		}
		let id = self.meta.next_counter(keys::NEXT_INODE_KEY, 2).await?;
		let now = now_millis();
		let record = InodeRecord {
			id,
			kind,
			parent,
			size: 0,
			mtime: now,
			ctime: now,
		};
		let mut batch = MutationBatch::new();
		batch.put(keys::inode_key(id), MetaStore::encode(&record)?);
		batch.put(keys::dentry_key(parent, &name), id.to_be_bytes().to_vec());
		self.meta.apply(batch).await?;
		Ok(id)
	}

	async fn inode_at(&self, path: &str) -> Result<Option<u64>, CoreError> {
		let parts = components(path)?;
		if parts.is_empty() {
			return Ok(Some(keys::ROOT_INODE));
		}
		let (parents, name) = parent_and_name(path)?;
		let parent = self.resolve_dir(parents).await?;
		match self.meta.get_raw(&keys::dentry_key(parent, &name)).await? {
			Some(value) => Ok(Some(decode_u64(&value)?)),
			None => Ok(None),
		}
	}

	async fn resolve_dir(&self, parts: Vec<String>) -> Result<u64, CoreError> {
		let mut current = keys::ROOT_INODE;
		for part in parts {
			let value = self
				.meta
				.get_raw(&keys::dentry_key(current, &part))
				.await?
				.ok_or_else(|| CoreError::NotFound(part.clone()))?;
			let id = decode_u64(&value)?;
			let record = self.get_inode(id).await?;
			if record.kind != InodeKind::Dir {
				return Err(CoreError::NotDirectory(part));
			}
			current = id;
		}
		Ok(current)
	}

	async fn get_inode(&self, id: u64) -> Result<InodeRecord, CoreError> {
		self.meta
			.get_json(&keys::inode_key(id))
			.await?
			.ok_or_else(|| CoreError::NotFound(format!("inode {}", id)))
	}
}

fn validate_upload_id(id: &str) -> Result<(), CoreError> {
	if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
		return Err(CoreError::InvalidPath("upload ID must be 32 hexadecimal characters".to_string()));
	}
	Ok(())
}

fn segments_for_block(
	chunks: &HashMap<u32, ChunkMap>, originals: &HashMap<u32, ChunkMap>, block_id: &BlockId,
) -> u64 {
	let mut count = 0;
	for (index, chunk) in chunks {
		let old_ids: HashSet<u128> = originals.get(index).into_iter()
			.flat_map(|original| original.slices.iter().map(|slice| slice.id)).collect();
		let new_ids: HashSet<u128> = chunk.slices.iter()
			.filter(|slice| &slice.block_id == block_id && !old_ids.contains(&slice.id))
			.map(|slice| slice.id).collect();
		count += new_ids.len() as u64;
	}
	count
}

fn decode_u64(bytes: &[u8]) -> Result<u64, CoreError> {
	let raw: [u8; 8] = bytes
		.try_into()
		.map_err(|_| CoreError::InvalidPath("dentry value is not a u64".to_string()))?;
	Ok(u64::from_be_bytes(raw))
}

/// `n` zero bytes; used for reads of never-written file regions.
fn repeat_zero(n: usize) -> impl Iterator<Item = u8> {
	std::iter::repeat_n(0u8, n)
}

#[cfg(test)]
mod tests {
	use super::*;
	use fog_drive_storage::LocalVolume;
	use tempfile::TempDir;

	#[derive(Debug)]
	struct FailingVolume(&'static str);

	#[derive(Debug)]
	struct ObservedVolume {
		inner: LocalVolume,
		active: std::sync::atomic::AtomicUsize,
		max_active: std::sync::atomic::AtomicUsize,
	}

	#[derive(Debug)]
	struct CorruptingVolume(LocalVolume);

	#[derive(Debug)]
	struct UsageFailingVolume(LocalVolume);

	#[async_trait::async_trait]
	impl Volume for UsageFailingVolume {
		fn name(&self) -> &str { self.0.name() }
		async fn put(&self, key: &str, data: &[u8]) -> Result<(), fog_drive_storage::StorageError> {
			self.0.put(key, data).await
		}
		async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, fog_drive_storage::StorageError> {
			self.0.get(key).await
		}
		async fn delete(&self, key: &str) -> Result<(), fog_drive_storage::StorageError> {
			self.0.delete(key).await
		}
		async fn list(&self) -> Result<Vec<String>, fog_drive_storage::StorageError> {
			self.0.list().await
		}
		async fn usage(&self) -> Result<Option<u64>, fog_drive_storage::StorageError> {
			Err(std::io::Error::other("injected usage failure").into())
		}
	}

	#[async_trait::async_trait]
	impl Volume for CorruptingVolume {
		fn name(&self) -> &str { self.0.name() }
		async fn put(&self, key: &str, _: &[u8]) -> Result<(), fog_drive_storage::StorageError> {
			self.0.put(key, b"corrupted").await
		}
		async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, fog_drive_storage::StorageError> {
			self.0.get(key).await
		}
		async fn delete(&self, key: &str) -> Result<(), fog_drive_storage::StorageError> {
			self.0.delete(key).await
		}
		async fn list(&self) -> Result<Vec<String>, fog_drive_storage::StorageError> {
			self.0.list().await
		}
	}

	#[async_trait::async_trait]
	impl Volume for ObservedVolume {
		fn name(&self) -> &str { self.inner.name() }
		async fn put(&self, key: &str, data: &[u8]) -> Result<(), fog_drive_storage::StorageError> {
			use std::sync::atomic::Ordering;
			let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
			self.max_active.fetch_max(active, Ordering::SeqCst);
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
			let result = self.inner.put(key, data).await;
			self.active.fetch_sub(1, Ordering::SeqCst);
			result
		}
		async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, fog_drive_storage::StorageError> {
			self.inner.get(key).await
		}
		async fn delete(&self, key: &str) -> Result<(), fog_drive_storage::StorageError> {
			self.inner.delete(key).await
		}
		async fn list(&self) -> Result<Vec<String>, fog_drive_storage::StorageError> {
			self.inner.list().await
		}
	}

	#[async_trait::async_trait]
	impl Volume for FailingVolume {
		fn name(&self) -> &str { self.0 }
		async fn put(&self, _: &str, _: &[u8]) -> Result<(), fog_drive_storage::StorageError> {
			Err(std::io::Error::other("injected write failure").into())
		}
		async fn get(&self, _: &str) -> Result<Option<Vec<u8>>, fog_drive_storage::StorageError> {
			Err(std::io::Error::other("injected read failure").into())
		}
		async fn delete(&self, _: &str) -> Result<(), fog_drive_storage::StorageError> { Ok(()) }
		async fn list(&self) -> Result<Vec<String>, fog_drive_storage::StorageError> { Ok(Vec::new()) }
	}

	#[tokio::test]
	async fn failed_volume_falls_back_to_another_volume() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let pool = StoragePool::new(PoolOptions::default(), vec![
			Arc::new(FailingVolume("failed")),
			Arc::new(LocalVolume::new("healthy", dir.path().join("data"))),
		]).unwrap();
		let drive = Drive::with_pool(meta.clone(), Arc::new(pool), DriveOptions::default());
		drive.init().await.unwrap();
		drive.write_file("/fallback", b"fallback data").await.unwrap();
		assert_eq!(drive.read_file("/fallback").await.unwrap(), b"fallback data");
		let block: BlockMeta = meta.get_json(&keys::block_key(&digest_of(b"fallback data"))).await.unwrap().unwrap();
		assert_eq!(block.live_replicas()[0].volume, "healthy");
	}

	#[tokio::test]
	async fn fallback_preserves_the_requested_replica_count() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let pool = StoragePool::new(PoolOptions { replicas: 2 }, vec![
			Arc::new(FailingVolume("failed")),
			Arc::new(LocalVolume::new("one", dir.path().join("one"))),
			Arc::new(LocalVolume::new("two", dir.path().join("two"))),
		]).unwrap();
		let drive = Drive::with_pool(meta.clone(), Arc::new(pool), DriveOptions::default());
		drive.init().await.unwrap();
		drive.write_file("/replicated-fallback", b"replicated data").await.unwrap();
		let block: BlockMeta = meta.get_json(&keys::block_key(&digest_of(b"replicated data"))).await.unwrap().unwrap();
		let names: HashSet<_> = block.live_replicas().into_iter().map(|replica| replica.volume).collect();
		assert_eq!(names, HashSet::from(["one".to_string(), "two".to_string()]));
	}

	#[tokio::test]
	async fn all_failed_volumes_leave_no_block_metadata() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let pool = StoragePool::new(PoolOptions::default(), vec![
			Arc::new(FailingVolume("first")),
			Arc::new(FailingVolume("second")),
		]).unwrap();
		let drive = Drive::with_pool(meta.clone(), Arc::new(pool), DriveOptions::default());
		drive.init().await.unwrap();
		assert!(drive.write_file("/failed", b"unavailable data").await.is_err());
		assert!(meta.get_json::<BlockMeta>(&keys::block_key(&digest_of(b"unavailable data"))).await.unwrap().is_none());
	}

	#[tokio::test]
	async fn large_write_splits_blocks_and_counts_repeated_content() {
		let f = fixture().await;
		let data = vec![42u8; (BLOCK_SIZE * 2) as usize];
		f.drive.write_file("/blocks", &data).await.unwrap();
		assert_eq!(f.drive.read_file("/blocks").await.unwrap(), data);
		let inode = f.drive.stat("/blocks").await.unwrap();
		let chunk: ChunkMap = f.meta.get_json(&keys::chunk_key(inode.id, 0)).await.unwrap().unwrap();
		assert_eq!(chunk.slices.len(), 2);
		assert!(chunk.slices.iter().all(|slice| slice.len <= BLOCK_SIZE));
		let block: BlockMeta = f.meta.get_json(&keys::block_key(&chunk.slices[0].block_id)).await.unwrap().unwrap();
		assert_eq!(block.refcnt, 2);
	}

	#[tokio::test]
	async fn distinct_blocks_are_uploaded_concurrently() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume = Arc::new(ObservedVolume {
			inner: LocalVolume::new("local", dir.path().join("data")),
			active: std::sync::atomic::AtomicUsize::new(0),
			max_active: std::sync::atomic::AtomicUsize::new(0),
		});
		let drive = Drive::new(meta, volume.clone());
		drive.init().await.unwrap();
		let mut data = vec![1u8; (BLOCK_SIZE * 2) as usize];
		data[BLOCK_SIZE as usize..].fill(2);
		drive.write_file("/parallel", &data).await.unwrap();
		assert!(volume.max_active.load(std::sync::atomic::Ordering::SeqCst) >= 2);
		assert_eq!(drive.read_file("/parallel").await.unwrap(), data);
	}

	#[tokio::test]
	async fn write_across_logical_chunk_boundary_reads_back() {
		let f = fixture().await;
		let offset = (1u64 << CHUNK_SHIFT) - 2;
		f.drive.write_file_at("/boundary", b"abcd", offset, CrashPoint::None).await.unwrap();
		assert_eq!(f.drive.read_range("/boundary", offset, 4).await.unwrap(), b"abcd");
		let inode = f.drive.stat("/boundary").await.unwrap();
		for index in 0..=1 {
			let chunk: ChunkMap = f.meta.get_json(&keys::chunk_key(inode.id, index)).await.unwrap().unwrap();
			assert_eq!(chunk.slices.len(), 1);
		}
	}

	struct Fixture {
		_dir: TempDir,
		drive: Drive,
		meta: Arc<MetaStore>,
	}

	async fn fixture() -> Fixture {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
		let drive = Drive::new(meta.clone(), volume);
		drive.init().await.unwrap();
		Fixture { _dir: dir, drive, meta }
	}

	#[tokio::test]
	async fn upload_checkpoint_commits_with_segment_and_accepts_identical_retry() {
		let f = fixture().await;
		let id = "0123456789abcdef0123456789abcdef";
		assert_eq!(f.drive.write_upload_segment(id, "/stage", b"first", 0).await.unwrap(), 5);
		assert_eq!(f.drive.write_upload_segment(id, "/stage", b"first", 0).await.unwrap(), 5);
		assert!(f.drive.write_upload_segment(id, "/stage", b"other", 0).await.is_err());
		assert!(f.drive.write_upload_segment(id, "/other", b"next", 5).await.is_err());
		assert_eq!(f.drive.write_upload_segment(id, "/stage", b"next", 5).await.unwrap(), 9);
		assert_eq!(f.drive.read_file("/stage").await.unwrap(), b"firstnext");
		let checkpoint = f.drive.upload_checkpoint(id).await.unwrap().unwrap();
		assert_eq!(checkpoint.offset, 9);
		let reopened = Drive::new(f.meta.clone(), f.drive.pool().require("local").unwrap());
		assert_eq!(reopened.upload_checkpoint(id).await.unwrap().unwrap(), checkpoint);
		assert_eq!(reopened.read_file("/stage").await.unwrap(), b"firstnext");
		f.drive.write_file_at("/stage", b"x", 0, CrashPoint::None).await.unwrap();
		assert!(f.drive.write_upload_segment(id, "/stage", b"tail", 9).await.is_err());
	}

	#[tokio::test]
	async fn interrupted_segment_does_not_advance_checkpoint() {
		let f = fixture().await;
		let id = "0123456789abcdef0123456789abcdef";
		f.drive.write_upload_segment(id, "/stage", b"first", 0).await.unwrap();
		let saved = f.drive.upload_checkpoint(id).await.unwrap().unwrap();
		let next = UploadCheckpoint {
			path: "/stage".to_string(), inode: saved.inode, mtime: saved.mtime,
			offset: 9, last_offset: 5, last_digest: digest_of(b"next"),
		};
		let result = f.drive.write_file_at_locked(
			"/stage", b"next", 5, CrashPoint::AfterDataBeforeMeta,
			Some((keys::upload_key(id), next)),
		).await;
		assert!(matches!(result, Err(CoreError::InjectedCrash)));
		assert_eq!(f.drive.upload_checkpoint(id).await.unwrap().unwrap(), saved);
		assert_eq!(f.drive.read_file("/stage").await.unwrap(), b"first");
		f.drive.write_upload_segment(id, "/stage", b"next", 5).await.unwrap();
		assert_eq!(f.drive.read_file("/stage").await.unwrap(), b"firstnext");
	}

	#[tokio::test]
	async fn interrupted_first_segment_does_not_create_staging_file() {
		let f = fixture().await;
		let id = "0123456789abcdef0123456789abcdef";
		let checkpoint = UploadCheckpoint {
			path: "/stage".to_string(), inode: 0, mtime: 0,
			offset: 5, last_offset: 0, last_digest: digest_of(b"first"),
		};
		let result = f.drive.write_file_at_locked(
			"/stage", b"first", 0, CrashPoint::AfterDataBeforeMeta,
			Some((keys::upload_key(id), checkpoint)),
		).await;
		assert!(matches!(result, Err(CoreError::InjectedCrash)));
		assert!(matches!(f.drive.stat("/stage").await, Err(CoreError::NotFound(_))));
		assert!(f.drive.upload_checkpoint(id).await.unwrap().is_none());
		f.drive.write_upload_segment(id, "/stage", b"first", 0).await.unwrap();
		assert_eq!(f.drive.read_file("/stage").await.unwrap(), b"first");
	}

	#[tokio::test]
	async fn upload_checkpoint_survives_reopening_metadata() {
		let dir = tempfile::tempdir().unwrap();
		let id = "0123456789abcdef0123456789abcdef";
		{
			let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
			let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
			let drive = Drive::new(meta, volume);
			drive.init().await.unwrap();
			drive.write_upload_segment(id, "/stage", b"first", 0).await.unwrap();
		}
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
		let drive = Drive::new(meta, volume);
		assert_eq!(drive.upload_checkpoint(id).await.unwrap().unwrap().offset, 5);
		drive.write_upload_segment(id, "/stage", b"next", 5).await.unwrap();
		assert_eq!(drive.read_file("/stage").await.unwrap(), b"firstnext");
	}

	async fn expire_gc_tasks(meta: &MetaStore) {
		for (key, value) in meta.scan_prefix(b"gcq/").await.unwrap() {
			let mut task: GcTask = serde_json::from_slice(&value).unwrap();
			task.not_before = 0;
			meta.put_json(key, &task).await.unwrap();
		}
	}

	#[tokio::test]
	async fn delete_retires_each_shared_slice_once_and_gc_preserves_other_files() {
		let f = fixture().await;
		let data = vec![42; (BLOCK_SIZE * 2) as usize];
		f.drive.write_file("/repeated", &data).await.unwrap();
		f.drive.write_file("/shared", &data[..BLOCK_SIZE as usize]).await.unwrap();
		let inode = f.drive.stat("/repeated").await.unwrap().id;
		let digest = digest_of(&data[..BLOCK_SIZE as usize]);
		f.drive.delete_file("/repeated").await.unwrap();
		assert!(f.meta.scan_prefix(&keys::chunk_prefix(inode)).await.unwrap().is_empty());
		let block: BlockMeta = f.meta.get_json(&keys::block_key(&digest)).await.unwrap().unwrap();
		assert_eq!(block.refcnt, 1);
		assert_eq!(block.state, BlockState::Live);
		assert_eq!(f.drive.gc().await.unwrap(), 0);
		assert_eq!(f.drive.read_file("/shared").await.unwrap(), data[..BLOCK_SIZE as usize]);
		f.drive.delete_file("/shared").await.unwrap();
		assert_eq!(f.drive.gc().await.unwrap(), 0);
		expire_gc_tasks(&f.meta).await;
		assert_eq!(f.drive.gc().await.unwrap(), 1);
		assert!(f.meta.get_raw(&keys::block_key(&digest)).await.unwrap().is_none());
		assert!(f.drive.list_objects().await.unwrap().is_empty());
	}

	#[tokio::test]
	async fn random_overwrite_counts_split_slice_once_and_retires_fully_covered_blocks() {
		let f = fixture().await;
		f.drive.write_file("/one", b"abcdefghij").await.unwrap();
		f.drive.write_file("/two", b"abcdefghij").await.unwrap();
		f.drive.write_file_at("/one", b"XY", 4, CrashPoint::None).await.unwrap();
		f.drive.delete_file("/one").await.unwrap();
		let old = block_meta(&f.meta, b"abcdefghij").await;
		assert_eq!(old.refcnt, 1);
		assert_eq!(old.state, BlockState::Live);
		expire_gc_tasks(&f.meta).await;
		f.drive.gc().await.unwrap();
		assert_eq!(f.drive.read_file("/two").await.unwrap(), b"abcdefghij");
		f.drive.write_file_at("/two", b"replacement", 0, CrashPoint::None).await.unwrap();
		let old = block_meta(&f.meta, b"abcdefghij").await;
		assert_eq!(old.state, BlockState::GcPending);
		expire_gc_tasks(&f.meta).await;
		f.drive.gc().await.unwrap();
		assert_eq!(f.drive.read_file("/two").await.unwrap(), b"replacement");
	}

	#[tokio::test]
	async fn gc_rechecks_references_instead_of_trusting_legacy_refcounts() {
		let f = fixture().await;
		f.drive.write_file("/one", b"important").await.unwrap();
		let id = digest_of(b"important");
		let mut block = block_meta(&f.meta, b"important").await;
		block.refcnt = 0;
		block.state = BlockState::GcPending;
		f.meta.put_json(keys::block_key(&id), &block).await.unwrap();
		let task = GcTask { block_id: id, not_before: 0 };
		f.meta.put_json(keys::gcq_key(123), &task).await.unwrap();
		assert!(f.drive.gc().await.is_err());
		assert!(f.drive.write_file("/two", b"important").await.is_err());
		assert_eq!(f.drive.read_file("/one").await.unwrap(), b"important");
		assert!(!f.drive.list_objects().await.unwrap().is_empty());
	}

	#[tokio::test]
	async fn resurrected_block_gets_a_new_gc_grace_period() {
		let f = fixture().await;
		f.drive.write_file("/one", b"again").await.unwrap();
		f.drive.delete_file("/one").await.unwrap();
		expire_gc_tasks(&f.meta).await;
		f.drive.write_file("/two", b"again").await.unwrap();
		f.drive.delete_file("/two").await.unwrap();
		assert_eq!(f.drive.gc().await.unwrap(), 0);
		assert_eq!(f.drive.list_objects().await.unwrap().len(), 1);
		expire_gc_tasks(&f.meta).await;
		assert_eq!(f.drive.gc().await.unwrap(), 1);
		assert!(f.drive.list_objects().await.unwrap().is_empty());
	}

	#[tokio::test]
	async fn gc_keeps_metadata_if_a_replica_volume_is_missing() {
		let (_dir, drive, meta) = pool_fixture(2, &["a", "b"], DriveOptions::default()).await;
		drive.write_file("/replicas", b"payload").await.unwrap();
		drive.delete_file("/replicas").await.unwrap();
		expire_gc_tasks(&meta).await;
		let id = digest_of(b"payload");
		let mut block = block_meta(&meta, b"payload").await;
		block.replicas[0].volume = "missing".to_string();
		meta.put_json(keys::block_key(&id), &block).await.unwrap();
		assert!(drive.gc().await.is_err());
		assert!(meta.get_raw(&keys::block_key(&id)).await.unwrap().is_some());
		assert!(!meta.scan_prefix(b"gcq/").await.unwrap().is_empty());
	}

	#[tokio::test]
	async fn shared_metadata_handle_serializes_concurrent_writes() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
		let first = Drive::new(meta.clone(), volume.clone());
		let second = Drive::new(meta.clone(), volume);
		first.init().await.unwrap();
		let (a, b) = tokio::join!(
			first.write_file("/one", b"shared"),
			second.write_file("/two", b"shared"),
		);
		a.unwrap();
		b.unwrap();
		assert_eq!(block_meta(&meta, b"shared").await.refcnt, 2);
		first.delete_file("/one").await.unwrap();
		assert_eq!(second.read_file("/two").await.unwrap(), b"shared");
		assert_eq!(block_meta(&meta, b"shared").await.refcnt, 1);
	}

	#[tokio::test]
	async fn orphan_reconciliation_fails_closed_on_corrupt_block_metadata() {
		let f = fixture().await;
		f.drive.write_file("/keep", b"safe").await.unwrap();
		let mut batch = MutationBatch::new();
		batch.put(keys::block_key(&digest_of(b"safe")), b"invalid json".to_vec());
		f.meta.apply(batch).await.unwrap();
		assert!(f.drive.reconcile_orphans().await.is_err());
		assert_eq!(f.drive.list_objects().await.unwrap().len(), 1);
	}

	#[tokio::test]
	async fn overwrite_with_identical_block_keeps_the_new_reference_live() {
		let f = fixture().await;
		f.drive.write_file("/same", b"same").await.unwrap();
		f.drive.write_file_at("/same", b"same", 0, CrashPoint::None).await.unwrap();
		let block = block_meta(&f.meta, b"same").await;
		assert_eq!(block.refcnt, 1);
		assert_eq!(block.state, BlockState::Live);
		assert!(f.meta.scan_prefix(b"gcq/").await.unwrap().is_empty());
		assert_eq!(f.drive.read_file("/same").await.unwrap(), b"same");
	}

	#[tokio::test]
	async fn crud_survives_reopen() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
		let drive = Drive::new(meta.clone(), volume);
		drive.init().await.unwrap();
		drive.create_dir("/photos").await.unwrap();
		drive.create_file("/photos/a.txt").await.unwrap();
		drive.write_file("/photos/a.txt", b"hello fog").await.unwrap();
		assert_eq!(drive.read_file("/photos/a.txt").await.unwrap(), b"hello fog");
		assert_eq!(drive.list("/photos").await.unwrap().len(), 1);
		drive.flush().await.unwrap();
		drop(drive);

		let meta2 = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume2: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
		let reopened = Drive::new(meta2, volume2);
		assert_eq!(reopened.read_file("/photos/a.txt").await.unwrap(), b"hello fog");
		reopened.delete_file("/photos/a.txt").await.unwrap();
		assert!(reopened.read_file("/photos/a.txt").await.is_err());
	}

	#[tokio::test]
	async fn random_writes_overlap_and_read_newest() {
		let f = fixture().await;
		f.drive.create_file("/big.bin").await.unwrap();
		f.drive
			.write_file_at("/big.bin", &[1u8; 100], 0, CrashPoint::None)
			.await
			.unwrap();
		f.drive
			.write_file_at("/big.bin", &[2u8; 50], 40, CrashPoint::None)
			.await
			.unwrap();
		f.drive
			.write_file_at("/big.bin", &[3u8; 30], 130, CrashPoint::None)
			.await
			.unwrap();
		let data = f.drive.read_file("/big.bin").await.unwrap();
		assert_eq!(data.len(), 160);
		assert_eq!(&data[0..40], &[1u8; 40]);
		assert_eq!(&data[40..90], &[2u8; 50]);
		assert_eq!(&data[90..100], &[1u8; 10]);
		assert_eq!(&data[100..130], &[0u8; 30]);
		assert_eq!(&data[130..160], &[3u8; 30]);
		assert_eq!(f.drive.stat("/big.bin").await.unwrap().size, 160);
	}

	#[tokio::test]
	async fn range_read_returns_requested_window() {
		let f = fixture().await;
		f.drive.create_file("/r.bin").await.unwrap();
		f.drive
			.write_file("/r.bin", &(0..1000u64).map(|v| v as u8).collect::<Vec<u8>>())
			.await
			.unwrap();
		let window = f.drive.read_range("/r.bin", 100, 50).await.unwrap();
		assert_eq!(window.len(), 50);
		assert_eq!(window.first(), Some(&100u8));
		assert!(f.drive.read_range("/r.bin", 999, 2).await.is_err());
	}

	#[tokio::test]
	async fn compaction_merges_overlapping_slices() {
		let f = fixture().await;
		f.drive.create_file("/c.bin").await.unwrap();
		f.drive
			.write_file_at("/c.bin", &[9u8; 64], 0, CrashPoint::None)
			.await
			.unwrap();
		f.drive
			.write_file_at("/c.bin", &[8u8; 32], 16, CrashPoint::None)
			.await
			.unwrap();
		let inode = f.drive.stat("/c.bin").await.unwrap().id;
		f.drive.compact_chunk(inode, 0).await.unwrap();
		let data = f.drive.read_file("/c.bin").await.unwrap();
		assert_eq!(&data[16..48], &[8u8; 32]);
		assert_eq!(&data[0..16], &[9u8; 16]);
		assert_eq!(&data[48..64], &[9u8; 16]);
	}

	#[tokio::test]
	async fn compaction_retires_a_fully_superseded_slice() {
		let f = fixture().await;
		f.drive.write_file("/compact", b"old!").await.unwrap();
		f.drive.write_file_at("/compact", b"new!", 4, CrashPoint::None).await.unwrap();
		let inode = f.drive.stat("/compact").await.unwrap().id;
		let key = keys::chunk_key(inode, 0);
		let mut chunk: ChunkMap = f.meta.get_json(&key).await.unwrap().unwrap();
		let old_id = chunk.slices[0].id;
		chunk.slices[1].offset = 0;
		f.meta.put_json(key, &chunk).await.unwrap();
		f.drive.compact_chunk(inode, 0).await.unwrap();
		assert!(f.meta.get_raw(&keys::slice_key(old_id)).await.unwrap().is_none());
		assert_eq!(block_meta(&f.meta, b"old!").await.state, BlockState::GcPending);
		assert_eq!(f.drive.read_range("/compact", 0, 4).await.unwrap(), b"new!");
	}

	#[tokio::test]
	async fn crash_before_metadata_leaves_orphan_only() {
		let f = fixture().await;
		f.drive.create_file("/orphan.txt").await.unwrap();
		let result = f
			.drive
			.write_file_at("/orphan.txt", b"payload", 0, CrashPoint::AfterDataBeforeMeta)
			.await;
		assert!(matches!(result, Err(CoreError::InjectedCrash)));

		let inode = f.drive.stat("/orphan.txt").await.unwrap().id;
		let chunk: ChunkMap = f
			.meta
			.get_json(&keys::chunk_key(inode, 0))
			.await
			.unwrap()
			.unwrap_or_default();
		assert!(chunk.slices.is_empty(), "no pointer may reference uncommitted data");
		assert_eq!(f.drive.read_file("/orphan.txt").await.unwrap(), Vec::<u8>::new());

		let digest = digest_of(b"payload");
		let expected = block_object_key("local", &digest);
		assert!(
			f.drive.list_objects().await.unwrap().contains(&expected),
			"the orphan object must remain for the reconciler"
		);
	}

	#[tokio::test]
	async fn encryption_roundtrip() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
		let key = [7u8; 32];
		let drive = Drive::with_options(
			meta.clone(),
			volume.clone(),
			DriveOptions {
				crypto_key: Some(key),
				..DriveOptions::default()
			},
		);
		drive.init().await.unwrap();
		drive.create_file("/secret.bin").await.unwrap();
		drive.write_file("/secret.bin", b"plaintext payload").await.unwrap();
		assert_eq!(drive.read_file("/secret.bin").await.unwrap(), b"plaintext payload");
		drive.flush().await.unwrap();
		drop(drive);

		let reopened = Drive::with_options(
			meta,
			volume,
			DriveOptions {
				crypto_key: Some(key),
				..DriveOptions::default()
			},
		);
		assert_eq!(reopened.read_file("/secret.bin").await.unwrap(), b"plaintext payload");
	}

	#[tokio::test]
	async fn encrypted_block_fails_without_key() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("local", dir.path().join("data")));
		let key = [9u8; 32];
		let drive = Drive::with_options(
			meta.clone(),
			volume.clone(),
			DriveOptions {
				crypto_key: Some(key),
				..DriveOptions::default()
			},
		);
		drive.init().await.unwrap();
		drive.create_file("/k.bin").await.unwrap();
		drive.write_file("/k.bin", b"payload").await.unwrap();
		drive.flush().await.unwrap();
		drop(drive);

		let broken = Drive::with_options(meta, volume, DriveOptions::default());
		let error = broken.read_file("/k.bin").await.unwrap_err();
		assert!(matches!(error, CoreError::InvalidPath(_)));
	}

	#[tokio::test]
	async fn write_spanning_chunk_boundary() {
		let f = fixture().await;
		f.drive.create_file("/x.bin").await.unwrap();
		f.drive
			.write_file_at("/x.bin", &[1u8; 70], 0, CrashPoint::None)
			.await
			.unwrap();
		f.drive
			.write_file_at("/x.bin", &[2u8; 10], 60, CrashPoint::None)
			.await
			.unwrap();
		let inode = f.drive.stat("/x.bin").await.unwrap().id;
		let chunk: ChunkMap = f.meta.get_json(&keys::chunk_key(inode, 0)).await.unwrap().unwrap();
		assert_eq!(chunk.slices.len(), 2);
		let data = f.drive.read_file("/x.bin").await.unwrap();
		assert_eq!(data.len(), 70);
		assert_eq!(&data[0..60], &[1u8; 60]);
		assert_eq!(&data[60..70], &[2u8; 10]);
	}

	#[tokio::test]
	async fn compressed_block_is_smaller_and_reads_back() {
		let f = fixture().await;
		f.drive.create_file("/z.bin").await.unwrap();
		let payload = vec![7u8; 1 << 20];
		f.drive.write_file("/z.bin", &payload).await.unwrap();
		let meta: BlockMeta = f
			.meta
			.get_json(&keys::block_key(&digest_of(&payload)))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(meta.codec, "zstd");
		assert_eq!(f.drive.read_file("/z.bin").await.unwrap(), payload);
	}

	// --- M2 multi-volume ---

	async fn pool_fixture(
		replicas: usize,
		names: &[&str],
		options: DriveOptions,
	) -> (TempDir, Drive, Arc<MetaStore>) {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let mut volumes: Vec<Arc<dyn Volume>> = Vec::new();
		for name in names {
			let root = dir.path().join(name);
			tokio::fs::create_dir_all(&root).await.unwrap();
			volumes.push(Arc::new(LocalVolume::new(*name, root)));
		}
		let pool = Arc::new(StoragePool::new(PoolOptions { replicas }, volumes).unwrap());
		let drive = Drive::with_pool(meta.clone(), pool, options);
		drive.init().await.unwrap();
		(dir, drive, meta)
	}

	async fn block_meta(meta: &Arc<MetaStore>, data: &[u8]) -> BlockMeta {
		meta.get_json(&keys::block_key(&digest_of(data)))
			.await
			.unwrap()
			.expect("block record")
	}

	#[tokio::test]
	async fn replicated_block_lands_on_distinct_volumes() {
		let (_dir, drive, meta) = pool_fixture(2, &["a", "b"], DriveOptions::default()).await;
		drive.create_file("/x.bin").await.unwrap();
		drive.write_file("/x.bin", &[5u8; 4096]).await.unwrap();

		let block = block_meta(&meta, &[5u8; 4096]).await;
		assert_eq!(block.replicas.len(), 2);
		assert_ne!(block.replicas[0].volume, block.replicas[1].volume);
		assert_eq!(drive.list_objects().await.unwrap().len(), 2);
		assert_eq!(drive.read_file("/x.bin").await.unwrap(), vec![5u8; 4096]);
	}

	#[tokio::test]
	async fn read_falls_back_to_surviving_replica() {
		let (_dir, drive, meta) = pool_fixture(2, &["a", "b"], DriveOptions::default()).await;
		drive.create_file("/x.bin").await.unwrap();
		drive.write_file("/x.bin", b"replicated payload").await.unwrap();
		// Populate then clear the block cache so the next read hits the volume.
		drive.flush().await.unwrap();

		let block = block_meta(&meta, b"replicated payload").await;
		let victim = block.replicas[0].clone();
		drive
			.pool()
			.require(&victim.volume)
			.unwrap()
			.delete(&victim.object_key)
			.await
			.unwrap();

		assert_eq!(drive.read_file("/x.bin").await.unwrap(), b"replicated payload");
	}

	#[tokio::test]
	async fn draining_volume_stops_receiving_blocks() {
		let (_dir, drive, meta) = pool_fixture(1, &["a", "b"], DriveOptions::default()).await;
		drive.create_file("/one.bin").await.unwrap();
		drive.write_file("/one.bin", b"first payload").await.unwrap();
		let first = block_meta(&meta, b"first payload").await;
		let drained = first.volume.clone();

		drive.set_volume_draining(&drained, true).await.unwrap();
		drive.create_file("/two.bin").await.unwrap();
		drive.write_file("/two.bin", b"second payload").await.unwrap();
		let second = block_meta(&meta, b"second payload").await;
		assert_ne!(second.volume, drained);
	}

	#[tokio::test]
	async fn rebalance_migrates_blocks_without_data_loss() {
		let (_dir, drive, meta) = pool_fixture(1, &["a", "b"], DriveOptions::default()).await;
		drive.create_file("/x.bin").await.unwrap();
		let payload = vec![3u8; 8192];
		drive.write_file("/x.bin", &payload).await.unwrap();
		let source = block_meta(&meta, &payload).await.volume.clone();

		drive.set_volume_draining(&source, true).await.unwrap();
		let report = drive.rebalance_volume(&source).await.unwrap();
		assert!(report.moved >= 1);
		assert!(drive.volume_is_empty(&source).await.unwrap());

		let block = block_meta(&meta, &payload).await;
		assert!(!block.has_volume(&source));
		drive.flush().await.unwrap();
		assert_eq!(drive.read_file("/x.bin").await.unwrap(), payload);
	}

	#[tokio::test]
	async fn rebalance_refuses_to_delete_source_if_target_is_corrupt() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let source = Arc::new(LocalVolume::new("a", dir.path().join("a")));
		let target = Arc::new(CorruptingVolume(LocalVolume::new("b", dir.path().join("b"))));
		let pool = StoragePool::new(PoolOptions::default(), vec![source.clone(), target]).unwrap();
		let drive = Drive::with_pool(meta.clone(), Arc::new(pool), DriveOptions::default());
		drive.init().await.unwrap();
		drive.write_file("/data", b"important").await.unwrap();
		let original = block_meta(&meta, b"important").await;
		assert_eq!(original.volume, "a");
		drive.set_volume_draining("a", true).await.unwrap();
		let report = drive.rebalance_volume("a").await.unwrap();
		assert_eq!(report.failed, 1);
		assert!(block_meta(&meta, b"important").await.has_volume("a"));
		assert!(source.get(&original.object_key).await.unwrap().is_some());
		drive.flush().await.unwrap();
		assert_eq!(drive.read_file("/data").await.unwrap(), b"important");
	}

	#[tokio::test]
	async fn rebalance_reports_placement_errors_without_dropping_replicas() {
		let dir = tempfile::tempdir().unwrap();
		let meta = Arc::new(MetaStore::open_local(dir.path(), "meta").await.unwrap());
		let a: Arc<dyn Volume> = Arc::new(LocalVolume::new("a", dir.path().join("a")));
		let b: Arc<dyn Volume> = Arc::new(LocalVolume::new("b", dir.path().join("b")));
		let pool = StoragePool::new(PoolOptions { replicas: 2 }, vec![a.clone(), b.clone()]).unwrap();
		let initial = Drive::with_pool(meta.clone(), Arc::new(pool), DriveOptions::default());
		initial.init().await.unwrap();
		initial.write_file("/data", b"important").await.unwrap();
		let block = block_meta(&meta, b"important").await;
		let c: Arc<dyn Volume> = Arc::new(UsageFailingVolume(LocalVolume::new("c", dir.path().join("c"))));
		let pool = StoragePool::new(PoolOptions { replicas: 2 }, vec![a, b, c]).unwrap();
		let drive = Drive::with_pool(meta.clone(), Arc::new(pool), DriveOptions::default());
		drive.init().await.unwrap();
		assert!(drive.rebalance_volume(&block.replicas[0].volume).await.is_err());
		assert_eq!(block_meta(&meta, b"important").await.replicas.len(), 2);
		assert_eq!(drive.read_file("/data").await.unwrap(), b"important");
	}

	#[tokio::test]
	async fn rebalance_never_drops_the_only_readable_replica() {
		let (_dir, drive, meta) = pool_fixture(2, &["a", "b"], DriveOptions::default()).await;
		drive.write_file("/data", b"important").await.unwrap();
		let block = block_meta(&meta, b"important").await;
		let source = &block.replicas[0];
		let survivor = &block.replicas[1];
		drive.pool().require(&survivor.volume).unwrap().delete(&survivor.object_key).await.unwrap();
		drive.set_volume_draining(&source.volume, true).await.unwrap();
		let report = drive.rebalance_volume(&source.volume).await.unwrap();
		assert_eq!(report.failed, 1);
		assert!(block_meta(&meta, b"important").await.has_volume(&source.volume));
		drive.flush().await.unwrap();
		assert_eq!(drive.read_file("/data").await.unwrap(), b"important");
	}

	#[tokio::test]
	async fn rebalance_recovers_from_a_corrupt_encrypted_source_replica() {
		let options = DriveOptions { crypto_key: Some([7; 32]), ..DriveOptions::default() };
		let (_dir, drive, meta) = pool_fixture(2, &["a", "b", "c"], options).await;
		drive.write_file("/data", b"important").await.unwrap();
		let block = block_meta(&meta, b"important").await;
		let source = &block.replicas[0];
		drive.pool().require(&source.volume).unwrap().put(&source.object_key, b"short").await.unwrap();
		drive.set_volume_draining(&source.volume, true).await.unwrap();
		let report = drive.rebalance_volume(&source.volume).await.unwrap();
		assert_eq!(report.moved, 1);
		assert_eq!(report.failed, 0);
		assert!(!block_meta(&meta, b"important").await.has_volume(&source.volume));
		drive.flush().await.unwrap();
		assert_eq!(drive.read_file("/data").await.unwrap(), b"important");
	}

	#[tokio::test]
	async fn volume_with_gc_pending_blocks_cannot_be_forgotten() {
		let (_dir, drive, meta) = pool_fixture(1, &["a", "b"], DriveOptions::default()).await;
		drive.write_file("/data", b"pending").await.unwrap();
		let block = block_meta(&meta, b"pending").await;
		drive.delete_file("/data").await.unwrap();
		assert!(!drive.volume_is_empty(&block.volume).await.unwrap());
		assert!(drive.forget_volume(&block.volume).await.is_err());
		expire_gc_tasks(&meta).await;
		assert_eq!(drive.gc().await.unwrap(), 1);
		assert!(drive.volume_is_empty(&block.volume).await.unwrap());
	}

	#[tokio::test]
	async fn volume_check_rejects_corrupt_metadata_and_unknown_volumes() {
		let (_dir, drive, meta) = pool_fixture(1, &["a", "b"], DriveOptions::default()).await;
		assert!(drive.volume_is_empty("unknown").await.is_err());
		let mut batch = MutationBatch::new();
		batch.put(keys::block_key(&digest_of(b"bad")), b"bad metadata".to_vec());
		meta.apply(batch).await.unwrap();
		assert!(drive.volume_is_empty("a").await.is_err());
		assert!(drive.rebalance_volume("a").await.is_err());
	}

	#[tokio::test]
	async fn rebalance_drops_doomed_replica_when_no_target_volume() {
		let (_dir, drive, meta) = pool_fixture(2, &["a", "b"], DriveOptions::default()).await;
		drive.create_file("/x.bin").await.unwrap();
		drive.write_file("/x.bin", b"two copies").await.unwrap();
		let block = block_meta(&meta, b"two copies").await;
		assert_eq!(block.replicas.len(), 2);
		let drained = block.replicas[0].volume.clone();

		drive.set_volume_draining(&drained, true).await.unwrap();
		let report = drive.rebalance_volume(&drained).await.unwrap();
		assert_eq!(report.failed, 0);
		assert_eq!(report.dropped, 1);
		assert!(drive.volume_is_empty(&drained).await.unwrap());

		let block = block_meta(&meta, b"two copies").await;
		assert_eq!(block.replicas.len(), 1);
		assert!(!block.has_volume(&drained));
		drive.flush().await.unwrap();
		assert_eq!(drive.read_file("/x.bin").await.unwrap(), b"two copies");
	}

	#[tokio::test]
	async fn scrub_repairs_missing_replica() {
		let (_dir, drive, meta) = pool_fixture(2, &["a", "b"], DriveOptions::default()).await;
		drive.create_file("/x.bin").await.unwrap();
		drive.write_file("/x.bin", b"scrub payload").await.unwrap();
		drive.flush().await.unwrap();

		let block = block_meta(&meta, b"scrub payload").await;
		let victim = block.replicas[1].clone();
		drive
			.pool()
			.require(&victim.volume)
			.unwrap()
			.delete(&victim.object_key)
			.await
			.unwrap();
		assert_eq!(drive.list_objects().await.unwrap().len(), 1);

		let report = drive.scrub().await.unwrap();
		assert_eq!(report.corrupt, 0);
		assert!(report.repaired >= 1);
		assert_eq!(drive.list_objects().await.unwrap().len(), 2);
		drive.flush().await.unwrap();
		assert_eq!(drive.read_file("/x.bin").await.unwrap(), b"scrub payload");
	}

	#[tokio::test]
	async fn reconcile_deletes_only_unreferenced_objects() {
		let (_dir, drive, _meta) = pool_fixture(1, &["a"], DriveOptions::default()).await;
		drive.create_file("/x.bin").await.unwrap();
		drive.write_file("/x.bin", b"referenced").await.unwrap();

		let volume = drive.pool().volumes()[0].clone();
		volume
			.put("blocks/a/ff/ff/orphan", b"garbage")
			.await
			.unwrap();

		let deleted = drive.reconcile_orphans().await.unwrap();
		assert_eq!(deleted, 1);
		assert_eq!(drive.list_objects().await.unwrap().len(), 1);
		assert_eq!(drive.read_file("/x.bin").await.unwrap(), b"referenced");
	}

	#[tokio::test]
	async fn encrypted_dedup_does_not_corrupt_existing_block() {
		let options = DriveOptions {
			crypto_key: Some([4u8; 32]),
			..DriveOptions::default()
		};
		let (_dir, drive, meta) = pool_fixture(1, &["a"], options).await;
		drive.create_file("/one.bin").await.unwrap();
		drive.create_file("/two.bin").await.unwrap();
		drive.write_file("/one.bin", b"same content").await.unwrap();
		drive.write_file("/two.bin", b"same content").await.unwrap();

		let block = block_meta(&meta, b"same content").await;
		assert_eq!(block.refcnt, 2);
		// One physical object: the second write must not overwrite the
		// ciphertext with a different nonce.
		assert_eq!(drive.list_objects().await.unwrap().len(), 1);
		drive.flush().await.unwrap();
		assert_eq!(drive.read_file("/one.bin").await.unwrap(), b"same content");
		assert_eq!(drive.read_file("/two.bin").await.unwrap(), b"same content");
	}
}
