//! Associates a completed client or browser operation with the server that owned its port.

use super::Command;
use super::End;
use super::Network;
use super::Outcome;
use super::Runs;
use super::Visit;
use super::command::Asked;
use super::command::Response;
use super::launch::Code;
use super::launch::Files;
use super::names;
use super::output;
use super::outside;
use super::script::Loaded;
use super::visit::Target;
use super::visit::Visitor;
use codex_shell_command::launch::AppServer;
use codex_utils_pty::ProcessDetails;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::PoisonError;
use std::time::SystemTime;

pub(super) struct Request {
    visit: Visit,
    client: Option<usize>,
    pid: Option<u32>,
    started: SystemTime,
    ended: SystemTime,
}

/// A running program whose connections are those of a visitor.
struct Client {
    pid: u32,
    visitor: u32,
    /// The program itself and those between it and the visitor. A server among them talks to itself.
    through: Vec<u32>,
}

impl Command {
    /// The running visitors. A browser that a script starts connects for the script.
    fn clients(&self) -> Vec<Client> {
        let id = |index: usize| self.processes[index].details.id;
        let visits = |index: usize| {
            let process = &self.processes[index];
            !process.launch.visits.is_empty() && !process.is_followed && process.end.is_none()
        };
        let starts_browser = |index: usize| self.processes[index].launch.visits.iter().any(|visit| visit.by == Visitor::Browser);
        let mut clients = Vec::new();
        for index in (0..self.processes.len()).filter(|index| self.processes[*index].end.is_none()) {
            let mut through = Vec::new();
            for at in std::iter::once(index).chain(self.ancestors(index)) {
                through.push(id(at));
                if visits(at) && (at == index || starts_browser(at)) {
                    clients.push(Client { pid: id(index), visitor: id(at), through: through.clone() });
                }
            }
        }
        clients
    }

    pub(super) fn take_visits(&mut self) -> Vec<Request> {
        let mut requests = Vec::new();
        for index in 0..self.processes.len() {
            let process = &self.processes[index];
            if process.is_followed || process.launch.visits.is_empty() || process.launch.checks
                || self.outcome(process) != Outcome::Passed
                || process.launch.shell.is_some() && self.printed.has_shell_error
            {
                continue;
            }
            let Some((ended, 0)) = process.end else { continue };
            let client = (matches!(self.end, Some((_, End::Passed))) && self.shows_output_of(index)).then_some(index);
            let process = &mut self.processes[index];
            process.is_followed = true;
            let started = process.details.started;
            for visit in &process.launch.visits {
                requests.push(Request { visit: visit.clone(), client, pid: Some(process.details.id), started, ended });
            }
        }
        requests
    }
}

impl Runs {
    /// Remember even short-lived listeners and connections. Never probe a port ourselves.
    pub(super) fn observe_network(&self) {
        let mut before = self.network.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Network::now();
        let at = SystemTime::now();
        let mut commands = self.commands();
        let clients = commands.iter().flat_map(Command::clients).collect::<Vec<_>>();
        for command in commands.iter_mut().filter(|command| command.call.is_some()) {
            for process in &mut command.processes {
                if process.details.id == 0 || process.end.is_some() {
                    continue;
                }
                for (&port, &owner) in &now.listeners {
                    if owner == process.details.id {
                        process.ports.insert(port);
                        for client in &clients {
                            if !client.through.contains(&owner) && now.connected(client.pid, port, &before) {
                                process.connected.insert((client.visitor, port), at);
                            }
                        }
                    }
                }
            }
        }
        *before = now;
    }

    pub fn visited_since(&self, visit: &Visit, output: &str, started: SystemTime) {
        let request = Request { visit: visit.clone(), client: None, pid: None, started, ended: SystemTime::now() };
        self.follow(vec![request], None, output);
    }

