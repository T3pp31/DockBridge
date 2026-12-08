use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{
    error::Error,
    fs::{File, Metadata, ReadDir},
    rawsession::{Limits, SftpResult},
    RawSftpSession,
};
use crate::{
    client::Config,
    extensions::{self, Statvfs},
    protocol::{FileAttributes, OpenFlags, StatusCode},
};

/// Default cap for entries collected by one directory listing.
///
/// This keeps a malicious server from streaming an unbounded sequence of
/// READDIR batches while preserving compatibility with very large directories.
const DEFAULT_MAX_DIRECTORY_ENTRIES: usize = 100_000;

/// Default cap for retained filename, user, and group bytes in one listing.
///
/// Packet-size limits do not prevent many small packets from accumulating
/// unbounded attacker-controlled strings, so entry metadata has its own total.
const DEFAULT_MAX_DIRECTORY_METADATA_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Features {
    pub hardlink: bool,
    pub fsync: bool,
    pub statvfs: bool,
    pub expand_path: bool,
    pub posix_rename: bool,
    pub limits: Option<Limits>,
    pub max_concurrent_writes: usize,
    pub max_packet_len: u32,
}

/// High-level SFTP implementation for easy interaction with a remote file system.
/// Contains most methods similar to the native [filesystem](std::fs)
pub struct SftpSession {
    session: Arc<RawSftpSession>,
    features: Features,
}

