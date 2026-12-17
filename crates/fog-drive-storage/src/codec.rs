use crate::volume::StorageError;

/// Block transform pipeline: compress first, then encrypt.
/// Codec is recorded per block (BlockMeta.codec) so it can be changed without migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
	Raw,
	Zstd,
	ZstdEnc,
}

impl Codec {
	pub fn parse(text: &str) -> Option<Self> {
		match text {
			"raw" => Some(Self::Raw),
			"zstd" => Some(Self::Zstd),
			"zstd_enc" => Some(Self::ZstdEnc),
			_ => None,
		}
	}

	pub fn as_str(self) -> &'static str {
		match self {
			Self::Raw => "raw",
			Self::Zstd => "zstd",
			Self::ZstdEnc => "zstd_enc",
		}
	}
}

/// Compress the block payload. Identity when already compressed or encrypted.
pub fn compress(data: &[u8], codec: Codec, level: i32) -> Result<Vec<u8>, StorageError> {
	match codec {
		Codec::Raw | Codec::ZstdEnc => Ok(data.to_vec()),
		Codec::Zstd => Ok(zstd::encode_all(data, level)?),
	}
}

/// Undo [`compress`].
pub fn decompress(data: &[u8], codec: Codec) -> Result<Vec<u8>, StorageError> {
	match codec {
		Codec::Raw | Codec::ZstdEnc => Ok(data.to_vec()),
		Codec::Zstd => Ok(zstd::decode_all(data)?),
	}
}

/// Encrypt with XChaCha20-Poly1305 under a per-block random nonce.
/// Returns (ciphertext with appended tag, nonce).
pub fn encrypt(plaintext: &[u8], key: &[u8; 32]) -> Result<(Vec<u8>, [u8; 24]), StorageError> {
	use chacha20poly1305::aead::{AeadInPlace, KeyInit, OsRng};
	use chacha20poly1305::{XChaCha20Poly1305, XNonce};
	use rand::RngCore;

	let cipher = XChaCha20Poly1305::new(key.into());
	let mut nonce_bytes = [0u8; 24];
	OsRng.fill_bytes(&mut nonce_bytes);
	let nonce = XNonce::clone_from_slice(&nonce_bytes);
	let mut buffer = plaintext.to_vec();
	let tag = cipher
		.encrypt_in_place_detached(&nonce, b"", &mut buffer)
		.map_err(|_| StorageError::Codec("encryption failed".to_string()))?;
	buffer.extend_from_slice(tag.as_slice());
	Ok((buffer, nonce_bytes))
}

/// Undo [`encrypt`]; verifies the authentication tag.
pub fn decrypt(ciphertext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Result<Vec<u8>, StorageError> {
	use chacha20poly1305::aead::{AeadInPlace, KeyInit};
	use chacha20poly1305::{XChaCha20Poly1305, XNonce};

	if ciphertext.len() < 16 {
		return Err(StorageError::Codec("ciphertext is shorter than its authentication tag".to_string()));
	}
	let cipher = XChaCha20Poly1305::new(key.into());
	let body = &ciphertext[..ciphertext.len() - 16];
	let tag = chacha20poly1305::Tag::clone_from_slice(&ciphertext[ciphertext.len() - 16..]);
	let nonce = XNonce::clone_from_slice(nonce);
	let mut buffer = body.to_vec();
	cipher
		.decrypt_in_place_detached(&nonce, b"", &mut buffer, &tag)
		.map_err(|_| StorageError::Codec("decryption failed".to_string()))?;
	Ok(buffer)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn zstd_roundtrip_and_ratio() {
		let data = vec![7u8; 1 << 20];
		let compressed = compress(&data, Codec::Zstd, 3).unwrap();
		assert!(compressed.len() < data.len());
		assert_eq!(decompress(&compressed, Codec::Zstd).unwrap(), data);
	}

	#[test]
	fn encrypt_decrypt_roundtrip() {
		let key = [42u8; 32];
		let data = b"secret block payload";
		let (ciphertext, nonce) = encrypt(data, &key).unwrap();
		assert_ne!(ciphertext, data);
		assert_eq!(decrypt(&ciphertext, &nonce, &key).unwrap(), data.to_vec());
	}

	#[test]
	fn wrong_key_fails() {
		let key = [1u8; 32];
		let (ciphertext, nonce) = encrypt(b"payload", &key).unwrap();
		assert!(decrypt(&ciphertext, &nonce, &[2u8; 32]).is_err());
	}

	#[test]
	fn truncated_ciphertext_returns_an_error() {
		assert!(decrypt(b"short", &[0; 24], &[0; 32]).is_err());
	}

	#[test]
	fn codec_parse_roundtrip() {
		for codec in [Codec::Raw, Codec::Zstd, Codec::ZstdEnc] {
			assert_eq!(Codec::parse(codec.as_str()), Some(codec));
		}
		assert_eq!(Codec::parse("nope"), None);
	}
}
