//! A real `tsvz serve`, driven over its socket and through the command line (§20.8, §21).

use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tsvz::handler::Response;
use tsvz::handler::pointer;
use tsvz::handler::protocol::read_response;

fn tsvz() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tsvz"))
}

/// A running `tsvz serve`; killed if a test leaves it running.
struct Served {
    child: Child,
    stderr: PathBuf,
}

impl Served {
    fn start(store: &Path, extra: &[&str]) -> Served {
        Served::start_with(store, extra, &[])
    }

    /// [`Served::start`] with these environment variables too. Its socket's directory is made
    /// beside the store, where the test's own clean-up takes one that a killed handler left.
    fn start_with(store: &Path, extra: &[&str], env: &[(&str, &Path)]) -> Served {
        Served::start_as(store, |serve| {
            serve.args(extra).envs(env.iter().copied());
        })
    }

    /// [`Served::start`], the command changed by `more`.
    fn start_as(store: &Path, more: impl FnOnce(&mut Command)) -> Served {
        let stderr = store.with_extension("serve-stderr");
        let mut serve = tsvz();
        serve
            .arg("serve")
            .arg(store)
            .env("TMPDIR", store.parent().unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).unwrap());
        more(&mut serve);
        let child = serve.spawn().unwrap();
        let mut served = Served { child, stderr };
        let deadline = Instant::now() + Duration::from_secs(10);
        while connect(store).is_none() {
            if let Some(status) = served.child.try_wait().unwrap() {
                panic!("serve exited {status}: {}", served.stderr());
            }
            assert!(Instant::now() < deadline, "no handler: {}", served.stderr());
            std::thread::sleep(Duration::from_millis(20));
        }
        served
    }

    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    /// Wait for the handler to exit; its exit status.
    fn wait(&mut self) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(
                Instant::now() < deadline,
                "serve did not exit: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn signal(&self, signal: i32) {
        // SAFETY: kill only sends a signal to the child, which is still ours to reap.
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }

    /// Stop the handler with SIGSTOP and return once it has stopped: `kill` returns before the
    /// signal has taken hold, and a request sent meanwhile can be answered (in the runs where a
    /// test failed so, no thread of the handler had stopped just after `kill`).
    fn pause(&self) {
        self.signal(libc::SIGSTOP);
        let mut status = 0;
        loop {
            // SAFETY: waits for a change of state of the child, which is still ours to reap;
            // WUNTRACED reports its stop, which comes once every thread of it has stopped.
            let pid =
                unsafe { libc::waitpid(self.child.id() as i32, &mut status, libc::WUNTRACED) };
            if pid < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            assert!(
                pid > 0 && libc::WIFSTOPPED(status),
                "the handler did not stop: {pid} {status:#x}"
            );
            return;
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A connection to the store's handler, through a trusted pointer file.
fn connect(store: &Path) -> Option<UnixStream> {
    let info = pointer::lookup(store).ok()??;
    pointer::connect(&info, Some(Duration::from_secs(10))).ok()
}

/// Send raw request bytes on `conn` and read one response.
fn send(conn: &mut UnixStream, bytes: &[u8]) -> Response {
    conn.write_all(bytes).unwrap();
    read_response(&mut BufReader::new(conn.try_clone().unwrap())).unwrap()
}

fn ask(store: &Path, line: &str) -> Response {
    let mut conn = connect(store).expect("a handler");
    send(&mut conn, format!("{line}\n").as_bytes())
}

fn run(dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = tsvz()
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

fn store(dir: &Path, content: &str) -> PathBuf {
    let p = dir.join("s.tsvz");
    fs::write(&p, content).unwrap();
    p
}

/// The pointer file of `store` naming a socket this test listens on: a stand-in for a handler,
/// to do with a connection what a real one does only when the timing allows; and the pointer file,
/// locked as a handler holds it (a command takes a pointer file that no process holds for one its
/// handler left when it ended).
fn stand_in_handler(dir: &Path, store: &Path) -> (UnixListener, fs::File) {
    let sock = dir.join("sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let at = pointer::path_of(store);
    fs::write(
        &at,
        format!(
            "tsvz-handler\t1\naddress\tunix:{}\nhost\t{}\npid\t{}\n",
            sock.display(),
            pointer::hostname(),
            std::process::id()
        ),
    )
    .unwrap();
    fs::set_permissions(&at, fs::Permissions::from_mode(0o644)).unwrap();
    let held = fs::File::open(&at).unwrap();
    use std::os::fd::AsRawFd;
    // SAFETY: flock only operates on the descriptor, which `held` keeps open.
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    (listener, held)
}

/// The next connection to a stand-in handler, with a limit on every wait for its request: a
/// command that never connects or never sends fails the test, it does not leave it hanging. 10 s
/// is how long `Served::start` gives a process to start.
fn accept_within_10s(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((conn, _)) => {
                conn.set_nonblocking(false).unwrap(); // macOS passes the listener's mode on
                conn.set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                return conn;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no command connected");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
}

/// Make a command's standard output a socket nobody reads, so that its writes fail with EPIPE as
/// they do to a closed pipe. The pair is made in the forked child, just before it execs: no
/// other process can hold the read end. A pair made by the test, with both ends close-on-exec,
/// was still held by a child that another test of this binary was forking at that moment (a
/// command got a reader and printed, in 1 of 120 runs of the binary), and a `pipe(2)` without
/// that flag in 3 of 120.
fn unread_stdout(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure runs in the forked child, before exec, and calls only socketpair,
    // close and dup2, which are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            let mut fds = [0; 2];
            if libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(fds[0]);
            if libc::dup2(fds[1], 1) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(fds[1]);
            Ok(())
        })
    }
}

#[test]
fn a_client_that_hangs_up_before_its_answer_leaves_the_handler_serving() {
    let dir = tempfile::tempdir().unwrap();
    let rows: String = (0..50_000)
        .map(|i| format!("k{i}\t{}\n", "v".repeat(40)))
        .collect();
    let s = store(dir.path(), &rows);
    let _served = Served::start(&s, &[]);
    for _ in 0..5 {
        let mut conn = connect(&s).unwrap();
        conn.write_all(b"read\n").unwrap();
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(ask(&s, "len").lines, ["50000"]);
}

#[test]
fn stop_ends_the_connections_still_open() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "k\tv\n");
    let mut served = Served::start(&s, &[]);
    let mut idle = connect(&s).unwrap();
    idle.write_all(b"len").unwrap(); // a request never finished
    // Before the stop: macOS refuses to set options on a socket its peer has closed.
    idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let stop = run(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(stop.status.code(), Some(0), "{}", text(&stop.stderr));
    assert_eq!(served.wait(), 0);
    let mut byte = [0u8; 1];
    assert_eq!(idle.read(&mut byte).unwrap_or(0), 0, "closed");
}

/// The socket that the pointer file of `store` names.
fn socket_of(store: &Path) -> PathBuf {
    let info = pointer::lookup(store).unwrap().unwrap();
    PathBuf::from(&info.address["unix:".len()..])
}

#[test]
fn a_socket_goes_to_the_temporary_directory_or_to_tmp() {
    // Under `$XDG_RUNTIME_DIR`, where 0.2.13 made it, it went as its user's last session ended.
    // (a short path: the socket in it has to be short enough, whatever `$TMPDIR` the tests run with)
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let s = store(dir.path(), "k\tv\n");
    let run = dir.path().join("run");
    let deep = dir.path().join("d".repeat(120));
    fs::create_dir(&run).unwrap();
    fs::create_dir(&deep).unwrap();
    let place = |tmp: &Path| {
        let env = [("XDG_RUNTIME_DIR", run.as_path()), ("TMPDIR", tmp)];
        let mut served = Served::start_with(&s, &[], &env);
        let socket = socket_of(&s);
        assert_eq!(ask(&s, "stop").status, 0);
        assert_eq!(served.wait(), 0);
        assert!(!socket.parent().unwrap().exists(), "{}", socket.display());
        socket.parent().unwrap().parent().unwrap().to_path_buf()
    };
    assert_eq!(place(dir.path()), dir.path());
    // Where its path would be too long there, and where that directory is not there.
    assert_eq!(place(&deep), Path::new("/tmp"));
    assert_eq!(place(&dir.path().join("none")), Path::new("/tmp"));
    for unused in [&run, &deep] {
        assert_eq!(fs::read_dir(unused).unwrap().count(), 0);
    }
}

#[test]
fn a_serve_that_cannot_make_its_socket_leaves_nothing_behind() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let s = store(dir.path(), "k\tv\n");
    let tmp = dir.path().join("tmp");
    fs::create_dir(&tmp).unwrap();
    // No file of this process may hold a byte, so that the pointer file is not written once the socket is bound (it
    // ends, should it serve).
    let args = ["--x-idle-timeout", "5", "serve", "s.tsvz"];
    let mut serve = tsvz();
    serve.current_dir(dir.path()).env("TMPDIR", &tmp).args(args);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        serve.pre_exec(|| {
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            match libc::setrlimit(libc::RLIMIT_FSIZE, &none) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
    let out = serve.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).is_empty());
    assert!(!pointer::path_of(&s).exists(), "no pointer file is left");
    assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0, "nor a directory");
}

#[test]
fn a_server_whose_folder_was_renamed_stops_at_its_next_request() {
    // The pointer file moves along and goes on naming the server, which goes by the store's path as it was given:
    // a `clear` of the renamed store emptied the one that is at the old name now, and exited 0.
    let dir = tempfile::tempdir().unwrap();
    let (data, old) = (dir.path().join("data"), dir.path().join("data.old"));
    let tmp = [("TMPDIR", dir.path())];
    for (args, code) in [
        (&["clear", "s.tsvz"][..], 1),
        (&["set", "s.tsvz", "k", "v"], 0),
        (&["get", "s.tsvz", "a"], 0),
        (&["stop", "s.tsvz"], 1),
    ] {
        fs::create_dir(&data).unwrap();
        let s = store(&data, "a\t1\n");
        let mut served = Served::start_with(&s, &["-q"], &tmp);
        fs::rename(&data, &old).unwrap();
        fs::create_dir(&data).unwrap();
        let new = store(&data, "b\t2\n");
        let (status, out, err) = cli(&old, args, b"");
        assert_eq!(status, code, "{args:?}: {err}");
        assert_eq!(fs::read(&new).unwrap(), b"b\t2\n", "{args:?}");
        let moved = fs::read_to_string(old.join("s.tsvz")).unwrap();
        match args[0] {
            "set" => assert_eq!(moved, "a\t1\nk\tv\n", "made on the files"),
            "get" => assert_eq!(out, "a\t1\n"),
            _ => assert_eq!(moved, "a\t1\n", "{args:?}"),
        }
        if args[0] == "stop" {
            assert!(err.contains("the folder of the store was renamed"), "{err}");
        }
        assert_eq!(served.wait(), 0);
        let said = fs::read_to_string(old.join("s.serve-stderr")).unwrap();
        assert!(
            said.contains("s.tsvz.serve is gone or was replaced; stopping"),
            "{said}"
        );
        assert_eq!(said.lines().count(), 1, "{said}");
        fs::remove_dir_all(&old).unwrap();
        fs::remove_dir_all(&data).unwrap();
    }
}

#[test]
fn a_server_whose_pointer_file_was_removed_answers_nothing_more() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let mut served = Served::start(&s, &[]);
    let mut conn = connect(&s).unwrap();
    assert_eq!(send(&mut conn, b"get\ta\n").lines, ["a\t1"]);
    fs::remove_file(pointer::path_of(&s)).unwrap();
    // Another server can take the store then: both would answer.
    conn.write_all(b"--x-written\tset\tb\t2\n").unwrap();
    let mut answer = Vec::new();
    let _ = conn.read_to_end(&mut answer); // the end of the connection, or a reset
    assert_eq!(text(&answer), "");
    assert_eq!(served.wait(), 0);
    assert_eq!(fs::read(&s).unwrap(), b"a\t1\n");
}
#[test]
fn serve_answers_until_stop_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let s = dir.path().join("s.tsvz");
    let mut served = Served::start(&s, &[]);
    assert_eq!(fs::read(&s).unwrap(), b"", "serve creates a missing store");
    assert_eq!(ask(&s, "set\tk\tv").status, 0);
    assert_eq!(ask(&s, "get\tk").lines, ["k\tv"]);
    let info = pointer::lookup(&s).unwrap().unwrap();
    let socket = PathBuf::from(&info.address["unix:".len()..]);
    let stop = run(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(stop.status.code(), Some(0), "{}", text(&stop.stderr));
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    assert!(
        !pointer::path_of(&s).exists(),
        "the pointer file is removed"
    );
    assert!(
        !socket.parent().unwrap().exists(),
        "the socket directory is removed"
    );
    assert_eq!(fs::read_to_string(&s).unwrap(), "k\tv\n");
    assert!(served.stderr().contains("serving"), "{}", served.stderr());
}

#[test]
fn a_handler_serves_the_numbered_parts_beside_a_directory_of_the_stores_name() {
    let dir = tempfile::tempdir().unwrap();
    let s = dir.path().join("s.tsvz");
    fs::create_dir(&s).unwrap();
    fs::write(dir.path().join("s.tsvz.1"), "a\t1\n").unwrap();
    let mut served = Served::start(&s, &[]);
    assert_eq!(ask(&s, "get\ta").lines, ["a\t1"]);
    assert_eq!(ask(&s, "set\tb\t2").status, 0);
    assert_eq!(ask(&s, "get\tb").lines, ["b\t2"]);
    assert_eq!(ask(&s, "stop").status, 0);
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    let part = dir.path().join("s.tsvz.1");
    assert_eq!(fs::read_to_string(part).unwrap(), "a\t1\nb\t2\n");
}

#[test]
fn a_quiet_handler_still_reports_writes_that_fail() {
    // -q prints errors only, and a write that fails is one.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let mut served = Served::start(&s, &["-q"]);
    fs::remove_file(&s).unwrap();
    fs::create_dir(&s).unwrap(); // every append fails, even as root
    assert_eq!(ask(&s, "--x-written\tset\tb\t2").status, 1);
    fs::remove_dir(&s).unwrap();
    let stop = run(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(stop.status.code(), Some(0), "{}", text(&stop.stderr));
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    let said = served.stderr();
    assert!(said.contains("a batch of 1 writes failed"), "{said:?}");
    assert!(!said.contains("serving"), "and nothing else: {said:?}");
}

#[test]
fn while_writes_fail_every_answer_says_so_one_to_a_request_it_cannot_parse_too() {
    // Every answer but `stop`'s carries the warning that acknowledged writes may be lost, as
    // TSVZ.py's do: also one with status 2, for a request the handler cannot parse (0.2.3 gave
    // those none).
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let _served = Served::start(&s, &[]);
    fs::remove_file(&s).unwrap();
    fs::create_dir(&s).unwrap(); // every append fails, even as root
    let mut conn = connect(&s).unwrap();
    assert_eq!(send(&mut conn, b"--x-written\tset\tb\t2\n").status, 1);
    for bad in [
        &b"frobnicate\n"[..],
        b"--bogus\tlen\n",
        b"len\tx\n",
        b"setdefault\t#_defaults_#\tx\n",
    ] {
        let r = send(&mut conn, bad);
        assert_eq!(r.status, 2, "{r:?}");
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.contains("writes are failing") && d.contains("may be lost")),
            "{}: {r:?}",
            text(bad)
        );
    }
    fs::remove_dir(&s).unwrap();
    fs::write(&s, "a\t1\n").unwrap();
    assert_eq!(send(&mut conn, b"--x-written\tset\tc\t3\n").status, 0);
    let r = send(&mut conn, b"frobnicate\n");
    assert_eq!(
        (r.status, r.diagnostics.len()),
        (2, 0),
        "writes work: {r:?}"
    );
}

