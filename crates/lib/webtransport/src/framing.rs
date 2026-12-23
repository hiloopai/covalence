//! Size-limited newline framing for UTF-8 protocols.

use std::{io, num::NonZeroUsize};

use futures_util::{AsyncRead, AsyncWrite, AsyncWriteExt, Stream, StreamExt};
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    compat::FuturesAsyncReadCompatExt,
};

pub use tokio_util::codec::LinesCodecError;

/// Decode nonblank UTF-8 lines, rejecting overlong lines and malformed text.
pub fn lines<R: AsyncRead>(
    reader: R,
    limit: NonZeroUsize,
) -> impl Stream<Item = Result<String, LinesCodecError>> {
    FramedRead::new(
        reader.compat(),
        LinesCodec::new_with_max_length(limit.get()),
    )
    .filter(|line| std::future::ready(!matches!(line, Ok(text) if text.trim_ascii().is_empty())))
}

/// Write and flush one message. Embedded newlines would inject extra frames.
pub async fn write_line(writer: &mut (impl AsyncWrite + Unpin), message: String) -> io::Result<()> {
    if message.contains('\n') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut line = message.into_bytes();
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn boundaries() {
        let n = NonZeroUsize::new(4).unwrap();
        let mut frames = lines(&b"\nabc\r\n1234\n12345\n"[..], n);
        assert_eq!(frames.next().await.unwrap().unwrap(), "abc");
        assert_eq!(frames.next().await.unwrap().unwrap(), "1234");
        assert!(frames.next().await.unwrap().is_err());
        assert!(lines(&b"\xff\n"[..], n).next().await.unwrap().is_err());
        let mut output = Vec::new();
        assert!(write_line(&mut output, "a\nb".into()).await.is_err());
        assert!(output.is_empty());
    }
}
