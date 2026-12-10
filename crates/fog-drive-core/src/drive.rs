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
use fog_drive_storage::Volume;
use fog_drive_storage::block_object_key;
use fog_drive_storage::digest_of;
use serde::Serialize;
use std::sync::Arc;

const CHUNK_ZERO: u32 = 0;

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

pub struct Drive {
	meta: Arc<MetaStore>,
	volume: Arc<dyn Volume>,
}

impl Drive {
	pub fn new(meta: Arc<MetaStore>, volume: Arc<dyn Volume>) -> Self {
		Self { meta, volume }
	}

	pub async fn init(&self) -> Result<(), CoreError> {
		self.meta.ensure_initialized().await?;
		Ok(())
	}

	/// Wait until all pending metadata writes are durable in object storage.
	pub async fn flush(&self) -> Result<(), CoreError> {
		self.meta.flush().await?;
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

	pub async fn read_file(&self, path: &str) -> Result<Vec<u8>, CoreError> {
		let inode = self
			.inode_at(path)
			.await?
			.ok_or_else(|| CoreError::NotFound(path.to_string()))?;
		let record = self.get_inode(inode).await?;
		if record.kind != InodeKind::File {
			return Err(CoreError::InvalidPath(format!("{} is a directory", path)));
		}
		let chunk: ChunkMap = self
			.meta
			.get_json(&keys::chunk_key(inode, CHUNK_ZERO))
			.await?
			.unwrap_or_default();
		let slice = match chunk.slices.into_iter().max_by_key(|slice| slice.written_at) {
			Some(slice) => slice,
			None => return Ok(Vec::new()),
		};
		let block: BlockMeta = self
			.meta
			.get_json(&keys::block_key(&slice.block_id))
			.await?
			.ok_or_else(|| CoreError::NotFound(format!("block {:?}", slice.block_id)))?;
		let data = self
			.volume
			.get(&block.object_key)
			.await?
			.ok_or_else(|| CoreError::NotFound(format!("object {}", block.object_key)))?;
		if digest_of(&data) != block.checksum {
			return Err(CoreError::ChecksumMismatch(block.object_key));
		}
		Ok(data)
	}

	pub async fn write_file(&self, path: &str, data: &[u8]) -> Result<(), CoreError> {
		self.write_file_at(path, data, CrashPoint::None).await
	}

	/// Crash injection point for the M0 consistency test.
	pub async fn write_file_at(&self, path: &str, data: &[u8], crash: CrashPoint) -> Result<(), CoreError> {
		let inode = match self.inode_at(path).await? {
			Some(inode) => inode,
			None => self.create(path, InodeKind::File).await?,
		};
		let mut record = self.get_inode(inode).await?;
		if record.kind != InodeKind::File {
			return Err(CoreError::InvalidPath(format!("{} is a directory", path)));
		}

		let digest = digest_of(data);
		let object_key = block_object_key(self.volume.name(), &digest);

		// Invariant: object storage first, metadata commit second.
		self.volume.put(&object_key, data).await?;

		if matches!(crash, CrashPoint::AfterDataBeforeMeta) {
			self.meta.flush().await?;
			return Err(CoreError::InjectedCrash);
		}

		let now = now_millis();
		let slice_id = self.meta.next_counter(keys::NEXT_SLICE_KEY, 1).await?;
		let mut batch = MutationBatch::new();

		if let Some(old) = self
			.meta
			.get_json::<ChunkMap>(&keys::chunk_key(inode, CHUNK_ZERO))
			.await?
		{
			let mut old_slice_keys = Vec::new();
			for old_slice in old.slices {
				old_slice_keys.push(old_slice.id);
				if old_slice.block_id != digest {
					self.retire_block(&mut batch, &old_slice.block_id).await?;
				}
			}
			for id in old_slice_keys {
				batch.delete(keys::slice_key(id));
			}
		}

		let slice = SliceRef {
			id: slice_id,
			block_id: digest,
			offset: 0,
			len: data.len() as u64,
			written_at: now,
		};
		let chunk = ChunkMap {
			slices: vec![slice.clone()],
		};
		batch.put(keys::chunk_key(inode, CHUNK_ZERO), MetaStore::encode(&chunk)?);
		let block_refs = vec![BlockRef {
			block_id: digest,
			offset: 0,
			len: data.len() as u64,
		}];
		batch.put(keys::slice_key(slice.id), MetaStore::encode(&block_refs)?);

		let block = BlockMeta {
			object_key: object_key.clone(),
			volume: self.volume.name().to_string(),
			size: data.len() as u64,
			checksum: digest,
			refcnt: 1,
			state: BlockState::Live,
		};
		batch.put(keys::block_key(&digest), MetaStore::encode(&block)?);

		record.size = data.len() as u64;
		record.mtime = now;
		batch.put(keys::inode_key(inode), MetaStore::encode(&record)?);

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
			let chunk_key = keys::chunk_key(inode, CHUNK_ZERO);
			if let Some(chunk) = self.meta.get_json::<ChunkMap>(&chunk_key).await? {
				for slice in chunk.slices {
					batch.delete(keys::slice_key(slice.id));
					self.retire_block(&mut batch, &slice.block_id).await?;
				}
			}
			batch.delete(chunk_key);
		} else if !self.list(path).await?.is_empty() {
			return Err(CoreError::InvalidPath(format!("{} is not empty", path)));
		}
		batch.delete(keys::dentry_key(parent, &name));
		batch.delete(keys::inode_key(inode));
		self.meta.apply(batch).await?;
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

#[cfg(test)]
mod tests {
	use super::*;
	use fog_drive_meta::record::ChunkMap;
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
	async fn crash_before_metadata_leaves_orphan_only() {
		let f = fixture().await;
		f.drive.create_file("/orphan.txt").await.unwrap();
		let result = f
			.drive
			.write_file_at("/orphan.txt", b"payload", CrashPoint::AfterDataBeforeMeta)
			.await;
		assert!(matches!(result, Err(CoreError::InjectedCrash)));

		let inode = f.drive.stat("/orphan.txt").await.unwrap().id;
		let chunk: Option<ChunkMap> = f.meta.get_json(&keys::chunk_key(inode, CHUNK_ZERO)).await.unwrap();
		assert!(chunk.is_none(), "no pointer may reference uncommitted data");
		assert_eq!(f.drive.read_file("/orphan.txt").await.unwrap(), Vec::<u8>::new());

		let digest = digest_of(b"payload");
		let expected = block_object_key("local", &digest);
		assert!(
			f.drive.list_objects().await.unwrap().contains(&expected),
			"the orphan object must remain for the reconciler"
		);
	}
}