#[test]
fn a_routed_pop_whose_row_cannot_be_printed_puts_it_back() {
    // The handler deletes the row before the command prints it: a row that cannot be printed
    // (here to a socket nobody reads) is put back, not lost.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let _served = Served::start(&s, &[]);
    for op in [&["pop", "s.tsvz", "a"][..], &["popitem", "s.tsvz"][..]] {
        let out = unread_stdout(
            tsvz()
                .current_dir(dir.path())
                .args(op)
                .stdin(Stdio::null())
                .stderr(Stdio::piped()),
        )
        .output()
        .unwrap();
        assert_eq!(out.status.code(), Some(1), "{op:?}: {}", text(&out.stderr));
        assert!(
            text(&out.stderr).contains("it was put back"),
            "{}",
            text(&out.stderr)
        );
        let mut keys = ask(&s, "keys").lines;
        keys.sort();
        assert_eq!(keys, ["a", "b"], "{op:?}: {}", text(&out.stderr));
    }
    assert_eq!(ask(&s, "get\ta").lines, ["a\t1"]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_child_spawned_while_a_client_connects_never_inherits_its_connection() {
    // A connection inherited across exec keeps the handler's connection open (no idle
    // timeout) for as long as the child lives: close-on-exec is set as the socket is made.
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let mut served = Served::start(&s, &[]);
    let done = Arc::new(AtomicBool::new(false));
    let connector = {
        let (done, s) = (done.clone(), s.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                // A connect the handler is too slow to take (its queue full under this flood
                // on a busy host: "not accepting connections") still made its socket, which is
                // what a child must not inherit.
                let _ = tsvz::handler::Client::connect(&s);
            }
        })
    };
    let mut inherited = 0;
    for _ in 0..600 {
        let out = Command::new("ls")
            .args(["-l", "/proc/self/fd"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        inherited += usize::from(text(&out.stdout).contains("socket:"));
    }
    done.store(true, Ordering::Relaxed);
    connector.join().unwrap();
    assert_eq!(
        inherited, 0,
        "{inherited} of 600 children inherited a client socket"
    );
    let ended = served.child.try_wait().unwrap();
    assert!(
        ended.is_none(),
        "the handler ended {ended:?}: {}",
        served.stderr()
    );
}

#[test]
fn a_zero_timeout_is_the_shortest_wait_not_none() {
    // std refuses a zero socket timeout; taken as given, a zero limit meant waiting forever.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let served = Served::start(&s, &[]);
    let client = tsvz::handler::Client::connect(&s).unwrap();
    let mut client = client.timeout(Some(Duration::ZERO));
    served.pause();
    let (done, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(client.get("a").is_err());
    });
    let failed = answered.recv_timeout(Duration::from_secs(3));
    served.signal(libc::SIGCONT);
    assert_eq!(
        failed,
        Ok(true),
        "a zero timeout waited for a stopped handler"
    );
}

#[test]
fn a_client_cannot_send_a_request_inside_a_marker_key() {
    // A marker key with a line break would end the request line, and what follows it would
    // run as a request of its own.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let _served = Served::start(&s, &[]);
    let mut client = tsvz::handler::Client::connect(&s).unwrap();
    for key in ["#_x_#\nclear", "#_y_#\nstop", "a"] {
        let marker = tsvz::Record::Marker {
            key: key.into(),
            values: vec![],
        };
        let e = client.set(&[marker]).unwrap_err();
        assert!(e.to_string().contains("not a marker key"), "{key:?}: {e}");
    }
    assert_eq!(client.len().unwrap(), 1, "nothing ran");
    assert_eq!(ask(&s, "get\ta").lines, ["a\t1"]);
}

#[test]
fn a_put_back_keeps_a_data_key_shaped_like_a_marker_a_data_key() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "<#>_x_#\tkeep me\na\t1\n");
    let _served = Served::start(&s, &[]);
    let out = unread_stdout(
        tsvz()
            .current_dir(dir.path())
            .args(["popitem", "s.tsvz", "first"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped()),
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("it was put back"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(ask(&s, "get\t<#>_x_#").lines, ["<#>_x_#\tkeep me"]);
}

#[test]
fn stopping_the_handler_loses_no_row_a_pop_in_flight_took() {
    // A pop answered after its tombstone is written must reach its client, or not be made:
    // a stop lets requests already read finish and answer, and closes the connections after.
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let rows = 100_000;
    let mut content = String::from("#_write_ack_#\tdisk\n");
    for i in 0..rows {
        content.push_str(&format!("k{i}\tv{i}\n"));
    }
    let s = store(dir.path(), &content);
    let mut served = Served::start(&s, &[]);
    let popped = Arc::new(AtomicUsize::new(0));
    let consumers: Vec<_> = (0..4)
        .map(|_| {
            let mut client = tsvz::handler::Client::connect(&s).unwrap();
            let popped = popped.clone();
            std::thread::spawn(move || {
                let mut got = Vec::new();
                while let Ok(Some(row)) = client.popitem(false) {
                    got.push(row[0].clone());
                    popped.fetch_add(1, Ordering::SeqCst);
                }
                got
            })
        })
        .collect();
    // Stopped once the consumers are under way, however long that takes on a busy host.
    let deadline = Instant::now() + Duration::from_secs(60);
    while popped.load(Ordering::SeqCst) <= 10 {
        assert!(Instant::now() < deadline, "the consumers never got going");
        std::thread::sleep(Duration::from_millis(5));
    }
    let stop = run(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(stop.status.code(), Some(0), "{}", text(&stop.stderr));
    let answered: Vec<String> = consumers
        .into_iter()
        .flat_map(|c| c.join().unwrap())
        .collect();
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    let answered: std::collections::HashSet<String> = answered.into_iter().collect();
    let lost: Vec<String> = (0..rows)
        .map(|i| format!("k{i}"))
        .filter(|k| !answered.contains(k) && left.get(k).is_none())
        .collect();
    assert!(!left.is_empty(), "stopped before the queue was empty");
    assert!(
        answered.len() > 10,
        "the consumers popped: {}",
        answered.len()
    );
    assert!(lost.is_empty(), "deleted and never answered: {lost:?}");
}

/// Wait until a writer waits for the write lock on the store file `part`, which the test holds:
/// the handler's writer, stalled as a slow disk would stall it, with the write a request queued
/// (the test's next step needs it queued, and a host busy enough may not give the handler any
/// fixed time). Linux lists it in /proc/locks (`->`: a lock waited for, on the file's inode); macOS
/// has no such list, and there the test waits 200 ms, as these tests did before.
fn wait_for_a_writer_on(part: &Path) {
    // 10 s: how long `Served::start` gives a process to start.
    wait_for_a_writer_within(part, Duration::from_secs(10), Duration::from_millis(200));
}

/// [`wait_for_a_writer_on`] for a writer that comes later: `within` is how long Linux waits for
/// it, `otherwise` the time macOS, with no list to look in, sleeps.
fn wait_for_a_writer_within(part: &Path, within: Duration, otherwise: Duration) {
    #[cfg(target_os = "linux")]
    {
        let _ = otherwise;
        let inode = format!(":{} ", fs::metadata(part).unwrap().ino());
        let deadline = Instant::now() + within;
        loop {
            let locks = fs::read_to_string("/proc/locks").unwrap();
            if locks
                .lines()
                .any(|l| l.contains(" -> ") && l.contains(&inode))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no writer waits for {}: {locks}",
                part.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (part, within); // no list to find its writer in
        std::thread::sleep(otherwise);
    }
}

#[test]
fn a_command_ended_as_it_waits_for_the_lock_leaves_the_file_as_it_was() {
    // As a Ctrl-C ends it: at once, though another program holds the lock, and nothing is deleted
    // or written.
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    for (name, content, args) in [
        ("s.tsvz", "a\t1\nb\t2\n", &["pop", "s.tsvz", "a"][..]),
        (
            "s.tsvz",
            "a\t1\nb\t2\n",
            &["setdefault", "s.tsvz", "n", "1"],
        ),
        ("s.tsv", "\na\t1\nb\t2\n", &["popitem", "s.tsv"]),
        ("one.tsv", "a\nb\n", &["popitem", "one.tsv"]),
        ("one.tsv", "a\nb\n", &["delete", "one.tsv", "a"]),
    ] {
        let p = dir.path().join(name);
        fs::write(&p, content).unwrap();
        let part = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = tsvz::lock::lock(&part).unwrap();
        let mut child = tsvz()
            .current_dir(dir.path())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_a_writer_on(&p);
        // SAFETY: kill only sends a signal to the child, which is still ours to reap.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("{args:?}: still there"); // (the lock is held)
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGTERM), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {}", text(&out.stdout));
        drop(held);
        assert_eq!(fs::read_to_string(&p).unwrap(), content, "{args:?}");
    }
}

#[test]
fn a_pop_whose_answer_a_stop_cuts_off_gets_its_row_put_back() {
    // A stop gives a pop's answer FINISH to be read, then cuts its connection off: the handler
    // puts the row back through its engine, which the stop closes only after it, before `serve`
    // ends (0.2.3 printed the row on standard error and left it deleted; 0.2.4 put it back on the
    // files, beside the engine it had closed).
    let dir = tempfile::tempdir().unwrap();
    // More than a socket's buffer holds (about 200 KiB on Linux, 8 KiB on macOS): the answer waits.
    let big = "v".repeat(4 << 20);
    let s = store(dir.path(), &format!("a\t{big}\nb\t2\n"));
    let mut served = Served::start(&s, &[]);
    let mut conn = connect(&s).unwrap();
    conn.write_all(b"pop\ta\n").unwrap();
    wait_for_the_tombstone_of_a(&s); // written before the answer, which this client never reads
    served.signal(libc::SIGTERM);
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    let said = served.stderr();
    assert!(
        said.contains("could not be written") && said.contains("it was put back"),
        "{said}"
    );
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    assert_eq!(left.get("a").map(|r| r.to_vec()), Some(vec![big]));
    assert!(left.get("b").is_some());
    drop(conn);
}

/// Wait until the file of the store `s` ends with the tombstone of `a`.
fn wait_for_the_tombstone_of_a(s: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fs::read(s).unwrap().ends_with(b"\na\n") {
        assert!(
            Instant::now() < deadline,
            "the pop's tombstone was never written"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_stop_returns_only_once_the_row_of_a_pop_it_cut_off_is_put_back() {
    // The pointer file goes after the put-backs, and `tsvz stop` waits for it: here the put-back
    // waits for the part's lock, held by the test, and the stop must wait with it (0.2.4's
    // build removed the pointer file first, so `tsvz stop` returned, and a new `serve` could
    // start, with the put-back still to be written: the row, or a write acknowledged since, could
    // be lost or overwritten).
    let dir = tempfile::tempdir().unwrap();
    let big = "v".repeat(4 << 20); // more than a socket's buffer holds: the answer waits
    let s = store(dir.path(), &format!("a\t{big}\nb\t2\n"));
    let mut served = Served::start(&s, &[]);
    let mut conn = connect(&s).unwrap();
    conn.write_all(b"pop\ta\n").unwrap();
    wait_for_the_tombstone_of_a(&s);
    let part = fs::OpenOptions::new().append(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&part).unwrap();
    let mut stop = tsvz()
        .current_dir(dir.path())
        .args(["stop", "s.tsvz"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // FINISH after the stop began, the answer the client does not read is cut off, and the
    // put-back waits for the lock (10 s more: a host busy enough to need them).
    wait_for_a_writer_within(
        &s,
        tsvz::handler::server::FINISH + Duration::from_secs(10),
        tsvz::handler::server::FINISH + Duration::from_secs(1),
    );
    std::thread::sleep(Duration::from_millis(300)); // a stop that did not wait would be back by now
    assert!(
        stop.try_wait().unwrap().is_none(),
        "`tsvz stop` returned with the put-back still to be written"
    );
    assert!(pointer::path_of(&s).exists(), "the pointer file went first");
    drop(held);
    let stop = stop.wait_with_output().unwrap();
    assert_eq!(stop.status.code(), Some(0), "{}", text(&stop.stderr));
    // The row is back by the time `tsvz stop` returns, not only once `serve` has ended.
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    assert_eq!(left.get("a").map(|r| r.to_vec()), Some(vec![big]));
    assert!(left.get("b").is_some());
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    drop(conn);
}

/// Wait until the handler has begun to stop (it says why on its standard error).
fn wait_until_stopping(served: &Served) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !served.stderr().contains("; stopping") {
        assert!(
            Instant::now() < deadline,
            "not stopping: {}",
            served.stderr()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_pop_whose_write_outlasts_the_stop_s_window_still_gets_its_row() {
    // A signal stops the handler while a pop's tombstone waits to be written (here for the part's
    // lock, held past the stop's window): the stop writes the tombstone, so the pop's answer is
    // the row's only copy, and it must reach its client.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let mut served = Served::start(&s, &[]);
    let mut client = tsvz::handler::Client::connect(&s).unwrap();
    // The part's write lock, held here, stalls the handler's writes as a slow disk would.
    let part = fs::OpenOptions::new().append(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&part).unwrap();
    let popper = std::thread::spawn(move || client.pop("a"));
    wait_for_a_writer_on(&s); // the pop's tombstone is queued
    served.signal(libc::SIGTERM);
    std::thread::sleep(tsvz::handler::server::FINISH + Duration::from_secs(1));
    drop(held);
    let popped = popper.join().unwrap();
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    match popped {
        Ok(Some(row)) => {
            assert_eq!(row, ["a", "1"]);
            assert!(left.get("a").is_none(), "answered, and still in the files");
        }
        // Not read before the stop: not taken. Only where the wait above was a time (macOS, which
        // also drops a request queued on the connection at the stop).
        other => {
            #[cfg(target_os = "linux")]
            panic!("the pop was queued: {other:?}");
            #[cfg(not(target_os = "linux"))]
            assert!(
                left.get("a").is_some(),
                "deleted and never answered: {other:?}"
            );
        }
    }
    assert!(left.get("b").is_some());
}

#[test]
fn what_a_handler_has_taken_is_done_and_answered_however_long_its_stop_takes() {
    // A signal cut off work of over 5 s: `tsvz scrub` exited 1, "may or may not have been applied", though the
    // handler finished it, and so did a `set` that waited behind it. Here both wait for the part's lock.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\na\t2\n");
    let mut served = Served::start(&s, &[]);
    let part = fs::OpenOptions::new().append(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&part).unwrap();
    let ask = |args: &[&str]| {
        tsvz()
            .current_dir(dir.path())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let scrub = ask(&["scrub", "s.tsvz"]);
    wait_for_a_writer_on(&s);
    let set = ask(&["set", "s.tsvz", "b", "3"]);
    std::thread::sleep(Duration::from_secs(2)); // (it is taken, and waits behind the scrub)
    served.signal(libc::SIGTERM);
    std::thread::sleep(tsvz::handler::server::FINISH + Duration::from_secs(1));
    drop(held);
    for done in [scrub, set] {
        let out = done.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(text(&out.stderr), "", "through the handler");
    }
    assert_eq!(served.wait(), 0);
    let left = fs::read_to_string(&s).unwrap();
    assert_eq!(left, "#_version_#\t1\na\t2\nb\t3\n");
    let said = served.stderr();
    let waits = "stopping once the requests under way are done";
    assert_eq!(said.matches(waits).count(), 1, "{said}");
}

#[test]
fn a_second_signal_during_a_stop_does_not_end_serve() {
    // The stop waits for a write (here the part's lock, held past the signals); the operator
    // presses Ctrl-C again, or sends HUP after TERM. Each is taken and changes nothing: left
    // pending, it ended `serve` by its default action once it gave its signal mask back, after the
    // stop was done (0.2.2's first build; 0.2.1 ended with status 0).
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let mut served = Served::start(&s, &[]);
    let part = fs::OpenOptions::new().append(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&part).unwrap();
    // Answered once queued (the store acknowledges from memory): the stop has it to write, so it
    // waits for the lock whatever the timing (0.2.3 timed a pop with a sleep, and on a busy host
    // the stop could end before the signals came).
    assert_eq!(ask(&s, "set\tc\t3").status, 0);
    served.signal(libc::SIGTERM);
    wait_until_stopping(&served);
    served.signal(libc::SIGHUP);
    served.signal(libc::SIGINT);
    std::thread::sleep(Duration::from_millis(300)); // the signals are taken; the stop still waits
    assert!(
        !served.stderr().contains("stopped serving"),
        "the stop did not wait for the write: {}",
        served.stderr()
    );
    drop(held);
    assert_eq!(served.wait(), 0, "{}", served.stderr()); // -1: ended by a signal
    assert!(
        served.stderr().contains("stopped serving"),
        "{}",
        served.stderr()
    );
    assert_eq!(served.stderr().matches("; stopping").count(), 1);
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    assert_eq!(
        left.get("c").map(|r| r.to_vec()),
        Some(vec!["3".to_string()])
    );
}

#[test]
fn signals_sent_without_pause_through_the_stop_and_past_it_do_not_end_the_command() {
    // The command goes on for a moment after `serve` returns (the lost-write report, the exit): a
    // signal in that moment ends it by its default action, after the stop was done, if `serve`
    // gave its signal mask back (0.2.2's second build: 40 of 40 runs sent SIGINT without pause;
    // 0.2.1, which never gave the mask back, ended with status 0). The command line's
    // `serve_to_exit` keeps the three blocked until the exit, so the pending ones die with it.
    // Sent here from the test's own thread, SIGINT, SIGTERM and SIGHUP in turn, until the child
    // has gone, and never after it was reaped: a pid is not signalled once it may have another
    // owner.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let mut served = Served::start(&s, &[]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sent = 0;
    let status = loop {
        served.signal([libc::SIGINT, libc::SIGTERM, libc::SIGHUP][sent % 3]);
        sent += 1;
        if let Some(status) = served.child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            panic!("serve did not exit: {}", served.stderr());
        }
    };
    assert_eq!(status.code(), Some(0), "{status}: {}", served.stderr()); // ended by a signal: None
    assert!(
        served.stderr().contains("stopped serving"),
        "{}",
        served.stderr()
    );
}

/// End the connection `conn` as a client that goes away does: shut down, then closed. A close
/// alone may not end it: a child that another test is starting holds a copy of every descriptor
/// until it execs, and the handler's answer is then written to the copy (0.2.3: 8 of 20 runs of
/// this binary failed so on a host at a load of about 200, none with the shutdown).
fn hang_up(conn: UnixStream) {
    conn.shutdown(std::net::Shutdown::Both).unwrap();
}

#[test]
fn a_pop_whose_client_went_away_before_its_answer_puts_its_row_back() {
    // The handler deletes the row before it answers: a client that hangs up meanwhile (killed, or
    // given up waiting) never gets the answer, the row's only copy, so the handler puts the row
    // back (0.2.1 lost it).
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let served = Served::start(&s, &[]);
    // The part's write lock, held here, stalls the pop's tombstone until the client is gone.
    let part = fs::OpenOptions::new().append(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&part).unwrap();
    let mut conn = connect(&s).unwrap();
    conn.write_all(b"pop\ta\n").unwrap();
    hang_up(conn); // whether the handler has read the pop yet or not: it reads it all the same
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !served.stderr().contains("could not be written") {
        assert!(Instant::now() < deadline, "{}", served.stderr());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        served.stderr().contains("it was put back"),
        "{}",
        served.stderr()
    );
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\nb\t2\na\na\t1\n");
    assert_eq!(ask(&s, "get\ta").lines, ["a\t1"]);
}

#[test]
fn a_pop_whose_client_went_away_after_its_key_was_written_prints_the_row_taken_even_with_q() {
    // The put-back keeps a row written for the key since, so nothing is put back: the handler
    // says so, and prints the row taken (in no file and in no log else), as an error, which `-q`
    // does not hide; it does not say that the row "was put back".
    let dir = tempfile::tempdir().unwrap();
    let big = "v".repeat(4 << 20); // more than a socket's buffer holds: the answer waits
    let s = store(dir.path(), &format!("a\t{big}\nb\t2\n"));
    let served = Served::start(&s, &["-q"]);
    let mut conn = connect(&s).unwrap();
    conn.write_all(b"pop\ta\n").unwrap();
    wait_for_the_tombstone_of_a(&s);
    assert_eq!(ask(&s, "--x-written\tset\ta\t9").status, 0);
    hang_up(conn);
    let taken = format!("the row taken was: a\t{big}"); // (a read can find it half written)
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut said = String::new();
    while !said.contains(&taken) {
        let brief = &said[..said.len().min(500)];
        assert!(Instant::now() < deadline, "{brief}");
        std::thread::sleep(Duration::from_millis(20));
        said = served.stderr();
    }
    let brief = &said[..said.len().min(500)];
    assert!(said.contains("its key reads a\t9"), "{brief}");
    assert!(!said.contains("it was put back"), "{brief}");
    let after = format!("a\t{big}\nb\t2\na\na\t9\n");
    assert!(fs::read_to_string(&s).unwrap() == after);
    assert_eq!(ask(&s, "get\ta").lines, ["a\t9"]);
}

#[test]
fn a_pop_that_finds_a_handler_stopping_never_takes_the_row_its_pop_took() {
    // While a stopping handler has a pop's tombstone still to write, a pop on the files would
    // read that row as live and take it too: a command in that window finds the handler gone
    // (a write exits 1) instead of finding its listener closed and using the files.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let mut served = Served::start(&s, &[]);
    let mut client = tsvz::handler::Client::connect(&s).unwrap();
    // The part's write lock, held here, stalls the handler's writes as a slow disk would.
    let part = fs::OpenOptions::new().append(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&part).unwrap();
    let popper = std::thread::spawn(move || client.popitem(false));
    wait_for_a_writer_on(&s); // the pop's tombstone is queued
    served.signal(libc::SIGTERM);
    wait_until_stopping(&served);
    let mut other = tsvz()
        .current_dir(dir.path())
        .args(["--format", "records", "popitem", "s.tsvz"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // On the files it would print the row, then wait for the lock to write its tombstone.
    let deadline = Instant::now() + Duration::from_secs(2);
    while other.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(held);
    let other = other.wait_with_output().unwrap();
    let popped = popper.join().unwrap();
    assert_eq!(served.wait(), 0, "{}", served.stderr());
    assert_eq!(text(&other.stdout), "", "{}", text(&other.stderr));
    assert_ne!(other.status.code(), Some(0), "{}", text(&other.stderr));
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    match popped {
        Ok(Some(row)) => {
            assert_eq!(row, ["a", "1"]);
            assert!(left.get("a").is_none(), "answered, and still in the files");
        }
        // Not read before the stop: not taken. Only where the wait above was a time (macOS, which
        // also drops a request queued on the connection at the stop).
        other => {
            #[cfg(target_os = "linux")]
            panic!("the pop was queued: {other:?}");
            #[cfg(not(target_os = "linux"))]
            assert!(
                left.get("a").is_some(),
                "deleted and never answered: {other:?}"
            );
        }
    }
}

#[test]
fn a_connection_a_stopping_handler_closes_sends_reads_to_the_files() {
    // A handler that stops closes the connections it will not serve, as TSVZ.py's does: a routed
    // read then runs on the files, at once; a `set` is made there once the handler is gone, so
    // that a write the handler still had queued (here `k`, 9) does not land on top of it (0.2.5
    // exited 1). A stand-in handler closes them here, so that the moment is not left to chance.
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "k\tv\n");
    let (code, direct, _) = cli(dir.path(), &["--x-direct", "get", "s.tsvz", "k"], b"");
    assert_eq!(code, 0);
    let (listener, held) = stand_in_handler(dir.path(), &s);
    let (part, at) = (s.clone(), pointer::path_of(&s));
    let handler = std::thread::spawn(move || {
        let _held = held;
        // The read's connection: closed once its request came, unanswered.
        let conn = accept_within_10s(&listener);
        let mut request = String::new();
        BufReader::new(&conn).read_line(&mut request).unwrap();
        drop(conn);
        // The write's: closed unread; and nobody listens any more, so that a
        // write made on the files too soon lands before the queue.
        drop(accept_within_10s(&listener));
        drop(listener);
        std::thread::sleep(Duration::from_millis(500)); // writing its queue
        let mut file = fs::OpenOptions::new().append(true).open(part).unwrap();
        file.write_all(b"k\t9\n").unwrap();
        fs::remove_file(at).unwrap();
    });
    let (code, out, err) = cli(dir.path(), &["get", "s.tsvz", "k"], b"");
    assert_eq!((code, out.as_str()), (0, direct.as_str()), "{err}");
    assert!(err.contains("using the files directly"), "{err}");
    // (more than a socket takes at once: the client is still sending as the stand-in drops the connection)
    let row = format!("k\t{}\n", "w".repeat(4 << 20));
    let out = run(dir.path(), &["set", "s.tsvz", "-"], row.as_bytes());
    handler.join().unwrap();
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("lost the handler"), "{said}");
    assert!(said.contains("using the files directly"), "{said}");
    let left = fs::read_to_string(&s).unwrap();
    assert!(left == format!("k\tv\nk\t9\n{row}"), "{} bytes", left.len());
}

#[test]
fn only_a_write_that_may_be_made_twice_is_made_on_the_files_when_its_handler_was_killed() {
    // The handler took each request and died: its pointer file stays and no process holds it, so
    // nobody waits. The records of `set -` and `delete -` were read from standard input already.
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let rows = "a \t1\na\t2\nb\t3\n";
    for (args, stdin, left) in [
        (&["set", "s.tsvz", "k", "v"][..], "", Some("k\tv\n")),
        (
            &["append", "s.tsvz", "-"],
            "k\tv\nm\tw\n",
            Some("k\tv\nm\tw\n"),
        ),
        (&["delete", "s.tsvz", "b"], "", Some("b\n")),
        (&["delete", "s.tsvz", "-"], "b\n", Some("b\n")),
        // Made twice, it would delete `a ` and then `a` (§20.2.7).
        (&["delete", "s.tsvz", "a "], "", None),
        (&["delete", "s.tsvz", "-"], "b\na \n", None),
        // Made twice, the marker would bind `k` too (§12.4.4).
        (&["set", "s.tsvz", "-"], "k\tv\n#_defaults_#\tx\ty\n", None),
        (&["pop", "s.tsvz", "b"], "", None),
        (&["popitem", "s.tsvz"], "", None),
        (&["setdefault", "s.tsvz", "k", "v"], "", None),
        (&["clear", "s.tsvz"], "", None),
        (&["scrub", "s.tsvz"], "", None),
    ] {
        let s = store(dir.path(), rows);
        let _ = fs::remove_file(pointer::path_of(&s));
        let _ = fs::remove_file(dir.path().join("sock"));
        let (listener, held) = stand_in_handler(dir.path(), &s);
        let handler = std::thread::spawn(move || {
            let conn = accept_within_10s(&listener);
            let mut request = String::new();
            BufReader::new(&conn).read_line(&mut request).unwrap();
            drop((listener, held)); // before the connection, as all go at once with a process
        });
        let started = Instant::now();
        let (code, _, said) = cli(dir.path(), args, stdin.as_bytes());
        handler.join().unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_secs(15), "{args:?}: {took:?}");
        assert_eq!(code, left.map_or(1, |_| 0), "{args:?}: {said}");
        assert_eq!(
            said.contains("may or may not have been applied"),
            left.is_none(),
            "{args:?}: {said}"
        );
        let now = fs::read_to_string(&s).unwrap();
        assert_eq!(now, format!("{rows}{}", left.unwrap_or("")), "{args:?}");
    }
}

/// A stand-in handler for `pop s.tsvz a` in a store of `a` and `b`: it deletes the row `a` (its
/// tombstone is appended to the part), answers with it, then runs `then` on the connection, the
/// part and its pointer file, and gives back what that returns. The command's standard output is
/// a socket nobody reads, so it cannot print the row.
fn pop_a_from_a_stand_in<T: Send + 'static>(
    dir: &Path,
    s: &Path,
    shut_before_answering: bool,
    then: impl FnOnce(UnixStream, &Path, &Path) -> T + Send + 'static,
) -> (Output, T) {
    use std::io::BufRead;
    let (listener, held) = stand_in_handler(dir, s);
    let (part, at) = (s.to_path_buf(), pointer::path_of(s));
    let handler = std::thread::spawn(move || {
        let _held = held;
        let conn = accept_within_10s(&listener);
        let mut request = String::new();
        BufReader::new(&conn).read_line(&mut request).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&part).unwrap();
        file.write_all(b"a\n").unwrap(); // the row's tombstone
        if shut_before_answering {
            // so that the put-back through it fails whatever the timing
            conn.shutdown(std::net::Shutdown::Read).unwrap();
        }
        (&conn).write_all(b"a\t1\n#0\n").unwrap();
        then(conn, &part, &at)
    });
    let out = unread_stdout(
        tsvz()
            .current_dir(dir)
            .args(["pop", "s.tsvz", "a"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped()),
    )
    .output()
    .unwrap();
    (out, handler.join().unwrap())
}

#[test]
fn a_row_taken_and_not_printed_is_put_back_on_the_files_when_the_handler_has_hung_up() {
    // `pop` took the row and cannot print it (a socket nobody reads), and the handler has hung up
    // since, so the row cannot be put back through it: once the handler's pointer file is gone
    // it is put back on the files, and the command exits 1, not ended by SIGPIPE.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let (out, ()) = pop_a_from_a_stand_in(dir.path(), &s, true, |_conn, _part, at| {
        fs::remove_file(at).unwrap();
    });
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("it was put back"),
        "{}",
        text(&out.stderr)
    );
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    assert_eq!(
        left.get("a").map(|r| r.to_vec()),
        Some(vec!["1".to_string()])
    );
    assert!(left.get("b").is_some());
}

#[test]
fn a_row_taken_and_not_printed_is_put_back_at_once_when_the_handler_died() {
    // The handler died after it answered (killed): its pointer file is left and still names it,
    // but no process holds its lock, so the row goes back on the files at once (0.2.1 waited 30 s
    // for the file to go, then printed the row on standard error).
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let started = Instant::now();
    let (out, ()) = pop_a_from_a_stand_in(dir.path(), &s, true, |_conn, _part, _at| {});
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("it was put back"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        pointer::path_of(&s).exists(),
        "left by the handler that died"
    );
    let left = tsvz::Store::open(&s, tsvz::Options::default()).unwrap();
    assert_eq!(
        left.get("a").map(|r| r.to_vec()),
        Some(vec!["1".to_string()])
    );
}

#[test]
fn a_row_taken_and_not_printed_is_put_back_on_the_files_only_once_a_stopping_handler_is_gone() {
    // A stopping handler answers the put-back that it is stopping, and goes on writing what it
    // queued: a write it acknowledged to another client (here `a`, 9) lands while the pop's
    // command waits. The put-back on the files comes after the handler's pointer file is
    // removed, finds the newer row and keeps it; sooner, it would have read the files before
    // that write and could write the older row over it.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let (out, untouched) = pop_a_from_a_stand_in(dir.path(), &s, false, |conn, part, at| {
        use std::io::BufRead;
        let mut request = String::new();
        BufReader::new(&conn).read_line(&mut request).unwrap();
        assert!(request.starts_with("setdefault\ta\t1"), "{request:?}");
        let said = format!("#1\t{}\n", tsvz::handler::protocol::STOPPING);
        (&conn).write_all(said.as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let untouched = fs::read_to_string(part).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(part).unwrap();
        file.write_all(b"a\t9\n").unwrap();
        fs::remove_file(at).unwrap();
        untouched
    });
    assert_eq!(untouched, "a\t1\nb\t2\na\n", "the files were left alone");
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("it was not put back as it was: its key reads a\t9 (written"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\nb\t2\na\na\t9\n");
}

#[test]
fn a_row_taken_and_not_printed_is_not_put_back_on_the_files_beside_a_handler_that_still_serves() {
    // The handler answered the put-back with a failure that is not a stop: it serves the store
    // still, so the files are left alone and the row is printed on standard error; the
    // diagnostics it gave with the answer are said too.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let (out, ()) = pop_a_from_a_stand_in(dir.path(), &s, false, |conn, _part, _at| {
        use std::io::BufRead;
        let mut request = String::new();
        BufReader::new(&conn).read_line(&mut request).unwrap();
        (&conn)
            .write_all(b"#!\twrites are failing (disk full)\n#1\tappend failed\n")
            .unwrap();
    });
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let said = text(&out.stderr);
    assert!(said.contains("writes are failing (disk full)"), "{said}");
    assert!(
        said.contains("nor put back")
            && said.contains("still serving the store")
            && said.contains("a\t1"),
        "{said}"
    );
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\nb\t2\na\n");
}

/// Build the C `source` of a shim for `LD_PRELOAD` in `dir`, with `cc`, which the crate's own C
/// dependencies need as well. (By name: the gcc of CentOS 7 takes C90 by default.)
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn shim(dir: &Path, source: &str) -> PathBuf {
    let (c, so) = (dir.join("shim.c"), dir.join("shim.so"));
    fs::write(&c, source).unwrap();
    let built = Command::new("cc")
        .args(["-std=gnu99", "-shared", "-fPIC", "-o"])
        .args([&so, &c])
        .arg("-ldl")
        .output()
        .expect("cc");
    assert!(built.status.success(), "{}", text(&built.stderr));
    so
}

/// A shim for `LD_PRELOAD`: every sync of a write fails.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const NO_SYNC: &str = "#include <errno.h>\nint fdatasync(int fd) { errno = EIO; return -1; }\n";

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_scrub_whose_rewrite_cannot_be_synced_fails_and_leaves_every_row() {
    // The disk fails at the first sync, when the first copy of the new content is behind the old one, or at a later one, when
    // the content goes over the old one: the file says every row either way.
    for good in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let source = format!(
            "#include <errno.h>\nint fsync(int fd) {{ static int n; if (n++ < {good}) return 0; errno = EIO; return -1; }}\n"
        );
        let so = shim(dir.path(), &source);
        let row = |i: usize, v: &str| format!("key{i}\t{}\n", v.repeat(9));
        let rows = |v: &str| (0..900).map(|i| row(i, v)).collect::<String>();
        let s = store(dir.path(), &(rows("old") + &rows("new")));
        let scrub = |command: &mut Command| {
            let out = command.current_dir(dir.path()).args(["scrub", "s.tsvz"]);
            out.output().unwrap()
        };
        let out = scrub(tsvz().env("LD_PRELOAD", &so));
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        if good == 0 {
            let left = fs::read_to_string(&s).unwrap();
            assert!(left == rows("old") + &rows("new"), "the copy is cut off");
        }
        let read = || {
            let out = tsvz().args(["read"]).arg(&s).output().unwrap();
            text(&out.stdout)
        };
        assert!(read() == rows("new"), "{good}");
        assert_eq!(scrub(&mut tsvz()).status.code(), Some(0));
        assert!(read() == rows("new"), "{good}");
        assert_eq!(
            fs::read_to_string(&s).unwrap(),
            "#_version_#\t1\n".to_string() + &rows("new")
        );
    }
}

/// A shim for `LD_PRELOAD`: of the writes and syncs of a rewrite the one numbered `SHIM_BAD` fails with `SHIM_ERRNO`, and with
/// `SHIM_MORE` each one behind it. The mounts are those of the list `SHIM_MOUNTS`, or none, and mergerfs says that it
/// keeps the file in `SHIM_BRANCH`. With `SHIM_PAGES` no block is free:
/// then nothing goes into the file behind so many pages, as on a full disk where a copy shares its blocks
/// (`cp` on XFS makes such ones). With `SHIM_ROW` another program appends that just before the place of the first copy, of which only a
/// piece goes in then; with `SHIM_LATE` it appends that as a write finds no block behind the pages. With `SHIM_ROOT` only the blocks are free that are kept back for root, which the command runs as where that is 1.
/// `SHIM_QUOTA` bytes may be added, which no figure says; as on NFS a refused write behind the store is in it by a part. What a file took is back once
/// it is cut to nothing. As the trial beside the store has its first bytes, `SHIM_THEN` is run; making it fails with `SHIM_SHUT`, and its new owner is
/// told by a file at `SHIM_OWNED`. The figure has `SHIM_FREE` bytes free. With `SHIM_BUSY` removing a file that is open ends the command (on NFS that is a rename), and with `SHIM_KEEPS`
/// the trial's file cannot be removed. The figure counts in blocks of `SHIM_BLOCK` bytes, or of one, says with `SHIM_SYNC` that the mount is `sync`, and each
/// `pwrite` adds a byte to the file `SHIM_COUNT`. With `SHIM_ANOTHERS` the store is another's: the trial's file has another user (0) or group (1) than the
/// store, and `SHIM_QUOTA` is the one of whoever runs the command, which the appends to the store do not count for. With `SHIM_ASYNC` the sync of the
/// trial's file says that the quota is used up (an asynchronous NFS mount tells it only there).
/// With `SHIM_PLANT` a link to that is put at the name of the trial's file as soon as a leftover is removed from there.
/// With `SHIM_REST` another program is at work on a row, whose rest that is: the write of a file's first byte waits for it.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const BAD_WRITE: &str = r#"#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/uio.h>
#include <unistd.h>
static long set(const char *name) { char *s = getenv(name); return s ? atol(s) : -1; }
static long took; // (of the quota)
static int over_quota(size_t n) { long most = set("SHIM_QUOTA"); if (most < 0 || took + (long)n <= most) { took += n; return 0; } errno = EDQUOT; return 1; }
static int bad(void) { static int n; long at = set("SHIM_BAD"); if (++n < at || at < 1 || (n > at && set("SHIM_MORE") < 0)) return 0; errno = set("SHIM_ERRNO"); return 1; }
// (the name that an open file has, of this process)
static const char *name_of(int fd) {
	static char at[64], to[4096];
	sprintf(at, "/proc/self/fd/%d", fd);
	ssize_t n = readlink(at, to, sizeof to - 1);
	to[n > 0 ? n : 0] = 0;
	return to;
}
static int is_trial(int fd) { return !!strstr(name_of(fd), "/.tsvz-room-"); }
ssize_t writev(int fd, const struct iovec *v, int c) {
	ssize_t (*real)(int, const struct iovec *, int) = dlsym(RTLD_NEXT, "writev");
	static int rows;
	char *row = getenv("SHIM_ROW"), p[64];
	if (row && rows++) { errno = set("SHIM_ERRNO") > 0 ? set("SHIM_ERRNO") : EIO; return -1; }
	if (row) {
		struct iovec some = {v[0].iov_base, 100};
		sprintf(p, "/proc/self/fd/%d", fd);
		int other = open(p, O_WRONLY | O_APPEND);
		if (write(other, row, strlen(row)) < 0) return -1;
		close(other);
		return real(fd, &some, 1);
	}
	size_t n = 0;
	for (int i = 0; i < c; i++) n += v[i].iov_len;
	if (set("SHIM_ANOTHERS") < 0 && over_quota(n)) { real(fd, v, 1); errno = EDQUOT; return -1; }
	return bad() ? -1 : real(fd, v, c);
}
ssize_t write(int fd, const void *b, size_t n) {
	ssize_t (*real)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
	char *then = getenv("SHIM_THEN");
	if (fd < 3) return real(fd, b, n);
	if (set("SHIM_PAGES") >= 0) { errno = ENOSPC; return -1; }
	if (over_quota(n)) return -1;
	ssize_t done = real(fd, b, n);
	if (then) {
		unsetenv("LD_PRELOAD");
		unsetenv("SHIM_THEN");
		if (system(then)) abort();
	}
	return done;
}
int ftruncate64(int fd, off64_t len) {
	int (*real)(int, off64_t) = dlsym(RTLD_NEXT, "ftruncate64");
	if (!len) took = 0;
	return real(fd, len);
}
int unlink(const char *p) {
	int (*real)(const char *) = dlsym(RTLD_NEXT, "unlink");
	if (set("SHIM_BUSY") > 0) for (int fd = 3; fd < 256; fd++) if (!strcmp(name_of(fd), p)) abort();
	if (set("SHIM_KEEPS") > 0 && strstr(p, "/.tsvz-room-")) { errno = EPERM; return -1; }
	int done = real(p);
	// (somebody puts a link at the name, between the removal of a leftover and the trial)
	char *plant = getenv("SHIM_PLANT");
	if (plant && strstr(p, "/.tsvz-room-")) { unsetenv("SHIM_PLANT"); if (symlink(plant, p)) abort(); }
	return done;
}
// (struct statx by its fields' places, so that an old libc's headers do: the user is s[5], the group s[6])
int statx(int dir, const char *p, int flags, unsigned mask, unsigned *s) {
	int (*real)(int, const char *, int, unsigned, unsigned *) = dlsym(RTLD_NEXT, "statx");
	if (!real) { errno = ENOSYS; return -1; }
	int answer = real(dir, p, flags, mask, s);
	long who = set("SHIM_ANOTHERS");
	if (!answer && who >= 0 && is_trial(dir)) s[5 + who]++;
	return answer;
}
// (glibc before 2.28 has no statx, and Rust asks fstat64 there, which is __fxstat64: of its struct the user is the 8th unsigned, the group the 9th)
int __fxstat64(int ver, int fd, unsigned *s) {
	int (*real)(int, int, unsigned *) = dlsym(RTLD_NEXT, "__fxstat64");
	int answer = real(ver, fd, s);
	long who = set("SHIM_ANOTHERS");
	if (!answer && who >= 0 && is_trial(fd)) s[7 + who]++;
	return answer;
}
int fchown(int fd, uid_t u, gid_t g) {
	int (*real)(int, uid_t, gid_t) = dlsym(RTLD_NEXT, "fchown");
	if (getenv("SHIM_OWNED")) close(creat(getenv("SHIM_OWNED"), 0600));
	return real(fd, u, g);
}
ssize_t pwrite64(int fd, const void *b, size_t n, off64_t at) {
	ssize_t (*real)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
	off64_t most = set("SHIM_PAGES") * 4096;
	char *rest = getenv("SHIM_REST"), at_it[64];
	if (n == 1 && !at && rest) { // (which waits for the other program)
		ssize_t (*put)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
		sprintf(at_it, "/proc/self/fd/%d", fd);
		int other = open(at_it, O_WRONLY | O_APPEND);
		if (put(other, rest, strlen(rest)) < 0) abort();
		close(other);
		unsetenv("SHIM_REST");
	}
	char *count = getenv("SHIM_COUNT");
	if (count) {
		ssize_t (*put)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
		int to = open(count, O_WRONLY | O_APPEND | O_CREAT, 0600);
		if (put(to, "w", 1) != 1) abort();
		close(to);
	}
	if (bad()) return -1;
	if (most >= 0 && at >= most) {
		char *row = getenv("SHIM_LATE"), p[64];
		if (row) {
			ssize_t (*put)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
			sprintf(p, "/proc/self/fd/%d", fd);
			int other = open(p, O_WRONLY | O_APPEND);
			if (put(other, row, strlen(row)) < 0) return -1;
			close(other);
			unsetenv("SHIM_LATE");
		}
		errno = ENOSPC;
		return -1;
	}
	return real(fd, b, most >= 0 && at + (off64_t)n > most ? most - at : n, at);
}
int fsync(int fd) {
	if (set("SHIM_ASYNC") > 0 && is_trial(fd)) { errno = EDQUOT; return -1; }
	return bad() ? -1 : 0;
}
ssize_t fgetxattr(int fd, const char *name, void *to, size_t size) {
	char *branch = getenv("SHIM_BRANCH");
	if (!branch || strcmp(name, "user.mergerfs.fullpath") || strlen(branch) > size) { errno = ENODATA; return -1; }
	memcpy(to, branch, strlen(branch));
	return strlen(branch);
}
int open64(const char *p, int flags, ...) {
	int (*real)(const char *, int, ...) = dlsym(RTLD_NEXT, "open64");
	char *mounts = getenv("SHIM_MOUNTS") ? getenv("SHIM_MOUNTS") : "/dev/null";
	va_list more;
	va_start(more, flags);
	int mode = va_arg(more, int);
	va_end(more);
	if (flags & O_EXCL && set("SHIM_SHUT") > 0) { errno = set("SHIM_SHUT"); return -1; }
	return real(strcmp(p, "/proc/self/mountinfo") ? p : mounts, flags, mode);
}
uid_t geteuid(void) { uid_t (*real)(void) = dlsym(RTLD_NEXT, "geteuid"); return set("SHIM_ROOT") < 0 ? real() : !set("SHIM_ROOT"); }
int fstatfs(int fd, struct statfs *s) {
	int (*real)(int, struct statfs *) = dlsym(RTLD_NEXT, "fstatfs");
	int answer = real(fd, s);
	if (set("SHIM_INODES") >= 0) s->f_files = set("SHIM_INODES");
	return answer;
}
int fstatvfs(int fd, struct statvfs *s) {
	memset(s, 0, sizeof *s);
	if (set("SHIM_SYNC") > 0) s->f_flag = ST_SYNCHRONOUS;
	s->f_blocks = 1;
	s->f_frsize = set("SHIM_BLOCK") > 0 ? set("SHIM_BLOCK") : 1;
	s->f_bavail = set("SHIM_FREE") >= 0 ? set("SHIM_FREE") : set("SHIM_PAGES") >= 0 || set("SHIM_ROOT") >= 0 ? 0 : 1 << 30;
	s->f_bfree = set("SHIM_ROOT") >= 0 ? 1 << 30 : s->f_bavail;
	return 0;
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_rewrite_whose_write_fails_leaves_the_file_as_it_was() {
    // Whichever write or sync fails, and for whatever reason: 0.2.14 put the old bytes back too. (One that is there and is only not yet
    // cut, or not synced after that, fails as well.) A failed `popitem` names the job only where that is out of the file.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows = |v: &str| {
        (0..400)
            .map(|i| format!("key{i}\t{v}{i}\n"))
            .collect::<String>()
    };
    let twice = "#h\n".to_string() + &rows("old") + &rows("new");
    let jobs: String = (0..1500).map(|i| format!("job{i}\n")).collect();
    for (name, begun, command) in [
        ("s.tsvz", twice.clone(), &["scrub"][..]),
        (
            "s.tsvz",
            twice[3..].to_string() + "#_defaults_#\tD\n",
            &["clear"],
        ),
        ("s.tsvz", rows("v"), &["scrub"]), // (longer afterwards)
        ("s.tsvz", "a\t1\na\t2\n".into(), &["scrub"]),
        ("jobs.tsv", jobs.clone(), &["popitem", "first"]),
        ("jobs.tsv", jobs[..70].into(), &["popitem", "first"]),
    ] {
        let run = |bad: usize, errno: i32| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(name);
            fs::write(&file, &begun).unwrap();
            let mut command_ = tsvz();
            command_.current_dir(dir.path()).arg(command[0]).arg(name);
            command_.args(&command[1..]).env("LD_PRELOAD", &so);
            let (bad, errno) = (bad.to_string(), errno.to_string());
            let out = command_
                .env("SHIM_BAD", bad)
                .env("SHIM_ERRNO", errno)
                .output();
            let out = out.unwrap();
            let left = fs::read_to_string(&file).unwrap();
            (out.status.code(), left, text(&out.stderr))
        };
        let (code, done, _) = run(0, 0);
        assert!(code == Some(0) && done != begun);
        let (mut failed, mut undone) = (0, 0);
        for errno in [libc::EIO, libc::ENOSPC, libc::EDQUOT] {
            for bad in 1..40 {
                let (code, left, said) = run(bad, errno);
                let what = format!("{name} {command:?} {bad} {errno} {code:?} {said}");
                assert!(left == begun || left == done, "{what}");
                assert!(code == Some(1) || code == Some(0) && left == done, "{what}");
                let named = said.contains("(job0 was not given, but can be out of the file)");
                let out = code == Some(1) && left == done && command[0] == "popitem";
                assert_eq!(named, out, "{what}");
                failed += usize::from(code == Some(1));
                undone += usize::from(left == begun);
                // Without room, or past a quota, which the first write alone tells, it goes over the old content at once.
                if bad == 1 && errno != libc::EIO && begun.len() > 4096 {
                    assert_eq!(code, Some(0), "{what}");
                }
            }
        }
        // (of those that were not undone each is the one sync after the cut)
        assert!(undone > 2, "{command:?}");
        assert_eq!(failed, undone + 3, "{command:?}");
    }
    // Where the disk takes nothing any more, the error says what that can have come to: without room for a copy, with one behind the old
    // content, and where what changes is in one page.
    let scrub = |begun: &str, vars: &[(&str, String)]| {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), begun);
        let mut scrub = tsvz();
        scrub.current_dir(dir.path()).args(["scrub", "s.tsvz"]);
        scrub.env("LD_PRELOAD", &so).envs(vars.iter().cloned());
        let out = scrub.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        (fs::read_to_string(s).unwrap(), text(&out.stderr))
    };
    let small = "#_version_#\t1\na\t1\na\t2\n";
    for (begun, bad, errno, damaged) in [
        (&twice[..], 1, libc::ENOSPC, true),
        (&twice, 1, libc::EIO, false),
        (&twice, 8, libc::EIO, true),
        (small, 1, libc::EIO, true),
    ] {
        let vars = [("SHIM_BAD", bad), ("SHIM_ERRNO", errno), ("SHIM_MORE", 1)];
        let (_, said) = scrub(begun, &vars.map(|(name, n)| (name, n.to_string())));
        let what = format!("{bad} {errno}: {said}");
        assert_eq!(said.contains("the part can be damaged"), damaged, "{what}");
    }
    // A row that is being written is blanked for the first copy: where that fails, it is written back, for its program to go on with it. (The first call is the byte
    // that waits for an append at work, whose failure is passed over.)
    let half = twice.clone() + "half\tva";
    for bad in 2..=8 {
        let vars = [("SHIM_BAD", bad), ("SHIM_ERRNO", libc::EIO)];
        let (left, said) = scrub(&half, &vars.map(|(name, n)| (name, n.to_string())));
        assert!(left == half, "{bad}: {said}");
    }
    // A row that comes just before the copy's place stays, and of that place no piece: what is appended next would go on its line.
    let (left, said) = scrub(&twice, &[("SHIM_ROW", "w\t1\n".into())]);
    assert!(left == twice.clone() + "w\t1\n", "{said}");
    // One that needs a page more than the file has is refused where there is none, the store as it was.
    let long = format!("k\t{}\n{}", "v".repeat(4080), "\n".repeat(7));
    let (left, said) = scrub(&long, &[("SHIM_PAGES", "1".into())]);
    assert!(left == long && !said.contains("damaged"), "{said}");
    // Rows that came before the copy found no room are in what goes over at once, and count as standing there. (This one is longer than
    // what is left of the file's last page.)
    let dir = tempfile::tempdir().unwrap();
    let s = store(
        dir.path(),
        &format!("#_version_#\t1\nkey0\tx\n{}", rows("v")),
    );
    let row = format!("w\t{}\n", "y".repeat(4000));
    let mut scrub = tsvz();
    scrub.current_dir(dir.path()).args(["scrub", "s.tsvz"]);
    scrub.env("LD_PRELOAD", &so).env("SHIM_ROW", &row);
    let out = scrub
        .env("SHIM_ERRNO", libc::ENOSPC.to_string())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(
        fs::read_to_string(s).unwrap(),
        format!("#_version_#\t1\n{}{row}", rows("v"))
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_row_that_another_program_is_at_work_on_is_no_line_that_nobody_finished() {
    // The file ends within it, at the end of a page, for as long as the disk holds the append up: a `scrub` dropped that piece, and the rest
    // became a line of its own.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..400).map(|i| format!("key{i}\tv{i}\n")).collect();
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), &(rows.clone() + "w\tha"));
    let mut scrub = tsvz();
    scrub.arg("scrub").arg(&s).env("LD_PRELOAD", &so);
    let out = scrub.env("SHIM_REST", "lf\n").output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let left = fs::read_to_string(&s).unwrap();
    assert!(left == format!("#_version_#\t1\n{rows}w\thalf\n"), "{left}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn room_for_the_content_is_asked_a_second_time_on_btrfs_and_zfs_and_for_a_job_list_on_a_share() {
    // The new content goes over the old one there, which takes new room: with room for the copy alone a rewrite began, then failed, and a
    // `pop` could be out of the file though the command failed. A share's server can do so too, but a client cannot tell which one does: there,
    // a `pop` or a `delete` from a job list (a file of one column) asks twice as well, as its half-written line is a job that a later `pop` hands
    // out. Every other rewrite on a share, and all of them on bcachefs and on ext4, ask for the copy's room.
    use std::os::unix::process::CommandExt;
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let branch = Path::new("/proc/version"); // (on another mount than the store)
    // `args` on `files` on a mount of the type `kind`, for mergerfs with the file on one of the type `under`, and for an overlay with that one's
    // count of inodes, with the environment and `ulimit -f` in bytes that are given: whether it goes through, and the first file then.
    let run = |args: &[&str],
               files: &[(&str, &str)],
               (kind, under): (&str, &str),
               var: (&str, usize),
               limit: u64| {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            fs::write(dir.path().join(name), text).unwrap();
        }
        let file = dir.path().join(files[0].0);
        let mounts = tools.path().join("mounts");
        fs::write(&mounts, mounted(&file, kind) + &mounted(branch, under)).unwrap();
        let mut run = tsvz();
        run.current_dir(dir.path()).args(args);
        run.env("LD_PRELOAD", &so).env("SHIM_MOUNTS", &mounts);
        run.env("SHIM_INODES", if under == "btrfs" { "0" } else { "1000" });
        if !under.is_empty() {
            run.env("SHIM_BRANCH", branch);
        }
        run.env(var.0, var.1.to_string());
        let most = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        // SAFETY: setrlimit may be called between fork and exec.
        unsafe {
            run.pre_exec(move || {
                libc::setrlimit(libc::RLIMIT_FSIZE, &most);
                Ok(())
            })
        };
        let out = run.output().unwrap();
        let what = format!(
            "{args:?} {kind} {under} {var:?} {limit}: {}",
            text(&out.stderr)
        );
        assert!(!what.contains("can be out of"), "{what}");
        let left = fs::read_to_string(&file).unwrap();
        assert!(out.status.success() || left == files[0].1, "{what}");
        // (a job that was not taken out is not handed out, and the message says why, how much room it takes, and where the job is)
        let why = ["No space left on device", "Disk quota exceeded"];
        let refused = why.iter().any(|why| what.contains(why));
        assert_eq!(refused, what.contains(" kB of free room"), "{what}");
        let kept = " was not given, and is in the file)";
        assert!(
            !refused || !args[0].starts_with("pop") || what.contains(kept),
            "{what}"
        );
        assert!(
            out.status.success()
                || limit < libc::RLIM_INFINITY
                || out.status.code() == Some(1)
                    && out.stdout.is_empty()
                    && why.iter().any(|why| what.contains(why)),
            "{what}"
        );
        (out.status.success(), left)
    };
    let free = libc::RLIM_INFINITY;
    let ext4 = ("ext4", "");
    let twice_on = [
        ("btrfs", ""),
        ("zfs", ""),
        ("overlay", "btrfs"),
        ("fuse.fuse-overlayfs", "btrfs"),
        ("fuse.mergerfs", "btrfs"),
    ];
    let once_on = "nfs nfs4 cifs smb3 lustre gpfs beegfs ceph afs 9p pvfs2 wekafs panfs virtiofs fuse.sshfs fuse.glusterfs fuse.ceph-fuse bcachefs";
    let mut once_on: Vec<_> = once_on.split(' ').map(|kind| (kind, "")).collect();
    once_on.push(("fuse.mergerfs", "nfs4"));
    let rows: String = (0..9000).map(|i| format!("k{}\t{i}\n", i % 6000)).collect();
    let jobs: String = (0..9000).map(|i| format!("job{i}\n")).collect();
    // (jobs twice over at the front, which a scrub drops: all that is behind them goes over the old content)
    let doubled = "job5\njob0\n".to_string() + &jobs;
    for (args, file, takes_jobs) in [
        (&["scrub", "s.tsvz"][..], ("s.tsvz", &*rows), false),
        (&["scrub", "jobs.tsv"], ("jobs.tsv", &*doubled), false),
        (
            &["popitem", "jobs.tsv", "first"],
            ("jobs.tsv", &*jobs),
            true,
        ),
        (&["pop", "jobs.tsv", "job0"], ("jobs.tsv", &*jobs), true),
        (&["delete", "jobs.tsv", "job0"], ("jobs.tsv", &*jobs), true),
    ] {
        let (done, left) = run(args, &[file], ext4, ("SHIM_QUOTA", usize::MAX / 2), free);
        assert!(done && left != file.1, "{args:?}");
        // Room for the content once, and not twice: by the figure, or by a quota that no figure shows.
        let (once, twice) = (left.len() * 3 / 2 + 16_384, left.len() * 2 + 40_960);
        for var in ["SHIM_QUOTA", "SHIM_FREE"] {
            assert!(run(args, &[file], ext4, (var, once), free).0, "{var}");
            for &on in &twice_on {
                assert!(!run(args, &[file], on, (var, once), free).0, "{var} {on:?}");
                assert!(run(args, &[file], on, (var, twice), free).0, "{var} {on:?}");
            }
            for &on in &once_on {
                // (bcachefs is no share)
                let asks_twice = takes_jobs && on.0 != "bcachefs";
                let done = run(args, &[file], on, (var, once), free).0;
                assert_eq!(done, !asks_twice, "{var} {on:?} {args:?}");
                let done = run(args, &[file], on, (var, twice), free).0;
                assert!(done, "{var} {on:?} {args:?}");
                // (the copy's room is asked all the same)
                let less = (var, left.len() / 2);
                assert!(!run(args, &[file], on, less, free).0, "{var} {on:?}");
            }
        }
    }
    // In a store a delete appends a line: a share's room for one text is as good as any.
    let store_delete = &["delete", "s.tsvz", "k5"];
    let once = ("SHIM_QUOTA", rows.len() * 3 / 2 + 16_384);
    let files = [("s.tsvz", &*rows)];
    assert!(run(store_delete, &files, ("nfs4", ""), once, free).0);
    // What goes over the old content is what is behind the lines that are there already: for a job in the middle of the list, half of it.
    for var in ["SHIM_QUOTA", "SHIM_FREE"] {
        let middle = &["delete", "jobs.tsv", "job4500"];
        let room = (var, jobs.len() + 40_960);
        for on in [("btrfs", ""), ("nfs4", "")] {
            let done = run(middle, &[("jobs.tsv", &*jobs)], on, room, free).0;
            assert!(done, "{var} {on:?}");
        }
    }
    // Under `ulimit -f` the trial's file is no longer than a file may be: the store needs none as long as the copy and the content
    // together. Of several parts the one that the others are compacted into grows by all of them.
    let all: String = (0..3000).map(|i| format!("k{i}\t{i}\n")).collect();
    let files = [("s.tsvz", &*all), ("s.tsvz.1", "z\t1\n"), ("s.tsvz.2", "")];
    let mut done = 0;
    for limit in (8..48).map(|pages| pages * 4096) {
        let goes = |kind| {
            let args = &["scrub", "s.tsvz"];
            let var = ("SHIM_QUOTA", usize::MAX / 2);
            run(args, &files, (kind, ""), var, limit).0
        };
        assert_eq!(goes("btrfs"), goes("ext4"), "{limit}");
        done += usize::from(goes("ext4"));
    }
    assert!((1..40).contains(&done), "{done}");
    // Where the copy's room is enough, the figure asks for no more than on ext4. Of several parts none is written over without its copy,
    // so the exit code shows that.
    let least = |kind: &str| {
        let goes = |room: &usize| {
            let args = &["scrub", "s.tsvz"];
            run(args, &files, (kind, ""), ("SHIM_FREE", *room), free).0
        };
        (8..48).map(|pages| pages * 4096).find(goes)
    };
    let (ext4, nfs4, btrfs) = (least("ext4"), least("nfs4"), least("btrfs"));
    assert!(
        ext4.is_some() && ext4 == nfs4 && ext4 < btrfs,
        "{ext4:?} {nfs4:?} {btrfs:?}"
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_rewrite_on_a_share_writes_in_the_pieces_that_the_mount_writes_with_one_call() {
    // A mount that is mounted `sync` waits for the server at each call: page by page a rewrite of 1 MB held the lock 3 to 7 s. Only there: a kill within
    // a piece of several pages leaves a line made of two, in a job list a job that nobody queued.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    // (rows of more than a page: a piece that ends within one is marked)
    let rows: String = (0..100)
        .map(|i| format!("k{i}\t{}\n", "v".repeat(10_000)))
        .collect();
    let calls = |kind: &str, sync: &str| {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), &rows);
        let (mounts, count) = (dir.path().join("mounts"), dir.path().join("calls"));
        fs::write(&mounts, mounted(&s, kind)).unwrap();
        let mut scrub = tsvz();
        scrub.current_dir(dir.path()).args(["scrub", "s.tsvz"]);
        scrub.env("LD_PRELOAD", &so).env("SHIM_MOUNTS", &mounts);
        scrub.env("SHIM_BLOCK", "65536").env("SHIM_COUNT", &count);
        scrub.env("SHIM_SYNC", sync);
        let out = scrub.output().unwrap();
        assert!(out.status.success(), "{kind}: {}", text(&out.stderr));
        let left = fs::read_to_string(&s).unwrap();
        assert_eq!(left, format!("#_version_#\t1\n{rows}"), "{kind}");
        fs::metadata(&count).unwrap().len()
    };
    let (ext4, sync, not) = (calls("ext4", "1"), calls("nfs4", "1"), calls("nfs4", "0"));
    assert!(ext4 > 500 && sync < 80 && not > 500, "{ext4} {sync} {not}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn root_scrubs_several_parts_with_the_blocks_that_are_kept_back_for_it() {
    // ext4 keeps one block in twenty back: `df` says 100%, and the nightly scrub by root that makes room again went through in 0.2.14.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..3000).map(|i| format!("k{}\t{i}\n", i % 1000)).collect();
    for (root, code) in [("1", 0), ("0", 1)] {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [("s.tsvz", "a\t1\n"), ("s.tsvz.1", &rows), ("s.tsvz.2", "")] {
            fs::write(dir.path().join(name), text).unwrap();
        }
        let mut scrub = tsvz();
        scrub.current_dir(dir.path()).args(["scrub", "s.tsvz"]);
        let out = scrub.env("LD_PRELOAD", &so).env("SHIM_ROOT", root).output();
        let out = out.unwrap();
        assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
        let left = fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap();
        assert_eq!(left == rows, code == 1);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn without_room_nothing_is_written_over_where_the_old_bytes_may_not_go_back() {
    // btrfs writes elsewhere than over a block, and so can the server of a network share: on a nearly full disk that stopped half way,
    // the old content did not go back, and half of the rows were lost. Under a limit on the file's size alone there is room.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..3000).map(|i| format!("k{}\t{i}\n", i % 1000)).collect();
    let jobs: String = (0..1500).map(|i| format!("job{i}\n")).collect();
    let branch = Path::new("/proc/version"); // (on another mount than the store)
    // `args` on `begun` on a mount of the type `kind`, full or not, for mergerfs with the file on one of the type `under`, if it says so, and for
    // an overlay with that one's count of inodes. Whether it goes through.
    let run = |sh: &str, args: &[&str], begun: &str, (kind, under): (&str, &str), full: bool| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(args[1]);
        fs::write(&file, begun).unwrap();
        let mounts = tools.path().join("mounts");
        let lines = mounted(&file, kind) + &mounted(branch, under);
        fs::write(&mounts, lines).unwrap();
        let mut run = Command::new("sh");
        run.current_dir(dir.path()).args(["-c", sh, "sh"]);
        run.arg(env!("CARGO_BIN_EXE_tsvz")).args(args);
        run.env("LD_PRELOAD", &so).env("SHIM_MOUNTS", &mounts);
        run.env("SHIM_INODES", if under == "btrfs" { "0" } else { "1000" });
        if !under.is_empty() {
            run.env("SHIM_BRANCH", branch);
        }
        if full {
            run.env("SHIM_PAGES", "9999");
        }
        let out = run.output().unwrap();
        let what = format!("{args:?} {kind} {under} {full} {sh}: {}", text(&out.stderr));
        assert!(!what.contains("can be out of"), "{what}");
        let same = fs::read_to_string(&file).unwrap() == *begun;
        assert_eq!(out.status.code(), Some(i32::from(same)), "{what}");
        !same
    };
    let (btrfs, ext4) = (("btrfs", ""), ("ext4", ""));
    let (plain, scrub) = ("exec \"$@\"", &["scrub", "s.tsvz"]);
    // (some shells count blocks of 512 bytes: 20 or 40 KiB, for a content of 10 behind an old one of 32)
    let limit = "ulimit -f 40; exec \"$@\"";
    assert!(!run(limit, scrub, &rows, btrfs, true));
    assert!(run(limit, scrub, &rows, btrfs, false));
    let pop = &["popitem", "jobs.tsv", "first"];
    assert!(!run(plain, pop, &jobs, btrfs, true));
    assert!(run(plain, pop, &jobs, ext4, true));
    let anew = "btrfs zfs bcachefs nfs nfs4 cifs smb3 lustre gpfs beegfs ceph afs 9p pvfs2 wekafs panfs virtiofs fuse.sshfs fuse.glusterfs fuse.ceph-fuse";
    for kind in anew.split(' ') {
        assert!(!run(plain, scrub, &rows, (kind, ""), true), "{kind}");
    }
    for kind in ["ext4", "xfs", "tmpfs", "overlay", "fuse.other", "other"] {
        assert!(run(plain, scrub, &rows, (kind, ""), true), "{kind}");
    }
    // (an overlay gives the figures of what it lies on, not its type; btrfs counts no inodes)
    for kind in ["overlay", "fuse.fuse-overlayfs"] {
        assert!(run(plain, scrub, &rows, (kind, "ext4"), true), "{kind}");
        assert!(!run(plain, scrub, &rows, (kind, "btrfs"), true), "{kind}");
    }
    // (mergerfs says where it keeps the file; one that does not is written over)
    for (under, over) in [("", true), ("xfs", true), ("btrfs", false)] {
        let done = run(plain, scrub, &rows, ("fuse.mergerfs", under), true);
        assert_eq!(done, over, "{under}");
    }
}

/// The line of `/proc/self/mountinfo` for the mount that `file` is on, as one of the type `kind`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn mounted(file: &Path, kind: &str) -> String {
    use std::os::fd::AsRawFd;
    let file = fs::File::open(file).unwrap();
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).unwrap();
    let number = info.lines().find_map(|line| line.strip_prefix("mnt_id:"));
    let number = number.unwrap().trim();
    format!("{number} 1 0:5 / /m rw master:1 - {kind} a rw\n")
}

