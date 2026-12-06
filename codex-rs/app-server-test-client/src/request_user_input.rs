use std::collections::HashMap;
use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::ToolRequestUserInputAnswer;
use codex_app_server_protocol_types::ToolRequestUserInputOption;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
use codex_app_server_protocol_types::ToolRequestUserInputResponse;
use crossterm::event;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::terminal;

pub(super) struct Prompt {
    input: Arc<TerminalInput>,
    answers: mpsc::Receiver<Result<ToolRequestUserInputResponse>>,
}

impl Prompt {
    pub(super) fn start(params: ToolRequestUserInputParams) -> Result<Self> {
        if !io::stdin().is_terminal() {
            bail!("request_user_input requires an interactive stdin terminal");
        }
        validate(&params)?;
        let (answer, answers) = mpsc::channel();
        let input = Arc::new(TerminalInput::default());
        let worker_input = Arc::clone(&input);
        thread::Builder::new()
            .name("app-server-terminal-input".to_string())
            .spawn(move || {
                // The guard is dropped before publishing an answer or
                // cancellation. The next prompt cannot race an old reader.
                let result = (|| {
                    let _raw = worker_input.open()?;
                    worker_input.discard_queued_events()?;
                    prompt_for_answers(&mut io::stdout(), &params, &worker_input)
                })();
                let _ = answer.send(result);
            })
            .context("start terminal input worker")?;
        Ok(Self { input, answers })
    }

    pub(super) fn cancel(&self) {
        self.input.cancelled.store(true, Ordering::Release);
    }

    pub(super) fn poll(&self) -> Option<Result<ToolRequestUserInputResponse>> {
        match self.answers.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("terminal input worker stopped")))
            }
        }
    }
}

impl Drop for Prompt {
    fn drop(&mut self) {
        self.cancel();
        // If the whole client is exiting, do not leave the parent terminal
        // raw while this worker is still waking from its bounded poll.
        self.input.restore();
    }
}

const INPUT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

#[derive(Default)]
struct TerminalInput {
    cancelled: AtomicBool,
    raw: Mutex<bool>,
}

impl TerminalInput {
    fn open(&self) -> Result<RawMode<'_>> {
        let mut raw = self.raw.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_cancelled()?;
        terminal::enable_raw_mode().context("enable terminal input mode")?;
        *raw = true;
        Ok(RawMode(self))
    }

    fn restore(&self) {
        let mut raw = self.raw.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *raw {
            if let Err(error) = terminal::disable_raw_mode() {
                tracing::warn!(%error, "failed to restore terminal input mode");
            } else {
                *raw = false;
            }
        }
    }

    fn check_cancelled(&self) -> Result<()> {
        anyhow::ensure!(!self.cancelled.load(Ordering::Acquire), "terminal question retired");
        Ok(())
    }

    fn discard_queued_events(&self) -> Result<()> {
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

    fn read_line(&self, output: &mut impl Write) -> Result<String> {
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

struct RawMode<'a>(&'a TerminalInput);

impl Drop for RawMode<'_> {
    fn drop(&mut self) {
        self.0.restore();
    }
}

fn validate(params: &ToolRequestUserInputParams) -> Result<()> {
    if params.questions.iter().any(|question| question.is_secret) {
        bail!("request_user_input secret questions are unsupported by this terminal client");
    }
    if params.auto_resolution_ms.is_some() {
        bail!("request_user_input timed questions are unsupported by this terminal client");
    }
    Ok(())
}

fn displayed_answer(
    options: &[ToolRequestUserInputOption],
    selection: &str,
    allow_other: bool,
) -> Option<ToolRequestUserInputAnswer> {
    if allow_other && selection.eq_ignore_ascii_case("o") {
        return None;
    }
    let numbered = selection
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| options.get(index).map(|option| (index, option)));
    let (index, option) = numbered.or_else(|| {
        let mut matching = options
            .iter()
            .enumerate()
            .filter(|(_, option)| option.label.eq_ignore_ascii_case(selection));
        let choice = matching.next()?;
        // Ambiguous labels do not prove which choice the user made. Ask for
        // its number instead of silently choosing an index.
        matching.next().is_none().then_some(choice)
    })?;
    Some(ToolRequestUserInputAnswer {
        answers: vec![option.label.clone()],
        selected_option_index: Some(u32::try_from(index).ok()?),
    })
}

