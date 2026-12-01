use std::collections::HashMap;
use std::io;
use std::io::BufRead;
use std::io::IsTerminal;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::ToolRequestUserInputAnswer;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
use codex_app_server_protocol_types::ToolRequestUserInputResponse;

pub(super) struct Prompt {
    cancelled: Arc<AtomicBool>,
    answers: mpsc::Receiver<Result<ToolRequestUserInputResponse>>,
}

impl Prompt {
    pub(super) fn start(params: ToolRequestUserInputParams) -> Result<Self> {
        if !io::stdin().is_terminal() {
            bail!("request_user_input requires an interactive stdin terminal");
        }
        validate(&params)?;
        let (answer, answers) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancellation = Arc::clone(&cancelled);
        thread::Builder::new()
            .name("app-server-terminal-input".to_string())
            .spawn(move || {
                // Never hold the stdout lock across a native terminal read.
                let result = prompt_for_answers_with(
                    &mut io::stdin().lock(),
                    &mut io::stdout(),
                    &params,
                    &worker_cancellation,
                );
                let _ = answer.send(result);
            })
            .context("start terminal input worker")?;
        Ok(Self { cancelled, answers })
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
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
    }
}

fn validate(params: &ToolRequestUserInputParams) -> Result<()> {
    if params.questions.iter().any(|question| question.is_secret) {
        bail!("request_user_input secret questions are unsupported by this terminal client");
    }
    if params.auto_resolution_ms.is_some() {
        bail!(
            "request_user_input timed questions require cancellable input, which this terminal client does not support"
        );
    }
    Ok(())
}

fn prompt_for_answers_with(
    input: &mut impl BufRead,
    output: &mut impl Write,
    params: &ToolRequestUserInputParams,
    cancelled: &AtomicBool,
) -> Result<ToolRequestUserInputResponse> {
    let check_cancelled = || {
        anyhow::ensure!(!cancelled.load(Ordering::Acquire), "terminal question retired");
        Ok::<(), anyhow::Error>(())
    };
    check_cancelled()?;
    writeln!(
        output,
        "\n[request_user_input for thread {}, turn {}]",
        params.thread_id, params.turn_id
    )?;
    let mut answers = HashMap::new();
    for question in &params.questions {
        check_cancelled()?;
        writeln!(output, "\n{}: {}", question.header, question.question)?;
        let options = question
            .options
            .as_deref()
            .filter(|options| !options.is_empty());
        let answer_values = if let Some(options) = options {
            for (index, option) in options.iter().enumerate() {
                writeln!(
                    output,
                    "  {}. {} - {}",
                    index + 1,
                    option.label,
                    option.description
                )?;
            }
            if question.is_other {
                writeln!(output, "  o. Other (free-form)")?;
            }

            loop {
                if question.is_other {
                    write!(output, "Choose 1-{} or o: ", options.len())?;
                } else {
                    write!(output, "Choose 1-{}: ", options.len())?;
                }
                output.flush()?;
                check_cancelled()?;

                let mut line = String::new();
                if input
                    .read_line(&mut line)
                    .context("failed to read request_user_input selection")?
                    == 0
                {
                    bail!("stdin closed while waiting for request_user_input selection");
                }
                check_cancelled()?;
                let selection = line.trim();

                if let Ok(index) = selection.parse::<usize>()
                    && let Some(option) = index.checked_sub(1).and_then(|index| options.get(index))
                {
                    break vec![option.label.clone()];
                }

                if let Some(option) = options
                    .iter()
                    .find(|option| option.label.eq_ignore_ascii_case(selection))
                {
                    break vec![option.label.clone()];
                }

                if question.is_other && selection.eq_ignore_ascii_case("o") {
                    write!(output, "Other: ")?;
                    output.flush()?;
                    check_cancelled()?;
                    line.clear();
                    if input
                        .read_line(&mut line)
                        .context("failed to read request_user_input free-form answer")?
                        == 0
                    {
                        bail!("stdin closed while waiting for request_user_input free-form answer");
                    }
                    check_cancelled()?;
                    let answer = line.trim();
                    if !answer.is_empty() {
                        break vec![format!("user_note: {answer}")];
                    }
                }

                writeln!(output, "Invalid selection; try again.")?;
            }
        } else {
            loop {
                write!(output, "Answer: ")?;
                output.flush()?;
                check_cancelled()?;

                let mut line = String::new();
                if input
                    .read_line(&mut line)
                    .context("failed to read request_user_input answer")?
                    == 0
                {
                    bail!("stdin closed while waiting for request_user_input answer");
                }
                check_cancelled()?;
                let answer = line.trim();
                if !answer.is_empty() {
                    break vec![format!("user_note: {answer}")];
                }
                writeln!(output, "Answer cannot be empty; try again.")?;
            }
        };

        answers.insert(
            question.id.clone(),
            ToolRequestUserInputAnswer {
                answers: answer_values,
                selected_option_index: None,
            },
        );
    }

    Ok(ToolRequestUserInputResponse {
        disposition: None,
        answers,
        interrupted: false,
    })
}