/// The names in `dir`, in their order.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn names_in(dir: &Path) -> Vec<String> {
    let names = fs::read_dir(dir).unwrap();
    let mut names: Vec<String> = names
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_rewrite_on_a_share_is_refused_before_it_touches_a_file_that_may_not_grow() {
    // A share's figure for its free room says nothing of a user's quota: the rewrite began, and left the file longer by what the server took of a
    // refused write.
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::ExitStatusExt;
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..3000).map(|i| format!("k{}\t{i}\n", i % 1000)).collect();
    let values: String = (0..900).map(|i| format!("k{i}\tv\n")).collect();
    let jobs: String = (0..1500).map(|i| format!("job{i}\n")).collect();
    let long = "a\t".to_string() + &"v".repeat(30_000) + "\n";
    let gz = {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        std::io::Write::write_all(&mut gz, rows.as_bytes()).unwrap();
        gz.finish().unwrap()
    };
    let scrub = &["scrub", "s.tsvz"][..];
    let pop = &["popitem", "jobs.tsv", "first"][..];
    for (args, files, target) in [
        (scrub, vec![("s.tsvz", rows.clone().into_bytes())], 0),
        // (its last line has no end: that is mended before the copy is made)
        (scrub, vec![("s.tsvz", (rows.clone() + "k1\t2").into())], 0),
        // (longer afterwards, by the line of the version)
        (scrub, vec![("s.tsvz", values.into())], 0),
        (&["scrub", "s.tsvz.gz"], vec![("s.tsvz.gz", gz)], 0),
        (pop, vec![("jobs.tsv", jobs.clone().into())], 0),
        (pop, vec![("jobs.tsv", jobs.trim_end().into())], 0),
        // (of several parts the one that the others are compacted into grows)
        (
            scrub,
            vec![
                ("s.tsvz", long.into()),
                ("s.tsvz.1", rows.into()),
                ("s.tsvz.2", "z\t1\n".into()),
            ],
            1,
        ),
    ] {
        // How the command ends; whether the file is another one then.
        let run = |vars: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            for (name, bytes) in &files {
                fs::write(dir.path().join(name), bytes).unwrap();
            }
            let file = dir.path().join(files[target].0);
            let mounts = tools.path().join("mounts");
            fs::write(&mounts, mounted(&file, "nfs4")).unwrap();
            let begun = fs::metadata(&file).unwrap();
            let mut run = tsvz();
            run.current_dir(dir.path()).args(args);
            run.env("LD_PRELOAD", &so).env("SHIM_MOUNTS", &mounts);
            let out = run.envs(vars.iter().copied()).output().unwrap();
            let what = format!("{args:?} {vars:?} {:?} {}", out.status, text(&out.stderr));
            let (now, mut left) = (fs::metadata(&file).unwrap(), names_in(dir.path()));
            // (a kill leaves the trial's file, under the store's own name for it, and that alone)
            if out.status.signal().is_some() {
                assert_eq!(
                    left.remove(0),
                    format!(".tsvz-room-{}", begun.ino()),
                    "{what}"
                );
            }
            assert!(
                left.iter().eq(files.iter().map(|(name, _)| name)),
                "{what}: {left:?}"
            );
            let time = |m: &fs::Metadata| (m.mtime(), m.mtime_nsec());
            let same = fs::read(&file).unwrap() == files[target].1 && time(&begun) == time(&now);
            assert_eq!(out.status.success(), !same, "{what}");
            (what, same, out.status)
        };
        assert!(!run(&[]).1);
        // Whatever the quota has room for: as it was, or done.
        let mut refused = 0;
        for quota in (0..120_000).step_by(1500) {
            let (what, same, _) = run(&[("SHIM_QUOTA", &quota.to_string())]);
            assert!(!same || what.contains("Disk quota exceeded"), "{what}");
            refused += usize::from(same);
        }
        assert!((10..78).contains(&refused), "{args:?}: {refused}");
        // An asynchronous mount tells it at the sync.
        let (what, same, _) = run(&[("SHIM_ASYNC", "1")]);
        assert!(same && what.contains("Disk quota exceeded"), "{what}");
        // In a folder that takes no file, and where the trial's file cannot be made for another reason (a quota of files, a union below
        // its `minfreespace`: the rewrite has room), the figure decides.
        for why in [libc::EACCES, libc::EDQUOT, libc::ENOSPC] {
            let why = why.to_string();
            let shut = ("SHIM_SHUT", &*why);
            assert!(!run(&[shut]).1);
            assert!(run(&[shut, ("SHIM_ROOT", "0")]).1);
        }
        // The figure is asked first: where that has no room, nothing is tried. (`run` sees a file that the trial's first bytes made.)
        assert!(run(&[("SHIM_ROOT", "0"), ("SHIM_THEN", "touch tried")]).1);
        // A store of another's, to whose user or group the trial's file cannot be given: what the caller's quota has room for says nothing
        // of the owner's.
        for who in ["0", "1"] {
            assert!(!run(&[("SHIM_ANOTHERS", who), ("SHIM_QUOTA", "0")]).1);
        }
        // Nothing is removed while it is open.
        assert!(!run(&[("SHIM_BUSY", "1")]).1);
        // A kill as the trial is written.
        let (what, same, status) = run(&[("SHIM_THEN", "kill -9 $PPID")]);
        assert!(same && status.signal() == Some(libc::SIGKILL), "{what}");
    }
}

