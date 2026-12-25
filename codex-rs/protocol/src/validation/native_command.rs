//! Recognizes a natively supported validation command.

/// Exact named inputs for fresh native execution evidence, never a cache key.
/// This is a receipt grammar, not permission to execute the command.
pub const NATIVE_VALIDATION_HELP: &str = "Use an absolute executable. Supported: node.exe --check|-c FILE.cjs|FILE.mjs; cargo.exe check --manifest-path ABS/Cargo.toml -p PACKAGE [--locked]; tsc.exe (or node.exe ABS/node_modules/typescript/bin/tsc) --noEmit --project ABS/tsconfig.json. Project receipts cover the named project tree minus .git, target (Cargo) or node_modules (TypeScript), plus tool and explicit script, up to 256 files/256 MiB. External dependencies and environment are not certified.";

#[derive(Clone, Copy, Debug)]
pub enum NativeValidation<'a> {
    Syntax(&'a std::path::Path),
    Cargo(&'a std::path::Path),
    TypeScript { config: &'a std::path::Path, script: Option<&'a std::path::Path> },
}

impl<'a> NativeValidation<'a> {
    pub fn parse(argv: &'a [String]) -> Option<Self> {
        use std::path::{Component, Path};
        let (program, args) = argv.split_first()?;
        let literal = |path: &Path| !path.as_os_str().is_empty()
            && !path.components().any(|c| c == Component::ParentDir)
            && path.components().all(|c| !matches!(c, Component::Normal(name)
                if name.to_string_lossy().contains(['*', '?', '\0'])));
        let tool = Path::new(program);
        if !tool.is_absolute() || !literal(tool) { return None; }
        let name = tool.file_name()?.to_str()?;
        let node = name.eq_ignore_ascii_case("node.exe");
        if node && let [flag, source] = args && matches!(flag.as_str(), "--check" | "-c") {
            let path = Path::new(source);
            return (literal(path) && !source.starts_with('-')
                && (path.is_absolute() || (!path.has_root() && !matches!(path.components().next(), Some(Component::Prefix(_)))))
                && matches!(path.extension()?.to_str()?, "cjs" | "mjs")).then_some(Self::Syntax(path));
        }
        if name.eq_ignore_ascii_case("cargo.exe") {
            let [verb, manifest_flag, manifest, flag, package, rest @ ..] = args else { return None; };
            let path = Path::new(manifest);
            return (verb == "check" && manifest_flag == "--manifest-path"
                && path.is_absolute() && literal(path) && path.ends_with("Cargo.toml")
                && matches!(flag.as_str(), "-p" | "--package") && !package.is_empty()
                && !package.starts_with('-') && !package.contains(['*', '?', '[', ']', '$', '`', '\0'])
                && (rest.is_empty() || matches!(rest, [opt] if opt == "--locked")))
                .then_some(Self::Cargo(path));
        }
        let (script, args) = if node {
            let (script, tail) = args.split_first()?;
            let path = Path::new(script);
            if !path.is_absolute() || !literal(path) || !path.ends_with("node_modules/typescript/bin/tsc") {
                return None;
            }
            (Some(path), tail)
        } else if name.eq_ignore_ascii_case("tsc.exe") {
            (None, args)
        } else { return None; };
        let [check, project, config] = args else { return None; };
        let config = Path::new(config);
        (check == "--noEmit" && matches!(project.as_str(), "-p" | "--project")
            && config.is_absolute() && literal(config) && config.ends_with("tsconfig.json"))
            .then_some(Self::TypeScript { config, script })
    }

    pub fn source(self) -> &'a std::path::Path {
        match self {
            Self::Syntax(path) | Self::Cargo(path) | Self::TypeScript { config: path, .. } => path,
        }
    }
}
