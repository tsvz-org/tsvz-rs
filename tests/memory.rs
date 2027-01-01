//! Peak memory of the `tsvz` binary, measured in a test binary of its own: a child's peak RSS
//! counts its parent's highest RSS before the child's `exec` (Linux records the old address
//! space's peak at `exec`), so the files are written a row at a time and the parent stays small.
#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// Peak RSS in KiB of `tsvz ARGS` run in `dir`, and its exit status, read with wait4 so no other
/// child counts.
fn peak_rss_kib(dir: &Path, args: &[&str]) -> (i32, i64) {
    peak_rss_preloading(dir, args, None)
}

/// [`peak_rss_kib`], with `preload` as the child's `LD_PRELOAD`.
#[allow(clippy::zombie_processes)] // reaped by wait4 below, which also reads its peak RSS
fn peak_rss_preloading(dir: &Path, args: &[&str], preload: Option<&Path>) -> (i32, i64) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tsvz"));
    command
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(preload) = preload {
        command.env("LD_PRELOAD", preload);
    }
    let child = command.spawn().unwrap();
    let mut status = 0;
    // SAFETY: an all-zero rusage is valid; wait4 reaps exactly this child and fills it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::wait4(child.id() as i32, &mut status, 0, &mut usage) },
        child.id() as i32
    );
    (status, usage.ru_maxrss)
}

/// Write `rows` rows of the layout the release notes' measurements use (`key%07d`, two
/// cells of 16 hex digits, `some text here`) after a header line, as one gzip member: the bytes
/// of text written.
fn one_gzip_member(path: &Path, rows: u64) -> u64 {
    let file = BufWriter::new(File::create(path).unwrap());
    let mut gz = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    let mut text = 0;
    let mut put = |line: String| {
        text += line.len() as u64;
        gz.write_all(line.as_bytes()).unwrap();
    };
    put("#key\tv1\tv2\tv3\n".into());
    for i in 0..rows {
        let x = i
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        put(format!("key{i:07}\t{x:016x}\t{x:016x}\tsome text here\n"));
    }
    gz.finish()
        .unwrap()
        .into_inner()
        .unwrap()
        .sync_all()
        .unwrap();
    text
}

/// A delete in a compressed loose file of more than one column holds no more of the member that
/// holds its first keyed line than a member of the default size (1 MiB), however large it is: it
/// decodes the member as far as that line. 0.2.0 held the whole file and the member's whole output: on
/// 400,000 rows (23 MiB of text, one gzip member), its test build peaked 65 MiB above a `len` of a
/// one-row file, and 0.2.1's 2.4 MiB above it (2026-11-23); the test allows 4.
#[test]
fn a_compressed_loose_delete_holds_no_more_of_a_large_member_than_its_default_size() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    std::fs::write(dir.join("tiny.tsv"), "a\t1\n").unwrap();
    let (code, base) = peak_rss_kib(dir, &["len", "tiny.tsv"]);
    assert_eq!(code, 0);
    let text = one_gzip_member(&dir.join("big.tsv.gz"), 400_000) as i64 / 1024;
    let (code, kib) = peak_rss_kib(dir, &["delete", "big.tsv.gz", "key0000005"]);
    assert_eq!(code, 0);
    assert!(
        kib - base < 4 * 1024,
        "a delete in {text} KiB of text in one member peaked at {kib} KiB, {base} KiB for a len of one row"
    );
}

/// For `LD_PRELOAD`: every file system says it is NFS, and no file is read past its pages, as a disk of this host takes only reads of whole blocks so.
#[cfg(all(target_env = "gnu", target_pointer_width = "64"))]
const AS_NFS: &str = r#"#define _GNU_SOURCE
#include <fcntl.h>
#include <stdarg.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <unistd.h>
int fstatfs64(int fd, struct statfs64 *s) {
	int answer = syscall(SYS_fstatfs, fd, s);
	if (!answer) s->f_type = 0x6969;
	return answer;
}
int fstatfs(int fd, struct statfs *s) { return fstatfs64(fd, (struct statfs64 *)s); }
int fcntl(int fd, int cmd, ...) {
	va_list more;
	va_start(more, cmd);
	long with = va_arg(more, long);
	va_end(more);
	if (cmd == F_SETFL) with &= ~(long)O_DIRECT;
	return syscall(SYS_fcntl, fd, cmd, with);
}
"#;