/// A shim for `LD_PRELOAD`: the file `HOST_FILE` is on an NFS mount. The process goes by the length that it last saw of it, for its appends too, until it
/// takes a lock on it or asks for its end past the pages (`O_DIRECT`), as it reads it then, and a cut to that length does nothing. Another host appends what the file `HOST_ROW` holds, which is gone then, just before the
/// call for it that has the number `HOST_AT` from the read under the lock on; it makes `HOST_SAID` where that is a cut. The mounts are those of the list `HOST_MOUNTS`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const ANOTHER_HOST: &str = r#"#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/vfs.h>
#include <unistd.h>
static long seen = -1, calls, locked; // (1: read once more next)
static char past[1024]; // (the descriptors with O_DIRECT: kept here alone, as a local disk takes no read with it that does not begin and end where a block does)
static off64_t seek(int fd, off64_t at, int whence) { return syscall(SYS_lseek, fd, at, whence); }
static long asked(int fd) {
	if (seen < 0) { off64_t at = seek(fd, 0, SEEK_CUR); seen = seek(fd, 0, SEEK_END); seek(fd, at, SEEK_SET); }
	return seen;
}
static int named(int fd, char *to) {
	char at[64];
	sprintf(at, "/proc/self/fd/%d", fd);
	ssize_t n = readlink(at, to, 4095);
	to[n > 0 ? n : 0] = 0;
	return fd > 2 && !strcmp(to, getenv("HOST_FILE"));
}
static int is_it(int fd, int cuts) {
	char to[4096], row[4096];
	ssize_t n;
	if (!named(fd, to)) return 0;
	if (locked < 2 || ++calls != atol(getenv("HOST_AT"))) return 1;
	int from = syscall(SYS_openat, AT_FDCWD, getenv("HOST_ROW"), O_RDONLY, 0), other = syscall(SYS_openat, AT_FDCWD, to, O_WRONLY | O_APPEND, 0);
	n = syscall(SYS_read, from, row, sizeof row);
	if (n < 1 || syscall(SYS_write, other, row, n) != n || unlink(getenv("HOST_ROW"))) abort();
	close(from);
	close(other);
	if (cuts) close(syscall(SYS_openat, AT_FDCWD, getenv("HOST_SAID"), O_WRONLY | O_CREAT, 0600));
	return 1;
}
int fcntl(int fd, int cmd, ...) {
	va_list more;
	va_start(more, cmd);
	void *with = va_arg(more, void *);
	va_end(more);
	char to[4096];
	if (cmd == F_SETFL && named(fd, to)) { past[fd] = !!((long)with & O_DIRECT); with = (void *)((long)with & ~O_DIRECT); }
	if (cmd == F_GETFL) return syscall(SYS_fcntl, fd, cmd) | (fd > 2 && past[fd] ? O_DIRECT : 0);
	int lock = (cmd == 37 || cmd == 38) && is_it(fd, 0); // (F_OFD_SETLK, F_OFD_SETLKW)
	int answer = syscall(SYS_fcntl, fd, cmd, with);
	if (lock) { seen = -1; locked += !locked; }
	return answer;
}
int fstatfs64(int fd, struct statfs64 *s) {
	char to[4096];
	int answer = syscall(SYS_fstatfs, fd, s);
	if (!answer && named(fd, to)) s->f_type = 0x6969;
	return answer;
}
int fstatfs(int fd, struct statfs *s) { return fstatfs64(fd, (struct statfs64 *)s); }
off64_t lseek64(int fd, off64_t at, int whence) {
	if (whence != SEEK_END || !is_it(fd, 0)) return seek(fd, at, whence);
	if (past[fd]) seen = -1;
	return seek(fd, asked(fd) + at, SEEK_SET);
}
// (struct statx by its fields' places: the size is in the bytes from 40 on)
int statx(int dir, const char *p, int flags, unsigned mask, char *s) {
	int (*real)(int, const char *, int, unsigned, char *) = dlsym(RTLD_NEXT, "statx");
	if (!real) { errno = ENOSYS; return -1; }
	int answer = real(dir, p, flags, mask, s);
	if (!answer && p && !*p && is_it(dir, 0)) { long long size = asked(dir); memcpy(s + 40, &size, 8); }
	return answer;
}
// (glibc before 2.28 has no statx, and Rust asks fstat64 there, which is __fxstat64: the size is in its bytes from 48 on)
int __fxstat64(int ver, int fd, char *s) {
	int (*real)(int, int, char *) = dlsym(RTLD_NEXT, "__fxstat64");
	int answer = real(ver, fd, s);
	if (!answer && is_it(fd, 0)) { long long size = asked(fd); memcpy(s + 48, &size, 8); }
	return answer;
}
static size_t upto(int fd, size_t n, off64_t at) { return past[fd] ? n : at >= asked(fd) ? 0 : at + (off64_t)n > asked(fd) ? (size_t)(asked(fd) - at) : n; }
ssize_t read(int fd, void *b, size_t n) {
	if (is_it(fd, 0)) { n = upto(fd, n, seek(fd, 0, SEEK_CUR)); locked += locked == 1; }
	return syscall(SYS_read, fd, b, n);
}
ssize_t pread64(int fd, void *b, size_t n, off64_t at) {
	if (is_it(fd, 0)) n = upto(fd, n, at);
	return syscall(SYS_pread64, fd, b, n, at);
}
ssize_t pwrite64(int fd, const void *b, size_t n, off64_t at) {
	int it = is_it(fd, 0);
	ssize_t done = syscall(SYS_pwrite64, fd, b, n, at);
	if (it && done > 0 && at + done > asked(fd)) seen = at + done;
	return done;
}
ssize_t writev(int fd, const struct iovec *v, int c) {
	ssize_t (*real)(int, const struct iovec *, int) = dlsym(RTLD_NEXT, "writev");
	int flags = syscall(SYS_fcntl, fd, F_GETFL), it = is_it(fd, 0);
	if (it) { seek(fd, asked(fd), SEEK_SET); syscall(SYS_fcntl, fd, F_SETFL, flags & ~O_APPEND); }
	ssize_t done = real(fd, v, c);
	if (it) { seen = seek(fd, 0, SEEK_CUR); syscall(SYS_fcntl, fd, F_SETFL, flags); }
	return done;
}
int ftruncate64(int fd, off64_t len) {
	if (is_it(fd, 1)) { if (len == asked(fd)) return 0; seen = len; }
	return syscall(SYS_ftruncate, fd, len);
}
int open64(const char *p, int flags, ...) {
	va_list more;
	va_start(more, flags);
	int mode = va_arg(more, int);
	va_end(more);
	int fd = syscall(SYS_openat, AT_FDCWD, strcmp(p, "/proc/self/mountinfo") ? p : getenv("HOST_MOUNTS"), flags, mode);
	if (fd > 2) past[fd] = 0;
	return fd;
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn a_row_that_another_host_appends_to_a_store_on_a_share_is_lost_in_the_cut_alone() {
    // An NFS client does not see what another host appends, and writes over it: a `scrub` beside a job on another node lost rows each time, some 20.
    use std::io::Write;
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), ANOTHER_HOST);
    let packed = |name: &str, text: &str| {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(text.as_bytes()).unwrap();
        match name.ends_with(".gz") {
            true => gz.finish().unwrap(),
            false => text.into(),
        }
    };
    let rows: String = (0..3000).map(|i| format!("k{}\t{i}\n", i % 1500)).collect();
    for (name, begun, keys) in [
        ("s.tsvz", &rows[..], 1500),
        (
            "s.tsvz",
            &format!("#_version_#\t1\n{0}{0}", &rows[..50]),
            10,
        ),
        ("s.tsvz.gz", &rows, 1500),
    ] {
        let mut cut = Vec::new();
        for at in 1.. {
            let dir = tempfile::tempdir().unwrap();
            let [file, row, said, mounts] =
                [name, "row", "said", "mounts"].map(|name| dir.path().join(name));
            fs::write(&file, packed(name, begun)).unwrap();
            fs::write(&row, packed(name, "w\t1\n")).unwrap();
            fs::write(&mounts, mounted(&file, "nfs4")).unwrap();
            let mut scrub = tsvz();
            scrub.arg("scrub").arg(&file).env("LD_PRELOAD", &so);
            scrub.env("HOST_FILE", file.canonicalize().unwrap());
            scrub.env("HOST_ROW", &row).env("HOST_SAID", &said);
            scrub
                .env("HOST_MOUNTS", &mounts)
                .env("HOST_AT", at.to_string());
            let out = scrub.output().unwrap();
            let what = format!("{name} {keys} {at}: {}", text(&out.stderr));
            assert!(out.status.success() && out.stderr.is_empty(), "{what}");
            let read = tsvz().arg("read").arg(&file).output().unwrap();
            assert!(read.stderr.is_empty(), "{what}{}", text(&read.stderr));
            let (read, came) = (text(&read.stdout), !row.exists());
            let stays = came && !said.exists();
            assert_eq!(read.contains("w\t1\n"), stays, "{what}");
            assert_eq!(read.lines().count(), keys + usize::from(stays), "{what}");
            cut.extend(said.exists().then_some(at));
            if !came {
                assert!(at > 6, "{what}"); // (so many calls are made for the file at the least)
                break;
            }
        }
        assert_eq!(cut.len(), 1, "{name}: {cut:?}");
    }
}

/// A shim for `LD_PRELOAD`: each time that the write lock is taken adds a byte to the file `LOCKS`. The mounts are those of the list `LOCKS_MOUNTS`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const LOCKS: &str = r#"#define _GNU_SOURCE
#include <fcntl.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>
int fcntl(int fd, int cmd, ...) {
	va_list more;
	va_start(more, cmd);
	void *with = va_arg(more, void *);
	va_end(more);
	if ((cmd == 37 || cmd == 38) && ((struct flock *)with)->l_type == F_WRLCK) { // (F_OFD_SETLK, F_OFD_SETLKW)
		int to = syscall(SYS_openat, AT_FDCWD, getenv("LOCKS"), O_WRONLY | O_APPEND | O_CREAT, 0600);
		if (syscall(SYS_write, to, "l", 1) != 1) abort();
		close(to);
	}
	return syscall(SYS_fcntl, fd, cmd, with);
}
int open64(const char *p, int flags, ...) {
	va_list more;
	va_start(more, flags);
	int mode = va_arg(more, int);
	va_end(more);
	return syscall(SYS_openat, AT_FDCWD, strcmp(p, "/proc/self/mountinfo") ? p : getenv("LOCKS_MOUNTS"), flags, mode);
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn the_lock_is_taken_once() {
    // An SMB client keeps each lock that it is asked for, and hands all of them to the server once another host opens the file. The server refuses the
    // second, and takes back the first: both hosts had the lock then.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), LOCKS);
    let rows: String = (0..900).map(|i| format!("k{}\t{i}\n", i % 600)).collect();
    let taken = |kind: &str| {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), &rows);
        let (mounts, locks) = (dir.path().join("mounts"), dir.path().join("locks"));
        fs::write(&mounts, mounted(&s, kind)).unwrap();
        let mut scrub = tsvz();
        scrub.arg("scrub").arg(&s).env("LD_PRELOAD", &so);
        scrub.env("LOCKS", &locks).env("LOCKS_MOUNTS", &mounts);
        let out = scrub.output().unwrap();
        assert!(out.status.success(), "{kind}: {}", text(&out.stderr));
        fs::metadata(&locks).unwrap().len()
    };
    assert_eq!(["cifs", "smb3", "nfs4", "ext4"].map(taken), [1; 4]);
}

