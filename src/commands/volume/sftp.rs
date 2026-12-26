use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use colored::Colorize;
use futures_util::{StreamExt, TryStreamExt, stream};
use russh_sftp::{
    client::error::Error as SftpClientError, client::fs::Metadata, protocol::StatusCode,
};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

pub(crate) struct VolumeSftp {
    service_instance_id: String,
    mount_path: String,
    session: Option<russh::client::Handle<VolumeSftpHandler>>,
    sftp: Option<russh_sftp::client::SftpSession>,
    disconnected: Arc<AtomicBool>,
    transfer_concurrency: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct VolumeFileEntry {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) kind: &'static str,
    pub(crate) size: u64,
    pub(crate) modified_at: Option<DateTime<Utc>>,
}

pub(crate) struct VolumeFileTree {
    entries: Vec<VolumeFileEntry>,
}

impl VolumeFileTree {
    fn new(mut entries: Vec<VolumeFileEntry>) -> Self {
        entries.sort_by_key(|entry| entry.name.to_lowercase());
        Self { entries }
    }

    pub(crate) fn entries(&self) -> &[VolumeFileEntry] {
        &self.entries
    }
}

impl fmt::Display for VolumeFileTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const COLUMN_GAP: usize = 2;
        const MAX_WIDTH: usize = 80;

        let names = self
            .entries
            .iter()
            .map(|entry| match entry.kind {
                "directory" => format!("{}/", entry.name),
                _ => entry.name.clone(),
            })
            .collect::<Vec<_>>();
        let name_width = names.iter().map(String::len).max().unwrap_or(0);
        let column_width = name_width + COLUMN_GAP;
        let columns = if column_width == 0 {
            1
        } else {
            (MAX_WIDTH / column_width).max(1)
        };

        for row in self.entries.chunks(columns).zip(names.chunks(columns)) {
            let (entries, names) = row;
            for (index, (entry, name)) in entries.iter().zip(names).enumerate() {
                let styled_name = match entry.kind {
                    "directory" => name.blue().bold().to_string(),
                    "symlink" => name.cyan().to_string(),
                    _ => name.clone(),
                };

                if index + 1 == entries.len() {
                    write!(f, "{styled_name}")?;
                } else {
                    write!(
                        f,
                        "{styled_name:<width$}",
                        width = column_width + styled_name.len() - name.len()
                    )?;
                }
            }
            writeln!(f)?;
        }

        Ok(())
    }
}

#[derive(Debug, Error)]
pub(crate) enum VolumeSftpError {
    #[error(
        "Local path {0} already exists. Use --overwrite (or --override) to replace it, or choose a different LOCAL_PATH."
    )]
    LocalPathExists(PathBuf),
    #[error(
        "Remote path {0} already exists. Use --overwrite to replace it, or choose a different REMOTE_PATH."
    )]
    RemotePathExists(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalOverwritePolicy {
    None,
    Path(PathBuf),
    All,
}

impl LocalOverwritePolicy {
    pub(crate) fn from_bool(overwrite: bool) -> Self {
        if overwrite { Self::All } else { Self::None }
    }

    fn allows(&self, path: &Path) -> bool {
        match self {
            Self::None => false,
            Self::Path(allowed_path) => allowed_path == path,
            Self::All => true,
        }
    }
}

struct VolumeSftpHandler {
    disconnected: Arc<AtomicBool>,
    relay_host: &'static str,
    relay_port: u16,
}

impl VolumeSftpHandler {
    fn new(disconnected: Arc<AtomicBool>, relay_host: &'static str, relay_port: u16) -> Self {
        Self {
            disconnected,
            relay_host,
            relay_port,
        }
    }
}

/// Rejects a local download destination that already exists as a symlink.
///
/// The remote side chooses the bytes; the local tree decides where they land.
/// `create_dir_all` happily accepts a path that resolves through a symlink to a
/// directory, and `File::create` follows a final symlink and truncates its
/// target, so a link planted in the destination — an ordinary Git entry in a
/// shared repo — redirects the write outside the directory the operator chose.
/// Checked with `symlink_metadata` so the link itself is inspected, not what it
/// points at.
async fn reject_symlinked_destination(path: &Path) -> Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => bail!(
            "Local path {} is a symlink. Refusing to write through it — the download would land outside the directory you selected. Remove or rename it and retry.",
            path.display()
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to inspect local path {}", path.display()))
        }
    }
}