/// On NFS a `popitem` from a compressed store reads it again under the lock, and lets go of the rows of the first read before that. 0.2.17 held them once;
/// 0.2.18 as first written held both reads, and under `ulimit -v` aborted where 0.2.17 gave the row. On 200,000 rows (12 MiB of text), its test build
/// peaked at 1.7 times the same `popitem` off NFS (2027-01-01); the test allows 1.25.
#[cfg(all(target_env = "gnu", target_pointer_width = "64"))]
#[test]
fn a_popitem_on_nfs_holds_the_rows_of_a_compressed_store_once() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let (c, so) = (dir.join("nfs.c"), dir.join("nfs.so"));
    std::fs::write(&c, AS_NFS).unwrap();
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .args([&so, &c])
        .status()
        .expect("cc");
    assert!(built.success());
    one_gzip_member(&dir.join("s.tsvz.gz"), 200_000);
    let (code, own) = peak_rss_kib(dir, &["popitem", "s.tsvz.gz"]);
    assert_eq!(code, 0);
    let (code, kib) = peak_rss_preloading(dir, &["popitem", "s.tsvz.gz"], Some(&so));
    assert_eq!(code, 0);
    assert!(
        kib < own * 5 / 4,
        "a popitem on NFS peaked at {kib} KiB, off it at {own} KiB"
    );
}

/// Write `rows` lines of `keys` keys in turn, of the layout above, to a plain loose file: the
/// bytes written.
fn loose_rows(path: &Path, rows: u64, keys: u64) -> u64 {
    let mut file = BufWriter::new(File::create(path).unwrap());
    let mut text = 0;
    for i in 0..rows {
        let x = i
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let line = format!("key{:07}\t{x:016x}\t{x:016x}\tsome text here\n", i % keys);
        text += line.len() as u64;
        file.write_all(line.as_bytes()).unwrap();
    }
    file.into_inner().unwrap().sync_all().unwrap();
    text
}

/// A loose scrub reads the file twice: the first read keeps whether each line stays and what each
/// reader read of each key, the second writes the lines kept as it reads them, so memory follows
/// the keys, with the file held once by the in-place rewrite (to put it back should the write
/// fail). 0.2.0 held every line, each in a buffer of its own: on 400,000 lines of 1,000 keys (23
/// MiB), its test build peaked 69 MiB above a `len` of a one-row file, and 0.2.1's 25 MiB above it
/// (2026-11-23); the test allows one and a half times the file.
#[test]
fn a_loose_scrub_holds_the_file_once_and_what_its_keys_keep() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    std::fs::write(dir.join("tiny.tsv"), "a\t1\n").unwrap();
    let (_, base) = peak_rss_kib(dir, &["len", "tiny.tsv"]);
    let text = loose_rows(&dir.join("big.tsv"), 400_000, 1_000) as i64 / 1024;
    let (code, kib) = peak_rss_kib(dir, &["scrub", "big.tsv"]);
    assert_eq!(code, 0);
    assert!(
        kib - base < text * 3 / 2,
        "a scrub of {text} KiB peaked at {kib} KiB, {base} KiB for a len of one row"
    );
}

