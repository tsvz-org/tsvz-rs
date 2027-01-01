//! End-to-end tests of the `tsvz` binary.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn tsvz() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tsvz"))
}

fn run_in(dir: &Path, args: &[&str], stdin: &[u8]) -> (i32, String, String) {
    let mut child = tsvz()
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    (
        status.code().unwrap_or(-1),
        String::from_utf8_lossy(&stdout).into(),
        String::from_utf8_lossy(&stderr).into(),
    )
}

fn records(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let mut all = vec!["--format", "records"];
    all.extend_from_slice(args);
    run_in(dir, &all, b"")
}

fn store(content: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("s.tsvz"), content).unwrap();
    dir
}

#[test]
fn read_get_has_len_keys() {
    let d = store("#_defaults_#\td1\td2\n<#>h\tv<lt>\na\tx\n");
    assert_eq!(
        records(d.path(), &["read", "s.tsvz"]),
        (0, "<#>h\tv<lt>\td2\na\tx\td2\n".into(), String::new())
    );
    assert_eq!(
        records(d.path(), &["get", "s.tsvz", "a  ", "zz"]),
        (3, "a\tx\td2\nzz\td1\td2\n".into(), String::new())
    );
    assert_eq!(records(d.path(), &["has", "s.tsvz", "a"]).0, 0);
    assert_eq!(records(d.path(), &["has", "s.tsvz", "zz"]).0, 3);
    assert_eq!(records(d.path(), &["len", "s.tsvz"]).1, "2\n");
    assert_eq!(records(d.path(), &["keys", "s.tsvz"]).1, "<#>h\na\n");
    assert_eq!(
        records(d.path(), &["s.tsvz"]).1,
        "<#>h\tv<lt>\td2\na\tx\td2\n"
    );
}

#[test]
fn rows_print_at_the_store_width() {
    let d = store("a\t1\t2\t3\na\nb\tx\n");
    assert_eq!(records(d.path(), &["read", "s.tsvz"]).1, "b\tx\t\t\n");
    assert_eq!(
        records(d.path(), &["get", "s.tsvz", "zz"]),
        (3, "zz\t\t\t\n".into(), String::new())
    );
    assert_eq!(
        records(d.path(), &["setdefault", "s.tsvz", "n", "v"]).1,
        "n\tv\t\t\n"
    );
    assert_eq!(records(d.path(), &["pop", "s.tsvz", "b"]).1, "b\tx\t\t\n");
    // A loose file pads the same way, and keeps the cells of a longer row.
    fs::write(d.path().join("l.tsv"), "a\t1\t2\nb\tx\nc\tp\tq\tr\n").unwrap();
    assert_eq!(
        records(d.path(), &["read", "l.tsv"]).1,
        "a\t1\t2\nb\tx\t\nc\tp\tq\tr\n"
    );
}

#[test]
fn verify_and_parts() {
    let d = store("#_checksum_crc32_#\na\tx\n#_checksum_crc32_#\tDEADBEEF\n");
    let (code, out, _) = records(d.path(), &["verify", "s.tsvz"]);
    assert_eq!(code, 4);
    assert_eq!(
        out,
        format!(
            "s.tsvz\t3\tcrc32\tdeadbeef\t{:08x}\n",
            crc32fast::hash(b"a\tx\n")
        )
    );
    fs::write(d.path().join("s.tsvz.a.gz"), b"").unwrap();
    assert_eq!(
        records(d.path(), &["parts", "s.tsvz"]).1,
        "0\t\ts.tsvz\t\n1\ta\ts.tsvz.a.gz\tactive,gzip\n"
    );
    // Damage without a digest that differs: 1, and a word that `-q` leaves (0.2.13: 0, and none).
    fs::write(d.path().join("s.tsvz"), "a\tx\n\0\0\n").unwrap();
    let (code, out, err) = records(d.path(), &["-q", "verify", "s.tsvz"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(
        err,
        "tsvz: s.tsvz: the store holds damaged data, which reads pass over\n"
    );
    // So do checksum lines that it did not check, `-q` or not: the exit status says nothing of them.
    fs::write(
        d.path().join("s.tsvz"),
        "#_checksum_md5_#\na\tx\n#_checksum_md5_#\tdead\n",
    )
    .unwrap();
    for quiet in ["-q", "-v"] {
        let (code, out, err) = records(d.path(), &[quiet, "verify", "s.tsvz"]);
        assert_eq!((code, out.as_str()), (0, ""));
        let said =
            "tsvz: s.tsvz: #_checksum_md5_# not verified: this tsvz does not know that algorithm\n";
        assert_eq!(err.matches(said).count(), 1, "{quiet}: {err}");
    }
}

#[test]
fn a_terminal_that_says_it_has_no_columns_cuts_no_path() {
    // As `script` gives one with no terminal of its own: `parts` printed each path as `/t..`.
    use std::os::fd::{FromRawFd, OwnedFd};
    let d = store("a\t1\n");
    let store = d.path().join("s.tsvz");
    let (mut main, mut end) = (0, 0);
    let null = std::ptr::null_mut();
    // SAFETY: openpty writes the two descriptors, of a terminal of 0 rows and columns where it is given no size.
    assert_eq!(
        unsafe { libc::openpty(&mut main, &mut end, null, null.cast(), null.cast()) },
        0
    );
    // SAFETY: both are new, and nothing else owns them.
    let (main, end) = unsafe { (OwnedFd::from_raw_fd(main), OwnedFd::from_raw_fd(end)) };
    let mut parts = tsvz();
    parts.arg("parts").arg(&store).env_remove("COLUMNS");
    let status = parts.stdout(end).status().unwrap();
    assert!(status.success());
    let mut page = [0; 4096];
    let n = std::io::Read::read(&mut fs::File::from(main), &mut page).unwrap();
    let said = String::from_utf8_lossy(&page[..n]);
    assert!(said.contains(store.to_str().unwrap()), "{said}");
}

#[test]
fn a_first_part_that_was_compressed_beside_numbered_parts_is_read_and_scrubbed() {
    // `gzip s.tsvz` in a store of several parts took its rows out of every read.
    let old: String = (0..200).map(|i| format!("a\t{}\n", i * i)).collect(); // (something to compact)
    let d = store(&format!("#_rotate_#\trename\n{old}a\t1\nb\t2\n"));
    let at = |name: &str| d.path().join(name);
    let gz = tsvz::codec::encode_member(tsvz::Codec::Gzip, &fs::read(at("s.tsvz")).unwrap());
    fs::write(at("s.tsvz.gz"), gz.unwrap()).unwrap();
    fs::remove_file(at("s.tsvz")).unwrap();
    fs::write(at("s.tsvz.5"), "b\nc\t3\n").unwrap();
    let rows = (0, "a\t1\nc\t3\n".to_string(), String::new());
    assert_eq!(records(d.path(), &["read", "s.tsvz"]), rows);
    assert_eq!(records(d.path(), &["set", "s.tsvz", "a", "9"]).0, 0);
    let last = fs::read_to_string(at("s.tsvz.5")).unwrap();
    assert_eq!(last, "b\nc\t3\na\t9\n", "appended to the last part");
    assert_eq!(records(d.path(), &["scrub", "s.tsvz"]).0, 0);
    let mut names: Vec<_> = fs::read_dir(d.path())
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["s.tsvz.0.rotated.gz", "s.tsvz.2.gz", "s.tsvz.5"]);
    let rows = (0, "a\t9\nc\t3\n".to_string(), String::new());
    assert_eq!(records(d.path(), &["read", "s.tsvz"]), rows);
}

#[test]
fn version_help_and_usage_errors() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(
        run_in(d.path(), &["-V"], b"").1,
        format!("tsvz-rs {}\n", env!("CARGO_PKG_VERSION"))
    );
    let (code, out, _) = run_in(d.path(), &["--help"], b"");
    assert!(code == 0 && out.contains("OPERATION STORE"));
    let (code, _, err) = run_in(d.path(), &["frobnicate", "s.tsvz"], b"");
    assert!(code == 2 && err.contains("unknown operation"), "{err}");
}

#[test]
fn missing_and_unreadable_stores_exit_1_naming_the_path() {
    let d = tempfile::tempdir().unwrap();
    let (code, out, err) = records(d.path(), &["read", "none.tsvz"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.contains("none.tsvz"), "{err}");
    fs::create_dir(d.path().join("dir.tsvz")).unwrap();
    let (code, _, err) = records(d.path(), &["get", "dir.tsvz", "k"]);
    assert!(
        code == 1 && err.contains("dir.tsvz") && !err.contains("panicked"),
        "{err}"
    );
    fs::write(d.path().join("p.tsvz"), "a\tx\n").unwrap();
    std::os::unix::fs::symlink("p.tsvz.1", d.path().join("p.tsvz.1")).unwrap();
    let (code, _, err) = records(d.path(), &["read", "p.tsvz"]);
    assert!(
        code == 1 && err.contains("p.tsvz.1") && !err.contains("panicked"),
        "{err}"
    );
    let (code, _, err) = records(d.path(), &["read", "notes.txt"]);
    assert!(code == 1 && err.contains("not a TSVZ store path"), "{err}");
}

#[test]
fn a_part_that_cannot_be_read_is_skipped_and_the_read_fails() {
    // §21.8.5 and §4.10: print what could be read, exit 1; change nothing on such a read.
    let d = store("a\t1\n");
    std::os::unix::fs::symlink("s.tsvz.1", d.path().join("s.tsvz.1")).unwrap();
    let last = d.path().join("s.tsvz.2");
    fs::write(&last, "b\t2\n").unwrap();
    let (code, out, err) = records(d.path(), &["read", "s.tsvz"]);
    assert_eq!((code, out.as_str()), (1, "a\t1\nb\t2\n"));
    assert!(err.contains("s.tsvz.1") && err.contains("skipped"), "{err}");
    assert_eq!(
        records(d.path(), &["get", "s.tsvz", "b"]),
        (1, "b\t2\n".into(), err.clone())
    );
    assert_eq!(records(d.path(), &["len", "s.tsvz"]).1, "2\n");
    assert_eq!(records(d.path(), &["len", "s.tsvz"]).0, 1);
    assert_eq!(records(d.path(), &["has", "s.tsvz", "b"]).0, 1);
    for change in [
        &["pop", "s.tsvz", "b"][..],
        &["popitem", "s.tsvz"],
        &["setdefault", "s.tsvz", "c", "3"],
        &["clear", "s.tsvz"],
    ] {
        let (code, out, _) = records(d.path(), change);
        assert_eq!((code, out.as_str()), (1, ""), "{change:?}");
        assert_eq!(fs::read_to_string(&last).unwrap(), "b\t2\n", "{change:?}");
    }
    // `-q` leaves errors: one line says why it is 1, as through a handler.
    for op in [
        &["read"][..],
        &["get", "b"],
        &["has", "b"],
        &["len"],
        &["keys"],
        &["pop", "b"],
        &["popitem"],
        &["setdefault", "c", "3"],
    ] {
        let args = [&["-q", op[0], "s.tsvz"], &op[1..]].concat();
        let (code, _, err) = records(d.path(), &args);
        let why = "tsvz: s.tsvz: could not read every part of the store\n";
        assert_eq!((code, err.as_str()), (1, why), "{op:?}");
    }
}

#[test]
fn awkward_paths() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("my store ü.tsvz"), "k\tv\n").unwrap();
    assert_eq!(
        records(d.path(), &["get", "my store ü.tsvz", "k"]).1,
        "k\tv\n"
    );
    fs::write(d.path().join("-dash.tsvz"), "k\tv\n").unwrap();
    assert_eq!(
        records(d.path(), &["--", "-dash.tsvz", "get", "k"]).1,
        "k\tv\n"
    );
    use std::os::unix::ffi::OsStringExt;
    let out = tsvz()
        .current_dir(d.path())
        .arg("read")
        .arg(std::ffi::OsString::from_vec(b"bad\xff.tsvz".to_vec()))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked"));
}

#[test]
fn a_closed_stdout_ends_quietly() {
    let d = tempfile::tempdir().unwrap();
    let big: String = (0..200_000).map(|i| format!("k{i}\tvalue\n")).collect();
    fs::write(d.path().join("big.tsvz"), big).unwrap();
    let mut child = tsvz()
        .current_dir(d.path())
        .args(["--format", "records", "read", "big.tsvz"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 16];
    use std::io::Read;
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut first)
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("panicked"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_stopped_read_prints_what_it_read_and_exits_1() {
    let d = store("#_on_corruption_#\tstop\na\t1\n\0\0c\t3\nd\t4\n");
    let (code, out, _) = records(d.path(), &["read", "s.tsvz"]);
    assert_eq!((code, out.as_str()), (1, "a\t1\n"));
}

fn file(dir: &Path, name: &str) -> String {
    String::from_utf8(fs::read(dir.join(name)).unwrap()).unwrap()
}

#[test]
fn set_append_delete_write_records() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    assert_eq!(records(dir, &["set", "s.tsvz", "#k", "a\tb", "<", ""]).0, 0);
    assert_eq!(
        records(dir, &["append", "s.tsvz", "#_defaults_#", "d1"]).0,
        0
    );
    assert_eq!(records(dir, &["set", "s.tsvz", "gone"]).0, 0);
    assert_eq!(
        records(dir, &["delete", "s.tsvz", "x", "#_defaults_#"]).0,
        0
    );
    assert_eq!(
        file(dir, "s.tsvz"),
        "<#>k\ta<sep>b\t<lt>\t\n#_defaults_#\td1\ngone\nx\n#_defaults_#\n"
    );
    assert_eq!(
        records(dir, &["set", "-v", "s.tsvz", "--", "carol", "-5"]).0,
        0
    );
    // Padded to the width of the first data row, `#k` (§3.6), as TSVZ.py pads it.
    assert_eq!(
        records(dir, &["get", "s.tsvz", "carol"]).1,
        "carol\t-5\t\t\n"
    );
}

#[test]
fn bulk_input() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let input =
        b"\xef\xbb\xbfa\tx<LF>y\r\n# comment\n\n#_defaults_#\td\nb\na\nc\t\nunterminated\tz";
    let (code, _, err) = run_in(dir, &["set", "s.tsvz", "-"], input);
    assert_eq!(code, 0);
    assert!(err.contains("unterminated"), "{err}");
    assert_eq!(
        file(dir, "s.tsvz"),
        "a\tx<LF>y\n#_defaults_#\td\nb\na\nc\t\n"
    );
    let (code, _, _) = run_in(
        dir,
        &["delete", "s.tsvz", "-"],
        b"c\textra\n#_defaults_#\n# skip\n<#>h\n",
    );
    assert_eq!(code, 0);
    assert!(file(dir, "s.tsvz").ends_with("c\t\nc\n#_defaults_#\n<#>h\n"));
    fs::write(dir.join("c.csvz"), "").unwrap();
    run_in(dir, &["set", "c.csvz", "-"], b"k,a<sep>b\tc\n");
    assert_eq!(records(dir, &["get", "c.csvz", "k"]).1, "k,a<sep>b\tc\n");
}

#[test]
fn pop_popitem_setdefault() {
    let d = store("#_defaults_#\td1\td2\na\t1\nb\t2\nc\t3\n");
    let dir = d.path();
    assert_eq!(
        records(dir, &["pop", "s.tsvz", "b"]),
        (0, "b\t2\td2\n".into(), String::new())
    );
    assert_eq!(records(dir, &["pop", "s.tsvz", "b"]).0, 3);
    assert_eq!(
        records(dir, &["popitem", "s.tsvz", "first"]).1,
        "a\t1\td2\n"
    );
    assert_eq!(records(dir, &["popitem", "s.tsvz"]).1, "c\t3\td2\n");
    assert_eq!(records(dir, &["popitem", "s.tsvz"]).0, 3);
    assert_eq!(
        records(dir, &["setdefault", "s.tsvz", "n", "v "]).1,
        "n\tv\td2\n"
    );
    assert_eq!(
        records(dir, &["setdefault", "s.tsvz", "n", "other"]).1,
        "n\tv\td2\n"
    );
    assert_eq!(
        records(dir, &["setdefault", "s.tsvz", "#_defaults_#", "x"]).0,
        2
    );
    assert!(
        file(dir, "s.tsvz").starts_with("#_defaults_#\td1\td2\na\t1\nb\t2\nc\t3\nb\na\nc\nn\tv \n")
    );
    // A tab at a value's end is written `<sep>`, which a reader does not strip: the row printed is the
    // one that `get` then prints (0.2.12 left the tab out).
    let row = "t\tv<sep>\td2\n";
    assert_eq!(records(dir, &["setdefault", "s.tsvz", "t", "v\t"]).1, row);
    assert_eq!(records(dir, &["get", "s.tsvz", "t"]).1, row);
}

