use crate::commands::CommandExecutor;
use crate::config::{validate_interface_name, validate_wireguard_client_config_for_import};
use anyhow::{anyhow, bail, Context, Result};
use directories::UserDirs;
use ring::digest::{digest, SHA256};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

pub const MAX_WIREGUARD_CONFIG_SIZE: u64 = 64 * 1024;
pub const MAX_DISCOVERED_CONFIGS: usize = 256;
const MAX_DOWNLOAD_DIRECTORY_ENTRIES: usize = 4096;
const DOWNLOAD_URL: &str = "https://tools.strongvpn.asia/share/strong-wg/strong-wg.html";

/// Keep only a preview and a content fingerprint between scan and import.
#[derive(Clone, PartialEq, Eq)]
pub struct ImportCandidate {
    pub path: PathBuf,
    pub display: String,
    pub preview: Result<ImportPreview, String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ImportPreview {
    pub digest: [u8; 32],
    pub address: Option<String>,
    pub endpoint: Option<String>,
    pub allowed_ips: Option<String>,
}

impl std::fmt::Debug for ImportCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportCandidate")
            .field("path", &self.path)
            .field("issue", &self.preview.as_ref().err())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportFailure {
    pub path: PathBuf,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub imported: Vec<String>,
    pub failures: Vec<ImportFailure>,
}

#[derive(Debug, Clone)]
pub struct ConfigDownloader {
    download_url: String,
    downloads_dir: PathBuf,
}

impl ConfigDownloader {
    pub fn new() -> Self {
        let downloads_dir = UserDirs::new()
            .map(|directories| {
                directories
                    .download_dir()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| directories.home_dir().join("Downloads"))
            })
            .unwrap_or_else(|| PathBuf::from("Downloads"));
        Self::with_downloads_dir(downloads_dir)
    }

    /// Construct a downloader with an explicit directory. This is also the
    /// preferred entry point for deterministic tests and embedded callers.
    pub fn with_downloads_dir(downloads_dir: impl Into<PathBuf>) -> Self {
        Self {
            download_url: DOWNLOAD_URL.to_string(),
            downloads_dir: downloads_dir.into(),
        }
    }

    pub fn get_download_url(&self) -> &str {
        &self.download_url
    }

    pub fn downloads_dir(&self) -> &Path {
        &self.downloads_dir
    }

    pub fn open_in_browser(&self) -> Result<()> {
        CommandExecutor::open_url(&self.download_url).context("Failed to open the download URL")
    }

    /// Discover regular-file candidates by name and size without reading their content.
    pub fn scan_downloads(&self) -> Result<Vec<PathBuf>> {
        let mut configs: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();

        let entries = match fs::read_dir(&self.downloads_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        for (index, entry) in entries.enumerate() {
            if index >= MAX_DOWNLOAD_DIRECTORY_ENTRIES {
                bail!(
                    "Downloads directory exceeds the {MAX_DOWNLOAD_DIRECTORY_ENTRIES} entry scan limit"
                );
            }
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }

            let path = entry.path();
            if validated_filename(&path).is_err() {
                continue;
            }

            let metadata = entry.metadata()?;
            if metadata.len() > MAX_WIREGUARD_CONFIG_SIZE {
                continue;
            }

            if configs.len() >= MAX_DISCOVERED_CONFIGS {
                bail!(
                    "Downloads directory contains more than {MAX_DISCOVERED_CONFIGS} WireGuard configuration candidates"
                );
            }
            configs.push((metadata.modified().ok(), path));
        }

        sort_config_candidates(&mut configs);

        Ok(configs.into_iter().map(|(_, path)| path).collect())
    }

    /// Check each candidate without modifying it. The installed names are a
    /// snapshot, so the installer must still reject existing targets.
    pub fn scan_for_import(&self, installed: &[String]) -> Result<Vec<ImportCandidate>> {
        let installed: HashSet<_> = installed.iter().map(String::as_str).collect();
        Ok(self
            .scan_downloads()?
            .into_iter()
            .map(|path| Self::preflight(path, &installed))
            .collect())
    }

    fn preflight(path: PathBuf, installed: &HashSet<&str>) -> ImportCandidate {
        let result = validated_filename(&path).and_then(|(name, _)| {
            if installed.contains(name) {
                bail!("Already installed. Existing configurations cannot be overwritten.");
            }
            read_validated(&path)
        });
        ImportCandidate {
            display: Self::format_config_info(&path),
            path,
            preview: result
                .map(|source| source.preview)
                .map_err(|error| error.to_string()),
        }
    }

