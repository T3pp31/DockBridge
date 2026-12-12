use std::{future::Future, io};

use russh_sftp::client::fs::{File as RemoteFileHandle, OwnedChunkWriter};
use tokio_util::sync::CancellationToken;

use crate::config::{
    clamp_transfer_chunk_size, clamp_transfer_download_pipeline_depth,
    DEFAULT_TRANSFER_CHUNK_SIZE_BYTES,
};

/// Error returned when a pipelined download flow fails.
#[derive(Debug)]
pub(super) enum DownloadFlowError {
    /// The transfer was cancelled by the caller.
    Cancelled,
    /// Writing the downloaded bytes failed locally.
    Write(String),
}

impl DownloadFlowError {
    /// Wraps a local write `io::Error` as `ErrorKind::Other` so cancellation
    /// (tracked on the writer flag, not by kind) cannot be confused with it.
    fn err_from_io(err: io::Error) -> io::Error {
        io::Error::other(DownloadFlowError::Write(err.to_string()).to_string())
    }
}

impl std::fmt::Display for DownloadFlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadFlowError::Cancelled => f.write_str("transfer was cancelled"),
            DownloadFlowError::Write(message) => f.write_str(message),
        }
    }
}

/// Bounds a single `write_all` call. macOS caps a single file write below
/// 2 GiB (EINVAL) and other platforms behave differently, so oversized
/// buffers are split into sub-buffer pieces.
const MAX_WRITE_SIZE: usize = 8 * 1024 * 1024; // 8 MiB

/// Scales `pipeline_depth` so peak buffered memory stays near
/// `pipeline_depth × chunk_size`.
///
/// The SFTP crate sizes each pipelined READ from the SFTP packet ceiling
/// (~[`DEFAULT_TRANSFER_CHUNK_SIZE_BYTES`]), not from
/// `chunk_size`. Reducing depth when the caller asks for smaller chunks
/// preserves the intended memory budget.
pub(super) fn pipeline_depth_for_chunk_budget(pipeline_depth: usize, chunk_size: usize) -> usize {
    let depth = clamp_transfer_download_pipeline_depth(pipeline_depth);
    let chunk = clamp_transfer_chunk_size(chunk_size).max(1);
    let budget = depth.saturating_mul(chunk);
    let assumed_read = DEFAULT_TRANSFER_CHUNK_SIZE_BYTES.max(1);
    let adjusted = (budget / assumed_read).max(1);
    clamp_transfer_download_pipeline_depth(adjusted.min(depth))
}

fn write_at_offset(file: &mut std::fs::File, data: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;

        let mut written = 0_usize;
        while written < data.len() {
            let len = (data.len() - written).min(MAX_WRITE_SIZE);
            file.write_all_at(&data[written..written + len], offset + written as u64)?;
            written += len;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        use std::io::{Seek, Write};

        file.seek(io::SeekFrom::Start(offset))?;
        let mut remaining = data;
        while !remaining.is_empty() {
            let len = remaining.len().min(MAX_WRITE_SIZE);
            file.write_all(&remaining[..len])?;
            remaining = &remaining[len..];
        }
        Ok(())
    }
}

/// Adapter that presents a cloned local partial file handle as an owned-chunk
/// sink while forwarding progress callbacks and cancellation checks on every
/// written chunk. Used to bridge
/// `read_to_owned_chunk_writer_pipelined` with DockBridge's
/// progress/cancellation plumbing.
///
/// The file handle is taken from the struct while a chunk write is pending
/// and returned once the write completes (success or failure), so the
/// in-flight future does not borrow from the struct itself. `cancelled` is
/// set when this writer rejects a write due to cancellation; the download
/// helper classifies the resulting error from that flag (the SFTP crate
/// collapses `io::Error` into a string-only `Error::IO`, so kinds are not
/// preserved across the boundary).
pub(super) struct PipelinableTransferWriter<'a> {
    file: Option<tokio::fs::File>,
    write_pos: u64,
    cancellation: CancellationToken,
    on_progress: &'a mut (dyn FnMut(u64) + Send),
    initial_write_pos: u64,
    /// Set when this writer surfaces a cancellation error.
    cancelled: bool,
    #[cfg(test)]
    fail_next_write: bool,
    #[cfg(test)]
    fail_next_flush: bool,
}

impl<'a> PipelinableTransferWriter<'a> {
    #[cfg(test)]
    pub(super) fn new(
        file: tokio::fs::File,
        cancellation: CancellationToken,
        on_progress: &'a mut (dyn FnMut(u64) + Send),
    ) -> Self {
        Self::new_at_offset(file, cancellation, on_progress, 0)
    }

