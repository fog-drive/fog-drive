use crate::CoreError;

pub fn components(path: &str) -> Result<Vec<String>, CoreError> {
	let trimmed = path.trim().trim_matches('/');
	if trimmed.is_empty() {
		return Ok(Vec::new());
	}
	trimmed
		.split('/')
		.map(|part| {
			if part.is_empty() || part == "." || part == ".." || part.contains('\0') {
				Err(CoreError::InvalidPath(path.to_string()))
			} else {
				Ok(part.to_string())
			}
		})
		.collect()
}

pub fn parent_and_name(path: &str) -> Result<(Vec<String>, String), CoreError> {
	let mut parts = components(path)?;
	if parts.is_empty() {
		return Err(CoreError::InvalidPath("root has no parent".to_string()));
	}
	let name = parts.pop().expect("non-empty vector");
	Ok((parts, name))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rejects_dot_components() {
		assert!(components("/a/../b").is_err());
		assert!(components("/a//b").is_err());
		assert!(components("/").unwrap().is_empty());
	}

	#[test]
	fn splits_parent_and_name() {
		let (parent, name) = parent_and_name("/a/b/c.txt").unwrap();
		assert_eq!(parent, vec!["a".to_string(), "b".to_string()]);
		assert_eq!(name, "c.txt");
	}
}
