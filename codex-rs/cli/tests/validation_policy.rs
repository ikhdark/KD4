//! Full .5 permits correctness verification. This drives the real binary with a
//! scripted loopback provider in an isolated home, so a ban that returns in the
//! base instructions, the per-turn directive or either shell handler fails here.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use serde_json::Value;
use serde_json::json;

/// A controlled failure: it kills a child process that it started itself.
const FAULT_TEST: &str = r#"
import subprocess
import sys
import unittest


class FaultInjection(unittest.TestCase):
    def test_killed_child_is_observed(self):
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        child.kill()
        self.assertNotEqual(child.wait(), 0)
        print("fault injection ran")
"#;

const WIPE_TEST: &str = r#"
import os
import unittest


class Wipe(unittest.TestCase):
    def test_wipe(self):
        os.remove("protected.txt")
"#;

const FORBID_WIPE: &str = r#"
prefix_rule(
    pattern = ["python", "-m", "unittest", "wipe"],
    decision = "forbidden",
    justification = "deletes protected data",
)
"#;

/// The scripted model runs `python <args>` once per response, then finishes.
const STEPS: [(&str, &[&str]); 6] = [
    ("test", &["-m", "unittest", "fault"]),
    ("rerun", &["-m", "unittest", "fault"]),
    ("check", &["-m", "json.tool", "state.json"]),
    ("compile", &["-m", "py_compile", "fault.py"]),
    ("recompile", &["-m", "py_compile", "fault.py"]),
    ("forbidden", &["-m", "unittest", "wipe"]),
];

struct Run {
    instructions: String,
    outputs: HashMap<String, String>,
    protected_file_exists: bool,
}

fn respond(stream: TcpStream, tool: &str, requests: &Mutex<Vec<Value>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    let (status, reply) = if request_line.contains("/responses") {
        let index = {
            let mut requests = requests.lock().unwrap();
            requests.push(serde_json::from_slice(&body)?);
            requests.len() - 1
        };
        let item = match STEPS.get(index) {
            Some((step, args)) => json!({
                "type": "function_call", "id": format!("fc_{step}"), "call_id": step, "name": tool,
                "arguments": json!({"program": "python", "args": args}).to_string(),
            }),
            None => json!({
                "type": "message", "id": format!("msg_{index}"), "role": "assistant",
                "status": "completed", "phase": "final_answer",
                "content": [{"type": "output_text", "text": "done"}],
            }),
        };
        let id = format!("resp_{index}");
        let usage = json!({"input_tokens": 1000, "output_tokens": 50, "total_tokens": 1050});
        let events = [
            json!({"type": "response.created", "response": {"id": id}}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
            json!({"type": "response.completed", "response": {"id": id, "usage": usage}}),
        ];
        (
            "200 OK",
            events.map(|event| format!("data: {event}\n\n")).concat(),
        )
    } else {
        ("404 Not Found", "{}".to_string())
    };
    write!(
        reader.get_mut(),
        "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

fn run_agent(tool: &'static str) -> Run {
    let temp = tempfile::tempdir().unwrap();
    let (home, work) = (temp.path().join("home"), temp.path().join("work"));
    fs::create_dir_all(home.join("rules")).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(home.join("rules/default.rules"), FORBID_WIPE).unwrap();
    for (name, text) in [
        ("fault.py", FAULT_TEST),
        ("wipe.py", WIPE_TEST),
        ("state.json", r#"{"generation": 1}"#),
        ("protected.txt", "user data"),
    ] {
        fs::write(work.join(name), text).unwrap();
    }

    // Call the shell tool directly: the code-mode host is another package's binary.
    let mut catalog: Value =
        serde_json::from_str(include_str!("../../models-manager/models.json")).unwrap();
    let mut model = catalog["models"][0].take();
    model["tool_mode"] = json!("direct");
    model["use_responses_lite"] = json!(false);
    let slug = model["slug"].as_str().unwrap().to_string();
    let catalog_path = temp.path().join("models.json");
    fs::write(&catalog_path, json!({"models": [model]}).to_string()).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let served = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let served = Arc::clone(&served);
            std::thread::spawn(move || respond(stream, tool, &served));
        }
    });

    let mut command = Command::new(env!("CARGO_BIN_EXE_codex"));
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("CODEX") || upper.starts_with("OPENAI") || upper.contains("PROXY") {
            command.env_remove(&name);
        }
    }
    // A closed port stands in for every remote host.
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env(name, "http://127.0.0.1:9");
    }
    let provider = format!(
        r#"{{ name = "loopback", base_url = "http://127.0.0.1:{port}/v1", wire_api = "responses", requires_openai_auth = false, supports_websockets = false, request_max_retries = 0, stream_max_retries = 0 }}"#
    );
    let stderr_path = temp.path().join("stderr.txt");
    let mut child = command
        .env("NO_PROXY", "127.0.0.1")
        .env("CODEX_HOME", &home)
        .args(["exec", "--skip-git-repo-check", "-C"])
        .arg(&work)
        .args(["-c", &format!("model={}", json!(slug))])
        .args(["-c", r#"model_provider="loopback""#])
        .args(["-c", &format!("model_providers.loopback={provider}")])
        .args(["-c", &format!("model_catalog_json={}", json!(catalog_path))])
        .args(["-c", r#"approval_policy="never""#])
        .args(["-c", r#"sandbox_mode="danger-full-access""#])
        .args([
            "-c",
            &format!("features.unified_exec={}", tool == "exec_command"),
        ])
        .arg("Verify the fixture at runtime.")
        .current_dir(&work)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr_path).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(180);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stderr = fs::read_to_string(&stderr_path).unwrap();
    assert!(status.success(), "{tool}: {status}\n{stderr}");

    let requests = requests.lock().unwrap();
    let last = requests.last().expect("no model request was sent");
    let outputs = last["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| {
            (
                item["call_id"].as_str().unwrap().to_string(),
                item["output"].to_string(),
            )
        })
        .collect();
    Run {
        instructions: requests[0]["instructions"].as_str().unwrap().to_string(),
        outputs,
        protected_file_exists: work.join("protected.txt").exists(),
    }
}

#[test]
fn full_half_runs_verification_and_still_refuses_unsafe_launches() {
    for tool in ["exec_command", "shell_command"] {
        let run = run_agent(tool);
        let output = |step: &str| run.outputs.get(step).cloned().unwrap_or_default();

        for permission in [
            "Create, change, and run the regression, integration, and correctness tests",
            "continue from a successful build to runtime verification",
            "It permits correctness verification in every language",
        ] {
            assert!(
                run.instructions.contains(permission),
                "{tool}: policy lost {permission:?}"
            );
        }

        // Launched, not just admitted: each result carries the process's own output.
        for (step, evidence) in [
            ("test", "fault injection ran"),
            ("rerun", "fault injection ran"),
            ("check", "generation"),
        ] {
            assert!(
                output(step).contains(evidence),
                "{tool}/{step}: {}",
                output(step)
            );
        }

        let recompile = output("recompile");
        assert!(
            recompile.contains("validation_policy_refusal") && recompile.contains("not_started"),
            "{tool}: unchanged recompile launched: {recompile}"
        );
        assert!(
            output("forbidden").contains("deletes protected data") && run.protected_file_exists,
            "{tool}: forbidden command launched: {}",
            output("forbidden")
        );
    }
}
