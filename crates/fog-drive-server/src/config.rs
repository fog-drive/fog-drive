use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
	pub server: ServerConfig,
	pub meta: MetaConfig,
	pub data: DataConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
	pub listen: String,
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
