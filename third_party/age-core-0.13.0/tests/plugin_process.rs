#![cfg(windows)]

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::fs::symlink_file;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use age_core::plugin::Connection;

fn main() {
    let mut args = env::args_os();
    let invoked = PathBuf::from(args.next().expect("executable name"));
    if let Some(mode) = args.next() {
        child(&invoked, &mode.to_string_lossy());
        return;
    }

    let bin_dir = tempfile::tempdir().unwrap();
    let binary = bin_dir.path().join("fixture.exe");
    fs::copy(env::current_exe().unwrap(), &binary).unwrap();

    let missing = Connection::open(&bin_dir.path().join("not-installed.exe"), "graceful");
    assert_eq!(missing.err().unwrap().kind(), io::ErrorKind::NotFound);

    // Windows symlinks require Developer Mode or elevated privileges. Exercise both the
    // ordinary binary and the aliases when available, and label any unavailable coverage.
    let mut linked = false;
    for alias_name in ["age-plugin-one.exe", "age-plugin-two.exe"] {
        let alias = bin_dir.path().join(alias_name);
        match symlink_file(&binary, &alias) {
            Ok(()) => {
                linked = true;
                graceful_finish(&alias, alias_name);
            }
            Err(e) if e.raw_os_error() == Some(1314) => {
                eprintln!("alias coverage unavailable: {e}");
                break;
            }
            Err(e) => panic!("could not create disposable executable alias: {e}"),
        }
    }
    graceful_finish(&binary, "fixture.exe");
    println!("graceful finish, exit status and cwd lifecycle passed; executable aliases: {linked}");

    let completion_marker = bin_dir.path().join("completed-after-eof");
    fs::remove_file(&completion_marker).unwrap();
    let mut connection = Connection::open(&binary, "graceful").unwrap();
    let cwd = round_trip(&mut connection, "fixture.exe");
    drop(connection);
    wait_until(|| completion_marker.is_file() && !cwd.exists());
    println!("ordinary drop closed stdin, allowed final plugin work, and removed cwd after exit");

    let mut connection = Connection::open(&binary, "park").unwrap();
    let cwd = round_trip(&mut connection, "fixture.exe");
    assert!(!connection.cancel().unwrap().success());
    assert!(!cwd.exists());
    println!("explicit cancellation terminated the disposable direct child and removed its cwd");

    for (mode, expected) in [
        ("early-eof", io::ErrorKind::UnexpectedEof),
        ("early-error", io::ErrorKind::InvalidData),
    ] {
        let mut connection = Connection::open(&binary, mode).unwrap();
        assert_eq!(
            connection
                .bidir_receive(&[], |_, _| unreachable!())
                .unwrap_err()
                .kind(),
            expected
        );
        let cwd = fs::read_to_string(bin_dir.path().join(mode)).unwrap();
        drop(connection);
        wait_until(|| !Path::new(&cwd).exists());
    }
    println!("EOF and protocol error cleanup passed");
}

fn graceful_finish(binary: &Path, name: &str) {
    let mut connection = Connection::open(binary, "graceful").unwrap();
    let cwd = round_trip(&mut connection, name);
    assert!(connection.finish().unwrap().success());
    assert!(!cwd.exists());
}

type Client = Connection<
    age_core::io::DebugReader<std::process::ChildStdout>,
    age_core::io::DebugWriter<std::process::ChildStdin>,
>;

fn round_trip(connection: &mut Client, name: &str) -> PathBuf {
    connection
        .unidir_send(|mut phase| phase.send("start", &[], b"marker"))
        .unwrap();

    let mut cwd = None;
    connection
        .bidir_receive(&["ready"], |stanza, reply| {
            assert_eq!(stanza.args, [name]);
            let path = PathBuf::from(std::str::from_utf8(&stanza.body).unwrap());
            assert!(path.is_dir());
            cwd = Some(path);
            reply.ok(Some(b"ack"))
        })
        .unwrap();
    cwd.unwrap()
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "disposable plugin cleanup did not finish"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn child(invoked: &Path, mode: &str) {
    let cwd = env::current_dir().unwrap();
    let bin_dir = invoked.parent().unwrap();
    match mode {
        "--age-plugin=early-eof" => {
            fs::write(bin_dir.join("early-eof"), cwd.to_str().unwrap()).unwrap();
            return;
        }
        "--age-plugin=early-error" => {
            fs::write(bin_dir.join("early-error"), cwd.to_str().unwrap()).unwrap();
            let mut stdout = io::stdout();
            stdout.write_all(b"not a stanza\n").unwrap();
            stdout.flush().unwrap();
            // A bounded fault fixture: if cleanup failed, the test reports the timeout
            // and the disposable process still exits on its own.
            thread::sleep(Duration::from_secs(15));
            return;
        }
        "--age-plugin=graceful" | "--age-plugin=park" => (),
        _ => panic!("unexpected fixture mode"),
    }

    let name = invoked.file_name().unwrap().to_str().unwrap();
    let mut connection = Connection::accept();
    let (start, _, _, _) = connection
        .unidir_receive::<_, (), (), (), (), _, _, _, _>(
            ("start", Ok),
            ("other", |_| Err(())),
            (None, |_| Ok(())),
            (None, |_| Ok(())),
        )
        .unwrap();
    let start = start.unwrap();
    assert_eq!(start.len(), 1);
    assert_eq!(start[0].body, b"marker");
    connection
        .bidir_send(|mut phase| {
            let response = phase
                .send("ready", &[name], cwd.to_str().unwrap().as_bytes())?
                .expect("ready accepted");
            assert_eq!(response.body, b"ack");
            Ok(())
        })
        .unwrap();

    if mode == "--age-plugin=park" {
        thread::sleep(Duration::from_secs(15));
    } else {
        // The cwd must outlive protocol completion and remain usable until child exit.
        let mut byte = [0];
        assert_eq!(io::stdin().read(&mut byte).unwrap(), 0);
        fs::write(cwd.join("last-use"), b"completed").unwrap();
        fs::write(bin_dir.join("completed-after-eof"), b"completed").unwrap();
    }
}