    /// Revalidate the exact bytes approved in the preview. Only these immutable
    /// bytes cross the privilege boundary, never the Downloads path.
    fn import_candidate(&self, candidate: &ImportCandidate, target_dir: &Path) -> Result<String> {
        let expected = candidate
            .preview
            .as_ref()
            .map_err(|issue| anyhow!("{issue} Rescan before importing."))?;
        let (_, filename) = validated_filename(&candidate.path)?;
        let source = read_validated(&candidate.path)
            .context("Cannot revalidate the file. Rescan before importing.")?;
        if expected.digest != source.preview.digest {
            bail!("File changed after preview. Rescan before importing.");
        }

        // Restrict only the selected, verified file, using its original descriptor.
        #[cfg(unix)]
        {
            let metadata = source.file.metadata()?;
            if metadata.nlink() != 1 || metadata.uid() != unsafe { libc::geteuid() } {
                bail!("Source ownership or links changed. Rescan before importing.");
            }
            if metadata.mode() & 0o077 != 0 {
                source
                    .file
                    .set_permissions(fs::Permissions::from_mode(0o600))
                    .context("Refusing to import a private-key file that could not be secured")?;
            }
        }

        let target_path = target_dir.join(filename);
        CommandExecutor::install_config(&source.contents, &target_path)
            .with_context(|| format!("Failed to install {filename}"))?;

        Ok(filename.to_owned())
    }

    /// Attempt all selected candidates, retaining individual failures for retry.
    pub fn import_candidates(
        &self,
        selected: &[ImportCandidate],
        target_dir: &Path,
    ) -> Result<ImportReport> {
        let mut report = ImportReport::default();
        let mut selected_targets = HashSet::new();

        for candidate in selected {
            if candidate
                .path
                .file_name()
                .is_some_and(|name| !selected_targets.insert(name))
            {
                report.failures.push(ImportFailure {
                    path: candidate.path.clone(),
                    error: "Duplicate target interface was ignored".to_string(),
                });
                continue;
            }
            match self.import_candidate(candidate, target_dir) {
                Ok(filename) => report.imported.push(filename),
                Err(error) => report.failures.push(ImportFailure {
                    path: candidate.path.clone(),
                    error: format!("{error:#}"),
                }),
            }
        }

        Ok(report)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn import_config(&self, source_path: &Path, target_dir: &Path) -> Result<String> {
        let candidate = Self::preflight(source_path.to_owned(), &HashSet::new());
        self.import_candidate(&candidate, target_dir)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn import_configs(
        &self,
        source_paths: &[PathBuf],
        target_dir: &Path,
    ) -> Result<ImportReport> {
        let installed = HashSet::new();
        let candidates: Vec<_> = source_paths
            .iter()
            .cloned()
            .map(|path| Self::preflight(path, &installed))
            .collect();
        self.import_candidates(&candidates, target_dir)
    }

    pub fn format_config_info(path: &Path) -> String {
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unknown");

        let metadata = fs::symlink_metadata(path).ok();
        let size = metadata.as_ref().map(|value| value.len()).unwrap_or(0);
        let modified = metadata
            .and_then(|value| value.modified().ok())
            .and_then(|time| SystemTime::now().duration_since(time).ok())
            .map(|elapsed| elapsed.as_secs())
            .map(|seconds| {
                if seconds < 60 {
                    format!("{seconds} seconds ago")
                } else if seconds < 3600 {
                    format!("{} minutes ago", seconds / 60)
                } else if seconds < 86400 {
                    format!("{} hours ago", seconds / 3600)
                } else {
                    format!("{} days ago", seconds / 86400)
                }
            })
            .unwrap_or_else(|| "unknown time".to_string());

        format!("{filename} ({size} bytes, {modified})")
    }
}

fn sort_config_candidates(candidates: &mut [(Option<SystemTime>, PathBuf)]) {
    candidates.sort_by(|(a_time, a_path), (b_time, b_path)| {
        b_time.cmp(a_time).then_with(|| a_path.cmp(b_path))
    });
}

impl Default for ConfigDownloader {
    fn default() -> Self {
        Self::new()
    }
}

fn validated_filename(path: &Path) -> Result<(&str, &str)> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("Configuration filename must be valid UTF-8"))?;

    if filename.chars().any(|character| character.is_control()) {
        bail!("Configuration filename contains control characters");
    }

    if path.extension().and_then(|extension| extension.to_str()) != Some("conf") {
        bail!("WireGuard configuration filename must end in .conf");
    }

    let interface_name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("Configuration filename has no valid interface name"))?;
    validate_interface_name(interface_name)?;

    Ok((interface_name, filename))
}

struct ValidatedSource {
    file: fs::File,
    contents: Vec<u8>,
    preview: ImportPreview,
}