/// A scrub of a store writes its new content from the rows as it holds them, and lets go of them before
/// it reads the old bytes to compare. 0.2.10 made a copy of every cell of every row first: on 136,000
/// rows of 60 bytes (8 MiB), its test build peaked at some 10 times the text, and this one at 6.5
/// (2026-12-24); the test allows 8.
#[test]
fn a_scrub_makes_no_copy_of_the_rows() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let text = loose_rows(&dir.join("s.tsvz"), 136_000, u64::MAX) as i64 / 1024;
    std::fs::write(dir.join("tiny.tsvz"), "a\t1\n").unwrap();
    let (_, base) = peak_rss_kib(dir, &["scrub", "tiny.tsvz"]);
    let (code, kib) = peak_rss_kib(dir, &["scrub", "s.tsvz"]);
    assert_eq!(code, 0);
    assert!(
        kib - base < text * 8,
        "a scrub of {text} KiB peaked at {kib} KiB, {base} KiB for one row"
    );
}

/// A scrub of a `.xz` store compresses its members side by side, and takes little more memory for it than
/// one of the same store uncompressed, however many cores there are: the encoder at work on a member of
/// 1 MiB holds some 11 MiB, and not the 23 of `xz -6`, whose dictionary of 8 MiB finds nothing more in
/// it, and there is one for each 8 MiB at most. Above the uncompressed scrub, the test build peaked 9 MiB
/// at one member, 15 with that dictionary (2026-12-24); the test allows 12. At twelve it peaks no higher;
/// with one encoder for each member, some 100 MiB above it.
#[cfg(feature = "xz")]
#[test]
fn a_scrub_in_xz_takes_little_more_than_one_uncompressed() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    for members in [1, 12] {
        let text = loose_rows(&dir.join("s.tsvz"), members * 17_000, u64::MAX) / 1024;
        let rows = File::open(dir.join("s.tsvz")).unwrap();
        let status = Command::new(env!("CARGO_BIN_EXE_tsvz"))
            .current_dir(dir)
            .args(["set", &format!("{members}.tsvz.xz"), "-"])
            .stdin(rows)
            .status()
            .unwrap();
        assert!(status.success());
        let (code, plain) = peak_rss_kib(dir, &["scrub", "s.tsvz"]);
        assert_eq!(code, 0);
        let (code, kib) = peak_rss_kib(dir, &["scrub", &format!("{members}.tsvz.xz")]);
        assert_eq!(code, 0);
        assert!(
            kib - plain < 12 * 1024,
            "a scrub of {text} KiB peaked at {kib} KiB in xz, at {plain} KiB uncompressed"
        );
    }
}

/// A delete in a one-column loose file reads it twice too: which lines go, then the rest written
/// as they are read, and held once more by the in-place rewrite. 0.2.0 held every line: on
/// 1,000,000 keys alone (9.5 MiB), its test build peaked 106 MiB above a `len` of a one-row file,
/// and 0.2.1's 23 MiB above it (2026-11-23); the test allows three times the file.
#[test]
fn a_one_column_delete_holds_the_file_twice_at_most() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    std::fs::write(dir.join("tiny.tsv"), "a\t1\n").unwrap();
    let (_, base) = peak_rss_kib(dir, &["len", "tiny.tsv"]);
    let mut file = BufWriter::new(File::create(dir.join("one.tsv")).unwrap());
    for i in 0..1_000_000 {
        writeln!(file, "k{i:08}").unwrap();
    }
    file.into_inner().unwrap().sync_all().unwrap();
    let text = std::fs::metadata(dir.join("one.tsv")).unwrap().len() as i64 / 1024;
    let (code, kib) = peak_rss_kib(dir, &["delete", "one.tsv", "k00000005"]);
    assert_eq!(code, 0);
    assert!(
        kib - base < text * 3,
        "a one-column delete in {text} KiB peaked at {kib} KiB, {base} KiB for a len of one row"
    );
    // counted a buffer at a time: the parent's own peak counts in a child's (above)
    let left = std::io::BufReader::new(File::open(dir.join("one.tsv")).unwrap());
    assert_eq!(std::io::BufRead::lines(left).count(), 999_999);
}
