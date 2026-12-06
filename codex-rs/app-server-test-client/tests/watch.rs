use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use serde_json::Value;
use serde_json::json;
use tungstenite::Message;
use uuid::Uuid;

struct Fixture {
    home: PathBuf,
    child: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn watch_logs_notifications_received_during_initialize_and_never_answers_server_requests()
-> Result<()> {
    let home = std::env::temp_dir().join(format!("kd4-watch-{}", Uuid::new_v4()));
    fs::create_dir(&home)?;
    let mut fixture = Fixture { home, child: None };
    fs::write(
        fixture.home.join("config.toml"),
        "[analytics]\nenabled = false\n",
    )?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let endpoint = format!("ws://{}", listener.local_addr()?);
    let mut command = Command::new(env!("CARGO_BIN_EXE_codex-app-server-test-client"));
    command.env_clear();
    for key in ["SystemRoot", "SystemDrive", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    fixture.child = Some(
        command
            .args(["--url", &endpoint, "watch"])
            .current_dir(&fixture.home)
            .env("CODEX_HOME", &fixture.home)
            .env("USERPROFILE", &fixture.home)
            .env("APPDATA", &fixture.home)
            .env("LOCALAPPDATA", &fixture.home)
            .env("TEMP", &fixture.home)
            .env("TMP", &fixture.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(12);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err.into()),
        }
    };
    // Winsock can inherit the listener's nonblocking mode for accepted sockets.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(4)))?;
    stream.set_write_timeout(Some(Duration::from_secs(4)))?;
    let mut socket = tungstenite::accept(stream)?;
    let initialize: Value = serde_json::from_str(socket.read()?.to_text()?)?;
    assert_eq!(initialize["method"], "initialize");
    let capabilities = &initialize["params"]["capabilities"];
    assert_eq!(capabilities["experimentalApi"], true);
    assert!(capabilities["optOutNotificationMethods"].is_null());

    let delta = |text| {
        json!({
            "jsonrpc": "2.0",
            "method": "item/agentMessage/delta",
            "params": {"threadId":"thread","turnId":"turn","itemId":"item","delta":text}
        })
    };
    socket.send(Message::text(delta("watch-early-delta").to_string()))?;
    socket.send(Message::text(
        json!({
            "jsonrpc":"2.0", "id": initialize["id"],
            "result":{
                "userAgent":"loopback fixture",
                "codexHome": fixture.home,
                "platformFamily":"windows",
                "platformOs":"windows"
            }
        })
        .to_string(),
    ))?;
    let initialized: Value = serde_json::from_str(socket.read()?.to_text()?)?;
    assert_eq!(initialized["method"], "initialized");
    socket.send(Message::text(delta("watch-late-delta").to_string()))?;
    socket.send(Message::text(
        json!({
            "jsonrpc":"2.0","id":"watch-observer-request","method":"item/tool/requestUserInput",
            "params":{"threadId":"thread","turnId":"turn","itemId":"item","questions":[]}
        })
        .to_string(),
    ))?;
    // The ping follows the server request in the same wire stream. Receiving
    // its pong as the next frame proves Watch advanced without replying.
    let barrier = b"observer-barrier".to_vec().into();
    socket.send(Message::Ping(barrier))?;
    assert!(
        matches!(socket.read()?, Message::Pong(bytes) if bytes.as_ref() == b"observer-barrier"),
        "Watch must not answer a server request"
    );
    socket.close(None)?;
    drop(socket);
    let child = fixture.child.as_mut().expect("fixture child");
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait()?.is_none() {
        anyhow::ensure!(
            Instant::now() < deadline,
            "Watch did not exit on disconnect"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let output = fixture
        .child
        .take()
        .expect("fixture child")
        .wait_with_output()?;
    let stdout = String::from_utf8(output.stdout)?;
    for marker in [
        "watch-early-delta",
        "watch-late-delta",
        "watch-observer-request",
    ] {
        assert_eq!(
            stdout.matches(marker).count(),
            1,
            "missing or repeated {marker}: {stdout}"
        );
    }
    Ok(())
}
