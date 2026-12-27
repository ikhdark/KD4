//! Decode prompt and schema input for fresh, verification and resumed sessions.
use std::io::IsTerminal;
use std::io::Read;
use std::path::PathBuf;

use codex_protocol::user_input::UserInput;
use serde_json::Value;

use crate::cli::Command as ExecCommand;

/// Wrap piped input in the prompt that the model reads.
const STDIN_OPEN_TAG: &str = "<stdin>";
const STDIN_CLOSE_TAG: &str = "</stdin>";

pub(super) struct InitialOperation {
    pub(super) items: Vec<UserInput>,
    pub(super) output_schema: Option<Value>,
    pub(super) allow_no_prose: bool,
}

enum StdinPromptBehavior {
    /// Read stdin only when there is no positional prompt, which is the legacy
    /// `codex exec` behavior for `codex exec` with piped input.
    RequiredIfPiped,
    /// Always treat stdin as the prompt, used for the explicit `codex exec -`
    /// sentinel and similar forced-stdin call sites.
    Forced,
    /// If stdin is piped alongside a positional prompt, treat stdin as
    /// additional context to append rather than as the primary prompt.
    OptionalAppend,
}

fn schema_file_not_read(path: &std::path::Path) -> String {
    format!("Failed to read output schema file {}", path.display())
}

async fn load_output_schema(path: Option<PathBuf>) -> anyhow::Result<Option<Value>> {
    use anyhow::Context;
    use tokio::io::AsyncReadExt;
    let Some(path) = path else {
        return Ok(None);
    };
    let file = tokio::fs::File::open(&path)
        .await
        .with_context(|| schema_file_not_read(&path))?;
    let mut bytes = Vec::new();
    file.take(MAX_PROMPT_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .with_context(|| schema_file_not_read(&path))?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_PROMPT_INPUT_BYTES,
        "Output schema file {} exceeds the 64 MiB limit",
        path.display()
    );
    serde_json::from_slice(&bytes)
        .with_context(|| format!("Output schema file {} is not valid JSON", path.display()))
        .map(Some)
}

pub(super) async fn prepare_initial_operation(
    command: Option<&ExecCommand>,
    prompt: Option<String>,
    mut images: Vec<PathBuf>,
    output_schema_path: Option<PathBuf>,
    allow_no_prose: bool,
) -> anyhow::Result<(InitialOperation, String)> {
    let verification = matches!(command, Some(ExecCommand::Verify { .. }));
    let output_schema = if verification && output_schema_path.is_none() {
        Some(serde_json::from_str(codex_verification::OUTPUT_CONTRACT)?)
    } else {
        load_output_schema(output_schema_path).await?
    };
    let prompt = match command {
        Some(ExecCommand::Verify {
            prompt: verification_prompt,
        }) => verification_prompt.clone().or(prompt),
        _ => prompt,
    };
    let prompt_text = match command {
        Some(ExecCommand::Resume(args)) => {
            images.extend(args.images.iter().cloned());
            match args.prompt.clone().or(prompt) {
                None if !images.is_empty() => {
                    read_prompt_from_stdin(StdinPromptBehavior::OptionalAppend)
                }
                prompt => resolve_prompt(prompt),
            }
        }
        // Without a positional prompt, piped stdin is the prompt itself (not an
        // appended `<stdin>` block); images make an absent prompt optional.
        None | Some(ExecCommand::Verify { .. }) => match prompt {
            None if !images.is_empty() => {
                read_prompt_from_stdin(StdinPromptBehavior::OptionalAppend)
            }
            prompt => resolve_root_prompt(prompt),
        },
    };
    anyhow::ensure!(
        !prompt_text.trim().is_empty() || !images.is_empty(),
        "No task provided: supply a nonempty prompt, stdin, or an image"
    );
    let mut items: Vec<UserInput> = images
        .into_iter()
        .map(|path| UserInput::LocalImage { path, detail: None })
        .collect();
    if !prompt_text.is_empty() {
        items.push(UserInput::Text {
            text: prompt_text.clone(),
            text_elements: Vec::new(),
        });
    }
    Ok((
        InitialOperation {
            items,
            output_schema,
            allow_no_prose,
        },
        prompt_text,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PromptDecodeError {
    InvalidUtf8 { valid_up_to: usize },
    InvalidUtf16 { encoding: &'static str },
    UnsupportedBom { encoding: &'static str },
}

impl std::fmt::Display for PromptDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PromptDecodeError::InvalidUtf8 { valid_up_to } => write!(
                f,
                "input is not valid UTF-8 (invalid byte at offset {valid_up_to}). Use the original encoding to save a UTF-8 copy and retry."
            ),
            PromptDecodeError::InvalidUtf16 { encoding } => write!(
                f,
                "input looked like {encoding} but could not be decoded. Convert it to UTF-8 and retry."
            ),
            PromptDecodeError::UnsupportedBom { encoding } => write!(
                f,
                "input appears to be {encoding}. Convert it to UTF-8 and retry."
            ),
        }
    }
}

fn decode_prompt_bytes(input: &[u8]) -> Result<String, PromptDecodeError> {
    let input = input.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(input);

    if input.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Err(PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32LE",
        });
    }

    if input.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32BE",
        });
    }

    if let Some(rest) = input.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, "UTF-16LE", u16::from_le_bytes);
    }

    if let Some(rest) = input.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, "UTF-16BE", u16::from_be_bytes);
    }

    std::str::from_utf8(input)
        .map(str::to_string)
        .map_err(|e| PromptDecodeError::InvalidUtf8 {
            valid_up_to: e.valid_up_to(),
        })
}