/// A shim for `LD_PRELOAD`: the file `PAGES_FILE` is on an NFS mount. Another host's command `PAGES_OTHER` runs just before this process gets its first lock on the file, and what
/// it has appended reads as zero bytes from then on, wherever it is not read past the client's pages (`O_DIRECT`): another program of this host had read the page by the size from
/// before, and no lock drops it, as where the server has left the file to this client. With `PAGES_FROM` it is what the file has from there on, before the first lock too. And a lock on the
/// whole file ends this process: under one such a client writes whole old pages. So does a question for the file's length between its lock and a look at its end past the pages: the answer
/// to another program's question, from before that append, can have come behind the lock. And so does a write past the pages, which a server takes to its disk a page at a time.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const OLD_PAGES: &str = r#"#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/vfs.h>
#include <unistd.h>
static long from = -1, to;
static int unasked;
static char past[1024];
static int is_it(int fd) {
	struct stat it, now;
	return fd > 2 && !stat(getenv("PAGES_FILE"), &it) && !fstat(fd, &now) && it.st_ino == now.st_ino && it.st_dev == now.st_dev;
}
static long size(int fd) { struct stat now; fstat(fd, &now); return now.st_size; }
int fstatfs64(int fd, struct statfs64 *s) {
	int answer = syscall(SYS_fstatfs, fd, s);
	if (!answer && is_it(fd)) s->f_type = 0x6969;
	return answer;
}
int fstatfs(int fd, struct statfs *s) { return fstatfs64(fd, (struct statfs64 *)s); }
int fcntl(int fd, int cmd, ...) {
	va_list more;
	va_start(more, cmd);
	long with = va_arg(more, long);
	va_end(more);
	if (cmd == F_GETFL) return syscall(SYS_fcntl, fd, cmd) | (fd > 2 && past[fd] ? O_DIRECT : 0);
	if (cmd == F_SETFL && is_it(fd)) {
		if (with & O_DIRECT && with & O_APPEND) { errno = EINVAL; return -1; }
		past[fd] = !!(with & O_DIRECT);
		with &= ~O_DIRECT; // (a local disk takes no read with it that does not begin and end where a block does)
	}
	if ((cmd == 37 || cmd == 38) && ((struct flock *)with)->l_type == F_WRLCK && is_it(fd)) { // (F_OFD_SETLK, F_OFD_SETLKW)
		if (!((struct flock *)with)->l_len) abort();
		unasked = 1;
		if (from < 0 && getenv("PAGES_OTHER")) {
			from = size(fd);
			unsetenv("LD_PRELOAD");
			if (system(getenv("PAGES_OTHER"))) abort();
			to = size(fd);
		}
	}
	return syscall(SYS_fcntl, fd, cmd, with);
}
off64_t lseek64(int fd, off64_t at, int whence) {
	if (whence == SEEK_END && fd > 2 && past[fd]) unasked = 0;
	return syscall(SYS_lseek, fd, at, whence);
}
int statx(int dir, const char *p, int flags, unsigned mask, struct statx *s) {
	if (unasked && p && !*p && is_it(dir)) abort();
	return syscall(SYS_statx, dir, p, flags, mask, s);
}
static ssize_t old(int fd, char *b, ssize_t n, off64_t at) {
	if (from < 0 && getenv("PAGES_FROM") && is_it(fd)) { from = atol(getenv("PAGES_FROM")); to = (from / 4096 + 1) * 4096; }
	if (from >= 0 && fd > 2 && !past[fd] && is_it(fd))
		for (ssize_t i = 0; i < n; i++) if (at + i >= from && at + i < to) b[i] = 0;
	return n;
}
ssize_t read(int fd, void *b, size_t n) {
	off64_t at = fd > 2 ? syscall(SYS_lseek, fd, 0, SEEK_CUR) : 0;
	return old(fd, b, syscall(SYS_read, fd, b, n), at);
}
ssize_t pread64(int fd, void *b, size_t n, off64_t at) { return old(fd, b, syscall(SYS_pread64, fd, b, n, at), at); }
static void by_pages(int fd) { if (fd > 2 && past[fd]) abort(); }
ssize_t write(int fd, const void *b, size_t n) { by_pages(fd); return syscall(SYS_write, fd, b, n); }
ssize_t pwrite64(int fd, const void *b, size_t n, off64_t at) { by_pages(fd); return syscall(SYS_pwrite64, fd, b, n, at); }
ssize_t writev(int fd, const struct iovec *v, int c) { by_pages(fd); return syscall(SYS_writev, fd, v, c); }
int open64(const char *p, int flags, ...) {
	va_list more;
	va_start(more, flags);
	int mode = va_arg(more, int);
	va_end(more);
	int fd = syscall(SYS_openat, AT_FDCWD, p, flags, mode);
	if (fd > 2) past[fd] = 0;
	return fd;
}
// (a closed number goes to what is opened next, a client's socket too, which a server built with Rust 1.85 writes to by `write`)
int close(int fd) {
	if (fd > 2 && fd < (int)sizeof past) past[fd] = 0;
	return syscall(SYS_close, fd);
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn what_an_nfs_client_keeps_of_a_store_decides_nothing_under_the_lock() {
    use std::io::Read;
    // A `popitem` moved up zero bytes in the place of the jobs that another host had just appended, and two hosts got the same row, or both won a `setdefault`.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), OLD_PAGES);
    let long = "x".repeat(9000);
    for (name, begun, other, mine, said, left) in [
        (
            "s.tsvz",
            "k\t1\nj\t2\n",
            "pop S k",
            "pop S k",
            "",
            "k\t1\nj\t2\nk\n",
        ),
        (
            "s.tsv",
            "k\t1\nj\t2\n",
            "popitem S first",
            "popitem S first",
            "j\t2\n",
            "k\t1\nj\t2\nk\nj\n",
        ),
        (
            "s.tsvz",
            "j\t2\n",
            "setdefault S key a",
            "setdefault S key b",
            "key\ta\n",
            "j\t2\nkey\ta\n",
        ),
        (
            "s.tsv",
            "j1\nj2\n",
            "append S j3",
            "popitem S first",
            "j1\n",
            "j2\nj3\n",
        ),
        (
            "s.tsv",
            "j1\nj2\n",
            "append S j3",
            "delete S j2",
            "",
            "j1\nj3\n",
        ),
        (
            "s.tsvz",
            "k\t1\n",
            "set S a 5",
            "set S b 6",
            "",
            "k\t1\na\t5\nb\t6\n",
        ),
        (
            "s.tsvz",
            "k\t1\nk\t2\n",
            "set S a 5",
            "scrub S",
            "",
            "#_version_#\t1\nk\t2\na\t5\n",
        ),
        // (a compressed store: what the other host appended is a member of its own)
        (
            "s.tsvz.gz",
            "k\t1\nj\t2\n",
            "pop S k",
            "pop S k",
            "",
            "k\t1\nj\t2\nk\n",
        ),
        (
            "s.tsvz.gz",
            "k\t1\nj\t2\n",
            "popitem S first",
            "popitem S first",
            "j\t2\n",
            "k\t1\nj\t2\nk\nj\n",
        ),
        (
            "s.tsvz.gz",
            "j\t2\n",
            "setdefault S key a",
            "setdefault S key b",
            "key\ta\n",
            "j\t2\nkey\ta\n",
        ),
        (
            "s.tsvz.gz",
            "k\t1\nk\t2\n",
            "set S a 5",
            "scrub S",
            "",
            "#_version_#\t1\nk\t2\na\t5\n",
        ),
    ] {
        for more in ["", &format!("#{long}\n")] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(name);
            let packed = name.ends_with(".gz");
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all((more.to_string() + begun).as_bytes()).unwrap();
            let gz = gz.finish().unwrap();
            fs::write(
                &file,
                if packed {
                    gz
                } else {
                    (more.to_string() + begun).into()
                },
            )
            .unwrap();
            let words = |line: &str| -> Vec<String> {
                let path = file.to_str().unwrap();
                line.split(' ')
                    .map(|word| {
                        if word == "S" {
                            path.into()
                        } else {
                            word.into()
                        }
                    })
                    .collect()
            };
            let other_host = format!(
                "'{}' {} > /dev/null",
                env!("CARGO_BIN_EXE_tsvz"),
                words(other).join(" ")
            );
            let out = tsvz()
                .args(words(mine))
                .env("LD_PRELOAD", &so)
                .env("PAGES_FILE", &file)
                .env("PAGES_OTHER", other_host)
                .output()
                .unwrap();
            let what = format!(
                "{name} {mine} {}: {:?} {}",
                more.len(),
                out.status,
                text(&out.stderr)
            );
            assert_eq!(text(&out.stdout), said, "{what}");
            assert_eq!(
                out.status.code(),
                Some(if mine == "pop S k" { 3 } else { 0 }),
                "{what}"
            );
            let mut now = String::new();
            let bytes = fs::read(&file).unwrap();
            if packed {
                flate2::read::MultiGzDecoder::new(&bytes[..])
                    .read_to_string(&mut now)
                    .unwrap();
            } else {
                now = String::from_utf8(bytes).unwrap();
            }
            let rows = now.replace(&format!("#{long}\n"), "");
            assert_eq!(rows, left, "{what}");
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn what_was_read_of_a_store_on_nfs_before_the_lock_is_compared_under_it() {
    // A deletion that another host had appended was zero bytes on this client's page, behind a right length and time: the row was given a second time.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), OLD_PAGES);
    let begun = "k\t1\nj\t2\nk\n";
    let long = format!("#{}\n", "x".repeat(4096));
    for (name, op, behind, said, left) in [
        ("s.tsvz", "popitem", "", "j\t2\n", "k\t1\nj\t2\nk\nj\n"),
        ("s.tsv", "popitem", "", "j\t2\n", "k\t1\nj\t2\nk\nj\n"),
        ("s.tsvz.1", "popitem", "", "j\t2\n", "k\t1\nj\t2\nk\nj\n"),
        (
            "s.tsvz",
            "scrub",
            &format!("{long}l\t3\n"),
            "",
            "#_version_#\t1\nj\t2\nl\t3\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (file, store) = (dir.path().join(name), name.trim_end_matches(".1"));
        fs::write(dir.path().join(store), "").unwrap();
        fs::write(&file, format!("{begun}{behind}")).unwrap();
        let mut run = tsvz();
        run.arg(op).arg(dir.path().join(store));
        run.args((op == "popitem").then_some("first"));
        run.env("LD_PRELOAD", &so).env("PAGES_FILE", &file);
        let out = run.env("PAGES_FROM", "10").output().unwrap();
        let what = format!("{name} {op}: {:?} {}", out.status, text(&out.stderr));
        assert_eq!(text(&out.stdout), said, "{what}");
        assert_eq!(fs::read_to_string(&file).unwrap(), left, "{what}");
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn an_answer_that_there_is_nothing_to_do_is_not_given_by_an_nfs_clients_old_page() {
    // Where a program on this host had the store open for writing, `popitem` gave one of 121 jobs of another host, and said for the rest that there was none.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), OLD_PAGES);
    for (name, had, came, op, said) in [
        ("s.tsvz", "a\t1\na\n", "j\t2\n", &["popitem"][..], "j\t2\n"),
        ("s.tsvz", "a\t1\na\n", "j\t2\n", &["pop", "j"], "j\t2\n"),
        (
            "s.tsvz",
            "j\t1\n",
            "j\t2\n",
            &["setdefault", "j", "9"],
            "j\t2\n",
        ),
        ("s.tsv", "a\t1\na\n", "j\t2\n", &["popitem"], "j\t2\n"),
        ("jobs.tsv", "#c\n", "j\n", &["popitem", "first"], "j\n"),
        ("s.tsvz.gz", "a\t1\na\n", "j\t2\n", &["popitem"], "j\t2\n"),
        ("s.tsvz.1", "a\t1\na\n", "j\t2\n", &["popitem"], "j\t2\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (file, store) = (dir.path().join(name), name.trim_end_matches(".1"));
        let pack = |text: &str| match name.ends_with(".gz") {
            true => tsvz::codec::encode_member(tsvz::Codec::Gzip, text.as_bytes()).unwrap(),
            false => text.into(),
        };
        fs::write(dir.path().join(store), "").unwrap();
        fs::write(&file, [pack(had), pack(came)].concat()).unwrap();
        let mut run = tsvz();
        run.arg(op[0]).arg(dir.path().join(store)).args(&op[1..]);
        run.env("LD_PRELOAD", &so).env("PAGES_FILE", &file);
        run.env("PAGES_FROM", pack(had).len().to_string());
        let out = run.output().unwrap();
        let what = format!("{name} {op:?}: {:?} {}", out.status, text(&out.stderr));
        assert_eq!(text(&out.stdout), said, "{what}");
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn nor_does_a_handler_give_one_by_such_a_page() {
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), OLD_PAGES);
    for (part, op, said) in [
        ("s.tsvz", "popitem", "j\t2"),
        ("s.tsvz.1", "pop\tj", "j\t2"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (s, file) = (dir.path().join("s.tsvz"), dir.path().join(part));
        fs::write(&s, "").unwrap();
        fs::write(&file, "j\t1\nj\nj\t2\n").unwrap();
        let from = Path::new("6");
        let env = [
            ("LD_PRELOAD", &*so),
            ("PAGES_FILE", &file),
            ("PAGES_FROM", from),
        ];
        let mut served = Served::start_with(&s, &[], &env);
        assert_eq!(
            ask(&s, op).lines,
            [said],
            "{part} {op}: {}",
            served.stderr()
        );
        assert_eq!(ask(&s, "stop").status, 0);
        assert_eq!(served.wait(), 0, "{}", served.stderr());
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn a_handler_keeps_no_copy_of_its_store_for_each_client() {
    // On NFS, two parts beside a program that appends: each such `pop` has the whole store read again, on the thread of its connection.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), OLD_PAGES);
    let dir = tempfile::tempdir().unwrap();
    let (s, file) = (dir.path().join("s.tsvz"), dir.path().join("s.tsvz.1"));
    fs::write(&s, "").unwrap();
    let rows: String = (0..20_000)
        .map(|i| format!("k{i}\tvalue-of-row-{i}\n"))
        .collect();
    fs::write(&file, rows).unwrap();
    let env = [("LD_PRELOAD", &*so), ("PAGES_FILE", &file)];
    let mut served = Served::start_with(&s, &[], &env);
    let mut clients: Vec<UnixStream> = (0..16).map(|_| connect(&s).unwrap()).collect();
    let mut held = Vec::new();
    for (i, client) in clients.iter_mut().enumerate() {
        let mut part = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(part, "n{i}\t1").unwrap();
        let said = send(client, b"pop\tnobody\n");
        assert_eq!(said.status, 3, "{}", served.stderr());
        let status = fs::read_to_string(format!("/proc/{}/status", served.child.id())).unwrap();
        let kb = status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .unwrap();
        let kb: u64 = kb.trim().trim_end_matches(" kB").parse().unwrap();
        held.push(kb);
    }
    // (room for one copy beside the first, not for one of each of the sixteen)
    assert!(held[15] < held[0] * 2, "kB after each: {held:?}");
    assert_eq!(ask(&s, "stop").status, 0);
    assert_eq!(served.wait(), 0, "{}", served.stderr());
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_compressed_store_on_a_share_is_left_whole_wherever_ulimit_f_ends() {
    use std::os::unix::process::CommandExt;
    // The last page of the place on a share ended past what the room was asked for: a write that the limit stopped there was not cut off
    // again, and the next try took it for rows. `scrub` exited 0, and the store had a damaged member.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..300).map(|i| format!("k{}\t{i}\n", i % 200)).collect();
    for (codec, ext) in [(tsvz::Codec::Bzip2, "bz2"), (tsvz::Codec::Xz, "xz")] {
        if !codec.supported() {
            continue;
        }
        let begun = tsvz::codec::encode_member(codec, rows.as_bytes()).unwrap();
        for limit in (64..320).map(|step| step * 128) {
            let dir = tempfile::tempdir().unwrap();
            let s = dir.path().join(format!("s.tsvz.{ext}"));
            fs::write(&s, &begun).unwrap();
            let mounts = dir.path().join("mounts");
            fs::write(&mounts, mounted(&s, "nfs4")).unwrap();
            let mut scrub = tsvz();
            scrub.arg("scrub").arg(&s).env("LD_PRELOAD", &so);
            scrub.env("SHIM_MOUNTS", &mounts);
            let most = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            // SAFETY: setrlimit may be called between fork and exec.
            unsafe {
                scrub.pre_exec(move || {
                    libc::setrlimit(libc::RLIMIT_FSIZE, &most);
                    Ok(())
                })
            };
            let out = scrub.output().unwrap();
            let checked = tsvz().arg("verify").arg(&s).output().unwrap();
            assert!(
                checked.status.success(),
                "{codec:?} {limit}: {:?} {}",
                out.status,
                text(&checked.stderr)
            );
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn the_trial_beside_a_store_is_no_part_of_it() {
    // Seen by its name while it is written. It lies where the store grows, not where a link to that is.
    use std::os::unix::fs::MetadataExt;
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..3000).map(|i| format!("k{}\t{i}\n", i % 1000)).collect();
    for parts in [1, 3] {
        let (dir, links) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let names = ["s.tsvz", "s.tsvz.1", "s.tsvz.2"];
        for (n, name) in names[..parts].iter().enumerate() {
            let text = if n == 1 || parts == 1 { &rows } else { "" };
            fs::write(dir.path().join(name), text).unwrap();
            std::os::unix::fs::symlink(dir.path().join(name), links.path().join(name)).unwrap();
        }
        let (mounts, owned) = (tools.path().join("mounts"), tools.path().join("owned"));
        let rewritten = dir.path().join(names[usize::from(parts > 1)]);
        let room = format!("\n.tsvz-room-{}\n", fs::metadata(rewritten).unwrap().ino());
        fs::write(&mounts, mounted(&dir.path().join("s.tsvz"), "nfs4")).unwrap();
        let _ = fs::remove_file(&owned);
        let mut scrub = tsvz();
        scrub.current_dir(links.path()).args(["scrub", "s.tsvz"]);
        scrub.env("LD_PRELOAD", &so).env("SHIM_MOUNTS", &mounts);
        scrub.env("SHIM_OWNED", &owned);
        scrub
            .env("DIR", dir.path())
            .env("TSVZ", env!("CARGO_BIN_EXE_tsvz"));
        // (`set` waits for the lock where the part is the one that is rewritten)
        let then = "ls -a \"$DIR\"; \"$TSVZ\" len s.tsvz; printf 'w\\t1\\n' >> s.tsvz.2; \"$TSVZ\" set s.tsvz x 1 &";
        let then = if parts == 1 {
            then.replace("s.tsvz.2", "s.tsvz")
        } else {
            then.into()
        };
        let out = scrub.env("SHIM_THEN", then).output().unwrap();
        let (said, what) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(0), "{what}");
        assert!(
            said.contains(&room) && said.contains("\n1000\n"),
            "{said} {what}"
        );
        assert_eq!(names_in(dir.path()), names[..parts]);
        assert!(owned.exists(), "it counts for the store's owner");
        let out = tsvz()
            .arg("read")
            .arg(dir.path().join("s.tsvz"))
            .output()
            .unwrap();
        let read = text(&out.stdout);
        assert_eq!(read.lines().count(), 1002);
        assert!(read.contains("w\t1\n") && read.contains("x\t1\n"));
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn what_a_killed_trial_leaves_beside_a_store_the_next_rewrite_takes_away() {
    // A file that is removed while it is open is renamed on NFS, and a kill between the calls left either name for good.
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::ExitStatusExt;
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let dir = tempfile::tempdir().unwrap();
    let rows: String = (0..3000).map(|i| format!("k{}\t{i}\n", i % 1000)).collect();
    let stores = ["a.tsvz", "b.tsvz"];
    for name in stores {
        fs::write(dir.path().join(name), &rows).unwrap();
    }
    let [a, b] = stores.map(|name| {
        let number = fs::metadata(dir.path().join(name)).unwrap().ino();
        format!(".tsvz-room-{number}")
    });
    let mounts = tools.path().join("mounts");
    fs::write(&mounts, mounted(&dir.path().join("a.tsvz"), "nfs4")).unwrap();
    let scrub = |name: &str, vars: &[(&str, &str)]| {
        let mut scrub = tsvz();
        scrub.current_dir(dir.path()).args(["scrub", name]);
        scrub.env("LD_PRELOAD", &so).env("SHIM_MOUNTS", &mounts);
        let out = scrub.envs(vars.iter().copied()).output().unwrap();
        (out.status, text(&out.stderr))
    };
    let there = |names: &[&str]| {
        let mut names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        names.sort();
        assert_eq!(names_in(dir.path()), names);
    };
    let holds = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
    // Killed as the trial's first bytes are there: one file for each store, with what was to go into it.
    for name in stores {
        let (status, said) = scrub(name, &[("SHIM_THEN", "kill -9 $PPID")]);
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{said}");
        assert!(holds(name) == rows, "{said}");
    }
    there(&[&a, &b, "a.tsvz", "b.tsvz"]);
    assert!(holds(&a).contains("k999\t2999\n"));
    assert_eq!(
        fs::metadata(dir.path().join(&a)).unwrap().mode() & 0o777,
        0o600
    );
    // The next rewrite of a store takes its file away, also where the figure has no room and nothing is tried; the other's stays.
    let (status, said) = scrub("a.tsvz", &[("SHIM_ROOT", "0")]);
    assert!(!status.success() && holds("a.tsvz") == rows, "{said}");
    there(&[&b, "a.tsvz", "b.tsvz"]);
    let (status, said) = scrub("b.tsvz", &[]);
    assert!(status.success() && holds("b.tsvz") != rows, "{said}");
    there(&["a.tsvz", "b.tsvz"]);
    // A link that somebody put at the name is removed, never followed.
    fs::write(dir.path().join("victim"), "x").unwrap();
    std::os::unix::fs::symlink(dir.path().join("victim"), dir.path().join(&a)).unwrap();
    // Where the folder lets the file not be removed it is left empty, and then the figure decides.
    let (status, said) = scrub("a.tsvz", &[]);
    assert!(status.success(), "{said}");
    assert_eq!(holds("victim"), "x");
    fs::write(dir.path().join("a.tsvz"), &rows).unwrap();
    for _ in 0..2 {
        let (status, said) = scrub("a.tsvz", &[("SHIM_KEEPS", "1")]);
        assert!(status.success(), "{said}");
        there(&[&a, "a.tsvz", "b.tsvz", "victim"]);
        assert_eq!(holds(&a), "");
        fs::write(dir.path().join("a.tsvz"), &rows).unwrap();
    }
    let (status, said) = scrub("a.tsvz", &[("SHIM_PLANT", "victim")]);
    assert!(status.success() && holds("victim") == "x", "{said}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_pop_whose_rewrite_fails_names_the_job_where_it_can_be_out_of_the_file() {
    // The disk fails at one of the syncs, and at each later one. At the first of a file of two pages the new content is behind the old
    // one, and is cut off again: the job is still there. At any later one, and in a file of one page, the old content had gone, and
    // nothing says that it is on the disk again.
    for (jobs, good, gone) in [
        (900, 0, false),
        (900, 1, true),
        (900, 2, true),
        (9, 0, true),
        (9, 1, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = format!(
            "#include <errno.h>\nint fsync(int fd) {{ static int n; if (n++ < {good}) return 0; errno = EIO; return -1; }}\n"
        );
        let so = shim(dir.path(), &source);
        let list = dir.path().join("jobs.tsv");
        let begun: Vec<String> = (0..jobs).map(|i| format!("job{i}")).collect();
        fs::write(&list, begun.join("\n") + "\n").unwrap();
        let mut pop = tsvz();
        pop.current_dir(dir.path())
            .args(["popitem", "jobs.tsv", "first"]);
        let out = pop.env("LD_PRELOAD", &so).output().unwrap();
        let what = format!("{jobs} jobs, {good} good syncs");
        assert_eq!(
            (out.status.code(), text(&out.stdout).as_str()),
            (Some(1), ""),
            "{what}"
        );
        let said = text(&out.stderr);
        let named = " (job0 was not given, but can be out of the file)\n";
        assert_eq!(said.ends_with(named), gone, "{what}: {said}");
        assert!(said.contains("error (os error 5)"), "{what}: {said}");
        let left = fs::read_to_string(&list).unwrap();
        assert!(gone || left == begun.join("\n") + "\n", "{what}");
        let left: Vec<&str> = left
            .lines()
            .filter(|job| begun.iter().any(|b| b == job))
            .collect();
        assert!(
            begun[1..].iter().all(|job| left.contains(&job.as_str())),
            "{what}"
        );
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_scrub_without_room_for_the_blocks_that_a_copy_shares_changes_nothing() {
    // `cp` on XFS lets a copy share the blocks of the file: on a full disk there is no room for a second copy of the content, nor to
    // write over the old one, whose blocks have to be copied for that. It stopped half way through the rows.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..9000).map(|i| format!("k{}\t{i}\n", i % 3000)).collect();
    for pages in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), &rows);
        let mut scrub = tsvz();
        scrub.current_dir(dir.path()).args(["scrub", "s.tsvz"]);
        scrub
            .env("LD_PRELOAD", &so)
            .env("SHIM_PAGES", pages.to_string());
        let out = scrub.output().unwrap();
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("No space left on device"), "{said}");
        assert!(!said.contains("damaged"), "{said}");
        assert!(fs::read_to_string(&s).unwrap() == rows, "{pages}");
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn without_room_a_rewrite_leaves_no_row_that_nobody_wrote() {
    // Also where the new content is longer: its end goes into the file's last page. Written behind the old end before the rest, from the middle of a row
    // on, it left such a row where a kill, or a disk that takes nothing more, ended it there.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let rows: String = (0..400).map(|i| format!("key{i}\tv{i}\n")).collect();
    let rows = rows + "the-last-of-the-keys\tz\n";
    // No block is free, and the file's own take every write. From the write `bad` on none goes through (0: each does).
    let run = |name: &str, begun: &str, command: &[&str], bad: u32| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(name);
        fs::write(&file, begun).unwrap();
        let mut run = tsvz();
        run.current_dir(dir.path()).arg(command[0]).arg(name);
        run.args(&command[1..]).env("LD_PRELOAD", &so);
        let pages = begun.len().div_ceil(4096).to_string();
        run.env("SHIM_PAGES", pages).env("SHIM_MORE", "1");
        run.env("SHIM_ERRNO", libc::ENOSPC.to_string());
        let out = run.env("SHIM_BAD", bad.to_string()).output().unwrap();
        let left = fs::read_to_string(file).unwrap();
        (out.status.code(), left, text(&out.stderr))
    };
    let version = "#_version_#\t1\n".to_string();
    for (name, begun, command, done) in [
        // (no version line and nothing to drop: longer by that line)
        (
            "s.tsvz",
            rows.clone(),
            &["scrub"][..],
            version.clone() + &rows,
        ),
        // (the key that set one column goes, and a longer one takes its place)
        (
            "jobs.tsv",
            "a\nthe-next-job\t1\nother\n".into(),
            &["delete", "a"],
            "the-next-job\nthe-next-job\t1\nother\n".into(),
        ),
        // (the first row is as long as the version line)
        (
            "s.tsvz",
            "key0\t12345678\n".to_string() + &rows,
            &["scrub"],
            version.clone() + &rows,
        ),
    ] {
        for bad in 0..6 {
            let (code, left, said) = run(name, &begun, command, bad);
            assert!(left == begun || left == done, "{name} {bad} {said}\n{left}");
            assert!(bad > 0 || code == Some(0) && left == done, "{name}: {said}");
        }
    }
    // One that needs a page more than the file has, where there is none: refused.
    let full = rows.clone() + &format!("last\t{}\n", "v".repeat(8192 - rows.len() - 6));
    for bad in 0..6 {
        let (code, left, said) = run("s.tsvz", &full, &["scrub"], bad);
        assert!(left == full && code == Some(1), "{bad} {code:?}: {said}");
        assert!(said.contains("No space left on device") && !said.contains("damaged"));
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn without_room_for_a_copy_a_longer_content_goes_over_the_old_one_where_its_new_page_has_room() {
    // It was refused wherever it needed a page more than the file has, though the disk had that page. Where the disk then does not take
    // it after all, the old content goes back, and what another program has appended behind the piece that went in stays.
    let tools = tempfile::tempdir().unwrap();
    let so = shim(tools.path(), BAD_WRITE);
    let row = format!("k\t{}\n", "v".repeat(4080));
    let (old, new) = (
        row.clone() + &"\n".repeat(7),
        format!("#_version_#\t1\n{row}"),
    );
    // (the figure has `SHIM_FREE` bytes less one: room for no copy. With `SHIM_PAGES` nothing goes in behind so many pages)
    let run = |vars: &[(&str, &str)]| {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), &old);
        let mut scrub = tsvz();
        scrub.current_dir(dir.path()).args(["scrub", "s.tsvz"]);
        let out = scrub.env("LD_PRELOAD", &so).envs(vars.iter().copied());
        let out = out.output().unwrap();
        let left = fs::read_to_string(&s).unwrap();
        (out.status.code(), left, text(&out.stderr))
    };
    let (code, left, said) = run(&[("SHIM_FREE", "100")]);
    assert_eq!((code, left), (Some(0), new), "{said}");
    // (the figure has no byte to spare for the one that goes on the new page)
    let (code, left, said) = run(&[("SHIM_FREE", "1")]);
    assert_eq!((code, left), (Some(1), old.clone()), "{said}");
    let (code, left, said) = run(&[
        ("SHIM_FREE", "100"),
        ("SHIM_PAGES", "1"),
        ("SHIM_LATE", "w\t1\n"),
    ]);
    assert_eq!((code, left), (Some(1), old.clone() + "w\t1\n"), "{said}");
    assert!(
        said.contains("No space left on device") && !said.contains("damaged"),
        "{said}"
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_row_put_back_on_the_files_is_synced_before_it_is_said_to_be_back() {
    // As every put-back of a handler's. Here every sync fails, so the row must be printed instead:
    // a power cut could still take it (0.2.5 said "it was put back").
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let so = shim(dir.path(), NO_SYNC);
    let s = store(dir.path(), "b\t2\n"); // the pop has taken `a`
    let (listener, held) = stand_in_handler(dir.path(), &s);
    let handler = std::thread::spawn(move || {
        let conn = accept_within_10s(&listener);
        let mut request = String::new();
        BufReader::new(&conn).read_line(&mut request).unwrap();
        (&conn).write_all(b"a\t1\n#0\n").unwrap();
        drop((listener, held)); // before the connection, as all go at once with a process
        drop(conn);
    });
    let mut pop = tsvz();
    pop.current_dir(dir.path())
        .args(["pop", "s.tsvz", "a"])
        .env("LD_PRELOAD", &so)
        .stderr(Stdio::piped());
    let out = unread_stdout(&mut pop).output().unwrap();
    handler.join().unwrap();
    let said = text(&out.stderr);
    assert!(said.contains("nor put back"), "{said}");
    assert!(said.contains("): a\t1"), "{said}");
    assert_eq!(out.status.code(), Some(1), "{said}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_write_made_on_the_files_for_a_lost_handler_is_synced() {
    // As its handler syncs it before it answers where the store says `#_write_ack_# disk`. Here
    // every sync fails, and so must the command: one that does not sync exits 0.
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let so = shim(dir.path(), NO_SYNC);
    let s = store(dir.path(), "");
    let (listener, held) = stand_in_handler(dir.path(), &s);
    let handler = std::thread::spawn(move || {
        let conn = accept_within_10s(&listener);
        // (read first: before it sends a request, the client looks whether the pointer file is held)
        let mut request = String::new();
        BufReader::new(&conn).read_line(&mut request).unwrap();
        drop((listener, held)); // before the connection, as all go at once with a process
        drop(conn);
    });
    let out = tsvz()
        .current_dir(dir.path())
        .args(["set", "s.tsvz", "k", "v"])
        .env("LD_PRELOAD", &so)
        .output()
        .unwrap();
    handler.join().unwrap();
    let said = text(&out.stderr);
    assert!(said.contains("using the files directly"), "{said}");
    assert_eq!(out.status.code(), Some(1), "{said}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_pop_whose_deletion_cannot_be_synced_gives_its_row() {
    // The row's deletion is written: its answer is the only copy, and a script that takes the `pop` for failed
    // drops it. The stop and `serve` say that a sync failed, though every later one works.
    let dir = tempfile::tempdir().unwrap();
    let source = "#include <errno.h>\nint fdatasync(int fd) { static int n; if (n++ > 1) return 0; errno = EIO; return -1; }\n";
    let once = shim(dir.path(), source);
    let rows = "#_write_ack_#\tdisk\na\t1\nb\t2\n";
    let more = format!("{rows}d\t4\n");
    let s = store(dir.path(), &more);
    let mut served = Served::start_with(&s, &["-q"], &[("LD_PRELOAD", &once)]);
    let taken = ask(&s, "pop\ta");
    assert_eq!((taken.status, &taken.lines[..]), (0, &["a\t1".into()][..]));
    // (as TSVZ.py says it, whose command shows an error under `-q` too)
    let said = format!("TSVZ error: {}: fsync failed: ", s.display());
    assert!(taken.diagnostics[0].starts_with(&said), "{taken:?}");
    let (code, out, said) = cli(dir.path(), &["-q", "pop", "s.tsvz", "d"], b"");
    assert_eq!((code, out.as_str()), (0, "d\t4\n"));
    assert!(said.contains("s.tsvz: fsync failed: "), "{said}");
    assert_eq!(ask(&s, "set\tc\t3").status, 0);
    assert_eq!(ask(&s, "keys").lines, ["b", "c"]);
    let (code, _, said) = cli(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(code, 1, "{said}");
    assert!(
        said.contains("the handler stopped, but fsync failed"),
        "{said}"
    );
    assert_eq!(served.wait(), 1);
    assert!(served.stderr().contains("fsync failed"));
    // On the files too, where each sync fails; a `setdefault` whose sync fails is not made.
    let so = shim(dir.path(), NO_SYNC);
    fs::write(&s, rows).unwrap();
    let run = |args: &[&str]| {
        let mut command = tsvz();
        command.current_dir(dir.path()).env("LD_PRELOAD", &so);
        let out = command.args(args).output().unwrap();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };
    let (code, out, said) = run(&["-q", "pop", "s.tsvz", "a"]);
    assert_eq!((code, out.as_str()), (Some(0), "a\t1\n"), "{said}");
    assert!(said.contains("fsync failed"), "{said}");
    let (code, out, _) = run(&["popitem", "s.tsvz"]);
    assert_eq!((code, out.as_str()), (Some(0), "b\t2\n"));
    let (code, out, said) = run(&["setdefault", "s.tsvz", "n", "1"]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{said}");
    let left = fs::read_to_string(&s).unwrap();
    assert_eq!(left, format!("{rows}a\nb\n"));
}

/// A shim for `LD_PRELOAD`: what was written to a file that `REFUSED` names (a path, or the end of one) is refused as
/// the file is closed, as on a full NFS share.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const REFUSED_AT_CLOSE: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int close(int fd) {
    static int (*real)(int);
    if (!real) real = (int (*)(int))dlsym(RTLD_NEXT, "close");
    char link[64], at[4096];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, at, sizeof at - 1);
    at[n > 0 ? n : 0] = 0;
    int done = real(fd);
    const char *refused = getenv("REFUSED");
    size_t end = refused ? strlen(refused) : 0;
    if (done || !end || strlen(at) < end || strcmp(at + strlen(at) - end, refused)) return done;
    errno = ENOSPC;
    return -1;
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_write_that_is_refused_as_its_file_is_closed_fails() {
    // On a full or over-quota NFS share: `set` exited 0, and the row was in no file.
    let dir = tempfile::tempdir().unwrap();
    let so = shim(dir.path(), REFUSED_AT_CLOSE);
    let s = store(dir.path(), "a\t1\n");
    let run = |refused: &str, args: &[&str], out: Stdio| {
        let mut command = tsvz();
        command.current_dir(dir.path()).stdout(out).args(args);
        command.env("LD_PRELOAD", &so).env("REFUSED", refused);
        let done = command.output().unwrap();
        (done.status.code(), text(&done.stderr))
    };
    for args in [
        &["set", "s.tsvz", "b", "2"][..],
        &["pop", "s.tsvz", "a"],
        &["set", "new.tsvz", "b", "2"],
    ] {
        let (code, said) = run(args[1], args, Stdio::piped());
        assert_eq!(code, Some(1), "{args:?}: {said}");
        assert!(said.contains("No space left on device"), "{said}");
    }
    assert_eq!(fs::read(&s).unwrap(), b"a\t1\n");
    assert_eq!(fs::read(dir.path().join("new.tsvz")).unwrap(), b"");
    // Nor is a row lost, or a whole output taken for one, that goes to a file there.
    let out = || Stdio::from(fs::File::create(dir.path().join("out")).unwrap());
    let (code, said) = run("/out", &["pop", "s.tsvz", "a"], out());
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("it was put back"), "{said}");
    assert_eq!(cli(dir.path(), &["get", "s.tsvz", "a"], b"").1, "a\t1\n");
    let (code, said) = run("/out", &["read", "s.tsvz"], out());
    assert_eq!(code, Some(1), "{said}");
    // Through a handler.
    let env = [
        ("LD_PRELOAD", so.as_path()),
        ("REFUSED", Path::new("/s.tsvz")),
    ];
    let served = Served::start_with(&s, &["-q"], &env);
    let (code, _, said) = cli(dir.path(), &["set", "s.tsvz", "b", "2"], b"");
    assert_eq!(code, 1, "{said}");
    assert!(served.stderr().contains("No space left on device"));
    assert_eq!(ask(&s, "keys").lines, ["a"]);
}

/// A shim for `LD_PRELOAD`: every close of the file that `REFUSED` names (the end of its path) answers with the error of a
/// write that the server refused, the first `REFUSALS` that come to it, until a sync has taken it, as Linux's NFS client
/// does.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const REFUSED_UNTIL_SYNCED: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
static int named(int fd) {
    char link[64], at[4096];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, at, sizeof at - 1);
    at[n > 0 ? n : 0] = 0;
    const char *refused = getenv("REFUSED");
    size_t end = refused ? strlen(refused) : 0;
    return end && strlen(at) >= end && !strcmp(at + strlen(at) - end, refused);
}
static int left = -1, unseen;
static int refuse(void) {
    if (left < 0) left = atoi(getenv("REFUSALS")), unseen = left > 0;
    return unseen;
}
ssize_t write(int fd, const void *bytes, size_t n) {
    static ssize_t (*real)(int, const void *, size_t);
    if (!real) real = (ssize_t (*)(int, const void *, size_t))dlsym(RTLD_NEXT, "write");
    if (named(fd) && !refuse() && left > 0) unseen = 1;
    return real(fd, bytes, n);
}
int fsync(int fd) {
    if (named(fd) && refuse()) { unseen = 0, left--; errno = EIO; return -1; }
    return 0;
}
int fdatasync(int fd) { return fsync(fd); }
int close(int fd) {
    static int (*real)(int);
    if (!real) real = (int (*)(int))dlsym(RTLD_NEXT, "close");
    int refused = named(fd) && refuse();
    int done = real(fd);
    if (done || !refused) return done;
    errno = EIO;
    return -1;
}
"#;

#[test]
fn a_write_that_waits_long_for_a_block_and_cannot_say_so_writes_all_the_same() {
    // It said so itself: on a standard error that is full and that nobody reads it stood there, with the block long whole.
    let dir = tempfile::tempdir().unwrap();
    let s = dir.path().join("s.tsvz.gz");
    let member = |text: &str| {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        gz.write_all(text.as_bytes()).unwrap();
        gz.finish().unwrap()
    };
    let block = member(&format!("c\t{}\n", "3".repeat(200)));
    fs::write(&s, [&member("a\t1\n")[..], &block[..40]].concat()).unwrap();
    let (_unread, to) = full_pipe();
    let mut set = tsvz();
    set.arg("set").arg(&s).args(["b", "2"]).stderr(to);
    let mut waits = set.spawn().unwrap();
    // (a byte of the block each 100 ms for 6 s, so that the command goes on waiting, and says so after 5)
    let mut grows = fs::File::options().append(true).open(&s).unwrap();
    for byte in &block[40..100] {
        std::thread::sleep(Duration::from_millis(100));
        grows.write_all(&[*byte]).unwrap();
    }
    assert!(waits.try_wait().unwrap().is_none(), "it did not wait");
    grows.write_all(&block[100..]).unwrap();
    assert!(
        ends_within(&mut waits, Duration::from_secs(30)),
        "it stood at its message"
    );
    assert!(waits.wait().unwrap().success());
    let (code, rows, said) = cli(dir.path(), &["get", "s.tsvz.gz", "b"], b"");
    assert_eq!((code, rows.as_str(), said.as_str()), (0, "b\t2\n", ""));
}

/// A shim for `LD_PRELOAD`: the first write to `FULL_FILE` gets half of its bytes in, behind those of `FULL_ROW`, which another program adds just then; no later one finds room.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const FULL_DISK: &str = r#"#define _GNU_SOURCE
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
ssize_t write(int fd, const void *b, size_t n) {
	static int calls;
	struct stat it, now;
	if (fd > 2 && !stat(getenv("FULL_FILE"), &it) && !fstat(fd, &now) && it.st_ino == now.st_ino && it.st_dev == now.st_dev) {
		const char *row = getenv("FULL_ROW");
		if (calls++) { errno = ENOSPC; return -1; }
		if (syscall(SYS_write, fd, row, strlen(row)) < 0) return -1;
		n /= 2;
	}
	return syscall(SYS_write, fd, b, n);
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn an_append_on_a_full_disk_cuts_off_its_own_bytes_alone() {
    // It cut the part back to where it was before the write: what a program that takes no lock had added just then went with it.
    let dir = tempfile::tempdir().unwrap();
    let so = shim(dir.path(), FULL_DISK);
    let s = store(dir.path(), "a\t1\n");
    let mut command = tsvz();
    command.arg("set").arg(&s).args(["mine", "22222222"]);
    command.env("LD_PRELOAD", &so).env("FULL_FILE", &s);
    let out = command.env("FULL_ROW", "w\t1\n").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let left = fs::read_to_string(&s).unwrap();
    assert_eq!(left, "a\t1\nw\t1\n", "{}", text(&out.stderr));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn an_old_refusal_of_a_network_share_fails_no_later_write() {
    // A share whose server was away for a moment goes on answering every close with the error of what it lost then,
    // until a sync has taken it: each `set` from that host was cut back, and those that a server had answered too.
    let dir = tempfile::tempdir().unwrap();
    let so = shim(dir.path(), REFUSED_UNTIL_SYNCED);
    let run = |refusals: &str, key: &str| {
        let mut command = tsvz();
        command.current_dir(dir.path());
        command.args(["set", "s.tsvz", key, "1"]);
        command.env("LD_PRELOAD", &so).env("REFUSED", "/s.tsvz");
        let done = command.env("REFUSALS", refusals).output().unwrap();
        (done.status.code(), text(&done.stderr))
    };
    let s = store(dir.path(), "a\t1\n");
    assert_eq!(run("1", "b"), (Some(0), String::new()), "an old one");
    // One of this write fails it, and no more is said than that: it was cut back.
    let (code, said) = run("2", "c");
    assert_eq!(code, Some(1), "{said}");
    assert!(!said.contains("could not be cut back"), "{said}");
    assert_eq!(fs::read(&s).unwrap(), b"a\t1\nb\t1\n");
    let env = [
        ("LD_PRELOAD", so.as_path()),
        ("REFUSED", Path::new("/s.tsvz")),
        ("REFUSALS", Path::new("1")),
    ];
    let served = Served::start_with(&s, &["-q"], &env);
    assert_eq!(ask(&s, "set\td\t1").status, 0);
    let (code, _, said) = cli(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!((code, said.as_str()), (0, ""));
    assert_eq!(served.stderr(), "");
    assert_eq!(fs::read(&s).unwrap(), b"a\t1\nb\t1\nd\t1\n");
}

/// A shim for `LD_PRELOAD`: an open of a path that ends in `HANG_AT` creates the file `HANG_MARK`
/// names, then waits for a signal, as an open on a hard-mounted file system whose server is down
/// waits (a signal whose default action ends the process ends it; a blocked one does not).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const HANG_AT_AN_OPEN: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
static void hang(const char *path, int flags) {
    const char *end = getenv("HANG_AT");
    size_t n = strlen(path), e = end ? strlen(end) : 0;
    const char *mark = getenv("HANG_MARK");
    if (getenv("HANG_WRITE") && (flags & O_ACCMODE) == O_RDONLY) return;
    if (mark && e && n >= e && strcmp(path + n - e, end) == 0) {
        close(creat(mark, 0600));
        for (;;) pause();
    }
}
#define HOOK(name) int name(const char *path, int flags, ...) { \
    static int (*real)(const char *, int, ...); \
    if (!real) real = (int (*)(const char *, int, ...))dlsym(RTLD_NEXT, #name); \
    va_list ap; va_start(ap, flags); int mode = va_arg(ap, int); va_end(ap); \
    hang(path, flags); \
    return real(path, flags, mode); \
}
HOOK(open)
HOOK(open64)
"#;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_serve_that_has_not_begun_to_serve_ends_on_a_signal() {
    // No signal is blocked before the pointer file is taken, on the command line's path too: a `serve` whose
    // first access to it hangs ends on SIGTERM (0.2.2's second fix round blocked them in the command line, and
    // the whole suite passed). Nor while it reads its store, which took seconds for a large one, in which a Ctrl-C
    // did nothing: it is read before. std opens files through glibc's `open64`.
    // At `.serve`: at the look at the pointer file, and at the first open to write it, which is the take of it.
    for (at, write) in [(".serve", false), (".serve", true), ("s.tsvz", false)] {
        ends_on_a_signal_while_it_hangs(at, write);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn ends_on_a_signal_while_it_hangs(at: &str, write: bool) {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let so = shim(dir.path(), HANG_AT_AN_OPEN);
    let s = store(dir.path(), "a\t1\n");
    let mark = dir.path().join("hanging");
    let stderr = dir.path().join("serve-stderr");
    let child = tsvz()
        .arg("serve")
        .arg(&s)
        .env("LD_PRELOAD", &so)
        .env("HANG_MARK", &mark)
        .env("HANG_AT", at)
        .envs(write.then_some(("HANG_WRITE", "1")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let mut served = Served { child, stderr }; // killed, should the test fail
    let deadline = Instant::now() + Duration::from_secs(10);
    while !mark.exists() {
        if let Some(status) = served.child.try_wait().unwrap() {
            panic!("serve exited {status}: {}", served.stderr());
        }
        assert!(
            Instant::now() < deadline,
            "serve never opened {at} through open or open64"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    served.signal(libc::SIGTERM);
    // A process that takes the signal ends within milliseconds; 5 s is for a busy host.
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = served.child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        status.map(|s| s.signal()),
        Some(Some(libc::SIGTERM)),
        "SIGTERM was blocked while the open of {at} hung"
    );
    assert!(
        !pointer::path_of(&s).exists(),
        "{at}: nothing is left behind"
    );
}

#[test]
fn a_second_serve_exits_1_and_the_first_keeps_serving() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "k\tv\n");
    let _served = Served::start(&s, &[]);
    // It ends, should it serve: the test then fails, and does not hang.
    let second = ["--x-idle-timeout", "5", "serve", "s.tsvz"];
    let second = run(dir.path(), &second, b"");
    assert_eq!(second.status.code(), Some(1));
    assert!(
        text(&second.stderr).contains("already served by pid"),
        "{}",
        text(&second.stderr)
    );
    assert_eq!(ask(&s, "len").lines, ["1"]);
}

#[test]
fn signals_stop_the_handler_cleanly() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), "");
        let mut served = Served::start(&s, &[]);
        let mut conn = connect(&s).unwrap();
        for i in 0..50 {
            assert_eq!(
                send(&mut conn, format!("set\tk{i}\tv\n").as_bytes()).status,
                0
            );
        }
        served.signal(signal);
        assert_eq!(served.wait(), 0, "signal {signal}: {}", served.stderr());
        assert!(!pointer::path_of(&s).exists(), "signal {signal}");
        assert_eq!(
            fs::read_to_string(&s).unwrap().lines().count(),
            50,
            "signal {signal}"
        );
    }
}

/// Ctrl-C while a `popitem` takes its job out of a list, at one of its syncs: that job is out of the list, and only the message says which it was. Not where it is
/// put back, nor where the program does not end by it: one that ignores the signal, or was begun with it held back.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_pop_that_is_interrupted_names_its_job_where_that_is_out_of_the_list() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let tools = tempfile::tempdir().unwrap();
    let jobs: String = (0..1500).map(|i| format!("job{i}\n")).collect();
    let run = |args: &[&str], at: usize, fails: bool, ignored: bool, held: bool| {
        // (the list's own syncs: on btrfs, ZFS and a share a trial for room, in a file beside it, is synced first, and a failure of that is passed over)
        let source = format!(
            "#include <errno.h>\n#include <signal.h>\n#include <stdio.h>\n#include <string.h>\n#include <unistd.h>\nint fsync(int fd) {{ static int n; char of[32], name[4096]; snprintf(of, sizeof of, \"/proc/self/fd/%d\", fd); ssize_t len = readlink(of, name, sizeof name - 1); name[len < 0 ? 0 : len] = 0; if (strstr(name, \".tsvz-room-\") || ++n != {at}) return 0; kill(getpid(), SIGINT); errno = EIO; return {}; }}\n",
            -i32::from(fails)
        );
        let so = shim(tools.path(), &source);
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("jobs.tsv");
        fs::write(&list, &jobs).unwrap();
        let mut pop = tsvz();
        pop.current_dir(dir.path())
            .args(args)
            .env("LD_PRELOAD", &so);
        if ignored {
            // SAFETY: signal may be called between fork and exec.
            unsafe {
                pop.pre_exec(|| {
                    libc::signal(libc::SIGINT, libc::SIG_IGN);
                    Ok(())
                })
            };
        }
        if held {
            // SAFETY: these calls may be made between fork and exec.
            unsafe {
                pop.pre_exec(|| {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigaddset(&mut set, libc::SIGINT);
                    libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                    Ok(())
                })
            };
        }
        let out = pop.output().unwrap();
        let there = fs::read_to_string(&list).unwrap().contains("job0\n");
        (out.status, text(&out.stdout), text(&out.stderr), there)
    };
    let first = &["popitem", "jobs.tsv", "first"][..];
    let said = "tsvz: jobs.tsv: interrupted (job0 was not given, but can be out of the file)\n";
    for at in 1..4 {
        let (status, out, err, there) = run(first, at, false, false, false);
        assert_eq!(status.signal(), Some(libc::SIGINT), "{at}: {err}");
        assert_eq!((&*out, &*err, there), ("", said, false), "{at}");
        let (status, out, err, there) = run(first, at, false, true, false);
        assert_eq!((status.code(), &*out), (Some(0), "job0\n"), "{at}: {err}");
        assert_eq!((&*err, there), ("", false), "{at}");
        let (status, out, err, there) = run(first, at, false, false, true);
        assert_eq!((status.code(), &*out), (Some(0), "job0\n"), "{at}: {err}");
        assert_eq!((&*err, there), ("", false), "{at}");
    }
    let (status, out, err, there) = run(first, 1, true, false, false);
    assert_eq!(status.signal(), Some(libc::SIGINT), "{err}");
    assert_eq!((&*out, &*err, there), ("", "", true));
    let (_, out, err, there) = run(&["delete", "jobs.tsv", "job0"], 1, false, false, false);
    assert_eq!((&*out, &*err, there), ("", "", false));
}

/// Nor does the first process of a container say so: the kernel drops a signal that it does not handle, and the job is given.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_pop_that_is_process_1_says_nothing_of_its_job_as_a_ctrl_c_does_not_end_it() {
    let tools = tempfile::tempdir().unwrap();
    let so = shim(
        tools.path(),
        "#include <signal.h>\n#include <unistd.h>\nint fsync(int fd) { static int n; if (++n == 1) kill(getpid(), SIGINT); return 0; }\n",
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("jobs.tsv"), "job0\njob1\n").unwrap();
    // (in a user namespace of its own, where a user who is not root can have a PID namespace too)
    let as_first = |args: &[&str]| {
        let mut first = Command::new("unshare");
        first.args(["-U", "-r", "-p", "-f"]).args(args);
        first
            .current_dir(dir.path())
            .env("LD_PRELOAD", &so)
            .output()
    };
    if !as_first(&["true"]).is_ok_and(|done| done.status.success()) {
        eprintln!("skipped: no user and PID namespaces here");
        return;
    }
    let out = as_first(&[env!("CARGO_BIN_EXE_tsvz"), "popitem", "jobs.tsv", "first"]).unwrap();
    let got = (out.status.code(), text(&out.stdout), text(&out.stderr));
    assert_eq!(got, (Some(0), "job0\n".to_string(), String::new()));
}

/// An NFSv3 mount whose lock service does not run refuses each lock: the write fails, and says what ends that.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_write_whose_lock_is_refused_says_what_ends_that() {
    let tools = tempfile::tempdir().unwrap();
    let refuses = |name: &str| {
        format!(
            "int {name}(int fd, int cmd, ...) {{ va_list more; va_start(more, cmd); void *arg = va_arg(more, void *); va_end(more);\n\tif (cmd == 37 || cmd == 38 || cmd == F_SETLK || cmd == F_SETLKW) {{ errno = ENOLCK; return -1; }}\n\tint (*real)(int, int, ...) = dlsym(RTLD_NEXT, \"{name}\"); return real(fd, cmd, arg); }}\n"
        )
    };
    let head = "#define _GNU_SOURCE\n#include <dlfcn.h>\n#include <errno.h>\n#include <fcntl.h>\n#include <stdarg.h>\n";
    let so = shim(
        tools.path(),
        &(head.to_string() + &refuses("fcntl") + &refuses("fcntl64")),
    );
    for (name, begun, args) in [
        ("s.tsvz", "a\t1\na\t2\n", &["set", "s.tsvz", "b", "1"][..]),
        ("s.tsvz", "a\t1\na\t2\n", &["scrub", "s.tsvz"]),
        ("s.tsvz", "a\t1\na\t2\n", &["pop", "s.tsvz", "a"]),
        ("jobs.tsv", "job1\njob2\n", &["popitem", "jobs.tsv"]),
        ("jobs.tsv", "job1\njob2\n", &["delete", "jobs.tsv", "job1"]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(name), begun).unwrap();
        let mut run = tsvz();
        run.current_dir(dir.path()).args(args);
        let out = run.env("LD_PRELOAD", &so).output().unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(out.stdout.is_empty(), "{args:?}");
        for part in [
            "No locks available",
            "`systemctl start rpc-statd`",
            "`nolock`",
        ] {
            assert!(err.contains(part), "{args:?}: {err}");
        }
        let kept = err.contains("(job2 was not given, and is in the file)");
        assert_eq!(kept, args[0] == "popitem", "{args:?}: {err}");
        assert_eq!(err.lines().count(), 1, "{args:?}: {err}");
        let left = fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(left, begun, "{args:?}");
    }
}

#[test]
fn a_write_that_waits_long_for_a_lock_says_so_once_and_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let file = fs::File::options().read(true).write(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&file).unwrap();
    let mut set = tsvz();
    set.arg("set").arg(&s).args(["b", "2"]);
    let (told, begun) = (dir.path().join("told"), Instant::now());
    let heard = || fs::read_to_string(&told).unwrap();
    let to = fs::File::create(&told).unwrap();
    let mut waits = set.stderr(to).spawn().unwrap();
    while !heard().ends_with('\n') && begun.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(begun.elapsed() >= Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(500)); // (it says so once)
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\n");
    drop(held);
    let done = waits.wait().unwrap();
    let err = heard();
    assert!(done.success(), "{err}");
    let said = format!(
        "tsvz: {}: waiting for its lock for 5 s now, and still waiting: ",
        s.display()
    );
    assert!(err.starts_with(&said) && err.lines().count() == 1, "{err}");
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\nb\t2\n");
}

/// A pipe that nobody reads, filled, so that a write to it does not end (`2>&1 | less`): its read end, which has to stay open that long, and the
/// write end.
fn full_pipe() -> (fs::File, fs::File) {
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut fds = [0; 2];
    // SAFETY: pipe writes the two descriptors, each of which a `File` takes over.
    let (unread, to) = unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        (fs::File::from_raw_fd(fds[0]), fs::File::from_raw_fd(fds[1]))
    };
    // SAFETY: these calls only use the descriptors.
    let flags = |fd, flag, value: libc::c_int| unsafe { libc::fcntl(fd, flag, value) };
    flags(unread.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    flags(to.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    flags(to.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
    let page = [b'x'; 4096];
    while (&to).write(&page).is_ok() {}
    while (&to).write(&page[..1]).is_ok() {}
    flags(to.as_raw_fd(), libc::F_SETFL, 0);
    (unread, to)
}

/// Whether `child` ends within `time`; it is killed else.
fn ends_within(child: &mut Child, time: Duration) -> bool {
    let deadline = Instant::now() + time;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// What a command says of a long wait, on a standard error that nobody reads, does not keep the lock that it then has.
#[test]
fn a_command_that_waited_and_cannot_say_so_still_lets_the_lock_go() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let file = fs::File::options().read(true).write(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&file).unwrap();
    let (_unread, to) = full_pipe();
    let mut waits = tsvz()
        .arg("set")
        .arg(&s)
        .args(["b", "2"])
        .stderr(to)
        .spawn()
        .unwrap();
    // (past the 5 s after which it says so)
    std::thread::sleep(Duration::from_secs(7));
    // The thread that says it takes no signal: a Ctrl-C during the rewrite that comes later would end the program through it.
    #[cfg(target_os = "linux")]
    {
        let main = waits.id();
        let others = fs::read_dir(format!("/proc/{main}/task"))
            .unwrap()
            .map(|task| task.unwrap().path())
            .filter(|task| !task.ends_with(main.to_string()))
            .map(|task| fs::read_to_string(task.join("status")).unwrap())
            .collect::<Vec<_>>();
        assert!(!others.is_empty());
        for status in others {
            let held = status.lines().find_map(|l| l.strip_prefix("SigBlk:"));
            let held = u64::from_str_radix(held.unwrap().trim(), 16).unwrap();
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                assert!(held & (1 << (signal - 1)) != 0, "{signal}: {status}");
            }
        }
    }
    drop(held);
    assert!(ends_within(&mut waits, Duration::from_secs(60)));
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\nb\t2\n");
}

/// Nor does it end a command whose standard error's reader has gone (`2>&1 | head`, an `ssh` that was cut off): the row is written.
#[test]
fn a_command_that_waited_and_has_nobody_to_say_so_to_still_writes() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let file = fs::File::options().read(true).write(true).open(&s).unwrap();
    let held = tsvz::lock::lock(&file).unwrap();
    let (unread, to) = full_pipe();
    drop(unread);
    let mut waits = tsvz()
        .arg("set")
        .arg(&s)
        .args(["b", "2"])
        .stderr(to)
        .spawn()
        .unwrap();
    // (past the 5 s after which it says so)
    std::thread::sleep(Duration::from_secs(7));
    drop(held);
    let done = waits.wait().unwrap();
    assert!(done.success(), "{done}");
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\nb\t2\n");
}

/// What a read under the lock warns of is said once the lock is gone: on a standard error that nobody reads that can stand still, and others waited as long.
#[test]
fn a_command_that_cannot_say_its_warnings_keeps_no_lock() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("jobs.tsv");
    // (a `delete` from a list of one column reads it under its lock, and warns of each line that is not UTF-8)
    let odd: Vec<u8> = (0..50)
        .flat_map(|i| [&b"x\xff"[..], format!("{i}\n").as_bytes()].concat())
        .collect();
    fs::write(&list, [b"job0\n", &odd[..]].concat()).unwrap();
    let (_unread, to) = full_pipe();
    let command = |args: &[&str]| {
        let mut command = tsvz();
        command.current_dir(dir.path()).args(args);
        command
    };
    let mut first = command(&["delete", "jobs.tsv", "job0"])
        .stderr(to)
        .spawn()
        .unwrap();
    let begun = Instant::now();
    while fs::read(&list).unwrap().starts_with(b"job0") && begun.elapsed() < Duration::from_secs(60)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !fs::read(&list).unwrap().starts_with(b"job0"),
        "the job is still there"
    );
    let mut second = command(&["append", "jobs.tsv", "job1"]).spawn().unwrap();
    let went_on = ends_within(&mut second, Duration::from_secs(60));
    // (it stands still at its own pipe alone, and all of its warnings are to come)
    assert!(first.try_wait().unwrap().is_none());
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(went_on);
    let said = text(
        &command(&["delete", "jobs.tsv", "job1"])
            .output()
            .unwrap()
            .stderr,
    );
    assert_eq!(said.lines().count(), 50, "{said}");
}

/// Nor does it keep the row of a `pop`, which is out of the file by then: that is printed first, also where a handler took it.
#[test]
fn a_pop_that_cannot_say_its_warnings_prints_its_row_first() {
    for (name, rows, odd, row, after) in [
        (
            "jobs.tsv",
            "job0\njob1\n",
            &b"x\xff\n"[..],
            "job0\n",
            &b"job1\nx\xff\n"[..],
        ),
        (
            "s.tsvz",
            "job0\t1\njob1\t2\n",
            b"x\xff\t1\n",
            "job0\t1\n",
            b"job0\t1\njob1\t2\nx\xff\t1\njob0\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (p, out) = (dir.path().join(name), dir.path().join("out"));
        fs::write(&p, rows).unwrap();
        let _served = (name == "s.tsvz").then(|| Served::start(&p, &[]));
        let mut more = fs::File::options().append(true).open(&p).unwrap();
        more.write_all(odd).unwrap();
        drop(more);
        let (_unread, to) = full_pipe();
        let mut pop = tsvz()
            .current_dir(dir.path())
            .args(["--format", "records", "popitem", name, "first"])
            .stdout(fs::File::create(&out).unwrap())
            .stderr(to)
            .spawn()
            .unwrap();
        let begun = Instant::now();
        let printed = || fs::read_to_string(&out).unwrap() == row;
        while !printed() && begun.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(printed(), "{name}: the job is not printed");
        // (it stands still at its own pipe)
        assert!(pop.try_wait().unwrap().is_none(), "{name}");
        pop.kill().unwrap();
        pop.wait().unwrap();
        // (a handler can write a moment after its answer)
        while fs::read(&p).unwrap() != after && begun.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read(&p).unwrap(), after, "{name}");
    }
}

/// What a `popitem` that a signal ends says of its job, on a standard error that nobody reads, keeps no lock: other workers go on.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn an_interrupted_pop_that_cannot_say_its_job_keeps_no_lock() {
    let tools = tempfile::tempdir().unwrap();
    let so = shim(
        tools.path(),
        "#include <signal.h>\n#include <unistd.h>\nint fsync(int fd) { static int n; if (++n == 1) kill(getpid(), SIGINT); return 0; }\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("jobs.tsv");
    fs::write(&list, "job0\njob1\njob2\n").unwrap();
    let (_unread, to) = full_pipe();
    let pop = |args: &[&str]| {
        let mut pop = tsvz();
        pop.current_dir(dir.path()).args(args);
        pop
    };
    let mut first = pop(&["popitem", "jobs.tsv", "first"])
        .env("LD_PRELOAD", &so)
        .stdout(Stdio::null())
        .stderr(to)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while fs::read_to_string(&list).unwrap().contains("job0\n") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500)); // (it is at its message now)
    let mut second = pop(&["popitem", "jobs.tsv"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let went = ends_within(&mut second, Duration::from_secs(10));
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(went);
    assert_eq!(fs::read_to_string(&list).unwrap(), "job1\n");
}

#[test]
fn an_idle_handler_stops_after_its_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "");
    let mut served = Served::start(&s, &["--x-idle-timeout", "0.5"]);
    assert_eq!(served.wait(), 0);
    assert!(served.stderr().contains("idle"), "{}", served.stderr());
}

#[test]
fn a_signal_stops_the_handler_which_says_why_once() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "");
    let mut served = Served::start(&s, &["--x-idle-timeout", "3600"]);
    served.signal(libc::SIGTERM);
    assert_eq!(served.wait(), 0);
    let err = served.stderr();
    let why = err
        .find("signal 15; stopping")
        .unwrap_or_else(|| panic!("{err}"));
    assert!(why < err.find("stopped serving").unwrap(), "{err}");
    assert_eq!(err.matches("; stopping").count(), 1, "{err}");
}

#[test]
fn the_socket_is_private_unless_widened() {
    let mode_of = |s: &Path| {
        let info = pointer::lookup(s).unwrap().unwrap();
        let socket = PathBuf::from(&info.address["unix:".len()..]);
        let dir = fs::metadata(socket.parent().unwrap()).unwrap();
        let sock = fs::metadata(&socket).unwrap();
        (sock.mode() & 0o777, dir.mode() & 0o777, sock.gid())
    };
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "");
    {
        let _served = Served::start(&s, &[]);
        let (sock, d, _) = mode_of(&s);
        assert_eq!((sock, d), (0o600, 0o700));
    }
    {
        let _served = Served::start(&s, &["--x-mode", "666"]);
        let (sock, d, _) = mode_of(&s);
        assert_eq!((sock, d), (0o666, 0o711));
    }
    // SAFETY: getegid only reads the process's group id.
    let gid = unsafe { libc::getegid() };
    {
        let _served = Served::start(&s, &["--x-group", &gid.to_string()]);
        let (sock, d, g) = mode_of(&s);
        assert_eq!((sock, d, g), (0o660, 0o710, gid));
    }
    let bad = [
        "--x-idle-timeout",
        "5",
        "serve",
        "s.tsvz",
        "--x-mode",
        "999",
    ];
    let bad = run(dir.path(), &bad, b"");
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn serve_takes_a_strict_store_and_stop_needs_a_handler() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("s.tsv"), "k\tv\n").unwrap();
    let loose = run(
        dir.path(),
        &["--x-idle-timeout", "5", "serve", "s.tsv"],
        b"",
    );
    assert_eq!(loose.status.code(), Some(1));
    assert!(
        text(&loose.stderr).contains("strict"),
        "{}",
        text(&loose.stderr)
    );
    assert!(!dir.path().join("s.tsv.serve").exists());
    store(dir.path(), "");
    let stop = run(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(stop.status.code(), Some(1));
    assert!(!text(&stop.stderr).is_empty());
}

#[test]
fn a_stop_says_what_the_handler_warns_of() {
    // TSVZ.py's handler answers #0 with a warning when a batch of writes it had acknowledged failed
    // (0.2.5's stop said nothing and exited 0).
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "k\tv\n");
    let (listener, held) = stand_in_handler(dir.path(), &s);
    let at = pointer::path_of(&s);
    let handler = std::thread::spawn(move || {
        let mut conn = accept_within_10s(&listener);
        let mut request = String::new();
        BufReader::new(&conn).read_line(&mut request).unwrap();
        conn.write_all(b"#!\twrites are failing (disk full)\n#0\n")
            .unwrap();
        fs::remove_file(at).unwrap(); // stopped
        drop(held);
    });
    let (code, _, said) = cli(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("writes are failing (disk full)"), "{said}");
    handler.join().unwrap();
}

#[test]
fn a_bulk_request_cut_off_before_its_end_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "");
    let _served = Served::start(&s, &[]);
    let mut conn = connect(&s).unwrap();
    conn.write_all(b"set\t-\na\t1\nb\t2\n").unwrap();
    drop(conn);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(ask(&s, "len").lines, ["0"]);
    assert_eq!(fs::read(&s).unwrap(), b"");
}

#[test]
fn one_connection_carries_many_requests_including_bad_ones() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\tx\n");
    let _served = Served::start(&s, &[]);
    let mut conn = connect(&s).unwrap();
    assert_eq!(send(&mut conn, b"get\n").status, 2);
    assert_eq!(send(&mut conn, b"bogus\tk\n").status, 2);
    assert_eq!(send(&mut conn, b"len\r\n").lines, ["1"]);
    let big = "x".repeat((1 << 20) - 16);
    assert_eq!(
        send(&mut conn, format!("set\tbig\t{big}\n").as_bytes()).status,
        0
    );
    let r = send(&mut conn, b"get\tbig\n");
    assert_eq!(r.lines, [format!("big\t{big}")]);
    assert_eq!(send(&mut conn, b"set\t-\nb\t2\n#\n").status, 0);
    assert_eq!(send(&mut conn, b"keys\n").lines, ["a", "big", "b"]);
}

#[test]
fn a_stop_after_an_acknowledged_write_was_lost_fails_and_so_does_serve() {
    // A write answered before it was made (no `--x-written`), whose batch then fails: the stop
    // cannot make it durable, so it answers 1 and says why, and `serve` ends with status 1 (0.2.1
    // answered #0 and ended with 0).
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let mut served = Served::start(&s, &[]);
    // A directory where the part was: every append fails, even as root.
    fs::remove_file(&s).unwrap();
    fs::create_dir(&s).unwrap();
    assert_eq!(ask(&s, "set\tc\t3").status, 0, "answered before it is made");
    let (code, _, err) = cli(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("were lost"), "{err}");
    assert_eq!(served.wait(), 1, "{}", served.stderr());
    assert!(served.stderr().contains("were lost"), "{}", served.stderr());
}

#[cfg(all(target_os = "linux", feature = "xz"))]
#[test]
fn a_handler_without_memory_for_a_member_fails_the_read_and_goes_on() {
    // Another program appends a member whose decoder asks for 64 MiB (`xz -9`) where the handler may take 32
    // more: 0.2.11 ended there, and before that the member counted as damaged, which a scrub leaves out.
    let mut options = liblzma::stream::LzmaOptions::new_preset(1).unwrap();
    options.dict_size(64 << 20);
    let mut filters = liblzma::stream::Filters::new();
    filters.lzma2(&options);
    let check = liblzma::stream::Check::Crc64;
    let stream = liblzma::stream::Stream::new_stream_encoder(&filters, check).unwrap();
    let mut large = liblzma::write::XzEncoder::new_stream(Vec::new(), stream);
    large.write_all(b"large\t1\n").unwrap();
    let small = tsvz::codec::encode_member(tsvz::Codec::Xz, b"a\t1\n").unwrap();

    let dir = tempfile::tempdir().unwrap();
    let s = dir.path().join("s.tsvz.xz");
    fs::write(&s, &small).unwrap();
    let mut served = Served::start(&s, &[]);
    assert_eq!(ask(&s, "get\ta").lines, ["a\t1"]);
    let pid = served.child.id();
    let limit = |bytes: u64| {
        let limit = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: libc::RLIM_INFINITY,
        };
        // SAFETY: it only reads `limit`, and sets the limit of the child, which is still ours to reap.
        let set =
            unsafe { libc::prlimit(pid as i32, libc::RLIMIT_AS, &limit, std::ptr::null_mut()) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    };
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let size = status.lines().find_map(|l| l.strip_prefix("VmSize:"));
    let kib: u64 = size
        .unwrap()
        .trim()
        .trim_end_matches(" kB")
        .parse()
        .unwrap();
    limit((kib + (32 << 10)) << 10);
    fs::write(&s, [small, large.finish().unwrap()].concat()).unwrap();
    let part = fs::read(&s).unwrap();
    for _ in 0..2 {
        let read = ask(&s, "len");
        assert_eq!((read.status, &read.lines[..]), (1, &["1".into()][..]));
        let said = read.diagnostics.concat();
        assert!(said.contains("out of memory"), "{read:?}");
    }
    let scrub = ask(&s, "scrub");
    assert_eq!((scrub.status, scrub.message.as_str()), (1, "out of memory"));
    assert!(fs::read(&s).unwrap() == part, "the scrub left it alone");
    assert_eq!(ask(&s, "--x-written\tset\tb\t2").status, 0);
    limit(libc::RLIM_INFINITY);
    assert_eq!(ask(&s, "keys").lines, ["a", "large", "b"]);
    assert_eq!(ask(&s, "stop").status, 0);
    assert_eq!(served.wait(), 0, "{}", served.stderr());
}

#[test]
fn a_stale_pointer_is_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "k\tv\n");
    let p = pointer::path_of(&s);
    fs::write(
        &p,
        format!(
            "tsvz-handler\t1\naddress\tunix:{}\nhost\t{}\npid\t999999999\n",
            dir.path().join("gone.sock").display(),
            pointer::hostname()
        ),
    )
    .unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    let _served = Served::start(&s, &[]);
    assert_eq!(ask(&s, "len").lines, ["1"]);
}

/// A shim for `LD_PRELOAD` with two rules of network mounts. NFS: an exclusive `flock` needs a
/// descriptor open for writing, and says EBADF without (flock(2)). SMB: a removed file keeps its
/// name while it is open, so here the pointer file that was removed cannot be made anew till then.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const NETWORK_MOUNT: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>
static ino_t removed; /* the pointer file that was removed */
int flock(int fd, int op) {
    static int (*real)(int, int);
    if (!real) real = (int (*)(int, int))dlsym(RTLD_NEXT, "flock");
    if (op & LOCK_EX && (fcntl(fd, F_GETFL) & O_ACCMODE) == O_RDONLY) {
        errno = EBADF;
        return -1;
    }
    return real(fd, op);
}
int unlink(const char *path) {
    static int (*real)(const char *);
    if (!real) real = (int (*)(const char *))dlsym(RTLD_NEXT, "unlink");
    struct stat st;
    size_t n = strlen(path);
    if (n >= 6 && strcmp(path + n - 6, ".serve") == 0 && stat(path, &st) == 0) removed = st.st_ino;
    return real(path);
}
int open64(const char *path, int flags, ...) {
    static int (*real)(const char *, int, ...);
    if (!real) real = (int (*)(const char *, int, ...))dlsym(RTLD_NEXT, "open64");
    va_list ap; va_start(ap, flags); int mode = va_arg(ap, int); va_end(ap);
    struct stat st;
    for (int fd = 3; flags & O_EXCL && removed && fd < 1024; fd++)
        if (fstat(fd, &st) == 0 && st.st_ino == removed && st.st_nlink == 0) {
            errno = EEXIST;
            return -1;
        }
    return real(path, flags, mode);
}
"#;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_stale_pointer_file_is_taken_over_at_once_on_a_network_mount() {
    // 0.2.5 opened the old file for reading and held it open while it made the new one: after a
    // kill `serve` refused, on NFS with "Bad file descriptor" until the file was deleted (and a
    // second `serve` beside a live handler said the same), on SMB with "already served" once.
    let dir = tempfile::tempdir().unwrap();
    let so = shim(dir.path(), NETWORK_MOUNT);
    let s = store(dir.path(), "k\tv\n");
    let mount = [("LD_PRELOAD", so.as_path())];
    let mut killed = Served::start_with(&s, &[], &mount);
    killed.signal(libc::SIGKILL);
    assert_eq!(killed.wait(), -1, "killed");
    let _next = Served::start_with(&s, &[], &mount); // it takes over
    let second = tsvz()
        .args(["--x-idle-timeout", "5", "serve"]) // ends, should it serve
        .arg(&s)
        .envs(mount)
        .output()
        .unwrap();
    let said = text(&second.stderr);
    assert_eq!(second.status.code(), Some(1), "{said}");
    assert!(said.contains("already served by pid"), "{said}");
}

#[test]
fn a_serve_that_takes_over_from_a_killed_one_removes_the_socket_it_left() {
    // A handler killed (SIGKILL) runs no clean-up: its socket and the directory made for it stay,
    // until the next `serve` of the store takes over its pointer file (0.2.3 left them for good).
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "k\tv\n");
    let mut killed = Served::start(&s, &[]);
    let info = pointer::lookup(&s).unwrap().unwrap();
    let socket = PathBuf::from(&info.address["unix:".len()..]);
    killed.signal(libc::SIGKILL);
    assert_eq!(killed.wait(), -1, "killed");
    assert!(socket.exists(), "left by the handler that was killed");
    let mut next = Served::start(&s, &[]);
    assert!(
        !socket.parent().unwrap().exists(),
        "the socket directory is removed"
    );
    assert_eq!(ask(&s, "len").lines, ["1"]);
    let stop = run(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(stop.status.code(), Some(0), "{}", text(&stop.stderr));
    assert_eq!(next.wait(), 0, "{}", next.stderr());
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn the_rust_client_speaks_to_a_handler() {
    use tsvz::handler::Client;
    use tsvz::{Error, Record};
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n#_defaults_#\td\n");
    let mut served = Served::start(&s, &[]);
    let mut c = Client::connect(&s).unwrap().sync(true);
    let data = |k: &str, v: &str| Record::Data {
        key: k.into(),
        values: vec![v.into()],
    };
    c.set(&[data("#k", "x\ty")]).unwrap();
    assert_eq!(c.get("#k").unwrap(), Some(strings(&["#k", "x\ty"])));
    assert_eq!(
        c.get("zz").unwrap(),
        None,
        "a missing key, even with defaults"
    );
    assert!(c.has("a").unwrap() && !c.has("zz").unwrap());
    assert_eq!(c.len().unwrap(), 2);
    assert_eq!(c.keys().unwrap(), strings(&["a", "#k"]));
    c.set(&[data("b", "2"), data("c", "3")]).unwrap();
    assert_eq!(c.pop("b").unwrap(), Some(strings(&["b", "2"])));
    assert_eq!(c.pop("b").unwrap(), None);
    assert_eq!(c.popitem(true).unwrap(), Some(strings(&["c", "3"])), "last");
    assert_eq!(
        c.popitem(false).unwrap(),
        Some(strings(&["a", "1"])),
        "first"
    );
    assert_eq!(c.setdefault("n", &["v"]).unwrap(), strings(&["n", "v"]));
    c.delete(&["n"]).unwrap();
    assert_eq!(c.read().unwrap(), [strings(&["#k", "x\ty"])]);
    assert!(c.verify().unwrap().is_empty());
    c.scrub().unwrap();
    assert_eq!(
        c.request(&["get"], None).unwrap().status,
        2,
        "raw requests keep their status"
    );
    match c.setdefault("k", &[]) {
        Err(Error::Handler { status: 2, .. }) => {}
        other => panic!("setdefault without a value: {other:?}"),
    }
    c.clear().unwrap();
    assert_eq!(c.len().unwrap(), 0);
    c.stop().unwrap();
    assert_eq!(served.wait(), 0);
    assert!(matches!(Client::connect(&s), Err(Error::NoHandler(_))));
}

#[test]
fn a_client_may_delete_and_set_the_key_that_stands_for_standard_input() {
    // `delete -` in the protocol means that record lines follow: the handler waited for them, the client
    // for its answer.
    use tsvz::Record;
    use tsvz::handler::Client;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "-\t1\na\t2\n");
    let _served = Served::start(&s, &[]);
    let connect = || {
        let c = Client::connect(&s).unwrap();
        c.timeout(Some(Duration::from_secs(10)))
    };
    let mut c = connect();
    c.delete(&["-"]).unwrap();
    assert_eq!(c.keys().unwrap(), ["a"]);
    let row = Record::Data {
        key: "-".into(),
        values: vec!["3".into()],
    };
    c.set(&[row]).unwrap();
    assert_eq!(c.keys().unwrap(), ["a", "-"]);
    c.set(&[Record::Tombstone { key: "-".into() }]).unwrap();
    assert_eq!(c.keys().unwrap(), ["a"]);
    assert_eq!(c.request(&["delete", "-"], None).unwrap().status, 0);
    assert_eq!(c.request(&["delete", "a"], None).unwrap().status, 0);
    assert_eq!(c.len().unwrap(), 0);
}

#[test]
fn a_byte_order_mark_that_begins_the_first_key_of_several_is_kept() {
    // The records of a request are no file: the handler took the mark off the first of them.
    use tsvz::Record;
    use tsvz::handler::Client;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let _served = Served::start(&s, &[]);
    let mut c = Client::connect(&s).unwrap();
    let row = |key: &str| Record::Data {
        key: key.into(),
        values: vec!["v".into()],
    };
    c.set(&[row("\u{feff}id"), row("\u{feff}b")]).unwrap();
    assert_eq!(c.keys().unwrap(), ["a", "\u{feff}id", "\u{feff}b"]);
}

/// `command` with at most `soft` files open, which it may raise to `hard`.
fn few_files(command: &mut Command, soft: u64, hard: u64) -> &mut Command {
    use std::os::unix::process::CommandExt;
    let limit = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: the closure runs in the forked child, before exec, and calls only setrlimit.
    unsafe {
        command.pre_exec(move || match libc::setrlimit(libc::RLIMIT_NOFILE, &limit) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        })
    }
}

