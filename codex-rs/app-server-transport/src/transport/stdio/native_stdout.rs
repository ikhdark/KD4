use std::io::ErrorKind;
use std::io::Result as IoResult;
use tokio::io::AsyncWrite;
use tokio::sync::oneshot;

enum NativeOutputOperation {
    Write(Vec<u8>),
    Flush,
}

struct PendingNativeOutput {
    completion: oneshot::Receiver<IoResult<()>>,
    length: usize,
    flush: bool,
}

/// One acknowledged native operation at a time, independent of Tokio's blocking pool.
/// Like the stdin thread, an OS write may outlive transport cancellation; process
/// exit must not wait for a peer that stopped reading its pipe.
pub(super) struct NativeStdout {
    sender: std::sync::mpsc::SyncSender<(NativeOutputOperation, oneshot::Sender<IoResult<()>>)>,
    pending: Option<PendingNativeOutput>,
}

impl NativeStdout {
    pub(super) fn new() -> IoResult<Self> {
        let (sender, operations) = std::sync::mpsc::sync_channel::<(
            NativeOutputOperation,
            oneshot::Sender<IoResult<()>>,
        )>(1);
        std::thread::Builder::new()
            .name("codex-app-server-stdout".to_string())
            .spawn(move || {
                use std::io::Write as _;
                let mut stdout = std::io::stdout();
                while let Ok((operation, completion)) = operations.recv() {
                    let result = match operation {
                        NativeOutputOperation::Write(bytes) => stdout.write_all(&bytes),
                        NativeOutputOperation::Flush => stdout.flush(),
                    };
                    let failed = result.is_err();
                    // Success is acknowledged only after the physical operation.
                    let _ = completion.send(result);
                    if failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            sender,
            pending: None,
        })
    }

    fn submit(
        &mut self,
        operation: NativeOutputOperation,
        length: usize,
        flush: bool,
    ) -> IoResult<()> {
        let (completion, receiver) = oneshot::channel();
        self.sender.try_send((operation, completion)).map_err(|_| {
            std::io::Error::new(ErrorKind::BrokenPipe, "native stdout worker unavailable")
        })?;
        self.pending = Some(PendingNativeOutput {
            completion: receiver,
            length,
            flush,
        });
        Ok(())
    }

    fn poll_pending(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<IoResult<(usize, bool)>> {
        let Some(pending) = self.pending.as_mut() else {
            unreachable!("native operation is pending")
        };
        let result = match std::pin::Pin::new(&mut pending.completion).poll(cx) {
            std::task::Poll::Pending => return std::task::Poll::Pending,
            std::task::Poll::Ready(result) => result,
        };
        let length = pending.length;
        let flush = pending.flush;
        self.pending = None;
        std::task::Poll::Ready(
            result
                .unwrap_or_else(|_| {
                    Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "native stdout worker stopped",
                    ))
                })
                .map(|()| (length, flush)),
        )
    }
}

impl AsyncWrite for NativeStdout {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<IoResult<usize>> {
        loop {
            if self.pending.is_some() {
                match self.poll_pending(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Err(error)) => {
                        return std::task::Poll::Ready(Err(error));
                    }
                    std::task::Poll::Ready(Ok((length, false))) => {
                        return std::task::Poll::Ready(Ok(length));
                    }
                    std::task::Poll::Ready(Ok((_, true))) => {}
                }
            }
            if bytes.is_empty() {
                return std::task::Poll::Ready(Ok(0));
            }
            if let Err(error) = self.submit(
                NativeOutputOperation::Write(bytes.to_vec()),
                bytes.len(),
                false,
            ) {
                return std::task::Poll::Ready(Err(error));
            }
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<IoResult<()>> {
        loop {
            if self.pending.is_some() {
                match self.poll_pending(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Err(error)) => {
                        return std::task::Poll::Ready(Err(error));
                    }
                    std::task::Poll::Ready(Ok((_, true))) => return std::task::Poll::Ready(Ok(())),
                    std::task::Poll::Ready(Ok((_, false))) => {}
                }
            }
            if let Err(error) = self.submit(NativeOutputOperation::Flush, 0, true) {
                return std::task::Poll::Ready(Err(error));
            }
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<IoResult<()>> {
        self.poll_flush(cx)
    }
}
