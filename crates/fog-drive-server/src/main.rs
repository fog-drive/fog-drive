mod api;
mod config;

use config::Config;
use config::DataConfig;
use config::MetaConfig;
use fog_drive_core::Drive;
use fog_drive_core::DriveOptions;
use fog_drive_meta::MetaStore;
use fog_drive_meta::S3Options;
use fog_drive_storage::LocalVolume;
use fog_drive_storage::S3Volume;
use fog_drive_storage::S3VolumeOptions;
use fog_drive_storage::Volume;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	let config_path = std::env::args().nth(1).unwrap_or_else(|| "fog-drive.toml".to_string());
	let text = tokio::fs::read_to_string(&config_path).await?;
	let config: Config = toml::from_str(&text)?;

	let meta = match &config.meta {
		MetaConfig::File { path, prefix } => Arc::new(MetaStore::open_local(std::path::Path::new(path), prefix).await?),
		MetaConfig::S3 {
			endpoint,
			bucket,
			prefix,
			region,
			access_key_id,
			secret_access_key,
		} => Arc::new(
			MetaStore::open_s3(&S3Options {
				endpoint: endpoint.clone(),
				bucket: bucket.clone(),
				prefix: prefix.clone(),
				region: region.clone(),
				access_key_id: access_key_id.clone(),
				secret_access_key: secret_access_key.clone(),
			})
			.await?,
		),
	};

	let volume: Arc<dyn Volume> = match &config.data {
		DataConfig::File { name, root } => Arc::new(LocalVolume::new(name.clone(), std::path::Path::new(root))),
		DataConfig::S3 {
			name,
			endpoint,
			bucket,
			prefix,
			region,
			access_key_id,
			secret_access_key,
		} => Arc::new(S3Volume::new(&S3VolumeOptions {
			name: name.clone(),
			endpoint: endpoint.clone(),
			bucket: bucket.clone(),
			prefix: prefix.clone(),
			region: region.clone(),
			access_key_id: access_key_id.clone(),
			secret_access_key: secret_access_key.clone(),
		})?),
	};

	let crypto_key = if config.engine.crypto_key.is_empty() {
		None
	} else {
		Some(
			hex::decode(config.engine.crypto_key.trim())
				.map_err(|_| "crypto_key must be 64 hex chars")?
				.try_into()
				.map_err(|_| "crypto_key must be exactly 32 bytes")?,
		)
	};
	let drive = Arc::new(Drive::with_options(
		meta,
		volume,
		DriveOptions {
			crypto_key,
			zstd_level: config.engine.zstd_level,
			block_cache_capacity: config.engine.block_cache_capacity,
		},
	));
	drive.init().await?;

	let app = api::router(drive);
	let listener = tokio::net::TcpListener::bind(&config.server.listen).await?;
	println!("fog-drive listening on {}", config.server.listen);
	axum::serve(listener, app).await?;
	Ok(())
}
