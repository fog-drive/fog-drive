//! fd CLI — operations on the drive engine.
//!
//! Bootstrap state lives in the super-metadata file (`fd.sm`, TOML): backend
//! addresses, data volumes, and the secrets (encryption key, S3 credentials)
//! needed to reach and decrypt the store. `format` writes it; every other
//! command reads it and never modifies it.

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use fog_drive_core::{Drive, DriveOptions, Entry};
use fog_drive_meta::MetaStore;
use fog_drive_meta::record::BlockMeta;
use fog_drive_meta::record::ChunkMap;
use fog_drive_meta::record::GcTask;
use fog_drive_meta::record::InodeKind;
use fog_drive_storage::Codec;
use fog_drive_storage::LocalVolume;
use fog_drive_storage::PoolOptions;
use fog_drive_storage::S3Volume;
use fog_drive_storage::S3VolumeOptions;
use fog_drive_storage::StoragePool;
use fog_drive_storage::Volume;
use fog_drive_storage::decompress;
use fog_drive_storage::digest_of;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;

#[derive(Parser)]
#[command(
	name = "fd",
	about = "Operations CLI for the fog-drive engine (super-metadata + object storage)",
	arg_required_else_help = true
)]
struct Cli {
	/// Super-metadata file holding backend addresses and secrets.
	#[arg(long, env = "FOG_DRIVE_SUPER_META", global = true, default_value = "fd.sm")]
	super_meta: PathBuf,

	#[command(subcommand)]
	command: Command,
}

/// Resource named by `get` / `delete` / `create` (kubectl style).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "lowercase")]
enum Resource {
	Files,
	File,
	Dir,
}

#[derive(clap::Args)]
struct FormatArgs {
		/// Metadata backend shorthand: `file:<path>` or
		/// `s3:<endpoint>,<bucket>,<prefix>,<region>,<key>,<secret>`.
		/// Prefer the --meta-* flags below; omit both to be prompted interactively.
		#[arg(long)]
		meta: Option<String>,
		/// Metadata backend kind: `file` or `s3` (use with the --meta-* flags).
		#[arg(long)]
		meta_kind: Option<String>,
		/// Metadata directory path (kind: file).
		#[arg(long)]
		meta_path: Option<String>,
		/// Metadata S3 endpoint (kind: s3).
		#[arg(long)]
		meta_endpoint: Option<String>,
		/// Metadata S3 bucket (kind: s3).
		#[arg(long)]
		meta_bucket: Option<String>,
		/// Metadata S3 key prefix (kind: s3).
		#[arg(long)]
		meta_prefix: Option<String>,
		/// Metadata S3 region (kind: s3).
		#[arg(long)]
		meta_region: Option<String>,
		/// Metadata S3 access key id (kind: s3).
		#[arg(long)]
		meta_key: Option<String>,
		/// Metadata S3 secret access key (kind: s3).
		#[arg(long)]
		meta_secret: Option<String>,
		/// Data volume spec (repeatable): `file:<root>`, `file:<name>,<root>`,
		/// or `s3:<name>,<endpoint>,<bucket>,<prefix>,<region>,<key>,<secret>`.
		/// Omit to be prompted for anything not given on the command line.
		#[arg(long)]
		volume: Vec<String>,
		/// zstd compression level; 0 disables compression.
		#[arg(long, default_value_t = 3)]
		zstd_level: i32,
		/// Copies of every block (1 = no redundancy). Each copy lives on a
		/// distinct volume.
		#[arg(long, default_value_t = 1)]
		replicas: usize,
		/// Overwrite an existing super-metadata file.
		#[arg(long)]
		force: bool,
}

#[derive(Subcommand)]
enum Command {
	/// Create a new store by writing its super-metadata.
	Format(FormatArgs),
	/// List files, describe a file, or download a file with --to.
	Get {
		/// Resource: `files` or `file`.
		resource: Resource,
		/// Directory to list; defaults to `/`. Required with `file`.
		path: Option<String>,
		/// Output format: table (default), wide, name, json, yaml.
		#[arg(short, long, default_value = "table")]
		output: String,
		/// Recursively list everything under the directory.
		#[arg(short = 'A', long)]
		all: bool,
		/// Download a file to this local path.
		#[arg(long, requires = "path", conflicts_with_all = ["output", "all"])]
		to: Option<PathBuf>,
	},
	/// Upload a local file or directory into the drive (kubectl apply style).
	Apply {
		/// Local file or directory to upload.
		#[arg(short = 'f', long)]
		file: PathBuf,
		/// Destination path on the drive.
		#[arg(long)]
		dest: String,
		/// Validate the input without writing anything.
		#[arg(long)]
		dry_run: bool,
	},
	/// Remove a file (`file`) or a directory tree (`dir`).
	Delete {
		/// Resource: `file` or `dir`.
		resource: Resource,
		/// Drive path to remove.
		path: String,
	},
	/// Create a directory, metadata configuration, or store.
	Create {
		#[command(subcommand)]
		resource: CreateResource,
	},
	/// Recursively sync a local directory to a drive directory.
	Sync {
		#[arg(help = "local source directory")]
		src: String,
		#[arg(help = "drive destination directory")]
		dst: String,
		/// Remove drive entries that do not exist locally.
		#[arg(long)]
		delete: bool,
	},
	/// List data volumes with usage and draining state.
	Volumes {
		/// Output format: table (default), json, yaml.
		#[arg(short, long, default_value = "table")]
		output: String,
	},
	/// Manage data volumes (add / drain / undrain / remove).
	Volume {
		#[command(subcommand)]
		action: VolumeAction,
	},
	/// Migrate every block off a volume to the remaining volumes.
	Rebalance {
		/// Volume to drain. Run `fd volume drain <name>` first.
		volume: String,
	},
	/// Verify and repair block replicas.
	Scrub,
	/// Physically delete blocks whose GC grace period expired.
	Gc {
		/// Also delete objects that no block record references (crash orphans).
		#[arg(long)]
		orphans: bool,
	},
	/// Verify every referenced block is readable and checksum-valid.
	Fsck,
	/// Show backend and store statistics.
	Status,
}

#[derive(Subcommand)]
enum CreateResource {
	/// Create a directory (parents created as needed).
	Dir { path: String },
	/// Create a metadata configuration without data volumes.
	#[command(after_help = "S3 credentials: FOG_DRIVE_META_ACCESS_KEY and FOG_DRIVE_META_SECRET_ACCESS_KEY.\nEncryption is disabled unless --encrypt is specified; it requires FOG_DRIVE_CRYPTO_KEY.")]
	Metadata {
		/// YAML metadata manifest, instead of backend flags.
		#[arg(short, long, conflicts_with_all = ["kind", "path", "endpoint", "bucket", "prefix", "region", "encrypt"])]
		file: Option<PathBuf>,
		/// Backend kind: file or s3.
		#[arg(long, value_parser = ["file", "s3"])]
		kind: Option<String>,
		/// Local metadata directory.
		#[arg(long, requires = "kind")]
		path: Option<String>,
		/// S3 endpoint.
		#[arg(long, requires = "kind")]
		endpoint: Option<String>,
		/// S3 bucket.
		#[arg(long, requires = "kind")]
		bucket: Option<String>,
		/// S3 key prefix.
		#[arg(long, requires = "kind")]
		prefix: Option<String>,
		/// S3 region.
		#[arg(long, requires = "kind")]
		region: Option<String>,
		/// Enable encryption using FOG_DRIVE_CRYPTO_KEY.
		#[arg(long)]
		encrypt: bool,
	},
	/// Create a store using flags or a YAML manifest.
	Store {
		/// YAML manifest; cannot be combined with configuration flags.
		#[arg(short, long, conflicts_with_all = ["meta", "meta_kind", "meta_path", "meta_endpoint", "meta_bucket", "meta_prefix", "meta_region", "meta_key", "meta_secret", "volume", "zstd_level", "replicas"])]
		file: Option<PathBuf>,
		#[command(flatten)]
		options: FormatArgs,
	},
}

