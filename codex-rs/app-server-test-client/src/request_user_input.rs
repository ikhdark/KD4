//! Asking the questions of one request and interpreting the answers.

mod raw_terminal;

use std::collections::HashMap;
use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::sync::Arc;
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
use raw_terminal::TerminalInput;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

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
