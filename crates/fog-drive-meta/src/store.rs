use crate::keys;
use crate::record::InodeKind;
use crate::record::InodeRecord;
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use serde::Serialize;
use serde::de::DeserializeOwned;
use slatedb::Db;
use slatedb::DbBuilder;
use slatedb::WriteBatch;
use slatedb::WriteHandle;
use std::path::Path;
use std::sync::Arc;

pub const GC_DELAY_MILLIS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct S3Options {
	pub endpoint: String,
	pub bucket: String,
	pub prefix: String,
	pub region: String,
	pub access_key_id: String,
	pub secret_access_key: String,
}

#[derive(Debug)]
pub enum Mutation {
	Put(Vec<u8>, Vec<u8>),
	Delete(Vec<u8>),
}

/// A SlateDB-free batch type so callers never touch the database API directly.
#[derive(Debug, Default)]
pub struct MutationBatch {
	mutations: Vec<Mutation>,
}

impl MutationBatch {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
		self.mutations.push(Mutation::Put(key, value));
	}

	pub fn delete(&mut self, key: Vec<u8>) {
		self.mutations.push(Mutation::Delete(key));
	}

	pub fn is_empty(&self) -> bool {
		self.mutations.is_empty()
	}
}

#[derive(Debug, thiserror::Error)]
pub enum MetaError {
	#[error("slatedb: {0}")]
	SlateDb(#[from] slatedb::Error),
	#[error("object store: {0}")]
	ObjectStore(#[from] object_store::Error),
	#[error("json: {0}")]
	Json(#[from] serde_json::Error),
	#[error("epoch mismatch: expected at least {expected}, found {actual}")]
	EpochMismatch { expected: u64, actual: u64 },
	#[error("corrupt key: {0}")]
	Corrupt(String),
}

/// The only entry point to SlateDB in the whole workspace.
pub struct MetaStore {
	db: Arc<Db>,
	mutations: tokio::sync::Mutex<()>,
}

impl MetaStore {
	pub async fn open_local(root: &Path, prefix: &str) -> Result<Self, MetaError> {
		let store = Arc::new(LocalFileSystem::new_with_prefix(root)?);
		let db = DbBuilder::new(prefix.to_string(), store).build().await?;
		Ok(Self { db: Arc::new(db), mutations: tokio::sync::Mutex::new(()) })
	}

	pub async fn open_s3(options: &S3Options) -> Result<Self, MetaError> {
		let store = Arc::new(
			AmazonS3Builder::new()
				.with_bucket_name(options.bucket.clone())
				.with_endpoint(options.endpoint.clone())
				.with_region(options.region.clone())
				.with_access_key_id(options.access_key_id.clone())
				.with_secret_access_key(options.secret_access_key.clone())
				// Qiniu Kodo (and MinIO) require path-style URLs.
				.with_virtual_hosted_style_request(false)
				.build()?,
		);
		let db = DbBuilder::new(options.prefix.clone(), store).build().await?;
		Ok(Self { db: Arc::new(db), mutations: tokio::sync::Mutex::new(()) })
	}

	/// Serialize multi-step engine mutations sharing this metadata handle.
	pub async fn lock_mutations(&self) -> tokio::sync::MutexGuard<'_, ()> {
		self.mutations.lock().await
	}

	pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, MetaError> {
		Ok(serde_json::to_vec(value)?)
	}

	async fn write_batch(&self, batch: WriteBatch) -> Result<WriteHandle, MetaError> {
		Ok(self.db.write(batch).await?)
	}

	pub async fn apply(&self, batch: MutationBatch) -> Result<WriteHandle, MetaError> {
		let mut raw = WriteBatch::new();
		for mutation in batch.mutations {
			match mutation {
				Mutation::Put(key, value) => raw.put(key, value),
				Mutation::Delete(key) => raw.delete(key),
			}
		}
		self.write_batch(raw).await
	}

	pub async fn flush(&self) -> Result<(), MetaError> {
		Ok(self.db.flush().await?)
	}

	pub async fn get_raw(&self, key: &[u8]) -> Result<Option<Vec<u8>>, MetaError> {
		Ok(self.db.get(key).await?.map(|bytes| bytes.to_vec()))
	}

	pub async fn get_json<T: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>, MetaError> {
		match self.get_raw(key).await? {
			Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
			None => Ok(None),
		}
	}

	pub async fn put_json<T: Serialize>(&self, key: Vec<u8>, value: &T) -> Result<WriteHandle, MetaError> {
		let mut batch = WriteBatch::new();
		batch.put(key, Self::encode(value)?);
		self.write_batch(batch).await
	}

	pub async fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, MetaError> {
		let mut iter = self.db.scan_prefix(prefix, ..).await?;
		let mut out = Vec::new();
		while let Some(kv) = iter.next().await? {
			out.push((kv.key.to_vec(), kv.value.to_vec()));
		}
		Ok(out)
	}

	pub async fn get_u64(&self, key: &[u8]) -> Result<Option<u64>, MetaError> {
		match self.get_raw(key).await? {
			Some(bytes) => {
				let raw: [u8; 8] = bytes
					.try_into()
					.map_err(|_| MetaError::Corrupt(format!("{} is not 8 bytes", String::from_utf8_lossy(key))))?;
				Ok(Some(u64::from_be_bytes(raw)))
			}
			None => Ok(None),
		}
	}

	/// Reserve the next value while the caller serializes multi-step mutations.
	pub async fn next_counter(&self, key: &[u8], floor: u64) -> Result<u64, MetaError> {
		let current = self.get_u64(key).await?.unwrap_or(floor);
		let next = current
			.checked_add(1)
			.ok_or_else(|| MetaError::Corrupt(format!("counter overflow at {}", String::from_utf8_lossy(key))))?;
		let mut batch = WriteBatch::new();
		batch.put(key, next.to_be_bytes());
		self.write_batch(batch).await?;
		Ok(current)
	}

	pub async fn epoch(&self) -> Result<u64, MetaError> {
		Ok(self.get_u64(keys::EPOCH_KEY).await?.unwrap_or(1))
	}

	pub async fn check_epoch(&self, expected: u64) -> Result<u64, MetaError> {
		let actual = self.epoch().await?;
		if expected < actual {
			return Err(MetaError::EpochMismatch { expected, actual });
		}
		Ok(actual)
	}

	pub async fn ensure_initialized(&self) -> Result<(), MetaError> {
		let now = now_millis();
		let root = InodeRecord {
			id: keys::ROOT_INODE,
			kind: InodeKind::Dir,
			parent: keys::ROOT_INODE,
			size: 0,
			mtime: now,
			ctime: now,
		};
		let mut batch = WriteBatch::new();
		let mut dirty = false;

		if self
			.get_json::<InodeRecord>(&keys::inode_key(keys::ROOT_INODE))
			.await?
			.is_none()
		{
			batch.put(keys::inode_key(keys::ROOT_INODE), Self::encode(&root)?);
			dirty = true;
		}
		let counters: [(&[u8], u64); 4] = [
			(keys::EPOCH_KEY, 1),
			(keys::NEXT_INODE_KEY, 2),
			(keys::NEXT_SLICE_KEY, 1),
			(keys::NEXT_SEQ_KEY, 1),
		];
		for (key, floor) in counters {
			if self.get_u64(key).await?.is_none() {
				batch.put(key, floor.to_be_bytes());
				dirty = true;
			}
		}
		if dirty {
			self.write_batch(batch).await?;
			self.flush().await?;
		}
		Ok(())
	}
}

pub fn now_millis() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.as_millis() as u64)
		.unwrap_or(0)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::record::InodeKind;