/// Creates (or reuses) the local folder a directory download writes into.
async fn prepare_download_root(
    local_path: &Path,
    overwrite_policy: &LocalOverwritePolicy,
) -> Result<()> {
    reject_symlinked_destination(local_path).await?;

    let local_path_exists = tokio::fs::try_exists(local_path).await.with_context(|| {
        format!(
            "Failed to check if local path {} exists",
            local_path.display()
        )
    })?;

    if local_path_exists && !local_path.is_dir() {
        if !overwrite_policy.allows(local_path) {
            return Err(VolumeSftpError::LocalPathExists(local_path.to_path_buf()).into());
        }
        tokio::fs::remove_file(local_path)
            .await
            .with_context(|| format!("Failed to remove local file {}", local_path.display()))?;
    }

    tokio::fs::create_dir_all(local_path)
        .await
        .with_context(|| format!("Failed to create local directory {}", local_path.display()))
}

/// Accepts a server-supplied directory entry name only if it is a single
/// ordinary path component, so joining it onto a local directory cannot escape
/// that directory. Rejects `.` / `..`, anything containing a separator (`/` on
/// every platform, and `\` because Windows treats it as one), absolute and
/// drive-qualified forms, and Windows alternate data streams.
fn safe_local_component(name: &str) -> Option<&str> {
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return None;
    }
    // `C:evil` resolves against the drive's current directory on Windows.
    if name.contains(':') {
        return None;
    }
    Some(name)
}

/// SSH relay endpoint for the current environment (host, port). Tracks the
/// same env switching as `Configs::get_backboard()`; the develop relay
/// listens on 2222.
fn relay_addr() -> (&'static str, u16) {
    let (host, port) = crate::config::Configs::get_ssh_relay();
    (host, port.unwrap_or(22))
}

const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Waits before the second and the third attempt to reach the relay.
const RELAY_CONNECT_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// Runs `connect` until it succeeds, once plus once per entry in `retry_delays`.
/// An attempt that takes longer than `attempt_timeout` counts as failed.
async fn connect_with_retry<T, F>(
    attempt_timeout: Duration,
    retry_delays: &[Duration],
    mut connect: impl FnMut() -> F,
) -> std::io::Result<T>
where
    F: Future<Output = std::io::Result<T>>,
{
    let mut retry_delays = retry_delays.iter();
    loop {
        let error = match tokio::time::timeout(attempt_timeout, connect()).await {
            Ok(Ok(connected)) => return Ok(connected),
            Ok(Err(error)) => error,
            Err(_) => std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("No answer within {attempt_timeout:?}"),
            ),
        };
        match retry_delays.next() {
            Some(delay) => tokio::time::sleep(*delay).await,
            None => return Err(error),
        }
    }
}

pub(crate) const DEFAULT_TRANSFER_CONCURRENCY: usize = 32;
const DOWNLOAD_TRANSFER_BUFFER_SIZE: usize = 2 * 1024 * 1024;
const DIRECTORY_UPLOAD_TRANSFER_BUFFER_SIZE: usize = 2 * 1024 * 1024;
const UPLOAD_TRANSFER_BUFFER_SIZE: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct VolumeTransferProgress {
    pub(crate) current_path: String,
    pub(crate) completed: usize,
    pub(crate) total: usize,
}

pub(crate) type VolumeTransferProgressCallback = Arc<dyn Fn(VolumeTransferProgress) + Send + Sync>;

impl russh::client::Handler for VolumeSftpHandler {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Trust on first use, matching the `StrictHostKeyChecking=accept-new`
        // policy the native `railway ssh` path already uses: record the relay's
        // key the first time we see it, then refuse a key that has changed. An
        // unconditional `Ok(true)` here would mean anything that can answer on
        // the relay's address receives the SFTP session, including the file
        // contents and the credentials embedded in them.
        // A certificate is checked by the key it certifies. The relay presents a raw key.
        let server_public_key = server_public_key.public_key();
        match russh::keys::check_known_hosts(self.relay_host, self.relay_port, &server_public_key) {
            Ok(true) => Ok(true),
            Ok(false) => {
                russh::keys::known_hosts::learn_known_hosts(
                    self.relay_host,
                    self.relay_port,
                    &server_public_key,
                )
                .with_context(|| {
                    format!("Failed to record the host key for {}", self.relay_host)
                })?;
                Ok(true)
            }
            Err(russh::keys::Error::KeyChanged { line }) => bail!(
                "The host key for {} does not match the one recorded in ~/.ssh/known_hosts \
                 (line {line}). This can mean the relay's key was rotated, or that something \
                 is impersonating it. Verify the change before removing that line.",
                self.relay_host,
            ),
            Err(err) => Err(anyhow::Error::new(err).context(format!(
                "Failed to verify the host key for {}",
                self.relay_host
            ))),
        }
    }

    async fn disconnected(
        &mut self,
        reason: russh::client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        self.disconnected.store(true, Ordering::SeqCst);

        match reason {
            russh::client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            russh::client::DisconnectReason::Error(err) => Err(err),
        }
    }
}

