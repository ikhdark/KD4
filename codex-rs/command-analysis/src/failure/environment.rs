//! Recognizes what the machine, a missing file or a missing program does to a run: wording,
//! system error numbers and NTSTATUS exit codes.

use super::FailureClass;

/// Lowercase wording by class, the class that explains the others first.
const WORDING: &[(FailureClass, &[&str])] = &[
    (
        FailureClass::OutOfResources,
        &[
            "paging file is too small",
            "not enough space on the disk",
            "no space left on device",
            "disk is full",
            "insufficient system resources",
            "not enough memory resources",
            "out of memory",
            "out of heap space",
            "outofmemoryexception",
            "memory allocation of ",
        ],
    ),
    (
        FailureClass::FileInUse,
        &[
            "being used by another process",
            "another process has locked",
            "user-mapped section open",
            "another git process seems to be running",
            "only one usage of each socket address",
        ],
    ),
    (
        FailureClass::MissingProgram,
        &[
            "is not recognized as a name of a cmdlet",
            "is not recognized as the name of a cmdlet",
            "is not recognized as an internal or external command",
            "program not found",
            "command not found",
            "no such command: ",
        ],
    ),
    (
        FailureClass::ToolchainMismatch,
        &[
            "compiled against a different node.js version",
            "is not a valid win32 application",
            "only accepted on the nightly compiler",
            "cannot be built because it requires rustc",
        ],
    ),
    (
        FailureClass::AccessDenied,
        &[
            "access is denied",
            "permission denied",
            "requires elevation",
            "running scripts is disabled on this system",
        ],
    ),
    (
        FailureClass::MissingPath,
        &[
            "cannot find path",
            "the system cannot find the file",
            "the system cannot find the path",
            "no such file or directory",
            "volume label syntax is incorrect",
            "could not find a part of the path",
            "could not find file",
            "could not find `cargo.toml`",
            "cannot find module",
            "cannot find package",
            "no module named",
            "did not match any file",
            "unknown revision or path not in the working tree",
            "path does not exist",
        ],
    ),
    (
        FailureClass::Network,
        &[
            "could not resolve host",
            "no such host is known",
            "remote name could not be resolved",
            "name resolution",
            "unable to connect to the remote server",
            "could not connect to server",
            "failed to connect to",
            "actively refused it",
            "connection refused",
            "connection reset",
            "connection timed out",
            "network is unreachable",
            "certificate verify failed",
            "unable to get local issuer certificate",
            "tls handshake",
            "ssl connection could not be established",
            "spurious network error",
            "status code does not indicate success",
            "requested url returned error",
            "you're using offline mode",
            "--offline was specified",
            "fetch failed",
            "(http 4",
            "(http 5",
            "the network was disabled",
        ],
    ),
];

/// Codes of Node, as it writes them.
const NODE_CODES: &[(&str, FailureClass)] = &[
    ("ENOSPC", FailureClass::OutOfResources),
    ("ENOMEM", FailureClass::OutOfResources),
    ("EMFILE", FailureClass::OutOfResources),
    ("EBUSY", FailureClass::FileInUse),
    ("EADDRINUSE", FailureClass::FileInUse),
    ("EPERM", FailureClass::AccessDenied),
    ("EACCES", FailureClass::AccessDenied),
    ("ENOENT", FailureClass::MissingPath),
    ("MODULE_NOT_FOUND", FailureClass::MissingPath),
    ("ENOTFOUND", FailureClass::Network),
    ("ECONNREFUSED", FailureClass::Network),
    ("ECONNRESET", FailureClass::Network),
    ("ETIMEDOUT", FailureClass::Network),
    ("EAI_AGAIN", FailureClass::Network),
];

/// What a launcher says with the system error of a program that it did not find.
const LAUNCHES: [&str; 6] = [
    "could not execute process",
    "failed to execute",
    "failed to spawn",
    "failed to run",
    "trying to start process",
    "spawn ",
];

const PROGRAM_FILES: [&str; 3] = [".exe", ".dll", ".pdb"];

/// The class that a message names, if the environment or the command line is at fault.
pub(super) fn message_class(message: &str) -> Option<FailureClass> {
    let text = message.to_ascii_lowercase();
    let worded = || {
        WORDING
            .iter()
            .find(|(_, wording)| wording.iter().any(|words| text.contains(words)))
            .map(|&(class, _)| class)
    };
    let coded = || {
        NODE_CODES
            .iter()
            .find(|(code, _)| message.contains(code))
            .map(|&(_, class)| class)
    };
    let class = system_error_class(&text)
        .or_else(worded)
        .or_else(coded)
        .or_else(|| printed_exit_class(&text))?;
    Some(match class {
        FailureClass::MissingPath if LAUNCHES.iter().any(|launch| text.contains(launch)) => {
            FailureClass::MissingProgram
        }
        // Windows denies removing or replacing a program that runs.
        FailureClass::AccessDenied
            if text.contains("failed to remove file")
                && PROGRAM_FILES.iter().any(|kind| text.contains(kind)) =>
        {
            FailureClass::FileInUse
        }
        class => class,
    })
}

