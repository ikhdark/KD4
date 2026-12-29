//! Owns what a server runs that was started outside of the session.

use codex_shell_command::launch::AppServer;
use codex_shell_command::launch::program_name;
use codex_utils_pty::ProcessDetails;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::command::Command;
use super::command::Process;
use super::edit::SERVED;
use super::launch::Code;
use super::launch::Ends;
use super::launch::Launch;
use super::launch::Project;
use super::launch::Run;
use super::launch::Surroundings;
use super::reader;

/// They hand a request on to a container, a virtual or another machine. What runs there is not
/// visible here.
const RELAYS: &[&str] = &[
    "com.docker.backend", "docker-proxy", "gvproxy", "kubectl", "podman", "ssh", "vpnkit", "wslhost", "wslrelay",
];
/// The programs above a server that can have started it with the same project.
const MAX_ANCESTORS: usize = 4;

/// The server behind a port, read by its own command line like a program of the session, with those
/// that started it. `None` where Windows does not say what it is.
pub(super) fn server(id: u32) -> Option<Command> {
    let environment = std::env::vars().collect();
    let mut server = Command::new(None, Surroundings { environment, edited: Vec::new(), packages: |_, _, _| None });
    let around = Arc::clone(&server.surroundings);
    let mut next = Some(ProcessDetails::of(id)?);
    while let Some(details) = next.take() {
        let launch = if is_relay(&details) { relayed() } else { reader::read(&details, None, &around) };
        if launch.shell.is_some() || server.processes.len() == MAX_ANCESTORS {
            break;
        }
        // An id is used again after its process has ended.
        next = ProcessDetails::of(details.parent).filter(|parent| parent.started <= details.started);
        let parent = Some(server.processes.len() + 1).filter(|_| next.is_some());
        server.processes.push(Process::read(Arc::new(details), parent, launch));
    }
    // The last one has no parent that was read.
    if let Some(last) = server.processes.last_mut() {
        last.parent = None;
    }
    Some(server)
}

fn is_relay(details: &ProcessDetails) -> bool {
    RELAYS.contains(&program_name(&details.image.to_string_lossy()).as_str())
}

fn relayed() -> Launch {
    let project = Project { server: AppServer::Runs, languages: SERVED, folders: BTreeSet::new(), built: Vec::new() };
    let run = Run { text: String::new(), place: String::new(), code: Code::Project(project), ends: Ends::AsProgram };
    Launch { runs: vec![run], ..Launch::default() }
}
