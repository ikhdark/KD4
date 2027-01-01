//! Owns whether an observed program ran a changed file as it is now and gave a result.

use codex_shell_command::launch::AppServer;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use super::Miss;
use super::command::Asked;
use super::visit::Visitor;
use super::build::Build;
use super::command::Command;
use super::command::Outcome;
use super::command::Process;
use super::command::Response;
use super::crates::library_of;
use super::edit::Edit;
use super::edit::SERVED;
use super::launch::BuiltPart;
use super::launch::Code;
use super::launch::Ends;
use super::launch::Run;
use super::libraries::Library;
use super::modules::C;
use super::names::file_key;
use super::program::Holds;
use super::program::Program;
use super::program::Scripts;
use super::program::Sources;

/// What a decision about several files works with.
pub(super) struct Case<'a> {
    pub(super) commands: &'a VecDeque<Command>,
    pub(super) runs: &'a [Started<'a>],
    /// Only full and partial builds, grouped by command in the snapshot's original order.
    compilers: Vec<(usize, &'a Process)>,
    sources: &'a Sources,
    scripts: Scripts,
    /// The names of the edited files that a program can load when it runs.
    names: BTreeSet<String>,
    /// Resolve each folder and package once per decision. Links and manifests can change between decisions.
    folders: BTreeMap<PathBuf, String>,
    libraries: BTreeMap<PathBuf, Option<String>>,
    /// Whether what a build wrote at a time uses one of its libraries, by the address of that library.
    used: BTreeMap<(usize, SystemTime), Option<bool>>,
}

impl Command {
    pub(super) fn passed_run(&self) -> Option<String> {
        self.processes.iter().enumerate().rev().find_map(|(index, process)| {
            let run = process.launch.runs.last()?;
            let asked = process.asked.iter().max_by_key(|asked| asked.at).map(AsRef::as_ref);
            let started = Started { command: self, process, index, asked };
            (!matches!(run.code, Code::Unknown | Code::Installed) && !self.forwards_entry(index)
                && self.outcome(process) == Outcome::Passed && started.result(run).is_ok())
                .then(|| run.text.clone())
        })
    }

    pub(super) fn formatted_at(&self, time: SystemTime) -> bool {
        self.processes.iter().any(|process| process.launch.only_formats && process.lived_at(time))
    }

    /// A wrapper such as tsx or a virtual environment can start the very same entry again.
    /// Its own success says nothing about the result of the inner program.
    fn forwards_entry(&self, index: usize) -> bool {
        fn entry(run: &Run) -> Option<&str> {
            match &run.code {
                Code::Files(files) => files.entry.as_deref(),
                _ => None,
            }
        }
        self.processes[index].launch.runs.iter().filter_map(entry).any(|file| {
            self.processes.iter().enumerate().any(|(other, process)| {
                process.launch.runs.iter().filter_map(entry).any(|name| name == file)
                    && self.ancestors(other).any(|parent| parent == index)
            })
        })
    }
}

/// Command lifetimes can overlap. Use the starts of the actual programs, not their wrappers.
pub(super) fn ordered_runs(commands: &VecDeque<Command>) -> Vec<Started<'_>> {
    let mut runs = Vec::new();
    for command in commands {
        for (index, process) in command.processes.iter().enumerate() {
            if !process.launch.runs.is_empty() && !command.forwards_entry(index) {
                if process.asked.is_empty() {
                    runs.push(Started { command, process, index, asked: None });
                } else {
                    runs.extend(process.asked.iter().map(|asked| Started { command, process, index, asked: Some(asked) }));
                }
            }
        }
    }
    runs.sort_by_key(Started::at);
    runs
}

/// How much a miss says about the file: a command that can have had nothing to do with it is the
/// weakest hint, and a server that would hand out any file comes next.
pub(super) fn hint(miss: Miss) -> u8 {
    match miss {
        Miss::Unseen => 0,
        Miss::NoBrowser => 1,
        _ => 2,
    }
}

pub(super) struct Started<'a> {
    pub(super) command: &'a Command,
    pub(super) process: &'a Process,
    pub(super) index: usize,
    asked: Option<&'a Asked>,
}