#[test]
fn writes_create_missing_stores_and_reads_do_not() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    for (op, args) in [
        ("set", vec!["k", "v"]),
        ("append", vec!["k", "v"]),
        ("delete", vec!["k"]),
        ("setdefault", vec!["k", "v"]),
    ] {
        let name = format!("{op}.tsvz");
        let mut all = vec![op, name.as_str()];
        all.extend(args);
        assert_eq!(records(dir, &all).0, 0, "{op}");
        assert!(dir.join(&name).exists(), "{op}");
    }
    for op in ["pop", "popitem"] {
        let name = format!("{op}.tsvz");
        let mut all = vec![op, name.as_str()];
        if op == "pop" {
            all.push("k");
        }
        assert_eq!(records(dir, &all).0, 1, "{op}");
        assert!(!dir.join(&name).exists(), "{op}");
    }
}

#[test]
fn a_stopped_store_is_not_changed_by_pop() {
    let d = store("#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n");
    let before = fs::read(d.path().join("s.tsvz")).unwrap();
    assert_eq!(records(d.path(), &["pop", "s.tsvz", "a"]).0, 1);
    assert_eq!(fs::read(d.path().join("s.tsvz")).unwrap(), before);
}

#[test]
fn clear_and_scrub_from_the_command_line() {
    let d = store("#hdr\na\tx\nb\na\ty\n");
    assert_eq!(
        records(d.path(), &["scrub", "s.tsvz"]),
        (0, String::new(), String::new())
    );
    assert_eq!(file(d.path(), "s.tsvz"), "#hdr\n#_version_#\t1\na\ty\n");
    assert_eq!(records(d.path(), &["clear", "s.tsvz"]).0, 0);
    assert_eq!(file(d.path(), "s.tsvz"), "#hdr\n");
    fs::write(d.path().join("s.tsvz.1"), "z\t1\n").unwrap();
    // A multi-part store: the parts before the active one are compacted into the last of them.
    fs::write(d.path().join("s.tsvz"), "#hdr\na\t1\na\n").unwrap();
    assert_eq!(records(d.path(), &["scrub", "s.tsvz"]).0, 0);
    assert_eq!(file(d.path(), "s.tsvz"), "#hdr\n#_version_#\t1\n");
    assert_eq!(records(d.path(), &["read", "s.tsvz"]).1, "z\t1\n");
    assert_eq!(records(d.path(), &["scrub", "s.tsvz"]).0, 0, "and again");
    assert_eq!(records(d.path(), &["scrub", "none.tsvz"]).0, 1);
    let damaged = store("#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n");
    let (code, _, err) = records(damaged.path(), &["scrub", "s.tsvz"]);
    assert!(code == 1 && err.contains("damaged-"), "{err}");
}

/// `p` as a program has it open that appends to it.
fn appends(p: &Path) -> fs::File {
    fs::OpenOptions::new().append(true).open(p).unwrap()
}

/// Whether the file system of `p` gives leases, by which `tsvz` tells that nobody else has the file open.
fn leases(p: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let file = fs::OpenOptions::new().read(true).write(true).open(p);
        let fd = file.as_ref().unwrap().as_raw_fd();
        // SAFETY: these calls only use the descriptor.
        let given = unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK) } == 0;
        let why = std::io::Error::last_os_error().raw_os_error();
        // (given back at once: a child that another test starts has this descriptor too until it runs, the lease would stay, and the next open would end all the
        // tests of this file with SIGIO)
        unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK) };
        given || why == Some(libc::EAGAIN)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = p;
        false
    }
}

/// `act` comes true, now or soon: a child that another test starts has every file that is open here open too until it runs, and `tsvz` finds one of those
/// open elsewhere then. Not asked where there are no `leases`.
fn soon(leases: bool, what: &str, mut act: impl FnMut() -> bool) {
    let mut tries = 0;
    while leases && !act() {
        tries += 1;
        assert!(tries < 100, "{what}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Half a line at the end of a store is dropped by a `scrub` or `clear` where nobody else has the file open: the program that wrote it is gone, and the
/// next `>>` would be joined to it. A program that has the file open can be within that line: it stays, and is whole once that program ends it.
#[cfg(target_os = "linux")]
#[test]
fn a_half_line_stays_only_while_a_program_has_the_file_open() {
    use std::io::Write;
    for op in ["scrub", "clear"] {
        let d = store("#_version_#\t1\na\t1\nk9\tx");
        let p = d.path().join("s.tsvz");
        soon(leases(&p), op, || {
            assert_eq!(records(d.path(), &[op, "s.tsvz"]).0, 0);
            !file(d.path(), "s.tsvz").contains("k9")
        });
        if leases(&p) {
            appends(&p).write_all(b"k1\tva\n").unwrap(); // (as `>>`)
            let got = records(d.path(), &["get", "s.tsvz", "k1"]);
            assert_eq!(got, (0, "k1\tva\n".into(), String::new()), "{op}");
        }

        let d = store("#_version_#\t1\na\t1\n");
        let mut writes = appends(&d.path().join("s.tsvz"));
        writes.write_all(b"k9\tx").unwrap();
        assert_eq!(records(d.path(), &[op, "s.tsvz"]).0, 0);
        writes.write_all(b"y\n").unwrap();
        let got = records(d.path(), &["get", "s.tsvz", "k9"]);
        assert_eq!(got, (0, "k9\txy\n".into(), String::new()), "{op}");
    }
}

/// Zero bytes at the end of a store, as a crash leaves them, go at a `scrub` or `clear` also where something has the file open: they are no line that
/// a program is within, and with a row behind them they are damage, at which a store under `stop` ends for every reader.
#[test]
fn zero_bytes_at_the_end_go_at_a_scrub_though_the_file_is_open_elsewhere() {
    for (op, left) in [("scrub", "a\t1\nn\t7\n"), ("clear", "n\t7\n")] {
        let d = store("#_version_#\t1\n#_on_corruption_#\tstop\na\t0\na\t1\n\0\0\0\0");
        let p = d.path().join("s.tsvz");
        let _reads = fs::File::open(&p).unwrap();
        assert_eq!(records(d.path(), &[op, "s.tsvz"]).0, 0);
        let mut text = fs::read(&p).unwrap();
        text.extend(b"n\t7\n"); // (as `>>`)
        fs::write(&p, text).unwrap();
        let got = records(d.path(), &["read", "s.tsvz"]);
        assert_eq!(got, (0, left.into(), String::new()), "{op}");
    }
}

/// A list whose last line has no end (`printf 'a\nb' > list`), which nobody else has open: `popitem` gives that line, its last job. (The store that it read
/// first had the list open itself.)
#[cfg(target_os = "linux")]
#[test]
fn popitem_takes_a_last_line_without_its_end_from_a_list_that_nobody_else_has_open() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("jobs.tsv");
    fs::write(&p, "job1\n").unwrap();
    // (a child that another test starts has the file open until it runs: that is waited for)
    soon(leases(&p), "job3", || {
        fs::write(&p, "job1\njob2\njob3").unwrap();
        records(d.path(), &["popitem", "jobs.tsv"]).1 == "job3\n"
    });
}

/// A list whose last line has no end, which another program has open: that line is left to its program, but not where it reads as a key that is taken in any
/// case. A `delete` of several jobs left it and exited 0, and a job that stood there a second time stayed behind a `delete` or `pop` of it.
#[test]
fn a_last_line_without_its_end_goes_with_the_other_keys_or_with_the_same_job_in_front() {
    for (text, args, said) in [
        ("a\nc\nb", &["delete", "jobs.tsv", "a", "b"][..], ""),
        ("a\nc\na", &["delete", "jobs.tsv", "a"], ""),
        ("a\nc\na", &["pop", "jobs.tsv", "a"], "a\n"),
        ("c\na\na", &["popitem", "jobs.tsv"], "a\n"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("jobs.tsv");
        fs::write(&p, text).unwrap();
        let _holds = appends(&p);
        let got = records(d.path(), args);
        assert_eq!((got.0, &got.1[..]), (0, said), "{text:?} {args:?}");
        assert_eq!(file(d.path(), "jobs.tsv"), "c\n", "{text:?} {args:?}");
    }
}

#[test]
fn table_format_on_request() {
    let d = store("alpha\tA\t1\nbeta\tB<sep>x\t2\n");
    let (code, out, _) = run_in(d.path(), &["--format", "table", "read", "s.tsvz"], b"");
    assert_eq!(
        (code, out.as_str()),
        (0, "alpha | A    | 1\nbeta  | B\\tx | 2\n\n")
    );
    let (_, empty, _) = run_in(d.path(), &["--format", "table", "verify", "s.tsvz"], b"");
    assert_eq!(empty, "");
}

#[test]
fn loose_files_as_tsvz_py_reads_and_writes_them() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(
        dir.join("s.csv"),
        "#name,age\nalice,30\nbob,40\nbob\ncarol,<lt>\n",
    )
    .unwrap();
    assert_eq!(records(dir, &["read", "s.csv"]).1, "alice,30\ncarol,<lt>\n");
    // A cell that holds the delimiter is written `<sep>`, as TSVZ.py writes it, and reads back.
    assert_eq!(records(dir, &["set", "s.csv", "dave", "a,b"]).0, 0);
    assert_eq!(records(dir, &["get", "s.csv", "dave"]).1, "dave,a<sep>b\n");
    let (code, _, err) = records(dir, &["set", "s.csv", "eve", "x</sep/>"]);
    assert!(
        code == 1 && err.contains("holds `</sep/>` or `</LF/>`"),
        "{err}"
    );
    assert_eq!(records(dir, &["set", "s.csv", "dave", "41"]).0, 0);
    assert_eq!(
        records(dir, &["verify", "s.csv"]),
        (0, String::new(), String::new())
    );
    assert_eq!(records(dir, &["parts", "s.csv"]).1, "0\t\ts.csv\tactive\n");
    assert_eq!(records(dir, &["scrub", "s.csv"]).0, 0);
    assert_eq!(
        file(dir, "s.csv"),
        "#name,age\nalice,30\ncarol,<lt>\ndave,41\n"
    );
    assert_eq!(records(dir, &["clear", "s.csv"]).0, 0);
    assert_eq!(file(dir, "s.csv"), "#name,age\n");
}

/// A loose file is read as TSVZ.py's command line reads it (`_processLine`): keys and cells
/// without the whitespace at their end and decoded (`<sep>`, `<LF>`), `#_defaults_#` lines that
/// fill the empty cells after them, a row wider than the column count without the empty cells at
/// its end, the unterminated last line as a line, and no row for a missing key.
#[test]
fn loose_files_are_read_as_tsvz_py_reads_them() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(
        dir.join("f.tsv"),
        "#_defaults_#\tP\tQ\na \t\t1 \r\r\nb\t2\nc\tx<sep>y</sep/><LF>\t\t\nw\t1\t2\t\t\n  \t9\nlast\t5",
    )
    .unwrap();
    assert_eq!(
        records(dir, &["read", "f.tsv"]).1,
        "a\tP\t1\nb\t2\tQ\nc\tx<sep>y</sep/><LF>\tQ\nw\t1\t2\nlast\t5\tQ\n"
    );
    assert_eq!(
        records(dir, &["get", "f.tsv", "a  "]),
        (0, "a\tP\t1\n".into(), String::new())
    );
    assert_eq!(
        records(dir, &["get", "f.tsv", "zz"]),
        (3, String::new(), String::new())
    );
    // A write ends the unterminated last line first, and its row is as wide as the first keyed line,
    // as TSVZ.py's are.
    assert_eq!(records(dir, &["set", "f.tsv", "n", "7"]).0, 0);
    assert!(file(dir, "f.tsv").ends_with("last\t5\nn\t7\t\n"));
    assert_eq!(
        records(dir, &["get", "f.tsv", "last", "n"]).1,
        "last\t5\tQ\nn\t7\tQ\n"
    );
    // Lines on standard input are in the file's own encoding, as TSVZ.py takes them.
    let bulk = run_in(dir, &["set", "f.tsv", "-"], b"m\tx<sep>y\t1\n");
    assert_eq!(bulk.0, 0, "{}", bulk.2);
    assert!(file(dir, "f.tsv").ends_with("m\tx<sep>y\t1\n"));
    assert_eq!(records(dir, &["get", "f.tsv", "m"]).1, "m\tx<sep>y\t1\n");
}

#[test]
fn a_one_column_loose_file_holds_keys_alone() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    // As TSVZ.py reads it: the first keyed line sets the column count; at one column a key
    // alone is a row, and nothing can delete, so a delete rewrites the file.
    fs::write(dir.join("hosts.tsv"), "#hosts\nh1\nh2\nh3\nh2\n").unwrap();
    assert_eq!(records(dir, &["keys", "hosts.tsv"]).1, "h1\nh2\nh3\n");
    assert_eq!(records(dir, &["delete", "hosts.tsv", "h2", "h9"]).0, 0);
    assert_eq!(file(dir, "hosts.tsv"), "#hosts\nh1\nh3\n");
    assert_eq!(
        records(dir, &["pop", "hosts.tsv", "h1"]),
        (0, "h1\n".into(), String::new())
    );
    assert_eq!(file(dir, "hosts.tsv"), "#hosts\nh3\n");
    assert_eq!(records(dir, &["set", "hosts.tsv", "h4"]).0, 0);
    assert_eq!(records(dir, &["scrub", "hosts.tsv"]).0, 0);
    assert_eq!(file(dir, "hosts.tsv"), "#hosts\nh3\nh4\n");
    // A missing file is made with the empty line 1 TSVZ.py writes, and nothing else: in a file with
    // no keyed line yet, a key alone would make it one column, and a row.
    assert_eq!(records(dir, &["delete", "new.tsv", "k"]).0, 0);
    assert_eq!(file(dir, "new.tsv"), "\n");
    assert_eq!(records(dir, &["keys", "new.tsv"]).1, "");
}

#[test]
fn a_loose_delete_decides_from_the_column_count_alone() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    // More than one column: a key alone deletes, and one is appended for each key asked, live
    // or not, as a reader names it: without the whitespace at its end.
    fs::write(dir.join("m.tsv"), "b\t1\nc\t3\n").unwrap();
    let (code, _, err) = records(dir, &["-v", "delete", "m.tsv", "b ", "zz"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("appended 2 tombstones"), "{err}");
    assert_eq!(file(dir, "m.tsv"), "b\t1\nc\t3\nb\nzz\n");
    // `b` is gone, and a line whose key is `b ` is `b` too.
    assert_eq!(records(dir, &["keys", "m.tsv"]).1, "c\n");
    fs::write(dir.join("w.tsv"), "b \t1\nc\t3\n").unwrap();
    assert_eq!(records(dir, &["delete", "w.tsv", "b "]).0, 0);
    assert_eq!(records(dir, &["keys", "w.tsv"]).1, "c\n");
    // A reset of the defaults is a line there too.
    fs::write(dir.join("d.tsv"), "#_defaults_#\tX\tY\na\t1\nb\t2\n").unwrap();
    assert_eq!(records(dir, &["delete", "d.tsv", "#_defaults_#"]).0, 0);
    assert_eq!(
        file(dir, "d.tsv"),
        "#_defaults_#\tX\tY\na\t1\nb\t2\n#_defaults_#\n"
    );
    // pop and popitem delete the same way.
    fs::write(dir.join("p.tsv"), "a\t1\nb\t2\n").unwrap();
    assert_eq!(records(dir, &["pop", "p.tsv", "a"]).1, "a\t1\n");
    assert_eq!(records(dir, &["popitem", "p.tsv"]).1, "b\t2\n");
    assert_eq!(file(dir, "p.tsv"), "a\t1\nb\t2\na\nb\n");
    // No keyed line yet: nothing is written, and an empty file stays empty.
    for (name, text) in [("e.tsv", ""), ("c.tsv", "#h\n\n#c\n")] {
        fs::write(dir.join(name), text).unwrap();
        assert_eq!(records(dir, &["delete", name, "k", "#_defaults_#"]).0, 0);
        assert_eq!(file(dir, name), text);
    }
    // One column: the lines of the keys go, whether or not the key as given has a blank at its
    // end. A tab there is the key's own (`a<sep>`), which no line of it has.
    fs::write(dir.join("o.tsv"), "#h\na\nb \nc\nb\n").unwrap();
    assert_eq!(records(dir, &["delete", "o.tsv", "b ", "a\t"]).0, 0);
    assert_eq!(file(dir, "o.tsv"), "#h\na\nc\n");
    // A reset of the defaults there would be a row, to TSVZ.py too: none is written.
    assert_eq!(records(dir, &["delete", "o.tsv", "#_defaults_#"]).0, 0);
    assert_eq!(file(dir, "o.tsv"), "#h\na\nc\n");
}

