//! Multi-volume placement.
//!
//! The pool owns every attached volume and answers one question: *which
//! volumes should hold the next block?* Placement is deliberately stateless
//! beyond a rotation cursor so that adding a volume is an online operation —
//! the new volume is simply a candidate for every subsequent write.

use crate::volume::StorageError;
use crate::volume::Volume;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone)]
pub struct PoolOptions {
	/// Copies of every block. 1 means no redundancy.
	pub replicas: usize,
}

impl Default for PoolOptions {
	fn default() -> Self {
		Self { replicas: 1 }
	}
}

/// One volume plus its optional usage report, used by placement.
#[derive(Debug, Clone, serde::Serialize)]
pub struct VolumeStatus {
	pub name: String,
	/// Bytes currently stored, when the backend can report it cheaply.
	pub used_bytes: Option<u64>,
	pub draining: bool,
}

/// A set of data volumes sharing one metadata backend.
#[derive(Debug)]
pub struct StoragePool {
	volumes: Vec<Arc<dyn Volume>>,
	replicas: usize,
	cursor: AtomicU64,
}

impl StoragePool {
	pub fn new(options: PoolOptions, volumes: Vec<Arc<dyn Volume>>) -> Result<Self, StorageError> {
		if volumes.is_empty() {
			return Err(StorageError::Pool("at least one volume is required".to_string()));
		}
		if options.replicas == 0 {
			return Err(StorageError::Pool("replica count must be at least 1".to_string()));
		}
		if options.replicas > volumes.len() {
			return Err(StorageError::Pool(format!(
				"replica count {} exceeds {} configured volume(s)",
				options.replicas, volumes.len()
			)));
		}
		for (index, volume) in volumes.iter().enumerate() {
			if volumes[..index].iter().any(|other| other.name() == volume.name()) {
				return Err(StorageError::Pool(format!(
					"duplicate volume name {:?}",
					volume.name()
				)));
			}
		}
		Ok(Self {
			replicas: options.replicas,
			volumes,
			cursor: AtomicU64::new(0),
		})
	}

	pub fn volumes(&self) -> &[Arc<dyn Volume>] {
		&self.volumes
	}

	pub fn replica_count(&self) -> usize {
		self.replicas
	}

	pub fn get(&self, name: &str) -> Option<Arc<dyn Volume>> {
		self.volumes.iter().find(|volume| volume.name() == name).cloned()
	}

	pub fn require(&self, name: &str) -> Result<Arc<dyn Volume>, StorageError> {
		self.get(name)
			.ok_or_else(|| StorageError::VolumeNotFound(name.to_string()))
	}

	/// Pick distinct volumes for a new block, skipping `exclude` names.
	///
	/// Preference order: volumes with the least known usage first (so a fresh
	/// volume fills up before existing ones), then a rotating fallback for
	/// backends that cannot report usage.
	pub async fn choose(&self, exclude: &[String]) -> Result<Vec<String>, StorageError> {
		let mut candidates: Vec<&Arc<dyn Volume>> = self
			.volumes
			.iter()
			.filter(|volume| !exclude.iter().any(|name| name == volume.name()))
			.collect();
		if candidates.is_empty() {
			return Err(StorageError::Pool("no volume accepts new blocks".to_string()));
		}

		let mut known: Vec<(u64, &Arc<dyn Volume>)> = Vec::new();
		let mut unknown: Vec<&Arc<dyn Volume>> = Vec::new();
		for volume in candidates.drain(..) {
			match volume.usage().await? {
				Some(used) => known.push((used, volume)),
				None => unknown.push(volume),
			}
		}
		known.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.name().cmp(right.1.name())));

		let rotation = self.cursor.fetch_add(1, Ordering::Relaxed) as usize;
		if !unknown.is_empty() {
			let shift = rotation % unknown.len();
			unknown.rotate_left(shift);
		}

		let mut ordered: Vec<String> = known
			.into_iter()
			.map(|(_, volume)| volume.name().to_string())
			.chain(unknown.into_iter().map(|volume| volume.name().to_string()))
			.collect();
		// Take at most one name per replica slot.
		ordered.truncate(self.replicas.min(ordered.len()));
		Ok(ordered)
	}

	pub async fn status(&self) -> Result<Vec<VolumeStatus>, StorageError> {
		let mut out = Vec::with_capacity(self.volumes.len());
		for volume in &self.volumes {
			out.push(VolumeStatus {
				name: volume.name().to_string(),
				used_bytes: volume.usage().await?,
				draining: false,
			});
		}
		Ok(out)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::local::LocalVolume;

	async fn pool(replicas: usize, names: &[&str]) -> (tempfile::TempDir, StoragePool) {
		let dir = tempfile::tempdir().unwrap();
		let mut volumes: Vec<Arc<dyn Volume>> = Vec::new();
		for name in names {
			volumes.push(Arc::new(LocalVolume::new(*name, dir.path().join(name))));
			tokio::fs::create_dir_all(dir.path().join(name)).await.unwrap();
		}
		let pool = StoragePool::new(PoolOptions { replicas }, volumes).unwrap();
		(dir, pool)
	}

	#[tokio::test]
	async fn chooses_distinct_volumes_up_to_replica_count() {
		let (_dir, pool) = pool(2, &["a", "b", "c"]).await;
		let chosen = pool.choose(&[]).await.unwrap();
		assert_eq!(chosen.len(), 2);
		assert_ne!(chosen[0], chosen[1]);
	}

	#[tokio::test]
	async fn exclude_skips_draining_volume() {
		let (_dir, pool) = pool(2, &["a", "b"]).await;
		let chosen = pool.choose(&["a".to_string()]).await.unwrap();
		assert_eq!(chosen, vec!["b".to_string()]);
	}

	#[tokio::test]
	async fn rejects_duplicate_names() {
		let dir = tempfile::tempdir().unwrap();
		let volumes: Vec<Arc<dyn Volume>> = vec![
			Arc::new(LocalVolume::new("x", dir.path().join("1"))),
			Arc::new(LocalVolume::new("x", dir.path().join("2"))),
		];
		assert!(StoragePool::new(PoolOptions::default(), volumes).is_err());
	}

	#[tokio::test]
	async fn empty_pool_is_rejected() {
		assert!(StoragePool::new(PoolOptions::default(), Vec::new()).is_err());
	}

	#[test]
	fn excessive_replica_count_is_rejected() {
		let dir = tempfile::tempdir().unwrap();
		let volume: Arc<dyn Volume> = Arc::new(LocalVolume::new("a", dir.path()));
		assert!(StoragePool::new(PoolOptions { replicas: 2 }, vec![volume]).is_err());
	}
}