fn free_form_answer(text: &str) -> ToolRequestUserInputAnswer {
    ToolRequestUserInputAnswer {
        answers: vec![format!("user_note: {text}")],
        selected_option_index: None,
    }
}

fn prompt_for_answers(
    output: &mut impl Write,
    params: &ToolRequestUserInputParams,
    input: &TerminalInput,
) -> Result<ToolRequestUserInputResponse> {
    input.check_cancelled()?;
    write!(
        output,
        "\r\n[request_user_input for thread {}, turn {}]\r\n",
        params.thread_id, params.turn_id
    )?;
    let mut answers = HashMap::new();
    for question in &params.questions {
        input.check_cancelled()?;
        write!(output, "\r\n{}: {}\r\n", question.header, question.question)?;
        let options = question
            .options
            .as_deref()
            .filter(|options| !options.is_empty());
        let answer = if let Some(options) = options {
            for (index, option) in options.iter().enumerate() {
                write!(
                    output,
                    "  {}. {} - {}\r\n",
                    index + 1,
                    option.label,
                    option.description
                )?;
            }
            if question.is_other {
                output.write_all(b"  o. Other (free-form)\r\n")?;
            }

            loop {
                if question.is_other {
                    write!(output, "Choose 1-{} or o: ", options.len())?;
                } else {
                    write!(output, "Choose 1-{}: ", options.len())?;
                }
                output.flush()?;
                input.check_cancelled()?;

                let line = input.read_line(output).context("read request_user_input selection")?;
                let selection = line.trim();

                if let Some(answer) = displayed_answer(options, selection, question.is_other) {
                    break answer;
                }

                // Reserve the advertised token only when free-form Other is
                // available. An option labelled O remains selectable by index.
                if question.is_other && selection.eq_ignore_ascii_case("o") {
                    write!(output, "Other: ")?;
                    output.flush()?;
                    input.check_cancelled()?;
                    let note = input.read_line(output).context("read request_user_input free-form answer")?;
                    let answer = note.trim();
                    if !answer.is_empty() {
                        break free_form_answer(answer);
                    }
                }

                output.write_all(b"Invalid selection; try again.\r\n")?;
            }
        } else {
            loop {
                write!(output, "Answer: ")?;
                output.flush()?;
                input.check_cancelled()?;

                let line = input.read_line(output).context("read request_user_input answer")?;
                let answer = line.trim();
                if !answer.is_empty() {
                    break free_form_answer(answer);
                }
                output.write_all(b"Answer cannot be empty; try again.\r\n")?;
            }
        };

        answers.insert(question.id.clone(), answer);
    }

    Ok(ToolRequestUserInputResponse {
        disposition: None,
        answers,
        interrupted: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn option(label: &str) -> ToolRequestUserInputOption {
        ToolRequestUserInputOption {
            label: label.to_string(),
            description: String::new(),
        }
    }

    #[test]
    fn sends_displayed_choice_index_on_the_wire() {
        let options = [option("First"), option("Second"), option("Dismiss picker")];
        for selection in ["2", "sEcOnD"] {
            assert_eq!(
                serde_json::to_value(displayed_answer(&options, selection, false)).unwrap(),
                json!({"answers": ["Second"], "selectedOptionIndex": 1}),
            );
        }
        assert_eq!(
            serde_json::to_value(displayed_answer(&options, "3", false)).unwrap(),
            json!({"answers": ["Dismiss picker"], "selectedOptionIndex": 2}),
        );
    }

    #[test]
    fn free_form_and_ambiguous_labels_do_not_claim_a_choice_index() {
        let options = [option("Same"), option("same"), option("O")];
        assert!(displayed_answer(&options, "same", false).is_none());
        assert_eq!(
            displayed_answer(&options, "2", false).unwrap().selected_option_index,
            Some(1),
        );
        assert!(displayed_answer(&options, "o", true).is_none());
        assert_eq!(
            displayed_answer(&options, "o", false).unwrap().selected_option_index,
            Some(2),
        );
        assert_eq!(
            serde_json::to_value(free_form_answer("Same")).unwrap(),
            json!({"answers": ["user_note: Same"]}),
        );
    }
}