#[test]
fn a_loose_delete_of_a_key_of_only_whitespace_writes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    // A key of only whitespace names nothing: a reader skips a line whose key is only
    // whitespace, as TSVZ.py does. A tab, the delimiter, is written `<sep>`, and is a key.
    fs::write(dir.join("m.tsv"), "b\t1\n \t2\nc\t3\n").unwrap();
    assert_eq!(records(dir, &["keys", "m.tsv"]).1, "b\nc\n");
    for key in [" ", " \r\u{a0}"] {
        let (code, _, err) = records(dir, &["-v", "delete", "m.tsv", key]);
        assert_eq!((code, err.as_str()), (0, ""), "{key:?}");
    }
    fs::write(dir.join("t.tsv"), "b\t1\n<sep>\t2\n").unwrap();
    assert_eq!(records(dir, &["delete", "t.tsv", "\t"]).0, 0);
    assert_eq!(file(dir, "t.tsv"), "b\t1\n<sep>\t2\n<sep>\n");
    assert_eq!(records(dir, &["keys", "t.tsv"]).1, "b\n");
    let (code, _, err) = records(dir, &["-v", "delete", "m.tsv", " ", "zz"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("appended 1 tombstones"), "{err}");
    assert_eq!(file(dir, "m.tsv"), "b\t1\n \t2\nc\t3\nzz\n");
    // At one column too.
    fs::write(dir.join("o.tsv"), "a\n \nb\n").unwrap();
    assert_eq!(records(dir, &["delete", "o.tsv", " "]).0, 0);
    assert_eq!(file(dir, "o.tsv"), "a\n \nb\n");
    assert_eq!(records(dir, &["keys", "o.tsv"]).1, "a\nb\n");
}

/// A delete in a loose file of one column reads all of it, and says once what it is warned of; one that
/// only appends deletions, or writes nothing, reads no row and says nothing, as a `set` does.
#[test]
fn a_loose_delete_says_once_what_the_rows_it_reads_warn_of() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let gz = |t: &[u8]| tsvz::codec::encode_member(tsvz::name::Codec::Gzip, t).unwrap();
    for (text, said) in [
        (&b"#\xff\na\nb\n"[..], 1),
        (b"#\xff\na\t1\n", 0),
        (b"#\xff\n", 0),
    ] {
        for (name, bytes) in [("w.tsv", text.to_vec()), ("w.tsv.gz", gz(text))] {
            fs::write(dir.join(name), bytes).unwrap();
            let (code, _, err) = records(dir, &["delete", name, "zz"]);
            assert_eq!(code, 0, "{name}: {err}");
            assert_eq!(err.lines().count(), said, "{name}: {err}");
            let line_1 = format!("{name}: line 1 is not valid UTF-8");
            assert_eq!(err.matches(&line_1).count(), said, "{name}: {err}");
        }
    }
}

/// A file whose only lines have a key of only whitespace has no keyed line and no row (a reader
/// skips such lines, as TSVZ.py does): `popitem` finds nothing, and a delete writes nothing there,
/// since a key alone would set one column and be a row.
#[test]
fn a_file_of_blank_keys_has_no_row_and_a_delete_writes_nothing_there() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    for text in [" \t5\n", "#h\n \n\x0b\t2\n"] {
        fs::write(dir.join("n.tsv"), text).unwrap();
        let rows = records(dir, &["len", "n.tsv"]).1;
        let rows: usize = rows.trim().parse().unwrap();
        for _ in 0..rows {
            assert_eq!(records(dir, &["popitem", "n.tsv"]).0, 0, "{text:?}");
        }
        assert_eq!(records(dir, &["popitem", "n.tsv"]).0, 3, "{text:?}");
        assert_eq!(records(dir, &["keys", "n.tsv"]).1, "", "{text:?}");
    }
    fs::write(dir.join("z.tsv"), " \t5\n").unwrap();
    assert_eq!(records(dir, &["delete", "z.tsv", "zz"]).0, 0);
    assert_eq!(file(dir, "z.tsv"), " \t5\n");
}

/// `popitem` until the file is empty: it ends within as many calls as there are keys, so a loop
/// that drains a file ends. A line whose key is only whitespace is no row.
#[test]
fn popitem_drains_a_loose_file_with_a_blank_key() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    for (name, text, rows) in [
        ("m.tsv", " \t2\na\t1\nb\t3\n", 2),
        ("o.tsv", "a\n \nb\n", 2),
    ] {
        fs::write(dir.join(name), text).unwrap();
        let mut popped = Vec::new();
        for _ in 0..rows {
            let (code, out, err) = records(dir, &["popitem", name]);
            assert_eq!((code, err.as_str()), (0, ""), "{name}");
            popped.push(out);
        }
        popped.sort();
        popped.dedup();
        assert_eq!(popped.len(), rows, "{name}: each call pops another row");
        assert_eq!(records(dir, &["popitem", name]).0, 3, "{name}: then empty");
        assert_eq!(records(dir, &["keys", name]).1, "", "{name}");
    }
}

#[test]
fn a_loose_delete_of_more_than_one_column_reads_no_further_than_its_first_keyed_line() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    // Line 2 holds bytes that are no UTF-8: a read of it warns, and one that stops at line 1 does
    // not get there.
    fs::write(dir.join("m.tsv"), b"a\t1\n\xff\t2\n").unwrap();
    let (code, _, err) = records(dir, &["delete", "m.tsv", "zz"]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(
        records(dir, &["len", "m.tsv"])
            .2
            .contains("line 2 is not valid UTF-8")
    );
}

#[test]
fn a_loose_row_of_blank_cells_is_a_deletion_but_at_one_column() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("t.tsv"), "a\t1\nb\t2\nb\t\t \n").unwrap();
    assert_eq!(records(dir, &["keys", "t.tsv"]).1, "a\n");
    assert_eq!(records(dir, &["set", "t.tsv", "a", ""]).0, 0);
    assert_eq!(records(dir, &["len", "t.tsv"]).1, "0\n");
    fs::write(dir.join("one.tsv"), "a\nb\t\n").unwrap();
    assert_eq!(records(dir, &["read", "one.tsv"]).1, "a\nb\t\n");
}

#[test]
fn a_loose_scrub_and_clear_keep_what_tsvz_py_reads() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    // #_defaults_# lines stay in place (TSVZ.py fills the empty cells after them); a key's
    // last line takes its first one's place only where no such line lies between them.
    let text = "#h\tx\ty\n#_defaults_#\tP\tQ\na\t1\t\nb\t\t2\n#c\na\t3\t\n#_defaults_#\tR\nb\t\t4\nc\t\t\n";
    fs::write(dir.join("t.tsv"), text).unwrap();
    assert_eq!(records(dir, &["scrub", "t.tsv"]).0, 0);
    assert_eq!(
        file(dir, "t.tsv"),
        "#h\tx\ty\n#_defaults_#\tP\tQ\na\t3\t\nb\t\t2\n#_defaults_#\tR\nb\t\t4\n"
    );
    assert_eq!(records(dir, &["clear", "t.tsv"]).0, 0);
    assert_eq!(
        file(dir, "t.tsv"),
        "#h\tx\ty\n#_defaults_#\tP\tQ\n#_defaults_#\tR\n"
    );
}

#[test]
fn a_loose_rewrite_keeps_the_bytes_after_the_last_newline() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    // Both read that line as a row; a scrub and a one-column delete leave it where it is.
    fs::write(dir.join("s.tsv"), "#h\na\t1\na\t2\nb\t9").unwrap();
    assert_eq!(records(dir, &["scrub", "s.tsv"]).0, 0);
    assert_eq!(file(dir, "s.tsv"), "#h\na\t2\nb\t9");
    fs::write(dir.join("o.tsv"), "a\nb\nc\nd").unwrap();
    assert_eq!(records(dir, &["delete", "o.tsv", "b"]).0, 0);
    assert_eq!(file(dir, "o.tsv"), "a\nc\nd");
    // A key with whitespace at its end names the key without it, as TSVZ.py reads it.
    fs::write(dir.join("w.tsv"), "a \nb\nc\n").unwrap();
    assert_eq!(records(dir, &["delete", "w.tsv", "a "]).0, 0);
    assert_eq!(file(dir, "w.tsv"), "b\nc\n");
}

#[test]
fn a_write_of_no_row_to_a_compressed_loose_file_leaves_its_bytes() {
    // `set f.tsv.gz -` or `append f.tsv.gz -` with empty input, or comments only, writes no row,
    // so no member: a job that pipes in a possibly empty list does not grow the file (0.2.1 wrote
    // nothing; 0.2.2's first build appended a member of a newline each time).
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let gz = tsvz::codec::encode_member(tsvz::name::Codec::Gzip, b"a\t1\nb\t2").unwrap();
    fs::write(dir.join("f.tsv.gz"), &gz).unwrap();
    for (op, input) in [
        ("set", ""),
        ("set", "#c\n"),
        ("append", ""),
        ("append", "#c\n"),
    ] {
        let (code, _, err) = run_in(dir, &[op, "f.tsv.gz", "-"], input.as_bytes());
        assert_eq!(code, 0, "{op} {input:?}: {err}");
        assert_eq!(
            fs::read(dir.join("f.tsv.gz")).unwrap(),
            gz,
            "{op} {input:?}"
        );
    }
    assert_eq!(run_in(dir, &["set", "f.tsv.gz", "c", "3"], b"").0, 0);
    assert_eq!(records(dir, &["keys", "f.tsv.gz"]).1, "a\nb\nc\n");
}

#[test]
fn a_loose_rewrite_keeps_the_lines_it_keeps_as_they_are() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    // CRLF lines stay CRLF, in a scrub, a delete and a clear alike.
    fs::write(dir.join("a.tsv"), "#h\r\na\t1\r\nb\t2\r\n\r\na\t3\r\n").unwrap();
    assert_eq!(records(dir, &["scrub", "a.tsv"]).0, 0);
    assert_eq!(file(dir, "a.tsv"), "#h\r\na\t3\r\nb\t2\r\n");
    fs::write(dir.join("o.tsv"), "#h\r\na\r\nb\r\nc\r\n").unwrap();
    assert_eq!(records(dir, &["delete", "o.tsv", "b"]).0, 0);
    assert_eq!(file(dir, "o.tsv"), "#h\r\na\r\nc\r\n");
    assert_eq!(records(dir, &["clear", "a.tsv"]).0, 0);
    assert_eq!(file(dir, "a.tsv"), "#h\r\n");
}

#[test]
fn the_delimiter_option() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("t.tsv"), "k;v\n").unwrap();
    assert_eq!(records(dir, &["-d", ";", "get", "t.tsv", "k"]).1, "k;v\n");
    assert_eq!(records(dir, &["-d", ";", "set", "t.tsv", "j", "w\tx"]).0, 0);
    assert_eq!(file(dir, "t.tsv"), "k;v\nj;w\tx\n");
    fs::write(dir.join("s.tsvz"), "k\tv\n").unwrap();
    let (code, out, err) = records(dir, &["-d", ";", "get", "s.tsvz", "k"]);
    assert_eq!((code, out.as_str()), (0, "k\tv\n"));
    assert!(err.contains("-d ignored"), "{err}");
    let (_, _, quiet) = records(dir, &["-q", "-d", ";", "get", "s.tsvz", "k"]);
    assert_eq!(quiet, "");
}

/// A loose `set` writes nothing that a reader could not read back as it was set: not a cell whose
/// encoding holds the delimiter (`-d e`: `<sep>` has an `e`), not a key that begins with `#` or a
/// NUL, or is only whitespace. Each is refused, as 0.2.0 refused the first, with nothing written.
#[test]
fn a_loose_set_that_could_not_be_read_back_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("t.tsv"), "a\t1\n").unwrap();
    // Each refusal names its cause.
    for (args, cause) in [
        (&["set", "t.tsv", "#tag", "1"][..], "begins with `#`"),
        (&["set", "t.tsv", " ", "1"], "is empty or only whitespace"),
        (&["set", "t.tsv", "#_rotate_#", "1"], "begins with `#`"),
        (
            &["set", "t.tsv", "k</LF/>", "1"],
            "holds `</sep/>` or `</LF/>`",
        ),
        (
            &["set", "t.tsv", "k", "</sep/>"],
            "holds `</sep/>` or `</LF/>`",
        ),
        // A key that reads back (`#_defaults_#` is no comment) beside a value that does not: the
        // value is named, not the key.
        (
            &["set", "t.tsv", "#_defaults_#", "x</sep/>"],
            "the value \"x</sep/>\" holds",
        ),
        // A key that begins with `#_defaults_#` is no comment: its own cause is named.
        (
            &["set", "t.tsv", "#_defaults_#</sep/>", "1"],
            "the key \"#_defaults_#</sep/>\" holds",
        ),
    ] {
        let (code, _, err) = records(dir, args);
        assert!(code == 1 && err.contains(cause), "{args:?} {err}");
        assert_eq!(file(dir, "t.tsv"), "a\t1\n", "{args:?}");
    }
    // A comment is no key, and a delete of one is no failure: it writes nothing.
    assert_eq!(records(dir, &["delete", "t.tsv", "#tag"]).0, 0);
    assert_eq!(file(dir, "t.tsv"), "a\t1\n");
    let (code, _, err) = records(dir, &["-d", "e", "set", "e.tsv", "k", "hello"]);
    assert!(
        code == 1 && err.contains("holds the delimiter `e`"),
        "{err}"
    );
    assert!(fs::read(dir.join("e.tsv")).is_ok_and(|f| f.is_empty()) || !dir.join("e.tsv").exists());
    // `</sep/>` holds an `e`: a reader splits the cell there before it would decode the token.
    let (code, _, err) = records(dir, &["-d", "e", "set", "e.tsv", "k", "</sep/>"]);
    assert!(
        code == 1 && err.contains("holds the delimiter `e`"),
        "{err}"
    );
    assert_eq!(records(dir, &["-d", "e", "set", "e.tsv", "k", "hllo"]).0, 0);
    assert_eq!(file(dir, "e.tsv"), "\nkehllo\n");
    // `-d '#'`: the key `#tag` is written `<sep>tag`, which reads back; the value is what fails.
    fs::write(dir.join("h.tsv"), "k#v\n").unwrap();
    let (code, _, err) = records(dir, &["-d", "#", "set", "h.tsv", "#tag", "x</sep/>"]);
    assert!(
        code == 1 && err.contains("the value \"x</sep/>\" holds"),
        "{err}"
    );
    assert_eq!(file(dir, "h.tsv"), "k#v\n");
}

