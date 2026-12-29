//! Reads what the recipes of a justfile run. Modules, imports and conditions are not followed.

use super::recipes::joined_lines;
use codex_shell_command::launch::RecipeCommand;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

/// Recipes that need each other. What lies deeper is not followed.
const MAX_DEPTH: usize = 8;

#[derive(Default)]
struct Recipe<'a> {
    /// The name of a parameter, its default, and whether it takes all the rest.
    parameters: Vec<(&'a str, Option<&'a str>, bool)>,
    needs: Vec<&'a str>,
    /// The needs that run behind it.
    follows: Vec<&'a str>,
    body: Vec<&'a str>,
    stays_in_folder: bool,
    interpreter: Option<&'a str>,
}

struct Justfile<'a> {
    recipes: BTreeMap<&'a str, Recipe<'a>>,
    aliases: BTreeMap<&'a str, &'a str>,
    variables: BTreeMap<&'a str, &'a str>,
    settings: BTreeMap<&'a str, &'a str>,
    first: Option<&'a str>,
    folder: PathBuf,
    launch_folder: &'a Path,
}

/// `folder` holds the file, and the launch runs in `launch_folder`.
pub(super) fn commands(text: &str, folder: &Path, launch_folder: &Path, words: &[String]) -> Option<Vec<RecipeCommand>> {
    let mut file = parse(text, launch_folder);
    let working = file.settings.get("working-directory").map_or("", |folder| unquoted(folder));
    file.folder = folder.join(working);
    let mut found = Vec::new();
    let mut words = words.iter().map(String::as_str).peekable();
    if words.peek().is_none() {
        file.collect(file.first?, &[], &mut found, 0)?;
    }
    while let Some(name) = words.next() {
        let recipe = file.recipe(name)?;
        let takes_rest = recipe.parameters.iter().any(|(_, _, rest)| *rest);
        let count = if takes_rest { usize::MAX } else { recipe.parameters.len() };
        let arguments = words.by_ref().take(count).collect::<Vec<_>>();
        file.collect(name, &arguments, &mut found, 0)?;
    }
    Some(found)
}

fn unquoted(text: &str) -> &str {
    text.trim().trim_matches(['"', '\''])
}

fn parse<'a>(text: &'a str, launch_folder: &'a Path) -> Justfile<'a> {
    let mut file = Justfile {
        recipes: BTreeMap::new(), aliases: BTreeMap::new(), variables: BTreeMap::new(), settings: BTreeMap::new(),
        first: None, folder: PathBuf::new(), launch_folder,
    };
    let (mut current, mut attributes) = (None, Vec::new());
    for line in text.lines() {
        if line.starts_with([' ', '\t']) || line.is_empty() {
            if let Some(recipe) = current.and_then(|name| file.recipes.get_mut(name)) {
                recipe.body.push(line);
            }
            continue;
        }
        current = None;
        if line.starts_with('#') {
            continue;
        }
        if let Some(attribute) = line.strip_prefix('[') {
            attributes.push(attribute.trim_end().trim_end_matches(']'));
            continue;
        }
        if let Some((name, value)) = line.split_once(":=") {
            let words = name.split_whitespace().collect::<Vec<_>>();
            match words.as_slice() {
                ["set", name] if value.trim() != "false" => { file.settings.insert(name, value.trim()); }
                ["alias", name] => { file.aliases.insert(name, value.trim()); }
                ["export", name] | [name] => { file.variables.insert(name, value.trim()); }
                _ => {}
            }
        } else if let Some(setting) = line.strip_prefix("set ")
            && !setting.contains(':')
        {
            file.settings.insert(setting.trim(), "true");
        } else if let Some((name, recipe)) = parse_head(line, &attributes) {
            file.first = file.first.or(Some(name));
            file.recipes.insert(name, recipe);
            current = Some(name);
        }
        attributes.clear();
    }
    file
}

/// `name first second='x' *rest: need (other "a") && later`
fn parse_head<'a>(line: &'a str, attributes: &[&'a str]) -> Option<(&'a str, Recipe<'a>)> {
    let mut quote = None;
    let colon = line.char_indices().find_map(|(at, next)| {
        match (next, quote) {
            ('"' | '\'', None) => quote = Some(next),
            (_, Some(open)) if next == open => quote = None,
            (':', None) => return Some(at),
            _ => {}
        }
        None
    })?;
    let mut words = line[..colon].trim_start_matches('@').split_whitespace();
    let name = words.next()?;
    let parameters = words.map(|word| {
        let takes_rest = word.starts_with(['*', '+']);
        let word = word.trim_start_matches(['*', '+', '$']);
        let (name, default) = word.split_once('=').map_or((word, None), |(name, default)| (name, Some(unquoted(default))));
        (name, default, takes_rest)
    }).collect();
    let (needs, follows) = line[colon + 1..].split_once("&&").unwrap_or((&line[colon + 1..], ""));
    let named = |needs: &'a str| {
        needs.split('#').next().unwrap_or_default().split_whitespace()
            .filter(|need| need.starts_with('(') || need.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_'))
            .map(|need| need.trim_matches(['(', ')'])).collect()
    };
    let interpreter = attributes.iter().find_map(|attribute| attribute.strip_prefix("script"));
    Some((name, Recipe {
        parameters,
        needs: named(needs),
        follows: named(follows),
        body: Vec::new(),
        stays_in_folder: attributes.contains(&"no-cd"),
        interpreter: interpreter.map(|name| unquoted(name.trim_matches(['(', ')']))),
    }))
}

