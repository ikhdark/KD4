use std::io;

use codex_exec_server::HttpResponseBodyStream;
use futures::StreamExt;
use futures::stream;
use futures::stream::BoxStream;
use memchr::memchr2;
use rmcp::transport::streamable_http_client::SseEventTooLarge;
use sse_stream::Sse;
use sse_stream::SseStream;

pub(super) fn sse_stream_from_body(
    body_stream: HttpResponseBodyStream,
    max_event_size: usize,
) -> BoxStream<'static, Result<Sse, sse_stream::Error>> {
    let input = stream::unfold(
        (Some((body_stream, EventBudget::new(max_event_size))), false),
        move |(state, failed)| async move {
            let oversized = || {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    SseEventTooLarge {
                        max_size: max_event_size,
                    },
                )
            };
            if failed {
                return Some((Err(oversized()), (None, false)));
            }

            let (mut body, mut budget) = state?;
            match body.recv_bytes().await {
                Ok(Some(bytes)) => match budget.observe(&bytes) {
                    Ok(()) => Some((Ok(bytes), (Some((body, budget)), false))),
                    Err(0) => Some((Err(oversized()), (None, false))),
                    // Deliver the validated prefix first so a complete event
                    // before the oversized line is not lost to chunking.
                    Err(prefix) => Some((Ok(bytes.slice(..prefix)), (None, true))),
                },
                Ok(None) => None,
                Err(error) => Some((Err(io::Error::other(error)), (None, false))),
            }
        },
    );
    SseStream::from_bytes_stream(input).boxed()
}

/// Tracks the parser's current line and unfinished event before either is
/// copied or decoded. Completed comment lines are not retained by the parser;
/// bound their length too, but don't exhaust the event budget on keepalives.
struct EventBudget {
    max_size: usize,
    event_size: usize,
    line_size: usize,
    line_is_comment: bool,
    skip_lf: bool,
    first_line_prefix: Option<[u8; 4]>,
}

impl EventBudget {
    fn new(max_size: usize) -> Self {
        Self {
            max_size,
            event_size: 0,
            line_size: 0,
            line_is_comment: false,
            skip_lf: false,
            first_line_prefix: Some([0; 4]),
        }
    }

    /// On overflow, return the length of the prefix safe to pass to the parser.
    fn observe(&mut self, bytes: &[u8]) -> Result<(), usize> {
        let mut offset = 0;
        while offset < bytes.len() {
            if self.skip_lf {
                self.skip_lf = false;
                if bytes[offset] == b'\n' {
                    offset += 1;
                    continue;
                }
            }

            let remaining = &bytes[offset..];
            let end = memchr2(b'\r', b'\n', remaining);
            let line_part = &remaining[..end.unwrap_or(remaining.len())];
            if !self.observe_line(line_part, end.is_some()) {
                return Err(offset);
            }
            let Some(end) = end else {
                break;
            };
            self.skip_lf = remaining[end] == b'\r';
            offset += end + 1;
        }
        Ok(())
    }

    fn observe_line(&mut self, line_part: &[u8], complete: bool) -> bool {
        let remaining = self.max_size - self.event_size - self.line_size;
        if line_part.len() > remaining {
            return false;
        }
        if self.line_size == 0 {
            self.line_is_comment = line_part.first() == Some(&b':');
        }
        if let Some(prefix) = &mut self.first_line_prefix
            && self.line_size < prefix.len()
        {
            let len = line_part.len().min(prefix.len() - self.line_size);
            prefix[self.line_size..self.line_size + len].copy_from_slice(&line_part[..len]);
        }
        self.line_size += line_part.len();
        if !complete {
            return true;
        }

        let (blank, comment) = if let Some(prefix) = self.first_line_prefix.take() {
            let prefix = &prefix[..self.line_size.min(prefix.len())];
            let content = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(prefix);
            (content.is_empty(), content.first() == Some(&b':'))
        } else {
            (self.line_size == 0, self.line_is_comment)
        };
        if blank {
            self.event_size = 0;
        } else if !comment {
            // Count a logical line ending, treating CRLF as a single delimiter.
            if self.event_size + self.line_size == self.max_size {
                return false;
            }
            self.event_size += self.line_size + 1;
        }
        self.line_size = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_http_client::HttpClientBuilder;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn loopback_sse_preserves_valid_event_before_terminal_size_error() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/sse", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    assert!(head.len() < 8192);
                    head.push(socket.read_u8().await.unwrap());
                }
                assert!(head.starts_with(b"GET /sse "));
                let body = "data: ready\n\ndata: a-second-event-beyond-the-configured-budget\n\n";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let client = HttpClientBuilder::new().build_direct().unwrap();
            let response = client.get(&url).send().await.unwrap();
            let mut events = sse_stream_from_body(HttpResponseBodyStream::local(response), 20);
            let good = events.next().await.unwrap().unwrap();
            assert_eq!(good.data.as_deref(), Some("ready"));
            let Err(sse_stream::Error::Body(error)) = events.next().await.unwrap() else {
                panic!("expected a typed terminal body error");
            };
            assert_eq!(
                error
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::get_ref)
                    .and_then(|error| error.downcast_ref::<SseEventTooLarge>())
                    .map(|error| error.max_size),
                Some(20)
            );
            assert!(events.next().await.is_none());
            server.await.unwrap();
        })
        .await
        .expect("local response and consumer must finish");
    }
}
