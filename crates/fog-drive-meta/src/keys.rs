//! Big-endian key encoding. Lexicographic order must equal numeric order.

pub const ROOT_INODE: u64 = 1;

pub const EPOCH_KEY: &[u8] = b"gen/epoch";
pub const NEXT_INODE_KEY: &[u8] = b"gen/next_inode";
pub const NEXT_SLICE_KEY: &[u8] = b"gen/next_slice";
pub const NEXT_SEQ_KEY: &[u8] = b"gen/next_seq";

pub fn inode_key(inode: u64) -> Vec<u8> {
	let mut key = Vec::with_capacity(10);
	key.extend_from_slice(b"i/");
	key.extend_from_slice(&inode.to_be_bytes());
	key
}

pub fn dentry_key(parent: u64, name: &str) -> Vec<u8> {
	let mut key = dentry_prefix(parent);
	key.extend_from_slice(name.as_bytes());
	key
}

pub fn dentry_prefix(parent: u64) -> Vec<u8> {
	let mut key = Vec::with_capacity(11);
	key.extend_from_slice(b"d/");
	key.extend_from_slice(&parent.to_be_bytes());
	key.push(b'/');
	key
}

pub fn dentry_name(key: &[u8]) -> Option<&str> {
	if key.len() < 12 || &key[..2] != b"d/" || key[10] != b'/' {
		return None;
	}
	std::str::from_utf8(&key[11..]).ok()
}

pub fn chunk_key(inode: u64, chunk: u32) -> Vec<u8> {
	let mut key = Vec::with_capacity(14);
	key.extend_from_slice(b"c/");
	key.extend_from_slice(&inode.to_be_bytes());
	key.extend_from_slice(&chunk.to_be_bytes());
	key
}

pub fn slice_key(slice_id: u128) -> Vec<u8> {
	let mut key = Vec::with_capacity(22);
	key.extend_from_slice(b"s/");
	key.extend_from_slice(&slice_id.to_be_bytes());
	key
}

pub fn block_key(block_id: &[u8; 32]) -> Vec<u8> {
	let mut key = Vec::with_capacity(34);
	key.extend_from_slice(b"b/");
	key.extend_from_slice(block_id);
	key
}

/// Prefix of every chunk record of one inode: `c/{inode:u64}`.
pub fn chunk_prefix(inode: u64) -> Vec<u8> {
	let mut key = Vec::with_capacity(10);
	key.extend_from_slice(b"c/");
	key.extend_from_slice(&inode.to_be_bytes());
	key
}

/// Inode component of a `c/{inode:u64}{chunk:u32}` key.
pub fn chunk_inode(key: &[u8]) -> Option<u64> {
	if key.len() < 10 || &key[..2] != b"c/" {
		return None;
	}
	let raw: [u8; 8] = key[2..10].try_into().ok()?;
	Some(u64::from_be_bytes(raw))
}

pub fn gcq_key(seq: u64) -> Vec<u8> {
	let mut key = Vec::with_capacity(12);
	key.extend_from_slice(b"gcq/");
	key.extend_from_slice(&seq.to_be_bytes());
	key
}

/// Durable checkpoint for one resumable upload.
pub fn upload_key(id: &str) -> Vec<u8> {
	let mut key = Vec::with_capacity(7 + id.len());
	key.extend_from_slice(b"upload/");
	key.extend_from_slice(id.as_bytes());
	key
}

/// Registry entry for one data volume: `vol/{name}`.
pub fn volume_key(name: &str) -> Vec<u8> {
	let mut key = Vec::with_capacity(4 + name.len());
	key.extend_from_slice(b"vol/");
	key.extend_from_slice(name.as_bytes());
	key
}

pub const VOLUME_PREFIX: &[u8] = b"vol/";

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn numeric_order_is_lexicographic() {
		assert!(inode_key(1) < inode_key(2));
		assert!(inode_key(255) < inode_key(256));
		assert!(chunk_key(1, 1) < chunk_key(1, 2));
		assert!(dentry_key(1, "a") < dentry_key(1, "b"));
	}

	#[test]
	fn dentry_name_roundtrip() {
		let key = dentry_key(7, "hello.txt");
		assert_eq!(dentry_name(&key), Some("hello.txt"));
		assert_eq!(&key[..11], dentry_prefix(7).as_slice());
	}

	#[test]
	fn chunk_prefix_matches_only_the_requested_inode() {
		for inode in [1, 47, 256] {
			for chunk in [0, 47, u32::MAX] {
				assert!(chunk_key(inode, chunk).starts_with(&chunk_prefix(inode)));
				assert!(!chunk_key(inode + 1, chunk).starts_with(&chunk_prefix(inode)));
			}
		}
	}
}
