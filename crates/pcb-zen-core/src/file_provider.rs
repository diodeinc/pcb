use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::{FileProvider, FileProviderError};

/// In-memory file provider for testing and WASM environments.
#[derive(Clone, Debug)]
pub struct InMemoryFileProvider {
    files: HashMap<PathBuf, String>,
}

impl InMemoryFileProvider {
    fn normalize_key(path: impl Into<PathBuf>) -> PathBuf {
        let normalized = path.into().to_string_lossy().replace('\\', "/");
        if normalized.starts_with('/') {
            PathBuf::from(normalized)
        } else {
            PathBuf::from(format!("/{normalized}"))
        }
    }

    pub fn new(files: HashMap<String, String>) -> Self {
        Self {
            files: files
                .into_iter()
                .map(|(path, content)| (Self::normalize_key(path), content))
                .collect(),
        }
    }

    pub fn empty() -> Self {
        Self {
            files: HashMap::new(),
        }
    }

    pub fn add_file(&mut self, path: impl Into<PathBuf>, content: String) {
        self.files.insert(Self::normalize_key(path), content);
    }

    pub fn files(&self) -> &HashMap<PathBuf, String> {
        &self.files
    }

    pub fn remove_file(&mut self, path: impl Into<PathBuf>) {
        self.files.remove(&Self::normalize_key(path));
    }
}

impl FileProvider for InMemoryFileProvider {
    fn read_file(&self, path: &Path) -> Result<String, FileProviderError> {
        let path = self.canonicalize(path)?;
        if self.is_directory(&path) {
            return Err(FileProviderError::IoError(format!(
                "Is a directory: {}",
                path.display()
            )));
        }
        self.files
            .get(&path)
            .cloned()
            .ok_or(FileProviderError::NotFound(path))
    }

    fn exists(&self, path: &Path) -> bool {
        self.canonicalize(path)
            .is_ok_and(|p| self.files.contains_key(&p) || self.is_directory(&p))
    }

    fn is_directory(&self, path: &Path) -> bool {
        let Ok(path) = self.canonicalize(path) else {
            return false;
        };
        if path == Path::new("/") || path == Path::new(".") || path == Path::new("") {
            return !self.files.is_empty();
        }
        let path_str = path.to_string_lossy();
        self.files.keys().any(|f| {
            let s = f.to_string_lossy();
            s.strip_prefix(path_str.as_ref())
                .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
        })
    }

    fn is_symlink(&self, _path: &Path) -> bool {
        false
    }

    fn list_directory(&self, path: &Path) -> Result<Vec<PathBuf>, FileProviderError> {
        let path = self.canonicalize(path)?;
        if !self.is_directory(&path) {
            return Err(FileProviderError::NotFound(path));
        }

        let prefix = if path == Path::new("/") {
            "/".to_string()
        } else {
            format!("{}/", path.to_string_lossy())
        };
        let mut entries = HashSet::new();
        for file_path in self.files.keys() {
            let file_str = file_path.to_string_lossy();
            let Some(relative) = file_str.strip_prefix(&prefix).filter(|r| !r.is_empty()) else {
                continue;
            };
            entries.insert(match relative.split_once('/') {
                Some((subdir, _)) => path.join(subdir),
                None => file_path.clone(),
            });
        }

        let mut result: Vec<_> = entries.into_iter().collect();
        result.sort();
        Ok(result)
    }

    fn canonicalize(&self, path: &Path) -> Result<PathBuf, FileProviderError> {
        let key = Self::normalize_key(path);
        let mut components = Vec::new();
        for component in key.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    components.pop();
                }
                Component::Normal(name) => components.push(name),
                Component::RootDir | Component::Prefix(_) => components.clear(),
            }
        }
        let mut canonical = PathBuf::from("/");
        canonical.extend(components);
        Ok(Self::normalize_key(canonical))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_canonicalize() {
        let mut files = HashMap::new();
        files.insert("foo/bar.txt".to_string(), "content".to_string());
        files.insert("baz.txt".to_string(), "content".to_string());

        let provider = InMemoryFileProvider::new(files);

        // Test basic canonicalization with absolute path
        assert_eq!(
            provider.canonicalize(Path::new("/foo/bar.txt")).unwrap(),
            PathBuf::from("/foo/bar.txt")
        );

        // Test with current directory in absolute path
        assert_eq!(
            provider.canonicalize(Path::new("/./foo/bar.txt")).unwrap(),
            PathBuf::from("/foo/bar.txt")
        );

        // Test with parent directory in absolute path
        assert_eq!(
            provider.canonicalize(Path::new("/foo/../baz.txt")).unwrap(),
            PathBuf::from("/baz.txt")
        );
    }

    #[test]
    fn test_list_directory() {
        let mut files = HashMap::new();
        files.insert("file1.txt".to_string(), "content1".to_string());
        files.insert("dir1/file3.txt".to_string(), "content3".to_string());
        files.insert("dir1/file4.txt".to_string(), "content4".to_string());

        let provider = InMemoryFileProvider::new(files);

        // Test listing root directory
        let mut root_entries = provider.list_directory(Path::new("/")).unwrap();
        root_entries.sort();
        assert_eq!(
            root_entries,
            vec![PathBuf::from("/dir1"), PathBuf::from("/file1.txt"),]
        );

        // Test listing subdirectory
        let mut dir1_entries = provider.list_directory(Path::new("/dir1")).unwrap();
        dir1_entries.sort();
        assert_eq!(
            dir1_entries,
            vec![
                PathBuf::from("/dir1/file3.txt"),
                PathBuf::from("/dir1/file4.txt"),
            ]
        );
    }
}
