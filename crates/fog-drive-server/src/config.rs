use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
	pub server: ServerConfig,
	pub meta: MetaConfig,
	pub data: DataConfig,
	#[serde(default)]
	pub engine: EngineConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
	pub listen: String,
}

/// Compression, encryption and cache settings for the engine.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EngineConfig {
	/// 64 hex chars (32-byte XChaCha20-Poly1305 key); empty disables encryption.
	#[serde(default)]
	pub crypto_key: String,
	/// zstd compression level; 0 disables compression.
	#[serde(default = "default_zstd_level")]
	pub zstd_level: i32,
	/// Maximum blocks kept in the in-memory block cache.
	#[serde(default = "default_block_cache")]
	pub block_cache_capacity: usize,
}

fn default_zstd_level() -> i32 {
	3
}

fn default_block_cache() -> usize {
	256
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "scheme", rename_all = "lowercase")]
pub enum MetaConfig {
	File {
		path: String,
		prefix: String,
	},
	S3 {
		endpoint: String,
		bucket: String,
		prefix: String,
		region: String,
		access_key_id: String,
		secret_access_key: String,
	},
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "scheme", rename_all = "lowercase")]
pub enum DataConfig {
	File {
		name: String,
		root: String,
	},
	S3 {
		name: String,
		endpoint: String,
		bucket: String,
		prefix: String,
		region: String,
		access_key_id: String,
		secret_access_key: String,
	},
}