impl VolumeSftp {
    pub(crate) fn new(service_instance_id: String, mount_path: String) -> Self {
        Self {
            service_instance_id,
            mount_path,
            session: None,
            sftp: None,
            disconnected: Arc::new(AtomicBool::new(false)),
            transfer_concurrency: DEFAULT_TRANSFER_CONCURRENCY,
        }
    }

    pub(crate) fn set_transfer_concurrency(&mut self, transfer_concurrency: usize) {
        self.transfer_concurrency = transfer_concurrency.max(1);
    }

    pub(crate) async fn connect(&mut self) -> Result<&russh_sftp::client::SftpSession> {
        if self.session.is_none() || self.is_disconnected() {
            self.disconnected.store(false, Ordering::SeqCst);

            let (relay_host, relay_port) = relay_addr();
            // Only the TCP connect is retried: a refused host key or login must fail at once.
            let stream =
                connect_with_retry(RELAY_CONNECT_TIMEOUT, &RELAY_CONNECT_RETRY_DELAYS, || {
                    tokio::net::TcpStream::connect((relay_host, relay_port))
                })
                .await
                .with_context(|| format!("Failed to connect to Railway SFTP at {relay_host}"))?;
            let mut session = russh::client::connect_stream(
                Arc::new(russh::client::Config::default()),
                stream,
                VolumeSftpHandler::new(Arc::clone(&self.disconnected), relay_host, relay_port),
            )
            .await
            .with_context(|| format!("Failed to connect to Railway SFTP at {relay_host}"))?;

            crate::controllers::ssh::authenticate(&mut session, &self.service_instance_id).await?;

            let channel = session
                .channel_open_session()
                .await
                .context("Failed to open SSH session channel")?;

            channel
                .request_subsystem(true, "sftp")
                .await
                .context("Failed to request SFTP subsystem")?;

            let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
                .await
                .context("Failed to initialize SFTP session")?;

            self.session = Some(session);
            self.sftp = Some(sftp);
        }

        self.sftp.as_ref().with_context(|| {
            format!(
                "SFTP session is not connected for service instance {}",
                self.service_instance_id
            )
        })
    }

    pub(crate) async fn download(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        overwrite: bool,
    ) -> Result<PathBuf> {
        if self.stat(remote_path).await?.is_dir() {
            return self.download_dir(remote_path, local_path, overwrite).await;
        }

        self.download_file(remote_path, local_path, overwrite).await
    }

