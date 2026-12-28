use std::path::{Path, PathBuf};

use stacked_errors::StackableErr;

use crate::error::Result;

/// A unique temporary media file removed on every return or cancellation path.
pub(crate) struct TempFile {
    path: PathBuf,
}

impl TempFile {
    pub(crate) fn new(kind: &str, extension: &str) -> Self {
        let path = std::env::temp_dir()
            .join("tgpi")
            .join(format!("{kind}_{}.{extension}", uuid::Uuid::new_v4()));
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) async fn write(&self, bytes: &[u8]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            smol::fs::create_dir_all(parent).await.stack()?;
        }
        smol::fs::write(&self.path, bytes).await.stack()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(
                "cannot remove temporary media file: path={} error={error}",
                self.path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_removes_the_file_and_paths_are_unique() {
        let first = TempFile::new("test", "bin");
        let second = TempFile::new("test", "bin");
        assert_ne!(first.path(), second.path());
        let first_path = first.path().to_path_buf();
        smol::block_on(async {
            first.write(b"media").await.expect("write temp file");
            assert!(first_path.exists());
            drop(first);
            assert!(!first_path.exists());
        });
    }
}