#[derive(Subcommand)]
enum VolumeAction {
	/// Add a data volume to the super-metadata and register it online.
	Add {
		/// Volume spec: `file:<root>`, `file:<name>,<root>`, or
		/// `s3:<name>,<endpoint>,<bucket>,<prefix>,<region>,<key>,<secret>`.
		spec: String,
	},
	/// Stop placing new blocks on a volume (existing blocks stay readable).
	Drain { name: String },
	/// Allow the volume to receive new blocks again.
	Undrain { name: String },
	/// Remove a volume from the super-metadata; refuses unless it is empty.
	Remove { name: String },
}

// --- super-metadata file -----------------------------------------------------

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct SuperMeta {
	schema_version: u32,
	store_id: String,
	created_at: u64,
	meta: Backend,
	#[serde(default)]
	volumes: Vec<Backend>,
	engine: Engine,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StoreManifest {
	api_version: String,
	kind: String,
	spec: StoreSpec,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StoreSpec {
	meta: ManifestBackend,
	volumes: Vec<ManifestBackend>,
	#[serde(default = "default_zstd")]
	zstd_level: i32,
	#[serde(default = "default_replicas")]
	replicas: usize,
	#[serde(default)]
	encryption: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MetadataManifest {
	api_version: String,
	kind: String,
	spec: MetadataSpec,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataSpec {
	backend: ManifestBackend,
	#[serde(default)]
	encryption: bool,
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum ManifestBackend {
	File {
		#[serde(default)]
		name: String,
		path: String,
	},
	S3 {
		#[serde(default)]
		name: String,
		endpoint: String,
		bucket: String,
		#[serde(default)]
		prefix: String,
		region: String,
		access_key_id: String,
		secret_access_key: String,
	},
}

impl From<ManifestBackend> for Backend {
	fn from(backend: ManifestBackend) -> Self {
		match backend {
			ManifestBackend::File { name, path } => Self::File { name, path },
			ManifestBackend::S3 { name, endpoint, bucket, prefix, region, access_key_id, secret_access_key } =>
				Self::S3 { name, endpoint, bucket, prefix, region, access_key_id, secret_access_key },
		}
	}
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Backend {
	File {
		#[serde(default)]
		name: String,
		path: String,
	},
	S3 {
		#[serde(default)]
		name: String,
		endpoint: String,
		bucket: String,
		prefix: String,
		region: String,
		access_key_id: String,
		secret_access_key: String,
	},
}

impl Backend {
	fn parse(spec: &str) -> Result<Self> {
		let (kind, rest) = spec.split_once(':').ok_or_else(|| {
			anyhow!(
				"backend spec must be file:<path> or s3:<endpoint>,<bucket>,<prefix>,<region>,<key>,<secret> (got {spec:?})"
			)
		})?;
		match kind {
			// Windows drive letters contain ':', so only split the first one.
			"file" => Ok(Backend::File {
				name: String::new(),
				path: rest.to_string(),
			}),
			"s3" => {
				let fields: Vec<&str> = rest.split(',').collect();
				if fields.len() != 6 {
					return Err(anyhow!(
						"s3 spec needs endpoint,bucket,prefix,region,key,secret (got {spec:?})"
					));
				}
				Ok(Backend::S3 {
					name: fields[1].to_string(),
					endpoint: fields[0].to_string(),
					bucket: fields[1].to_string(),
					prefix: fields[2].to_string(),
					region: fields[3].to_string(),
					access_key_id: fields[4].to_string(),
					secret_access_key: fields[5].to_string(),
				})
			}
			_ => Err(anyhow!("unknown backend kind {kind:?} in {spec:?}")),
		}
	}

	/// Data volume: `file:<root>`, `file:<name>,<root>`,
	/// or `s3:<name>,<endpoint>,<bucket>,<prefix>,<region>,<key>,<secret>`.
	fn parse_volume(spec: &str) -> Result<(String, Self)> {
		let (kind, rest) = spec.split_once(':').ok_or_else(|| {
			anyhow!("volume spec must be file:<root> / file:<name>,<root> or s3:<name>,<endpoint>,... (got {spec:?})")
		})?;
		match kind {
			"file" => {
				// `file:<root>` is the common case (name defaults to "default");
				// `file:<name>,<root>` keeps an explicit name.
				let (name, root) = match rest.split_once(',') {
					Some((name, root)) => (name.to_string(), root.to_string()),
					None => ("default".to_string(), rest.to_string()),
				};
				Ok((name.clone(), Backend::File { name, path: root }))
			}
			"s3" => {
				let fields: Vec<&str> = rest.split(',').collect();
				if fields.len() != 7 {
					return Err(anyhow!(
						"s3 volume spec needs name,endpoint,bucket,prefix,region,key,secret (got {spec:?})"
					));
				}
				Ok((
					fields[0].to_string(),
					Backend::S3 {
						name: fields[0].to_string(),
						endpoint: fields[1].to_string(),
						bucket: fields[2].to_string(),
						prefix: fields[3].to_string(),
						region: fields[4].to_string(),
						access_key_id: fields[5].to_string(),
						secret_access_key: fields[6].to_string(),
					},
				))
			}
			_ => Err(anyhow!("unknown volume kind {kind:?} in {spec:?}")),
		}
	}

	fn name(&self) -> String {
		match self {
			Backend::File { name, .. } | Backend::S3 { name, .. } => name.clone(),
		}
	}
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Engine {
	#[serde(default)]
	crypto_key: String,
	#[serde(default = "default_zstd")]
	zstd_level: i32,
	#[serde(default = "default_cache")]
	block_cache_capacity: usize,
	#[serde(default = "default_replicas")]
	replicas: usize,
}

fn default_zstd() -> i32 {
	3
}

fn default_cache() -> usize {
	256
}

fn default_replicas() -> usize {
	1
}

impl SuperMeta {
	async fn write(&self, path: &Path) -> Result<()> {
		// Atomic: a crash must never leave a half-written super-metadata file,
		// which would be worse than none at all.
		let text = toml::to_string(self).context("serializing super-metadata")?;
		let dir = path
			.parent()
			.ok_or_else(|| anyhow!("super-metadata path has no parent"))?
			.to_path_buf();
		let temp = dir.join(format!(".fd.sm.tmp.{}", std::process::id()));
		std::fs::write(&temp, text).map_err(|error| anyhow!("writing super-metadata: {error}"))?;
		std::fs::rename(&temp, path).map_err(|error| anyhow!("renaming super-metadata into place: {error}"))?;
		Ok(())
	}
}

// --- CLI plumbing -----------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
	match run().await {
		Ok(()) => Ok(()),
		Err(error) => {
			eprintln!("fog-drive: {error}");
			std::process::exit(1);
		}
	}
}

async fn run() -> Result<()> {
	let cli = Cli::parse();
	match &cli.command {
		Command::Format(options) | Command::Create {
			resource: CreateResource::Store { file: None, options },
		} => {
			format_store(
				&cli.super_meta,
				options.meta.as_deref(),
				options.meta_kind.as_deref(),
				options.meta_path.as_deref(),
				options.meta_endpoint.as_deref(),
				options.meta_bucket.as_deref(),
				options.meta_prefix.as_deref(),
				options.meta_region.as_deref(),
				options.meta_key.as_deref(),
				options.meta_secret.as_deref(),
				&options.volume,
				options.zstd_level,
				options.replicas,
				options.force,
			)
			.await?;
		}
		Command::Create { resource: CreateResource::Store { file: Some(file), options } } => {
			create_store_from_manifest(&cli.super_meta, file, options.force).await?;
		}
		Command::Create { resource: CreateResource::Metadata { file, kind, path, endpoint, bucket, prefix, region, encrypt } } => {
			let (backend, encryption) = if let Some(file) = file {
				let text = std::fs::read_to_string(file)
					.with_context(|| format!("reading metadata manifest {}", file.display()))?;
				let manifest: MetadataManifest = serde_yaml::from_str(&text).context("parsing metadata manifest")?;
				if manifest.api_version != "fog-drive.io/v1alpha1" || manifest.kind != "Metadata" {
					return Err(anyhow!("metadata manifest requires apiVersion: fog-drive.io/v1alpha1 and kind: Metadata"));
				}
				(manifest.spec.backend.into(), manifest.spec.encryption)
			} else if let Some(kind) = kind {
				if kind == "file" && [endpoint, bucket, prefix, region].iter().any(|value| value.is_some()) {
					return Err(anyhow!("S3 flags cannot be used with --kind file"));
				}
				if kind == "s3" && path.is_some() {
					return Err(anyhow!("--path cannot be used with --kind s3"));
				}
				let (key, secret) = if kind == "s3" {
					(
						Some(std::env::var("FOG_DRIVE_META_ACCESS_KEY").context("S3 requires FOG_DRIVE_META_ACCESS_KEY")?),
						Some(std::env::var("FOG_DRIVE_META_SECRET_ACCESS_KEY").context("S3 requires FOG_DRIVE_META_SECRET_ACCESS_KEY")?),
					)
				} else {
					(None, None)
				};
				(build_meta_backend(kind, path.as_deref(), endpoint.as_deref(), bucket.as_deref(), prefix.as_deref(), region.as_deref(), key.as_deref(), secret.as_deref())?, *encrypt)
			} else {
				(prompt_meta().await?, *encrypt)
			};
			create_metadata(&cli.super_meta, backend, encryption).await?;
		}
		_ => {
			let sm = read_super_meta(&cli.super_meta)?;
			if let Command::Volume { action: VolumeAction::Add { spec } } = &cli.command {
				add_volume(&cli.super_meta, &sm, spec).await?;
				return Ok(());
			}
			if sm.volumes.is_empty() {
				return Err(anyhow!("no data volumes configured; add one with `fd volume add <spec>`"));
			}
			let (drive, meta, pool) = open_store(&sm).await?;
			execute(&cli.command, &cli.super_meta, &sm, &drive, &meta, &pool).await?;
		}
	}
	Ok(())
}

async fn create_metadata(store: &Path, meta: Backend, encryption: bool) -> Result<()> {
	if store.exists() {
		return Err(anyhow!("{} already exists; refusing to overwrite the super-metadata", store.display()));
	}
	validate_backend(&meta, false)?;
	let crypto_key = encryption_key(encryption)?;
	let sm = SuperMeta {
		schema_version: 1,
		store_id: format!("{:032x}", fog_drive_meta::now_millis()),
		created_at: fog_drive_meta::now_millis(),
		meta,
		volumes: Vec::new(),
		engine: Engine {
			crypto_key,
			zstd_level: default_zstd(),
			block_cache_capacity: default_cache(),
			replicas: default_replicas(),
		},
	};
	sm.write(store).await?;
	println!("metadata created: {}; add a data volume with `fd volume add <spec>`", store.display());
	Ok(())
}

fn encryption_key(encryption: bool) -> Result<String> {
	if !encryption {
		return Ok(String::new());
	}
	let key = std::env::var("FOG_DRIVE_CRYPTO_KEY").context("encryption requires FOG_DRIVE_CRYPTO_KEY")?;
	if key.trim().is_empty() {
		return Err(anyhow!("FOG_DRIVE_CRYPTO_KEY must not be empty"));
	}
	Ok(key)
}

async fn format_store(
	store: &Path,
	meta_spec: Option<&str>,
	meta_kind: Option<&str>,
	meta_path: Option<&str>,
	meta_endpoint: Option<&str>,
	meta_bucket: Option<&str>,
	meta_prefix: Option<&str>,
	meta_region: Option<&str>,
	meta_key: Option<&str>,
	meta_secret: Option<&str>,
	volume_specs: &[String],
	zstd_level: i32,
	replicas: usize,
	force: bool,
) -> Result<()> {
	if store.exists() && !force {
		return Err(anyhow!(
			"{} already exists; refusing to overwrite the super-metadata (pass --force to override)",
			store.display()
		));
	}

	// CLI values first; prompt interactively for anything not supplied on
	// the command line, so partial input is always valid.
	let mut volumes: Vec<Backend> = Vec::new();
	for spec in volume_specs {
		let (_, backend) = Backend::parse_volume(spec)?;
		volumes.push(backend);
	}
	let meta = match meta_spec {
		Some(spec) => Backend::parse(spec)?,
		None if meta_kind.is_some()
			|| meta_path.is_some()
			|| meta_endpoint.is_some()
			|| meta_bucket.is_some()
			|| meta_prefix.is_some()
			|| meta_region.is_some()
			|| meta_key.is_some()
			|| meta_secret.is_some() =>
		{
			build_meta_backend(
				meta_kind.unwrap_or("file"),
				meta_path,
				meta_endpoint,
				meta_bucket,
				meta_prefix,
				meta_region,
				meta_key,
				meta_secret,
			)?
		}
		None => prompt_meta().await?,
	};
	if volumes.is_empty() {
		volumes = prompt_volumes().await?;
	}
	if replicas == 0 {
		return Err(anyhow!("--replicas must be at least 1"));
	}
	if replicas > volumes.len() {
		return Err(anyhow!(
			"--replicas {} exceeds the {} configured volume(s)",
			replicas,
			volumes.len()
		));
	}

	// Passphrase: env var for scripts, otherwise prompted with masked input
	// so it never lands in shell history or the process list.
	let crypto_key = match std::env::var("FOG_DRIVE_CRYPTO_KEY") {
		Ok(key) if !key.is_empty() => key,
		_ => {
			if inquire::Confirm::new("Enable encryption?")
				.with_default(false)
				.prompt()?
			{
				let key = inquire::Password::new("Encryption passphrase").prompt()?;
				if key.trim().is_empty() {
					return Err(anyhow!("encryption passphrase must not be empty"));
				}
				key
			} else {
				String::new()
			}
		}
	};

	let sm = SuperMeta {
		schema_version: 1,
		store_id: format!("{:032x}", fog_drive_meta::now_millis()),
		created_at: fog_drive_meta::now_millis(),
		meta,
		volumes,
		engine: Engine {
			crypto_key,
			zstd_level,
			block_cache_capacity: default_cache(),
			replicas,
		},
	};
	sm.write(store).await?;
	println!("store formatted: {}", store.display());
	Ok(())
}

async fn create_store_from_manifest(store: &Path, path: &Path, force: bool) -> Result<()> {
	if store.exists() && !force {
		return Err(anyhow!("{} already exists; pass --force to override", store.display()));
	}
	let text = std::fs::read_to_string(path)
		.with_context(|| format!("reading store manifest {}", path.display()))?;
	let manifest: StoreManifest = serde_yaml::from_str(&text).context("parsing store manifest")?;
	if manifest.api_version != "fog-drive.io/v1alpha1" || manifest.kind != "Store" {
		return Err(anyhow!("store manifest requires apiVersion: fog-drive.io/v1alpha1 and kind: Store"));
	}
	let meta: Backend = manifest.spec.meta.into();
	validate_backend(&meta, false)?;
	let volumes: Vec<Backend> = manifest.spec.volumes.into_iter().map(Into::into).collect();
	let mut names = std::collections::HashSet::new();
	for volume in &volumes {
		validate_backend(volume, true)?;
		if !names.insert(volume.name()) {
			return Err(anyhow!("duplicate volume name {:?}", volume.name()));
		}
	}
	if manifest.spec.replicas == 0 || manifest.spec.replicas > volumes.len() {
		return Err(anyhow!("replicas must be between 1 and the number of volumes"));
	}
	let crypto_key = encryption_key(manifest.spec.encryption)?;
	let sm = SuperMeta {
		schema_version: 1,
		store_id: format!("{:032x}", fog_drive_meta::now_millis()),
		created_at: fog_drive_meta::now_millis(),
		meta,
		volumes,
		engine: Engine {
			crypto_key,
			zstd_level: manifest.spec.zstd_level,
			block_cache_capacity: default_cache(),
			replicas: manifest.spec.replicas,
		},
	};
	sm.write(store).await?;
	println!("store created: {}", store.display());
	Ok(())
}

fn validate_backend(backend: &Backend, volume: bool) -> Result<()> {
	if volume && backend.name().trim().is_empty() {
		return Err(anyhow!("each volume requires a non-empty name"));
	}
	match backend {
		Backend::File { path, .. } if path.trim().is_empty() => Err(anyhow!("file backend path must not be empty")),
		Backend::S3 { endpoint, bucket, region, access_key_id, secret_access_key, .. }
			if [endpoint, bucket, region, access_key_id, secret_access_key].iter().any(|value| value.trim().is_empty()) =>
			Err(anyhow!("S3 endpoint, bucket, region and credentials must not be empty")),
		_ => Ok(()),
	}
}

/// Assemble the metadata backend from the --meta-* flags (kubectl style:
/// named flags instead of one comma-separated spec).
fn build_meta_backend(
	kind: &str,
	path: Option<&str>,
	endpoint: Option<&str>,
	bucket: Option<&str>,
	prefix: Option<&str>,
	region: Option<&str>,
	key: Option<&str>,
	secret: Option<&str>,
) -> Result<Backend> {
	match kind {
		"file" => {
			let path = path.ok_or_else(|| anyhow!("metadata path is required for kind `file`"))?;
			Ok(Backend::File {
				name: String::new(),
				path: path.to_string(),
			})
		}
		"s3" => {
			let endpoint =
				endpoint.ok_or_else(|| anyhow!("metadata endpoint is required for kind `s3`"))?;
			let bucket = bucket.ok_or_else(|| anyhow!("metadata bucket is required for kind `s3`"))?;
			let prefix = prefix.unwrap_or_default();
			let region = region.unwrap_or_default();
			let key = key.ok_or_else(|| anyhow!("metadata access key is required for kind `s3`"))?;
			let secret =
				secret.ok_or_else(|| anyhow!("metadata secret key is required for kind `s3`"))?;
			Ok(Backend::S3 {
				name: bucket.to_string(),
				endpoint: endpoint.to_string(),
				bucket: bucket.to_string(),
				prefix: prefix.to_string(),
				region: region.to_string(),
				access_key_id: key.to_string(),
				secret_access_key: secret.to_string(),
			})
		}
		_ => Err(anyhow!("unknown metadata backend kind {kind:?}; expected file or s3")),
	}
}

/// Prompt for the metadata backend interactively.
async fn prompt_meta() -> Result<Backend> {
	let kind = inquire::Select::new("Metadata backend kind:", vec!["file", "s3"]).prompt()?;
	match kind {
		"file" => {
			let path = inquire::Text::new("Metadata directory path").prompt()?;
			Ok(Backend::File {
				name: String::new(),
				path,
			})
		}
		_ => {
			let (endpoint, bucket, prefix, region, key, secret) = prompt_s3_fields("Metadata")?;
			Ok(Backend::S3 {
				name: bucket.clone(),
				endpoint,
				bucket,
				prefix,
				region,
				access_key_id: key,
				secret_access_key: secret,
			})
		}
	}
}

/// Prompt for one or more data volumes interactively.
async fn prompt_volumes() -> Result<Vec<Backend>> {
	let mut volumes = Vec::new();
	loop {
		let name = inquire::Text::new("Data volume name").prompt()?;
		let vkind = inquire::Select::new("Volume kind:", vec!["file", "s3"]).prompt()?;
		let backend = match vkind {
			"file" => {
				let root = inquire::Text::new("Volume root directory").prompt()?;
				Backend::File {
					name: name.clone(),
					path: root,
				}
			}
			_ => {
				let name = name.clone();
				let (endpoint, bucket, prefix, region, key, secret) = prompt_s3_fields(&format!("Volume {name}"))?;
				Backend::S3 {
					name,
					endpoint,
					bucket,
					prefix,
					region,
					access_key_id: key,
					secret_access_key: secret,
				}
			}
		};
		println!("volume added: {name}");
		volumes.push(backend);
		if !inquire::Confirm::new("Add another volume?")
			.with_default(false)
			.prompt()?
		{
			break;
		}
	}
	Ok(volumes)
}

fn prompt_s3_fields(label: &str) -> Result<(String, String, String, String, String, String)> {
	let endpoint = inquire::Text::new(&format!("{label} S3 endpoint (e.g. s3.cn-south-1.qiniucs.com)")).prompt()?;
	let bucket = inquire::Text::new(&format!("{label} S3 bucket / space name")).prompt()?;
	let prefix = inquire::Text::new(&format!("{label} key prefix")).prompt()?;
	let region = inquire::Text::new(&format!("{label} region")).prompt()?;
	let key = inquire::Password::new(&format!("{label} access key id")).prompt()?;
	let secret = inquire::Password::new(&format!("{label} secret access key")).prompt()?;
	Ok((endpoint, bucket, prefix, region, key, secret))
}

fn read_super_meta(path: &Path) -> Result<SuperMeta> {
	let text = std::fs::read_to_string(path)
		.with_context(|| format!("reading super-metadata {}: is the store formatted?", path.display()))?;
	let sm: SuperMeta = toml::from_str(&text).context("parsing super-metadata")?;
	if sm.schema_version > 1 {
		return Err(anyhow!(
			"super-metadata schema_version {} is newer than this CLI supports",
			sm.schema_version
		));
	}
	Ok(sm)
}

fn s3_options(b: &Backend) -> fog_drive_meta::S3Options {
	match b {
		Backend::S3 {
			endpoint,
			bucket,
			prefix,
			region,
			access_key_id,
			secret_access_key,
			..
		} => fog_drive_meta::S3Options {
			endpoint: endpoint.clone(),
			bucket: bucket.clone(),
			prefix: prefix.clone(),
			region: region.clone(),
			access_key_id: access_key_id.clone(),
			secret_access_key: secret_access_key.clone(),
		},
		_ => unreachable!("s3 options only built for s3 backends"),
	}
}

fn s3_volume_options(b: &Backend) -> Result<S3VolumeOptions> {
	match b {
		Backend::S3 {
			endpoint,
			bucket,
			prefix,
			region,
			access_key_id,
			secret_access_key,
			..
		} => Ok(S3VolumeOptions {
			name: b.name(),
			endpoint: endpoint.clone(),
			bucket: bucket.clone(),
			prefix: prefix.clone(),
			region: region.clone(),
			access_key_id: access_key_id.clone(),
			secret_access_key: secret_access_key.clone(),
		}),
		_ => Err(anyhow!("not an s3 volume")),
	}
}

fn build_volume(backend: &Backend) -> Result<Arc<dyn Volume>> {
	match backend {
		Backend::File { path, .. } => {
			Ok(Arc::new(LocalVolume::new(backend.name(), Path::new(path))))
		}
		Backend::S3 { .. } => Ok(Arc::new(S3Volume::new(&s3_volume_options(backend)?)?)),
	}
}

async fn open_store(sm: &SuperMeta) -> Result<(Arc<Drive>, Arc<MetaStore>, Arc<StoragePool>)> {
	// Backends require existing roots; create them on first use.
	if let Backend::File { path, .. } = &sm.meta {
		tokio::fs::create_dir_all(path).await?;
	}
	for volume in &sm.volumes {
		if let Backend::File { path, .. } = volume {
			tokio::fs::create_dir_all(path).await?;
		}
	}

	let meta: Arc<MetaStore> = match &sm.meta {
		Backend::File { path, .. } => Arc::new(MetaStore::open_local(Path::new(path), "").await?),
		Backend::S3 { .. } => Arc::new(MetaStore::open_s3(&s3_options(&sm.meta)).await?),
	};

	if sm.volumes.is_empty() {
		return Err(anyhow!("super-metadata lists no volumes"));
	}
	let mut volumes: Vec<Arc<dyn Volume>> = Vec::with_capacity(sm.volumes.len());
	for backend in &sm.volumes {
		volumes.push(build_volume(backend)?);
	}
	let pool = Arc::new(StoragePool::new(
		PoolOptions {
			replicas: sm.engine.replicas,
		},
		volumes,
	)?);

	let crypto_key = if sm.engine.crypto_key.is_empty() {
		None
	} else {
		Some(parse_key(&sm.engine.crypto_key)?)
	};
	let drive = Arc::new(Drive::with_pool(
		meta.clone(),
		pool.clone(),
		DriveOptions {
			crypto_key,
			zstd_level: sm.engine.zstd_level,
			block_cache_capacity: sm.engine.block_cache_capacity,
		},
	));
	drive.init().await?;
	Ok((drive, meta, pool))
}

fn parse_key(passphrase: &str) -> Result<[u8; 32]> {
	// The super-metadata stores the passphrase verbatim; the engine key is
	// derived with BLAKE3 so any passphrase works.
	Ok(digest_of(passphrase.as_bytes()))
}

async fn execute(
	command: &Command,
	store: &Path,
	sm: &SuperMeta,
	drive: &Arc<Drive>,
	meta: &Arc<MetaStore>,
	pool: &Arc<StoragePool>,
) -> Result<()> {
	use Command::*;
	let result = match command {
		Format(..) => Err(anyhow!("internal: format handled before store open")),
		Get { resource, path, output, all, to } => match resource {
			Resource::Files => {
				if to.is_some() {
					return Err(anyhow!("--to requires `get file`"));
				}
				get_files(drive, path.as_deref().unwrap_or("/"), *all, output).await
			}
			Resource::File => {
				let path = path.as_deref().ok_or_else(|| anyhow!("fd get file requires a path"))?;
				match to {
					Some(local) => download(drive, path, local).await,
					None => describe_file(drive, path, output).await,
				}
			}
			Resource::Dir => return Err(anyhow!("fd get takes `files` or `file`, not `dir`")),
		},
		Apply { file, dest, dry_run } => apply(drive, file, dest, *dry_run).await,
		Delete { resource, path } => match resource {
			Resource::File => {
				drive.delete_file(path).await?;
				println!("file deleted: {path}");
				Ok(())
			}
			Resource::Dir => {
				remove_tree(drive, path).await?;
				Ok(())
			}
			Resource::Files => Err(anyhow!("fd delete takes `file` or `dir`, not `files`")),
		},
		Create { resource: CreateResource::Dir { path } } => mkdir_p(drive, path).await,
		Create { resource: CreateResource::Store { .. } } => Err(anyhow!("internal: store creation handled before store open")),
		Create { resource: CreateResource::Metadata { .. } } => Err(anyhow!("internal: metadata creation handled before store open")),
		Sync { src, dst, delete } => sync_dir(drive, src, dst, *delete).await,
		Volumes { output } => list_volumes(drive, output).await,
		Volume { action } => volume_action(action, store, sm, drive).await,
		Rebalance { volume } => rebalance(drive, volume).await,
		Scrub => {
			let report = drive.scrub().await?;
			println!(
				"scrub: {} block(s), {} replica(s), {} repaired, {} corrupt",
				report.blocks, report.replicas, report.repaired, report.corrupt
			);
			if report.corrupt > 0 {
				anyhow::bail!("scrub found {} block(s) with no readable replica", report.corrupt);
			}
			Ok(())
		}
		Gc { orphans } => run_gc(*orphans, drive).await,
		Fsck => fsck(meta, pool, sm).await,
		Status => print_status(drive, meta, pool).await,
	};
	// The CLI process exits right after the command; flush the metadata WAL
	// so written batches are durable before we leave.
	drive.flush().await?;
	result
}

async fn list_volumes(drive: &Arc<Drive>, output: &str) -> Result<()> {
	let status = drive.volume_status().await?;
	match output {
		"json" => println!("{}", serde_json::to_string_pretty(&status)?),
		"yaml" => println!("{}", serde_yaml::to_string(&status)?),
		_ => {
			let rows: Vec<Vec<String>> = status
				.iter()
				.map(|volume| {
					vec![
						volume.name.clone(),
						volume
							.used_bytes
							.map(|used| used.to_string())
							.unwrap_or_else(|| "-".to_string()),
						if volume.draining { "draining" } else { "active" }.to_string(),
					]
				})
				.collect();
			print_table(&[("NAME", false), ("USED", true), ("STATE", false)], &rows);
		}
	}
	Ok(())
}

async fn volume_action(
	action: &VolumeAction,
	store: &Path,
	sm: &SuperMeta,
	drive: &Arc<Drive>,
) -> Result<()> {
	match action {
		VolumeAction::Add { spec } => add_volume(store, sm, spec).await,
		VolumeAction::Drain { name } => {
			drive.set_volume_draining(name, true).await?;
			println!("volume {name} is draining; run `fd rebalance {name}` to migrate its blocks");
			Ok(())
		}
		VolumeAction::Undrain { name } => {
			drive.set_volume_draining(name, false).await?;
			println!("volume {name} accepts new blocks again");
			Ok(())
		}
		VolumeAction::Remove { name } => {
			if !drive.volume_is_empty(name).await? {
				return Err(anyhow!(
					"volume {name} still holds block references; drain and rebalance it, then wait for pending GC"
				));
			}
			if sm.volumes.len() <= 1 {
				return Err(anyhow!("refusing to remove the last remaining volume"));
			}
			if sm.volumes.len() - 1 < sm.engine.replicas {
				return Err(anyhow!("remaining volumes would be fewer than the configured replica count"));
			}
			let mut updated = sm.clone();
			updated.volumes.retain(|volume| volume.name() != *name);
			if updated.volumes.is_empty() {
				return Err(anyhow!("refusing to remove the last remaining volume"));
			}
			updated.write(store).await?;
			drive.forget_volume(name).await?;
			println!("volume removed: {name}");
			Ok(())
		}
	}
}

async fn add_volume(store: &Path, sm: &SuperMeta, spec: &str) -> Result<()> {
	let (_, backend) = Backend::parse_volume(spec)?;
	validate_backend(&backend, true)?;
	let name = backend.name();
	if sm.volumes.iter().any(|volume| volume.name() == name) {
		return Err(anyhow!("volume {name:?} already exists in the super-metadata"));
	}
	let _volume = build_volume(&backend)?;
	let mut updated = sm.clone();
	updated.volumes.push(backend);
	updated.write(store).await?;
	println!("volume added: {name} (restart the engine / rerun the command to use it)");
	Ok(())
}

async fn rebalance(drive: &Arc<Drive>, volume: &str) -> Result<()> {
	let report = drive.rebalance_volume(volume).await?;
	println!(
		"rebalance {volume}: {} moved, {} dropped, {} skipped, {} failed",
		report.moved, report.dropped, report.skipped, report.failed
	);
	if report.failed > 0 {
		anyhow::bail!("{} block(s) could not be migrated; is another volume attached?", report.failed);
	}
	if !drive.volume_is_empty(volume).await? {
		anyhow::bail!("volume {volume} still holds block references after rebalance; pending GC must complete before removal");
	}
	Ok(())
}

/// kubectl-style table: padded columns, per-column alignment.
fn print_table(columns: &[(&str, bool)], rows: &[Vec<String>]) {
	let widths: Vec<usize> = columns
		.iter()
		.enumerate()
		.map(|(i, (header, _))| {
			rows.iter()
				.map(|row| row.get(i).map_or(0, |cell| cell.chars().count()))
				.max()
				.unwrap_or(0)
				.max(header.chars().count())
		})
		.collect();
	let render = |cells: Vec<String>| {
		cells
			.iter()
			.enumerate()
			.map(|(i, cell)| {
				let width = widths[i];
				if columns[i].1 {
					format!("{cell:>width$}")
				} else {
					format!("{cell:<width$}")
				}
			})
			.collect::<Vec<_>>()
			.join("  ")
	};
	println!(
		"{}",
		render(columns.iter().map(|(header, _)| header.to_string()).collect())
	);
	for row in rows {
		println!("{}", render(row.clone()));
	}
}

fn format_mtime(millis: u64) -> String {
	chrono::DateTime::from_timestamp_millis(millis as i64)
		.map(|at| at.format("%Y-%m-%d %H:%M:%S").to_string())
		.unwrap_or_else(|| millis.to_string())
}

async fn get_files(drive: &Arc<Drive>, path: &str, all: bool, output: &str) -> Result<()> {
	// (drive path, entry); recursive mode walks the tree iteratively.
	let mut entries: Vec<(String, Entry)> = Vec::new();
	if all {
		let mut stack = vec![path.to_string()];
		while let Some(current) = stack.pop() {
			for entry in drive.list(&current).await? {
				let child = format!(
					"{}/{}",
					current.trim_end_matches('/'),
					entry.name
				);
				if entry.kind == InodeKind::Dir {
					stack.push(child.clone());
				}
				entries.push((child, entry));
			}
		}
	} else {
		for entry in drive.list(path).await? {
			entries.push((format!("{}/{}", path.trim_end_matches('/'), entry.name), entry));
		}
	}
	match output {
		"name" => {
			for (entry_path, _) in &entries {
				println!("{entry_path}");
			}
		}
		"json" => println!("{}", serde_json::to_string_pretty(&entries)?),
		"yaml" => println!("{}", serde_yaml::to_string(&entries)?),
		other => {
			let wide = other == "wide";
			let columns: Vec<(&str, bool)> = if wide {
				vec![("NAME", false), ("KIND", false), ("SIZE", true), ("MTIME", true)]
			} else {
				vec![("NAME", false), ("KIND", false), ("SIZE", true)]
			};
			let rows: Vec<Vec<String>> = entries
				.iter()
				.map(|(entry_path, entry)| {
					let kind = if entry.kind == InodeKind::Dir { "d" } else { "f" };
					vec![
						entry_path.clone(),
						kind.to_string(),
						entry.size.to_string(),
					]
					.into_iter()
					.chain(wide.then(|| format_mtime(entry.mtime)))
					.collect()
				})
				.collect();
			print_table(&columns, &rows);
		}
	}
	Ok(())
}

async fn describe_file(drive: &Arc<Drive>, path: &str, output: &str) -> Result<()> {
	let record = drive.stat(path).await?;
	let kind = if record.kind == InodeKind::Dir { "dir" } else { "file" };
	match output {
		"json" => println!("{}", serde_json::to_string_pretty(&record)?),
		"yaml" => println!("{}", serde_yaml::to_string(&record)?),
		_ => {
			print_table(
				&[("FIELD", false), ("VALUE", false)],
				&[
					vec!["path".to_string(), path.to_string()],
					vec!["kind".to_string(), kind.to_string()],
					vec!["inode".to_string(), record.id.to_string()],
					vec!["size".to_string(), record.size.to_string()],
					vec!["mtime".to_string(), format_mtime(record.mtime)],
				],
			);
		}
	}
	Ok(())
}

async fn apply(drive: &Arc<Drive>, file: &Path, dest: &str, dry_run: bool) -> Result<()> {
	let local = file.to_string_lossy().to_string();
	let metadata = tokio::fs::metadata(file).await?;
	if dry_run {
		if metadata.is_dir() {
			let mut count = 0usize;
			let mut stack = vec![local.clone()];
			while let Some(current) = stack.pop() {
				let mut dir = tokio::fs::read_dir(&current).await?;
				while let Some(entry) = dir.next_entry().await? {
					if entry.file_type().await?.is_dir() {
						stack.push(format!("{}/{}", current.trim_end_matches('/'), entry.file_name().to_string_lossy()));
					} else {
						count += 1;
					}
				}
			}
			println!("dry run: {count} file(s) would be uploaded to {dest}");
		} else {
			println!("dry run: {local} would be uploaded to {dest}");
		}
		return Ok(());
	}
	if metadata.is_dir() {
		upload_tree(drive, &local, dest).await
	} else {
		upload(drive, &local, dest).await
	}
}

async fn upload(drive: &Arc<Drive>, local: &str, drive_path: &str) -> Result<()> {
	let metadata = tokio::fs::metadata(local).await?;
	if metadata.is_dir() {
		anyhow::bail!("{} is a directory; use `fd apply` to upload directory trees", local);
	}
	ensure_parent_dir(drive, drive_path).await?;
	let mut data = Vec::with_capacity(metadata.len() as usize);
	tokio::fs::File::open(local)
		.await?
		.take(metadata.len() as u64)
		.read_to_end(&mut data)
		.await?;
	drive.write_file(drive_path, &data).await?;
	Ok(())
}

/// Create the drive-side parent directory (kubectl apply semantics).
async fn ensure_parent_dir(drive: &Arc<Drive>, drive_path: &str) -> Result<()> {
	let trimmed = drive_path.trim_end_matches('/');
	if let Some(parent) = trimmed.rsplit_once('/') {
		let (dir, _) = parent;
		if !dir.is_empty() {
			mkdir_p(drive, dir).await?;
		}
	}
	Ok(())
}

async fn download(drive: &Arc<Drive>, drive_path: &str, local: &Path) -> Result<()> {
	let data = drive.read_file(drive_path).await?;
	if let Some(parent) = local.parent().filter(|parent| !parent.as_os_str().is_empty()) {
		tokio::fs::create_dir_all(parent).await?;
	}
	tokio::fs::write(local, data).await?;
	Ok(())
}

async fn upload_tree(drive: &Arc<Drive>, local_dir: &str, drive_dir: &str) -> Result<()> {
	// Iterative traversal: no async recursion.
	mkdir_p(drive, drive_dir).await?;
	let mut stack = vec![(local_dir.to_string(), drive_dir.to_string())];
	while let Some((local_child, drive_child)) = stack.pop() {
		let mut dir = tokio::fs::read_dir(&local_child).await?;
		while let Some(entry) = dir.next_entry().await? {
			let name = entry.file_name().to_string_lossy().to_string();
			let local_path = format!("{}/{}", local_child.trim_end_matches('/'), name);
			let drive_path = format!("{}/{}", drive_child.trim_end_matches('/'), name);
			if entry.file_type().await?.is_dir() {
				mkdir_p(drive, &drive_path).await?;
				stack.push((local_path, drive_path));
			} else {
				upload(drive, &local_path, &drive_path).await?;
			}
		}
	}
	Ok(())
}

async fn mkdir_p(drive: &Arc<Drive>, path: &str) -> Result<()> {
	let mut current = String::new();
	for part in path.split('/').filter(|part| !part.is_empty()) {
		current.push('/');
		current.push_str(part);
		// Tolerate existing directories (mkdir -p semantics).
		if let Err(error) = drive.create_dir(&current).await {
			if !matches!(error, fog_drive_core::CoreError::AlreadyExists(_)) {
				return Err(error.into());
			}
		}
	}
	Ok(())
}

async fn remove_tree(drive: &Arc<Drive>, path: &str) -> Result<()> {
	// Iterative post-order traversal: children first, then the node itself.
	let mut stack = vec![path.to_string()];
	let mut removed = 0usize;
	while let Some(current) = stack.pop() {
		let record = drive.stat(&current).await?;
		if record.kind == InodeKind::Dir {
			for entry in drive.list(&current).await? {
				stack.push(format!("{}/{}", current.trim_end_matches('/'), entry.name));
			}
			continue;
		}
		drive.delete_file(&current).await?;
		removed += 1;
	}
	println!("rm: {removed} file(s) removed");
	Ok(())
}

async fn sync_dir(drive: &Arc<Drive>, local: &str, drive_dir: &str, delete: bool) -> Result<()> {
	// Iterative traversal: no async recursion.
	let mut stack = vec![(local.to_string(), drive_dir.to_string())];
	while let Some((local_dir, drive_dir)) = stack.pop() {
		mkdir_p(drive, &drive_dir).await?;
		let mut dir = tokio::fs::read_dir(&local_dir).await?;
		let mut local_names = std::collections::HashSet::new();
		while let Some(entry) = dir.next_entry().await? {
			let name = entry.file_name().to_string_lossy().to_string();
			local_names.insert(name.clone());
			let local_child = format!("{}/{}", local_dir.trim_end_matches('/'), name);
			let drive_child = format!("{}/{}", drive_dir.trim_end_matches('/'), name);
			if entry.file_type().await?.is_dir() {
				stack.push((local_child, drive_child));
			} else {
				let len = entry.metadata().await?.len();
				let dirty = match drive.stat(&drive_child).await {
					Ok(record) => record.size != len,
					Err(_) => true,
				};
				if dirty {
					upload(drive, &local_child, &drive_child).await?;
				}
			}
		}
		if delete {
			for entry in drive.list(&drive_dir).await? {
				if !local_names.contains(&entry.name) {
					let child = format!("{}/{}", drive_dir.trim_end_matches('/'), entry.name);
					remove_tree(drive, &child).await?;
				}
			}
		}
	}
	Ok(())
}

async fn run_gc(
	orphans: bool,
	drive: &Arc<Drive>,
) -> Result<()> {
	eprintln!("gc: stop all other writers and maintenance commands before running GC");
	let deleted = drive.gc().await?;
	println!("gc: {deleted} block(s) deleted");
	if orphans {
		let swept = drive.reconcile_orphans().await?;
		println!("gc: {swept} orphan object(s) deleted");
	}
	Ok(())
}

async fn fsck(meta: &Arc<MetaStore>, pool: &Arc<StoragePool>, sm: &SuperMeta) -> Result<()> {
	let known: std::collections::HashSet<String> =
		sm.volumes.iter().map(|volume| volume.name()).collect();
	let chunk_keys: Vec<Vec<u8>> = meta.scan_prefix(b"c/").await?.into_iter().map(|(key, _)| key).collect();
	let mut slices = 0usize;
	let mut bad = 0usize;
	for key in chunk_keys {
		let chunk: ChunkMap = meta.get_json(&key).await?.unwrap_or_default();
		for slice in chunk.slices {
			slices += 1;
			let block: BlockMeta = match meta
				.get_json::<BlockMeta>(&fog_drive_meta::keys::block_key(&slice.block_id))
				.await?
			{
				Some(block) => block,
				None => {
					eprintln!("fsck: slice {} references missing block {:?}", slice.id, slice.block_id);
					bad += 1;
					continue;
				}
			};
			let replicas = block.normalised_replicas();
			if replicas.is_empty() {
				eprintln!("fsck: block {:?} has no replica", slice.block_id);
				bad += 1;
				continue;
			}
			let mut readable = 0usize;
			for replica in &replicas {
				if !known.contains(&replica.volume) {
					eprintln!(
						"fsck: block {:?} names volume {:?} which is not in the super-metadata",
						slice.block_id, replica.volume
					);
					bad += 1;
					continue;
				}
				let Ok(volume) = pool.require(&replica.volume) else {
					eprintln!(
						"fsck: block {:?} names volume {:?} which is not attached",
						slice.block_id, replica.volume
					);
					bad += 1;
					continue;
				};
				let Some(raw) = volume.get(&replica.object_key).await? else {
					eprintln!(
						"fsck: block {:?} replica missing on {}: {}",
						slice.block_id, replica.volume, replica.object_key
					);
					bad += 1;
					continue;
				};
				let codec = Codec::parse(&block.codec).unwrap_or(Codec::Raw);
				let plaintext = decode_block(&raw, &block, codec, sm)?;
				if digest_of(&plaintext) != block.checksum {
					eprintln!(
						"fsck: block {:?} replica on {} checksum mismatch",
						slice.block_id, replica.volume
					);
					bad += 1;
					continue;
				}
				readable += 1;
			}
			if readable == 0 {
				eprintln!("fsck: block {:?} has no readable replica", slice.block_id);
				bad += 1;
			}
		}
	}
	println!("fsck: {slices} slice(s), {bad} bad");
	if bad > 0 {
		anyhow::bail!("fsck found {bad} corrupt reference(s)");
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn volume_file_spec_defaults_name() {
		let (name, backend) = Backend::parse_volume("file:./data").unwrap();
		assert_eq!(name, "default");
		assert_eq!(backend.name(), "default");
		match backend {
			Backend::File { path, .. } => assert_eq!(path, "./data"),
			_ => panic!("expected file backend"),
		}
	}

	#[test]
	fn volume_file_spec_keeps_explicit_name() {
		let (name, _) = Backend::parse_volume("file:local,./data").unwrap();
		assert_eq!(name, "local");
	}

	#[test]
	fn volume_spec_rejects_bad_kind() {
		assert!(Backend::parse_volume("local:./data").is_err());
	}

	#[test]
	fn meta_spec_rejects_bad_kind() {
		assert!(Backend::parse("local:./meta").is_err());
	}

	#[test]
	fn parses_kubectl_style_get() {
		let cli = Cli::try_parse_from(["fd", "get", "files", "-o", "yaml", "-A"]).unwrap();
		match cli.command {
			Command::Get { resource, output, all, .. } => {
				assert_eq!(resource, Resource::Files);
				assert_eq!(output, "yaml");
				assert!(all);
			}
			_ => panic!("expected get command"),
		}
	}

	#[test]
	fn get_file_download_requires_path_and_excludes_listing_options() {
		let cli = Cli::try_parse_from(["fd", "get", "file", "/a", "--to", "a.txt"]).unwrap();
		assert!(matches!(cli.command, Command::Get { to: Some(path), .. } if path == Path::new("a.txt")));
		assert!(Cli::try_parse_from(["fd", "get", "file", "--to", "a.txt"]).is_err());
		assert!(Cli::try_parse_from(["fd", "get", "file", "/a", "--to", "a.txt", "-o", "json"]).is_err());
		assert!(Cli::try_parse_from(["fd", "get", "file", "/a", "--to", "a.txt", "-A"]).is_err());
		assert!(Cli::try_parse_from(["fd", "cp", "/a", "a.txt"]).is_err());
	}

	#[test]
	fn rejects_unknown_resource() {
		assert!(Cli::try_parse_from(["fd", "get", "volumes"]).is_err());
	}

	#[test]
	fn meta_flags_build_backend() {
		let backend = build_meta_backend(
			"s3",
			None,
			Some("s3.example.com"),
			Some("bucket"),
			Some("fd/meta"),
			Some("us-east-1"),
			Some("ak"),
			Some("sk"),
		)
		.unwrap();
		match backend {
			Backend::S3 { bucket, prefix, region, access_key_id, secret_access_key, .. } => {
				assert_eq!(bucket, "bucket");
				assert_eq!(prefix, "fd/meta");
				assert_eq!(region, "us-east-1");
				assert_eq!(access_key_id, "ak");
				assert_eq!(secret_access_key, "sk");
			}
			_ => panic!("expected s3 backend"),
		}
	}

	#[test]
	fn meta_flags_require_missing_s3_fields() {
		assert!(build_meta_backend("s3", None, None, None, None, None, None, None).is_err());
		assert!(build_meta_backend("s3", None, Some("e"), Some("b"), None, None, Some("ak"), None).is_err());
	}

	#[test]
	fn meta_flags_build_file_backend() {
		let backend = build_meta_backend("file", Some("./meta"), None, None, None, None, None, None).unwrap();
		match backend {
			Backend::File { path, .. } => assert_eq!(path, "./meta"),
			_ => panic!("expected file backend"),
		}
		assert!(build_meta_backend("file", None, None, None, None, None, None, None).is_err());
		assert!(build_meta_backend("invalid", None, Some("e"), Some("b"), None, None, Some("key"), Some("secret")).is_err());
	}

	#[test]
	fn parses_volume_subcommands() {
		let cli = Cli::try_parse_from(["fd", "volume", "drain", "vol-a"]).unwrap();
		match cli.command {
			Command::Volume {
				action: VolumeAction::Drain { name },
			} => assert_eq!(name, "vol-a"),
			_ => panic!("expected volume drain"),
		}
		let cli = Cli::try_parse_from(["fd", "volume", "add", "file:vol-b,./data-b"]).unwrap();
		match cli.command {
			Command::Volume {
				action: VolumeAction::Add { spec },
			} => assert_eq!(spec, "file:vol-b,./data-b"),
			_ => panic!("expected volume add"),
		}
	}

	#[test]
	fn parses_multi_volume_commands() {
		let cli = Cli::try_parse_from(["fd", "rebalance", "vol-a"]).unwrap();
		assert!(matches!(cli.command, Command::Rebalance { .. }));
		let cli = Cli::try_parse_from(["fd", "scrub"]).unwrap();
		assert!(matches!(cli.command, Command::Scrub));
		let cli = Cli::try_parse_from(["fd", "gc", "--orphans"]).unwrap();
		match cli.command {
			Command::Gc { orphans } => assert!(orphans),
			_ => panic!("expected gc"),
		}
		let cli = Cli::try_parse_from(["fd", "volumes", "-o", "json"]).unwrap();
		match cli.command {
			Command::Volumes { output } => assert_eq!(output, "json"),
			_ => panic!("expected volumes"),
		}
	}

	#[test]
	fn format_accepts_replicas() {
		let cli = Cli::try_parse_from([
			"fd", "format", "--meta", "file:./m", "--volume", "file:./d", "--replicas", "2",
		])
		.unwrap();
		match cli.command {
			Command::Format(options) => assert_eq!(options.replicas, 2),
			_ => panic!("expected format"),
		}
	}

	#[test]
	fn create_store_accepts_flags_or_manifest_but_not_both() {
		assert!(Cli::try_parse_from(["fd", "create", "store", "-f", "store.yaml"]).is_ok());
		assert!(Cli::try_parse_from(["fd", "create", "store", "--meta", "file:meta", "--volume", "file:data"]).is_ok());
		assert!(Cli::try_parse_from(["fd", "create", "store", "-f", "store.yaml", "--replicas", "2"]).is_err());
		assert!(Cli::try_parse_from(["fd", "create", "dir", "/docs"]).is_ok());
	}

	#[test]
	fn create_metadata_accepts_flags_or_manifest() {
		assert!(Cli::try_parse_from(["fd", "create", "metadata", "--kind", "file", "--path", "meta"]).is_ok());
		assert!(Cli::try_parse_from(["fd", "create", "metadata", "-f", "meta.yaml"]).is_ok());
		assert!(Cli::try_parse_from(["fd", "create", "metadata", "-f", "meta.yaml", "--kind", "s3"]).is_err());
		assert!(Cli::try_parse_from(["fd", "create", "metadata", "--volume", "file:data"]).is_err());
	}

	#[test]
	fn metadata_manifest_rejects_unknown_backend_fields() {
		let yaml = "apiVersion: fog-drive.io/v1alpha1\nkind: Metadata\nspec:\n  backend: {type: file, path: meta, typo: value}\n";
		assert!(serde_yaml::from_str::<MetadataManifest>(yaml).is_err());
		let valid = "apiVersion: fog-drive.io/v1alpha1\nkind: Metadata\nspec:\n  backend: {type: file, path: meta}\n";
		let manifest: MetadataManifest = serde_yaml::from_str(valid).unwrap();
		assert_eq!(manifest.kind, "Metadata");
		assert!(!manifest.spec.encryption);
	}

	#[tokio::test]
	async fn metadata_can_be_created_before_adding_first_volume() {
		let id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
		let dir = std::env::temp_dir().join(format!("fog-drive-metadata-{}-{id}", std::process::id()));
		std::fs::create_dir(&dir).unwrap();
		let store = dir.join("fd.sm");
		let meta = Backend::File { name: String::new(), path: "meta".into() };
		create_metadata(&store, meta.clone(), false).await.unwrap();
		let sm = read_super_meta(&store).unwrap();
		assert!(sm.volumes.is_empty());
		assert!(create_metadata(&store, meta, false).await.is_err());
		assert!(add_volume(&store, &sm, "file:").await.is_err());
		assert!(read_super_meta(&store).unwrap().volumes.is_empty());
		add_volume(&store, &sm, "file:local,data").await.unwrap();
		let updated = read_super_meta(&store).unwrap();
		assert_eq!(updated.volumes[0].name(), "local");
		assert!(add_volume(&store, &updated, "file:local,other").await.is_err());
		std::fs::remove_file(store).unwrap();
		std::fs::remove_dir(dir).unwrap();
	}

	#[test]
	fn manifest_rejects_unknown_fields() {
		let yaml = "apiVersion: fog-drive.io/v1alpha1\nkind: Store\nspec:\n  meta: {type: file, path: meta}\n  volumes: [{type: file, name: data, path: data, typo: value}]\n";
		assert!(serde_yaml::from_str::<StoreManifest>(yaml).is_err());
	}

	#[tokio::test]
	async fn create_store_from_manifest_validates_before_writing() {
		let id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
		let dir = std::env::temp_dir().join(format!("fog-drive-manifest-{}-{id}", std::process::id()));
		std::fs::create_dir(&dir).unwrap();
		let manifest = dir.join("store.yaml");
		let store = dir.join("fd.sm");
		let valid = "apiVersion: fog-drive.io/v1alpha1\nkind: Store\nspec:\n  meta: {type: file, path: meta}\n  volumes: [{type: file, name: data, path: data}]\n  replicas: 1\n";
		std::fs::write(&manifest, valid.replace("replicas: 1", "replicas: 2")).unwrap();
		assert!(create_store_from_manifest(&store, &manifest, false).await.is_err());
		assert!(!store.exists());
		std::fs::write(&manifest, valid).unwrap();
		create_store_from_manifest(&store, &manifest, false).await.unwrap();
		let sm = read_super_meta(&store).unwrap();
		assert_eq!(sm.volumes[0].name(), "data");
		assert_eq!(sm.engine.replicas, 1);
		assert!(create_store_from_manifest(&store, &manifest, false).await.is_err());
		std::fs::remove_file(store).unwrap();
		std::fs::remove_file(manifest).unwrap();
		std::fs::remove_dir(dir).unwrap();
	}
}

fn decode_block(raw: &[u8], block: &BlockMeta, codec: Codec, sm: &SuperMeta) -> Result<Vec<u8>> {
	let decoded = if codec == Codec::ZstdEnc {
		let key = parse_key(&sm.engine.crypto_key).map_err(|_| {
			anyhow!(
				"block {:?} is encrypted but the super-metadata has no valid crypto_key",
				block.checksum
			)
		})?;
		let nonce: [u8; 24] = hex::decode(&block.nonce)
			.map_err(|_| anyhow!("block {:?} has a bad nonce", block.checksum))?
			.try_into()
			.map_err(|_| anyhow!("block {:?} nonce must be 24 bytes", block.checksum))?;
		fog_drive_storage::decrypt(raw, &nonce, &key)?
	} else {
		raw.to_vec()
	};
	Ok(decompress(&decoded, codec)?)
}

async fn print_status(
	drive: &Arc<Drive>,
	meta: &Arc<MetaStore>,
	pool: &Arc<StoragePool>,
) -> Result<()> {
	let chunks = meta.scan_prefix(b"c/").await?.len();
	let blocks = meta.scan_prefix(b"b/").await?.len();
	let now = fog_drive_meta::now_millis();
	let pending = meta
		.scan_prefix(b"gcq/")
		.await?
		.into_iter()
		.filter(|(_, value)| {
			serde_json::from_slice::<GcTask>(value)
				.map(|task| task.not_before <= now)
				.unwrap_or(false)
		})
		.count();
	let mut objects = 0usize;
	for volume in pool.volumes() {
		objects += volume.list().await?.len();
	}
	println!("replicas:   {}", pool.replica_count());
	println!("chunks:     {chunks}");
	println!("blocks:     {blocks}");
	println!("gc pending: {pending}");
	println!("objects:    {objects}");
	for volume in drive.volume_status().await? {
		println!(
			"volume:     {} ({} bytes, {})",
			volume.name,
			volume.used_bytes.map(|used| used.to_string()).unwrap_or_else(|| "?".to_string()),
			if volume.draining { "draining" } else { "active" }
		);
	}
	Ok(())
}