/// A key alone (`set FILE KEY`) is refused as a key with a value is: in a file of one column, or
/// with no keyed line yet, it is a row, and one no reader reads back (0.2.0 wrote `#tag` and
/// listed ` `; 0.2.1's first build wrote both and listed neither). A `delete` of such a key writes
/// nothing and is no failure, and the keys beside it are deleted.
#[test]
fn a_loose_key_alone_that_could_not_be_read_back_is_refused_and_its_delete_is_not() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("one.tsv"), "a\nb\n").unwrap();
    for (key, cause) in [
        (" ", "is empty or only whitespace"),
        ("#tag", "begins with `#`"),
        ("#_rotate_#", "begins with `#`"),
    ] {
        let (code, _, err) = records(dir, &["set", "one.tsv", key]);
        assert!(code == 1 && err.contains(cause), "{key:?}: {code} {err}");
        assert_eq!(file(dir, "one.tsv"), "a\nb\n", "{key:?}");
        assert_eq!(records(dir, &["delete", "one.tsv", key]).0, 0, "{key:?}");
        assert_eq!(file(dir, "one.tsv"), "a\nb\n", "{key:?}");
    }
    // At more than one column a delete of it would be a tombstone: none is written, and `b` goes.
    fs::write(dir.join("m.tsv"), "a\t1\nb\t2\n").unwrap();
    assert_eq!(records(dir, &["delete", "m.tsv", "#tag"]).0, 0);
    assert_eq!(file(dir, "m.tsv"), "a\t1\nb\t2\n");
    let (code, _, err) = records(dir, &["delete", "m.tsv", "#tag", "b"]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(file(dir, "m.tsv"), "a\t1\nb\t2\nb\n");
    // A file with no keyed line yet: the same.
    fs::write(dir.join("new.tsv"), "#h\n").unwrap();
    assert_eq!(records(dir, &["set", "new.tsv", "#tag"]).0, 1);
    assert_eq!(file(dir, "new.tsv"), "#h\n");
    // `-d e`: `hello` holds the delimiter in itself, so no row of that file has it; `xyz` goes.
    fs::write(dir.join("d.tsv"), "ae1\nxyze2\n").unwrap();
    let (code, _, err) = records(dir, &["-d", "e", "delete", "d.tsv", "hello", "xyz"]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(records(dir, &["-d", "e", "keys", "d.tsv"]).1, "a\n");
    assert_eq!(file(dir, "d.tsv"), "ae1\nxyze2\nxyz\n");
}

/// A loose key is named as a reader names its cell (`loose::name`): `$'a\n'` is the key of the
/// line `a<LF>`, not `a`, by argument and by standard input, in a file of more than one column
/// and of one (0.2.1's first builds named it `a`, and `delete`, `get`, `has`, `pop` and
/// `popitem` acted on row `a`; 0.2.0 refused it or exited 3).
#[test]
fn a_loose_key_with_a_line_break_at_its_end_names_its_own_row() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let bulk = |args: &[&str], stdin: &[u8]| {
        let mut all = vec!["--format", "records"];
        all.extend_from_slice(args);
        run_in(dir, &all, stdin)
    };
    let keys = |name: &str| records(dir, &["keys", name]).1;
    let m = "k\tv\na\t0\na<LF>\t1\nb\t2\n";
    let o = "a\na<LF>\nb\n";
    for (init, after_delete, keys_after) in [
        (m, format!("{m}a<LF>\n"), "k\na\nb\n"),
        (o, "a\nb\n".to_string(), "a\nb\n"),
    ] {
        fs::write(dir.join("f.tsv"), init).unwrap();
        let row = if init == m { "a<LF>\t1\n" } else { "a<LF>\n" };
        assert_eq!(
            records(dir, &["get", "f.tsv", "a\n"]),
            (0, row.into(), "".into())
        );
        assert_eq!(records(dir, &["has", "f.tsv", "a\n"]).0, 0);
        assert_eq!(records(dir, &["delete", "f.tsv", "a\n"]).0, 0);
        assert_eq!(file(dir, "f.tsv"), after_delete);
        assert_eq!(keys("f.tsv"), keys_after);
        fs::write(dir.join("f.tsv"), init).unwrap();
        assert_eq!(
            records(dir, &["pop", "f.tsv", "a\n"]),
            (0, row.into(), "".into())
        );
        assert_eq!(keys("f.tsv"), keys_after);
        fs::write(dir.join("f.tsv"), init).unwrap();
        assert_eq!(bulk(&["delete", "f.tsv", "-"], b"a<LF>\n").0, 0);
        assert_eq!(file(dir, "f.tsv"), after_delete);
        // `a` itself is still `a`.
        fs::write(dir.join("f.tsv"), init).unwrap();
        assert_eq!(records(dir, &["delete", "f.tsv", "a"]).0, 0);
        let after_a = if init == m {
            "k\na<LF>\nb\n"
        } else {
            "a<LF>\nb\n"
        };
        assert_eq!(keys("f.tsv"), after_a);
    }
    // A file with only `a`: `$'a\n'` names no row of it.
    fs::write(dir.join("f.tsv"), "k\tv\na\t0\n").unwrap();
    for op in ["get", "has", "pop"] {
        assert_eq!(records(dir, &[op, "f.tsv", "a\n"]).0, 3, "{op}");
    }
    assert_eq!(file(dir, "f.tsv"), "k\tv\na\t0\n");
    // `popitem` takes each row once: its delete names the row it took.
    fs::write(dir.join("f.tsv"), "k\tv\na\t0\na<LF>\t1\n").unwrap();
    assert_eq!(records(dir, &["popitem", "f.tsv"]).1, "a<LF>\t1\n");
    assert_eq!(records(dir, &["popitem", "f.tsv"]).1, "a\t0\n");
    assert_eq!(keys("f.tsv"), "k\n");
    // A key alone and a set of `a<LF>` name the same row as the delete.
    fs::write(dir.join("f.tsv"), m).unwrap();
    assert_eq!(records(dir, &["set", "f.tsv", "a\n"]).0, 0);
    assert_eq!(keys("f.tsv"), "k\na\nb\n");
    assert_eq!(records(dir, &["set", "f.tsv", "a\n", "5"]).0, 0);
    assert_eq!(records(dir, &["get", "f.tsv", "a\n"]).1, "a<LF>\t5\n");
}

/// A key or value with whitespace at its end is written as a reader names it, without it; one
/// that no row can have is refused, and its delete writes nothing.
#[test]
fn a_loose_write_names_its_cells_as_a_reader_does() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("f.tsv"), "k\tv\n").unwrap();
    assert_eq!(records(dir, &["set", "f.tsv", "a ", "5 "]).0, 0);
    assert_eq!(file(dir, "f.tsv"), "k\tv\na\t5\n");
    assert_eq!(records(dir, &["get", "f.tsv", "a "]).1, "a\t5\n");
    // `</sep/>` reads back as `<sep>`: no row has it, so its delete is nothing.
    fs::write(dir.join("g.tsv"), "k\tv\n</sep/>\t1\n").unwrap();
    assert_eq!(
        records(dir, &["delete", "g.tsv", "</sep/>"]),
        (0, "".into(), "".into())
    );
    assert_eq!(file(dir, "g.tsv"), "k\tv\n</sep/>\t1\n");
    // setdefault's marker check names the key as a reader does (`#_defaults_# `).
    assert_eq!(
        records(dir, &["setdefault", "f.tsv", "#_defaults_# ", "x"]).0,
        2
    );
    assert_eq!(file(dir, "f.tsv"), "k\tv\na\t5\n");
    // Bulk input: each line that a reader reads as something, `#_defaults_# ` as a line of defaults and
    // `#_defaults_#x` as a row; the others that begin with `#` are comments.
    let all = ["--format", "records", "set", "f.tsv", "-"];
    assert_eq!(run_in(dir, &all, b"#_defaults_#\tD\n#c\tx\nb\t2\n").0, 0);
    assert_eq!(file(dir, "f.tsv"), "k\tv\na\t5\n#_defaults_#\tD\nb\t2\n");
    let before = file(dir, "f.tsv");
    let del = ["--format", "records", "delete", "f.tsv", "-"];
    assert_eq!(
        run_in(dir, &del, b"#_defaults_# \tP\n#_defaults_#x\t1\n").0,
        0
    );
    let gone = before + "#_defaults_#\n#_defaults_#x\n";
    assert_eq!(file(dir, "f.tsv"), gone);
    assert_eq!(
        run_in(dir, &all, b"#_defaults_#x\t1\n#_defaults_# \tP\n").0,
        0
    );
    let set = gone + "#_defaults_#x\t1\n#_defaults_#\tP\n";
    assert_eq!(file(dir, "f.tsv"), set);
    // setdefault on a file that is not there names the key as a reader does, as every loose key
    // is (0.2.0 and the build before this named `a ` as given).
    assert_eq!(
        records(dir, &["setdefault", "n.tsv", "a ", "5"]),
        (0, "a\t5\n".into(), "".into())
    );
    assert_eq!(file(dir, "n.tsv"), "\na\t5\n");
    assert_eq!(records(dir, &["keys", "n.tsv"]).1, "a\n");
}

/// `setdefault` of a missing key in a loose file prints the row a reader then reads, as `get`
/// does, as TSVZ.py 5.18's does: a cell without the whitespace at its end, blank cells filled by
/// the `#_defaults_#` line in force, and no row (3) for a line of blank values, which a reader
/// reads as a deletion (0.2.1 printed the cells given, padded with blanks, and exited 0).
#[test]
fn a_loose_setdefault_prints_the_row_a_reader_then_reads() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("f.tsv"), "k\tv\tw\n").unwrap();
    let printed = |args: &[&str]| {
        let (code, out, err) = records(dir, args);
        assert!(err.is_empty(), "{args:?}: {err}");
        (code, out)
    };
    assert_eq!(
        printed(&["setdefault", "f.tsv", "n", "x "]),
        (0, "n\tx\t\n".into())
    );
    assert_eq!(printed(&["setdefault", "f.tsv", "m", ""]), (3, "".into()));
    assert_eq!(records(dir, &["has", "f.tsv", "m"]).0, 3);
    fs::write(dir.join("g.tsv"), "#_defaults_#\tP\tQ\nk\tv\tw\n").unwrap();
    assert_eq!(
        printed(&["setdefault", "g.tsv", "z", "", "r"]),
        (0, "z\tP\tr\n".into())
    );
    // A live key's row is printed as before.
    assert_eq!(
        printed(&["setdefault", "g.tsv", "k", "other"]),
        (0, "k\tv\tw\n".into())
    );
}

/// Bulk input to a loose file loses the NULs at a line's start, as a reader does (0.2.0 and the
/// 0.2.1 build before it wrote the line with them, and a reader read the key without them; the
/// key check of 0.2.1's first fix round refused the whole input for it).
#[test]
fn bulk_input_to_a_loose_file_drops_the_nuls_at_the_start_of_a_line() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let (code, _, err) = run_in(
        dir,
        &["--format", "records", "set", "b.tsv", "-"],
        b"a\t1\n\0c\t2\n\0\0\nb\t3\n",
    );
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(file(dir, "b.tsv"), "\na\t1\nc\t2\nb\t3\n");
    assert_eq!(records(dir, &["keys", "b.tsv"]).1, "a\nc\nb\n");
    // A key alone: the tombstone of the key a reader reads.
    let (code, _, err) = run_in(
        dir,
        &["--format", "records", "delete", "b.tsv", "-"],
        b"\0a\n",
    );
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(records(dir, &["keys", "b.tsv"]).1, "c\nb\n");
    assert_eq!(file(dir, "b.tsv"), "\na\t1\nc\t2\nb\t3\na\n");
}

/// Peak RSS in KiB of `tsvz ARGS` run in `dir`, read with wait4 so no other child counts.
#[cfg(target_os = "linux")]
#[allow(clippy::zombie_processes)] // reaped by wait4 below, which also reads its peak RSS
fn peak_rss_kib(dir: &Path, args: &[&str]) -> (String, i64) {
    use std::io::Read;
    let mut child = tsvz()
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    let mut status = 0;
    // SAFETY: an all-zero rusage is valid; wait4 reaps exactly this child and fills it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::wait4(child.id() as i32, &mut status, 0, &mut usage) },
        child.id() as i32
    );
    (out, usage.ru_maxrss)
}

#[cfg(target_os = "linux")]
#[test]
fn many_small_compressed_members_read_in_bounded_memory() {
    let d = tempfile::tempdir().unwrap();
    let mut part = Vec::new();
    for i in 0..10_000 {
        part.extend(
            tsvz::codec::encode_member(tsvz::name::Codec::Gzip, format!("k{i}\tv\n").as_bytes())
                .unwrap(),
        );
    }
    fs::write(d.path().join("s.tsvz.gz"), &part).unwrap();
    let (out, kib) = peak_rss_kib(d.path(), &["--format", "records", "len", "s.tsvz.gz"]);
    assert_eq!(out, "10000\n");
    assert!(
        kib < 64 * 1024,
        "reading a {} KiB part of 10,000 members peaked at {kib} KiB",
        part.len() / 1024
    );
}

/// A loose `scrub` and `clear` work on the lines they keep and read no row. On this file (11.7
/// MiB, the shape of a 228 MiB one measured the same way, 2026-11-16) the test build peaked at
/// 3.0 and 5.8 times its size for `clear` and `scrub`; with every row also built, at 8.2 and 11.5
/// times. So 7 and 9 times are between the two.
#[cfg(target_os = "linux")]
#[test]
fn a_loose_scrub_and_clear_read_no_row() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let mut text = String::from("#key\tv1\tv2\tv3\n");
    for i in 0..200_000u64 {
        let x = i
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        text.push_str(&format!("key{i:07}\t{x:016x}\t{x:016x}\tsome text here\n"));
    }
    let size = text.len() as i64 / 1024;
    let mut over = Vec::new();
    for (op, times) in [("clear", 7), ("scrub", 9)] {
        fs::write(dir.join("big.tsv"), &text).unwrap();
        let (_, kib) = peak_rss_kib(dir, &[op, "big.tsv"]);
        if kib >= times * size {
            over.push(format!("a loose {op} of {size} KiB peaked at {kib} KiB"));
        }
    }
    assert!(over.is_empty(), "{over:?}");
}

/// A delete in a compressed loose file of more than one column reads as far as its first keyed line, in
/// whichever member that is, and not to the member's check: damage behind it is no matter to a deletion
/// that is appended.
#[test]
fn a_compressed_loose_delete_reads_no_further_than_its_first_keyed_line() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let gz = |t: &str| tsvz::codec::encode_member(tsvz::name::Codec::Gzip, t.as_bytes()).unwrap();
    let mut rows = String::new();
    for i in 0..20_000u64 {
        let x = i
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        rows.push_str(&format!("key{i:07}\t{x:016x}\t{x:016x}\tsome text here\n"));
    }
    let header = "#key\tv1\tv2\tv3\n";
    let one = gz(&format!("{header}{rows}"));
    let mut bad = one.clone();
    let middle = bad.len() / 2;
    bad[middle] ^= 0xff;
    let mut second = gz(&rows);
    let middle = second.len() / 2;
    second[middle] ^= 0xff;
    // (a header that a member holds alone is what a `clear` and a later write leave)
    for (name, bytes, damaged) in [
        ("ok.tsv.gz", one, false),
        ("bad.tsv.gz", bad, true),
        ("two.tsv.gz", [gz(header), second].concat(), true),
    ] {
        fs::write(dir.join(name), &bytes).unwrap();
        let err = records(dir, &["len", name]).2;
        assert_eq!(err.contains("corrupt"), damaged, "{name}: {err}");
        let (code, _, err) = records(dir, &["delete", name, "key0000005"]);
        assert_eq!((code, err.as_str()), (0, ""), "{name}");
        assert_eq!(records(dir, &["has", name, "key0000005"]).0, 3, "{name}");
        assert_eq!(records(dir, &["has", name, "key0000006"]).0, 0, "{name}");
        assert!(fs::read(dir.join(name)).unwrap().starts_with(&bytes));
    }
}

/// A compressed loose delete decides from the file as the whole read sees it, also when a member
/// that holds only comment lines is cut short and members of rows follow. A look at the first
/// lines alone fed the cut member's decoder the next member's bytes, and took the garbage that
/// came out for a keyed line, so that it gave a wrong column count: the delete then failed with
/// "the file kept changing", or decided from a wrong column count (in the files that found it, a key
/// alone written at one column, so that a `popitem` loop never ended). The tiny files below: a gzip member cut inside its data and a
/// member `z`, and the same in zstd.
#[test]
fn a_compressed_loose_delete_after_a_cut_comment_member_decides_as_the_whole_read_does() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let gz = |t: &[u8]| tsvz::codec::encode_member(tsvz::name::Codec::Gzip, t).unwrap();
    // 600 comment lines of random words (about half with a tab), so that the member is a few KiB of
    // dynamic Huffman codes, cut at 63 points: the look failed at 5 of them at two columns and
    // at 1 at one (counted on the build before the look was removed, 0e0e128).
    let mut x = 0x1234_5678_9abc_def1u64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let words = [
        "alpha", "beta", "gamma", "delta", "x", "yy", "zzz", "key", "\t", "0", "17",
    ];
    let mut comments = String::new();
    for _ in 0..600 {
        comments.push('#');
        for _ in 0..3 + next() % 12 {
            comments.push_str(words[(next() % words.len() as u64) as usize]);
            comments.push(' ');
        }
        comments.push('\n');
    }
    let member = gz(comments.as_bytes());
    for one in [false, true] {
        let rows: String = (0..200)
            .map(|i| match one {
                true => format!("k{i}x{}\n", next() % 1000),
                false => format!("k{i}\t{:016x}\n", next()),
            })
            .collect();
        let tail = gz(rows.as_bytes());
        let name = "c.tsv.gz";
        for i in 1..64 {
            let cut = member.len() * i / 64;
            fs::write(dir.join(name), [&member[..cut], &tail[..]].concat()).unwrap();
            let why = format!("one column {one}, cut at {cut} of {} bytes", member.len());
            let keys = records(dir, &["keys", name]).1;
            assert_eq!(keys.lines().count(), 200, "{why}");
            let key = keys.lines().nth(7).unwrap().to_string();
            assert!(key.starts_with("k7"), "{why}: {key}");
            let (code, _, err) = records(dir, &["delete", name, &key]);
            assert_eq!(code, 0, "{why}: {err}");
            // (a deletion that is appended reads no row, and so says nothing)
            assert_eq!(
                err.matches("cut short").count(),
                usize::from(one),
                "{why}: {err}"
            );
            assert_eq!(
                records(dir, &["has", name, &key]).0,
                3,
                "{why}: still there"
            );
            let keys = records(dir, &["keys", name]).1;
            assert_eq!(keys.lines().count(), 199, "{why}: a key alone is now a row");
            // A `popitem` loop ends: it empties the file in as many calls as it has keys.
            if one && i % 16 == 0 {
                for n in 0..199 {
                    let (code, out, _) = records(dir, &["popitem", name]);
                    assert_eq!(code, 0, "{why}: popitem {n}");
                    assert!(!out.is_empty(), "{why}: popitem {n}");
                }
                assert_eq!(records(dir, &["popitem", name]).0, 3, "{why}: then empty");
            }
            for e in fs::read_dir(dir).unwrap() {
                let e = e.unwrap().path();
                if e.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains("damaged-")
                {
                    fs::remove_file(e).unwrap();
                }
            }
        }
    }
    // The tiny files: a member cut inside its data, then a member `z`.
    let hex = |s: &str| -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    };
    let mut tiny = vec![(
        "t.tsv.gz",
        hex(concat!(
            "1f8b08000000000000ff05c16d9381400000e0cffc8bb45d87a9bb3aed184d3b8d954aa7a1440c66bd2c",
            "75251179f9f5f73c1f8b08000000000000ffabe202009d6adc7402000000"
        )),
    )];
    if tsvz::name::Codec::Zstd.supported() {
        tiny.push((
            "t.tsv.zst",
            hex("28b52ffd2419c900006b300928b52ffd24021100007a0a10007838"),
        ));
    }
    for (name, bytes) in tiny {
        fs::write(dir.join(name), &bytes).unwrap();
        // (0e0e128 read the zstd one with a byte-order mark before `z`: the cut member's dropped
        // bytes were three, and the next line began at offset 3)
        let before = records(dir, &["keys", name]).1;
        assert_eq!(before, "z\n", "{name}");
        let (code, _, err) = records(dir, &["delete", name, "k0"]);
        assert_eq!(code, 0, "{name}: {err}");
        assert_eq!(
            records(dir, &["keys", name]).1,
            before,
            "{name}: k0 became a row"
        );
    }
}

