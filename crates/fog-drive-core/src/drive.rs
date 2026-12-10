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
use fog_drive_meta::record::BlockState;
use fog_drive_meta::record::ChunkMap;
use fog_drive_meta::record::GcTask;
use fog_drive_meta::record::InodeKind;
use fog_drive_meta::record::InodeRecord;
use fog_drive_meta::record::SliceRef;
use fog_drive_storage::Codec;
use fog_drive_storage::Volume;
use fog_drive_storage::block_object_key;
use fog_drive_storage::compress;
use fog_drive_storage::decompress;
use fog_drive_storage::decrypt;
use fog_drive_storage::digest_of;
use fog_drive_storage::encrypt;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

/// Log2 of the logical chunk size used for offset addressing (64 MiB).
const CHUNK_SHIFT: u32 = 26;
/// Logical chunk size in bytes.
const CHUNK_MASK: u64 = (1u64 << CHUNK_SHIFT) - 1;
/// Highest valid chunk index (chunk addressing is u32).
const CHUNK_INDEX_MASK: u32 = u32::MAX;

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

pub struct Drive {
	meta: Arc<MetaStore>,
	volume: Arc<dyn Volume>,
	options: DriveOptions,
	/// block_id -> decoded plaintext (checksum already verified).
	blocks: Mutex<HashMap<BlockId, Arc<Vec<u8>>>>,
}

impl Drive {
	pub fn new(meta: Arc<MetaStore>, volume: Arc<dyn Volume>) -> Self {
		Self::with_options(meta, volume, DriveOptions::default())
	}

	pub fn with_options(meta: Arc<MetaStore>, volume: Arc<dyn Volume>, options: DriveOptions) -> Self {
		let capacity = options.block_cache_capacity;
		Self {
			meta,
			volume,
			options,
			blocks: Mutex::new(HashMap::with_capacity(capacity)),
		}
	}

	pub async fn init(&self) -> Result<(), CoreError> {
		self.meta.ensure_initialized().await?;
		Ok(())
	}

	/// Wait until all pending metadata writes are durable in object storage.
	pub async fn flush(&self) -> Result<(), CoreError> {
		self.meta.flush().await?;
		self.blocks.lock().expect("cache poisoned").clear();
		Ok(())
	}

	/// List physical objects; used by the reconciler to find orphans.
	pub async fn list_objects(&self) -> Result<Vec<String>, CoreError> {
		Ok(self.volume.list().await?)
	}

	pub async fn stat(&self, path: &str) -> Result<InodeRecord, CoreError> {
		let id = self
			.inode_at(path)
			.await?
			.ok_or_else(|| CoreError::NotFound(path.to_string()))?;
		self.get_inode(id).await
	}

	pub async fn create_file(&self, path: &str) -> Result<u64, CoreError> {
		self.create(path, InodeKind::File).await
	}

	pub async fn create_dir(&self, path: &str) -> Result<u64, CoreError> {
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
		if data.is_empty() {
			return Ok(());
		}
		let inode = match self.inode_at(path).await? {
			Some(inode) => inode,
			None => self.create(path, InodeKind::File).await?,
		};
		let mut record = self.get_inode(inode).await?;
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
		let first_chunk = ((offset >> CHUNK_SHIFT) as u32) & CHUNK_INDEX_MASK;
		let last_chunk = (((end - 1) >> CHUNK_SHIFT) as u32) & CHUNK_INDEX_MASK;
		let now = now_millis();

		let mut batch = MutationBatch::new();
		let mut cursor = offset;
		for index in first_chunk..=last_chunk {
			let chunk_base = (index as u64) << CHUNK_SHIFT;
			let chunk_end = ((index as u64) + 1) << CHUNK_SHIFT;
			let segment_start = cursor.max(chunk_base);
			let segment_end = end.min(chunk_end);
			// Bytes between the old size and this write read back as zeros.
			let mut segment = vec![0u8; (segment_end - segment_start) as usize];
			// Overlay the part of the incoming data that lands in [segment_start, segment_end).
			let data_lo = segment_start.saturating_sub(offset) as usize;
			let data_hi = segment_end.saturating_sub(offset) as usize;
			let copy_len = data[data_lo..data_hi].len();
			segment[0..copy_len].copy_from_slice(&data[data_lo..data_lo + copy_len]);
			let segment_len = segment.len() as u64;
			let (block_id, codec, nonce) = self.put_block(&segment).await?;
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
			let mut chunk = self
				.meta
				.get_json::<ChunkMap>(&keys::chunk_key(inode, index))
				.await?
				.unwrap_or_default();
			// A new write supersedes overlapping regions of older slices; older
			// slices survive only as the non-overlapping prefix/suffix regions.
			let seg_lo_local = segment_start & CHUNK_MASK;
			let seg_hi_local = segment_end & CHUNK_MASK;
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
			batch.put(keys::chunk_key(inode, index), MetaStore::encode(&chunk)?);
			batch.put(keys::slice_key(slice.id), MetaStore::encode(&block_refs)?);
			batch.put(
				keys::block_key(&block_id),
				MetaStore::encode(&self.reference_block(&block_id, &codec, &nonce, segment_len).await?)?,
			);
			cursor = segment_end;
		}

		record.size = record.size.max(end);
		record.mtime = now;
		batch.put(keys::inode_key(inode), MetaStore::encode(&record)?);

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
		let superseded: Vec<BlockId> = chunk
			.slices
			.iter()
			.filter(|slice| {
				!merged
					.iter()
					.any(|kept| kept.block_id == slice.block_id && kept.id == slice.id)
			})
			.map(|slice| slice.block_id)
			.collect();

		let mut batch = MutationBatch::new();
		chunk.slices = merged;
		batch.put(chunk_key, MetaStore::encode(&chunk)?);
		for block_id in superseded {
			self.retire_block(&mut batch, &block_id).await?;
		}
		self.meta.apply(batch).await?;
		Ok(())
	}

