use async_trait::async_trait;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
	#[error("object store: {0}")]
	ObjectStore(#[from] object_store::Error),
	#[error("io: {0}")]
	Io(#[from] std::io::Error),
	#[error("invalid object key: {0}")]
	InvalidKey(String),
	#[error("codec: {0}")]
	Codec(String),
	#[error("pool: {0}")]
	Pool(String),
	#[error("volume not found: {0}")]
	VolumeNotFound(String),
}

/// One bucket/prefix (or local directory) that can hold data blocks.
#[async_trait]
pub trait Volume: Send + Sync + std::fmt::Debug {
	fn name(&self) -> &str;

	async fn put(&self, key: &str, data: &[u8]) -> Result<(), StorageError>;

	async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError>;

	async fn delete(&self, key: &str) -> Result<(), StorageError>;

	/// Used by the reconciler to find orphan objects.
	async fn list(&self) -> Result<Vec<String>, StorageError>;

	/// Bytes currently stored, when the backend can report it cheaply.
	/// `None` means "unknown" and placement falls back to rotation.
	async fn usage(&self) -> Result<Option<u64>, StorageError> {
		Ok(None)
	}
}

pub fn hex(bytes: &[u8]) -> String {
	const DIGITS: &[u8; 16] = b"0123456789abcdef";
	let mut out = String::with_capacity(bytes.len() * 2);
	for byte in bytes {
		out.push(DIGITS[(byte >> 4) as usize] as char);
		out.push(DIGITS[(byte & 0x0f) as usize] as char);
	}
	out
}

/// Content-addressed key: retries are idempotent and prefixes are spread.
pub fn block_object_key(volume: &str, digest: &[u8; 32]) -> String {
	let full = hex(digest);
	format!("blocks/{}/{}/{}/{}", volume, &full[0..2], &full[2..4], full)
}

pub fn digest_of(data: &[u8]) -> [u8; 32] {
	*blake3::hash(data).as_bytes()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn block_key_is_spread_and_deterministic() {
		let digest = [7u8; 32];
		let key = block_object_key("vol-a", &digest);
		assert!(key.starts_with("blocks/vol-a/07/07/"));
		assert_eq!(key, block_object_key("vol-a", &digest));
	}
}