/// A delete of a key that is not there changes nothing: a compressed file of one column too,
/// whose bytes a rewrite would change (here it holds two members, which one member replaces).
#[test]
fn a_one_column_delete_that_removes_no_line_writes_and_says_nothing() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("o.tsv"), "#h\na\nb \nc\nb\n").unwrap();
    let (code, _, err) = records(dir, &["-v", "delete", "o.tsv", "zz"]);
    assert_eq!((code, err.as_str()), (0, ""), "nothing was rewritten");
    assert_eq!(file(dir, "o.tsv"), "#h\na\nb \nc\nb\n");
    let gz = |t: &str| tsvz::codec::encode_member(tsvz::name::Codec::Gzip, t.as_bytes()).unwrap();
    let bytes = [gz("#h\na\n"), gz("b\n")].concat();
    fs::write(dir.join("c.tsv.gz"), &bytes).unwrap();
    let (code, _, err) = records(dir, &["-v", "delete", "c.tsv.gz", "zz"]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(fs::read(dir.join("c.tsv.gz")).unwrap(), bytes);
    assert_eq!(records(dir, &["delete", "c.tsv.gz", "a"]).0, 0);
    assert_eq!(records(dir, &["keys", "c.tsv.gz"]).1, "b\n");
}

/// `gzip -c >> jobs.tsv.gz` in several pieces: a `pop` or `delete` took what was there of its block out of the list, and its jobs were gone.
#[test]
fn a_compressed_job_list_keeps_the_block_that_a_program_is_just_writing() {
    use std::io::Write;
    use tsvz::name::Codec;
    for (ext, codec) in [
        ("gz", Codec::Gzip),
        ("bz2", Codec::Bzip2),
        ("xz", Codec::Xz),
        ("zst", Codec::Zstd),
    ] {
        let name = format!("jobs.tsv.{ext}");
        let member = |t: &str| tsvz::codec::encode_member(codec, t.as_bytes()).unwrap();
        let first = member("job0\njob1\njob2\n");
        let late: String = (0..500).map(|i| format!("late{}\n", i * 7919)).collect();
        let block = member(&late);
        let (half, rest) = block.split_at(block.len() / 2);
        for (args, given, left) in [
            (&["popitem"][..], "job2\n", "job0\njob1\n"),
            (&["popitem", "first"], "job0\n", "job1\njob2\n"),
            (&["pop", "job1"], "job1\n", "job0\njob2\n"),
            (&["delete", "job1", "late0"], "", "job0\njob2\n"),
        ] {
            let what = format!("{name} {args:?}");
            let d = tempfile::tempdir().unwrap();
            let (dir, p) = (d.path(), d.path().join(&name));
            let command = [&args[..1], &[&name], &args[1..]].concat();
            fs::write(&p, [&first, half].concat()).unwrap();
            // (a `gzip -c >>` has the list open as long as it writes)
            let mut file = appends(&p);
            let (code, out, err) = records(dir, &command);
            assert_eq!((code, out.as_str()), (0, given), "{what}: {err}");
            assert!(fs::read(&p).unwrap().ends_with(half), "{what}");
            assert_eq!(records(dir, &["verify", &name]).0, 1, "{what}");
            file.write_all(rest).unwrap();
            drop(file);
            let (code, keys, err) = records(dir, &["keys", &name]);
            assert!(keys == left.to_string() + &late, "{what}: {keys}");
            assert_eq!((code, err.as_str()), (0, ""), "{what}");
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1, "{what}: no copy");
            // Nothing else in the list yet: no job is there.
            for begun in [half.to_vec(), [&member("#h\n"), half].concat()] {
                fs::write(&p, &begun).unwrap();
                let _writes = appends(&p);
                let (code, out, err) = records(dir, &command);
                let none = if args[0] == "delete" { 0 } else { 3 };
                assert_eq!((code, out.as_str()), (none, ""), "{what}: {err}");
                assert!(fs::read(&p).unwrap() == begun, "{what}");
            }
            // Behind one that a killed program left another goes on: it is damage in the middle then, its whole lines are jobs, and a copy is kept.
            fs::write(&p, [&first, half, &member("job9\n")].concat()).unwrap();
            assert_eq!(records(dir, &["popitem", &name]).1, "job9\n", "{what}");
            assert_eq!(records(dir, &["verify", &name]).0, 0, "{what}");
            assert_eq!(fs::read_dir(dir).unwrap().count(), 2, "{what}");
            // So it is at the end, where nobody has the file open: a list of that block alone answered 3 for ever, though `keys` said its jobs.
            // (by `cp`: a child that another test starts just then holds what this process has open)
            let put = |begun: &[u8]| {
                fs::write(dir.join("half"), begun).unwrap();
                let cp = Command::new("cp")
                    .current_dir(dir)
                    .args(["half", &name])
                    .status()
                    .unwrap();
                assert!(cp.success());
                fs::remove_file(dir.join("half")).unwrap();
            };
            for begun in [half.to_vec(), [&first, half].concat()] {
                put(&begun);
                soon(leases(&p), &what, || {
                    put(&begun);
                    let jobs = records(dir, &["keys", &name]).1;
                    let (code, out, _) = records(dir, &["popitem", &name]);
                    let left = records(dir, &["keys", &name]).1;
                    let none = jobs.is_empty(); // (no line of it can be read: nothing is written)
                    let verified = records(dir, &["verify", &name]).0 == i32::from(none);
                    verified && code == if none { 3 } else { 0 } && left + &out == jobs
                });
            }
            // As `keys` does, `delete` sees the jobs of such a block: it answered 0 and left them.
            if codec == Codec::Gzip {
                soon(leases(&p), &what, || {
                    put(&[&first, half].concat());
                    records(dir, &["delete", &name, "late0"]).0 == 0
                        && records(dir, &["has", &name, "late0"]).0 == 3
                });
            }
        }
    }
}

/// A delete of a key that is not there writes nothing in a damaged compressed file either: the
/// rewrite that would drop the key's lines has none to drop, and would only leave a copy of the
/// damaged bytes (`.damaged-`) and replace them by the recovered lines.
#[test]
fn a_one_column_delete_copies_a_damaged_file_only_when_it_removes_a_line() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let gz = |t: &str| tsvz::codec::encode_member(tsvz::name::Codec::Gzip, t.as_bytes()).unwrap();
    let mut second = gz(&"b\nc\n".repeat(20));
    let middle = second.len() / 2;
    second[middle] ^= 0xff;
    let bytes = [gz("#h\na\n"), second].concat();
    fs::write(dir.join("d.tsv.gz"), &bytes).unwrap();
    assert!(
        records(dir, &["keys", "d.tsv.gz"]).2.contains("corrupt"),
        "the file is damaged"
    );
    let (code, _, _) = records(dir, &["delete", "d.tsv.gz", "zz"]);
    assert_eq!(code, 0);
    assert_eq!(fs::read(dir.join("d.tsv.gz")).unwrap(), bytes);
    let names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["d.tsv.gz"], "no copy of the damaged part");
    // A key that is there is deleted, and the damaged bytes are kept beside the rewrite.
    let (code, _, err) = records(dir, &["delete", "d.tsv.gz", "a"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("damaged-"), "{err}");
    assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
}

#[test]
fn clear_and_scrub_refuse_a_path_that_names_one_part() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("s.tsvz"), "a\t1\nb\t2\nc\t3\n").unwrap();
    fs::write(dir.join("s.tsvz.1"), "a\nd\t4\n").unwrap();
    for op in ["scrub", "clear"] {
        let (code, _, err) = records(dir, &[op, "s.tsvz.1"]);
        assert!(code == 1 && err.contains("one part"), "{op}: {code} {err}");
        assert_eq!(file(dir, "s.tsvz.1"), "a\nd\t4\n", "{op}");
        assert_eq!(file(dir, "s.tsvz"), "a\t1\nb\t2\nc\t3\n", "{op}");
    }
}

#[test]
fn a_loose_file_is_one_file_even_with_numbered_siblings() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("app.tsv"), "a\tnew\n").unwrap();
    fs::write(dir.join("app.tsv.1"), "a\told\nb\told\n").unwrap();
    assert_eq!(
        records(dir, &["parts", "app.tsv"]).1,
        "0\t\tapp.tsv\tactive\n"
    );
    assert_eq!(records(dir, &["read", "app.tsv"]).1, "a\tnew\n");
    assert_eq!(records(dir, &["set", "app.tsv", "c", "3"]).0, 0);
    assert_eq!(file(dir, "app.tsv"), "a\tnew\nc\t3\n");
    assert_eq!(file(dir, "app.tsv.1"), "a\told\nb\told\n");
    // A loose file named with a number is one file to `scrub` and `clear` too (0.2.1 refused it as
    // a part of a multi-part store, which a loose file never is).
    fs::write(dir.join("app.tsv.2"), "#h\na\t1\nb\t2\na\t3\n").unwrap();
    assert_eq!(records(dir, &["scrub", "app.tsv.2"]).0, 0);
    assert_eq!(file(dir, "app.tsv.2"), "#h\na\t3\nb\t2\n");
    assert_eq!(records(dir, &["clear", "app.tsv.1"]).0, 0);
    assert_eq!(file(dir, "app.tsv.1"), "\n");
    assert_eq!(file(dir, "app.tsv"), "a\tnew\nc\t3\n");
}

#[cfg(target_os = "linux")]
#[test]
fn a_rewrite_that_cannot_get_its_space_leaves_the_part_as_it_was() {
    use std::os::unix::process::CommandExt;
    let d = tempfile::tempdir().unwrap();
    // Resolving the defaults makes every scrubbed row longer than its written form.
    let original: String = std::iter::once("#_defaults_#\tdefault-one\tdefault-two\n".to_string())
        .chain((0..2000).map(|i| format!("k{i}\tv\n")))
        .collect();
    fs::write(d.path().join("s.tsvz"), &original).unwrap();
    let limit = original.len() as u64 + 100;
    let mut command = tsvz();
    command.current_dir(d.path()).args(["scrub", "s.tsvz"]);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL); // (the command ignores it itself)
            let rlimit = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &rlimit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = command.output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        file(d.path(), "s.tsvz") == original,
        "the part was changed by a rewrite that could not finish"
    );
}

#[test]
fn tombstones_for_keys_ending_in_space_delete_that_key() {
    let stored =
        "#_strip_trailing_whites_#\tfalse\nk \tv1\n#_strip_trailing_whites_#\ttrue\nk\tv2\n";
    let d = store(stored);
    assert_eq!(
        records(d.path(), &["popitem", "s.tsvz", "first"]).1,
        "k \tv1\n"
    );
    assert_eq!(records(d.path(), &["read", "s.tsvz"]).1, "k\tv2\n");
    let m = tempfile::tempdir().unwrap();
    fs::write(
        m.path().join("s.tsvz"),
        "#_strip_trailing_whites_#\tfalse\nk \tv1\n#_strip_trailing_whites_#\ttrue\n",
    )
    .unwrap();
    fs::write(m.path().join("s.tsvz.1"), "k\tv2\n").unwrap();
    assert_eq!(records(m.path(), &["clear", "s.tsvz"]).0, 0);
    assert_eq!(records(m.path(), &["read", "s.tsvz"]).1, "");
}

#[cfg(target_os = "linux")]
fn run_full(
    dir: &Path,
    args: &[&str],
    stdout_full: bool,
    stderr_full: bool,
) -> (Option<i32>, String) {
    let full = || {
        Stdio::from(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
    };
    let out = tsvz()
        .current_dir(dir)
        .args(args)
        .stdout(if stdout_full { full() } else { Stdio::null() })
        .stderr(if stderr_full { full() } else { Stdio::piped() })
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into(),
    )
}

#[cfg(target_os = "linux")]
#[test]
fn unwritable_output_never_panics() {
    let d = store("a\tx\ntorn");
    for (args, stdout_full, stderr_full, want) in [
        (&["-V"][..], true, false, 1),
        (&["--help"][..], true, false, 1),
        (
            &["--format", "records", "read", "s.tsvz"][..],
            true,
            false,
            1,
        ),
        (
            &["--format", "records", "read", "none.tsvz"][..],
            false,
            true,
            1,
        ),
        (
            &["--format", "records", "read", "s.tsvz"][..],
            false,
            true,
            0,
        ),
        (&["frobnicate", "s.tsvz"][..], false, true, 2),
    ] {
        let (code, err) = run_full(d.path(), args, stdout_full, stderr_full);
        assert_eq!(code, Some(want), "{args:?}: {err}");
        assert!(!err.contains("panicked"), "{args:?}: {err}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_pop_that_cannot_print_puts_its_row_back() {
    // The row is deleted first, so that no other program can take it too (0.2.6 printed it first):
    // one that cannot be printed goes back, as a routed one does, and the command says so.
    for (name, content, back) in [
        ("s.tsvz", "a\t1\nb\t2\n", "a\t1\nb\t2\nb\nb\t2\n"),
        (
            "s.tsv",
            "\n#_defaults_#\t\tP\na\t1\t2\nb\t2\n",
            "\n#_defaults_#\t\tP\na\t1\t2\nb\t2\nb\nb\t2\tP\n",
        ),
        ("one.tsv", "a\nb\n", "a\nb\n"),
    ] {
        let d = tempfile::tempdir().unwrap();
        for op in [&["pop", name, "b"][..], &["popitem", name]] {
            fs::write(d.path().join(name), content).unwrap();
            let args = [&["--format", "records"], op].concat();
            let (code, err) = run_full(d.path(), &args, true, false);
            assert_eq!(code, Some(1), "{op:?}: {err}");
            assert!(
                err.contains("could not be printed; it was put back"),
                "{op:?}: {err}"
            );
            assert_eq!(file(d.path(), name), back, "{op:?}");
        }
    }
}

/// Close `ours`, one end of a stream, until nobody has it any more: a child that another test starts has it too until it runs, and what a command writes into
/// the other end meanwhile is taken: 381 of 2,200 `pop`s on a busy host printed their row so, and none of the 1,363 for which this end was closed.
fn closed(ours: std::os::unix::net::UnixStream, mut theirs: &std::os::unix::net::UnixStream) {
    use std::io::Read;
    drop(ours);
    let _ = theirs.read(&mut [0]); // (the end, or an error for what was left unread there: not before it is closed)
}

#[test]
fn a_pop_into_a_closed_pipe_puts_its_row_back() {
    // `tsvz pop s.tsvz a | true`: a read of the store ends quietly there, as other Unix tools do;
    // a pop holds the row's only copy.
    use std::os::fd::OwnedFd;
    let d = store("a\t1\nb\t2\n");
    for op in [&["pop", "s.tsvz", "a"][..], &["popitem", "s.tsvz"]] {
        let (theirs, ours) = std::os::unix::net::UnixStream::pair().unwrap();
        closed(ours, &theirs);
        let out = tsvz()
            .current_dir(d.path())
            .args(["--format", "records"])
            .args(op)
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{op:?}: {err}");
        assert!(err.contains("it was put back"), "{err}");
        assert_eq!(records(d.path(), &["get", "s.tsvz", "a"]).1, "a\t1\n");
    }
}

#[test]
fn a_pop_whose_warnings_go_into_the_same_closed_pipe_puts_its_row_back() {
    // `tsvz pop s.tsvz a 2>&1 | head -n1` of a store whose every read warns: `head` takes the
    // warning and leaves. Neither that one, said again as the row is put back, nor the one of an
    // unfinished line that is cut off may end the pop, which holds the row's only copy.
    use std::io::Read;
    use std::os::fd::OwnedFd;
    for content in [&b"x\xff\t1\na\t1\n"[..], b"x\xff\t1\na\t1\ncut"] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.tsvz");
        fs::write(&p, content).unwrap();
        let part = appends(&p);
        let held = tsvz::lock::lock(&part).unwrap(); // the pop has read the store, and waits
        let (theirs, mut ours) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut child = tsvz()
            .current_dir(d.path())
            .args(["--format", "records", "pop", "s.tsvz", "a"])
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(theirs.try_clone().unwrap()))
            .stderr(OwnedFd::from(theirs.try_clone().unwrap()))
            .spawn()
            .unwrap();
        assert!(ours.read(&mut [0; 4096]).unwrap() > 0, "no warning");
        closed(ours, &theirs);
        drop(held);
        assert_eq!(child.wait().unwrap().code(), Some(1));
        assert_eq!(records(d.path(), &["get", "s.tsvz", "a"]).1, "a\t1\n");
    }
}

