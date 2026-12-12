use std::pin::Pin;
use std::task::{Context, Poll};
use std::{future::Future, io};

use russh_sftp::client::fs::{File as RemoteFileHandle, OwnedChunkWriter};
use tokio::io::AsyncWrite;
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

/// Result of an in-flight local write. INVARIANT: the file handle is `None`
/// only if the blocking worker itself panicked before ownership could be returned.
type PendingWriteOutput = (Option<tokio::fs::File>, Vec<u8>, io::Result<()>);

/// Scales `pipeline_depth` so peak buffered memory stays near
/// `pipeline_depth × chunk_size`.
///
/// The SFTP crate sizes each READ issued by `read_to_writer_pipelined` from
/// the SFTP packet ceiling (~[`DEFAULT_TRANSFER_CHUNK_SIZE_BYTES`]), not from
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
/// and `AsyncWrite` sink while forwarding progress callbacks and cancellation
/// checks on every written chunk. Used to bridge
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
    pending_write: Option<Pin<Box<dyn Future<Output = PendingWriteOutput> + Send + 'a>>>,
    /// Byte length of the in-flight `pending_write`, so `poll_flush` can
    /// advance `write_pos` / progress if it completes the write.
    pending_len: Option<usize>,
    /// Reused backing allocation for chunks handed to the blocking writer.
    write_buffer: Vec<u8>,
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
            pending_write: None,
            pending_len: None,
            write_buffer: Vec::new(),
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
    pub(super) fn discard_pending_write_for_test(&mut self) {
        self.pending_write = None;
        self.pending_len = None;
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

    #[cfg(test)]
    pub(super) fn write_buffer_capacity_for_test(&self) -> usize {
        self.write_buffer.capacity()
    }

    fn record_successful_write(&mut self, len: usize) {
        self.write_pos += len as u64;
        let transferred = self.write_pos - self.initial_write_pos;
        (self.on_progress)(transferred);
    }

    fn start_pending_write(&mut self, buf: &[u8]) -> Result<(), io::Error> {
        let mut data = std::mem::take(&mut self.write_buffer);
        data.clear();
        data.extend_from_slice(buf);
        self.start_pending_owned_write(data)
    }

    fn start_pending_owned_write(&mut self, data: Vec<u8>) -> Result<(), io::Error> {
        // `file` is guaranteed to be present because both write entry points
        // reject nested writes, and every completed poll restores the handle
        // via `poll_pending`. Still, tolerate a missing handle as an I/O error
        // instead of panicking on an internal invariant.
        let file = self.file.take().ok_or_else(|| {
            io::Error::other(
                DownloadFlowError::Write(
                    "partial file handle missing before local write".to_string(),
                )
                .to_string(),
            )
        })?;
        let offset = self.write_pos;
        #[cfg(test)]
        let fail_next_flush = std::mem::take(&mut self.fail_next_flush);
        self.pending_len = Some(data.len());
        self.pending_write = Some(Box::pin(async move {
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
                (std_file, data, result)
            })
            .await;
            match write_output {
                Ok((std_file, data, result)) => {
                    (Some(tokio::fs::File::from_std(std_file)), data, result)
                }
                Err(err) => (
                    None,
                    Vec::new(),
                    Err(io::Error::other(format!(
                        "local write worker failed: {err}"
                    ))),
                ),
            }
        }));
        Ok(())
    }

    fn poll_pending(
        self: &mut Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, io::Error>> {
        let Some(pending_write) = self.pending_write.as_mut() else {
            return Poll::Ready(Err(io::Error::other(
                DownloadFlowError::Write("pending write not set".to_string()).to_string(),
            )));
        };
        match pending_write.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready((file, data, Ok(()))) => {
                let len = self.pending_len.take().unwrap_or(0);
                self.file = file;
                self.write_buffer = data;
                self.pending_write = None;
                self.record_successful_write(len);
                Poll::Ready(Ok(len))
            }
            Poll::Ready((file, data, Err(err))) => {
                self.file = file;
                self.write_buffer = data;
                self.pending_write = None;
                self.pending_len = None;
                Poll::Ready(Err(DownloadFlowError::err_from_io(err)))
            }
        }
    }

    pub(super) async fn write_owned_chunk(&mut self, data: Vec<u8>) -> io::Result<()> {
        if self.pending_write.is_some() {
            return Err(io::Error::other(
                DownloadFlowError::Write(
                    "owned chunk write started while another write is pending".to_string(),
                )
                .to_string(),
            ));
        }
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

        self.start_pending_owned_write(data)?;
        std::future::poll_fn(|cx| {
            let mut pinned = Pin::new(&mut *self);
            match pinned.poll_pending(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            }
        })
        .await
    }

    /// Marks this writer as cancelled and rejects a *new* write buffer.
    ///
    /// Call only when idle (`pending_write` is `None`). `poll_write` always
    /// drains an in-flight write before calling this, so progress already
    /// reflects bytes on disk. This method never touches `pending_write`.
    fn reject_cancelled(&mut self) -> Poll<Result<usize, io::Error>> {
        self.cancelled = true;
        Poll::Ready(Err(io::Error::other(
            DownloadFlowError::Cancelled.to_string(),
        )))
    }
}

impl OwnedChunkWriter for PipelinableTransferWriter<'_> {
    fn write_chunk(&mut self, chunk: Vec<u8>) -> impl Future<Output = io::Result<()>> + Send + '_ {
        self.write_owned_chunk(chunk)
    }
}

impl AsyncWrite for PipelinableTransferWriter<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        // Drain any in-flight write first. While Pending, we never reach the
        // cancel branch below, so cancel cannot race with a live pending_write.
        if self.pending_write.is_some() {
            // Contract guard: `poll_pending` reports the *pending* buffer's
            // length. A future caller that abandons a `write_all` mid-buffer
            // would get a mismatched count (silent byte loss), so refuse it
            // explicitly instead (issue #321).
            if let Some(expected) = self.pending_len {
                if buf.len() != expected {
                    return Poll::Ready(Err(io::Error::other(format!(
                        "writer returned {} bytes for a {} byte buffer; a pending write was not fully consumed",
                        expected,
                        buf.len()
                    ))));
                }
            }
            return self.poll_pending(cx);
        }

        // Idle: reject new buffers when cancelled (progress already up to date).
        if self.cancellation.is_cancelled() {
            return self.reject_cancelled();
        }

        #[cfg(test)]
        if self.fail_next_write {
            self.fail_next_write = false;
            return Poll::Ready(Err(io::Error::other(
                DownloadFlowError::Write("simulated local write failure".to_string()).to_string(),
            )));
        }

        if let Err(err) = self.start_pending_write(buf) {
            return Poll::Ready(Err(err));
        }
        self.poll_pending(cx)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        if self.pending_write.is_none() {
            return Poll::Ready(Ok(()));
        }
        match self.poll_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        self.poll_flush(cx)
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
