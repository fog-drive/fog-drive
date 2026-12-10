use crate::volume::StorageError;
use crate::volume::Volume;
use async_trait::async_trait;
use futures::StreamExt;
use object_store::ObjectStore;
use object_store::ObjectStoreExt;
use object_store::PutPayload;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct S3VolumeOptions {
	pub name: String,
	pub endpoint: String,
	pub bucket: String,
	pub prefix: String,
	pub region: String,
	pub access_key_id: String,
	pub secret_access_key: String,
}

#[derive(Debug)]
pub struct S3Volume {
	name: String,
	prefix: String,
	store: Arc<dyn ObjectStore>,
}

impl S3Volume {
	pub fn new(options: &S3VolumeOptions) -> Result<Self, StorageError> {
		let store = AmazonS3Builder::new()
			.with_bucket_name(options.bucket.clone())
			.with_endpoint(options.endpoint.clone())
			.with_region(options.region.clone())
			.with_access_key_id(options.access_key_id.clone())
			.with_secret_access_key(options.secret_access_key.clone())
			// Qiniu Kodo (and MinIO) require path-style URLs.
			.with_virtual_hosted_style_request(false)
			.build()?;
		Ok(Self {
			name: options.name.clone(),
			prefix: options.prefix.trim_matches('/').to_string(),
			store: Arc::new(store),
		})
	}

	fn path_for(&self, key: &str) -> Path {
		if self.prefix.is_empty() {
			Path::from(key)
		} else {
			Path::from(format!("{}/{}", self.prefix, key))
		}
	}
}

#[async_trait]
impl Volume for S3Volume {
	fn name(&self) -> &str {
		&self.name
	}

	async fn put(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
		let payload = PutPayload::from(data.to_vec());
		self.store.put(&self.path_for(key), payload).await?;
		Ok(())
	}

	async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
		match self.store.get(&self.path_for(key)).await {
			Ok(result) => Ok(Some(result.bytes().await?.to_vec())),
			Err(object_store::Error::NotFound { .. }) => Ok(None),
			Err(error) => Err(error.into()),
		}
	}

	async fn delete(&self, key: &str) -> Result<(), StorageError> {
		match self.store.delete(&self.path_for(key)).await {
			Ok(()) => Ok(()),
			Err(object_store::Error::NotFound { .. }) => Ok(()),
			Err(error) => Err(error.into()),
		}
	}

	async fn list(&self) -> Result<Vec<String>, StorageError> {
		let prefix = if self.prefix.is_empty() {
			None
		} else {
			Some(Path::from(self.prefix.as_str()))
		};
		let prefix_text = prefix.as_ref().map(|path| path.as_ref().to_string());
		let mut stream = self.store.list(prefix.as_ref());
		let mut out = Vec::new();
		while let Some(item) = stream.next().await {
			let meta = item?;
			let location = meta.location.as_ref();
			let relative = match prefix_text.as_deref() {
				Some(text) => location.strip_prefix(text).unwrap_or(location),
				None => location,
			};
			out.push(relative.trim_start_matches('/').to_string());
		}
		Ok(out)
	}
}
