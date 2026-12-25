//! Owns cancellable line input from a raw-mode terminal.

use std::io::Write;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event;
use crossterm::terminal;

const INPUT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

#[derive(Default)]
pub(super) struct TerminalInput {
    pub(super) cancelled: AtomicBool,
    raw: Mutex<bool>,
}

impl TerminalInput {
    pub(super) fn open(&self) -> Result<RawMode<'_>> {
        let mut raw = self.raw.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_cancelled()?;
        terminal::enable_raw_mode().context("enable terminal input mode")?;
        *raw = true;
        Ok(RawMode(self))
    }

    pub(super) fn restore(&self) {
        let mut raw = self.raw.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *raw {
            if let Err(error) = terminal::disable_raw_mode() {
                tracing::warn!(target: super::LOG_TARGET, %error, "failed to restore terminal input mode");
            } else {
                *raw = false;
            }
        }
    }

    pub(super) fn check_cancelled(&self) -> Result<()> {
        anyhow::ensure!(!self.cancelled.load(Ordering::Acquire), "terminal question retired");
        Ok(())
    }

    pub(super) fn discard_queued_events(&self) -> Result<()> {
        // Clear both cooked input carried over into raw mode and parsed
        // events left in crossterm's queue by a retired generation.
        loop {
            self.check_cancelled()?;
            // Some platforms must skip uninteresting native records before
            // seeing queued keys. Wait through a full quiet interval.
            if !event::poll(INPUT_POLL_INTERVAL)? {
                return Ok(());
            }
            event::read()?;
        }
    }

    pub(super) fn read_line(&self, output: &mut impl Write) -> Result<String> {
        let mut line = String::new();
        loop {
            self.check_cancelled()?;
            if !event::poll(INPUT_POLL_INTERVAL)? {
                continue;
            }
            self.check_cancelled()?;
            let event = event::read()?;
            self.check_cancelled()?;
            let Event::Key(key) = event else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            match key.code {
                KeyCode::Enter => {
                    output.write_all(b"\r\n")?;
                    output.flush()?;
                    return Ok(line);
                }
                KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "terminal input interrupted",
                    ).into());
                }
                KeyCode::Char('d' | 'D' | 'z' | 'Z')
                    if key.modifiers.contains(KeyModifiers::CONTROL) && line.is_empty() =>
                {
                    bail!("stdin closed while waiting for request_user_input");
                }
                KeyCode::Backspace => {
                    if line.pop().is_some() {
                        output.write_all(b"\x08 \x08")?;
                        output.flush()?;
                    }
                }
                KeyCode::Char('u' | 'U') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    while line.pop().is_some() {
                        output.write_all(b"\x08 \x08")?;
                    }
                    output.flush()?;
                }
                KeyCode::Char(ch) if !ch.is_control() => {
                    line.push(ch);
                    write!(output, "{ch}")?;
                    output.flush()?;
                }
                _ => {}
            }
        }
    }
}

pub(super) struct RawMode<'a>(&'a TerminalInput);

impl Drop for RawMode<'_> {
    fn drop(&mut self) {
        self.0.restore();
    }
}