#[test]
fn a_client_costs_the_handler_one_descriptor_and_it_opens_as_many_as_it_may() {
    // Three each: at 1,024 about the 340th client was closed unread, and its `set` exited 1 after 30 s.
    // And the limit in force is only where it starts: it may raise it to the hard one.
    for (soft, hard, clients) in [(64, 64, 40), (32, 256, 200)] {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), "a\t1\n");
        let _served = Served::start_as(&s, |serve| {
            few_files(serve, soft, hard);
        });
        let mut open: Vec<UnixStream> = (0..clients).map(|_| connect(&s).unwrap()).collect();
        // (asked through the last one first: a handler that has no descriptor left for it keeps a command waiting for good)
        assert_eq!(
            send(&mut open[clients - 1], b"len\n").lines,
            ["1"],
            "{clients}"
        );
        let started = Instant::now();
        let set = run(dir.path(), &["set", s.to_str().unwrap(), "b", "2"], b"");
        assert!(set.status.success(), "{clients}: {}", text(&set.stderr));
        assert!(started.elapsed() < Duration::from_secs(20), "{clients}");
        for conn in [0, clients - 1] {
            assert_eq!(send(&mut open[conn], b"get\tb\n").lines, ["b\t2"]);
        }
    }
}

#[test]
fn many_clients_at_once_all_get_their_answers() {
    use tsvz::handler::Client;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "");
    let _served = Served::start(&s, &[]);
    let threads: Vec<_> = (0..32)
        .map(|t| {
            let s = s.clone();
            std::thread::spawn(move || {
                let mut c = Client::connect(&s).unwrap();
                for i in 0..50 {
                    let key = format!("k{t}-{i}");
                    c.set(&[tsvz::Record::Data {
                        key: key.clone(),
                        values: vec![i.to_string()],
                    }])
                    .unwrap();
                    assert_eq!(c.get(&key).unwrap(), Some(vec![key, i.to_string()]));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(Client::connect(&s).unwrap().len().unwrap(), 32 * 50);
}

#[test]
fn a_client_whose_handler_dies_reports_the_request_as_lost() {
    use tsvz::handler::Client;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let mut served = Served::start(&s, &[]);
    let mut c = Client::connect(&s).unwrap();
    assert_eq!(c.len().unwrap(), 1);
    served.child.kill().unwrap();
    served.child.wait().unwrap();
    let err = c.len().unwrap_err();
    assert!(matches!(err, tsvz::Error::HandlerLost(_)), "{err:?}");
    assert!(err.to_string().contains("may or may not"), "{err}");
}

/// (exit status, stdout, stderr) of a command line run in `dir`.
fn cli(dir: &Path, args: &[&str], stdin: &[u8]) -> (i32, String, String) {
    let out = run(dir, args, stdin);
    (
        out.status.code().unwrap_or(-1),
        text(&out.stdout),
        text(&out.stderr),
    )
}

#[test]
fn routed_commands_print_what_the_files_give() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::write(
        d.join("s.csvz"),
        "#_defaults_#,d1,d2\n<#>h,v<lt>,x<sep>y\na,1\nb,2\n",
    )
    .unwrap();
    let _served = Served::start(&d.join("s.csvz"), &[]);
    let reads: &[&[&str]] = &[
        &["--format", "records", "read", "s.csvz"],
        &["--format", "table", "read", "s.csvz"],
        &["--format", "records", "get", "s.csvz", "a  ", "zz", "#h"],
        &["--format", "records", "has", "s.csvz", "b"],
        &["--format", "records", "has", "s.csvz", "zz"],
        &["--format", "records", "len", "s.csvz"],
        &["--format", "records", "keys", "s.csvz"],
    ];
    let same = |stage: &str| {
        for args in reads {
            let routed = cli(d, args, b"");
            let mut direct_args = vec!["--x-direct"];
            direct_args.extend_from_slice(args);
            let direct = cli(d, &direct_args, b"");
            assert_eq!(
                (routed.0, &routed.1),
                (direct.0, &direct.1),
                "{stage}: {args:?}: {}",
                routed.2
            );
        }
    };
    same("start");
    let (code, _, err) = cli(d, &["-v", "set", "s.csvz", "c", "3,4"], b"");
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("via the handler"), "{err}");
    same("set");
    assert_eq!(
        cli(d, &["set", "s.csvz", "-"], b"e,5\n#_defaults_#,n\nf,6\n").0,
        0
    );
    same("set -");
    assert_eq!(cli(d, &["delete", "s.csvz", "a", "zz"], b"").0, 0);
    assert_eq!(cli(d, &["delete", "s.csvz", "-"], b"e\n").0, 0);
    same("delete");
    let pop = cli(d, &["--format", "records", "pop", "s.csvz", "b"], b"");
    assert_eq!((pop.0, pop.1.as_str()), (0, "b,2,d2\n"));
    assert_eq!(cli(d, &["pop", "s.csvz", "b"], b"").0, 3);
    let item = cli(
        d,
        &["--format", "records", "popitem", "s.csvz", "first"],
        b"",
    );
    assert_eq!((item.0, item.1.as_str()), (0, "<#>h,v<lt>,x<sep>y\n"));
    let sd = cli(
        d,
        &["--format", "records", "setdefault", "s.csvz", "g", "7"],
        b"",
    );
    assert_eq!((sd.0, sd.1.as_str()), (0, "g,7,\n"));
    assert_eq!(
        cli(d, &["setdefault", "s.csvz", "#_defaults_#", "x"], b"").0,
        2
    );
    same("pop, popitem, setdefault");
    assert_eq!(cli(d, &["clear", "s.csvz"], b"").0, 0);
    same("clear");
    assert_eq!(cli(d, &["len", "s.csvz"], b"").1, "0\n");
}

#[test]
fn an_unreadable_part_reads_the_same_through_the_handler() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let s = store(d, "a\t1\n");
    std::os::unix::fs::symlink("s.tsvz.1", d.join("s.tsvz.1")).unwrap();
    fs::write(d.join("s.tsvz.2"), "b\t2\n").unwrap();
    let _served = Served::start(&s, &[]);
    let routed = cli(d, &["--format", "records", "read", "s.tsvz"], b"");
    assert_eq!((routed.0, routed.1.as_str()), (1, "a\t1\nb\t2\n"));
    assert!(routed.2.contains("s.tsvz.1"), "{}", routed.2);
    assert_eq!(cli(d, &["pop", "s.tsvz", "b"], b"").0, 1);
    assert_eq!(fs::read_to_string(d.join("s.tsvz.2")).unwrap(), "b\t2\n");
}

/// `file` with the bytes at `at` changed to `bytes`, as an editor or a script changes a value in
/// place (one that takes no lock).
fn change_in_place(file: &Path, at: u64, bytes: &[u8]) {
    use std::os::unix::fs::FileExt;
    let f = fs::OpenOptions::new().write(true).open(file).unwrap();
    f.write_all_at(bytes, at).unwrap();
}

#[test]
fn a_row_rewritten_in_place_before_an_append_is_answered_as_it_is_now() {
    // Another program changes an early row to a value as long, and appends one, between two
    // requests. 0.2.6 compared the last 4,096 bytes it had read, which were as before, and went on
    // with the old value for good.
    let dir = tempfile::tempdir().unwrap();
    for (name, d) in [("s.tsvz", '\t'), ("s.csvz", ',')] {
        let s = dir.path().join(name);
        let rows: String = (0..500).map(|i| format!("k{i:03}{d}old{i:07}\n")).collect();
        fs::write(&s, &rows).unwrap();
        let mut served = Served::start(&s, &[]);
        assert_eq!(ask(&s, "get\tk001").lines, ["k001\told0000001"]);
        assert_eq!(ask(&s, "--x-written\tset\town\t1").status, 0);
        assert_eq!(ask(&s, "len").lines, ["501"]);
        for (round, value) in ["new", "NEW"].iter().enumerate() {
            change_in_place(&s, 21, value.as_bytes());
            let mut f = fs::OpenOptions::new().append(true).open(&s).unwrap();
            f.write_all(format!("other{round}{d}x\n").as_bytes())
                .unwrap();
            let want = [format!("k001\t{value}0000001")];
            assert_eq!(ask(&s, "get\tk001").lines, want, "{name}");
        }
        // And so does a pop, which looks under the lock.
        change_in_place(&s, 21, b"end");
        assert_eq!(ask(&s, "pop\tk001").lines, ["k001\tend0000001"], "{name}");
        served.signal(libc::SIGTERM);
        assert_eq!(served.wait(), 0, "{}", served.stderr());
    }
}

#[test]
fn workers_beside_a_handler_are_never_given_the_same_row() {
    // Two on the files, as workers go on that a stopped handler left there, and two through a
    // handler started since: 0.2.6's took rows twice, each side deciding from what it had read.
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<String> = (0..600).map(|i| format!("k{i:03}")).collect();
    let content: String = rows.iter().map(|k| format!("{k}\tv\n")).collect();
    let s = store(dir.path(), &content);
    let _served = Served::start(&s, &[]);
    let mut got: Vec<String> = std::thread::scope(|scope| {
        let (d, s) = (dir.path(), &s);
        let on_the_files = (0..2).map(|_| {
            scope.spawn(move || {
                let mut got = Vec::new();
                loop {
                    let args = ["--x-direct", "--format", "records", "popitem", "s.tsvz"];
                    let (code, out, err) = cli(d, &args, b"");
                    assert!(code == 0 || code == 3, "{code} {err}");
                    match out.split_once('\t') {
                        Some((key, _)) => got.push(key.to_string()),
                        None => return got,
                    }
                }
            })
        });
        let through_it = (0..2).map(|_| {
            scope.spawn(move || {
                let mut client = tsvz::handler::Client::connect(s).unwrap();
                let mut got = Vec::new();
                while let Some(row) = client.popitem(true).unwrap() {
                    got.push(row[0].clone());
                    // As slow as a command, so that both sides take rows.
                    std::thread::sleep(Duration::from_millis(1));
                }
                got
            })
        });
        let threads: Vec<_> = on_the_files.chain(through_it).collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    got.sort();
    assert_eq!(got, rows);
}

#[test]
fn a_pop_finds_a_store_that_was_removed_missing_and_makes_none() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let _served = Served::start(&s, &[]);
    assert_eq!(ask(&s, "len").lines, ["1"]);
    fs::remove_file(&s).unwrap();
    for line in ["pop\ta", "popitem"] {
        let r = ask(&s, line);
        assert_eq!((r.status, r.message.as_str()), (1, "no such store"));
        assert!(!s.exists(), "{line}");
    }
    // `setdefault` makes it, as `set` does (§20.2.2).
    assert_eq!(ask(&s, "setdefault\ta\t2").lines, ["a\t2"]);
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t2\n");
}

#[test]
fn a_store_whose_directory_was_closed_meanwhile_is_not_called_missing() {
    // SAFETY: geteuid only reads the process's user id.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root enters every directory");
        return;
    }
    /// A directory closed until this is dropped, by a test that fails too: `TempDir` removes it.
    struct Closed<'p>(&'p Path);
    impl Drop for Closed<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let closed = dir.path().join("closed");
    fs::create_dir(&closed).unwrap();
    let s = store(&closed, "a\t1\n");
    let _served = Served::start(&s, &[]);
    let mut conn = connect(&s).unwrap();
    assert_eq!(send(&mut conn, b"get\ta\n").lines, ["a\t1"]);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o600)).unwrap();
    let shut = Closed(&closed);
    let answers: Vec<Response> = ["get\ta", "pop\ta", "setdefault\tb\t2"]
        .iter()
        .map(|line| send(&mut conn, format!("{line}\n").as_bytes()))
        .collect();
    drop(shut);
    for r in answers {
        assert!(r.status == 1 && r.lines.is_empty(), "{r:?}");
        assert!(r.message.contains("Permission denied"), "{r:?}");
    }
    assert_eq!(send(&mut conn, b"pop\ta\n").lines, ["a\t1"]);
}