fn decode_utf16(
    input: &[u8],
    encoding: &'static str,
    decode_unit: fn([u8; 2]) -> u16,
) -> Result<String, PromptDecodeError> {
    if !input.len().is_multiple_of(2) {
        return Err(PromptDecodeError::InvalidUtf16 { encoding });
    }

    let units: Vec<u16> = input
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| decode_unit(*chunk))
        .collect();

    String::from_utf16(&units).map_err(|_| PromptDecodeError::InvalidUtf16 { encoding })
}

// Allow large piped documents, including UTF-16 input, without unbounded allocation.
const MAX_PROMPT_INPUT_BYTES: u64 = 64 * 1024 * 1024;

fn read_prompt_input(reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_PROMPT_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PROMPT_INPUT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("prompt input exceeds the {MAX_PROMPT_INPUT_BYTES}-byte limit"),
        ));
    }
    Ok(bytes)
}

fn stdin_not_read(e: &impl std::fmt::Display) -> String {
    format!("Failed to read prompt from stdin: {e}")
}

/// Optional input yields an empty string when absent; required input exits instead.
fn read_prompt_from_stdin(behavior: StdinPromptBehavior) -> String {
    let stdin_is_terminal = std::io::stdin().is_terminal();

    match behavior {
        StdinPromptBehavior::RequiredIfPiped if stdin_is_terminal => {
            eprintln!(
                "No prompt provided. Either specify one as an argument or pipe the prompt into stdin."
            );
            std::process::exit(1);
        }
        StdinPromptBehavior::RequiredIfPiped => {
            eprintln!("Reading prompt from stdin...");
        }
        StdinPromptBehavior::Forced => {}
        StdinPromptBehavior::OptionalAppend if stdin_is_terminal => return String::new(),
        StdinPromptBehavior::OptionalAppend => {
            eprintln!("Reading additional input from stdin...");
        }
    }

    let bytes = match read_prompt_input(std::io::stdin().lock()) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("{}", stdin_not_read(&e));
            std::process::exit(1);
        }
    };

    let buffer = match decode_prompt_bytes(&bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{}", stdin_not_read(&e));
            std::process::exit(1);
        }
    };

    if buffer.trim().is_empty() {
        match behavior {
            StdinPromptBehavior::OptionalAppend => String::new(),
            StdinPromptBehavior::RequiredIfPiped | StdinPromptBehavior::Forced => {
                eprintln!("No prompt provided via stdin.");
                std::process::exit(1);
            }
        }
    } else {
        buffer
    }
}

fn prompt_with_stdin_context(prompt: &str, stdin_text: &str) -> String {
    if stdin_text.contains(STDIN_CLOSE_TAG) || stdin_text.contains(STDIN_OPEN_TAG) {
        let encoded = stdin_text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        return format!("{prompt}\n\n<stdin encoding=\"xml-escaped\">\n{encoded}\n{STDIN_CLOSE_TAG}");
    }
    let mut combined = format!("{prompt}\n\n{STDIN_OPEN_TAG}\n{stdin_text}");
    if !stdin_text.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str(STDIN_CLOSE_TAG);
    combined
}

fn resolve_prompt(prompt_arg: Option<String>) -> String {
    match prompt_arg {
        Some(p) if p != "-" => p,
        maybe_dash => {
            let behavior = if matches!(maybe_dash.as_deref(), Some("-")) {
                StdinPromptBehavior::Forced
            } else {
                StdinPromptBehavior::RequiredIfPiped
            };
            read_prompt_from_stdin(behavior)
        }
    }
}

fn resolve_root_prompt(prompt_arg: Option<String>) -> String {
    match prompt_arg {
        Some(prompt) if prompt != "-" => {
            let stdin_text = read_prompt_from_stdin(StdinPromptBehavior::OptionalAppend);
            if stdin_text.is_empty() {
                prompt
            } else {
                prompt_with_stdin_context(&prompt, &stdin_text)
            }
        }
        maybe_dash => resolve_prompt(maybe_dash),
    }
}