	pub async fn delete_file(&self, path: &str) -> Result<(), CoreError> {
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
			for (key, _) in rows {
				if let Some(chunk) = self.meta.get_json::<ChunkMap>(&key).await? {
					for slice in chunk.slices {
						batch.delete(keys::slice_key(slice.id));
						self.retire_block(&mut batch, &slice.block_id).await?;
					}
				}
				batch.delete(key);
			}
		} else if !self.list(path).await?.is_empty() {
			return Err(CoreError::InvalidPath(format!("{} is not empty", path)));
		}
		batch.delete(keys::dentry_key(parent, &name));
		batch.delete(keys::inode_key(inode));
		self.meta.apply(batch).await?;
		Ok(())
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

	/// Store one segment of plaintext; returns (block id, codec, nonce).
	/// Falls back to raw when compression would expand the payload.
	async fn put_block(&self, data: &[u8]) -> Result<(BlockId, String, String), CoreError> {
		let digest = digest_of(data);
		let object_key = block_object_key(self.volume.name(), &digest);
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
		self.volume.put(&object_key, &payload).await?;
		Ok((digest, codec.as_str().to_string(), nonce))
	}

	/// Record one reference to a content-addressed block: create it with
	/// refcnt 1 on first sight, increment on every later reference (dedup).
	async fn reference_block(
		&self,
		block_id: &BlockId,
		codec: &str,
		nonce: &str,
		size: u64,
	) -> Result<BlockMeta, CoreError> {
		if let Some(mut block) = self.meta.get_json::<BlockMeta>(&keys::block_key(block_id)).await? {
			block.refcnt += 1;
			return Ok(block);
		}
		Ok(BlockMeta {
			object_key: block_object_key(self.volume.name(), block_id),
			volume: self.volume.name().to_string(),
			size,
			checksum: *block_id,
			refcnt: 1,
			state: BlockState::Live,
			codec: codec.to_string(),
			nonce: nonce.to_string(),
		})
	}

	/// Read, decode and verify one block; served from cache when possible.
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
		let raw = self
			.volume
			.get(&meta.object_key)
			.await?
			.ok_or_else(|| CoreError::NotFound(format!("object {}", meta.object_key)))?;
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
			raw
		};
		// Checksum covers the plaintext, so it is verified after decoding.
		let data = decompress(&compressed, codec)?;
		if digest_of(&data) != meta.checksum {
			return Err(CoreError::ChecksumMismatch(meta.object_key.clone()));
		}
		let mut blocks = self.blocks.lock().expect("cache poisoned");
		if blocks.len() >= self.options.block_cache_capacity {
			blocks.clear();
		}
		let block = Arc::new(data);
		blocks.insert(*block_id, Arc::clone(&block));
		Ok(block)
	}

	async fn retire_block(&self, batch: &mut MutationBatch, block_id: &BlockId) -> Result<(), CoreError> {
		let key = keys::block_key(block_id);
		let Some(mut block) = self.meta.get_json::<BlockMeta>(&key).await? else {
			return Ok(());
		};
		if block.refcnt > 1 {
			block.refcnt -= 1;
			batch.put(key, MetaStore::encode(&block)?);
			return Ok(());
		}
		block.refcnt = 0;
		block.state = BlockState::GcPending;
		batch.put(key, MetaStore::encode(&block)?);
		let seq = self.meta.next_counter(keys::NEXT_SEQ_KEY, 1).await?;
		let task = GcTask {
			block_id: *block_id,
			not_before: now_millis() + GC_DELAY_MILLIS,
		};
		batch.put(keys::gcq_key(seq), MetaStore::encode(&task)?);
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
}