/// A trusted pointer to a socket of this test, whose "handler" reads one line and ends: it lets go of the
/// pointer file, as the system does of a killed one's, and hangs up; the number of connections it took.
fn rude_handler(store: &Path) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    use std::io::BufRead;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let _ = fs::remove_file(store.with_file_name("sock"));
    let (listener, held) = stand_in_handler(store.parent().unwrap(), store);
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    std::thread::spawn(move || {
        let mut held = Some(held);
        for conn in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            let mut reader = std::io::BufReader::new(conn.unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            held.take();
        }
    });
    count
}

#[test]
fn a_handler_that_hangs_up_sends_a_read_and_a_set_to_the_files() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let s = store(d, "k\tv\n");
    let contacts = rude_handler(&s);
    let (code, out, err) = cli(d, &["--format", "records", "get", "s.tsvz", "k"], b"");
    assert_eq!((code, out.as_str()), (0, "k\tv\n"), "{err}");
    assert!(err.contains("lost the handler"), "{err}");
    assert!(
        !err.contains("may or may not"),
        "a read applies nothing: {err}"
    );
    assert_eq!(contacts.load(Ordering::SeqCst), 1);
    let contacts = rude_handler(&s);
    let (code, _, err) = cli(d, &["set", "s.tsvz", "n", "w"], b"");
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("using the files directly"), "{err}");
    assert_eq!(contacts.load(Ordering::SeqCst), 1);
    // --x-direct, verify and parts never contact a handler; neither does a loose file.
    assert_eq!(cli(d, &["--x-direct", "get", "s.tsvz", "k"], b"").0, 0);
    assert_eq!(cli(d, &["verify", "s.tsvz"], b"").0, 0);
    assert_eq!(cli(d, &["parts", "s.tsvz"], b"").0, 0);
    fs::write(d.join("l.tsv"), "k\tv\n").unwrap();
    fs::copy(pointer::path_of(&s), d.join("l.tsv.serve")).unwrap();
    assert_eq!(cli(d, &["get", "l.tsv", "k"], b"").0, 0);
    assert_eq!(contacts.load(Ordering::SeqCst), 1);
}