impl Started<'_> {
    pub(super) fn at(&self) -> SystemTime {
        self.asked.map_or(self.process.details.started, |asked| asked.at)
    }

    pub(super) fn occurrence(&self) -> u64 {
        self.asked.map_or(self.command.occurrence, |asked| asked.occurrence)
    }

    pub(super) fn visitor_key(&self) -> Option<String> {
        self.asked.map(|asked| format!("{:?}:{:?}", asked.by, asked.target))
    }

    fn current(&self, edit: &Edit) -> bool {
        let process = self.process;
        process.is_after(edit.at) || process.launch.follows_changes && match self.asked {
            Some(asked) => edit.at <= asked.started,
            None => self.command.printed_at.is_some_and(|at| edit.at <= at && self.command.shows_output_of(self.index)),
        }
    }

    fn used(&self, server: AppServer, edit: &Edit, static_file: bool) -> Result<(), Miss> {
        let asked = self.asked.ok_or(Miss::Unused)?;
        match server {
            AppServer::Runs => Ok(()),
            AppServer::Delivers if asked.by != Visitor::Browser => Err(Miss::NoBrowser),
            AppServer::Delivers if asked.started < edit.at => Err(Miss::Outdated),
            AppServer::Delivers if static_file => match &asked.served {
                Some(served) => {
                    let revision = served.get(&edit.key).ok_or(Miss::Unseen)?;
                    up_to_date(edit.matches(revision))
                }
                // The routes of the server decide what the page is. That can be a template or a
                // file that it hands out as it is, but not just any script of the project.
                None if edit.is_static() => Ok(()),
                None => Err(Miss::Unseen),
            },
            AppServer::Delivers => Ok(()),
        }
    }

    /// A real exit code belongs to this process, even when a later command hides it.
    fn result(&self, run: &Run) -> Result<(), Miss> {
        let command = self.command;
        let process = self.process;
        let printed = &command.printed;
        if let Some(asked) = self.asked && asked.listener != self.index
            && let Outcome::Failed(code) = command.outcome(&command.processes[asked.listener])
        {
            return Err(Miss::Failed(code));
        }
        if self.asked.is_some_and(|asked| asked.response == Response::Refused) {
            return Err(Miss::Refused);
        }
        if matches!(run.code, Code::Built { .. }) && printed.has_no_program {
            return Err(Miss::NotBuilt);
        }
        let outcome = command.outcome(process);
        match (run.ends, outcome) {
            (_, Outcome::Unproven) => Err(Miss::Unused),
            // Windows also reports exit 1 when a client terminates its temporary
            // server after reading the response. Keep that exit, not a clean stop.
            (Ends::AsProgram, Outcome::Failed(1)) if !printed.has_crashed
                && self.asked.is_some_and(|asked| asked.response == Response::ReturnedToParent) => Ok(()),
            (_, Outcome::Failed(code)) => Err(if printed.has_crashed { Miss::Crashed } else { Miss::Failed(code) }),
            _ if command.is_outlived_by(process) && self.asked.is_none() && !command.shows_output_of(self.index) => {
                Err(Miss::Unused)
            }
            (Ends::WithShell | Ends::Unseen, _) if printed.has_shell_error => Err(Miss::Crashed),
            (Ends::WithShell, Outcome::Passed) => Ok(()),
            (Ends::Unseen, Outcome::Passed) if command.shows_output_of(self.index) => Ok(()),
            (Ends::WithShell | Ends::Unseen, _) => Err(Miss::Unused),
            (Ends::AsProgram, Outcome::Passed | Outcome::Cut) => Ok(()),
            (Ends::AsProgram, Outcome::Open) if printed.has_crashed => Err(Miss::Crashed),
            (Ends::AsProgram, Outcome::Open) if self.asked.is_some() => Ok(()),
            (Ends::AsProgram, Outcome::Open) => {
                let serves = printed.serves || !process.ports.is_empty() || match &run.code {
                    Code::Files(files) => files.serves,
                    Code::Project(_) | Code::Deployed { .. } => true,
                    _ => false,
                };
                let observed = command.shows_output_of(self.index) || command.got_input && process.end.is_none();
                if observed && !serves { Ok(()) } else { Err(Miss::Unused) }
            }
        }
    }

    /// None if there is no link between the edited file and this run.
    pub(super) fn shows(&self, run: &Run, edit: &Edit, case: &mut Case<'_>) -> Option<Result<(), Miss>> {
        let result = |fresh: bool| if fresh { self.result(run) } else { Err(Miss::Outdated) };
        let served = |server, fresh, static_file| {
            let used = self.used(server, edit, static_file);
            // An unvisited page cannot receive even a failure for another page.
            if used == Err(Miss::Unseen) { used } else { result(fresh).and(used) }
        };
        let current = self.current(edit);
        if edit.is_script_deletion() {
            if let Some(asked) = self.asked && asked.by == Visitor::Browser {
                if asked.started < edit.at && asked.got(&edit.key) {
                    return Some(Err(Miss::Outdated));
                }
                let same_page = |before: &Asked| before.started < edit.at && before.response != Response::Refused
                    && before.got(&edit.key) && asked.served.iter().flat_map(BTreeMap::keys).any(|key| {
                        super::names::has_ending(Path::new(key), &["html", "htm"]) && before.got(key)
                    });
                if case.runs.iter().filter_map(|run| run.asked).any(same_page) {
                    return Some(result(asked.started >= edit.at));
                }
            }
            let Code::Files(files) = &run.code else { return None };
            // A missing literal import is still a link. If it was removed from the
            // consumer too, a prior launch must have loaded it through that entry.
            if self.process.details.started < edit.at {
                return (files.files.contains(&edit.key) && files.entry.as_ref() != Some(&edit.key))
                    .then_some(Err(Miss::Outdated));
            }
            let former = files.entry.as_ref().is_some_and(|entry| {
                entry != &edit.key && files.files.contains(entry) && case.runs.iter().any(|prior| {
                    prior.process.details.started < edit.at && prior.process.launch.runs.iter().any(|run| {
                        matches!(&run.code, Code::Files(before)
                            if before.entry.as_ref() == Some(entry) && before.files.contains(&edit.key))
                    })
                })
            });
            let missing = files.missing.contains(&edit.key) || edit.is_web() && (
                files.missing.contains(&file_key(&edit.path.with_extension("")))
                || edit.path.file_stem().is_some_and(|name| name == "index")
                    && edit.path.parent().is_some_and(|folder| files.missing.contains(&file_key(folder)))
            );
            return (missing || former).then(|| result(current));
        }
        match &run.code {
            Code::Program(program) => self.holds(program, run, edit, case).map(|state| state.and_then(|()| self.result(run))),
            Code::Built { build, is_built_now } => build.covers(edit).then(|| {
                let compiled = *is_built_now || case.builds().any(|(process, build)| {
                    build.covers(edit) && process.is_after(edit.at) && self.after_success(process)
                });
                result(current && compiled)
            }),
            Code::Files(files) => {
                if edit.is_in(&["html", "htm"]) && !files.browser_page {
                    return files.serves.then(|| served(AppServer::Delivers, true, true));
                }
                if files.files.contains(&edit.key) {
                    return Some(result(current));
                }
                if let Some(fresh) = self.bundled(&files.built, edit, case, &run.place) {
                    return Some(result(current && fresh));
                }
                if files.serves && edit.is_web() && edit.is_near(&run.place) && edit.is_app_code(&run.place) {
                    return Some(served(AppServer::Delivers, true, true));
                }
                if (edit.is_web() || edit.is_in(&["py", "pyw"])) && edit.is_below(&files.folders) {
                    return Some(result(current));
                }
                (files.entry.as_ref() == Some(&edit.key)).then_some(Err(Miss::Unseen))
            }
            Code::Project(project) => {
                if !edit.served_from(&project.folders) || !(edit.is_in(project.languages) || edit.is_web()) {
                    return None;
                }
                if edit.is_static() || !edit.is_in(project.languages) || project.static_only && edit.is_web() {
                    return Some(served(AppServer::Delivers, true, true));
                }
                let built = self.bundled(&project.built, edit, case, &run.place);
                let fresh = built.unwrap_or(current || project.server == AppServer::Delivers);
                Some(served(project.server, fresh, false))
            }
            Code::Deployed { folders, .. } => {
                let shown = (edit.is_in(SERVED) || edit.is_web()) && edit.served_from(folders);
                let server = if edit.is_static() { AppServer::Delivers } else { AppServer::Runs };
                shown.then(|| served(server, current, edit.is_static()))
            }
            Code::Open { files, words, endings } => {
                let named = edit.is_in(endings) && (words.name_file(&edit.path) || words.name_folder(&edit.path));
                (files.contains(&edit.key) || named || edit.is_run_directly_by(words)).then(|| result(current))
            }
            Code::Unknown => (current && edit.is_near(&run.place)).then_some(Err(Miss::Unseen)),
            Code::Installed => None,
        }
    }

    fn after_success(&self, build: &Process) -> bool {
        matches!(build.end, Some((at, 0)) if self.process.is_after(at))
    }

    /// A linked library's own loaded output takes precedence over a possible copy in
    /// the application's bundle. A build of the library never refreshes the bundle.
    fn bundled(&self, parts: &[BuiltPart], edit: &Edit, case: &Case<'_>, place: &str) -> Option<bool> {
        if !edit.is_web() || !edit.is_app_code(place) {
            return None;
        }
        let own = parts.iter().find(|part| edit.belongs_to(&part.package));
        let part = own.or_else(|| parts.iter().find(|part| part.linked.iter().any(|linked| edit.belongs_to(linked))))?;
        let Some(written) = part.written.filter(|at| self.process.is_after(*at)) else { return Some(false) };
        if case.fresh(edit, written) {
            return Some(true);
        }
        // If it wrote other output but not what this process loaded, that was another build.
        Some(case.builds().any(|(process, build)| {
            build.refreshes(&part.package) && process.is_after(edit.at) && self.after_success(process)
                && part.newest.unwrap_or(written) < process.details.started
        }))
    }

    /// Whether the program holds the edited file as it is now. None if it has nothing to do with it.
    fn holds(&self, program: &Program, run: &Run, edit: &Edit, case: &mut Case<'_>) -> Option<Result<(), Miss>> {
        let contained = match case.sources.held(program, edit, &mut case.scripts) {
            Holds::Current => Some(Ok(())),
            Holds::Older => Some(Err(Miss::Outdated)),
            Holds::Nothing => None,
            Holds::AsWritten(written) => {
                let fresh = written.is_some_and(|at| self.process.is_after(at) && case.fresh(edit, at));
                Some(up_to_date(fresh).and_then(|()| {
                    if case.sources.leave_out(program, edit) { Err(Miss::Unreferenced) } else { Ok(()) }
                }))
            }
            Holds::Unknown => {
                let parts = program.parts.iter().filter(|at| self.process.is_after(**at));
                best(parts.filter_map(|&at| case.made(edit, at, &program.path)))
            }
        };
        contained.or_else(|| {
            let name = edit.path.file_name()?.to_string_lossy();
            let can_load = !edit.is_compiled() && !edit.deleted && edit.is_near(&run.place);
            (can_load && case.sources.names(program, &name, &case.names)).then(|| {
                if !edit.is_static() {
                    up_to_date(self.current(edit))
                } else if program.written.is_some_and(|written| edit.at <= written) {
                    self.used(AppServer::Delivers, edit, true)
                } else {
                    // The name can be that of an embedded copy, which an older program has from before the edit.
                    Err(Miss::Unseen)
                }
            })
        })
    }
}