impl SftpSession {
    /// Creates a new session by initializing the protocol and extensions
    pub async fn new<S>(stream: S) -> SftpResult<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::new_with_config(stream, Config::default()).await
    }

    /// Creates a new session with custom configuration
    pub async fn new_with_config<S>(stream: S, cfg: Config) -> SftpResult<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let max_concurrent_writes = cfg.max_concurrent_writes;
        let max_packet_len = cfg.max_packet_len;
        let mut session = RawSftpSession::new_with_config(stream, cfg);

        let version = session.init().await?;
        let has_extension = |name, ver| version.extensions.get(name).is_some_and(|v| v == ver);

        let mut features = Features {
            hardlink: has_extension(extensions::HARDLINK, "1"),
            fsync: has_extension(extensions::FSYNC, "1"),
            statvfs: has_extension(extensions::STATVFS, "2"),
            expand_path: has_extension(extensions::EXPAND_PATH, "1"),
            posix_rename: has_extension(extensions::POSIX_RENAME, "1"),
            limits: None,
            max_concurrent_writes,
            max_packet_len,
        };

        if has_extension(extensions::LIMITS, "1") {
            let limits = Limits::from(session.limits().await?);
            session.set_limits(limits);
            features.limits = Some(limits);
            if let Some(plen) = limits.packet_len {
                features.max_packet_len = (plen as u32).min(max_packet_len);
            }
        }

        Ok(Self {
            session: Arc::new(session),
            features,
        })
    }

    /// Set the maximum response time in seconds.
    /// Default: 10 seconds
    pub fn set_timeout(&self, secs: u64) {
        self.session.set_timeout(secs);
    }

    /// Closes the inner channel stream.
    pub async fn close(&self) -> SftpResult<()> {
        self.session.close_session()
    }

    /// Attempts to open a file in read-only mode.
    pub async fn open<T: Into<String>>(&self, filename: T) -> SftpResult<File> {
        self.open_with_flags(filename, OpenFlags::READ).await
    }

    /// Opens a file in write-only mode.
    ///
    /// This function will create a file if it does not exist, and will truncate it if it does.
    pub async fn create<T: Into<String>>(&self, filename: T) -> SftpResult<File> {
        self.open_with_flags(
            filename,
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
        )
        .await
    }

    /// Attempts to open or create the file in the specified mode
    pub async fn open_with_flags<T: Into<String>>(
        &self,
        filename: T,
        flags: OpenFlags,
    ) -> SftpResult<File> {
        self.open_with_flags_and_attributes(filename, flags, FileAttributes::empty())
            .await
    }

    /// Attempts to open or create the file in the specified mode and with specified file attributes
    pub async fn open_with_flags_and_attributes<T: Into<String>>(
        &self,
        filename: T,
        flags: OpenFlags,
        attributes: FileAttributes,
    ) -> SftpResult<File> {
        let handle = self.session.open(filename, flags, attributes).await?.handle;
        Ok(File::new(self.session.clone(), handle, self.features))
    }

    /// Requests the remote party for the absolute from the relative path.
    pub async fn canonicalize<T: Into<String>>(&self, path: T) -> SftpResult<String> {
        let name = self.session.realpath(path).await?;
        match name.files.first() {
            Some(file) => Ok(file.filename.to_owned()),
            None => Err(Error::UnexpectedBehavior("no file".to_owned())),
        }
    }

    /// Creates a new empty directory.
    pub async fn create_dir<T: Into<String>>(&self, path: T) -> SftpResult<()> {
        self.session
            .mkdir(path, FileAttributes::empty())
            .await
            .map(|_| ())
    }

    /// Reads the contents of a file located at the specified path to the end.
    pub async fn read<P: Into<String>>(&self, path: P) -> SftpResult<Vec<u8>> {
        let mut file = self.open(path).await?;
        let mut buffer = Vec::new();

        file.read_to_end(&mut buffer).await?;

        Ok(buffer)
    }

    /// Writes the contents to a file whose path is specified.
    pub async fn write<P: Into<String>>(&self, path: P, data: &[u8]) -> SftpResult<()> {
        let mut file = self.open_with_flags(path, OpenFlags::WRITE).await?;
        file.write_all(data).await?;
        Ok(())
    }

    /// Checks a file or folder exists at the specified path
    pub async fn try_exists<P: Into<String>>(&self, path: P) -> SftpResult<bool> {
        match self.metadata(path).await {
            Ok(_) => Ok(true),
            Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Returns an iterator over the entries within a directory.
    ///
    /// At most 100,000 raw entries and 16 MiB of retained entry metadata are
    /// collected. Use [`SftpSession::read_dir_with_limit`] for a different
    /// bound. The iteration order is unspecified; sort entries when a stable
    /// order is required.
    pub async fn read_dir<P: Into<String>>(&self, path: P) -> SftpResult<ReadDir> {
        self.read_dir_with_limit(
            path,
            DEFAULT_MAX_DIRECTORY_ENTRIES,
            DEFAULT_MAX_DIRECTORY_METADATA_BYTES,
        )
        .await
    }

    /// Reads a remote directory while bounding the memory held for its entries.
    ///
    /// `max_entries` counts raw entries returned by the server, including `.`
    /// and `..`. `max_metadata_bytes` bounds the retained filename, user, and
    /// group strings. When either limit is exceeded the directory handle is
    /// closed best-effort and a directory-listing error is returned instead of
    /// continuing an unbounded read.
    pub async fn read_dir_with_limit<P: Into<String>>(
        &self,
        path: P,
        max_entries: usize,
        max_metadata_bytes: usize,
    ) -> SftpResult<ReadDir> {
        let path: String = path.into();
        let parent = Arc::from(path.as_str());

        let handle = self.session.opendir(path).await?.handle;
        let mut batches = vec![];
        let mut entry_count = 0usize;
        let mut metadata_bytes = 0usize;

        loop {
            match self.session.readdir(handle.as_str()).await {
                Ok(name) => {
                    entry_count = entry_count.saturating_add(name.files.len());
                    if entry_count > max_entries {
                        let _ = self.session.close(handle).await;
                        return Err(Error::DirectoryListingEntriesExceeded { max_entries });
                    }

                    let batch_metadata_bytes = name.files.iter().fold(0usize, |total, file| {
                        total
                            .saturating_add(file.filename.len())
                            .saturating_add(file.attrs.user.as_deref().map_or(0, str::len))
                            .saturating_add(file.attrs.group.as_deref().map_or(0, str::len))
                    });
                    metadata_bytes = metadata_bytes.saturating_add(batch_metadata_bytes);
                    if metadata_bytes > max_metadata_bytes {
                        let _ = self.session.close(handle).await;
                        return Err(Error::DirectoryListingMetadataBytesExceeded {
                            max_metadata_bytes,
                        });
                    }

                    let batch = name
                        .files
                        .into_iter()
                        .map(|f| (f.filename, f.attrs))
                        .collect::<Vec<_>>();
                    batches.push(batch);
                }
                Err(Error::Status(status)) if status.status_code == StatusCode::Eof => break,
                Err(err) => {
                    let _ = self.session.close(handle).await;
                    return Err(err);
                }
            }
        }

        self.session.close(handle).await?;

        // Upstream prepended every new batch to the accumulated entries. Keep
        // that externally visible order without copying the full accumulation
        // for every batch.
        let files = batches.into_iter().rev().flatten().collect::<Vec<_>>();
        Ok(ReadDir {
            parent,
            entries: files.into(),
        })
    }

    /// Reads a symbolic link, returning the file that the link points to.
    pub async fn read_link<P: Into<String>>(&self, path: P) -> SftpResult<String> {
        let name = self.session.readlink(path).await?;
        match name.files.first() {
            Some(file) => Ok(file.filename.to_owned()),
            None => Err(Error::UnexpectedBehavior("no file".to_owned())),
        }
    }

    /// Removes the specified folder.
    pub async fn remove_dir<P: Into<String>>(&self, path: P) -> SftpResult<()> {
        self.session.rmdir(path).await.map(|_| ())
    }

    /// Removes the specified file.
    pub async fn remove_file<T: Into<String>>(&self, filename: T) -> SftpResult<()> {
        self.session.remove(filename).await.map(|_| ())
    }

    /// Rename a file or directory to a new name.
    pub async fn rename<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<()>
    where
        O: Into<String>,
        N: Into<String>,
    {
        self.session.rename(oldpath, newpath).await.map(|_| ())
    }

    /// Creates a symlink of the specified target.
    pub async fn symlink<P, T>(&self, path: P, target: T) -> SftpResult<()>
    where
        P: Into<String>,
        T: Into<String>,
    {
        self.session.symlink(path, target).await.map(|_| ())
    }

    /// Queries metadata about the remote file.
    pub async fn metadata<P: Into<String>>(&self, path: P) -> SftpResult<Metadata> {
        Ok(self.session.stat(path).await?.attrs)
    }

    /// Sets metadata for a remote file.
    pub async fn set_metadata<P: Into<String>>(
        &self,
        path: P,
        metadata: Metadata,
    ) -> Result<(), Error> {
        self.session.setstat(path, metadata).await.map(|_| ())
    }

    pub async fn symlink_metadata<P: Into<String>>(&self, path: P) -> SftpResult<Metadata> {
        Ok(self.session.lstat(path).await?.attrs)
    }

    pub async fn hardlink<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<bool>
    where
        O: Into<String>,
        N: Into<String>,
    {
        if !self.features.hardlink {
            return Ok(false);
        }

        self.session.hardlink(oldpath, newpath).await.map(|_| true)
    }

    /// Atomically replaces `newpath` with `oldpath` via the
    /// `posix-rename@openssh.com` extension. Unlike a plain rename, this
    /// succeeds when `newpath` already exists as a regular file.
    /// Returns `Ok(false)` if the remote SFTP server does not support
    /// `posix-rename@openssh.com` extension v1.
    pub async fn posix_rename<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<bool>
    where
        O: Into<String>,
        N: Into<String>,
    {
        if !self.features.posix_rename {
            return Ok(false);
        }

        self.session
            .posix_rename(oldpath, newpath)
            .await
            .map(|_| true)
    }

    /// Performs a statvfs on the remote file system path.
    /// Returns `Ok(None)` if the remote SFTP server does not support `statvfs@openssh.com` extension v2.
    pub async fn fs_info<P: Into<String>>(&self, path: P) -> SftpResult<Option<Statvfs>> {
        if !self.features.statvfs {
            return Ok(None);
        }

        self.session.statvfs(path).await.map(Some)
    }

    /// Expands a `~`/`~user`-prefixed or relative path and returns its canonicalized absolute form.
    /// Returns `Ok(None)` if the remote SFTP server does not support `expand-path@openssh.com` extension v1.
    pub async fn expand_path<P: Into<String>>(&self, path: P) -> SftpResult<Option<String>> {
        if !self.features.expand_path {
            return Ok(None);
        }

        let name = self.session.expand_path(path).await?;
        match name.files.first() {
            Some(file) => Ok(Some(file.filename.to_owned())),
            None => Err(Error::UnexpectedBehavior("no file".to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use super::*;
    use crate::{
        protocol::{File as WireFile, Handle, Name, Status},
        server,
    };

    struct EntriesHandler {
        entries_per_batch: usize,
        batches_before_eof: Option<usize>,
        failure_after_batches: Option<usize>,
        filename_len: Option<usize>,
        next_batch: usize,
        close_calls: Arc<AtomicUsize>,
    }

    impl server::Handler for EntriesHandler {
        type Error = StatusCode;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }

        async fn opendir(&mut self, id: u32, _path: String) -> Result<Handle, Self::Error> {
            Ok(Handle {
                id,
                handle: "directory".to_string(),
            })
        }

        async fn readdir(&mut self, id: u32, _handle: String) -> Result<Name, Self::Error> {
            if self
                .batches_before_eof
                .is_some_and(|batches| self.next_batch >= batches)
            {
                return Err(StatusCode::Eof);
            }
            if self
                .failure_after_batches
                .is_some_and(|batches| self.next_batch >= batches)
            {
                return Err(StatusCode::Failure);
            }

            let batch = self.next_batch;
            self.next_batch += 1;
            let files = (0..self.entries_per_batch)
                .map(|index| {
                    let filename = self.filename_len.map_or_else(
                        || format!("entry-{}-{}", batch, index),
                        |len| "e".repeat(len),
                    );
                    WireFile::new(filename, FileAttributes::default())
                })
                .collect();
            Ok(Name { id, files })
        }

        async fn close(&mut self, id: u32, _handle: String) -> Result<Status, Self::Error> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: "en".to_string(),
            })
        }
    }

    async fn client_and_server(
        entries_per_batch: usize,
        batches_before_eof: Option<usize>,
        failure_after_batches: Option<usize>,
        filename_len: Option<usize>,
    ) -> (SftpSession, Arc<AtomicUsize>) {
        let close_calls = Arc::new(AtomicUsize::new(0));
        let (client_stream, server_stream) = tokio::io::duplex(1 << 20);
        server::run(
            server_stream,
            EntriesHandler {
                entries_per_batch,
                batches_before_eof,
                failure_after_batches,
                filename_len,
                next_batch: 0,
                close_calls: Arc::clone(&close_calls),
            },
        )
        .await;
        let client = SftpSession::new(client_stream).await.unwrap();
        (client, close_calls)
    }

    #[tokio::test]
    async fn read_dir_with_limit_rejects_entries_above_limit_and_closes_handle() {
        let (client, close_calls) = client_and_server(2, None, None, None).await;

        let result = client
            .read_dir_with_limit("/", 3, DEFAULT_MAX_DIRECTORY_METADATA_BYTES)
            .await;

        assert!(matches!(
            result,
            Err(Error::DirectoryListingEntriesExceeded { max_entries: 3 })
        ));
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn read_dir_with_limit_rejects_excess_retained_metadata_bytes() {
        let (client, close_calls) = client_and_server(1, None, None, Some(8)).await;

        let result = client.read_dir_with_limit("/", 100, 15).await;

        assert!(matches!(
            result,
            Err(Error::DirectoryListingMetadataBytesExceeded {
                max_metadata_bytes: 15
            })
        ));
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn read_dir_with_limit_accepts_entries_at_limit_in_upstream_order() {
        let (client, close_calls) = client_and_server(2, Some(2), None, None).await;

        let entries = client
            .read_dir_with_limit("/", 4, DEFAULT_MAX_DIRECTORY_METADATA_BYTES)
            .await
            .unwrap();

        let names = entries.map(|entry| entry.file_name()).collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["entry-1-0", "entry-1-1", "entry-0-0", "entry-0-1"]
        );
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn read_dir_applies_default_entry_limit() {
        let (client, close_calls) = client_and_server(1_000, None, None, None).await;

        let result = client.read_dir("/").await;

        assert!(matches!(
            result,
            Err(Error::DirectoryListingEntriesExceeded {
                max_entries: DEFAULT_MAX_DIRECTORY_ENTRIES
            })
        ));
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn read_dir_closes_handle_after_non_eof_readdir_error() {
        let (client, close_calls) = client_and_server(1, None, Some(1), None).await;

        let result = client
            .read_dir_with_limit("/", 10, DEFAULT_MAX_DIRECTORY_METADATA_BYTES)
            .await;

        assert!(matches!(
            result,
            Err(Error::Status(ref status)) if status.status_code == StatusCode::Failure
        ));
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }
}
