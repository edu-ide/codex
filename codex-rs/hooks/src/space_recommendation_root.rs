//! Durable root membership. A child never silently starts an independent budget.
use super::digest;
use anyhow::Context;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RootRun {
    version: u32,
    thread_id: String,
    pub root_id: String,
}

impl RootRun {
    /// Parents register before spawning descendants. Resuming a pre-install child
    /// without its parent's durable membership fails closed, rather than resetting limits.
    pub fn resolve(
        directory: &Path,
        thread_id: &str,
        parent: Option<&str>,
    ) -> anyhow::Result<Self> {
        ensure!(
            !thread_id.is_empty() && thread_id.len() <= 128,
            "invalid thread identity"
        );
        ensure!(
            parent.is_none_or(|value| !value.is_empty() && value.len() <= 128),
            "invalid parent identity"
        );
        std::fs::create_dir_all(directory)?;
        let path = directory.join(format!("space-root-{}.json", digest(&[thread_id])));
        if path.exists() {
            return Self::read(&path, thread_id);
        }
        let root_id = if let Some(parent) = parent {
            let parent_path = directory.join(format!("space-root-{}.json", digest(&[parent])));
            Self::read(&parent_path, parent)?.root_id
        } else {
            thread_id.to_owned()
        };
        let membership = Self {
            version: 1,
            thread_id: thread_id.to_owned(),
            root_id,
        };
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut temp, &membership)?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing = Self::read(&path, thread_id)?;
                ensure!(
                    existing.root_id == membership.root_id,
                    "conflicting root membership"
                );
                return Ok(existing);
            }
            Err(error) => return Err(error.error.into()),
        }
        #[cfg(unix)]
        File::open(directory)?.sync_all()?;
        Ok(membership)
    }

    fn read(path: &Path, thread_id: &str) -> anyhow::Result<Self> {
        ensure!(
            std::fs::metadata(path)?.len() <= 4_096,
            "root membership too large"
        );
        let mut bytes = Vec::new();
        File::open(path)?.take(4_097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4_096, "root membership too large");
        let value: Self = serde_json::from_slice(&bytes).context("read durable root membership")?;
        ensure!(
            value.version == 1
                && value.thread_id == thread_id
                && !value.root_id.is_empty()
                && value.root_id.len() <= 128,
            "invalid root membership"
        );
        Ok(value)
    }
}