    pub(super) fn follow(&self, visits: Vec<Request>, from: Option<&str>, output: &str) {
        self.collect(None);
        self.observe_network();
        let listeners = self.network.lock().unwrap_or_else(PoisonError::into_inner).listeners.clone();
        let commands = self.commands().clone();
        let single = visits.len() == 1;
        for request in visits {
            let mut targets = request.visit.targets.clone();
            // The browser of a tool stays open between its calls, unlike one that a command starts.
            let keeps_page = request.visit.by == Visitor::Browser && request.pid.is_none();
            if keeps_page {
                let mut page = self.open_page.lock().unwrap_or_else(PoisonError::into_inner);
                if targets.is_empty() { targets.extend(page.clone()) } else { *page = None }
            }
            // A client can choose a free port at runtime. Only Windows tying the client to a
            // specific listener identifies such a visit. There is no implied page URL.
            let is_observed = single && !targets.iter().any(|target| !matches!(target, Target::Page(_)));
            if is_observed {
                for process in commands.iter().flat_map(|command| &command.processes) {
                    for &port in &process.ports {
                        if request.connected(process, port) {
                            targets.insert(Target::Local { port, path: String::new() });
                        }
                    }
                }
            }
            for target in &targets {
                let Some(refused) = output::refused(output, target, single && targets.len() == 1) else { continue };
                let mut response = if refused { Response::Refused } else { Response::Used };
                let mut outside = None;
                let (command, index): (&Command, usize) = match target {
                    Target::Page(page) => {
                        if !refused && request.visit.by == Visitor::Browser {
                            let loaded = Loaded::from_file(page.clone());
                            let code = Code::Files(Files {
                                entry: Some(names::file_key(page)),
                                browser_page: true,
                                files: names::keys(&loaded.files),
                                missing: names::keys(&loaded.missing),
                                ..Files::default()
                            });
                            self.record(request.started, page, page.display().to_string(), code, End::Passed);
                        }
                        continue;
                    }
                    Target::Remote { host, .. } => {
                        let deployments = commands.iter().filter(|command| command.call.is_some()).flat_map(|command| {
                            command.processes.iter().enumerate().filter_map(move |(index, process)| {
                                let (at, 0) = process.end? else { return None };
                                let deployed = process.launch.runs.iter().any(|run| {
                                    let Code::Deployed { settings, .. } = &run.code else { return false };
                                    let mut configured = settings.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.'));
                                    command.printed.hosts.contains(host) || configured.any(|name| name == host)
                                });
                                (deployed && at <= request.started).then_some((at, command, index))
                            })
                        });
                        let Some((_, command, index)) = deployments.max_by_key(|(at, _, _)| *at) else { continue };
                        (command, index)
                    }
                    Target::Local { port, .. } => {
                        let owner = listeners.get(port).copied();
                        if owner == Some(0) {
                            continue;
                        }
                        // A port or a PID can be reused. Verify the live listener's creation time;
                        // one already gone needs an observed connection by this very client, or has to
                        // belong to the same command.
                        let live = owner.and_then(ProcessDetails::of);
                        let reached = |command: &Command, process: &super::Process| {
                            request.connected(process, *port)
                                || from.is_some_and(|id| command.is(id)) && request.overlaps(process) && process.ports.contains(port)
                        };
                        let mut matched = commands.iter().filter(|c| c.call.is_some()).flat_map(|command| {
                            command.processes.iter().enumerate().map(move |(index, _)| (command, index))
                        }).filter(|(command, index)| {
                            let process = &command.processes[*index];
                            let details = &process.details;
                            match owner {
                                Some(id) => id == details.id && live.as_ref().is_some_and(|p| p.started == details.started)
                                    && (details.started <= request.started || reached(command, process)),
                                None => reached(command, process),
                            }
                        });
                        if let Some((command, index)) = matched.next() {
                            if matched.next().is_some() {
                                continue;
                            }
                            let process = &command.processes[index];
                            if !refused && reached(command, process) && from.is_some_and(|id| command.is(id))
                                && request.client.is_some_and(|client| command.ancestors(index).any(|i| i == client))
                                && process.end.is_some_and(|(at, _)| at <= request.ended)
                            {
                                response = Response::ReturnedToParent;
                            }
                            (command, index)
                        } else {
                            let Some(listener) = live.filter(|p| p.started <= request.started) else { continue };
                            let Some(server) = outside::server(listener.id) else { continue };
                            if !server.processes.first().is_some_and(|p| p.details.started == listener.started) {
                                continue;
                            }
                            (outside.insert(server), 0)
                        }
                    }
                };
                if command.processes[index].launch.checks {
                    continue;
                }
                // Unknown launchers can wrap a recognized project server. Never propagate
                // a response past that server to an unrelated parent program or a shell, nor to the
                // client itself, which can have started the server.
                let owners = std::iter::once(index).chain(command.ancestors(index)).take_while(|&i| {
                    let super::Process { details, launch, .. } = &command.processes[i];
                    request.pid != Some(details.id) && !launch.checks && launch.shell.is_none()
                });
                let owner = owners.into_iter().find(|&i| {
                    command.processes[i].launch.runs.iter().any(|run| {
                        matches!(run.code, Code::Project(_) | Code::Deployed { .. })
                            || matches!(&run.code, Code::Files(files) if files.serves)
                            || i == index && !matches!(run.code, Code::Unknown | Code::Installed)
                    })
                });
                let Some(owner) = owner else { continue };
                let response = if index != owner && response == Response::ReturnedToParent { Response::Used } else { response };
                let served = if is_observed { None } else { request.served(target, &command.processes[owner]) };
                let asked = Arc::new(Asked {
                    occurrence: super::next_occurrence(), listener: index, target: target.clone(), by: request.visit.by,
                    at: request.ended, started: request.started, response, served,
                });
                // Only a server that puts each change into the open page by itself shows a later
                // look at it the new code without another visit.
                let launch = &command.processes[owner].launch;
                let updates_page = launch.follows_changes
                    && launch.runs.iter().any(|run| matches!(&run.code, Code::Project(project) if project.server == AppServer::Delivers));
                if keeps_page && !refused && updates_page {
                    *self.open_page.lock().unwrap_or_else(PoisonError::into_inner) = Some(target.clone());
                }
                let occurrence = command.occurrence;
                if let Some(mut server) = outside {
                    server.processes[owner].asked.push(asked);
                    server.ends(request.ended, End::Passed, 0);
                    self.push(server);
                } else if let Some(server) = self.commands().iter_mut().find(|c| c.occurrence == occurrence) {
                    server.processes[owner].asked.push(asked);
                }
            }
        }
    }
}

