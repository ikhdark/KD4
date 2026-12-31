//! Owns whether an observed program ran a changed file as it is now and gave a result.

use codex_shell_command::launch::AppServer;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::time::SystemTime;

use super::Evidence;
use super::Miss;
use super::Ran;
use super::build::Build;
use super::command::Command;
use super::command::Outcome;
use super::command::Process;
use super::command::Response;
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
use super::program::Sources;

/// What a decision about several files works with.
pub(super) struct Case<'a> {
    pub(super) commands: &'a VecDeque<Command>,
    pub(super) runs: &'a [Started<'a>],
    pub(super) sources: &'a mut Sources,
    /// The names of the edited files that a program can load when it runs.
    pub(super) names: BTreeSet<String>,
}

impl Command {
    pub(super) fn passed_run(&self) -> Option<String> {
        self.processes.iter().enumerate().rev().find_map(|(index, process)| {
            let run = process.launch.runs.last()?;
            let started = Started { command: self, process, index };
            (!matches!(run.code, Code::Unknown) && !self.forwards_entry(index)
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

/// The newest run that covers a file, and the newest command that came close.
#[derive(Default)]
pub(super) struct Found {
    pub(super) run: Option<Ran>,
    pub(super) nearest: Option<(String, Miss)>,
}

/// Command lifetimes can overlap. Use the starts of the actual programs, not their wrappers.
pub(super) fn ordered_runs(commands: &VecDeque<Command>) -> Vec<Started<'_>> {
    let mut runs = Vec::new();
    for command in commands {
        for (index, process) in command.processes.iter().enumerate() {
            if !process.launch.runs.is_empty() && !command.forwards_entry(index) {
                runs.push(Started { command, process, index });
            }
        }
    }
    runs.sort_by_key(|started| {
        let process = started.process;
        process.asked.as_ref().map_or(process.details.started, |asked| asked.at)
    });
    runs
}

pub(super) fn newest_runs(edit: &Edit, case: &mut Case<'_>) -> Found {
    let mut nearest = None;
    for started in case.runs.iter().rev() {
        let launch = &started.process.launch;
        let copies = launch.copies.get(&edit.key).into_iter().flatten().map(|path| edit.copied_to(path)).collect::<Vec<_>>();
        for run in launch.runs.iter().rev() {
            for file in std::iter::once(edit).chain(&copies) {
                match started.shows(run, file, case) {
                    Some(Ok(())) => {
                        // A response and the server's eventual exit are independent observations.
                        if let Outcome::Failed(code) = started.command.outcome(started.process) {
                            nearest.get_or_insert_with(|| (run.text.clone(), Miss::ServerExit(code)));
                        }
                        let is_built = edit.is_compiled() && matches!(run.code, Code::Program(_) | Code::Built { .. });
                        let run = Ran {
                            path: edit.path.clone(),
                            command: run.text.clone(),
                            started: started.process.details.started,
                            evidence: if is_built { Evidence::BuiltFrom } else { Evidence::Loads },
                        };
                        return Found { run: Some(run), nearest };
                    }
                    Some(Err(miss)) if nearest.as_ref().is_none_or(|(_, seen)| hint(*seen) < hint(miss)) => {
                        nearest = Some((run.text.clone(), miss));
                    }
                    Some(Err(_)) | None => {}
                }
            }
        }
    }
    Found { run: None, nearest }
}

/// How much a miss says about the file: a command that can have had nothing to do with it is the
/// weakest hint, and a server that would hand out any file comes next.
fn hint(miss: Miss) -> u8 {
    match miss {
        Miss::Unseen => 0,
        Miss::NoBrowser => 1,
        _ => 2,
    }
}

pub(super) struct Started<'a> {
    command: &'a Command,
    process: &'a Process,
    index: usize,
}

impl Started<'_> {
    fn current(&self, edit: &Edit) -> bool {
        let process = self.process;
        process.is_after(edit.at) || process.launch.follows_changes && (
            process.asked.as_ref().is_some_and(|asked| edit.at <= asked.at)
                || self.command.printed_at.is_some_and(|at| edit.at <= at && self.command.shows_output_of(self.index))
        )
    }

    fn used(&self, server: AppServer, edit: &Edit) -> Result<(), Miss> {
        let asked = self.process.asked.as_ref().ok_or(Miss::Unused)?;
        match server {
            AppServer::Runs => Ok(()),
            AppServer::Delivers => match asked.browser_at {
                None => Err(Miss::NoBrowser),
                Some(at) if at < edit.at => Err(Miss::Outdated),
                Some(_) => Ok(()),
            },
        }
    }

    /// A real exit code belongs to this process, even when a later command hides it.
    fn result(&self, run: &Run) -> Result<(), Miss> {
        let command = self.command;
        let process = self.process;
        let printed = &command.printed;
        if process.asked.as_ref().is_some_and(|asked| asked.response == Response::Refused) {
            return Err(Miss::Refused);
        }
        if matches!(run.code, Code::Built { .. }) && printed.has_no_program {
            return Err(Miss::NotBuilt);
        }
        let outcome = command.outcome(process);
        match (run.ends, outcome) {
            // Windows also reports exit 1 when a client terminates its temporary
            // server after reading the response. Keep that exit, not a clean stop.
            (Ends::AsProgram, Outcome::Failed(1)) if !printed.has_crashed
                && process.asked.as_ref().is_some_and(|asked| asked.response == Response::ReturnedToParent) => Ok(()),
            (_, Outcome::Failed(code)) => Err(if printed.has_crashed { Miss::Crashed } else { Miss::Failed(code) }),
            _ if command.is_outlived_by(process) && process.asked.is_none() && !command.shows_output_of(self.index) => {
                Err(Miss::Unused)
            }
            (Ends::WithShell | Ends::Unseen, _) if printed.has_shell_error => Err(Miss::Crashed),
            (Ends::WithShell, Outcome::Passed) => Ok(()),
            (Ends::Unseen, Outcome::Passed) if command.shows_output_of(self.index) => Ok(()),
            (Ends::WithShell | Ends::Unseen, _) => Err(Miss::Unused),
            (Ends::AsProgram, Outcome::Passed | Outcome::Cut) => Ok(()),
            (Ends::AsProgram, Outcome::Open) if printed.has_crashed => Err(Miss::Crashed),
            (Ends::AsProgram, Outcome::Open) if process.asked.is_some() => Ok(()),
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
    fn shows(&self, run: &Run, edit: &Edit, case: &mut Case<'_>) -> Option<Result<(), Miss>> {
        let result = |fresh: bool| if fresh { self.result(run) } else { Err(Miss::Outdated) };
        let served = |server, fresh| result(fresh).and_then(|()| self.used(server, edit));
        let delivers = || served(AppServer::Delivers, true);
        let current = self.current(edit);
        if edit.is_gone_for(&run.place) && !matches!(run.code, Code::Unknown | Code::Project(_) | Code::Deployed { .. }) {
            return Some(result(current));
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
                if files.files.contains(&edit.key) {
                    return Some(result(current));
                }
                if let Some(fresh) = self.bundled(&files.built, edit, case, &run.place) {
                    return Some(result(current && fresh));
                }
                if (edit.is_web() || edit.is_in(&["py", "pyw"])) && edit.is_below(&files.folders) {
                    return Some(result(current));
                }
                if files.serves && edit.is_web() && edit.is_near(&run.place) && edit.is_app_code(&run.place) {
                    return Some(delivers());
                }
                (files.entry.as_ref() == Some(&edit.key)).then_some(Err(Miss::Unseen))
            }
            Code::Project(project) => {
                let belongs = if project.folders.is_empty() {
                    edit.is_app_code(&run.place)
                } else {
                    edit.served_from(&project.folders)
                };
                if !belongs || !(edit.is_in(project.languages) || edit.is_web()) {
                    return None;
                }
                if edit.is_static() || !edit.is_in(project.languages) {
                    return Some(delivers());
                }
                let built = self.bundled(&project.built, edit, case, &run.place);
                let fresh = built.unwrap_or(current || project.server == AppServer::Delivers);
                Some(served(project.server, fresh))
            }
            Code::Deployed { folders, .. } => {
                let shown = (edit.is_in(SERVED) || edit.is_web()) && edit.served_from(folders);
                let server = if edit.is_static() { AppServer::Delivers } else { AppServer::Runs };
                shown.then(|| served(server, current))
            }
            Code::Open { files, words, endings } => {
                let named = edit.is_in(endings) && (words.name_file(&edit.path) || words.name_folder(&edit.path));
                (files.contains(&edit.key) || named || edit.is_run_directly_by(words)).then(|| result(current))
            }
            Code::Unknown => (current && edit.is_near(&run.place)).then_some(Err(Miss::Unseen)),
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
        let contained = match case.sources.held(program, edit) {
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
                let folder = program.path.parent().map(file_key).unwrap_or_default();
                let parts = program.parts.iter().filter(|at| self.process.is_after(**at));
                best(parts.filter_map(|&at| case.made(edit, at, &folder)))
            }
        };
        contained.or_else(|| {
            let name = edit.path.file_name()?.to_string_lossy();
            let can_load = !edit.is_compiled() && !edit.deleted && edit.is_near(&run.place);
            (can_load && case.sources.names(program, &name, &case.names)).then(|| up_to_date(self.current(edit)))
        })
    }
}

fn up_to_date(is_fresh: bool) -> Result<(), Miss> {
    if is_fresh { Ok(()) } else { Err(Miss::Outdated) }
}

/// One part that holds the file as it is now is enough.
fn best(states: impl Iterator<Item = Result<(), Miss>>) -> Option<Result<(), Miss>> {
    states.reduce(|first, next| if first.is_err() && next.is_ok() { next } else { first })
}

impl<'a> Case<'a> {
    fn builds(&self) -> impl Iterator<Item = (&'a Process, &'a Build)> {
        self.commands.iter().flat_map(|command| &command.processes).filter_map(|process| {
            Some((process, process.launch.build.as_ref()?))
        })
    }

    fn lived_at(&self, time: SystemTime) -> impl Iterator<Item = &'a Process> {
        self.commands.iter().flat_map(|command| &command.processes).filter(move |process| process.lived_at(time))
    }

    /// Inputs can have been read by the outermost build before a nested compiler starts.
    fn writer(&self, written: SystemTime) -> Option<(&'a Process, &'a Build)> {
        self.builds().filter(|(process, _)| process.lived_at(written)).min_by_key(|(process, _)| process.details.started)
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
        for command in self.commands {
            let mut covers = false;
            let mut began_before_edit = false;
            for process in &command.processes {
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

    /// Whether what was written at this time in the folder holds the edited file as it is now, by the
    /// build that wrote it. None if it has nothing to do with the file.
    fn made(&mut self, edit: &Edit, written: SystemTime, folder: &String) -> Option<Result<(), Miss>> {
        let contained = match self.writer(written) {
            Some((_, build)) if build.covers(edit) => Ok(()),
            Some((_, build)) => self.linked(edit, build, written)?,
            None if self.lived_at(written).any(|process| process.launch.part.as_ref().is_some_and(|part| part.covers(edit))) => {
                return None;
            }
            None if edit.is_compiled() && edit.is_near(folder) => Ok(()),
            None => return None,
        };
        Some(contained.and_then(|()| up_to_date(self.fresh(edit, written))))
    }

    /// The same for the libraries that a compiler linked. Each is as old as its own build.
    fn linked(&mut self, edit: &Edit, build: &Build, written: SystemTime) -> Option<Result<(), Miss>> {
        best(build.libraries().iter().filter_map(|library| {
            if !library.holds(edit, self.sources).unwrap_or_else(|| self.is_made_from(library, edit)) {
                return None;
            }
            let fresh = library.written.is_some_and(|at| self.fresh(edit, at));
            Some(up_to_date(fresh).and_then(|()| {
                if build.uses(library, written) == Some(false) { Err(Miss::Unreferenced) } else { Ok(()) }
            }))
        }))
    }

    /// Whether the build that wrote a library compiled the file. Several can have run at that time. An
    /// object file that no known build wrote is enough where it is newer than a source of its project.
    fn is_made_from(&self, library: &Library, edit: &Edit) -> bool {
        let Some(written) = library.written else { return false };
        let mut builds = self.lived_at(written)
            .filter_map(|process| process.launch.part.as_ref().or(process.launch.build.as_ref())).peekable();
        if builds.peek().is_some() {
            return builds.any(|build| build.is_given(edit));
        }
        library.name.is_none() && edit.is_in(C) && edit.at <= written && library.path.parent().is_some_and(|folder| edit.is_near(&file_key(folder)))
    }
}