    /// Creates a writer whose first byte belongs at `initial_write_pos` in the
    /// local partial file. The caller must pass the verified length of any
    /// existing partial prefix (or zero for a fresh partial). Progress callbacks
    /// count only bytes written through this writer, excluding that prefix.
    pub(super) fn new_at_offset(
        file: tokio::fs::File,
        cancellation: CancellationToken,
        on_progress: &'a mut (dyn FnMut(u64) + Send),
        initial_write_pos: u64,
    ) -> Self {
        Self {
            file: Some(file),
            write_pos: initial_write_pos,
            cancellation,
            on_progress,
            initial_write_pos,
            cancelled: false,
            #[cfg(test)]
            fail_next_write: false,
            #[cfg(test)]
            fail_next_flush: false,
        }
    }

    #[cfg(test)]
    pub(super) fn with_fail_next_write(mut self) -> Self {
        self.fail_next_write = true;
        self
    }

    #[cfg(test)]
    pub(super) fn with_fail_next_flush(mut self) -> Self {
        self.fail_next_flush = true;
        self
    }

    #[cfg(test)]
    pub(super) fn discard_file_for_test(&mut self) {
        self.file = None;
    }

    #[cfg(test)]
    pub(super) fn is_cancelled_for_test(&self) -> bool {
        self.cancelled
    }

    pub(super) fn transferred_bytes(&self) -> u64 {
        self.write_pos - self.initial_write_pos
    }

    #[cfg(test)]
    pub(super) fn transferred_for_test(&self) -> u64 {
        self.transferred_bytes()
    }

    fn record_successful_write(&mut self, len: usize) {
        self.write_pos += len as u64;
        let transferred = self.write_pos - self.initial_write_pos;
        (self.on_progress)(transferred);
    }

    pub(super) async fn write_owned_chunk(&mut self, data: Vec<u8>) -> io::Result<()> {
        if self.cancellation.is_cancelled() {
            self.cancelled = true;
            return Err(io::Error::other(DownloadFlowError::Cancelled.to_string()));
        }
        #[cfg(test)]
        if self.fail_next_write {
            self.fail_next_write = false;
            return Err(io::Error::other(
                DownloadFlowError::Write("simulated local write failure".to_string()).to_string(),
            ));
        }

        // INVARIANT: `file` is present while a download is active; tolerate a missing handle as an I/O error.
        let file = self.file.take().ok_or_else(|| {
            io::Error::other(
                DownloadFlowError::Write(
                    "partial file handle missing before local write".to_string(),
                )
                .to_string(),
            )
        })?;
        let len = data.len();
        let offset = self.write_pos;
        #[cfg(test)]
        let fail_next_flush = std::mem::take(&mut self.fail_next_flush);
        let std_file = match file.try_into_std() {
            Ok(std_file) => std_file,
            Err(file) => file.into_std().await,
        };
        let write_output = tokio::task::spawn_blocking(move || {
            let mut std_file = std_file;
            let result = write_at_offset(&mut std_file, &data, offset);
            #[cfg(test)]
            let result = result.and_then(|_| {
                if fail_next_flush {
                    Err(io::Error::other("simulated local flush failure"))
                } else {
                    Ok(())
                }
            });
            (std_file, result)
        })
        .await;

        let (std_file, result) = match write_output {
            Ok(output) => output,
            Err(err) => {
                return Err(DownloadFlowError::err_from_io(io::Error::other(format!(
                    "local write worker failed: {err}"
                ))));
            }
        };
        self.file = Some(tokio::fs::File::from_std(std_file));
        match result {
            Ok(()) => {
                self.record_successful_write(len);
                Ok(())
            }
            Err(err) => Err(DownloadFlowError::err_from_io(err)),
        }
    }
}

impl OwnedChunkWriter for PipelinableTransferWriter<'_> {
    fn write_chunk(&mut self, chunk: Vec<u8>) -> impl Future<Output = io::Result<()>> + '_ {
        self.write_owned_chunk(chunk)
    }
}

/// Streams the remote file into `writer` using up to `pipeline_depth`
/// concurrent SFTP READ requests (pipelined reads hide per-request
/// round-trip latency). Errors are classified into cancellation vs. write
/// failures for the caller to translate.
pub(super) async fn download_pipelined_to_writer(
    remote_file: &mut RemoteFileHandle,
    writer: &mut PipelinableTransferWriter<'_>,
    pipeline_depth: usize,
) -> Result<(), DownloadFlowError> {
    match remote_file
        .read_to_owned_chunk_writer_pipelined(writer, pipeline_depth)
        .await
    {
        Ok(_) => Ok(()),
        // Prefer the writer flag: the SFTP crate collapses io::Error kinds
        // into Error::IO(display string), so classification by kind/message
        // across that boundary is unreliable.
        Err(_) if writer.cancelled => Err(DownloadFlowError::Cancelled),
        // Preserve Display text from the SFTP crate (Status / IO / etc.).
        Err(err) => Err(DownloadFlowError::Write(err.to_string())),
    }
}
