use fog_drive_core::Drive;
use fog_drive_meta::MetaStore;
use fog_drive_meta::S3Options;
use fog_drive_storage::PoolOptions;
use fog_drive_storage::S3Volume;
use fog_drive_storage::S3VolumeOptions;
use fog_drive_storage::StoragePool;
use fog_drive_storage::Volume;
use std::sync::Arc;

fn env(name: &str) -> String {
	std::env::var(name).unwrap_or_else(|_| panic!("missing env var {}", name))
}

struct S3Fixture {
	endpoint: String,
	bucket: String,
	region: String,
	access_key_id: String,
	secret_access_key: String,
}

impl S3Fixture {
	fn from_env() -> Self {
		Self {
			endpoint: env("FOG_TEST_S3_ENDPOINT"),
			bucket: env("FOG_TEST_S3_BUCKET"),
			region: std::env::var("FOG_TEST_S3_REGION").unwrap_or_else(|_| "cn-south-1".to_string()),
			access_key_id: env("FOG_TEST_S3_ACCESS_KEY"),
			secret_access_key: env("FOG_TEST_S3_SECRET_KEY"),
		}
	}

	fn meta(&self, prefix: &str) -> S3Options {
		S3Options {
			endpoint: self.endpoint.clone(),
			bucket: self.bucket.clone(),
			prefix: prefix.to_string(),
			region: self.region.clone(),
			access_key_id: self.access_key_id.clone(),
			secret_access_key: self.secret_access_key.clone(),
		}
	}

	fn volume(&self, name: &str, prefix: &str) -> Arc<dyn Volume> {
		let options = S3VolumeOptions {
			name: name.to_string(),
			endpoint: self.endpoint.clone(),
			bucket: self.bucket.clone(),
			prefix: prefix.to_string(),
			region: self.region.clone(),
			access_key_id: self.access_key_id.clone(),
			secret_access_key: self.secret_access_key.clone(),
		};
		Arc::new(S3Volume::new(&options).unwrap())
	}
}

/// Requires: FOG_TEST_S3_ENDPOINT, FOG_TEST_S3_BUCKET, FOG_TEST_S3_ACCESS_KEY,
/// FOG_TEST_S3_SECRET_KEY. FOG_TEST_S3_REGION defaults to `cn-south-1` (Qiniu Kodo, 华南-广东).
/// The bucket (Qiniu S3 bucket name) must already exist.
#[tokio::test]
#[ignore = "requires an S3-compatible endpoint and FOG_TEST_S3_* env vars"]
async fn s3_crud_survives_reopen() {
	let fixture = S3Fixture::from_env();
	let run_id = std::process::id();
	let meta_options = fixture.meta(&format!("meta/m0-{}", run_id));
	let volume = fixture.volume("vol-qiniu", &format!("blocks/m0-{}", run_id));

	let meta = Arc::new(MetaStore::open_s3(&meta_options).await.unwrap());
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
	let volume = fixture.volume("vol-qiniu", &format!("blocks/m0-{}", run_id));
	let reopened = Drive::new(meta, volume);
	assert_eq!(reopened.read_file("/m0.txt").await.unwrap(), b"qiniu payload");
	reopened.delete_file("/m0.txt").await.unwrap();
	assert!(reopened.read_file("/m0.txt").await.is_err());
}

/// M2 verification against a real object store: two volumes are two prefixes in
/// the same Qiniu bucket. Exercises replicated placement, replica-aware reads,
/// drain + rebalance, and scrub repair.
#[tokio::test]
#[ignore = "requires an S3-compatible endpoint and FOG_TEST_S3_* env vars"]
async fn s3_multi_volume_replicates_rebalances_and_scrubs() {
	let fixture = S3Fixture::from_env();
	let run_id = std::process::id();
	let meta_options = fixture.meta(&format!("meta/m2-{}", run_id));
	let meta = Arc::new(MetaStore::open_s3(&meta_options).await.unwrap());

	let volume_a = fixture.volume("qiniu-a", &format!("blocks/m2-{}/a", run_id));
	let volume_b = fixture.volume("qiniu-b", &format!("blocks/m2-{}/b", run_id));
	let pool = Arc::new(
		StoragePool::new(PoolOptions { replicas: 2 }, vec![volume_a.clone(), volume_b.clone()])
			.unwrap(),
	);
	let drive = Drive::with_pool(meta.clone(), pool, fog_drive_core::DriveOptions::default());
	drive.init().await.unwrap();

	let payload = vec![0x5au8; 256 * 1024];
	drive.create_file("/m2.bin").await.unwrap();
	drive.write_file("/m2.bin", &payload).await.unwrap();
	drive.flush().await.unwrap();

	// Two replicas, on two volumes, two objects.
	let objects = drive.list_objects().await.unwrap();
	assert_eq!(objects.len(), 2, "expected one object per replica, got {objects:?}");
	let block = drive
		.meta()
		.get_json::<fog_drive_meta::record::BlockMeta>(&fog_drive_meta::keys::block_key(
			&fog_drive_storage::digest_of(&payload),
		))
		.await
		.unwrap()
		.expect("block record");
	assert_eq!(block.replicas.len(), 2);
	assert_ne!(block.replicas[0].volume, block.replicas[1].volume);

	// Draining a volume must not break reads (cache cold, so this hits S3).
	drive.set_volume_draining("qiniu-a", true).await.unwrap();
	assert_eq!(drive.read_file("/m2.bin").await.unwrap().len(), payload.len());

	// Rebalance moves the doomed replica onto the remaining volume.
	let report = drive.rebalance_volume("qiniu-a").await.unwrap();
	assert_eq!(report.failed, 0);
	assert!(drive.volume_is_empty("qiniu-a").await.unwrap());
	assert_eq!(drive.read_file("/m2.bin").await.unwrap().len(), payload.len());

	// Undrain and scrub: replica count should be replenished back to 2.
	drive.set_volume_draining("qiniu-a", false).await.unwrap();
	let before = drive.list_objects().await.unwrap().len();
	let scrub = drive.scrub().await.unwrap();
	assert_eq!(scrub.corrupt, 0, "scrub reported corruption");
	let after = drive.list_objects().await.unwrap().len();
	assert!(
		after >= before,
		"scrub must not delete replicas (before {before}, after {after})"
	);
	assert_eq!(drive.read_file("/m2.bin").await.unwrap(), payload);

	drive.delete_file("/m2.bin").await.unwrap();
	drive.flush().await.unwrap();
}
