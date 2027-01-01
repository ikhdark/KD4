// This file is copied from https://github.com/wezterm/wezterm (MIT license).
// Copyright (c) 2018-Present Wez Furlong
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

// Local modifications:
// - Give the output pipe a single owner that reads it on a thread of its own.
// - Hold concrete types instead of portable-pty's traits.

use crate::TerminalSize;
use crate::win::pseudo_console::PsuedoCon;
use anyhow::Context;
use std::io;
use std::io::PipeReader;
use std::io::PipeWriter;
use std::io::Read as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use windows_sys::Win32::System::Console::COORD;

fn conpty_coord(size: TerminalSize) -> anyhow::Result<COORD> {
    Ok(COORD {
        X: i16::try_from(size.cols).context("ConPTY column count exceeds 32767")?,
        Y: i16::try_from(size.rows).context("ConPTY row count exceeds 32767")?,
    })
}

/// Shares a native console, which closes with the last clone.
#[derive(Clone)]
pub(crate) struct ConPtyTerminal(Arc<Mutex<PsuedoCon>>);

impl ConPtyTerminal {
    // The capture worker must be the only owner of the read endpoint: on reader
    // failure the console must see a closed pipe, not an idle clone.
    pub(crate) fn open(size: TerminalSize) -> anyhow::Result<(Self, ConPtyCapture, PipeWriter)> {
        let coord = conpty_coord(size)?;
        let (input, writable) = io::pipe()?;
        let (readable, output) = io::pipe()?;
        let con = PsuedoCon::new(coord, input, output)?;
        let capture = ConPtyCapture::start(readable)?;
        Ok((Self(Arc::new(Mutex::new(con))), capture, writable))
    }

    fn console(&self) -> anyhow::Result<std::sync::MutexGuard<'_, PsuedoCon>> {
        self.0.lock().map_err(|_| anyhow::anyhow!("failed to lock PTY master"))
    }

    pub(crate) fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
        self.console()?.resize(conpty_coord(size)?)
    }

    pub(crate) fn spawn_prepared(
        &self,
        command: super::pseudo_console::PreparedConPtyCommand,
        managed: &Arc<crate::ManagedRootProcess>,
        launch: &crate::managed_process::WindowsOperation,
    ) -> anyhow::Result<super::WinChild> {
        self.console()?.spawn_managed_command(command, managed, launch)
    }
}

enum CaptureEvent {
    Data(Vec<u8>),
    Eof,
}

pub(crate) struct ConPtyCapture(mpsc::Receiver<CaptureEvent>);

impl ConPtyCapture {
    fn start(mut reader: PipeReader) -> io::Result<Self> {
        // The pipe is synchronous on both ends. Give it a single native owner,
        // outside Tokio's blocking pool, instead of polling with short tasks.
        // The bridge holds at most one extra chunk under consumer backpressure.
        let (send, receive) = mpsc::channel(1);
        std::thread::Builder::new()
            .name("codex-conpty-reader".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut scratch = [0_u8; 8_192];
                let mut capture = true;
                loop {
                    match reader.read(&mut scratch) {
                        Ok(0) => {
                            if capture {
                                let _ = send.blocking_send(CaptureEvent::Eof);
                            }
                            break;
                        }
                        Ok(n) => {
                            if capture {
                                capture = !send.is_closed()
                                    && send
                                        .blocking_send(CaptureEvent::Data(scratch[..n].to_vec()))
                                        .is_ok();
                            }
                            // Aborting capture drops the bridge, independently of an idle
                            // native read. Keep draining in this same worker until the
                            // console closes its pipe so live descendants can progress.
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self(receive))
    }

    pub(crate) fn forward(
        mut self,
        output: mpsc::Sender<Vec<u8>>,
        complete: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    _ = output.closed() => break,
                    event = self.0.recv() => event,
                };
                match event {
                    Some(CaptureEvent::Data(bytes)) => {
                        if output.send(bytes).await.is_err() {
                            break;
                        }
                    }
                    Some(CaptureEvent::Eof) => {
                        complete.store(true, Ordering::Release);
                        break;
                    }
                    // Worker failure or bridge closure is not evidence of native EOF.
                    None => break,
                }
            }
        })
    }
}
