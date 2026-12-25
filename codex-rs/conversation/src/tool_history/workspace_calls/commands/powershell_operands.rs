//! Owns which PowerShell cmdlet arguments are path operands.

/// Returns the literal path operands of a PowerShell cmdlet, or `None` when an
/// operand is a wildcard or another dynamic form the parser cannot scope.
pub(super) fn powershell_path_operands(
    arguments: &[String],
    value_parameters: &[&str],
    positional_pattern: bool,
) -> Option<Vec<String>> {
    const COMMON_VALUE_PARAMETERS: &[&str] = &[
        "-erroraction",
        "-ea",
        "-warningaction",
        "-wa",
        "-informationaction",
        "-ia",
        "-errorvariable",
        "-ev",
        "-warningvariable",
        "-wv",
        "-informationvariable",
        "-iv",
        "-outvariable",
        "-ov",
        "-outbuffer",
        "-ob",
        "-pipelinevariable",
        "-pv",
        "-pathtype",
        "-encoding",
        "-credential",
        "-stream",
        "-context",
        "-culture",
    ];
    let mut paths = Vec::new();
    let mut expecting = None::<bool>;
    // Named parameters bind before positional arguments, even when they occur
    // after the path. Only skip a positional pattern when none was named.
    let mut positional_skipped = arguments
        .iter()
        .any(|argument| argument.eq_ignore_ascii_case("-pattern"));
    for argument in arguments {
        if let Some(is_path) = expecting.take() {
            if is_path {
                paths.push(argument.clone());
            } else if argument.starts_with('-') {
                // A flag following a value parameter means the value was omitted.
                return None;
            }
            continue;
        }
        let lower = argument.to_ascii_lowercase();
        if argument.starts_with('-') && !argument.starts_with("--") {
            if matches!(lower.as_str(), "-path" | "-literalpath" | "-lp") {
                expecting = Some(true);
            } else if value_parameters.contains(&lower.as_str())
                || COMMON_VALUE_PARAMETERS.contains(&lower.as_str())
            {
                expecting = Some(false);
            }
            continue;
        }
        if positional_pattern && !positional_skipped {
            // `Select-String pattern path...`: the first positional operand is the pattern.
            positional_skipped = true;
            continue;
        }
        paths.push(argument.clone());
    }
    if expecting.is_some() {
        return None;
    }
    Some(paths)
}