    pub(crate) async fn download_file(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        overwrite: bool,
    ) -> Result<PathBuf> {
        let local_path = Self::download_destination(remote_path, local_path)?;

        match self
            .download_once(remote_path, &local_path, overwrite)
            .await
        {
            Ok(()) => Ok(local_path),
            Err(_err) if self.is_disconnected() => self
                .download_once(remote_path, &local_path, overwrite)
                .await
                .with_context(|| format!("Failed to download {remote_path} after reconnect"))
                .map(|()| local_path),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn download_dir(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        overwrite: bool,
    ) -> Result<PathBuf> {
        self.download_dir_with_progress(remote_path, local_path, overwrite, None)
            .await
    }

    pub(crate) async fn download_dir_with_progress(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        overwrite: bool,
        progress: Option<VolumeTransferProgressCallback>,
    ) -> Result<PathBuf> {
        self.download_dir_with_progress_and_overwrite_policy(
            remote_path,
            local_path,
            LocalOverwritePolicy::from_bool(overwrite),
            progress,
        )
        .await
    }

    pub(crate) async fn download_dir_with_progress_and_overwrite_policy(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        overwrite_policy: LocalOverwritePolicy,
        progress: Option<VolumeTransferProgressCallback>,
    ) -> Result<PathBuf> {
        let local_path = Self::download_destination(remote_path, local_path)?;

        match self
            .download_dir_once(
                remote_path,
                &local_path,
                &overwrite_policy,
                progress.clone(),
            )
            .await
        {
            Ok(()) => Ok(local_path),
            Err(_err) if self.is_disconnected() => self
                .download_dir_once(remote_path, &local_path, &overwrite_policy, progress)
                .await
                .with_context(|| {
                    format!("Failed to download directory {remote_path} after reconnect")
                })
                .map(|()| local_path),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn upload(
        &mut self,
        local_path: &Path,
        remote_path: &str,
        overwrite: bool,
    ) -> Result<String> {
        let local_metadata = tokio::fs::metadata(local_path)
            .await
            .with_context(|| format!("Failed to stat local path {}", local_path.display()))?;

        if local_metadata.is_dir() {
            return self.upload_dir(local_path, remote_path, overwrite).await;
        }

        let remote_path_is_dir = self.remote_path_is_dir(remote_path).await?;
        let remote_path = Self::upload_destination(local_path, remote_path, remote_path_is_dir)?;

        match self.upload_once(local_path, &remote_path, overwrite).await {
            Ok(()) => Ok(remote_path),
            Err(_err) if self.is_disconnected() => self
                .upload_once(local_path, &remote_path, overwrite)
                .await
                .with_context(|| {
                    format!("Failed to upload {} after reconnect", local_path.display())
                })
                .map(|()| remote_path),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn upload_dir(
        &mut self,
        local_path: &Path,
        remote_path: &str,
        overwrite: bool,
    ) -> Result<String> {
        let remote_path_is_dir = self.remote_path_is_dir(remote_path).await?;
        let remote_path = Self::upload_destination(local_path, remote_path, remote_path_is_dir)?;

        match self
            .upload_dir_once(local_path, &remote_path, overwrite)
            .await
        {
            Ok(()) => Ok(remote_path),
            Err(_err) if self.is_disconnected() => self
                .upload_dir_once(local_path, &remote_path, overwrite)
                .await
                .with_context(|| {
                    format!(
                        "Failed to upload directory {} after reconnect",
                        local_path.display()
                    )
                })
                .map(|()| remote_path),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn delete(&mut self, remote_path: &str) -> Result<()> {
        match self.delete_once(remote_path).await {
            Ok(()) => Ok(()),
            Err(_err) if self.is_disconnected() => self
                .delete_once(remote_path)
                .await
                .with_context(|| format!("Failed to delete {remote_path} after reconnect")),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn rename(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        match self.rename_once(old_path, new_path).await {
            Ok(()) => Ok(()),
            Err(_err) if self.is_disconnected() => self
                .rename_once(old_path, new_path)
                .await
                .with_context(|| format!("Failed to rename {old_path} after reconnect")),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn list_files(&mut self, remote_path: &str) -> Result<VolumeFileTree> {
        match self.list_files_once(remote_path).await {
            Ok(entries) => Ok(VolumeFileTree::new(entries)),
            Err(_err) if self.is_disconnected() => self
                .list_files_once(remote_path)
                .await
                .with_context(|| format!("Failed to list {remote_path} after reconnect"))
                .map(VolumeFileTree::new),
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn stat(&mut self, remote_path: &str) -> Result<Metadata> {
        match self.stat_once(remote_path).await {
            Ok(metadata) => Ok(metadata),
            Err(_err) if self.is_disconnected() => self
                .stat_once(remote_path)
                .await
                .with_context(|| format!("Failed to stat {remote_path} after reconnect")),
            Err(err) => Err(err),
        }
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::SeqCst)
            || self
                .session
                .as_ref()
                .is_some_and(russh::client::Handle::is_closed)
    }

    async fn download_once(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        overwrite: bool,
    ) -> Result<()> {
        let remote_path = self.mount_prefixed_path(remote_path);
        let sftp = self.connect().await?;
        Self::download_file_with_sftp(sftp, &remote_path, local_path, overwrite).await
    }

    async fn download_file_with_sftp(
        sftp: &russh_sftp::client::SftpSession,
        remote_path: &str,
        local_path: &Path,
        overwrite: bool,
    ) -> Result<()> {
        let remote_file = sftp
            .open(remote_path)
            .await
            .with_context(|| format!("Failed to open remote file {remote_path}"))?;

        reject_symlinked_destination(local_path).await?;

        let local_path_exists = tokio::fs::try_exists(local_path).await.with_context(|| {
            format!(
                "Failed to check if local file {} exists",
                local_path.display()
            )
        })?;

        if local_path_exists && !overwrite {
            return Err(VolumeSftpError::LocalPathExists(local_path.to_path_buf()).into());
        }

        let local_file = tokio::fs::File::create(local_path)
            .await
            .with_context(|| format!("Failed to create local file {}", local_path.display()))?;

        let mut remote_file =
            tokio::io::BufReader::with_capacity(DOWNLOAD_TRANSFER_BUFFER_SIZE, remote_file);
        let mut local_file =
            tokio::io::BufWriter::with_capacity(DOWNLOAD_TRANSFER_BUFFER_SIZE, local_file);

        tokio::io::copy_buf(&mut remote_file, &mut local_file)
            .await
            .with_context(|| {
                format!(
                    "Failed to copy remote file {remote_path} to local file {}",
                    local_path.display()
                )
            })?;
        local_file
            .flush()
            .await
            .with_context(|| format!("Failed to flush local file {}", local_path.display()))?;

        Ok(())
    }

    async fn upload_once(
        &mut self,
        local_path: &Path,
        remote_path: &str,
        overwrite: bool,
    ) -> Result<()> {
        let remote_path = self.mount_prefixed_path(remote_path);

        if let Some(parent) = Self::parent_remote_path(&remote_path) {
            self.create_remote_dir(&parent, true).await?;
        }

        let sftp = self.connect().await?;
        Self::upload_file_with_sftp(
            sftp,
            local_path,
            &remote_path,
            overwrite,
            UPLOAD_TRANSFER_BUFFER_SIZE,
        )
        .await
    }

    async fn upload_file_with_sftp(
        sftp: &russh_sftp::client::SftpSession,
        local_path: &Path,
        remote_path: &str,
        overwrite: bool,
        buffer_size: usize,
    ) -> Result<()> {
        let remote_path_exists = Self::remote_path_exists(sftp, remote_path)
            .await
            .with_context(|| format!("Failed to check if remote file {remote_path} exists"))?;

        if remote_path_exists && !overwrite {
            return Err(VolumeSftpError::RemotePathExists(remote_path.to_string()).into());
        }

        let local_file = tokio::fs::File::open(local_path)
            .await
            .with_context(|| format!("Failed to open local file {}", local_path.display()))?;
        let mut remote_file = sftp
            .create(remote_path)
            .await
            .with_context(|| format!("Failed to create remote file {remote_path}"))?;

        let mut local_file = tokio::io::BufReader::with_capacity(buffer_size, local_file);

        tokio::io::copy_buf(&mut local_file, &mut remote_file)
            .await
            .with_context(|| {
                format!(
                    "Failed to copy local file {} to remote file {remote_path}",
                    local_path.display()
                )
            })?;
        remote_file
            .flush()
            .await
            .with_context(|| format!("Failed to flush remote file {remote_path}"))?;

        Ok(())
    }

    async fn download_dir_once(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        overwrite_policy: &LocalOverwritePolicy,
        progress: Option<VolumeTransferProgressCallback>,
    ) -> Result<()> {
        prepare_download_root(local_path, overwrite_policy).await?;

        let mut pending = vec![(remote_path.to_string(), local_path.to_path_buf())];
        let mut files = Vec::new();

        while let Some((remote_dir, local_dir)) = pending.pop() {
            for entry in self.list_files_once(&remote_dir).await? {
                // `entry.name` is chosen by whatever is answering as the SFTP
                // server. `Path::join` resolves `..` lexically and lets an
                // absolute or drive-qualified name replace the destination
                // outright, so the name has to be a single ordinary component
                // before it is joined onto a local path.
                let local_entry_path = match safe_local_component(&entry.name) {
                    Some(name) => local_dir.join(name),
                    None => bail!(
                        "Remote directory listing contained an unsafe filename {:?} under {}. \
                         Refusing to write outside the download directory.",
                        entry.name,
                        remote_dir
                    ),
                };

                if entry.kind == "directory" {
                    reject_symlinked_destination(&local_entry_path).await?;
                    tokio::fs::create_dir_all(&local_entry_path)
                        .await
                        .with_context(|| {
                            format!(
                                "Failed to create local directory {}",
                                local_entry_path.display()
                            )
                        })?;
                    pending.push((entry.path, local_entry_path));
                } else {
                    files.push((
                        entry.path.clone(),
                        self.mount_prefixed_path(&entry.path),
                        local_entry_path,
                    ));
                }
            }
        }

        if let LocalOverwritePolicy::Path(overwrite_path) = overwrite_policy {
            files.sort_by_key(|(_, _, local_file)| local_file != overwrite_path);
        }

        if !files.is_empty() {
            let total = files.len();
            let completed = Arc::new(AtomicUsize::new(0));
            let concurrency = if matches!(overwrite_policy, LocalOverwritePolicy::Path(_)) {
                1
            } else {
                self.transfer_concurrency
            };
            let sftp = self.connect().await?;

            stream::iter(files)
                .map(|(display_remote_file, remote_file, local_file)| {
                    let completed = Arc::clone(&completed);
                    let progress = progress.clone();
                    let overwrite = overwrite_policy.allows(&local_file);

                    async move {
                        if let Some(progress) = &progress {
                            progress(VolumeTransferProgress {
                                current_path: display_remote_file.clone(),
                                completed: completed.load(Ordering::SeqCst),
                                total,
                            });
                        }

                        Self::download_file_with_sftp(sftp, &remote_file, &local_file, overwrite)
                            .await?;

                        let completed = completed.fetch_add(1, Ordering::SeqCst) + 1;
                        if let Some(progress) = &progress {
                            progress(VolumeTransferProgress {
                                current_path: display_remote_file,
                                completed,
                                total,
                            });
                        }

                        Ok::<(), anyhow::Error>(())
                    }
                })
                .buffer_unordered(concurrency)
                .try_collect::<Vec<_>>()
                .await?;
        }

        Ok(())
    }

    async fn upload_dir_once(
        &mut self,
        local_path: &Path,
        remote_path: &str,
        overwrite: bool,
    ) -> Result<()> {
        self.create_remote_dir(remote_path, overwrite).await?;

        let mut pending = vec![(local_path.to_path_buf(), remote_path.to_string())];
        let mut files = Vec::new();

        while let Some((local_dir, remote_dir)) = pending.pop() {
            let mut entries = tokio::fs::read_dir(&local_dir).await.with_context(|| {
                format!("Failed to read local directory {}", local_dir.display())
            })?;

            while let Some(entry) = entries.next_entry().await.with_context(|| {
                format!(
                    "Failed to read local directory entry in {}",
                    local_dir.display()
                )
            })? {
                let local_entry_path = entry.path();
                let name = entry.file_name().into_string().map_err(|name| {
                    anyhow!(
                        "Could not infer a remote filename from local path {}",
                        PathBuf::from(name).display()
                    )
                })?;
                let remote_entry_path = Self::join_remote_path(&remote_dir, &name);
                let file_type = entry.file_type().await.with_context(|| {
                    format!(
                        "Failed to read local file type for {}",
                        local_entry_path.display()
                    )
                })?;

                if file_type.is_dir() {
                    self.create_remote_dir(&remote_entry_path, overwrite)
                        .await?;
                    pending.push((local_entry_path, remote_entry_path));
                } else {
                    files.push((
                        local_entry_path,
                        self.mount_prefixed_path(&remote_entry_path),
                    ));
                }
            }
        }

        if !files.is_empty() {
            let concurrency = self.transfer_concurrency;
            let sftp = self.connect().await?;

            stream::iter(files)
                .map(|(local_file, remote_file)| async move {
                    Self::upload_file_with_sftp(
                        sftp,
                        &local_file,
                        &remote_file,
                        overwrite,
                        DIRECTORY_UPLOAD_TRANSFER_BUFFER_SIZE,
                    )
                    .await
                })
                .buffer_unordered(concurrency)
                .try_collect::<Vec<_>>()
                .await?;
        }

        Ok(())
    }

    async fn create_remote_dir(&mut self, remote_path: &str, overwrite: bool) -> Result<()> {
        let remote_path = self.mount_prefixed_path(remote_path);
        let sftp = self.connect().await?;
        let remote_path_exists = Self::remote_path_exists(sftp, &remote_path)
            .await
            .with_context(|| format!("Failed to check if remote directory {remote_path} exists"))?;

        if remote_path_exists {
            if overwrite {
                return Ok(());
            }
            return Err(VolumeSftpError::RemotePathExists(remote_path).into());
        }

        sftp.create_dir(&remote_path)
            .await
            .with_context(|| format!("Failed to create remote directory {remote_path}"))?;

        Ok(())
    }

    async fn remote_path_exists(
        sftp: &russh_sftp::client::SftpSession,
        remote_path: &str,
    ) -> Result<bool, SftpClientError> {
        match sftp.try_exists(remote_path).await {
            Ok(exists) => Ok(exists),
            Err(err) if Self::is_not_found_status(&err) => Ok(false),
            Err(err) => Err(err),
        }
    }

    async fn remote_path_is_dir(&mut self, remote_path: &str) -> Result<bool> {
        let mounted_remote_path = self.mount_prefixed_path(remote_path);
        let sftp = self.connect().await?;

        match sftp.metadata(&mounted_remote_path).await {
            Ok(metadata) => Ok(metadata.is_dir()),
            Err(err) if Self::is_not_found_status(&err) => Ok(false),
            Err(err) => Err(err)
                .with_context(|| format!("Failed to stat remote path {mounted_remote_path}")),
        }
    }

    fn is_not_found_status(err: &SftpClientError) -> bool {
        matches!(
            err,
            SftpClientError::Status(status)
                if status.status_code == StatusCode::NoSuchFile
                    || (status.status_code == StatusCode::Failure
                        && status
                            .error_message
                            .to_lowercase()
                            .contains("no such file or directory"))
        )
    }

    async fn delete_once(&mut self, remote_path: &str) -> Result<()> {
        if self.remote_path_is_dir(remote_path).await? {
            return self.delete_dir_once(remote_path).await;
        }

        self.delete_file_once(remote_path).await
    }

    async fn delete_dir_once(&mut self, remote_path: &str) -> Result<()> {
        let mut pending = vec![remote_path.to_string()];
        let mut files = Vec::new();
        let mut dirs = Vec::new();

        while let Some(remote_dir) = pending.pop() {
            dirs.push(remote_dir.clone());

            for entry in self.list_files_once(&remote_dir).await? {
                if entry.kind == "directory" {
                    pending.push(entry.path);
                } else {
                    files.push(entry.path);
                }
            }
        }

        for file in files {
            self.delete_file_once(&file).await?;
        }

        for dir in dirs.into_iter().rev() {
            self.remove_empty_dir_once(&dir).await?;
        }

        Ok(())
    }

    async fn delete_file_once(&mut self, remote_path: &str) -> Result<()> {
        let remote_path = self.mount_prefixed_path(remote_path);
        let sftp = self.connect().await?;
        sftp.remove_file(&remote_path)
            .await
            .with_context(|| format!("Failed to delete remote file {remote_path}"))?;

        Ok(())
    }

    async fn remove_empty_dir_once(&mut self, remote_path: &str) -> Result<()> {
        let remote_path = self.mount_prefixed_path(remote_path);
        let sftp = self.connect().await?;
        sftp.remove_dir(&remote_path)
            .await
            .with_context(|| format!("Failed to delete remote directory {remote_path}"))?;

        Ok(())
    }

    async fn rename_once(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        let old_path = self.mount_prefixed_path(old_path);
        let new_path = self.mount_prefixed_path(new_path);
        let sftp = self.connect().await?;
        sftp.rename(&old_path, &new_path)
            .await
            .with_context(|| format!("Failed to rename remote file {old_path} to {new_path}"))?;

        Ok(())
    }

    async fn list_files_once(&mut self, remote_path: &str) -> Result<Vec<VolumeFileEntry>> {
        let mounted_remote_path = self.mount_prefixed_path(remote_path);
        let sftp = self.connect().await?;
        let entries = sftp
            .read_dir(&mounted_remote_path)
            .await
            .with_context(|| format!("Failed to list remote directory {mounted_remote_path}"))?
            .map(|entry| {
                let metadata = entry.metadata();
                let name = entry.file_name();
                VolumeFileEntry {
                    path: Self::join_remote_path(remote_path, &name),
                    name,
                    kind: match metadata {
                        _ if metadata.is_dir() => "directory",
                        _ if metadata.is_regular() => "file",
                        _ if metadata.is_symlink() => "symlink",
                        _ => "other",
                    },
                    size: metadata.len(),
                    modified_at: metadata.modified().ok().map(DateTime::<Utc>::from),
                }
            })
            .collect();

        Ok(entries)
    }

    async fn stat_once(&mut self, remote_path: &str) -> Result<Metadata> {
        let remote_path = self.mount_prefixed_path(remote_path);
        let sftp = self.connect().await?;
        sftp.metadata(&remote_path)
            .await
            .with_context(|| format!("Failed to stat remote path {remote_path}"))
    }

    fn join_remote_path(parent: &str, name: &str) -> String {
        let parent = parent.trim_end_matches('/');
        if parent.is_empty() || parent == "/" {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        }
    }

    fn parent_remote_path(path: &str) -> Option<String> {
        let path = path.trim_end_matches('/');
        let (parent, _) = path.rsplit_once('/')?;
        if parent.is_empty() {
            None
        } else {
            Some(parent.to_string())
        }
    }

    // crazy that Rust has no std library that handles UnixPaths exclusively
    fn mount_prefixed_path(&self, path: &str) -> String {
        let mount_path = self.mount_path.trim_end_matches('/');
        if mount_path.is_empty() || mount_path == "/" {
            return format!("/{}", path.trim_start_matches('/'));
        }

        if path == mount_path
            || path
                .strip_prefix(mount_path)
                .is_some_and(|suffix| suffix.starts_with('/'))
        {
            return path.to_string();
        }

        let path = path.trim_start_matches('/');
        if path.is_empty() {
            mount_path.to_string()
        } else {
            format!("{mount_path}/{path}")
        }
    }

    // When downloading to a directory, infer the filename from the remote path.
    // Example: downloading /data/app.log into ./logs/ writes ./logs/app.log.
    fn download_destination(remote_path: &str, local_path: &Path) -> Result<PathBuf> {
        if !local_path.is_dir() {
            Ok(local_path.to_path_buf())
        } else {
            let filename = remote_path
                .rsplit('/')
                .find(|segment| !segment.is_empty())
                .and_then(safe_local_component)
                .ok_or_else(|| anyhow!("Could not infer a local filename from {remote_path}"))?;
            Ok(local_path.join(filename))
        }
    }

    // When uploading to a directory, infer the filename from the local path.
    // Example: uploading ./app.log into /data/ writes /data/app.log.
    fn upload_destination(
        local_path: &Path,
        remote_path: &str,
        remote_path_is_dir: bool,
    ) -> Result<String> {
        if !remote_path.ends_with('/') && !remote_path_is_dir {
            Ok(remote_path.to_string())
        } else {
            let filename = local_path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    anyhow!(
                        "Could not infer a remote filename from local path {}",
                        local_path.display()
                    )
                })?;
            Ok(Self::join_remote_path(remote_path, filename))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_DELAYS: [Duration; 2] = [Duration::ZERO; 2];

    #[tokio::test]
    async fn connect_with_retry_recovers_from_a_failed_attempt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut attempts = 0;

        let stream = connect_with_retry(Duration::from_secs(5), &NO_DELAYS, || {
            attempts += 1;
            let fail = attempts == 1;
            async move {
                if fail {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                tokio::net::TcpStream::connect(addr).await
            }
        })
        .await
        .unwrap();

        assert_eq!(stream.peer_addr().unwrap(), addr);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn connect_with_retry_returns_the_last_error() {
        let mut attempts = 0;

        let error = connect_with_retry(Duration::from_secs(5), &NO_DELAYS, || {
            attempts += 1;
            let attempt = attempts;
            async move { Err::<(), _>(std::io::Error::other(format!("attempt {attempt}"))) }
        })
        .await
        .unwrap_err();

        assert_eq!(error.to_string(), "attempt 3");
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn connect_with_retry_ends_a_stalled_attempt() {
        let mut attempts = 0;

        let connected = connect_with_retry(Duration::from_millis(20), &NO_DELAYS, || {
            attempts += 1;
            let stall = attempts == 1;
            async move {
                if stall {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        })
        .await;

        assert!(connected.is_ok());
        assert_eq!(attempts, 2);
    }

    #[test]
    fn upload_destination_uses_exact_path_when_remote_is_not_directory() {
        assert_eq!(
            VolumeSftp::upload_destination(Path::new("dump.sql"), "/backups/dump.sql", false)
                .unwrap(),
            "/backups/dump.sql"
        );
    }

    #[test]
    fn upload_destination_appends_filename_for_trailing_slash() {
        assert_eq!(
            VolumeSftp::upload_destination(Path::new("dump.sql"), "/backups/", false).unwrap(),
            "/backups/dump.sql"
        );
    }

    #[test]
    fn upload_destination_appends_filename_for_existing_remote_directory_without_slash() {
        assert_eq!(
            VolumeSftp::upload_destination(Path::new("dump.sql"), "/backups", true).unwrap(),
            "/backups/dump.sql"
        );
    }

    #[test]
    fn download_destination_uses_the_remote_name_inside_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            VolumeSftp::download_destination("/data/app.log", dir.path()).unwrap(),
            dir.path().join("app.log")
        );
        assert_eq!(
            VolumeSftp::download_destination("/data/logs/", dir.path()).unwrap(),
            dir.path().join("logs")
        );
    }

    #[test]
    fn download_destination_rejects_names_that_are_not_a_single_component() {
        let dir = tempfile::tempdir().unwrap();
        for remote in ["/data/..", "/data/..\\app.log", "/data/C:app.log"] {
            assert!(
                VolumeSftp::download_destination(remote, dir.path()).is_err(),
                "should reject {remote:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_a_symlinked_download_destination() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let link = root.path().join("download").join("export");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert!(reject_symlinked_destination(&link).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_a_symlinked_file_destination() {
        let root = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim.txt");
        std::fs::write(&victim, "baseline").unwrap();
        let link = root.path().join("payload.txt");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        assert!(reject_symlinked_destination(&link).await.is_err());
        // The link is refused, not followed — the target is untouched.
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "baseline");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn folder_download_refuses_a_linked_root() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.path().join("export");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let policy = LocalOverwritePolicy::from_bool(false);
        assert!(prepare_download_root(&link, &policy).await.is_err());

        let fresh = root.path().join("fresh");
        prepare_download_root(&fresh, &policy).await.unwrap();
        assert!(fresh.is_dir());
    }

    #[tokio::test]
    async fn allows_missing_and_ordinary_destinations() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("not-there.txt");
        assert!(reject_symlinked_destination(&missing).await.is_ok());

        let real = root.path().join("real.txt");
        std::fs::write(&real, "x").unwrap();
        assert!(reject_symlinked_destination(&real).await.is_ok());

        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        assert!(reject_symlinked_destination(&dir).await.is_ok());
    }

    #[test]
    fn safe_local_component_accepts_ordinary_names() {
        assert_eq!(safe_local_component("dump.sql"), Some("dump.sql"));
        assert_eq!(safe_local_component(".env"), Some(".env"));
        assert_eq!(safe_local_component("..hidden"), Some("..hidden"));
        assert_eq!(safe_local_component("a b.txt"), Some("a b.txt"));
    }

    #[test]
    fn safe_local_component_rejects_traversal_and_separators() {
        for name in [
            "..",
            ".",
            "",
            "../../.ssh/authorized_keys",
            "../evil",
            "sub/dir",
            "..\\evil",
            "sub\\dir",
            "/etc/passwd",
            "C:\\Windows\\System32\\evil.dll",
            "C:evil",
            "file.txt:stream",
            "nul\0byte",
        ] {
            assert_eq!(safe_local_component(name), None, "should reject {name:?}");
        }
    }
}