impl Request {
    fn overlaps(&self, process: &super::Process) -> bool {
        process.details.started <= self.ended && process.end.is_none_or(|(ended, _)| ended >= self.started)
    }

    fn connected(&self, process: &super::Process, port: u16) -> bool {
        self.pid.is_some_and(|pid| process.connected.get(&(pid, port))
            .is_some_and(|at| self.started <= *at && *at <= self.ended && process.lived_at(*at)))
    }

    /// The files of the page, or `None` where the server's own routes decide what is behind the
    /// address: a template or a client-side route has no file at that place.
    fn served(&self, target: &Target, process: &super::Process) -> Option<BTreeMap<String, String>> {
        let path = match target {
            Target::Local { path, .. } | Target::Remote { path, .. } if self.visit.by == Visitor::Browser => path,
            _ => return None,
        };
        let (root, is_literal) = process.launch.runs.iter().find_map(|run| match &run.code {
            Code::Project(project) => Some((project.root.as_path(), project.static_only && project.server == AppServer::Delivers)),
            Code::Files(files) if files.serves => Some((process.details.folder.as_path(), false)),
            Code::Deployed { .. } => Some((process.details.folder.as_path(), false)),
            _ => None,
        })?;
        let name = path.trim_start_matches('/').replace("%20", " ");
        let name = Path::new(&name);
        let is_plain = name.components().all(|part| matches!(part, std::path::Component::Normal(_)));
        let mut roots = std::iter::once(root.to_path_buf()).chain(super::edit::STATIC.iter().map(|folder| root.join(folder)));
        let found = roots.find_map(|root| {
            let place = root.join(name);
            let file = if place.is_dir() { place.join("index.html") } else { place };
            (is_plain && file.is_file()).then_some((root, file))
        });
        let Some((root, file)) = found else { return is_literal.then(BTreeMap::new) };
        if !names::has_ending(&file, &["htm", "html"]) || !super::edit::last_change(&file).is_some_and(|at| at <= self.started) {
            return Some(BTreeMap::new());
        }
        Some(Loaded::from_page(file, Some(root)).files.into_iter().filter_map(|file| {
            let hash = super::program::digest(&file)?;
            let current = super::edit::last_change(&file)? <= self.started;
            current.then(|| (names::file_key(&file), hash))
        }).collect())
    }
}