	#[tokio::test]
	async fn keyspace_survives_reopen() {
		let dir = tempfile::tempdir().unwrap();
		let meta = MetaStore::open_local(dir.path(), "meta").await.unwrap();
		meta.ensure_initialized().await.unwrap();

		let id = meta.next_counter(keys::NEXT_INODE_KEY, 2).await.unwrap();
		assert_eq!(id, 2);
		let record = InodeRecord {
			id,
			kind: InodeKind::File,
			parent: keys::ROOT_INODE,
			size: 7,
			mtime: 1,
			ctime: 1,
		};
		meta.put_json(keys::inode_key(id), &record).await.unwrap();
		meta.flush().await.unwrap();
		drop(meta);

		let reopened = MetaStore::open_local(dir.path(), "meta").await.unwrap();
		let loaded: InodeRecord = reopened.get_json(&keys::inode_key(id)).await.unwrap().unwrap();
		assert_eq!(loaded, record);
		assert_eq!(reopened.next_counter(keys::NEXT_INODE_KEY, 2).await.unwrap(), 3);
	}

	#[tokio::test]
	async fn dentry_prefix_scan() {
		let dir = tempfile::tempdir().unwrap();
		let meta = MetaStore::open_local(dir.path(), "meta").await.unwrap();
		meta.ensure_initialized().await.unwrap();
		let mut batch = WriteBatch::new();
		batch.put(keys::dentry_key(1, "b"), 2u64.to_be_bytes());
		batch.put(keys::dentry_key(1, "a"), 3u64.to_be_bytes());
		batch.put(keys::dentry_key(2, "x"), 4u64.to_be_bytes());
		meta.write_batch(batch).await.unwrap();

		let entries = meta.scan_prefix(&keys::dentry_prefix(1)).await.unwrap();
		assert_eq!(entries.len(), 2);
		assert_eq!(keys::dentry_name(&entries[0].0), Some("a"));
		assert_eq!(keys::dentry_name(&entries[1].0), Some("b"));
	}
}
