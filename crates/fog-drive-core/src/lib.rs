pub mod drive;
pub mod path;

pub use drive::CrashPoint;
pub use drive::Drive;
pub use drive::DriveOptions;
pub use drive::Entry;
pub use drive::RebalanceReport;
pub use drive::ScrubReport;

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
	#[error("offset out of bounds: offset {} beyond size {}", offset, size)]
	OffsetOutOfBounds { offset: u64, size: u64 },
	#[error("range out of bounds: {} + {} beyond size {}", offset, len, size)]
	RangeOutOfBounds { offset: u64, len: u64, size: u64 },
}
