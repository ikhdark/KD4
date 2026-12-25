//! Owns decoding of a Node package-manager invocation.

pub(in crate::validation) fn node_command_index(binary: &str, args: &[String]) -> Option<usize> {
    let mut index = 0;
    while let Some(argument) = args.get(index) {
        if argument == "--" {
            return args.get(index + 1).map(|_| index + 1);
        }
        let takes_value = node_project_option_takes_value(binary, argument);
        if takes_value {
            index += 2;
        } else if argument.starts_with('-') {
            index += 1;
        } else {
            return Some(index);
        }
    }
    None
}

// A missing or opaque child is still an exec invocation: it cannot inherit
// the caller's repository runner or working directory.
pub(in crate::validation) fn node_exec_arguments<'a>(binary: &str, args: &'a [String]) -> Option<&'a [String]> {
    if !matches!(binary, "npm" | "pnpm" | "yarn") {
        return None;
    }
    let index = node_command_index(binary, args)?;
    (args[index] == "exec").then_some(&args[index + 1..])
}

pub(in crate::validation) fn node_project_option_takes_value(binary: &str, option: &str) -> bool {
    matches!(
        (binary, option),
        ("npm" | "npx", "--prefix" | "--workspace" | "-w")
            | ("pnpm", "--dir" | "-C" | "--filter" | "-F" | "--filter-prod")
            | ("yarn", "--cwd")
    )
}

pub(in crate::validation) enum NodeExecChild<'a> {
    Command(&'a str, &'a [String]),
    Shell(&'a str),
}

/// npm recognizes package and workspace selectors and a literal shell call
/// after `exec`. Do not interpret their option values as positional children.
pub(in crate::validation) fn node_exec_child<'a>(binary: &str, mut args: &'a [String]) -> Option<NodeExecChild<'a>> {
    let mut call = None;
    while let Some((head, tail)) = args.split_first() {
        if head == "--" {
            args = tail;
            break;
        }
        if !head.starts_with('-') {
            break;
        }
        if binary != "npm" {
            return None;
        }
        let (option, inline_value) = head
            .split_once('=')
            .map_or((head.as_str(), None), |(option, value)| (option, Some(value)));
        let is_call = matches!(option, "--call" | "-c");
        if !(is_call || node_project_option_takes_value(binary, option) || option == "--package") {
            return None;
        }
        let (value, remaining) = if let Some(value) = inline_value {
            (value, tail)
        } else {
            let (value, remaining) = tail.split_first()?;
            (value.as_str(), remaining)
        };
        if is_call {
            call = Some(value);
        }
        args = remaining;
    }
    if let Some(script) = call {
        // npm rejects --call together with positional arguments.
        return args.is_empty().then_some(NodeExecChild::Shell(script));
    }
    let (program, args) = args.split_first()?;
    (!program.starts_with('-')).then_some(NodeExecChild::Command(program.as_str(), args))
}
