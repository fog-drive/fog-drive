use crate::volume::StorageError;
use crate::volume::Volume;
use async_trait::async_trait;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use tokio::fs;

#[derive(Debug)]
pub struct LocalVolume {
	name: String,
	root: PathBuf,
}

impl LocalVolume {
	pub fn new(name: impl Into<String>, root: impl AsRef<Path>) -> Self {
		Self {
			name: name.into(),
			root: root.as_ref().to_path_buf(),
		}
	}

	fn path_for(&self, key: &str) -> PathBuf {
		self.root.join(key)
	}

	fn temp_path(&self, key: &str) -> PathBuf {
		let nanos = SystemTime::now()
			.duration_since(SystemTime::UNIX_EPOCH)
			.map(|d| d.as_nanos())
			.unwrap_or(0);
		self.root.join(format!("{}.tmp-{}", key, nanos))
	}

	async fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) -> Result<(), StorageError> {
		let mut entries = fs::read_dir(dir).await?;
		while let Some(entry) = entries.next_entry().await? {
			let path = entry.path();
			let metadata = entry.metadata().await?;
			if metadata.is_dir() {
				Box::pin(Self::walk(&path, base, out)).await?;
			} else {
				let relative = path.strip_prefix(base).map_err(|_| {
					StorageError::InvalidKey(format!("{} is outside {}", path.display(), base.display()))
				})?;
				out.push(relative.to_string_lossy().replace('\\', "/"));
			}
		}
		Ok(())
	}
}

#[async_trait]
impl Volume for LocalVolume {
	fn name(&self) -> &str {
		&self.name
	}

	async fn put(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
		let target = self.path_for(key);
		if let Some(parent) = target.parent() {
			fs::create_dir_all(parent).await?;
		}
		let temp = self.temp_path(key);
		fs::write(&temp, data).await?;
		fs::rename(&temp, &target).await?;
		Ok(())
	}

	async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
		match fs::read(self.path_for(key)).await {
			Ok(bytes) => Ok(Some(bytes)),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
			Err(error) => Err(error.into()),
		}
	}

	async fn delete(&self, key: &str) -> Result<(), StorageError> {
		match fs::remove_file(self.path_for(key)).await {
			Ok(()) => Ok(()),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
			Err(error) => Err(error.into()),
		}
	}

	async fn list(&self) -> Result<Vec<String>, StorageError> {
		let mut out = Vec::new();
		match Self::walk(&self.root, &self.root, &mut out).await {
			Ok(()) => Ok(out),
			Err(StorageError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(out),
			Err(error) => Err(error),
		}
	}

	/// Sum the size of every object under the root. Local disks answer this
	/// without a network round trip, so placement can favour emptier volumes.
	async fn usage(&self) -> Result<Option<u64>, StorageError> {
		let mut used = 0u64;
		let mut stack = vec![self.root.clone()];
		while let Some(dir) = stack.pop() {
			let mut entries = match fs::read_dir(&dir).await {
				Ok(entries) => entries,
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
				Err(error) => return Err(error.into()),
			};
			while let Some(entry) = entries.next_entry().await? {
				let metadata = entry.metadata().await?;
				if metadata.is_dir() {
					stack.push(entry.path());
				} else {
					used += metadata.len();
				}
			}
		}
		Ok(Some(used))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn local_volume_crud() {
		let dir = tempfile::tempdir().unwrap();
		let volume = LocalVolume::new("local", dir.path());
		volume.put("blocks/aa/bb/key", b"payload").await.unwrap();
		assert_eq!(volume.get("blocks/aa/bb/key").await.unwrap(), Some(b"payload".to_vec()));
		assert!(volume.list().await.unwrap().contains(&"blocks/aa/bb/key".to_string()));
		volume.delete("blocks/aa/bb/key").await.unwrap();
		assert_eq!(volume.get("blocks/aa/bb/key").await.unwrap(), None);
	}
}