/// `(os error 5)` from Rust, `[WinError 5]` from Python and `Os { code: 5, ... }` from a panic.
fn system_error_class(text: &str) -> Option<FailureClass> {
    ["os error ", "winerror ", "os { code: "]
        .iter()
        .find_map(|label| {
            let (_, rest) = text.split_once(label)?;
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            system_error_number(rest[..digits].parse().ok()?)
        })
}

fn system_error_number(number: u32) -> Option<FailureClass> {
    Some(match number {
        2 | 3 | 123 | 126 | 206 | 267 => FailureClass::MissingPath,
        5 | 740 | 1314 | 10013 => FailureClass::AccessDenied,
        32 | 33 | 1224 | 10048 => FailureClass::FileInUse,
        4 | 8 | 14 | 39 | 112 | 1450 | 1453 | 1455 | 1816 => FailureClass::OutOfResources,
        193 | 216 => FailureClass::ToolchainMismatch,
        53 | 64 | 67 | 10050..=10054 | 10060 | 10061 | 10065 | 11001..=11004 => {
            FailureClass::Network
        }
        _ => return None,
    })
}

/// Cargo prints the exit code of a process that crashed as `(exit code: 0xc0000005, ...)`.
fn printed_exit_class(text: &str) -> Option<FailureClass> {
    let (_, rest) = text.split_once("exit code: 0x")?;
    status_class(u32::from_str_radix(rest.get(..8)?, 16).ok()?)
}

pub(super) fn exit_class(exit_code: i32) -> Option<FailureClass> {
    match exit_code {
        // cmd.exe did not find the program.
        9009 => Some(FailureClass::MissingProgram),
        code => status_class(code.cast_unsigned()),
    }
}

/// Names an exit code that the system gave, for a run that printed nothing of its own.
pub(super) fn exit_description(exit_code: i32) -> Option<String> {
    let status = exit_code.cast_unsigned();
    status_class(status)?;
    Some(match status_name(status) {
        Some(name) => format!("exit code 0x{status:08X} ({name})"),
        None => format!("exit code 0x{status:08X}"),
    })
}

fn status_class(status: u32) -> Option<FailureClass> {
    Some(match status {
        // Stopped from the keyboard or with its console.
        0xC000_013A => return None,
        0xC000_0017 | 0xC000_009A | 0xC000_012D | 0xC000_0142 => FailureClass::OutOfResources,
        0xC000_0022 => FailureClass::AccessDenied,
        0xC000_0135 => FailureClass::MissingPath,
        0xC000_007B | 0xC000_0139 => FailureClass::ToolchainMismatch,
        0xC000_0000..=0xC000_FFFF | 0x8000_0003 | 0xE06D_7363 => FailureClass::Crash,
        _ => return None,
    })
}

fn status_name(status: u32) -> Option<&'static str> {
    Some(match status {
        0x8000_0003 => "STATUS_BREAKPOINT",
        0xC000_0005 => "STATUS_ACCESS_VIOLATION",
        0xC000_0006 => "STATUS_IN_PAGE_ERROR",
        0xC000_0017 => "STATUS_NO_MEMORY",
        0xC000_001D => "STATUS_ILLEGAL_INSTRUCTION",
        0xC000_0022 => "STATUS_ACCESS_DENIED",
        0xC000_007B => "STATUS_INVALID_IMAGE_FORMAT",
        0xC000_0094 => "STATUS_INTEGER_DIVIDE_BY_ZERO",
        0xC000_00FD => "STATUS_STACK_OVERFLOW",
        0xC000_012D => "STATUS_COMMITMENT_LIMIT",
        0xC000_0135 => "STATUS_DLL_NOT_FOUND",
        0xC000_0139 => "STATUS_ENTRYPOINT_NOT_FOUND",
        0xC000_0142 => "STATUS_DLL_INIT_FAILED",
        0xC000_0374 => "STATUS_HEAP_CORRUPTION",
        0xC000_0409 => "STATUS_STACK_BUFFER_OVERRUN",
        0xC000_0420 => "STATUS_ASSERTION_FAILURE",
        0xE06D_7363 => "unhandled C++ exception",
        _ => return None,
    })
}