#[test]
fn a_delete_whose_warnings_nobody_can_take_ends_well() {
    // `tsvz delete list a 2>&1 | true`: the key was out of the file, and the warning then ended it with 141.
    use std::os::fd::OwnedFd;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("w.tsv");
    fs::write(&p, b"#\xff\na\nb\n").unwrap();
    let (theirs, ours) = std::os::unix::net::UnixStream::pair().unwrap();
    drop(ours);
    let status = tsvz()
        .current_dir(d.path())
        .args(["delete", "w.tsv", "a"])
        .stderr(OwnedFd::from(theirs))
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0), "{status}");
    assert_eq!(fs::read(&p).unwrap(), b"#\xff\nb\n");
}

#[test]
fn a_setdefault_that_is_refused_makes_no_file() {
    let d = tempfile::tempdir().unwrap();
    let (code, _, err) = records(d.path(), &["setdefault", "new.tsv", "#k", "v"]);
    assert_eq!(code, 1, "{err}");
    assert!(!d.path().join("new.tsv").exists());
}

#[test]
fn a_key_that_programs_pop_at_once_is_given_to_one() {
    let d = tempfile::tempdir().unwrap();
    for (name, value) in [("s.tsvz", "\tv"), ("s.tsv", "\tv"), ("one.tsv", "")] {
        let lines: String = (0..40).map(|i| format!("k{i}{value}\n")).collect();
        let (code, _, err) = run_in(d.path(), &["set", name, "-"], lines.as_bytes());
        assert_eq!(code, 0, "{err}");
        let dir = d.path();
        let given: usize = std::thread::scope(|scope| {
            let pops = || {
                let taken = |i: &i32| {
                    let (code, _, err) = records(dir, &["pop", name, &format!("k{i}")]);
                    assert!(code == 0 || code == 3, "{name}: {code} {err}");
                    code == 0
                };
                (0..40).filter(taken).count()
            };
            let threads: Vec<_> = (0..3).map(|_| scope.spawn(pops)).collect();
            threads.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert_eq!(given, 40, "{name}");
    }
}

/// `popitem` of `file`, by `workers` programs at a time, until it holds no row: the keys given.
fn drained(dir: &Path, file: &str, workers: usize) -> Vec<String> {
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers)
            .map(|w| {
                scope.spawn(move || {
                    let mut got = Vec::new();
                    loop {
                        let end = ["last", "first"][w % 2];
                        let (code, out, err) = records(dir, &["popitem", file, end]);
                        match code {
                            0 => got.push(out.split(['\t', '\n']).next().unwrap().to_string()),
                            3 => return got,
                            _ => panic!("popitem {file}: {code} {err}"),
                        }
                    }
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    })
}

#[test]
fn workers_on_the_files_are_never_given_the_same_row() {
    // 0.2.6 read the store, printed a row, and only then took the lock that it deleted it under.
    let d = tempfile::tempdir().unwrap();
    for (name, value) in [
        ("s.tsvz", "\tv"),
        ("s.tsv", "\tv"),
        ("one.tsv", ""),
        ("s.tsvz.gz", "\tv"),
        ("one.tsv.gz", ""),
    ] {
        let rows: Vec<String> = (0..80).map(|i| format!("k{i:03}")).collect();
        let lines: String = rows.iter().map(|k| format!("{k}{value}\n")).collect();
        let (code, _, err) = run_in(d.path(), &["set", name, "-"], lines.as_bytes());
        assert_eq!(code, 0, "{err}");
        let mut got = drained(d.path(), name, 4);
        got.sort();
        assert_eq!(got, rows, "{name}");
    }
}

#[test]
fn a_setdefault_beside_workers_prints_the_row_it_wrote() {
    // A loose one read its row back from the file, where a worker may have taken it since: it
    // printed nothing and exited 3, a missing key.
    let d = tempfile::tempdir().unwrap();
    for name in ["s.tsv", "s.tsvz"] {
        fs::write(d.path().join(name), "seed\tv\n").unwrap();
        let dir = d.path();
        std::thread::scope(|scope| {
            let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            for _ in 0..3 {
                let done = done.clone();
                scope.spawn(move || {
                    while !done.load(std::sync::atomic::Ordering::SeqCst) {
                        let (code, _, err) = records(dir, &["popitem", name]);
                        assert!(code == 0 || code == 3, "{name}: {code} {err}");
                    }
                });
            }
            let wrong: Vec<_> = (0..150)
                .map(|i| {
                    (
                        i,
                        records(dir, &["setdefault", name, &format!("n{i}"), "v"]),
                    )
                })
                .filter(|(i, (code, out, _))| *code != 0 || *out != format!("n{i}\tv\n"))
                .collect();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(wrong.is_empty(), "{name}: {wrong:?}");
        });
    }
}

#[test]
fn of_programs_that_set_a_missing_key_at_once_one_does() {
    // Each prints the row that the one that was first wrote, also where that one made the store.
    let d = tempfile::tempdir().unwrap();
    for round in 0..15 {
        for ext in ["tsvz", "tsv"] {
            let name = format!("s{round}.{ext}");
            let (dir, name) = (d.path(), name.as_str());
            let said: Vec<_> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..4)
                    .map(|w| {
                        let value = format!("v{w}");
                        scope.spawn(move || records(dir, &["setdefault", name, "k", &value]))
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert!(said.iter().all(|s| s == &said[0]), "{name}: {said:?}");
            assert_eq!(said[0].0, 0, "{said:?}");
            assert_eq!(file(dir, name).trim_start(), said[0].1, "{name}");
        }
    }
}

#[test]
fn a_store_in_a_directory_one_may_not_enter_is_not_called_missing() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid only reads the process's user id.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root enters every directory");
        return;
    }
    for name in ["s.tsvz", "s.tsv"] {
        for op in [
            &["read"][..],
            &["get", "a"],
            &["has", "a"],
            &["len"],
            &["keys"],
            &["pop", "a"],
            &["popitem"],
            &["setdefault", "n", "1"],
            &["set", "n", "1"],
            &["delete", "a"],
            &["clear"],
            &["scrub"],
            &["verify"],
            &["parts"],
        ] {
            let d = tempfile::tempdir().unwrap();
            let closed = d.path().join("closed");
            fs::create_dir(&closed).unwrap();
            fs::write(closed.join(name), "a\t1\nb\t2\n").unwrap();
            // Listed, not entered: the file's name is seen, and nothing can be said of it.
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o600)).unwrap();
            let path = format!("closed/{name}");
            let args = [&op[..1], &[path.as_str()], &op[1..]].concat();
            let (code, out, err) = records(d.path(), &args);
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!((code, out.as_str()), (1, ""), "{args:?}: {err}");
            assert!(err.contains("Permission denied"), "{args:?}: {err}");
            assert!(!err.contains("no such store"), "{args:?}: {err}");
            assert_eq!(file(&closed, name), "a\t1\nb\t2\n", "{args:?}");
        }
    }
    // One that is not there, in a directory that is not, is missing as before.
    let d = tempfile::tempdir().unwrap();
    let (code, _, err) = records(d.path(), &["get", "none/s.tsvz", "a"]);
    assert!(code == 1 && err.contains("no such store"), "{code} {err}");
}

/// Whether the file at `path` was opened since this call (inotify, so Linux only).
#[cfg(target_os = "linux")]
fn opens(path: &Path) -> impl FnOnce() -> bool {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: inotify_init1 returns a new descriptor, which `watch` then owns; the path is
    // NUL-terminated.
    let watch = unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK);
        assert!(fd >= 0);
        assert!(libc::inotify_add_watch(fd, c.as_ptr(), libc::IN_OPEN) >= 0);
        fs::File::from_raw_fd(fd)
    };
    move || (&watch).read(&mut [0; 4096]).is_ok()
}

#[test]
fn a_fifo_at_the_stores_name_is_never_opened_and_takes_no_row() {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    // Alone, with no numbered part: `set` wrote its row into it and exited 0, and the row was in no
    // file; a compressed one waited for a reader for good.
    for (name, linked) in [
        ("s.tsvz", false),
        ("s.tsvz", true),
        ("s.tsvz.gz", false),
        ("s.tsv", false),
    ] {
        let d = tempfile::tempdir().unwrap();
        let pipe = d.path().join(if linked { "pipe" } else { name });
        let c = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo reads the NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        if linked {
            std::os::unix::fs::symlink("pipe", d.path().join(name)).unwrap();
        }
        // A reader held here, so that no open to write waits and what is written stays to be seen.
        let mut held = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pipe)
            .unwrap();
        #[cfg(target_os = "linux")]
        let opened = opens(&pipe);
        for op in [
            &["set", "k", "v"][..],
            &["append", "k", "v"],
            &["delete", "k"],
            &["setdefault", "k", "v"],
            &["clear"],
            &["scrub"],
            &["pop", "k"],
            &["popitem"],
            &["read"],
            &["get", "k"],
            &["has", "k"],
            &["len"],
            &["keys"],
            &["verify"],
            &["parts"],
            &["serve"],
        ] {
            if op == ["serve"] && name == "s.tsv" {
                continue; // a loose file is not served
            }
            let args = [&op[..1], &[name], &op[1..]].concat();
            let (code, out, err) = records(d.path(), &args);
            assert_eq!((code, out.as_str()), (1, ""), "{args:?}: {err}");
            assert!(err.contains("not a regular file"), "{args:?}: {err}");
        }
        #[cfg(target_os = "linux")]
        assert!(!opened(), "{name} {linked}: the FIFO was opened");
        assert_eq!(
            held.read(&mut [0; 64]).unwrap(),
            0,
            "{name}: written into it"
        );
    }
}

#[test]
fn a_directory_at_the_stores_name_leaves_its_numbered_parts_the_store() {
    // A directory `s.tsvz` beside `s.tsvz.1` made every operation fail; it is no part (§17.2).
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("s.tsvz")).unwrap();
    fs::write(d.path().join("s.tsvz.1"), "a\t1\n").unwrap();
    assert_eq!(
        records(d.path(), &["get", "s.tsvz", "a"]),
        (0, "a\t1\n".into(), String::new())
    );
    for op in [
        &["set", "s.tsvz", "b", "2"][..],
        &["append", "s.tsvz", "c", "3"],
        &["delete", "s.tsvz", "c"],
        &["setdefault", "s.tsvz", "d", "4"],
        &["pop", "s.tsvz", "a"],
        &["popitem", "s.tsvz"],
        &["scrub", "s.tsvz"],
    ] {
        let (code, _, err) = records(d.path(), op);
        assert_eq!(code, 0, "{op:?}: {err}");
    }
    assert_eq!(records(d.path(), &["read", "s.tsvz"]).1, "b\t2\n");
    assert_eq!(records(d.path(), &["clear", "s.tsvz"]).0, 0);
    assert_eq!(
        records(d.path(), &["read", "s.tsvz"]),
        (0, String::new(), String::new())
    );
    assert!(d.path().join("s.tsvz").is_dir());
}

#[test]
fn a_copy_of_a_damaged_part_is_its_owner_s_alone() {
    // As TSVZ.py's since 5.31: it holds what the part held.
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let d = store("a\t1\n\0\0c\t3\n");
    let part = d.path().join("s.tsvz");
    fs::set_permissions(&part, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(records(d.path(), &["-q", "scrub", "s.tsvz"]).0, 0);
    let copy = fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains(".damaged-"))
        .expect("no copy");
    assert_eq!(fs::metadata(&copy).unwrap().mode() & 0o7777, 0o600);
    assert_eq!(fs::metadata(&part).unwrap().mode() & 0o7777, 0o666);
}

