//! Owns whether an observed program ran a changed file as it is now and gave a result.

use codex_shell_command::launch::AppServer;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::time::SystemTime;

use super::Miss;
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
use super::names::file_key;
use super::program::Holds;
use super::program::Program;
use super::program::Sources;

/// What a decision about several files works with.
pub(super) struct Case<'a> {
    pub(super) commands: &'a VecDeque<Command>,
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

/// Command lifetimes can overlap. Use the starts of the actual programs, not their wrappers.
pub(super) fn newest_runs(edit: &Edit, case: &mut Case<'_>) -> (bool, Option<(String, Miss)>) {
    let mut runs = Vec::new();
    for command in case.commands {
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
    let mut nearest = None;
    for started in runs.into_iter().rev() {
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
                        return (true, nearest);
                    }
                    Some(Err(miss)) if nearest.as_ref().is_none_or(|(_, seen)| hint(*seen) < hint(miss)) => {
                        nearest = Some((run.text.clone(), miss));
                    }
                    Some(Err(_)) | None => {}
                }
            }
        }
    }
    (false, nearest)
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

struct Started<'a> {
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
            Code::Program(program) => self.is_current(program, run, edit, case).map(result),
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

    fn is_current(&self, program: &Program, run: &Run, edit: &Edit, case: &mut Case<'_>) -> Option<bool> {
        let contained = match program.holds(edit) {
            Holds::Current => Some(true),
            Holds::Older => Some(false),
            Holds::Nothing => None,
            Holds::AsWritten(written) => Some(written.is_some_and(|at| self.process.is_after(at) && case.fresh(edit, at))),
            Holds::Unknown => {
                let folder = program.path.parent().map(file_key).unwrap_or_default();
                let parts = program.parts.iter().filter(|at| self.process.is_after(**at));
                parts.filter_map(|&at| {
                    let writer = case.writer(at);
                    let compiled = match writer {
                        Some((_, build)) => build.covers(edit),
                        None => edit.is_compiled() && edit.is_near(&folder),
                    };
                    compiled.then(|| edit.at <= at && writer.is_none_or(|(build, _)| build.is_after(edit.at)))
                }).max()
            }
        };
        contained.or_else(|| {
            let name = edit.path.file_name()?.to_string_lossy();
            let can_load = !edit.is_compiled() && !edit.deleted && edit.is_near(&run.place);
            (can_load && case.sources.names(program, &name, &case.names)).then(|| self.current(edit))
        })
    }
}

impl Case<'_> {
    fn builds(&self) -> impl Iterator<Item = (&Process, &Build)> {
        self.commands.iter().flat_map(|command| &command.processes).filter_map(|process| {
            Some((process, process.launch.build.as_ref()?))
        })
    }

    /// Inputs can have been read by the outermost build before a nested compiler starts.
    fn writer(&self, written: SystemTime) -> Option<(&Process, &Build)> {
        self.builds().filter(|(process, _)| process.lived_at(written)).min_by_key(|(process, _)| process.details.started)
    }

    fn fresh(&self, edit: &Edit, written: SystemTime) -> bool {
        edit.at <= written && self.writer(written).is_none_or(|(process, _)| process.is_after(edit.at))
    }
}
