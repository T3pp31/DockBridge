pub mod error;
pub mod fs;
mod handler;
pub mod rawsession;
pub(crate) mod runtime;
mod session;

pub use handler::Handler;
pub use rawsession::RawSftpSession;
pub use session::SftpSession;

use bytes::Bytes;
use tokio::{
    io::{self, AsyncRead, AsyncWrite, AsyncWriteExt},
    select,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use crate::{error::Error, protocol::Packet, utils::read_packet};

macro_rules! into_wrap {
    ($handler:expr) => {
        match $handler.await {
            Err(error) => Err(error.into()),
            Ok(()) => Ok(()),
        }
    };
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Maximum size of a single packet in bytes. Default: 256 KiB.
    pub max_packet_len: u32,
    /// Maximum number of concurrent in-flight write requests. Default: 8.
    pub max_concurrent_writes: usize,
    /// Timeout in seconds for each request. Default: 10.
    pub request_timeout_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_packet_len: 262144,
            max_concurrent_writes: 8,
            request_timeout_secs: 10,
        }
    }
}

async fn execute_handler<H>(bytes: &mut Bytes, handler: &mut H) -> Result<(), error::Error>
where
    H: Handler + Send,
{
    match Packet::try_from(bytes)? {
        Packet::Version(p) => into_wrap!(handler.version(p)),
        Packet::Status(p) => into_wrap!(handler.status(p)),
        Packet::Handle(p) => into_wrap!(handler.handle(p)),
        Packet::Data(p) => into_wrap!(handler.data(p)),
        Packet::Name(p) => into_wrap!(handler.name(p)),
        Packet::Attrs(p) => into_wrap!(handler.attrs(p)),
        Packet::ExtendedReply(p) => into_wrap!(handler.extended_reply(p)),
        _ => Err(error::Error::UnexpectedBehavior(
            "A packet was received that could not be processed.".to_owned(),
        )),
    }
}

async fn process_handler<S, H>(stream: &mut S, handler: &mut H) -> Result<(), Error>
where
    S: AsyncRead + Unpin,
    H: Handler + Send,
{
    let mut bytes = read_packet(stream, handler.max_packet_len()).await?;
    Ok(execute_handler(&mut bytes, handler).await?)
}

/// Run processing stream as SFTP client. Is a simple handler of incoming
/// and outgoing packets. Can be used for non-standard implementations
pub fn run<S, H>(stream: S, mut handler: H) -> mpsc::UnboundedSender<Bytes>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Handler + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Bytes>();
    let (mut rd, mut wr) = io::split(stream);

    let rc = CancellationToken::new();
    let wc = rc.clone();
    {
        runtime::spawn(async move {
            loop {
                select! {
                    result = process_handler(&mut rd, &mut handler) => {
                        match result {
                            Err(Error::UnexpectedEof) => break,
                            Err(err) => warn!("{}", err),
                            Ok(_) => (),
                        }
                    },
                    _ = rc.cancelled() => break,
                }
            }

            rc.cancel();
            debug!("read half of sftp stream ended");
        });
    }

    runtime::spawn(async move {
        loop {
            select! {
                Some(data) = rx.recv() => {
                    if data.is_empty() {
                        let _ = wr.shutdown().await;
                        break;
                    }

                    let _ = wr.write_all(&data[..]).await;
                },
                _ = wc.cancelled() => break,
            }
        }

        wc.cancel();
        debug!("write half of sftp stream ended");
    });

    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestHandler {
        max_packet_len: u32,
    }

    impl Handler for TestHandler {
        type Error = crate::error::Error;

        fn max_packet_len(&self) -> u32 {
            self.max_packet_len
        }
    }

    fn framed_version_packet() -> Vec<u8> {
        Bytes::try_from(Packet::from(crate::protocol::Version::new()))
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn process_handler_rejects_packet_above_configured_limit() {
        let max_packet_len = 16_u32;
        let advertised_len = max_packet_len + 1;
        let mut input = advertised_len.to_be_bytes().to_vec();
        input.extend_from_slice(&vec![0; advertised_len as usize]);

        let mut stream = &input[..];
        let mut handler = TestHandler { max_packet_len };
        let error = process_handler(&mut stream, &mut handler)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            Error::BadMessage(message) if message == "packet length limit exceeded"
        ));
    }

    #[tokio::test]
    async fn read_packet_rejects_oversized_length_before_reading_body() {
        let input = u32::MAX.to_be_bytes();
        let mut stream = &input[..];

        let error = read_packet(&mut stream, 16).await.unwrap_err();

        assert!(matches!(
            error,
            Error::BadMessage(message) if message == "packet length limit exceeded"
        ));
    }

    #[tokio::test]
    async fn process_handler_accepts_packet_at_configured_limit() {
        let input = framed_version_packet();
        let payload_len = u32::from_be_bytes(input[..4].try_into().unwrap());
        let mut stream = &input[..];
        let mut handler = TestHandler {
            max_packet_len: payload_len,
        };

        process_handler(&mut stream, &mut handler).await.unwrap();
    }

    #[tokio::test]
    async fn read_packet_accepts_packet_at_configured_limit() {
        let max_packet_len = 16_u32;
        let mut input = max_packet_len.to_be_bytes().to_vec();
        input.extend_from_slice(&vec![0; max_packet_len as usize]);

        let mut stream = &input[..];
        let packet = read_packet(&mut stream, max_packet_len).await.unwrap();

        assert_eq!(packet.len(), max_packet_len as usize);
    }
}
