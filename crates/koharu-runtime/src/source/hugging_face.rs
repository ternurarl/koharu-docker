use std::{
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

use hf_hub::{
    HFClient, HFError, HFRepository, RepoType, repository::download::HFByteStream, split_id,
};

use crate::{Store, download, network};

static CLIENT: OnceLock<HFClient> = OnceLock::new();

fn client() -> anyhow::Result<HFClient> {
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let max_retries = network::config()?.max_retries as usize;
    let http = network::http()?;
    let client = HFClient::builder()
        .client(http)
        .cache_enabled(false)
        .retry_max_attempts(max_retries)
        .build()?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RepositoryKind {
    Model,
    Dataset,
}

/// An immutable file snapshot hosted by Hugging Face.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct HuggingFaceFile<'a> {
    kind: RepositoryKind,
    repository: &'a str,
    revision: &'a str,
    filename: &'a str,
}

impl<'a> HuggingFaceFile<'a> {
    #[must_use]
    pub const fn pinned(repository: &'a str, revision: &'a str, filename: &'a str) -> Self {
        Self {
            kind: RepositoryKind::Model,
            repository,
            revision,
            filename,
        }
    }

    #[must_use]
    pub const fn pinned_dataset(repository: &'a str, revision: &'a str, filename: &'a str) -> Self {
        Self {
            kind: RepositoryKind::Dataset,
            ..Self::pinned(repository, revision, filename)
        }
    }

    #[must_use]
    pub fn exists(self) -> bool {
        self.path().is_ok_and(|path| path.is_file())
    }

    #[tracing::instrument(skip_all)]
    pub async fn resolve(self) -> anyhow::Result<PathBuf> {
        let path = self.path()?;
        Store::file(path, move |stage| async move {
            let client = client()?;
            let (owner, name) = split_id(self.repository);
            download::receive(
                self.filename,
                &stage,
                move |start, total| {
                    let client = client.clone();
                    async move {
                        // `total` is only known once the hub disclosed it, and a
                        // range needs both ends; an undisclosed total restarts.
                        let range = total.and_then(|total| (start < total).then_some(start..total));
                        match self.kind {
                            RepositoryKind::Model => {
                                self.download(client.model(owner, name), range).await
                            }
                            RepositoryKind::Dataset => {
                                self.download(client.dataset(owner, name), range).await
                            }
                        }
                    }
                },
                retryable,
            )
            .await
        })
        .await
    }

    async fn download(
        self,
        repository: HFRepository<impl RepoType>,
        range: Option<std::ops::Range<u64>>,
    ) -> anyhow::Result<(Option<u64>, HFByteStream)> {
        // The builder's `range` setter only exists for the ranged form, so a
        // resumed attempt and a first attempt send through different types.
        match range {
            Some(range) => repository
                .download_file_stream()
                .filename(self.filename)
                .revision(self.revision)
                .range(range)
                .send()
                .await
                .map_err(Into::into),
            None => repository
                .download_file_stream()
                .filename(self.filename)
                .revision(self.revision)
                .send()
                .await
                .map_err(Into::into),
        }
    }

    fn path(self) -> anyhow::Result<PathBuf> {
        let repository = self.repository.replace(['/', '\\'], "--");
        let repository = validate_relative_path("repository", &repository)?;
        let revision = validate_relative_path("revision", self.revision)?;
        let filename = validate_relative_path("filename", self.filename)?;
        Ok(Store::root()
            .join("hugging-face")
            .join(match self.kind {
                RepositoryKind::Model => "models",
                RepositoryKind::Dataset => "datasets",
            })
            .join(repository)
            .join("snapshots")
            .join(revision)
            .join(filename))
    }
}

/// Decides whether another attempt can succeed.
///
/// A missing entry, a rejected token, or a forbidden repository fails the same
/// way every time, so only a transport fault, a rate limit, a server error, and
/// an interrupted transfer get another attempt. A stream that ended early
/// reaches this function without a hub error in its chain, and a resumed
/// attempt can finish it.
fn retryable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<HFError>())
        .is_none_or(|error| match error {
            HFError::Xet { .. } | HFError::Io(_) | HFError::RateLimited { .. } => true,
            HFError::Request { source, .. } => {
                source.is_timeout() || source.is_connect() || source.is_body() || source.is_decode()
            }
            HFError::Http { context } => context.status.is_server_error(),
            _ => false,
        })
}

fn validate_relative_path(field: &str, value: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(!value.is_empty(), "Hugging Face {field} must not be empty");
    anyhow::ensure!(
        !value.contains('\0'),
        "Hugging Face {field} must not contain NUL bytes"
    );
    // Reject Windows drive-letter prefixes even when running on non-Windows hosts.
    if value.as_bytes().get(1) == Some(&b':') && value.as_bytes()[0].is_ascii_alphabetic() {
        anyhow::bail!("Hugging Face {field} must not contain a drive prefix: {value:?}");
    }
    let normalized = value.replace('\\', "/");
    for path in [Path::new(value), Path::new(&normalized)] {
        for component in path.components() {
            match component {
                Component::Normal(_) => {}
                Component::CurDir
                | Component::ParentDir
                | Component::RootDir
                | Component::Prefix(_) => {
                    anyhow::bail!(
                        "Hugging Face {field} contains disallowed path component: {value:?}"
                    );
                }
            }
        }
    }
    let mut clean = PathBuf::new();
    for component in Path::new(&normalized).components() {
        if let Component::Normal(part) = component {
            clean.push(part);
        }
    }
    anyhow::ensure!(
        !clean.as_os_str().is_empty(),
        "Hugging Face {field} must contain at least one path component"
    );
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_relative_revision_and_filename() {
        let file = HuggingFaceFile::pinned("owner/model", "abc123", "weights/model.safetensors");
        let path = file.path().unwrap();
        assert!(
            path.ends_with(
                Path::new("hugging-face")
                    .join("models")
                    .join("owner--model")
                    .join("snapshots")
                    .join("abc123")
                    .join("weights")
                    .join("model.safetensors")
            )
        );
    }

    #[test]
    fn rejects_parent_and_absolute_components() {
        for bad in [
            "..",
            "../secret",
            "a/../../secret",
            "..\\secret",
            "/etc/passwd",
            "\\Windows\\System32",
            "C:\\Windows\\System32",
            "C:relative",
            ".",
            "",
        ] {
            let bad_rev = HuggingFaceFile::pinned("owner/model", bad, "model.bin");
            assert!(bad_rev.path().is_err(), "revision {bad:?} should fail");
            assert!(!bad_rev.exists());

            let bad_file = HuggingFaceFile::pinned("owner/model", "main", bad);
            assert!(bad_file.path().is_err(), "filename {bad:?} should fail");
            assert!(!bad_file.exists());
        }
    }
}