#[test]
fn a_bulk_command_holds_no_connection_while_its_input_comes() {
    // `producer | tsvz set s.tsvz -` was a client of the server from its start: it kept an idle one from stopping,
    // and where the server was stopped meanwhile, input with a marker line failed though none of it was sent.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let mut served = Served::start(&s, &["--x-idle-timeout", "1"]);
    let mut set = tsvz()
        .current_dir(dir.path())
        .args(["set", "s.tsvz", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = set.stdin.take().unwrap();
    input.write_all(b"b\t2\n").unwrap();
    assert_eq!(served.wait(), 0, "idle, for all it knows");
    input.write_all(b"#_defaults_#\td\nc\n").unwrap();
    drop(input);
    let out = set.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let left = fs::read_to_string(&s).unwrap();
    assert_eq!(left, "a\t1\nb\t2\n#_defaults_#\td\nc\n");
}

#[test]
fn a_copy_of_a_served_stores_directory_is_a_store_of_its_own() {
    // `cp -r` copies the pointer file too, which names the original's handler: a `clear` of the copy
    // emptied the original, a `get` gave the original's rows.
    let dir = tempfile::tempdir().unwrap();
    let copy = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let _served = Served::start(&s, &[]);
    for file in [s.clone(), pointer::path_of(&s)] {
        fs::copy(&file, copy.path().join(file.file_name().unwrap())).unwrap();
    }
    assert_eq!(ask(&s, "set\ta\tnew").status, 0);
    let (code, out, err) = cli(copy.path(), &["get", "s.tsvz", "a"], b"");
    assert_eq!((code, out.as_str()), (0, "a\t1\n"), "{err}");
    assert!(err.contains("using the files directly"), "{err}");
    for op in [&["set", "s.tsvz", "b", "2"][..], &["clear", "s.tsvz"]] {
        assert_eq!(cli(copy.path(), op, b"").0, 0, "{op:?}");
        assert_eq!(ask(&s, "read").lines, ["a\tnew"], "{op:?}");
    }
    let at = copy.path().join("s.tsvz");
    assert_eq!(fs::read(&at).unwrap(), b"", "the copy is cleared");
    assert!(matches!(
        tsvz::handler::Client::connect(&at),
        Err(tsvz::Error::NoHandler(_))
    ));
    assert_eq!(cli(copy.path(), &["stop", "s.tsvz"], b"").0, 1);
    assert_eq!(ask(&s, "len").lines, ["1"], "the original is still served");
    // And the copy can be served beside it.
    let _own = Served::start(&at, &[]); // (which waits for a pointer that answers: the copied one does)
    let deadline = Instant::now() + Duration::from_secs(10);
    // (no pointer is there for a moment, as that handler puts its own in place)
    while connect(&at).is_none_or(|mut to| send(&mut to, b"len\n").lines != ["0"]) {
        assert!(
            Instant::now() < deadline,
            "the copy's own handler never took over"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_untrusted_pointer_is_ignored_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let s = store(d, "k\tv\n");
    let p = pointer::path_of(&s);
    fs::write(&p, "tsvz-handler\t1\naddress\ttcp:127.0.0.1:9\nhost\tx\n").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    let (code, out, err) = cli(d, &["--format", "records", "get", "s.tsvz", "k"], b"");
    assert_eq!((code, out.as_str()), (0, "k\tv\n"));
    assert!(err.contains("ignoring the pointer file"), "{err}");
    let (_, _, quiet) = cli(d, &["-q", "get", "s.tsvz", "k"], b"");
    assert_eq!(quiet, "");
}

/// A pointer file that is not the store owner's is not used; nor where neither of the two owners has a number in this user namespace, as both read as one and the
/// same there.
#[cfg(target_os = "linux")]
#[test]
fn a_pointer_of_another_owner_than_the_store_s_is_ignored() {
    use std::io::BufRead;
    use std::os::unix::fs::chown;
    for inside in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path(), "a\t1\n");
        fs::set_permissions(&s, fs::Permissions::from_mode(0o666)).unwrap();
        let (_listener, _held) = stand_in_handler(dir.path(), &s);
        let theirs = chown(&s, Some(1), None);
        if theirs
            .and_then(|()| chown(pointer::path_of(&s), Some(2), None))
            .is_err()
        {
            eprintln!("skipped: only root can give a file away");
            return;
        }
        let run = "echo in; read go; exec \"$0\" set s.tsvz b 2";
        let mut set = Command::new(if inside { "unshare" } else { "sh" });
        set.args(&["-U", "sh", "-c", run][if inside { 0 } else { 2 }..]);
        let mut set = set
            .arg(env!("CARGO_BIN_EXE_tsvz"))
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut begun = BufReader::new(set.stdout.take().unwrap());
        begun.read_line(&mut line).unwrap();
        // (inside: a namespace that has a number for this user alone)
        let mapped = ["uid_map", "gid_map"]
            .iter()
            .all(|map| fs::write(format!("/proc/{}/{map}", set.id()), "0 0 1\n").is_ok());
        if inside && !(line == "in\n" && mapped) {
            eprintln!("skipped: no user namespaces here");
            let _ = set.kill();
            set.wait().unwrap();
            continue;
        }
        set.stdin.take().unwrap().write_all(b"\n").unwrap();
        let said = text(&set.wait_with_output().unwrap().stderr);
        let why = "neither you nor the owner of the store";
        assert!(said.contains(why), "{inside}: {said}");
        assert_eq!(fs::read(&s).unwrap(), b"a\t1\nb\t2\n");
    }
}

#[test]
fn a_bulk_request_with_an_unknown_option_still_reads_its_records_as_records() {
    // Its record lines must not run as requests (a tombstone `clear` would empty the store).
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let _served = Served::start(&s, &[]);
    let mut conn = connect(&s).unwrap();
    let r = send(&mut conn, b"--x-future\tset\t-\nclear\nb\t2\n#\n");
    assert_eq!(r.status, 2, "{r:?}");
    assert_eq!(
        send(&mut conn, b"keys\n").lines,
        ["a"],
        "the connection stays in step"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read_to_string(&s).unwrap(), "a\t1\n");
}

#[test]
fn a_handler_whose_standard_error_is_closed_keeps_serving() {
    // `tsvz serve s 2>&1 | tee log` whose tee dies: every request's -v line hits a closed pipe.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let child = tsvz()
        .args(["-v", "serve"])
        .arg(&s)
        .env("TMPDIR", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut served = Served {
        child,
        stderr: dir.path().join("none"),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while connect(&s).is_none() {
        assert!(Instant::now() < deadline, "no handler");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(served.child.stderr.take());
    for _ in 0..5 {
        assert_eq!(ask(&s, "len").lines, ["1"]);
    }
    let died = served.child.try_wait().unwrap();
    assert!(died.is_none(), "the handler died");
    let stop = run(dir.path(), &["stop", "s.tsvz"], b"");
    assert_eq!(stop.status.code(), Some(0));
    assert_eq!(served.wait(), 0);
    assert!(!pointer::path_of(&s).exists());
}

#[test]
fn a_handler_whose_socket_directory_was_removed_still_stops() {
    // As /run/user/UID is removed at logout: stopping must not need the socket path.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\n");
    let tmp = tempfile::tempdir().unwrap();
    let mut child = tsvz()
        .arg("serve")
        .arg(&s)
        .env("TMPDIR", tmp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while connect(&s).is_none() {
        assert!(Instant::now() < deadline, "no handler");
        std::thread::sleep(Duration::from_millis(20));
    }
    let info = pointer::lookup(&s).unwrap().unwrap();
    let socket = PathBuf::from(&info.address["unix:".len()..]);
    assert!(socket.starts_with(tmp.path()), "{}", socket.display());
    fs::remove_dir_all(socket.parent().unwrap()).unwrap();
    // SAFETY: kill only sends a signal to the child, which is still ours to reap.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("serve did not exit after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));
    assert!(!pointer::path_of(&s).exists());
}

#[test]
fn a_client_never_reads_an_answer_meant_for_a_request_it_gave_up_on() {
    use tsvz::handler::Client;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "a\t1\nb\t2\n");
    let served = Served::start(&s, &[]);
    let c = Client::connect(&s)
        .unwrap()
        .timeout(Some(Duration::from_millis(100)));
    served.pause();
    let mut c = c;
    let lost = c.get("a");
    served.signal(libc::SIGCONT);
    assert!(matches!(lost, Err(tsvz::Error::HandlerLost(_))), "{lost:?}");
    std::thread::sleep(Duration::from_millis(200)); // the late answer for `a` arrives
    let mut c = c.timeout(None);
    match c.get("b") {
        Err(tsvz::Error::HandlerLost(_)) => {}
        Ok(Some(row)) => assert_eq!(row, ["b", "2"], "a stale answer"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_refusal_through_the_handler_names_the_store_once() {
    // The command names the store before every message it prints; the handler's message named it too:
    // `tsvz: s.tsvz: s.tsvz: scrub skipped: ...`, with the path as `serve` was given it.
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), "#_version_#\t9\na\t1\n");
    let _served = Served::start(&s, &[]);
    for op in ["scrub", "clear"] {
        let last = |args: &[&str]| {
            let (code, _, err) = cli(dir.path(), args, b"");
            (code, err.lines().last().unwrap_or_default().to_string())
        };
        let (code, through) = last(&[op, "s.tsvz"]);
        assert!(
            through.starts_with(&format!("tsvz: s.tsvz: {op} skipped: ")),
            "{through}"
        );
        assert_eq!(
            (code, through),
            last(&["--x-direct", op, "s.tsvz"]),
            "as on the files"
        );
    }
}