fn read_validated(path: &Path) -> Result<ValidatedSource> {
    let (file, contents) = read_limited(path)?;
    let config_text =
        std::str::from_utf8(&contents).context("WireGuard configuration must be valid UTF-8")?;
    let details = validate_wireguard_client_config_for_import(config_text)?;
    let mut fingerprint = [0; 32];
    fingerprint.copy_from_slice(digest(&SHA256, &contents).as_ref());
    Ok(ValidatedSource {
        file,
        contents,
        preview: ImportPreview {
            digest: fingerprint,
            address: details.interface_address,
            endpoint: details.endpoint,
            allowed_ips: details.allowed_ips,
        },
    })
}

fn read_limited(path: &Path) -> Result<(fs::File, Vec<u8>)> {
    let expected_metadata = fs::symlink_metadata(path)
        .with_context(|| format!("Failed to inspect {}", path.display()))?;
    if !expected_metadata.file_type().is_file() {
        bail!("Source is not a regular file: {}", path.display());
    }
    if expected_metadata.len() > MAX_WIREGUARD_CONFIG_SIZE {
        bail!("WireGuard configuration exceeds the {MAX_WIREGUARD_CONFIG_SIZE} byte limit");
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY);

    let file = options
        .open(path)
        .with_context(|| format!("Failed to open configuration {}", path.display()))?;
    let opened_metadata = file
        .metadata()
        .with_context(|| format!("Failed to inspect opened configuration {}", path.display()))?;
    if !opened_metadata.file_type().is_file() {
        bail!("Source is not a regular file: {}", path.display());
    }
    if opened_metadata.len() > MAX_WIREGUARD_CONFIG_SIZE {
        bail!("WireGuard configuration exceeds the {MAX_WIREGUARD_CONFIG_SIZE} byte limit");
    }

    #[cfg(unix)]
    if expected_metadata.dev() != opened_metadata.dev()
        || expected_metadata.ino() != opened_metadata.ino()
    {
        bail!(
            "Source changed while it was being opened: {}",
            path.display()
        );
    }

    #[cfg(unix)]
    {
        if opened_metadata.uid() != unsafe { libc::geteuid() } {
            bail!(
                "Source is not owned by the current user: {}",
                path.display()
            );
        }
        if opened_metadata.nlink() != 1 {
            bail!("Source has multiple hard links: {}", path.display());
        }
    }

    let mut contents = Vec::new();
    (&file)
        .take(MAX_WIREGUARD_CONFIG_SIZE + 1)
        .read_to_end(&mut contents)
        .with_context(|| format!("Failed to read configuration {}", path.display()))?;

    if contents.len() as u64 > MAX_WIREGUARD_CONFIG_SIZE {
        bail!("WireGuard configuration exceeds the {MAX_WIREGUARD_CONFIG_SIZE} byte limit");
    }

    let after_read = file
        .metadata()
        .with_context(|| format!("Failed to re-inspect configuration {}", path.display()))?;
    if after_read.len() != contents.len() as u64 {
        bail!("Source changed while it was being read: {}", path.display());
    }

    #[cfg(unix)]
    {
        let stable_metadata = opened_metadata.dev() == after_read.dev()
            && opened_metadata.ino() == after_read.ino()
            && opened_metadata.len() == after_read.len()
            && opened_metadata.mtime() == after_read.mtime()
            && opened_metadata.mtime_nsec() == after_read.mtime_nsec()
            && opened_metadata.ctime() == after_read.ctime()
            && opened_metadata.ctime_nsec() == after_read.ctime_nsec();
        if !stable_metadata {
            bail!("Source changed while it was being read: {}", path.display());
        }

        let linked_metadata = fs::symlink_metadata(path)
            .with_context(|| format!("Failed to re-inspect configuration {}", path.display()))?;
        if !linked_metadata.file_type().is_file()
            || linked_metadata.dev() != after_read.dev()
            || linked_metadata.ino() != after_read.ino()
        {
            bail!(
                "Source path changed while it was being read: {}",
                path.display()
            );
        }
    }

    Ok((file, contents))
}

#[cfg(test)]
mod tests {
    use super::sort_config_candidates;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    #[test]
    fn candidate_order_is_newest_first_then_path() {
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let new = SystemTime::UNIX_EPOCH + Duration::from_secs(2);
        let mut candidates = vec![
            (Some(old), PathBuf::from("z.conf")),
            (Some(new), PathBuf::from("b.conf")),
            (None, PathBuf::from("unknown.conf")),
            (Some(new), PathBuf::from("a.conf")),
        ];
        sort_config_candidates(&mut candidates);
        assert_eq!(
            candidates
                .into_iter()
                .map(|(_, path)| path)
                .collect::<Vec<_>>(),
            vec![
                PathBuf::from("a.conf"),
                PathBuf::from("b.conf"),
                PathBuf::from("z.conf"),
                PathBuf::from("unknown.conf"),
            ]
        );
    }
}