#[test]
fn an_unreadable_part_exits_1_naming_it() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid only reads the process's user id.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root can read any file");
        return;
    }
    let d = store("a\tx\n");
    let part = d.path().join("s.tsvz.1");
    fs::write(&part, "b\ty\n").unwrap();
    fs::set_permissions(&part, fs::Permissions::from_mode(0o000)).unwrap();
    let (code, out, err) = records(d.path(), &["read", "s.tsvz"]);
    fs::set_permissions(&part, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!((code, out.as_str()), (1, "a\tx\n"), "{err}");
    assert!(
        err.contains("s.tsvz.1") && err.contains("ermission") && !err.contains("panicked"),
        "{err}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn a_scrub_of_parts_whose_group_may_have_no_number_in_its_user_namespace_exits_1() {
    use std::os::unix::fs::PermissionsExt;
    // (what a group of a part may do counts only where all others may do something else)
    for (modes, group, exits) in [
        ([0o640, 0o660], 2, 1),
        ([0o640, 0o640], 1, 1),
        ([0o640, 0o640], 0, 1),
        ([0o644, 0o666], 2, 0),
        ([0o600, 0o600], 2, 0),
    ] {
        // (and once where /proc/sys, which says what number stands for all that have none, is not shown)
        for (active, hides) in [
            ("s.tsvz.3", ""),
            ("s.tsvz.8", ""),
            ("s.tsvz.3", "mount -t tmpfs none /proc/sys && "),
        ] {
            let d = store("a\t1\na\t2\n");
            let at = |name: &str| d.path().join(name);
            fs::write(at("s.tsvz.2"), "b\t1\nb\t2\n").unwrap();
            fs::write(at(active), "c\t3\n").unwrap();
            let parts = ["s.tsvz", "s.tsvz.2"];
            for (i, name) in parts.into_iter().enumerate() {
                fs::set_permissions(at(name), fs::Permissions::from_mode(modes[i])).unwrap();
                let group = if i == 0 { 1 } else { group };
                if std::os::unix::fs::chown(at(name), None, Some(group)).is_err() {
                    eprintln!("skipped: only root can give files to other groups");
                    return;
                }
            }
            // (one that has a number for this user alone)
            let within = |run: &str| {
                let mut within = Command::new("unshare");
                within.args(["-U", "-r", "-m", "sh", "-c", &format!("{hides}exec {run}")]);
                within.arg(env!("CARGO_BIN_EXE_tsvz")).current_dir(d.path());
                within.output()
            };
            if !within("true").is_ok_and(|done| done.status.success()) {
                eprintln!("skipped: no user namespaces here, or no mounts in them");
                continue;
            }
            let done = within("\"$0\" scrub s.tsvz").unwrap();
            let err = String::from_utf8_lossy(&done.stderr);
            assert_eq!(done.status.code(), Some(exits), "{modes:?} {active}: {err}");
            if exits == 1 {
                assert!(err.contains("no number in this user namespace"), "{err}");
                assert!(err.trim_end().ends_with("nothing was written"), "{err}");
                let texts = parts.map(|name| file(d.path(), name));
                assert_eq!(texts, ["a\t1\na\t2\n", "b\t1\nb\t2\n"]);
            }
            let rows = records(d.path(), &["read", "s.tsvz"]).1;
            assert_eq!(rows, "a\t2\nb\t2\nc\t3\n");
        }
    }
}

#[test]
fn a_key_ending_in_white_space_names_the_live_key_equal_to_it() {
    // §20.2.7: k<space> was written while stripping was off; stripping is on at the end.
    let both = "#_strip_trailing_whites_#\tfalse\nk \tv1\n#_strip_trailing_whites_#\ttrue\nk\tv2\n";
    let d = store(both);
    assert_eq!(records(d.path(), &["get", "s.tsvz", "k "]).1, "k \tv1\n");
    assert_eq!(records(d.path(), &["get", "s.tsvz", "k"]).1, "k\tv2\n");
    assert_eq!(
        records(d.path(), &["setdefault", "s.tsvz", "k ", "z"]).1,
        "k \tv1\n"
    );
    assert_eq!(records(d.path(), &["pop", "s.tsvz", "k "]).1, "k \tv1\n");
    assert_eq!(records(d.path(), &["read", "s.tsvz"]).1, "k\tv2\n");
    let d = store(both);
    assert_eq!(records(d.path(), &["delete", "s.tsvz", "k ", "k "]).0, 0);
    assert_eq!(records(d.path(), &["read", "s.tsvz"]).1, "k\tv2\n");
    let d = store(both);
    let keys = records(d.path(), &["keys", "s.tsvz"]).1;
    assert_eq!(keys, "k \nk\n");
    assert_eq!(
        run_in(d.path(), &["delete", "s.tsvz", "-"], keys.as_bytes()).0,
        0
    );
    assert_eq!(records(d.path(), &["len", "s.tsvz"]).1, "0\n");
    let d = store("k\tplain\nk<sep>\ttab\n");
    assert_eq!(
        records(d.path(), &["get", "s.tsvz", "k\t"]).1,
        "k<sep>\ttab\n"
    );
    assert_eq!(records(d.path(), &["delete", "s.tsvz", "k\t"]).0, 0);
    assert_eq!(records(d.path(), &["read", "s.tsvz"]).1, "k\tplain\n");
}

#[test]
fn a_delete_that_must_read_the_store_writes_nothing_when_it_cannot() {
    let content = "#_on_corruption_#\tstop\nk\t1\n\0\0c\t3\n";
    let d = store(content);
    let (code, out, err) = records(d.path(), &["delete", "s.tsvz", "k "]);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert_eq!(file(d.path(), "s.tsvz"), content);
    assert_eq!(
        records(d.path(), &["delete", "s.tsvz", "k"]).0,
        0,
        "k names itself: no read"
    );
}

#[test]
fn a_multi_part_clear_is_synced_before_it_answers() {
    // An acknowledged clear is durable, as a one-part clear (rewritten and synced) is: the
    // tombstones it appends to the active part are fdatasync'd before it exits.
    let dir = store("a\t1\n");
    fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
    let traced = Command::new("strace")
        .current_dir(dir.path())
        .args([
            "-f",
            "-e",
            "trace=?open,openat,fsync,fdatasync", // (open: glibc 2.17's; not every machine has the call)
            "-o",
            "trace.txt",
        ])
        .arg(env!("CARGO_BIN_EXE_tsvz"))
        .args(["clear", "s.tsvz"])
        .output();
    let Ok(out) = traced else {
        eprintln!("no strace here: skipped");
        return;
    };
    let Ok(trace) = fs::read_to_string(dir.path().join("trace.txt")) else {
        eprintln!("strace cannot trace here: skipped");
        return;
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let fd = trace
        .lines()
        .filter(|l| l.contains("\"s.tsvz.1\"") && l.contains("O_APPEND"))
        .filter_map(|l| l.rsplit("= ").next()?.trim().parse::<u32>().ok())
        .next()
        .unwrap_or_else(|| panic!("no append to s.tsvz.1:\n{trace}"));
    assert!(
        trace
            .lines()
            .any(|l| l.contains(&format!("fdatasync({fd})")) || l.contains(&format!("fsync({fd})"))),
        "the tombstones were never synced:\n{trace}"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap(),
        "b\t2\na\nb\n"
    );
}

#[test]
fn a_write_that_fails_part_way_leaves_nothing_of_its_batch() {
    // A batch answered as failed must not be partly in the file: a refused bulk set would
    // leave some of its rows, and a pop whose batch failed would lose its row. Behind a torn end too,
    // which it has cut off by then.
    for text in ["k\tv\n", "k\tv\ntorn"] {
        a_write_fails_part_way(text);
    }
}

fn a_write_fails_part_way(text: &str) {
    use std::os::unix::process::CommandExt;
    let dir = store(text);
    let mut input = String::new();
    for i in 0..100 {
        input.push_str(&format!("r{i}\t{}\n", "x".repeat(20)));
    }
    let mut child = tsvz();
    child
        .current_dir(dir.path())
        .args(["set", "s.tsvz", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: between fork and exec only async-signal-safe calls: signal and setrlimit.
    unsafe {
        child.pre_exec(|| {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL); // (the command ignores it itself)
            let limit = libc::rlimit {
                rlim_cur: 200,
                rlim_max: 200,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = child.spawn().unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("s.tsvz")).unwrap(),
        "k\tv\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_scrub_on_a_disk_too_full_for_a_second_copy_still_compacts() {
    // Scrubbing is how a full disk gets room back: with no room for a second copy of the new
    // content, a part that shrinks is rewritten without one, and nothing is said of it, as TSVZ.py does.
    struct Mounted(std::path::PathBuf);
    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = Command::new("umount").arg(&self.0).status();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mounted = Command::new("mount")
        .args(["-t", "tmpfs", "-o", "size=1m", "tmpfs"])
        .arg(dir.path())
        .output();
    if !mounted.is_ok_and(|o| o.status.success()) {
        eprintln!("cannot mount a small tmpfs here: skipped");
        return;
    }
    let _mounted = Mounted(dir.path().to_path_buf());
    let mut content = String::new();
    for pass in ["a", "b", "c"] {
        for i in 0..10_000 {
            content.push_str(&format!("k{i:05}\t{}\n", pass.repeat(20)));
        }
    }
    fs::write(dir.path().join("s.tsvz"), &content).unwrap();
    let (code, _, err) = run_in(dir.path(), &["scrub", "s.tsvz"], b"");
    assert_eq!(code, 0, "{err}");
    assert_eq!(err, "");
    let (code, out, _) = run_in(dir.path(), &["len", "s.tsvz"], b"");
    assert_eq!((code, out.trim()), (0, "10000"));
    let (_, out, _) = records(dir.path(), &["get", "s.tsvz", "k00042"]);
    assert_eq!(out, format!("k00042\t{}\n", "c".repeat(20)));
    let left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["s.tsvz"], "no other file is left");
}

/// `tsvz scrub s.tsvz` in `dir`, which may make no file longer than `limit`.
fn scrub_within(dir: &std::path::Path, limit: usize) -> std::process::Output {
    use std::os::unix::process::CommandExt;
    let limit = libc::rlimit {
        rlim_cur: limit as libc::rlim_t,
        rlim_max: limit as libc::rlim_t,
    };
    let mut scrub = tsvz();
    scrub.current_dir(dir).args(["scrub", "s.tsvz"]);
    // SAFETY: between fork and exec only setrlimit, which is async-signal-safe.
    unsafe {
        scrub.pre_exec(move || match libc::setrlimit(libc::RLIMIT_FSIZE, &limit) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    scrub.output().unwrap()
}

#[test]
fn a_scrub_without_room_for_a_second_copy_writes_over_no_part_of_several() {
    // A kill in that write would leave the rows of that part nowhere, and hide those of the parts before it, as reads would begin there.
    let rows = |v: &str| (0..900).map(|i| format!("k{i}\t{v}\n")).collect::<String>();
    let parts = [
        ("s.tsvz", "a\t1\nb\t2\n".to_string()),
        ("s.tsvz.1", rows("old") + &rows("new")),
        ("s.tsvz.2", "c\t3\n".into()),
    ];
    let long = parts[1].1.len();
    for (limit, done) in [(long, false), (2 * long + 9999, true)] {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in &parts {
            fs::write(dir.path().join(name), text).unwrap();
        }
        let out = scrub_within(dir.path(), limit);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(i32::from(!done)), "{err}");
        assert_eq!(err.contains("File too large"), !done, "{err}");
        for (name, text) in &parts {
            let same = fs::read_to_string(dir.path().join(name)).unwrap() == *text;
            assert_eq!(same, !done || *name != "s.tsvz.1", "{name} {limit}");
        }
        let (code, out, _) = run_in(dir.path(), &["len", "s.tsvz"], b"");
        assert_eq!((code, out.trim()), (0, "903"));
    }
}

#[test]
fn a_scrub_past_a_limit_on_the_file_s_size_is_made_without_a_second_copy() {
    // As on a full disk: `ulimit -f` leaves room for the new content, but not for it twice. The file can be longer than the limit, which
    // other programs need not have. Where there is no room for the content either, the file stays as it was: 14 bytes are
    // the line that a scrub begins a store with.
    let rows = |n: usize, v: &str| (0..n).map(|i| format!("k{i}\t{v}\n")).collect::<String>();
    let version = "#_version_#\t1\n".to_string();
    let (old, once) = (rows(900, "old"), rows(900, "new"));
    // (one value that has grown moves the rows behind it further back: half of the new content would go over all of the old one)
    let long = |c: &str| format!("k0\t{}\n", c.repeat(8000));
    let (first, others) = once.split_once('\n').unwrap();
    let grown = format!("{first}\n{others}{}", ["a", "b", "c"].map(long).concat());
    let grown_to = long("c") + others;
    for (text, new, limit, done) in [
        (old.clone() + &once, &once, old.len() + once.len(), true),
        (old.clone() + &once, &once, once.len() + 14, true),
        (old.clone() + &once, &once, once.len() + 13, false),
        (once.clone(), &once, once.len() + 14, true),
        (once.clone(), &once, once.len() + 13, false),
        (grown.clone(), &grown_to, grown_to.len() + 14, true),
        (grown.clone(), &grown_to, grown_to.len() + 13, false),
        (grown.clone(), &grown_to, 10_000, false),
    ] {
        let what = format!(
            "{} bytes, {} of them stay, limit {limit}",
            text.len(),
            new.len()
        );
        let dir = store(&text);
        let out = scrub_within(dir.path(), limit);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            (out.status.success(), err.is_empty()),
            (done, done),
            "{what}: {err}"
        );
        let left = fs::read_to_string(dir.path().join("s.tsvz")).unwrap();
        assert!(
            left == if done { version.clone() + new } else { text },
            "{what}"
        );
    }
}

#[test]
fn a_store_on_a_file_system_without_hard_links_is_still_scrubbed() {
    // A new snapshot part is linked in under its name; where links do not exist (FAT, some
    // network and FUSE mounts), the parts are compacted in place instead, with a word why.
    struct Mounted(std::path::PathBuf);
    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = Command::new("umount").arg(&self.0).status();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("fat.img");
    fs::write(&image, vec![0u8; 8 << 20]).unwrap();
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let made = Command::new("mkfs.vfat").arg(&image).output();
    let mounted = made.is_ok_and(|o| o.status.success())
        && Command::new("mount")
            .args(["-o", "loop,quiet"])
            .arg(&image)
            .arg(&mnt)
            .output()
            .is_ok_and(|o| o.status.success());
    if !mounted {
        eprintln!("cannot make and mount a FAT image here: skipped");
        return;
    }
    let _mounted = Mounted(mnt.clone());
    // (Renaming the parts it replaces was refused there, at every scrub.)
    for (rotate, names) in [
        ("", ["s.tsvz", "s.tsvz.2", "s.tsvz.8"]),
        (
            "#_rotate_#\trename\n",
            ["s.tsvz.0.rotated", "s.tsvz.2", "s.tsvz.8"],
        ),
    ] {
        fs::write(mnt.join("s.tsvz"), format!("{rotate}a\t1\na\t2\n")).unwrap();
        fs::write(mnt.join("s.tsvz.2"), "b\t2\n").unwrap();
        fs::write(mnt.join("s.tsvz.8"), "c\t3\n").unwrap();
        let (code, _, err) = run_in(&mnt, &["scrub", "s.tsvz"], b"");
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("in place"), "{err}");
        let (_, out, _) = records(&mnt, &["read", "s.tsvz"]);
        assert_eq!(out, "a\t2\nb\t2\nc\t3\n");
        let mut left: Vec<_> = fs::read_dir(&mnt)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, names, "no temporary file left");
    }
}

/// `n` rows of `long` random digits each, from `seed` on.
#[cfg(target_os = "linux")]
fn random_rows(seed: u64, n: usize, long: usize) -> String {
    let mut x = seed;
    let mut rows = String::new();
    for i in 0..n {
        rows.push_str(&format!("k{seed}-{i:06}\t"));
        for _ in 0..long / 20 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            rows.push_str(&format!("{x:020}"));
        }
        rows.push('\n');
    }
    rows
}

/// `command` with `bytes` of address space at most (`ulimit -v`).
#[cfg(target_os = "linux")]
fn limited(command: &mut Command, bytes: u64) -> &mut Command {
    use std::os::unix::process::CommandExt;
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: the closure runs in the forked child, before exec, and calls only setrlimit.
    unsafe {
        command.pre_exec(move || match libc::setrlimit(libc::RLIMIT_AS, &limit) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        })
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_scrub_compresses_a_store_on_several_cores() {
    // Beside a busy writer it compresses with the store locked: on one core, others waited up to 30 s
    // for 100 MB in `.xz` (0.2.10). Its 18 members, for two cores, take long enough here for its threads
    // to be seen. With a limit on the address space, however large, it uses one: each thread takes 64 MiB of
    // it in glibc, and an encoder without room fails.
    if std::thread::available_parallelism().map_or(1, |cores| cores.get()) == 1 {
        eprintln!("skipped: one core");
        return;
    }
    let rows = random_rows(1, 2_000, 9_000);
    let dir = tempfile::tempdir().unwrap();
    let (code, _, err) = run_in(dir.path(), &["set", "s.tsvz.gz", "-"], rows.as_bytes());
    assert_eq!(code, 0, "{err}");
    for few in [false, true] {
        let mut scrub = tsvz();
        scrub.current_dir(dir.path()).args(["scrub", "s.tsvz.gz"]);
        if few {
            limited(&mut scrub, 1 << 36);
        }
        let mut scrub = scrub.spawn().unwrap();
        let threads = format!("/proc/{}/task", scrub.id());
        let mut most = 0;
        let status = loop {
            most = most.max(fs::read_dir(&threads).map_or(0, Iterator::count));
            if let Some(status) = scrub.try_wait().unwrap() {
                break status;
            }
        };
        assert!(status.success());
        assert_eq!(most > 1, !few, "{most} threads");
    }
    let (_, len, _) = records(dir.path(), &["len", "s.tsvz.gz"]);
    assert_eq!(len, "2000\n");
}

#[cfg(target_os = "linux")]
#[test]
fn a_rewrite_without_room_to_hold_its_part_says_so_and_keeps_the_store() {
    // It asked for room for the whole part at once, and ended by SIGABRT without naming the store.
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    // 64 MiB of one key, set again and again: a read holds a line of it, a rewrite all of it. (A row at a time: what this process held
    // would count in the peak of each child that another test of this binary measures.)
    let store = dir.path().join("s.tsvz");
    let mut file = std::io::BufWriter::new(fs::File::create(&store).unwrap());
    let row = format!("k\t{}\n", "v".repeat(1021));
    (0..64 << 10).for_each(|_| file.write_all(row.as_bytes()).unwrap());
    file.into_inner().unwrap();
    for command in ["scrub", "clear"] {
        let mut run = tsvz();
        run.current_dir(dir.path()).args([command, "s.tsvz"]);
        let out = limited(&mut run, 48 << 20).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        let what = format!("{command}: {} {said}", out.status);
        assert_eq!(out.status.code(), Some(1), "{what}");
        assert!(said.contains("s.tsvz: out of memory"), "{what}");
        assert_eq!(fs::metadata(&store).unwrap().len(), 64 << 20, "{what}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "{what}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_long_wait_for_a_block_is_said_under_a_limit_on_the_address_space_too() {
    // No thread is had for the message there (`ulimit -v`), and the wait went by without a word.
    use std::io::Write;
    let member = |text: &str| {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        gz.write_all(text.as_bytes()).unwrap();
        gz.finish().unwrap()
    };
    let first = member("a\t1\n");
    let block = member(&format!("c\t{}\n", "3".repeat(200)));
    // (three tries: a machine held up for a second between two bytes lets the command go on, which is right)
    let mut said = String::new();
    for _ in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().join("s.tsvz.gz");
        fs::write(&s, [&first[..], &block[..40]].concat()).unwrap();
        let mut set = tsvz();
        set.stderr(Stdio::piped())
            .arg("set")
            .arg(&s)
            .args(["b", "2"]);
        let waits = limited(&mut set, 1 << 36).spawn().unwrap();
        // (a byte of the block each 100 ms for 6 s: the command says that it waits after 5)
        let mut grows = fs::File::options().append(true).open(&s).unwrap();
        for byte in &block[40..100] {
            std::thread::sleep(std::time::Duration::from_millis(100));
            grows.write_all(&[*byte]).unwrap();
        }
        grows.write_all(&block[100..]).unwrap();
        let out = waits.wait_with_output().unwrap();
        said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{said}");
        if said.contains("waiting for the end of a compressed block") {
            return;
        }
    }
    panic!("not said: {said:?}");
}

#[cfg(all(target_os = "linux", feature = "xz", feature = "zstd"))]
#[test]
fn a_store_that_there_is_no_memory_to_decode_is_not_taken_for_damaged() {
    // A whole member whose dictionary (64 MiB, as `xz -9` makes it; 128 MiB, as `zstd --ultra -22` does of a
    // pipe) finds no room. Taken for damaged, its rows left the store at a scrub, `len` counted none, and a
    // loose append took the file's column count for unknown; 0.2.11 ended the program in `.xz`.
    use std::io::Write;
    let rows = b"a\t1\nb\t2\n";
    let mut options = liblzma::stream::LzmaOptions::new_preset(1).unwrap();
    options.dict_size(64 << 20);
    let mut filters = liblzma::stream::Filters::new();
    filters.lzma2(&options);
    let check = liblzma::stream::Check::Crc64;
    let stream = liblzma::stream::Stream::new_stream_encoder(&filters, check).unwrap();
    let mut xz = liblzma::write::XzEncoder::new_stream(Vec::new(), stream);
    xz.write_all(rows).unwrap();
    let mut zst = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
    zst.window_log(27).unwrap();
    zst.write_all(rows).unwrap();
    zst.flush().unwrap(); // (its length is not known then: the frame asks for the whole window)
    for (ext, member) in [("xz", xz.finish().unwrap()), ("zst", zst.finish().unwrap())] {
        for command in ["len", "get", "scrub", "clear", "append"] {
            let dir = tempfile::tempdir().unwrap();
            // (an append decodes nothing of a strict store)
            let kind = if command == "append" { "tsv" } else { "tsvz" };
            let name = format!("s.{kind}.{ext}");
            fs::write(dir.path().join(&name), &member).unwrap();
            assert_eq!(records(dir.path(), &["len", &name]).1, "2\n");
            let args: &[&str] = match command {
                "get" => &["get", &name, "a"],
                "append" => &["append", &name, "c", "3"],
                _ => &[command, &name],
            };
            let out = limited(tsvz().current_dir(dir.path()).args(args), 64 << 20)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{command} {name}: {said}");
            assert!(said.contains("out of memory"), "{command} {name}: {said}");
            assert!(fs::read(dir.path().join(&name)).unwrap() == member);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }
}

#[cfg(all(target_pointer_width = "64", feature = "xz", feature = "zstd"))]
#[test]
fn a_store_with_the_largest_window_is_not_taken_for_damaged() {
    // 2 GiB, as `zstd --long=31` makes it of a pipe, and 1.5, the most that `xz` takes (reserved, not used:
    // the rows are 8 bytes). The decoders refused both, and a scrub left the store without its rows.
    // A machine where this process cannot reserve that much cannot run them (and 64 MiB over, for what the program takes beside its window).
    let mut room = Vec::<u8>::new();
    if room.try_reserve_exact((2 << 30) + (64 << 20)).is_err() {
        eprintln!("skipped: not the memory for a window of 2 GiB");
        return;
    }
    drop(std::hint::black_box(room));
    let rows = b"a\t1\nb\t2\n";
    // The frame's magic, no length and no checksum, the window (1 << (10 + 21)); the last block, 8 bytes as they are.
    let zst = [&b"\x28\xb5\x2f\xfd\x00\xa8\x41\0\0"[..], rows].concat();
    let mut xz = tsvz::codec::encode_member(tsvz::Codec::Xz, rows).unwrap();
    xz[16] = 37; // the dictionary in the block's header (3 << 29), and that header's check
    let check = crc32fast::hash(&xz[12..20]);
    xz[20..24].copy_from_slice(&check.to_le_bytes());
    for (name, member) in [("s.tsvz.zst", zst), ("s.tsvz.xz", xz)] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(name), member).unwrap();
        for command in ["len", "scrub", "len"] {
            let (code, out, err) = records(dir.path(), &[command, name]);
            assert_eq!(code, 0, "{command} {name}: {err}");
            assert!(
                command == "scrub" || out == "2\n",
                "{command} {name}: {out}, {err}"
            );
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "{name}");
    }
}

/// At no limit on the address space, from what a `len` of the same rows takes in a plain store to 8 MiB more,
/// does a `len`, a `scrub` (of one part, and of three into a fourth) or an `append` of a `.EXT` store cost a
/// row, answer wrong with exit 0, or leave a file of its own where it fails and says why. Where the rows find
/// no room the program ends, as any does. `told`: the commands whose decoder or encoder takes so much more
/// than the rest (2.4 and 5 MiB in `.bz2`) that some of these limits have to find it out of memory.
#[cfg(all(
    target_os = "linux",
    any(feature = "bzip2", feature = "xz", feature = "zstd")
))]
fn no_limit_costs_a_row(ext: &str, told: &[&str]) {
    let (rows, more) = (random_rows(1, 2_000, 80), random_rows(2, 2_000, 80));
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let set = |name: &str, rows: &str| {
        let (code, _, err) = run_in(dir.path(), &["set", name, "-"], rows.as_bytes());
        assert_eq!(code, 0, "{err}");
    };
    set("plain.tsvz", &rows);
    fs::write(at("more"), &more).unwrap();
    let mut base = 2 << 20;
    let len = |bytes: u64| {
        let mut len = tsvz();
        len.current_dir(dir.path()).args(["len", "plain.tsvz"]);
        limited(&mut len, bytes).output().unwrap().stdout
    };
    while len(base) != b"2000\n" {
        base += 1 << 18;
        assert!(base < 1 << 30, "no `len` runs in 1 GiB");
    }
    let one = format!("s.tsvz.{ext}");
    set(&one, &rows);
    let lines: Vec<&str> = rows.split_inclusive('\n').collect();
    let parts = ["", ".1", ".5"].map(|n| format!("p.tsvz{n}.{ext}"));
    let made = format!("made.tsvz.{ext}"); // (each a store of its own first)
    for (part, lines) in parts.iter().zip(lines.chunks(700)) {
        set(&made, &lines.concat());
        fs::rename(at(&made), at(part)).unwrap();
    }
    for (command, args, files) in [
        ("len", vec!["len", &one], std::slice::from_ref(&one)),
        ("scrub", vec!["scrub", &one], std::slice::from_ref(&one)),
        (
            "append",
            vec!["append", &one, "-"],
            std::slice::from_ref(&one),
        ),
        ("scrub of three", vec!["scrub", &parts[0]], &parts),
    ] {
        let mut out_of_memory = 0;
        for bytes in (base..base + (8 << 20)).step_by(1 << 19) {
            let work = tempfile::tempdir().unwrap();
            for file in files {
                fs::copy(at(file), work.path().join(file)).unwrap();
            }
            let out = limited(tsvz().current_dir(work.path()).args(&args), bytes)
                .stdin(fs::File::open(at("more")).unwrap())
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            let what = format!("{command} .{ext}, {bytes} bytes, {}: {said}", out.status);
            let (_, now, _) = records(work.path(), &["read", args[1]]);
            let done = out.status.success();
            let added = if done && command == "append" {
                &more[..]
            } else {
                ""
            };
            assert!(now.strip_prefix(&rows) == Some(added), "{what}");
            if done && command == "len" {
                assert_eq!(out.stdout, b"2000\n", "{what}");
            }
            if out.status.code() == Some(1) {
                // (the second is the system's word for it, where it could not list the directory)
                let why = ["out of memory", "Cannot allocate memory"];
                assert!(why.iter().any(|why| said.contains(why)), "{what}");
                let left = fs::read_dir(work.path()).unwrap().count();
                assert_eq!(left, files.len(), "{what}");
                out_of_memory += 1;
            }
        }
        assert!(
            out_of_memory > 0 || !told.contains(&command),
            "{command} .{ext}"
        );
    }
    // A new loose file that cannot be compressed is not made: an empty one was left, whose next row was
    // then on line 1, where a program that reads it with a header takes it for that.
    let mut out_of_memory = 0;
    for bytes in (base..base + (8 << 20)).step_by(1 << 19) {
        let work = tempfile::tempdir().unwrap();
        let name = format!("new.tsv.{ext}");
        let out = limited(
            tsvz()
                .current_dir(work.path())
                .args(["set", &name, "a", "1"]),
            bytes,
        )
        .output()
        .unwrap();
        let left = fs::read_dir(work.path()).unwrap().count();
        match out.status.code() {
            Some(0) => assert_eq!(records(work.path(), &["read", &name]).1, "a\t1\n"),
            Some(1) => {
                let said = String::from_utf8_lossy(&out.stderr);
                assert_eq!(left, 0, ".{ext}, {bytes} bytes: {said}");
                out_of_memory += 1;
            }
            _ => assert_eq!(left, 0, ".{ext}, {bytes} bytes"), // (the program ended before it began)
        }
    }
    // (one row takes little of an `.xz` encoder)
    assert!(out_of_memory > 0 || ext != "bz2", ".{ext}");
}

#[cfg(all(target_os = "linux", feature = "bzip2"))]
#[test]
fn no_limit_on_the_address_space_costs_a_row_in_bz2() {
    no_limit_costs_a_row("bz2", &["len", "scrub", "append", "scrub of three"]);
}

#[cfg(all(target_os = "linux", feature = "xz"))]
#[test]
fn no_limit_on_the_address_space_costs_a_row_in_xz() {
    no_limit_costs_a_row("xz", &["scrub", "append"]);
}

#[cfg(all(target_os = "linux", feature = "zstd"))]
#[test]
fn no_limit_on_the_address_space_costs_a_row_in_zst() {
    no_limit_costs_a_row("zst", &[]);
}

#[test]
fn a_scrub_says_once_that_a_line_is_damaged() {
    // It reads a store of several parts two or three times: each read said it again.
    for (rotate, last) in [
        ("keep", "s.tsvz.2"), // compacted in place
        ("keep", "s.tsvz.9"), // into a new part
        ("rename", "s.tsvz.9"),
    ] {
        let dir = store(&format!("#_rotate_#\t{rotate}\na\t1\n\0\0b\t2\n"));
        fs::write(dir.path().join("s.tsvz.1"), "c\t3\n").unwrap();
        fs::write(dir.path().join(last), "d\t4\n").unwrap();
        let (code, _, err) = run_in(dir.path(), &["scrub", "s.tsvz"], b"");
        assert_eq!(code, 0, "{err}");
        assert_eq!(err.matches("holds zero bytes").count(), 1, "{err}");
    }
}

/// `gzip -c rows >> store` in many pieces, and a command that appends between two of them: it broke the block, and all of its rows were gone.
#[test]
fn an_append_waits_for_a_compressed_block_that_is_being_written() {
    use std::io::Write;
    let packed =
        |text: &str| tsvz::codec::encode_member(tsvz::name::Codec::Gzip, text.as_bytes()).unwrap();
    let rows: String = (0..400).map(|i| format!("k{i}\t{}\n", i * 7919)).collect();
    let (begun, block) = (packed("a\t1\nb\t2\n"), packed(&rows));
    for (name, store) in [
        ("s.tsvz.gz", "s.tsvz.gz"),
        ("s.tsv.gz", "s.tsv.gz"),
        ("s.tsvz.7.gz", "s.tsvz"),
    ] {
        for (args, left) in [
            (&["set", store, "new", "9"][..], 403),
            (&["append", store, "-"], 403),
            (&["setdefault", store, "new", "9"], 403),
            (&["delete", store, "a"], 401),
            (&["pop", store, "a"], 401),
            (&["popitem", store], 401),
        ] {
            // (once in ten: a busy machine can hold this process up for 1 s, after which a block counts as left)
            let whole = || {
                let d = tempfile::tempdir().unwrap();
                let p = d.path().join(name);
                let mut pieces = block.chunks(block.len() / 20);
                fs::write(&p, [&begun, pieces.next().unwrap()].concat()).unwrap();
                let mut child = tsvz()
                    .current_dir(d.path())
                    .args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap();
                let _ = child.stdin.take().unwrap().write_all(b"new\t9\n");
                let mut file = appends(&p);
                for piece in pieces {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    file.write_all(piece).unwrap();
                }
                assert!(child.wait().unwrap().success(), "{args:?}");
                records(d.path(), &["len", store]) == (0, format!("{left}\n"), String::new())
            };
            assert!((0..10).any(|_| whole()), "{args:?}");
        }
    }
}

/// What a killed program left is not waited for longer than it takes to tell; and nothing is, where the file has been still for some time, where such a block stays
/// where it is (a list of one column), or by a command that appends nothing.
#[test]
fn an_append_behind_a_block_that_nobody_ends_is_made_within_moments() {
    use std::time::{Duration, Instant, SystemTime};
    let block = tsvz::codec::encode_member(tsvz::name::Codec::Gzip, b"job1\njob2\njob3\n");
    let cut = &block.unwrap()[..20];
    let second = Duration::from_secs(1);
    for (name, op, age, waits) in [
        ("s.tsvz.gz", &["set", "a", "1"][..], 0, true),
        ("s.tsvz.gz", &["set", "a", "1"], 5, false),
        ("s.tsv.gz", &["popitem"], 0, false),
        ("s.tsvz.gz", &["len"], 0, false),
    ] {
        let took = || {
            let d = tempfile::tempdir().unwrap();
            let p = d.path().join(name);
            fs::write(&p, cut).unwrap();
            let then = SystemTime::now() - Duration::from_secs(age);
            appends(&p).set_modified(then).unwrap();
            let begun = Instant::now();
            run_in(d.path(), &[&op[..1], &[name], &op[1..]].concat(), b"");
            begun.elapsed()
        };
        match waits {
            // (once in ten too: held up for 2 s before it looks, it finds the file at rest)
            true => assert!((0..10).any(|_| took() >= second), "{op:?}: no wait"),
            false => assert!((0..10).any(|_| took() < second), "{op:?} {age}: a wait"),
        }
    }
}

/// The owner of a part may have no number in the user namespace of who scrubs it: what is made for him, the copy of the damaged bytes or a new part, stays as it was
/// made then. One who has a number gets it, the user 65534 too, as whom all others read there.
#[cfg(target_os = "linux")]
#[test]
fn what_is_made_for_an_owner_who_has_no_number_here_stays_as_it_was_made() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let damaged = &[("s.tsvz", "a\t1\n\0b\t2\n")][..];
    let several = &[
        ("s.tsvz", "a\t1\n"),
        ("s.tsvz.2", "a\t2\n"),
        ("s.tsvz.8", ""),
    ];
    // (inside: a namespace that has numbers for this user and for 65534 alone)
    for (owner, inside, owns) in [(1, true, 0), (65534, true, 65534), (65534, false, 65534)] {
        for parts in [damaged, several] {
            let d = tempfile::tempdir().unwrap();
            for (name, text) in parts {
                let p = d.path().join(name);
                fs::write(&p, text).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o666)).unwrap();
                if std::os::unix::fs::chown(&p, Some(owner), None).is_err() {
                    eprintln!("skipped: only root can give a file away");
                    return;
                }
            }
            let run = "echo in; read go; exec \"$0\" scrub s.tsvz";
            let mut scrub = Command::new(if inside { "unshare" } else { "sh" });
            scrub.args(&["-U", "sh", "-c", run][if inside { 0 } else { 2 }..]);
            let mut scrub = scrub
                .arg(env!("CARGO_BIN_EXE_tsvz"))
                .current_dir(d.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            let mut said = BufReader::new(scrub.stdout.take().unwrap());
            said.read_line(&mut line).unwrap();
            let maps = ["uid_map", "gid_map"].map(|map| format!("/proc/{}/{map}", scrub.id()));
            let mapped = maps
                .iter()
                .all(|map| fs::write(map, "0 0 1\n65534 65534 1\n").is_ok());
            if inside && !(line == "in\n" && mapped) {
                eprintln!("skipped: no user namespaces here");
                let _ = scrub.kill();
                scrub.wait().unwrap();
                continue;
            }
            scrub.stdin.take().unwrap().write_all(b"\n").unwrap();
            assert!(scrub.wait().unwrap().success());
            let new: Vec<u32> = fs::read_dir(d.path())
                .unwrap()
                .map(|e| e.unwrap())
                .filter(|e| parts.iter().all(|(name, _)| e.file_name() != *name))
                .map(|e| e.metadata().unwrap().uid())
                .collect();
            assert_eq!(new, [owns], "{owner} {inside} {}", parts.len());
        }
    }
}