impl<'a> Justfile<'a> {
    fn recipe(&self, name: &str) -> Option<&Recipe<'a>> {
        self.recipes.get(name).or_else(|| self.recipes.get(self.aliases.get(name)?))
    }

    fn collect(&self, name: &str, arguments: &[&str], found: &mut Vec<RecipeCommand>, depth: usize) -> Option<()> {
        let recipe = self.recipe(name).filter(|_| depth < MAX_DEPTH)?;
        for need in &recipe.needs {
            self.collect(need, &[], found, depth + 1)?;
        }
        let folder = if recipe.stays_in_folder { self.launch_folder.to_path_buf() } else { self.folder.clone() };
        let start = |argv: &[&str]| RecipeCommand { folder: folder.clone(), argv: argv.iter().map(|word| (*word).to_owned()).collect() };
        let indent = recipe.body.iter().find(|line| !line.trim().is_empty()).map_or(0, |line| line.len() - line.trim_start().len());
        let text = |lines: &[&str]| {
            let lines = lines.iter().map(|line| line.get(indent..).unwrap_or_default()).collect::<Vec<_>>();
            self.expanded(&lines.join("\n"), recipe, arguments)
        };
        let shebang = recipe.body.first().and_then(|line| line.trim().strip_prefix("#!"));
        let interpreter = recipe.interpreter.or_else(|| shebang.map(|path| path.rsplit(['/', ' ']).next().unwrap_or(path)));
        match interpreter {
            Some(interpreter) => {
                let source = text(&recipe.body[usize::from(shebang.is_some())..]);
                found.push(match interpreter.trim_end_matches(char::is_numeric) {
                    "python" => start(&["python", "-c", &source]),
                    "node" => start(&["node", "-e", &source]),
                    "pwsh" | "powershell" => start(&["pwsh", "-Command", &source]),
                    _ => start(&["bash", "-c", &source]),
                });
            }
            None => {
                let shell = self.shell();
                for line in joined_lines(&recipe.body).iter().filter(|line| !line.starts_with('#')) {
                    let line = self.expanded(line.trim_start_matches(['@', '-']), recipe, arguments);
                    found.push(start(&[shell[0], shell[1], &line]));
                }
            }
        }
        for follow in &recipe.follows {
            self.collect(follow, &[], found, depth + 1)?;
        }
        Some(())
    }

    /// The shell of its lines. On Windows one that is set up by a program of the project's own runs
    /// PowerShell, because nothing else is there for it to start.
    fn shell(&self) -> [&'static str; 2] {
        if self.settings.contains_key("windows-powershell") {
            return ["pwsh", "-Command"];
        }
        let shell = self.settings.get("windows-shell").or_else(|| self.settings.get("shell"));
        let program = shell.map(|shell| shell.trim_start_matches('[').split(',').next().map_or("", unquoted).to_ascii_lowercase());
        match program.as_deref().map(|program| program.trim_end_matches(".exe")) {
            None => ["bash", "-c"],
            Some(program) if program.ends_with("bash") || program.ends_with("sh") && !program.ends_with("pwsh") => ["bash", "-c"],
            Some("cmd") => ["cmd", "/c"],
            Some(_) => ["pwsh", "-Command"],
        }
    }

    /// The text with its `{{ }}` replaced. A part that is no plain name stays as one unknown word.
    fn expanded(&self, text: &str, recipe: &Recipe<'_>, arguments: &[&str]) -> String {
        let value = |name: &str| {
            let at = recipe.parameters.iter().position(|(parameter, _, _)| *parameter == name);
            if let Some(at) = at {
                let (_, default, takes_rest) = recipe.parameters[at];
                let given = arguments.get(at..).unwrap_or_default();
                let given = if takes_rest { given } else { given.get(..1).unwrap_or_default() };
                return if given.is_empty() { default.unwrap_or_default().to_owned() } else { given.join(" ") };
            }
            match self.variables.get(name) {
                Some(value) if value.starts_with(['"', '\'']) => unquoted(value).to_owned(),
                _ => "computed".to_owned(),
            }
        };
        let mut text = text.to_owned();
        if self.settings.contains_key("positional-arguments") || text.contains("$args[") {
            for (at, argument) in arguments.iter().enumerate() {
                text = text.replace(&format!("$($args[{}])", at + 1), argument).replace(&format!("$args[{}]", at + 1), argument).replace(&format!("${}", at + 1), argument);
            }
            text = text.replace("\"$@\"", &arguments.join(" "));
        }
        let (mut expanded, mut rest) = (String::new(), text.as_str());
        while let Some((before, after)) = rest.split_once("{{") {
            let Some((name, after)) = after.split_once("}}") else { break };
            expanded.push_str(before);
            expanded.push_str(&value(name.trim()));
            rest = after;
        }
        expanded + rest
    }
}
