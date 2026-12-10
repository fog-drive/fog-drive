use fog_drive_core::Drive;
use fog_drive_meta::MetaStore;
use fog_drive_meta::S3Options;
use fog_drive_storage::S3Volume;
use fog_drive_storage::S3VolumeOptions;
use fog_drive_storage::Volume;
use std::sync::Arc;

fn env(name: &str) -> String {
	std::env::var(name).unwrap_or_else(|_| panic!("missing env var {}", name))
}

/// Requires: FOG_TEST_S3_ENDPOINT, FOG_TEST_S3_BUCKET, FOG_TEST_S3_ACCESS_KEY,
/// FOG_TEST_S3_SECRET_KEY. FOG_TEST_S3_REGION defaults to `cn-south-1` (Qiniu Kodo, 华南-广东).
/// The bucket (Qiniu S3 bucket name) must already exist.
#[tokio::test]
#[ignore = "requires an S3-compatible endpoint and FOG_TEST_S3_* env vars"]
async fn s3_crud_survives_reopen() {
	let endpoint = env("FOG_TEST_S3_ENDPOINT");
	let bucket = env("FOG_TEST_S3_BUCKET");
	let region = std::env::var("FOG_TEST_S3_REGION").unwrap_or_else(|_| "cn-south-1".to_string());
	let access_key_id = env("FOG_TEST_S3_ACCESS_KEY");
	let secret_access_key = env("FOG_TEST_S3_SECRET_KEY");
	let run_id = std::process::id();
	let meta_prefix = format!("meta/m0-{}", run_id);
	let data_prefix = format!("blocks/m0-{}", run_id);

	let meta_options = S3Options {
		endpoint: endpoint.clone(),
		bucket: bucket.clone(),
		prefix: meta_prefix.clone(),
		region: region.clone(),
		access_key_id: access_key_id.clone(),
		secret_access_key: secret_access_key.clone(),
	};
	let volume_options = S3VolumeOptions {
		name: "vol-qiniu".to_string(),
		endpoint: endpoint.clone(),
		bucket: bucket.clone(),
		prefix: data_prefix.clone(),
		region,
		access_key_id,
		secret_access_key,
	};

	let meta = Arc::new(MetaStore::open_s3(&meta_options).await.unwrap());
	let volume: Arc<dyn Volume> = Arc::new(S3Volume::new(&volume_options).unwrap());
	let drive = Drive::new(meta, volume);
	drive.init().await.unwrap();
	drive.create_file("/m0.txt").await.unwrap();
	drive
		.write_file_at("/m0.txt", b"qiniu payload", 0, fog_drive_core::CrashPoint::None)
		.await
		.unwrap();
	assert_eq!(drive.read_file("/m0.txt").await.unwrap(), b"qiniu payload");
	drive.flush().await.unwrap();
	drop(drive);

	let meta = Arc::new(MetaStore::open_s3(&meta_options).await.unwrap());
	let volume: Arc<dyn Volume> = Arc::new(S3Volume::new(&volume_options).unwrap());
	let reopened = Drive::new(meta, volume);
	assert_eq!(reopened.read_file("/m0.txt").await.unwrap(), b"qiniu payload");
	reopened.delete_file("/m0.txt").await.unwrap();
	assert!(reopened.read_file("/m0.txt").await.is_err());
}