/// What the process compiles, for a library or a program.
fn compiled(process: &Process) -> Option<&Build> {
    process.launch.part.as_ref().or(process.launch.build.as_ref())
}

fn up_to_date(is_fresh: bool) -> Result<(), Miss> {
    if is_fresh { Ok(()) } else { Err(Miss::Outdated) }
}

/// One part that holds the file as it is now is enough.
fn best(mut states: impl Iterator<Item = Result<(), Miss>>) -> Option<Result<(), Miss>> {
    let first = states.next()?;
    if first.is_ok() || states.any(|state| state.is_ok()) { Some(Ok(())) } else { Some(first) }
}

impl<'a> Case<'a> {
    pub(super) fn new(
        commands: &'a VecDeque<Command>,
        runs: &'a [Started<'a>],
        sources: &'a Sources,
        names: BTreeSet<String>,
    ) -> Self {
        let mut compilers = Vec::new();
        for (index, command) in commands.iter().enumerate() {
            for process in &command.processes {
                if process.launch.build.is_some() || process.launch.part.is_some() {
                    compilers.push((index, process));
                }
            }
        }
        Self { commands, runs, compilers, sources, scripts: Scripts::default(), names, folders: BTreeMap::new(), libraries: BTreeMap::new(), used: BTreeMap::new() }
    }

    fn folder_key(&mut self, folder: &Path) -> &String {
        self.folders.entry(folder.to_owned()).or_insert_with(|| file_key(folder))
    }

    fn builds(&self) -> impl Iterator<Item = (&'a Process, &'a Build)> {
        self.compilers.iter().filter_map(|&(_, process)| Some((process, process.launch.build.as_ref()?)))
    }

    fn lived_at(&self, time: SystemTime) -> impl Iterator<Item = &'a Process> {
        self.compilers.iter().map(|&(_, process)| process).filter(move |process| process.lived_at(time))
    }

    /// Inputs can have been read by the outermost build before a nested compiler starts. A compiler that was
    /// told to write the program comes before the builds of other agents that ran at the same time.
    fn writer(&mut self, written: SystemTime, program: &Path) -> Option<(&'a Process, &'a Build)> {
        let name = program.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        let key = program.parent().map(|folder| format!("{}\\{name}", self.folder_key(folder)));
        let is_other = |build: &Build| !key.as_ref().is_some_and(|key| build.is_told_to_write(key));
        let builds = self.builds().filter(|(process, _)| process.lived_at(written));
        builds.min_by_key(|(process, build)| (is_other(build), process.details.started))
    }

    /// For a known input, an independent build cannot age the output just because it
    /// overlapped the write. Keep the earliest start within each possible producer's
    /// command, including outer builds. Without a match retain the conservative bound.
    fn fresh(&self, edit: &Edit, written: SystemTime) -> bool {
        if edit.at > written {
            return false;
        }
        let mut matched = false;
        let mut earlier = false;
        for command in self.compilers.chunk_by(|a, b| a.0 == b.0) {
            let mut covers = false;
            let mut began_before_edit = false;
            for &(_, process) in command {
                let Some(build) = &process.launch.build else { continue };
                if process.lived_at(written) {
                    covers |= build.covers(edit);
                    began_before_edit |= !process.is_after(edit.at);
                }
            }
            if covers && began_before_edit {
                return false;
            }
            matched |= covers;
            earlier |= began_before_edit;
        }
        matched || !earlier
    }

    /// Whether what was written at this time beside the program holds the edited file as it is now, by
    /// the build that wrote it. None if it has nothing to do with the file.
    fn made(&mut self, edit: &Edit, written: SystemTime, program: &Path) -> Option<Result<(), Miss>> {
        let contained = match self.writer(written, program) {
            Some((_, build)) if build.covers(edit) => Ok(()),
            // The compiler read the library when it started, so only the age of that library counts.
            Some((_, build)) => return self.linked(edit, build, written),
            None if self.lived_at(written).any(|process| process.launch.part.as_ref().is_some_and(|part| part.covers(edit))) => {
                return None;
            }
            None if edit.is_compiled() => {
                let empty = String::new();
                if !edit.is_near(program.parent().map(|folder| self.folder_key(folder)).unwrap_or(&empty)) {
                    return None;
                }
                Ok(())
            }
            None => return None,
        };
        Some(contained.and_then(|()| up_to_date(self.fresh(edit, written))))
    }

    /// The same for the libraries that a compiler linked. Each is as old as its own build.
    fn linked(&mut self, edit: &Edit, build: &'a Build, written: SystemTime) -> Option<Result<(), Miss>> {
        // A compiler can be given hundreds of libraries. Ask what only depends on the file once for all.
        let own = edit.package().and_then(|package| {
            self.libraries.entry(package.to_owned()).or_insert_with(|| library_of(package)).clone()
        });
        let is_given = self.compilers.iter().any(|(_, process)| compiled(process).is_some_and(|build| build.is_given(edit)));
        best(build.libraries().iter().filter_map(|library| {
            let is_made = |case: &mut Self| (is_given || library.name.is_none()) && case.is_made_from(library, edit);
            if !library.holds(edit, self.sources, own.as_deref()).unwrap_or_else(|| is_made(self)) {
                return None;
            }
            let fresh = library.written.is_some_and(|at| self.fresh(edit, at));
            Some(up_to_date(fresh).and_then(|()| {
                let key = (std::ptr::from_ref(library).addr(), written);
                let uses = *self.used.entry(key).or_insert_with(|| build.uses(library, written));
                if uses == Some(false) { Err(Miss::Unreferenced) } else { Ok(()) }
            }))
        }))
    }

    /// Whether the build that wrote a library compiled the file. Several can have run at that time. An
    /// object file that no known build wrote is enough where it is newer than a source of its project.
    fn is_made_from(&mut self, library: &Library, edit: &Edit) -> bool {
        let Some(written) = library.written else { return false };
        {
            let mut builds = self.lived_at(written).filter_map(compiled).peekable();
            if builds.peek().is_some() {
                return builds.any(|build| build.is_given(edit));
            }
        }
        library.name.is_none() && edit.is_in(C) && edit.at <= written
            && library.path.parent().is_some_and(|folder| edit.is_near(self.folder_key(folder)))
    }
}
