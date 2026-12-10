pub mod drive;
pub mod path;

pub use drive::CrashPoint;
pub use drive::Drive;
pub use drive::Entry;

use fog_drive_meta::MetaError;
use fog_drive_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
	#[error("metadata: {0}")]
	Meta(#[from] MetaError),
	#[error("storage: {0}")]
	Storage(#[from] StorageError),
	#[error("not found: {0}")]
	NotFound(String),
	#[error("already exists: {0}")]
	AlreadyExists(String),
	#[error("not a directory: {0}")]
	NotDirectory(String),
	#[error("invalid path: {0}")]
	InvalidPath(String),
	#[error("checksum mismatch: {0}")]
	ChecksumMismatch(String),
	#[error("injected crash before metadata commit")]
	InjectedCrash,
}
