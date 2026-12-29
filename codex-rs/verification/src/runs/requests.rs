//! Associates a completed client or browser operation with the server that owned its port.

use super::Command;
use super::End;
use super::Network;
use super::Outcome;
use super::Runs;
use super::Visit;
use super::command::Response;
use super::launch::Code;
use super::launch::Files;
use super::names;
use super::output;
use super::outside;
use super::script::Loaded;
use std::collections::BTreeSet;
use std::sync::PoisonError;
use std::time::SystemTime;

pub(super) struct Request {
    visit: Visit,
    client: Option<usize>,
    started: SystemTime,
    ended: SystemTime,
}

impl Command {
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
            let client = (matches!(self.end, Some((_, End::Passed)))
                && matches!(process.end, Some((_, 0))) && self.shows_output_of(index)).then_some(index);
            let process = &mut self.processes[index];
            process.is_followed = true;
            let started = process.details.started;
            let ended = process.end.map_or_else(SystemTime::now, |(at, _)| at);
            for visit in &process.launch.visits {
                requests.push(Request { visit: visit.clone(), client, started, ended });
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
        for command in self.commands().iter_mut().filter(|command| command.call.is_some()) {
            for process in &mut command.processes {
                if process.details.id == 0 || process.end.is_some() {
                    continue;
                }
                for (&port, &owner) in &now.listeners {
                    if owner == process.details.id {
                        process.ports.insert(port);
                    }
                }
                if process.ports.iter().any(|&port| now.is_reached(port, &before)) {
                    process.reached_at = Some(at);
                }
            }
        }
        *before = now;
    }

    pub fn visited(&self, visit: &Visit, output: &str) {
        let now = SystemTime::now();
        self.follow(vec![Request { visit: visit.clone(), client: None, started: now, ended: now }], None, output);
    }

    pub(super) fn follow(&self, visits: Vec<Request>, from: Option<&str>, output: &str) {
        self.collect(None);
        self.observe_network();
        let refused = output::is_refused(output);
        let listeners = self.network.lock().unwrap_or_else(PoisonError::into_inner).listeners.clone();
        for request in visits {
            let visit = &request.visit;
            if !refused && visit.by == super::visit::Visitor::Browser {
                for page in &visit.pages {
                    let loaded = Loaded::from_file(page.clone());
                    let mut files = names::keys(&loaded.files);
                    files.insert(names::file_key(page));
                    let code = Code::Files(Files { files, ..Files::default() });
                    self.record(request.started, page, page.display().to_string(), code, End::Passed);
                }
            }
            let mut outside = visit.ports.iter().filter_map(|port| listeners.get(port).copied()).collect::<BTreeSet<_>>();
            let mut commands = self.commands();
            for command in commands.iter_mut().filter(|c| c.call.is_some()) {
                for index in 0..command.processes.len() {
                    let process = &command.processes[index];
                    let id = process.details.id;
                    if id == 0 || process.launch.checks {
                        continue;
                    }
                    let deployed = process.end.is_some_and(|(at, code)| at <= request.started && code == 0)
                        && !visit.hosts.is_empty() && process.launch.runs.iter().any(|run| {
                            let Code::Deployed { settings, .. } = &run.code else { return false };
                            let configured = settings.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.'));
                            !command.printed.hosts.is_disjoint(&visit.hosts) || configured.into_iter().any(|name| visit.hosts.contains(name))
                        });
                    let overlap = process.details.started <= request.ended
                        && process.end.is_none_or(|(end, _)| end >= request.started);
                    let named = overlap && visit.ports.iter().any(|port| {
                        listeners.get(port).map_or_else(|| process.ports.contains(port), |owner| *owner == id)
                    });
                    if named {
                        outside.remove(&id);
                    }
                    let connected = overlap && process.reached_at.is_some_and(|at| {
                        at >= request.started && at <= request.ended + std::time::Duration::from_millis(200)
                    });
                    if deployed || named || connected {
                        let response = if refused {
                            Response::Refused
                        } else if connected && from.is_some_and(|id| command.is(id))
                            && request.client.is_some_and(|client| command.ancestors(index).any(|i| i == client))
                            && process.end.is_some_and(|(at, _)| at <= request.ended)
                        {
                            Response::ReturnedToParent
                        } else {
                            Response::Used
                        };
                        command.is_asked(index, visit.by, request.ended, response);
                    }
                }
            }
            drop(commands);
            for id in outside {
                if let Some(mut server) = outside::server(id)
                    && server.processes.first().is_some_and(|process| process.details.started <= request.ended)
                {
                    let response = if refused { Response::Refused } else { Response::Used };
                    server.is_asked(0, visit.by, request.ended, response);
                    server.ends(request.ended, End::Passed, 0);
                    self.push(server);
                }
            }
        }
    }
}
