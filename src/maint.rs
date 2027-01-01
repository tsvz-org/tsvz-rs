//! Maintenance: clear and scrub (§19.8, §19.2.3, §19.4). A one-part store is rewritten in place
//! the way TSVZ.py writes it; a multi-part store is cleared with tombstones, and scrubbed by
//! compacting the parts before the active one into the last of them, in place.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
#[cfg(feature = "cli")]
use std::time::{Duration, Instant};

use crate::escape;
use crate::inplace::{self, Beside, Form, New};
use crate::loose;
use crate::name::Codec;
use crate::parts::{self, Stamp};
use crate::replay::{DEFAULT_MEMBER_SIZE, Markers, Policy, SPEC_VERSION};
use crate::store::Took;
#[cfg(feature = "cli")]
use crate::write::{HOLD_STILL, last_line};
use crate::write::{Writer, sync};
use crate::{Error, Options, Row, Scope, Store, Warning, codec, lock};

/// What a clear or scrub did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// The part was rewritten (or, for a multi-part `clear`, tombstones were appended).
    Written,
    /// The new content equals the old: nothing was written.
    Unchanged,
    /// The read stopped at damaged data (§4.10): the part was rewritten from what was read and
    /// its original bytes kept in `backup`; the operation still failed (exit 1).
    Partial { backup: Option<PathBuf> },
}

/// Reads a scrub, a clear or a loose delete makes before it gives up on a store that keeps changing
/// (§18.8): another scrub or a clear, a file put in the store's place, or a line that was not whole yet as it was
/// read comes between once or twice. The last read of a `.tsvz` store of one part is made under its lock, as those of a
/// loose file after the first are ([`lock_to_read`]): beside other scrubs, or beside large appends, which a read without it
/// can find half done each time, it gets through. An append does not count: it stays, behind what a scrub writes
/// ([`How::keep`]).
const ATTEMPTS: usize = 3;

fn marker_line(out: &mut String, d: u8, key: &str, value: &str) {
    out.push_str(key);
    out.push(d as char);
    escape::encode_into(out, value, d, false);
    out.push('\n');
}

/// Marker lines that re-create the markers of `s` (§19.2.3a), in TSVZ.py's order. `compensate` writes stripping
/// and fill-empty off for the rows that follow (§19.4); `version` adds the `#_version_#` line. The line that
/// takes the defaults off is one of them: a `TSVZed` with defaults of its own writes them into a file that
/// has no line for them, and they were back.
fn preamble(out: &mut String, s: &Store, compensate: bool, version: bool) {
    let (m, d) = (s.markers(), s.format().delimiter);
    if version {
        marker_line(out, d, "#_version_#", "1");
    }
    if compensate {
        marker_line(out, d, "#_strip_trailing_whites_#", "false");
        marker_line(out, d, "#_fill_empty_with_default_#", "false");
    } else {
        if !m.strip {
            marker_line(out, d, "#_strip_trailing_whites_#", "false");
        }
        if m.fill_empty {
            marker_line(out, d, "#_fill_empty_with_default_#", "true");
        }
    }
    if !m.return_missing {
        marker_line(out, d, "#_return_defaults_when_missing_#", "false");
    }
    if m.rotate != "keep" {
        marker_line(out, d, "#_rotate_#", m.rotate);
    }
    if m.write_ack != "memory" {
        marker_line(out, d, "#_write_ack_#", m.write_ack);
    }
    if m.member_size != DEFAULT_MEMBER_SIZE {
        marker_line(out, d, "#_member_size_#", &m.member_size.to_string());
    }
    if m.on_corruption != Policy::Recover {
        marker_line(out, d, "#_on_corruption_#", m.on_corruption.name());
    }
    if m.defaults.iter().any(|v| !v.is_empty()) {
        out.push_str("#_defaults_#");
        for v in m.defaults.iter() {
            out.push(d as char);
            escape::encode_into(out, v, d, false);
        }
        out.push('\n');
    } else if s.defaults_reset() {
        out.push_str("#_defaults_#\n");
    }
}

/// The cells of `row`, resolved and padded with empty ones to the width of the final defaults.
fn padded<'r>(row: Row<'r>, m: &Markers) -> impl Iterator<Item = &'r str> + use<'r> {
    let short = m.defaults.len().saturating_sub(row.len());
    row.cells().chain(std::iter::repeat_n("", short))
}

/// Write one row: its key, then its cells ([`padded`]).
fn row_line(out: &mut String, key: &str, row: Row<'_>, m: &Markers, d: u8) {
    escape::encode_into(out, key, d, true);
    for c in padded(row, m) {
        out.push(d as char);
        escape::encode_into(out, c, d, false);
    }
    out.push('\n');
}

/// Whether a written row reads back the same under the final markers (§19.4).
fn round_trips(key: &str, row: Row<'_>, m: &Markers) -> bool {
    if m.strip
        && std::iter::once(key)
            .chain(padded(row, m))
            .any(|c| c.ends_with([' ', '\t']))
    {
        return false;
    }
    !(m.fill_empty
        && padded(row, m)
            .enumerate()
            .any(|(j, c)| c.is_empty() && m.defaults.get(j).is_some_and(|d| !d.is_empty())))
}

/// The snapshot content of §19.2.3 for a strict store read whole, as TSVZ.py writes it: the
/// header comment, the markers, then one fully resolved row per live key, padded with empty
/// cells to the width of the final defaults; the compensating layout of §19.4 when a row would
/// not read back the same. (A loose file's scrub keeps its lines instead: `loose::ScrubPlan`.)
pub(crate) fn snapshot(s: &Store) -> String {
    let d = s.format().delimiter;
    let m = s.markers();
    let mut out = String::new();
    if let Some(h) = s.header() {
        out.push_str(h);
        out.push('\n');
    }
    let compensate = !s.iter().all(|(k, row)| round_trips(k, row, m));
    preamble(&mut out, s, compensate, true);
    for (k, row) in s.iter() {
        row_line(&mut out, k, row, m, d);
    }
    if compensate {
        if m.strip {
            marker_line(&mut out, d, "#_strip_trailing_whites_#", "true");
        }
        if m.fill_empty {
            marker_line(&mut out, d, "#_fill_empty_with_default_#", "true");
        }
    }
    out
}

/// The content of the part a multi-part scrub compacts into, while the parts before it are
/// still read first (§19.5 `keep`, or until they are rotated): it must leave no trace of their
/// state. Stripping goes off and every key in `deleted` (the keys any of them leave live) is
/// deleted, every stateful marker is set explicitly, then come the rows, fully resolved
/// (§19.4), and the final stripping and fill-empty settings. Read after those parts, or after
/// any first ones of them, or alone, it reads as the whole prefix does.
fn restating_snapshot(s: &Store, deleted: &[String]) -> String {
    let d = s.format().delimiter;
    let m = s.markers();
    let flag = |on: bool| if on { "true" } else { "false" };
    let mut out = String::new();
    if let Some(h) = s.header() {
        out.push_str(h);
        out.push('\n');
    }
    marker_line(&mut out, d, "#_version_#", "1");
    marker_line(&mut out, d, "#_strip_trailing_whites_#", "false");
    for key in deleted {
        escape::encode_into(&mut out, key, d, true);
        out.push('\n');
    }
    marker_line(&mut out, d, "#_fill_empty_with_default_#", "false");
    marker_line(
        &mut out,
        d,
        "#_return_defaults_when_missing_#",
        flag(m.return_missing),
    );
    marker_line(&mut out, d, "#_rotate_#", m.rotate);
    marker_line(&mut out, d, "#_write_ack_#", m.write_ack);
    marker_line(&mut out, d, "#_member_size_#", &m.member_size.to_string());
    marker_line(&mut out, d, "#_on_corruption_#", m.on_corruption.name());
    out.push_str("#_defaults_#");
    for v in m.defaults.iter() {
        out.push(d as char);
        escape::encode_into(&mut out, v, d, false);
    }
    out.push('\n');
    for (key, row) in s.iter() {
        row_line(&mut out, key, row, m, d);
    }
    marker_line(&mut out, d, "#_strip_trailing_whites_#", flag(m.strip));
    marker_line(
        &mut out,
        d,
        "#_fill_empty_with_default_#",
        flag(m.fill_empty),
    );
    out
}

/// `content`, for a part that other parts precede, begun with `#_snapshot_#` after its header
/// comment (§19.10.2): it reads alone as those parts and it do, and a reader that implements
/// §19.10 begins there instead of replaying them (§19.10.3). The scrub's guards check that it
/// reads so, both alone and after them.
fn marked(s: &Store, content: String) -> String {
    let at = s.header().map_or(0, |h| h.len() + 1);
    let mut out = String::with_capacity(content.len() + 13);
    out.push_str(&content[..at]);
    out.push_str("#_snapshot_#\n");
    out.push_str(&content[at..]);
    out
}

/// The spec version newer than this tsvz implements that a `#_version_#` line of the read
/// declared, as words; None when every one is implemented (§6.3).
fn newer_version(s: &Store) -> Option<String> {
    match s.newest_version() {
        n if n <= SPEC_VERSION => None,
        u64::MAX => Some("a spec version of 20 digits or more".into()),
        n => Some(format!("spec version {n}")),
    }
}

fn stamp(path: &Path) -> Result<Stamp, Error> {
    std::fs::metadata(path)
        .map(|m| Stamp::of(&m))
        .map_err(|e| Error::io(path, e))
}

/// The write lock on `file`, the part at `path`, to keep while the part is read by its name and then
/// rewritten ([`rewrite`]), so that no other writer comes between. None where it would not last or
/// would be in the way: a classic one goes with the first close of a read, and one on an SMB share of
/// an older Linux client keeps the reads out. The part is then locked to be written only.
fn lock_to_read<'f>(file: &'f File, path: &Path) -> Result<Option<lock::Guard<'f>>, Error> {
    let held = lock::lock(file).map_err(|e| Error::io(path, e))?;
    Ok(Some(held).filter(|held| !held.classic() && readable(path)))
}

/// Whether the first byte of the file at `path`, which this process holds locked, can be read through
/// another descriptor.
fn readable(path: &Path) -> bool {
    use std::os::unix::fs::FileExt;
    File::open(path).is_ok_and(|file| file.read_at(&mut [0], 0).is_ok())
}

/// `content` as the part at `path`, in `codec`, is to hold it.
fn stored(
    path: &Path,
    content: Vec<u8>,
    format: crate::Format,
    codec: Option<Codec>,
    member_size: u64,
) -> Result<New, Error> {
    let form = Form {
        codec,
        strict: format.strict,
        delimiter: format.delimiter,
    };
    New::of(content, form, member_size as usize).map_err(|e| Error::io(path, e))
}

fn open_to_rewrite(path: &Path) -> Result<File, Error> {
    let mut options = OpenOptions::new();
    let opened = options.read(true).write(true).open(path);
    opened.map_err(|e| Error::io(path, e))
}

/// What a part holds under its lock ([`held_now`]).
struct Now {
    bytes: Vec<u8>,
    /// What other programs have appended since it was read, uncompressed ([`Took::appended`]).
    appended: Vec<u8>,
}

/// What `file`, the part at `path`, which the caller has locked, holds now, of a `list` ([`New::list`]) as far as it was read. None where it is to be read
/// again: others did more to it since the read that `took` it than append to it, or another scrub's rotation renamed it away between
/// its opening and the lock, as [`Writer::append_at`] checks too.
fn held_now(path: &Path, mut file: &File, took: &Took, list: bool) -> Result<Option<Now>, Error> {
    let io = |e: io::Error| Error::io(path, e);
    let (stamp, most) = match list {
        true => (took.stamp, took.stamp.size),
        false => (Stamp::of(&file.metadata().map_err(io)?), u64::MAX),
    };
    let mut bytes = Vec::new();
    if !crate::write::names(path, file) {
        return Ok(None);
    }
    file.rewind().map_err(io)?; // (a held one may have been copied from: `backup`)
    file.take(most).read_to_end(&mut bytes).map_err(io)?;
    let appended = took.appended(&stamp, &bytes).map_err(io)?;
    let appended = appended.map(std::borrow::Cow::into_owned);
    Ok(appended.map(|appended| Now { bytes, appended }))
}

/// How [`rewrite`] goes about it.
#[derive(Default)]
struct How<'a> {
    /// The part's write lock, where the caller has it.
    held: Option<lock::Guard<'a>>,
    /// What other programs have appended since the read stays, behind the new content: this one leaves a reader in the
    /// state that the old one left it in, as for any row that is appended after a scrub. Else the part is read again. So does a store's last line
    /// whose end is still to come ([`Form::whole`]), unless nobody else has the file open: a program that is gone left it.
    keep: bool,
    /// Nothing is written beside a program on another host that appends to the part and is never still ([`inplace::who_appends`]).
    yields: bool,
    /// The part's old bytes are first copied to a `.damaged-` backup ([`copy_damaged`]), just before the rewrite, once
    /// the part is the one read and holds other bytes. The backup's path is put here, for the caller to tell
    /// ([`tell_kept`]) once the lock is let go.
    damaged: Option<&'a mut Option<PathBuf>>,
    /// The parts whose rows the new content holds, where there are several: the part is made no more open than any of
    /// them ([`narrow`]). It is as open as before again only where it surely holds none of those rows.
    rows_of: &'a [parts::Part],
    /// What these were as they were read.
    read: &'a [Stamp],
    /// Set where the old content has gone, or could not be put back after an error ([`inplace::over`]): a row that the new one does
    /// not hold can be out of the part, also where the rewrite fails.
    touched: Option<&'a mut bool>,
    /// Called where that is so and a signal waits that ends this program as the rewrite is done: nobody hears of such a row else.
    ends: Option<&'a dyn Fn()>,
}

/// Make `new` a part's bytes in place, keeping the file (§18.7, §19.8: [`inplace::over`]), under the write lock, for which
/// other writers wait no longer than this takes: the part was read without it (but for a later try's read), and `took` tells
/// what they have done to it since.
/// Ok(None): it is to be read again ([`held_now`]), or a program on another host appends to it and is never still ([`inplace::who_appends`]);
/// Ok(Some(false)): it already held these bytes.
fn rewrite(path: &Path, mut new: New, took: &Took, how: How<'_>) -> Result<Option<bool>, Error> {
    let io = |e: io::Error| Error::io(path, e);
    let opened;
    let held = match how.held {
        Some(held) => held,
        None => {
            opened = open_to_rewrite(path)?;
            lock::lock(&opened).map_err(io)?
        }
    };
    let file = held.file();
    let mut beside = Beside::Nobody;
    if how.yields {
        match inplace::who_appends(file).map_err(io)? {
            Some(known) => beside = known,
            None => return Ok(None),
        }
    }
    let old = match held_now(path, file, took, new.list)? {
        Some(now) if now.appended.is_empty() || how.keep => {
            // (and the line that the read ended within, whose end is still to come: it is no row yet. Where nobody else has the file open a program that is
            // gone left it: it goes; and so do zero bytes at the end, which a crash leaves and no program writes: with a row behind them they are damage.
            // Where a zero byte is the delimiter they are the end of a cell, but in a line that begins with one: it has no key)
            let read = &now.bytes[..took.stamp.size as usize];
            let whole = new.form.whole(read);
            let cells = new.form.delimiter == 0 && read.get(whole).is_some_and(|b| *b != 0);
            let zeros = read.ends_with(b"\0") && !cells;
            let left = || parts::local(file) && lock::alone(file).is_some();
            let from = if how.keep && whole < read.len() && !zeros && !left() {
                whole
            } else {
                read.len()
            };
            let since = &now.bytes[from..];
            new.add(since, &now.appended);
            beside = beside.or(!since.is_empty());
            now.bytes
        }
        _ => return Ok(None),
    };
    // A line or member that the read ended within can be one that a program without the lock is writing now: it is waited for, and all read anew.
    // (Only where the read ended so and something is to be written: the wait writes a byte, which changes the file's time.)
    if took.open && old != new.bytes && inplace::goes_on(file, old.len(), &new).map_err(io)? {
        return Ok(None);
    }
    // From here on a Ctrl-C waits until the part is whole again, no longer than its content, with the mode of the rows in it.
    uninterrupted(|before| {
        let Some(narrowed) = narrow(file, path, how.rows_of, how.read)? else {
            return Ok(None);
        };
        if old == new.bytes {
            return Ok(Some(false));
        }
        let mut own = false;
        let touched = how.touched.unwrap_or(&mut own);
        let written = (|| {
            if let Some(kept) = how.damaged {
                *kept = Some(copy_damaged(path, file, &old)?);
            }
            let alone = how.rows_of.is_empty();
            inplace::over(file, path, old, new, alone, beside, touched).map_err(io)
        })();
        if let (Some(mode), false, Err(_)) = (narrowed, *touched, &written) {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(mode));
        }
        if let (Some(say), true) = (how.ends, (*touched || written.is_ok()) && ending(before)) {
            drop(held); // (where nobody reads what it says, that can stand still: others go on)
            say();
        }
        written.map(|()| Some(true))
    })
}

/// The signals that wait for a rewrite ([`uninterrupted`]).
const ENDS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Whether one of them waits just now that ends this program once it is no longer held back: not one that it ignores (that waits too, while it is held back),
/// nor one that was held back `before`, as by the program that began this one.
fn ending(before: &libc::sigset_t) -> bool {
    // SAFETY: an all-zero set is valid, and the calls only read and write it.
    let waits = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigpending(&mut set);
        ENDS.map(|signal| {
            libc::sigismember(&set, signal) == 1 && libc::sigismember(before, signal) != 1
        })
    };
    let heard = |(signal, waits)| waits && lock::on_signal(signal) != libc::SIG_IGN;
    // (the first process of a container is not ended by one that it does not handle)
    std::process::id() != 1 && ENDS.into_iter().zip(waits).any(heard)
}

/// `act`, for whose length Ctrl-C, SIGTERM and SIGHUP wait: one that came ends the program after it. (`act` is told what was held back before.) A part that
/// is rewritten is as long as its content by then, its rows in their order. (A handler has them blocked all the time.) A
/// thread that is started in it never takes one.
pub(crate) fn uninterrupted<T>(act: impl FnOnce(&libc::sigset_t) -> T) -> T {
    let _quiet = lock::Quiet::new(); // (what stands still as it is said has to end by a Ctrl-C)
    // SAFETY: the sets are initialized by sigemptyset and pthread_sigmask before use, and the mask is this
    // thread's own.
    let before = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in ENDS {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut before);
        before
    };
    let done = act(&before);
    // SAFETY: `before` is the mask that this thread had.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut()) };
    done
}

fn local_timestamp() -> String {
    // SAFETY: `time` and `localtime_r` only write to the values passed in.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Give a new file, which its owner alone may open yet, the owner and group of `part`, or its group alone, where that is allowed. (Its group alone too where
/// that owner has no number here: [`acts_for_owner`].)
pub(crate) fn match_owner(copy: &File, part: &File) {
    use std::os::unix::fs::{MetadataExt, fchown};
    let Ok(like) = part.metadata() else { return };
    let gid = Some(like.gid());
    if !(acts_for_owner(part) && fchown(copy, Some(like.uid()), gid).is_ok()) {
        let _ = fchown(copy, None, gid);
    }
}

/// Whether this process may act for the owner of `file`, as he himself and root may; not root of a user namespace in which that one has no number: the system
/// lets it read a file without setting its time (O_NOATIME) just then.
#[cfg(target_os = "linux")]
fn acts_for_owner(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: the calls read and set the flags of the open file that `file` keeps.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NOATIME) == 0
            && libc::fcntl(fd, libc::F_SETFL, flags) == 0
    }
}

/// There are no such namespaces elsewhere.
#[cfg(not(target_os = "linux"))]
fn acts_for_owner(_file: &File) -> bool {
    true
}

/// Copy a damaged part's bytes to `<part>.damaged-<local time>` (`.1`, `.2`, … when taken) and
/// sync it, before a rewrite drops the damage (§4.10, §16.6), as TSVZ.py does, under the part's lock, `held` or one taken here.
/// None, and no copy, where the part is to be read again ([`held_now`]): the damage can be another
/// file's, put at the name since, or none, where another scrub was rewriting the part under the read.
fn backup(
    path: &Path,
    took: &Took,
    held: Option<&lock::Guard<'_>>,
    options: &Options,
) -> Result<Option<PathBuf>, Error> {
    let io = |e: io::Error| Error::io(path, e);
    let opened;
    let (file, own) = match held {
        Some(held) => (held.file(), None),
        None => {
            opened = open_to_rewrite(path)?;
            (&opened, Some(lock::lock(&opened).map_err(io)?))
        }
    };
    let Some(now) = held_now(path, file, took, false)? else {
        return Ok(None);
    };
    let target = copy_damaged(path, file, &now.bytes)?;
    // Told once a lock taken here is let go: a callback that opens the part would release a classic one
    // (docs/limitations.md), which a held one never is.
    drop(own);
    tell_kept(path, &target, options);
    Ok(Some(target))
}

/// Write `bytes`, of the damaged part at `path` (`part`, as it is open), to a new
/// `<part>.damaged-<local time>` (`.1`, `.2`, … when taken), synced; its path. The caller holds the
/// part's lock.
fn copy_damaged(path: &Path, part: &File, bytes: &[u8]) -> Result<PathBuf, Error> {
    // Its owner's alone, as TSVZ.py's: the store's owner, where this user is it or may give the copy away.
    let first = PathBuf::from(format!("{}.damaged-{}", path.display(), local_timestamp()));
    let mut target = first.clone();
    let mut n = 0;
    let mut copy = loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)
        {
            Ok(f) => break f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                n += 1;
                target = PathBuf::from(format!("{}.{n}", first.display()));
            }
            Err(e) => return Err(Error::io(&target, e)),
        }
    };
    match_owner(&copy, part);
    let copied = copy
        .write_all(bytes)
        .and_then(|()| sync(&copy, File::sync_all));
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&target);
        return Err(Error::io(&target, e));
    }
    sync_dir(&target);
    Ok(target)
}

/// Say that the damaged part at `path` was kept in `copy`.
fn tell_kept(path: &Path, copy: &Path, options: &Options) {
    if let Some(w) = &options.warnings {
        w(&Warning {
            part: path.to_path_buf(),
            offset: None,
            message: format!(
                "kept the bytes of this part, whose damage (or unchecked checksum lines) is not rewritten, in {}",
                copy.display()
            ),
        });
    }
}

/// A path naming one numbered part of a strict store is not a store: rewriting that part alone
/// would drop the tombstones and markers the rest of the store needs (TSVZ.py refuses it too). A
/// loose file is one file whatever its name (§20.2.4), `app.tsv.1` too, as every other operation
/// takes it.
fn refuse_a_part(op: &str, path: &Path) -> Result<(), Error> {
    let strict = crate::name::format_of(path).is_some_and(|f| f.strict);
    if strict && crate::name::names_a_part(path) {
        return Err(Error::Refused(format!(
            "{}: {op} skipped: the path names one part of a multi-part store; {op} the store path instead; nothing was written",
            path.display()
        )));
    }
    Ok(())
}

/// A whole read for a rewrite: of every part, also those before the last snapshot part, and never
/// past a part it cannot read, since what it writes would lose that part's rows.
fn whole(options: &Options) -> Options {
    Options {
        scope: Scope::All,
        verify: false,
        skip_unreadable: false,
        every_part: true,
        upto: Some(u64::MAX),
        lines: None,
        ..options.clone()
    }
}

/// `options`, whose callback hears each warning once: a rewrite reads a store more than once, and begins
/// again where another program wrote to it meanwhile.
fn once(options: &Options) -> Options {
    Options {
        warnings: crate::error::once(options.warnings.clone()),
        ..options.clone()
    }
}

/// The delimiter of the loose file `store` as a read takes it (`-d`, else its name's), or None for
/// a strict store.
fn loose_delimiter(store: &Path, options: &Options) -> Result<Option<u8>, Error> {
    let format = crate::name::format_of(store).ok_or_else(|| Error::BadPath(store.into()))?;
    Ok((!format.strict).then(|| options.delimiter.unwrap_or(format.delimiter)))
}

/// A whole read of a loose file that gives its lines to `plan` (and rows to no one).
fn planned<P: loose::Planner + 'static>(options: &Options, plan: &Arc<Mutex<P>>) -> Options {
    let sink: loose::Sink = plan.clone();
    Options {
        lines: Some(sink),
        ..whole(options)
    }
}

/// The second read of a loose rewrite: the lines `kept` keeps, as the file has them or as the
/// plan puts them. None when the file no longer gives the lines the plan was made from (it
/// changed between the reads).
fn write_kept(
    store: &Path,
    options: &Options,
    kept: loose::Kept,
    took: &Took,
) -> Result<Option<Vec<u8>>, Error> {
    let writer = Arc::new(Mutex::new(loose::Writer::new(kept)));
    // As far as the first read went, which said its warnings.
    let again = Options {
        warnings: None,
        upto: Some(took.stamp.size),
        ..planned(options, &writer)
    };
    Store::open(store, again)?;
    let mut w = writer.lock().expect("a planner never panics");
    if !w.same_lines() {
        return Ok(None);
    }
    Ok(Some(std::mem::take(&mut w.out)))
}

/// Compact a store with §19.4 fidelity (§20.2 `scrub`). A one-part store is compacted in place
/// (§19.8), under its lock: the reads before take none, but for the last try's, and what other programs
/// append to it meanwhile stays, behind the new content, byte for byte (§18.8). In a multi-part store, the
/// parts before the active one, which no writer appends to (§17.7), are snapshotted into a new part between
/// them and the active one when an ordinal is free there (§19.2: written aside, checked, then linked in whole,
/// so readers see the parts before or after it, never a part being rewritten), else compacted into the last of
/// them, in place (as where that part cannot be linked in, or cannot be given their access control list's
/// group); then `#_rotate_#` applies to the parts the snapshot holds (§19.5). The active part is
/// never touched, so writers go on appending. A part rewritten in place says every row wherever a kill ends that, but for
/// the one part of a store where there is no room for its new content twice. A multi-part scrub is refused, with
/// nothing written, when those parts cannot be read whole or hold checksum segments (§15),
/// which compacting them would break for the active part.
pub fn scrub(store: &Path, options: &Options) -> Result<Outcome, Error> {
    refuse_a_part("scrub", store)?;
    let options = &once(options);
    let mut backed_up: Vec<(Stamp, PathBuf)> = Vec::new();
    let mut why = "the store kept changing while it was being compacted".to_string();
    // The error of a file found missing by every attempt so far, the same file each time.
    let mut missing: Option<Error> = None;
    for at in 0..ATTEMPTS {
        match attempt(store, options, at + 1 == ATTEMPTS, &mut backed_up) {
            Ok(Step::Done(outcome)) => {
                // Copies of a damaged part an attempt made, other than the one the outcome names.
                let named = match &outcome {
                    Outcome::Partial { backup } => backup.clone(),
                    _ => None,
                };
                if let Some(w) = &options.warnings {
                    for (_, copy) in backed_up.iter().filter(|(_, c)| Some(c) != named.as_ref()) {
                        w(&Warning {
                            part: copy.clone(),
                            offset: None,
                            message: "a copy of the damaged part, as it was before it changed"
                                .into(),
                        });
                    }
                }
                return Ok(outcome);
            }
            Ok(Step::Again(gone)) => {
                let same = |a: &Error, b: &Error| io_path(a).is_some() && io_path(a) == io_path(b);
                missing = match (gone, missing.take()) {
                    (Some(e), None) if at == 0 => Some(e),
                    (Some(e), Some(before)) if same(&e, &before) => Some(e),
                    _ => None,
                };
            }
            Ok(Step::Refused(reason)) => {
                why = reason;
                missing = None;
                break;
            }
            Err(e) => return Err(e),
        }
    }
    // A file missing at every attempt is no change of the parts: its error says which.
    if let Some(e) = missing {
        why = e.to_string();
    }
    // A refusal after an attempt backed up a damaged part says so.
    let copies: Vec<String> = backed_up
        .iter()
        .map(|(_, c)| c.display().to_string())
        .collect();
    let written = match copies.len() {
        0 => "nothing was written".to_string(),
        1 => format!(
            "nothing was written but {}, a copy of the damaged part",
            copies[0]
        ),
        _ => format!(
            "nothing was written but {}, copies of the damaged part",
            copies.join(", ")
        ),
    };
    Err(Error::Refused(format!(
        "{}: scrub skipped: {why}; {written}",
        store.display()
    )))
}

/// What one attempt of a scrub came to.
enum Step {
    Done(Outcome),
    /// The parts changed under the reads: try again (with the error of a file found missing,
    /// reported should it stay so).
    Again(Option<Error>),
    /// Refused, for this reason.
    Refused(String),
}

/// The file an I/O error is about.
fn io_path(e: &Error) -> Option<&Path> {
    match e {
        Error::Io { path, .. } => Some(path),
        _ => None,
    }
}

/// Whether `e` says a file being read is not there (any more).
fn gone(e: &Error) -> bool {
    matches!(e, Error::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

/// The value of a read, or, when its file is gone (the parts changed), an early return of
/// `$again` with the error.
macro_rules! read {
    ($e:expr, $again:path) => {
        match $e {
            Ok(v) => v,
            Err(e) if gone(&e) => return Ok($again(Some(e))),
            Err(e) => return Err(e),
        }
    };
}

/// The metadata of each of `parts`.
fn metas(parts: &[parts::Part]) -> Result<Vec<std::fs::Metadata>, Error> {
    parts
        .iter()
        .map(|p| std::fs::metadata(&p.path).map_err(|e| Error::io(&p.path, e)))
        .collect()
}

/// Why what `s` read is not compacted: the parts of a store of several that no writer appends to
/// (`multi`), or its only one.
fn refused(s: &Store, multi: bool) -> Option<String> {
    if let Some(version) = newer_version(s) {
        return Some(format!(
            "{} declare{} {version} (#_version_#), newer than this tsvz implements, which reads {} as version {SPEC_VERSION} only (§6.3)",
            if multi {
                "the parts before the active one"
            } else {
                "it"
            },
            if multi { "" } else { "s" },
            if multi { "them" } else { "it" },
        ));
    }
    if multi && s.incomplete() {
        return Some("the parts before the active one could not be read whole (§4.10)".into());
    }
    (multi && s.has_checksums()).then(|| {
        "the parts before the active one hold checksum segments (§15), which compacting them would break for the active part".into()
    })
}

/// One attempt of [`scrub`]; `last`: no other follows, so other writers of a one-part store wait from before the read on;
/// `backed_up` holds the copies of a damaged part the attempts made, each kept
/// (TSVZ.py keeps every one).
fn attempt(
    store: &Path,
    options: &Options,
    last: bool,
    backed_up: &mut Vec<(Stamp, PathBuf)>,
) -> Result<Step, Error> {
    let list = parts::list(store)?;
    if list.is_empty() {
        return Err(Error::Missing(store.to_path_buf()));
    }
    let multi = list.len() > 1;
    let prefix = if multi {
        &list[..list.len() - 1]
    } else {
        &list[..]
    };
    let (others, target) = prefix.split_at(prefix.len() - 1);
    let target = &target[0];
    let file;
    let held = if last && !multi {
        file = read!(open_to_rewrite(&target.path), Step::Again);
        lock_to_read(&file, &target.path)?
    } else {
        None
    };
    let before: Vec<Stamp> = read!(
        prefix
            .iter()
            .map(|p| stamp(&p.path))
            .collect::<Result<_, _>>(),
        Step::Again
    );
    between();
    // A loose file is planned in this read, and written in a second (`write_kept`).
    let plan =
        loose_delimiter(store, options)?.map(|d| Arc::new(Mutex::new(loose::ScrubPlan::new(d))));
    let s = read!(
        match (&plan, multi) {
            (Some(plan), _) => Store::open(store, planned(options, plan)),
            // As every reader reads them: from the last snapshot part on (§19.10.3). What the parts before
            // it hold besides is no row, and none is to be made of it.
            (None, true) => {
                let as_readers = Options {
                    every_part: false,
                    ..whole(options)
                };
                Store::open_prefix(store, as_readers, prefix.len())
            }
            (None, false) => {
                // (The checksum lines go: whether they match is asked while they are there.)
                let verifying = Options {
                    verify: true,
                    ..whole(options)
                };
                Store::open(store, verifying)
            }
        },
        Step::Again
    );
    if !read_parts(&s, prefix) {
        return Ok(Step::Again(None)); // the parts changed under the read
    }
    if let Some(why) = refused(&s, multi) {
        return Ok(Step::Refused(why));
    }
    let Some(took) = s.took().cloned() else {
        return Ok(Step::Again(None)); // the part was cut under the read
    };
    if let Some(w) = &options.warnings {
        for m in s.mismatches() {
            w(&Warning {
                part: m.part.clone(),
                offset: None,
                message: format!(
                    "line {}: #_checksum_{}_# mismatch: expected {}, computed {}; the rows are kept, the checksum lines are not",
                    m.line, m.algo, m.expected, m.computed
                ),
            });
        }
    }
    // What becomes of the parts that the snapshot replaces: what they say themselves (§19.5), but no more
    // than the active part does, whose marker is newer: one who sets `keep` keeps them from then on.
    let asked = match (multi, s.markers().rotate) {
        (false, _) | (_, "keep") => "keep",
        (true, theirs) => {
            let markers = Options {
                scope: Scope::Keys(Vec::new()),
                warnings: None,
                every_part: false,
                ..whole(options)
            };
            let now = read!(Store::open(store, markers), Step::Again)
                .markers()
                .rotate;
            match (theirs, now) {
                (_, "keep") => "keep",
                ("delete", "delete") => "delete",
                _ => "rename",
            }
        }
    };
    // An ordinal free between the parts before the active one and it: the snapshot goes
    // there as a new part, atomically (§19.2); else they are compacted into the last of
    // them, in place (§19.8).
    let active = &list[list.len() - 1];
    let slot = active
        .ordinal
        .as_deref()
        .and_then(|a| parts::snapshot_ordinal(target.ordinal.as_deref(), a));
    let name = |p: &Path| {
        p.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    };
    let why = match (multi, slot) {
        (true, Some(ordinal)) => {
            match snapshot_part(store, options, prefix, &ordinal, &s, &before, asked)? {
                Snapshotted::Done(outcome) => return Ok(Step::Done(outcome)),
                Snapshotted::Again(gone) => return Ok(Step::Again(gone)),
                Snapshotted::Refused(why) => return Ok(Step::Refused(why)),
                Snapshotted::InPlace(why) => why,
            }
        }
        _ => format!(
            "no ordinal is free between {} and the active part {}; sparse ordinals, such as UUIDv7 (§17.6), let a scrub write a new part instead",
            name(&target.path),
            name(&active.path)
        ),
    };
    // (one part alone keeps its list: its rows go nowhere else)
    if !others.is_empty() {
        use std::os::unix::fs::MetadataExt;
        let metas = read!(metas(prefix), Step::Again);
        let own = &metas[metas.len() - 1];
        if let Err(why) = read!(opening(0, own.gid(), prefix, &metas), Step::Again) {
            return Ok(Step::Refused(why));
        }
        if let Some((part, uid)) = unreadable_to(own.uid(), others, &metas) {
            return Ok(Step::Refused(kept_from(own.uid(), &part, uid)));
        }
    }
    // The parts left before the one compacted into, read whole: what it must undo.
    let earlier = if others.is_empty() {
        None
    } else {
        let earlier = read!(
            Store::open_prefix(store, whole(options), others.len()),
            Step::Again
        );
        if !read_parts(&earlier, others) {
            return Ok(Step::Again(None)); // the parts changed under the read
        }
        if let Some(why) = refused(&earlier, true) {
            return Ok(Step::Refused(why));
        }
        Some(earlier)
    };
    if let (true, Some(w)) = (multi, &options.warnings) {
        w(&Warning {
            part: target.path.clone(),
            offset: None,
            message: format!(
                "{why}: the parts before the active one are compacted into {} in place (§19.8), where readers that take no lock may see it rewritten",
                name(&target.path)
            ),
        });
    }
    // Of the part to be rewritten, where that one is damaged: an earlier one is never rewritten, and is
    // renamed at most (below), its damage in it.
    let mut copy = None;
    if s.lossy() == Some(&target.path) {
        copy = match backed_up.last() {
            Some((at, path)) if *at == took.stamp => Some(path.clone()),
            _ => {
                let made = backup(&target.path, &took, held.as_ref(), options);
                let Some(path) = read!(made, Step::Again) else {
                    return Ok(Step::Again(None)); // the part changed under the read
                };
                backed_up.push((took.stamp, path.clone()));
                Some(path)
            }
        };
    }
    // With no part before it (a one-part store, or part 0), there is nothing to skip: the
    // content is TSVZ.py's, unmarked. A loose file keeps its lines as they are (`loose`), its
    // unterminated last line too.
    let content = match (&earlier, plan) {
        (_, Some(plan)) => {
            let kept = plan.lock().expect("a planner never panics").finish();
            match read!(write_kept(store, options, kept, &took), Step::Again) {
                Some(content) => content,
                None => return Ok(Step::Again(None)), // the file changed between the reads
            }
        }
        (None, None) => snapshot(&s).into_bytes(),
        (Some(earlier), None) => match read!(
            live_after_any_prefix(store, options, others, earlier),
            Step::Again
        ) {
            Some(deleted) => marked(&s, restating_snapshot(&s, &deleted)).into_bytes(),
            None => return Ok(Step::Again(None)), // the parts changed under the read
        },
    };
    // A guard before a part of several is rewritten: its new content reads as the parts that it holds, alone, and behind the
    // ones that stay before it for now.
    let damaged_before = earlier.as_ref().is_some_and(|e| e.lossy().is_some());
    if multi {
        let alone = Store::holding(store, &content)?;
        let after = earlier.map(|earlier| earlier.with_part(&content, false));
        if !(same_reading(&alone, &s) && after.is_none_or(|after| same_reading(&after, &s))) {
            return Ok(Step::Refused(
                "the compacted content did not read back as the parts it replaces (please report this)".into(),
            ));
        }
    }
    if !unchanged(others, &before) {
        return Ok(Step::Again(None)); // another process changed a part being compacted
    }
    between();
    // The rows go now that the content holds them: what follows takes room for an encoder on each core
    // and for the old bytes.
    let (markers, stopped, format) = (s.markers().clone(), s.stopped().is_some(), s.format());
    let recovered = damaged_before || s.lossy().is_some();
    drop(s);
    let new = stored(
        &target.path,
        content,
        format,
        target.codec,
        markers.member_size,
    )?;
    let how = How {
        held,
        keep: true,
        yields: true,
        rows_of: if multi { prefix } else { &[] },
        read: &before,
        ..How::default()
    };
    // (missing before a byte was written)
    let written = read!(rewrite(&target.path, new, &took, how), Step::Again);
    let Some(written) = written else {
        return Ok(Step::Again(None)); // another writer committed after the read
    };
    if multi {
        // A part whose damage was recovered is never deleted: rename instead (§19.5).
        let action = match asked {
            "delete" if recovered => "rename",
            action => action,
        };
        rotate(store, others, action, options)?;
    }
    Ok(Step::Done(if stopped {
        Outcome::Partial { backup: copy }
    } else if written {
        Outcome::Written
    } else {
        Outcome::Unchanged
    }))
}

/// Write the snapshot of `prefix` (as `s`, a read as readers make it, gave it) as the new part `ordinal`,
/// between it and the active part (§19.2.3), then apply `#_rotate_#` to `prefix` (§19.5), newest first. No
/// part is rewritten, and the new one appears whole under its name or not at all, so readers,
/// who take no lock, see the parts before or after the snapshot. Its content is the plain
/// snapshot when every part of `prefix` stays (`keep`); the restating one when a rotation cut
/// short may leave only the first of them, and where the parts before a snapshot part read otherwise than
/// that one says (one was removed, or is damaged, since it was written): a reader that replays every
/// part would have the keys back that were deleted in it.
fn snapshot_part(
    store: &Path,
    options: &Options,
    prefix: &[parts::Part],
    ordinal: &str,
    s: &Store,
    before: &[Stamp],
    asked: &str,
) -> Result<Snapshotted, Error> {
    let (last, others) = prefix.split_last().expect("a part to snapshot");
    let encoded = |content: String| match last.codec {
        Some(c) if !content.is_empty() => {
            codec::encode_members(c, content.as_bytes(), s.markers().member_size as usize)
                .map_err(|e| Error::io(&last.path, e))
        }
        _ => Ok(content.into_bytes()),
    };
    // A part is added only when it gains something: when the last part already reads alone
    // as the whole prefix and is no larger, there is nothing to compact (a scrub run again,
    // by cron say, would add a full copy each time), only a rotation cut short to finish.
    // One that other parts precede must also carry #_snapshot_# (a part a 0.1.3 scrub wrote does
    // not), or readers would go on replaying them: such a part gets a marked copy, once.
    let there_already = |bytes: &[u8]| {
        std::fs::metadata(&last.path).is_ok_and(|m| m.len() <= bytes.len() as u64)
            // (one part: by its own name, part 0 is the whole store)
            && Store::open_prefix(&last.path, all_rows(), 1)
                .is_ok_and(|a| (others.is_empty() || a.marked()) && same_reading(&a, s))
    };
    let keep = asked == "keep";
    let mut bytes = Vec::new();
    if keep {
        bytes = encoded(marked(s, snapshot(s)))?;
        if there_already(&bytes) {
            return Ok(Snapshotted::Done(Outcome::Unchanged));
        }
    }
    let every = if s.skipped_parts() {
        let every = read!(
            Store::open_prefix(store, whole(options), prefix.len()),
            Snapshotted::Again
        );
        if !read_parts(&every, prefix) {
            return Ok(Snapshotted::Again(None)); // the parts changed under the read
        }
        if let Some(why) = refused(&every, true) {
            return Ok(Snapshotted::Refused(why));
        }
        Some(every)
    } else {
        None
    };
    let all = every.as_ref().unwrap_or(s);
    let action = match asked {
        "delete" if all.lossy().is_some() => "rename", // a part whose damage was recovered is kept
        action => action,
    };
    if !keep || every.as_ref().is_some_and(|all| !same_reading(all, s)) {
        let Some(deleted) = read!(
            live_after_any_prefix(store, options, prefix, all),
            Snapshotted::Again
        ) else {
            return Ok(Snapshotted::Again(None));
        };
        bytes = encoded(marked(s, restating_snapshot(s, &deleted)))?;
        if !keep && there_already(&bytes) {
            if others.is_empty() {
                return Ok(Snapshotted::Done(Outcome::Unchanged));
            }
            rotate(store, others, action, options)?;
            return Ok(Snapshotted::Done(Outcome::Written));
        }
    }
    let suffix = parts::codec_suffix(&last.path);
    let target = parts::numbered_path(store, ordinal, suffix.as_deref())?;
    let tmp = snapshot_temp(store, &target, suffix.as_deref());
    let metas = read!(metas(prefix), Snapshotted::Again);
    // Its owner is judged while it is empty, and who else may read it: one who could not read every part gets no row.
    let like = File::open(&last.path).map_err(|e| Error::io(&last.path, e));
    let (file, own) = new_snapshot(&tmp, &read!(like, Snapshotted::Again))?;
    #[cfg(test)]
    owners_checked(&tmp);
    let filled = (|| {
        use std::os::unix::fs::MetadataExt;
        let Ok(opening) = opening(0o666, own.gid(), prefix, &metas)? else {
            // (The last of the parts has a list and a group already: where they all have the same, their rows go
            // there, and else it is refused there. A user whom the list lets write need not be in that group.)
            let why = "a new part cannot be given the access control list and group of the parts";
            return Ok(Some(Snapshotted::InPlace(why.into())));
        };
        if let Some((part, uid)) = unreadable_to(own.uid(), prefix, &metas) {
            let why = kept_from(own.uid(), &part, uid);
            return Ok(Some(Snapshotted::Refused(why)));
        }
        if !unchanged(prefix, before) {
            return Ok(Some(Snapshotted::Again(None))); // (by name another file can be there by now than the one that was read)
        }
        fill_snapshot(file, &tmp, &bytes, &opening).map(|()| None)
    })();
    if !matches!(filled, Ok(None)) {
        let _ = std::fs::remove_file(&tmp);
    }
    if let Some(instead) = read!(filled, Snapshotted::Again) {
        return Ok(instead);
    }
    // A guard before it is in the store: alone, and after every part before it, it reads as
    // those parts did.
    let same = (|| {
        let all = match every {
            Some(every) => every,
            None => Store::open_prefix(store, whole(options), prefix.len())?,
        };
        if !read_parts(&all, prefix) || !unchanged(prefix, before) {
            return Ok(None); // the parts changed under the read
        }
        Ok(Some(reads_as(&tmp, s)? && reads_as_after(all, &tmp, s)?))
    })();
    if !matches!(same, Ok(Some(true))) {
        let _ = std::fs::remove_file(&tmp);
    }
    match read!(same, Snapshotted::Again) {
        None => return Ok(Snapshotted::Again(None)),
        Some(false) => {
            return Ok(Snapshotted::Refused(
                "the snapshot did not read back as the parts it replaces (please report this)"
                    .into(),
            ));
        }
        Some(true) => {}
    }
    // A link never replaces a file: a name taken meanwhile (another scrub) means try again;
    // a file system without links (FAT, some network and FUSE mounts) means in place.
    let linked = hard_link(&tmp, &target);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(Snapshotted::Again(None)),
        // The temporary file was removed meanwhile: write it again.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Snapshotted::Again(Some(Error::io(&tmp, e))));
        }
        Err(e) => {
            return Ok(Snapshotted::InPlace(format!(
                "a new part cannot be linked in here ({e})"
            )));
        }
    }
    sync_dir(&target);
    rotate(store, prefix, action, options)?;
    Ok(Snapshotted::Done(Outcome::Written))
}

/// What `snapshot_part` did: the scrub is done; the parts changed under the reads, so try
/// again; it is refused; or the parts are to be compacted in place instead, for the reason
/// given.
enum Snapshotted {
    Done(Outcome),
    Again(Option<Error>),
    Refused(String),
    InPlace(String),
}

/// Where a snapshot part is written before it is linked under its name: a store of its own,
/// `<stem>.snapshot-<time>-<pid>-<n>.<ext>[.<codec>]` (`n` counts this process's snapshots),
/// beside the parts but none of them.
fn snapshot_temp(store: &Path, target: &Path, suffix: Option<&str>) -> PathBuf {
    static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (stem, ext) = stem_and_ext(store);
    let mut temp = format!(
        "{stem}.snapshot-{}-{}-{n}.{ext}",
        local_timestamp(),
        std::process::id()
    );
    if let Some(s) = suffix {
        temp.push('.');
        temp.push_str(s);
    }
    target.with_file_name(temp)
}

/// `mode` narrowed for a file of group `gid` that holds the rows of parts with `metas`: every
/// bit but its owner's read and write (they let the owner rewrite it, and scrub again, even
/// when old parts were made read-only) is no more than in every part. Where a part is of another
/// group, the group bits go, and the others, among whom that group's members then count, get no
/// more than it had. Group and others can neither read nor write the rows more than in every part
/// they come from.
fn closed_mode(mode: u32, metas: &[std::fs::Metadata], gid: u32) -> u32 {
    use std::os::unix::fs::MetadataExt;
    let mut shared = metas.iter().fold(mode & 0o7177, |m, meta| m & meta.mode());
    for part in metas.iter().filter(|m| m.gid() != gid) {
        shared &= !0o070 & (part.mode() >> 3 | !0o007);
    }
    (mode & 0o600) | shared
}

/// Whom a file that holds the rows of several parts lets read and write it, beside its owner: nobody whom one of them does not.
enum Opening {
    /// No part has an access control list: this mode, no more open than any of theirs ([`closed_mode`]).
    Mode(u32),
    /// Every part has this access control list, and the file's group: it says the same of the file.
    List(Vec<u8>),
}

/// The [`Opening`] of a file of `mode` and group `gid` that holds the rows of `parts`, with `metas`, or why nothing says who may
/// read them all: the parts do not all have one access control list and this group, or some have none, or the owner or group of one may have no
/// number here ([`nameless`]). (A new part
/// cannot have their group where this user is not in it: [`snapshot_part`].)
fn opening(
    mode: u32,
    gid: u32,
    parts: &[parts::Part],
    metas: &[std::fs::Metadata],
) -> Result<Result<Opening, String>, Error> {
    use std::os::unix::fs::MetadataExt;
    if let Some(i) = metas.iter().position(nameless) {
        return Ok(Err(format!(
            "the owner or the group of {} may be one that has no number in this user namespace, so that nothing says who may read the rows; scrub outside the namespace, or take from the group what all others may not do (chmod g=o), first",
            parts[i].path.display()
        )));
    }
    let list = |p: &parts::Part| access_list(&p.path).map_err(|e| Error::io(&p.path, e));
    let mut lists: Vec<_> = parts.iter().map(list).collect::<Result<_, _>>()?;
    if lists.iter().all(Option::is_none) {
        return Ok(Ok(Opening::Mode(closed_mode(mode, metas, gid))));
    }
    if let Some(i) = lists
        .iter()
        .position(|list| list.as_ref().is_some_and(|list| names_nobody(list)))
    {
        return Ok(Err(format!(
            "the access control list of {} names a user or group that has no number in this user namespace (getfacl), so that nothing says who may read the rows and no part can be given that list; scrub outside the namespace, or take the lists away (setfacl -b), first",
            parts[i].path.display()
        )));
    }
    let last = parts.len() - 1;
    let other = (0..=last).find(|&i| lists[i] != lists[last] || metas[i].gid() != gid);
    Ok(match (other, lists.swap_remove(last)) {
        (None, Some(list)) => Ok(Opening::List(list)),
        (other, _) => Err(format!(
            "{} and {} do not have the same access control list and group (getfacl), so that nothing says who may read their rows together; give all parts one list, or none (setfacl -b), and one group, first",
            parts[other.unwrap_or(0)].path.display(),
            parts[last].path.display()
        )),
    })
}

/// Whether nothing says who may read the file with `meta`: it lets its group do something else than all others, and its owner or its group may be one
/// without a number here ([`numberless`]).
fn nameless(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (meta.mode() >> 3 ^ meta.mode()) & 0o7 != 0
        && (numberless(meta.uid(), "u") || numberless(meta.gid(), "g"))
}

/// Whether the owner (`kind` `u`) or the group (`g`) of a file that reads as `id` may be one without a number in the user namespace of this process: each of
/// those reads as one and the same number, 65534 unless somebody has set another. (So it is taken to be where /proc/sys is not shown, as to a service with
/// `ProcSubset=pid`.)
pub(crate) fn numberless(id: u32, kind: &str) -> bool {
    let read = |path: String, or: &str| std::fs::read_to_string(path).unwrap_or(or.into());
    cfg!(target_os = "linux")
        && read(format!("/proc/sys/kernel/overflow{kind}id"), "65534").trim() == id.to_string()
        && !all_numbered(&read(format!("/proc/self/{kind}id_map"), ""))
}

/// Whether every user (or group) has a number in the user namespace that `map` describes (`/proc/self/uid_map`: each line ends with how many numbers it
/// gives), as outside of any.
fn all_numbered(map: &str) -> bool {
    let counts = map
        .lines()
        .filter_map(|line| line.split_whitespace().last()?.parse::<u64>().ok());
    counts.sum::<u64>() >= u32::MAX.into()
}

/// Whether the access control list `list` names a user or group that has no number in the user namespace of this process:
/// it reads as the highest one there, whoever it is. (Behind the version, each entry is a kind, 2 for a user and 8 for a
/// group, what they may do, and the number.)
fn names_nobody(list: &[u8]) -> bool {
    let mut entries = list.get(4..).unwrap_or_default().chunks_exact(8);
    entries.any(|e| matches!(e[..2], [2 | 8, 0]) && e[4..] == [0xff; 4])
}

/// The access control list of the file at `path`, as the system keeps it; None where it has none, or its file system
/// keeps none. (By its path: to open a part and close it would let go of a classic lock on it.)
#[cfg(target_os = "linux")]
fn access_list(path: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut list = vec![0u8; 1 << 16]; // (no attribute is longer)
    // SAFETY: getxattr reads the two names and writes at most the length given into `list`.
    let n = unsafe {
        let name = ACCESS_LIST.as_ptr();
        libc::getxattr(path.as_ptr(), name, list.as_mut_ptr().cast(), list.len())
    };
    if let Ok(n) = usize::try_from(n) {
        list.truncate(n);
        return Ok(Some(list));
    }
    no_list(io::Error::last_os_error()).map(|()| None)
}

/// Give `file` the access control list `list`, which sets its mode too, or take away the one it has.
#[cfg(target_os = "linux")]
fn set_access_list(file: &File, list: Option<&[u8]>) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let (fd, name) = (file.as_raw_fd(), ACCESS_LIST.as_ptr());
    // SAFETY: both only read the name, and fsetxattr the list, of the length given; `file` keeps `fd` open.
    let done = unsafe {
        match list {
            Some(list) => libc::fsetxattr(fd, name, list.as_ptr().cast(), list.len(), 0),
            None => libc::fremovexattr(fd, name),
        }
    };
    match (done, io::Error::last_os_error()) {
        (0, _) => Ok(()),
        (_, e) if list.is_none() => no_list(e),
        (_, e) => Err(e),
    }
}

#[cfg(target_os = "linux")]
const ACCESS_LIST: &std::ffi::CStr = c"system.posix_acl_access";

/// `e`, unless it says that there is no such list.
#[cfg(target_os = "linux")]
fn no_list(e: io::Error) -> io::Result<()> {
    match e.raw_os_error() {
        Some(libc::ENODATA | libc::ENOTSUP) => Ok(()),
        _ => Err(e),
    }
}

/// None: the lists of other systems are not looked at.
#[cfg(not(target_os = "linux"))]
fn access_list(_path: &Path) -> io::Result<Option<Vec<u8>>> {
    Ok(None)
}

#[cfg(not(target_os = "linux"))]
fn set_access_list(_file: &File, _list: Option<&[u8]>) -> io::Result<()> {
    Ok(())
}

/// Make the new, empty file `path` (0600), owned like the part `like` when this process
/// may give it away: the file and its metadata. A file it made is removed if it fails after.
fn new_snapshot(path: &Path, like: &File) -> Result<(File, std::fs::Metadata), Error> {
    let io = |e: io::Error| Error::io(path, e);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io)?;
    match_owner(&file, like);
    match file.metadata() {
        Ok(meta) => Ok((file, meta)),
        Err(e) => {
            drop(file);
            let _ = std::fs::remove_file(path);
            Err(io(e))
        }
    }
}

/// Write `bytes` to the new snapshot `file` (at `path`, 0600), have it let those read and write it whom `opening` says, and
/// its owner, and sync it.
fn fill_snapshot(
    mut file: File,
    path: &Path,
    bytes: &[u8],
    opening: &Opening,
) -> Result<(), Error> {
    let io = |e: io::Error| Error::io(path, e);
    file.write_all(bytes).map_err(io)?;
    let mode = match opening {
        Opening::List(list) => {
            set_access_list(&file, Some(list)).map_err(io)?;
            file.metadata().map_err(io)?.permissions().mode() & 0o7777 | 0o600
        }
        Opening::Mode(mode) => {
            // (the folder's list for new files; its file is its owner's alone all the while)
            if access_list(path).map_err(io)?.is_some() {
                set_access_list(&file, None).map_err(io)?;
            }
            *mode
        }
    };
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(io)?;
    sync(&file, File::sync_all).map_err(io)
}

/// A store path's name without its codec suffix, split at its variant extension: `s.tsvz.gz`
/// → (`s`, `tsvz`).
fn stem_and_ext(store: &Path) -> (String, String) {
    let name = store
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = crate::name::split_codec(&name).0;
    let (stem, ext) = base.rsplit_once('.').unwrap_or((base, "tsvz"));
    (stem.to_string(), ext.to_string())
}

/// Whether the snapshot written to `path` reads as the store it compacts: the same rows (padding aside, §3.6)
/// and the same final markers (§19.4).
fn reads_as(path: &Path, s: &Store) -> Result<bool, Error> {
    Ok(same_reading(&Store::open(path, all_rows())?, s))
}

/// A read of every row, for a check of what a part reads as alone.
fn all_rows() -> Options {
    Options {
        scope: Scope::All,
        ..Options::default()
    }
}

/// Whether it, read after the parts that `earlier` read, reads as the store it
/// compacts: what a reader of the store sees while those parts stay (§19.5).
fn reads_as_after(earlier: Store, path: &Path, s: &Store) -> Result<bool, Error> {
    Ok(same_reading(&earlier.read_after(path)?, s))
}

fn same_reading(r: &Store, s: &Store) -> bool {
    !r.incomplete() && same_markers(r.markers(), s.markers()) && trimmed_rows(r) == trimmed_rows(s)
}

/// Markers equal but for empty trailing defaults, which read as no default at all (§14, and
/// §3.6 lets a reader pad): a snapshot leaves a #_defaults_# of empty values out, as TSVZ.py does.
fn same_markers(a: &Markers, b: &Markers) -> bool {
    let trim = |m: &Markers| {
        let mut m = m.clone();
        let kept = m
            .defaults
            .iter()
            .rposition(|d| !d.is_empty())
            .map_or(0, |i| i + 1);
        m.defaults = std::sync::Arc::new(m.defaults[..kept].to_vec());
        m
    };
    trim(a) == trim(b)
}

/// The keys live after any first ones of `others` (all of them read as `earlier`), in order:
/// what a rotation cut short leaves before the compacted part, read from the start (rotate
/// removes the newest first). None when the parts changed under the reads.
fn live_after_any_prefix(
    store: &Path,
    options: &Options,
    others: &[parts::Part],
    earlier: &Store,
) -> Result<Option<Vec<String>>, Error> {
    let mut seen = std::collections::HashSet::new();
    let mut keys = Vec::new();
    let mut add = |s: &Store| {
        for (k, _) in s.iter() {
            if seen.insert(k.to_string()) {
                keys.push(k.to_string());
            }
        }
    };
    let keys_only = Options {
        scope: Scope::KeysOnly,
        ..whole(options)
    };
    // One read, extended a part at a time: the keys live at each part boundary.
    if others.len() > 1 {
        let mut first = Store::open_prefix(store, keys_only, 1)?;
        if first.parts().first().map(|p| &p.path) != Some(&others[0].path) {
            return Ok(None);
        }
        add(&first);
        for part in &others[1..others.len() - 1] {
            first = first.read_after(&part.path)?;
            add(&first);
        }
    }
    add(earlier);
    Ok(Some(keys))
}

/// Whether `s` read exactly `parts`: else the parts changed under the read.
fn read_parts(s: &Store, parts: &[parts::Part]) -> bool {
    s.parts()
        .iter()
        .map(|p| &p.path)
        .eq(parts.iter().map(|p| &p.path))
}

/// Whether each of `parts` still has its stamp in `before` (as many as `parts`, or more).
fn unchanged(parts: &[parts::Part], before: &[Stamp]) -> bool {
    parts
        .iter()
        .zip(before)
        .all(|(p, b)| stamp(&p.path).is_ok_and(|now| now == *b))
}

/// Whether two paths name the same file.
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Whether user `uid`, a member of `groups`, may read a file with `meta`, by its mode: its
/// owner (who can always change the mode) and root may; a member of its group by the group
/// bits; anyone else by the others bits.
fn may_read(uid: u32, groups: &[u32], meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    if uid == 0 || uid == meta.uid() {
        return true;
    }
    let bit = if groups.contains(&meta.gid()) {
        0o040
    } else {
        0o004
    };
    meta.mode() & bit != 0
}

/// The groups of user `uid`, its primary one first; None for a user the system does not know.
/// Its entry is read into `room` bytes first, more when it does not fit.
fn groups_of(uid: u32, room: usize) -> Option<Vec<u32>> {
    // SAFETY: an all-zero passwd is valid; getpwuid_r fills it with pointers into `buf`.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; room.max(1)];
    loop {
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the sizes given.
        let r = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
        if r == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0); // the entry does not fit: room for it
            continue;
        }
        if r != 0 || found.is_null() {
            return None;
        }
        break;
    }
    let mut groups = vec![pw.pw_gid];
    let mut room: libc::c_int = 64;
    while room <= 1 << 16 {
        let mut n = room;
        #[cfg(target_vendor = "apple")]
        let (got, list) = {
            let mut list = vec![0 as libc::c_int; room as usize];
            // SAFETY: `list` has room for `n` entries; pw_name points into `buf`.
            let got = unsafe {
                libc::getgrouplist(
                    pw.pw_name,
                    pw.pw_gid as libc::c_int,
                    list.as_mut_ptr(),
                    &mut n,
                )
            };
            (
                got,
                list.into_iter().map(|g| g as u32).collect::<Vec<u32>>(),
            )
        };
        #[cfg(not(target_vendor = "apple"))]
        let (got, list) = {
            let mut list = vec![0 as libc::gid_t; room as usize];
            // SAFETY: as above.
            let got =
                unsafe { libc::getgrouplist(pw.pw_name, pw.pw_gid, list.as_mut_ptr(), &mut n) };
            (got, list)
        };
        if got >= 0 {
            let n = usize::try_from(n).unwrap_or(0).min(list.len());
            groups.extend_from_slice(&list[..n]);
            break;
        }
        room = room.saturating_mul(2).max(n.saturating_add(1)); // too small: n may say how many
    }
    Some(groups)
}

/// The first of `parts` (with `metas`) that user `owner` could not read, by its mode, and that
/// part's owner: rows a scrub must not compact into a part of `owner`'s, who would then read
/// them. None when `owner` is the user scrubbing, who has just read them all.
fn unreadable_to(
    owner: u32,
    parts: &[parts::Part],
    metas: &[std::fs::Metadata],
) -> Option<(PathBuf, u32)> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid only reads the process's user id.
    if owner == unsafe { libc::geteuid() } {
        return None;
    }
    let mut groups = None;
    parts.iter().zip(metas).find_map(|(p, meta)| {
        let groups = groups.get_or_insert_with(|| groups_of(owner, 1 << 14).unwrap_or_default());
        (!may_read(owner, groups, meta)).then(|| (p.path.clone(), meta.uid()))
    })
}

/// Why rows of `part` (owned by `uid`) stay out of a part of `owner`'s.
fn kept_from(owner: u32, part: &Path, uid: u32) -> String {
    format!(
        "the rows of {} (uid {uid}) would go into a part of uid {owner}, who cannot read them now; give the parts one owner, or let uid {owner} read them, first",
        part.display()
    )
}

/// The size of each snapshot file as its owner was judged: for tests.
#[cfg(test)]
static OWNERS_CHECKED: std::sync::Mutex<Vec<(PathBuf, u64)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    /// What another process does while this thread's scrub writes a new part, once its owner is judged: for tests.
    static JUDGED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn owners_checked(tmp: &Path) {
    let len = std::fs::metadata(tmp).map_or(u64::MAX, |m| m.len());
    OWNERS_CHECKED
        .lock()
        .unwrap()
        .push((tmp.to_path_buf(), len));
    if let Some(act) = JUDGED.take() {
        act();
    }
}

/// Make `file`, a part, no more open than any of `rows_of`, whose rows it is about to hold and one of which it is
/// ([`opening`]), except that its owner keeps reading and writing it. Its mode before, where that changed. None, with nothing done, where another of them is not
/// what it was as it was `read`.
fn narrow(
    file: &File,
    path: &Path,
    rows_of: &[parts::Part],
    read: &[Stamp],
) -> Result<Option<Option<u32>>, Error> {
    use std::os::unix::fs::MetadataExt;
    if rows_of.len() < 2 {
        return Ok(Some(None));
    }
    let io = |e: io::Error| Error::io(path, e);
    let own = file.metadata().map_err(io)?;
    let old = own.mode() & 0o7777;
    let opening = opening(old, own.gid(), rows_of, &metas(rows_of)?)?;
    if !unchanged(&rows_of[..rows_of.len() - 1], read) {
        return Ok(None);
    }
    let mode = match opening {
        Ok(Opening::Mode(mode)) if mode != old => mode,
        Ok(_) => return Ok(Some(None)), // (one of them, it has the list that they all have)
        Err(why) => {
            // (they were alike as the scrub began)
            return Err(Error::Refused(format!(
                "{}: scrub skipped: {why}; nothing was written",
                path.display()
            )));
        }
    };
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(io)?;
    Ok(Some(Some(old)))
}

fn sync_dir(path: &Path) {
    if let Ok(d) = File::open(parts::dir_of(path)) {
        let _ = d.sync_all();
    }
}

/// Live rows with the empty cells a reader pads them with removed (§3.6): what compacted content
/// must reproduce, however the reader pads it.
fn trimmed_rows(s: &Store) -> Vec<(String, Vec<String>)> {
    s.iter()
        .map(|(k, r)| {
            let mut cells = r.to_vec();
            while cells.last().is_some_and(String::is_empty) {
                cells.pop();
            }
            (k.to_string(), cells)
        })
        .collect()
}

/// Apply `#_rotate_#` to parts whose rows another part now holds (§19.5): `rename` gives each
/// the `.rotated` component, never replacing a file; `delete` removes them; `keep` leaves them, as
/// `rename` leaves one whose new name another file has, and those before it, with a warning (§19.5 allows both).
/// The part 0 that has another name than the store's (§20.1.3) is renamed at most: it can be a copy that somebody keeps
/// (`gzip -k s.tsvz`).
fn rotate(
    store: &Path,
    parts: &[parts::Part],
    action: &str,
    options: &Options,
) -> Result<(), Error> {
    // Newest first: cut short, it leaves the oldest parts, read from the start as written. A
    // part already gone was rotated by another scrub.
    let not_found = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    for part in parts.iter().rev() {
        let action = match action {
            "delete" if part.ordinal.is_none() && part.path != store => "rename",
            action => action,
        };
        let done = match action {
            "rename" => {
                let rotated = parts::rotated_path(&part.path, part.ordinal.is_none());
                match rename_new(&part.path, &rotated) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        if let Some(w) = &options.warnings {
                            w(&Warning {
                                part: part.path.clone(),
                                offset: None,
                                message: format!(
                                    "not renamed (#_rotate_# rename): {} is another file; the parts up to this one stay as they are",
                                    rotated.display()
                                ),
                            });
                        }
                        break;
                    }
                    done => done,
                }
            }
            "delete" => std::fs::remove_file(&part.path),
            _ => return Ok(()),
        };
        match done {
            Err(e) if !not_found(&e) => return Err(Error::io(&part.path, e)),
            _ => {}
        }
    }
    if let Some(first) = parts.first() {
        sync_dir(&first.path);
    }
    Ok(())
}

/// Rename `from` to `to`, never over another file: by a link and an unlink, whose first half finds the
/// name taken; where there are no hard links (FAT, some network and FUSE mounts), by a rename once the
/// name was looked for. (Between the two only another scrub makes it, by renaming `from` itself.)
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match hard_link(from, to) {
        Ok(()) => {}
        // A rotation cut short between the link and the unlink: finish it.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && same_file(from, to) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
            ) =>
        {
            return Err(e);
        }
        Err(_) => {
            return match std::fs::symlink_metadata(to) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::rename(from, to),
                Err(e) => Err(e),
                Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
            };
        }
    }
    std::fs::remove_file(from)
}

/// Give the file `from` the name `to` too, unless a file has it; an error where there are no hard links.
fn hard_link(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if NO_LINKS.with(|no| no.get()) {
        return Err(io::Error::from_raw_os_error(libc::EPERM)); // as FAT answers
    }
    std::fs::hard_link(from, to)
}

#[cfg(test)]
thread_local! {
    /// This thread finds no hard links, as on FAT.
    static NO_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make the store empty (§20.2 `clear`): rewrite a one-part store keeping its header comment and
/// markers (§19.8), and what other programs append meanwhile, as [`scrub`] does (a loose file is read
/// again there, under its lock); append a tombstone for every live key of a multi-part store (§18.8) that no other program
/// has written since it was read;
/// create a missing store (§20.2.2).
pub fn clear(store: &Path, options: &Options) -> Result<Outcome, Error> {
    refuse_a_part("clear", store)?;
    let options = &once(options);
    for at in 0..ATTEMPTS {
        let list = parts::list(store)?;
        if list.is_empty() {
            Writer::open(store)?
                .warnings(options.warnings.clone())
                .delimiter(options.delimiter)
                .append(&[])?;
            return Ok(Outcome::Written); // (a loose file with its empty line 1, as TSVZ.py's)
        }
        let plan = loose_delimiter(store, options)?
            .map(|d| Arc::new(Mutex::new(loose::ClearPlan::new(d))));
        let file;
        let last = at + 1 == ATTEMPTS;
        let held = if list.len() == 1 && (last || at > 0 && plan.is_some()) {
            file = open_to_rewrite(&list[0].path)?;
            lock_to_read(&file, &list[0].path)?
        } else {
            None
        };
        between();
        let s = match &plan {
            Some(plan) => Store::open(store, planned(options, plan))?,
            None => Store::open(store, whole(options))?,
        };
        if s.incomplete() {
            let why = if s.stopped().is_some() {
                "the read stopped at damaged data (§4.10)"
            } else {
                "the store could not be read whole (a part kept changing while it was read)"
            };
            return Err(Error::Refused(format!(
                "{}: clear skipped: {why}; nothing was written",
                store.display()
            )));
        }
        between();
        if s.parts().len() > 1 {
            drop(held); // (a part came since: the one held can be the one appended to)
            let (Some(took), Some(active)) = (s.took(), s.parts().last()) else {
                continue;
            };
            let mut gone = None;
            // Synced as a one-part clear is (rewritten and synced): a clear that answers is
            // durable, whatever #_write_ack_# says (§19.8, §21.9.2).
            let cleared = Writer::open(store)?
                .warnings(options.warnings.clone())
                .append_decided(&mut |lock| {
                    let now = held_now(&active.path, lock.file(), took, false)?;
                    // No key goes that another program has written since the read.
                    gone = now.map(|now| {
                        let since = s.since(&now.appended);
                        let old = s.iter().map(|(key, _)| key);
                        let old = old.filter(|key| since.get(key).is_none());
                        crate::write::tombstones(old, since.markers().strip, s.format().delimiter)
                    });
                    let Some(gone) = gone.as_ref().filter(|gone| !gone.is_empty()) else {
                        return Ok(None);
                    };
                    Ok(Some(crate::write::Batch {
                        payload: crate::write::encode(gone, s.format())?.into_bytes().into(),
                        member_size: s.markers().member_size,
                        fsync: true,
                    }))
                })?;
            match (cleared, gone) {
                (Some(_), _) => return Ok(Outcome::Written),
                (None, Some(_)) => return Ok(Outcome::Unchanged),
                (None, None) => continue,
            }
        }
        let Some(took) = s.took() else { continue };
        if let Some(version) = newer_version(&s) {
            return Err(Error::Refused(format!(
                "{}: clear skipped: it declares {version} (#_version_#), newer than this tsvz implements, whose markers it cannot keep (§19.8); nothing was written",
                store.display()
            )));
        }
        let content = match &plan {
            Some(plan) => plan.lock().expect("a planner never panics").finish(),
            None => {
                let mut content = String::new();
                if let Some(h) = s.header() {
                    content.push_str(h);
                    content.push('\n');
                }
                preamble(&mut content, &s, false, false);
                content.into_bytes()
            }
        };
        let part = &s.parts()[0];
        let size = s.markers().member_size;
        let new = stored(&part.path, content, s.format(), part.codec, size)?;
        let how = How {
            held,
            keep: plan.is_none(), // (a loose file loses its column count here: a key alone, a deletion, would be a row)
            ..How::default()
        };
        match rewrite(&part.path, new, took, how)? {
            None => continue,
            Some(true) => return Ok(Outcome::Written),
            Some(false) => return Ok(Outcome::Unchanged),
        }
    }
    Err(Error::Refused(format!(
        "{}: clear skipped: the store kept changing while it was being cleared; nothing was written",
        store.display()
    )))
}

#[cfg(test)]
thread_local! {
    /// What another process does while a scrub, a clear or a loose delete in this thread works, for a
    /// test: one is run at each step of an attempt ([`between`]), in turn.
    pub(crate) static BETWEEN: std::cell::RefCell<std::collections::VecDeque<Box<dyn FnOnce()>>> =
        Default::default();
}

/// A step of an attempt (of a scrub and a clear: before the read, after it; of a loose delete's rewrite:
/// before it is written): where a test lets another process act ([`BETWEEN`]).
fn between() {
    #[cfg(test)]
    {
        let next = BETWEEN.with(|b| b.borrow_mut().pop_front());
        if let Some(act) = next {
            act();
        }
    }
}

/// What a loose delete did.
#[cfg(feature = "cli")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LooseDelete {
    /// Tombstones appended (this many): each key asked, as a reader names it.
    Appended(usize),
    /// The file rewritten without the lines of the keys asked.
    Rewrote,
    /// Nothing written.
    Nothing,
}

/// Delete `keys`, as a reader names them ([`loose::name`]), from a loose file (§20.2 `delete`), as the
/// file's column count says: more than one column, a key alone is a deletion, appended for each key
/// asked, live or not; one column, where a key alone is a row and no line can delete, a rewrite
/// without the lines of the keys ([`take_out`]); no keyed line yet, nothing, since a key alone would
/// set one column and be a row. The count is taken from the file's first keyed line under the lock that
/// the append holds ([`crate::store::first_count`]), so that no other writer clears or rewrites the file
/// in between. A missing file is created (§20.2.2).
#[cfg(feature = "cli")]
pub(crate) fn delete_loose(
    store: &Path,
    options: &Options,
    keys: &[String],
) -> Result<LooseDelete, Error> {
    let d = loose_delimiter(store, options)?.expect("a loose file");
    let codec = parts::unnumbered(store)?.codec;
    let mut writer = Writer::open(store)?
        .warnings(options.warnings.clone())
        .delimiter(options.delimiter);
    if keys.is_empty() && !parts::list(store)?.is_empty() {
        return Ok(LooseDelete::Nothing);
    }
    let tombstones: Vec<crate::write::Record> = keys
        .iter()
        .map(|key| crate::write::Record::Tombstone { key: key.clone() })
        .collect();
    let payload = crate::write::encode(&tombstones, writer.format())?;
    for _ in 0..ATTEMPTS {
        let mut cells = None;
        let done = writer.append_decided(&mut |lock| {
            let io = |e: io::Error| Error::io(store, e);
            let size = lock.file().metadata().map_err(io)?.len();
            cells = crate::store::first_count(lock.file(), size, codec, d, false).map_err(io)?;
            Ok(cells.filter(|&n| n > 1).map(|_| crate::write::Batch {
                payload: payload.as_bytes().into(),
                member_size: DEFAULT_MEMBER_SIZE,
                fsync: false,
            }))
        });
        match (done, cells) {
            (Err(Error::Missing(_)), _) => {
                writer.append(&[])?;
                return Ok(LooseDelete::Nothing);
            }
            (Ok(Some(_)), _) => return Ok(LooseDelete::Appended(tombstones.len())),
            (Ok(None), None) => return Ok(LooseDelete::Nothing),
            (Err(e), _) => return Err(e),
            (Ok(None), Some(_)) => {}
        }
        let mut keys = |_| Ok(keys.to_vec());
        if let Some(done) = take_out(store, options, &mut false, &mut keys, &|_| ())? {
            return Ok(done);
        }
        // Another program has written the file anew since, with more columns or none.
    }
    Err(kept_changing(store))
}

#[cfg(feature = "cli")]
fn kept_changing(store: &Path) -> Error {
    Error::Refused(format!(
        "{}: delete skipped: the file kept changing while it was being rewritten; nothing was written",
        store.display()
    ))
}

/// How far the loose file `file`, a job list, goes for a `pop` or a `delete`, which holds it locked: what a program that takes no lock is writing at its
/// end just now is no part of it yet. In a compressed one that is the member that is not all there, which goes on where it is, behind what the rewrite
/// leaves, and a text that ends within a line is waited for, as the rest of that line can come in the next member (bgzip, pbzip2 and pzstd end one
/// anywhere): until it stands still for [`HOLD_STILL`] or what comes begins with a line end, [`LONGEST`](inplace::LONGEST) at most, then None. In a plain
/// one it is the last line without its end, which is left to its program. Where nobody else has the file open that program is gone, and all that is there
/// counts, a member that is not all there as damage, a line without its end where another job stands in front of it, or once the file has been still for [`JUST_WRITTEN`] ([`take_out`]). So it is on a
/// disk of this host's own where no lease tells whether somebody has ([`inplace::alone_or_not`]); on a share and on a Mac, where none is asked for, it counts at once, as up to 0.2.15: a wait
/// for each took two thirds of the jobs a second, and the job that came meanwhile, left without its end, could be joined to the next. (A member that a killed program left
/// there stays until another stands behind it.) So a `pop` ends beside a program that goes on appending, whatever it writes.
/// The second figure is where the file ends with a line that is left to its program; else it is the first again. `again`: a second try, as that line went on
/// under the first one: it is left then, whatever a lease tells.
#[cfg(feature = "cli")]
fn list_end(file: &File, codec: Option<Codec>, again: bool) -> io::Result<Option<(u64, u64)>> {
    if let Some(codec) = codec {
        let all = |end| Ok(Some((end, end)));
        let size = || file.metadata().map(|now| now.len());
        let start = Instant::now();
        loop {
            let was = size()?; // (before the read: nothing has come since where it is the same after the wait)
            crate::write::meanwhile("sized");
            // (its last member says that alone where it is whole: a list of many small ones is not decoded once more for it. Not where more has come since: that member
            // can end behind `was`, which is within it then)
            let (end, within) = match codec::ends_within_line(codec, file, was)? {
                Some(within) if size()? == was => (was, within),
                _ => codec::whole_members(codec, file)?,
            };
            if end >= was && !within {
                return all(end);
            }
            match inplace::alone_or_not(file) {
                Some(Some(_alone)) => return all(size()?), // (the lease holds who opens the file while its end is asked for)
                Some(None) if within => {}
                _ => return all(end),
            }
            std::thread::sleep(HOLD_STILL);
            crate::write::meanwhile("held");
            // (and where what has come begins with a line end, a line ends at `end`: a program that writes the line end first leaves every text so)
            if size()? == was || codec::begins_a_line(codec, file, end)? {
                return all(end);
            }
            if start.elapsed() > inplace::LONGEST {
                return Ok(None);
            }
        }
    }
    let (size, line) = last_line(file)?;
    // (None: another program cuts it, which the rewrite finds)
    let Some(open) = line.filter(|line| *line < size) else {
        return Ok(Some((size, size)));
    };
    // Somebody has it open, or can come back to it, as a program can write a job in two commands (`printf job >> list; echo "$n" >> list`): only where there is
    // nothing to take in front of that line, or it reads as what is taken, it is a job ([`take_out`]; what comes next shows whether it goes on: inplace::goes_on).
    let left = again
        || match inplace::alone_or_not(file) {
            Some(None) => true,
            None => parts::local(file),
            // (one of more than a page does not go over the old content in one page: a kill can cut it short)
            Some(Some(_alone)) => size - open <= 4096 && just_written(file)?.is_some(),
        };
    Ok(Some((if left { open } else { size }, size)))
}

/// How long a job list has to have been still for its only job to be taken without its line end: a program can write one in two commands (`printf job >> list; echo "$n" >> list`).
#[cfg(feature = "cli")]
const JUST_WRITTEN: Duration = Duration::from_millis(30);

/// How long it is until then, by the file's time; None where it has been still as long.
#[cfg(feature = "cli")]
fn just_written(file: &File) -> io::Result<Option<Duration>> {
    let age = file.metadata()?.modified()?.elapsed().ok();
    Ok(age.and_then(|age| JUST_WRITTEN.checked_sub(age)))
}

/// Rewrite a loose file of one column without the lines of some keys (its `delete`, `pop` and
/// `popitem`), read, planned and written under the file's lock ([`loose::WithoutPlan`]). `keys` gives
/// the keys, as a reader names them, given how far the file goes ([`list_end`]): what a `pop` takes is what is there then, and a row that comes
/// later stays, behind what is left. None, with nothing written, where the file has more than one
/// column, or is gone. `touched`: as [`How::touched`]. `ends` is given the first key where a signal ends this program once its lines are
/// out ([`How::ends`]).
#[cfg(feature = "cli")]
pub(crate) fn take_out(
    store: &Path,
    options: &Options,
    touched: &mut bool,
    keys: &mut dyn FnMut(u64) -> Result<Vec<String>, Error>,
    ends: &dyn Fn(&str),
) -> Result<Option<LooseDelete>, Error> {
    let d = loose_delimiter(store, options)?.expect("a loose file");
    let codec = parts::unnumbered(store)?.codec;
    let options = &once(options);
    for at in 0..ATTEMPTS {
        let file = match open_to_rewrite(store) {
            Err(e) if gone(&e) => return Ok(None),
            file => file?,
        };
        let held = lock_to_read(&file, store)?;
        let (io, start) = (|e| Error::io(store, e), Instant::now());
        let (mut end, open, names) = loop {
            let Some((mut end, open)) = list_end(&file, codec, at > 0).map_err(io)? else {
                return Err(kept_changing(store));
            };
            let mut names = keys(end)?;
            // (behind another job it counts at once where nobody is known to hold the file, as up to 0.2.16. Left there until the list had been still, it stayed there as long as
            // workers took jobs without a pause, and the job that one of them put back with `echo "$job" >> list` was joined to it)
            if !names.is_empty()
                && open > end
                && at == 0
                && !matches!(inplace::alone_or_not(&file), Some(None))
            {
                end = open;
                names = keys(end)?;
            }
            if !names.is_empty() || open == end {
                break (end, open, names);
            }
            // (nothing to take in front of the line whose end is still to come: that one can be it, once the file is still)
            let names = keys(open)?;
            match just_written(&file).map_err(io)? {
                Some(wait) if !names.is_empty() && start.elapsed() < inplace::LONGEST => {
                    std::thread::sleep(wait)
                }
                _ => break (open, open, names),
            }
        };
        let first = names.first().cloned().unwrap_or_default();
        let plan = loose::WithoutPlan::new(d, names.into_iter().collect());
        let line = inplace::bytes_at(&file, end, (open - end) as usize);
        if plan.takes(&line.map_err(io)?) {
            end = open; // (it goes with the others of its name, or it was named)
        }
        let plan = Arc::new(Mutex::new(plan));
        let as_far = Options {
            upto: Some(end),
            ..planned(options, &plan)
        };
        let s = Store::open(store, as_far)?;
        if s.incomplete() {
            return Err(Error::Refused(format!(
                "{}: delete skipped: the file could not be read whole; nothing was written",
                store.display()
            )));
        }
        let Some(took) = s.took() else {
            continue; // (it was cut)
        };
        let decided = plan.lock().expect("a planner never panics").finish();
        let kept = match decided {
            None => return Ok(None),
            Some(None) => return Ok(Some(LooseDelete::Nothing)), // no line is one of the keys
            Some(Some(kept)) => kept,
        };
        let Some(content) = write_kept(store, options, kept, took)? else {
            continue; // the file changed between the reads
        };
        between();
        // A damaged file is backed up by the rewrite itself, under its lock: an attempt that finds the file
        // changed makes no copy (one that a program without the lock overtakes later has made it).
        let mut new = stored(store, content, s.format(), codec, DEFAULT_MEMBER_SIZE)?;
        new.list = true; // (its `delete`, `pop` or `popitem`: not a `scrub`, which compacts such a file too)
        let mut kept = None;
        let damaged = s.damaged().then_some(&mut kept);
        let ends = || ends(&first);
        let how = How {
            held,
            damaged,
            touched: Some(touched),
            ends: Some(&ends),
            ..How::default()
        };
        let written = rewrite(store, new, took, how);
        if let Some(copy) = &kept {
            tell_kept(store, copy, options);
        }
        match written? {
            None => continue, // another writer committed after the read
            Some(true) => return Ok(Some(LooseDelete::Rewrote)),
            Some(false) => return Ok(Some(LooseDelete::Nothing)),
        }
    }
    Err(kept_changing(store))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    fn opts() -> Options {
        Options::default()
    }

    fn rows(p: &Path) -> Vec<Vec<String>> {
        let s = Store::open(p, opts()).unwrap();
        s.iter()
            .map(|(k, r)| std::iter::once(k.to_string()).chain(r.to_vec()).collect())
            .collect()
    }

    #[test]
    fn scrub_layout_resolves_rows_and_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(
            &p,
            "#key\tval\n#_version_#\t1\n#_defaults_#\td1\td2\na\tx\nb\ty\n#note\na\tz\nb\nc\t\t\n",
        )
        .unwrap();
        let before = fs::metadata(&p).unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "#key\tval\n#_version_#\t1\n#_defaults_#\td1\td2\na\tz\td2\nc\t\t\n"
        );
        let after = fs::metadata(&p).unwrap();
        assert_eq!((after.ino(), after.mode()), (before.ino(), before.mode()));
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn scrub_markers_in_tsvz_py_order() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_on_corruption_#\tskip\n#_member_size_#\t9\n#_write_ack_#\tdisk\n#_rotate_#\trename\n#_return_defaults_when_missing_#\tno\n#_fill_empty_with_default_#\ton\n#_strip_trailing_whites_#\toff\n#_version_#\t1\nk\tv\n").unwrap();
        scrub(&p, &opts()).unwrap();
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "#_version_#\t1\n#_strip_trailing_whites_#\tfalse\n#_fill_empty_with_default_#\ttrue\n#_return_defaults_when_missing_#\tfalse\n#_rotate_#\trename\n#_write_ack_#\tdisk\n#_member_size_#\t9\n#_on_corruption_#\tskip\nk\tv\n"
        );
    }

    #[test]
    fn scrub_compensates_when_rows_would_not_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_strip_trailing_whites_#\tfalse\na \tx \n#_strip_trailing_whites_#\ttrue\n#_defaults_#\td\n#_fill_empty_with_default_#\ttrue\n").unwrap();
        let before = rows(&p);
        scrub(&p, &opts()).unwrap();
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "#_version_#\t1\n#_strip_trailing_whites_#\tfalse\n#_fill_empty_with_default_#\tfalse\n#_defaults_#\td\na \tx \n#_strip_trailing_whites_#\ttrue\n#_fill_empty_with_default_#\ttrue\n"
        );
        assert_eq!(rows(&p), before);
    }

    #[test]
    fn scrub_of_consecutive_parts_and_of_a_missing_store() {
        // No ordinal lies between .1 and .2: the part before the active one is compacted in place.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "a\t1\na\t9\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "b\t2\n").unwrap();
        let p = dir.path().join("s.tsvz");
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(
            fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap(),
            "#_version_#\t1\na\t9\n"
        );
        assert_eq!(files(dir.path()), ["s.tsvz.1", "s.tsvz.2"]);
        assert_eq!(rows(&p), [["a", "9"], ["b", "2"]]);
        assert_eq!(
            scrub(&p, &opts()).unwrap(),
            Outcome::Unchanged,
            "again: nothing to do"
        );
        assert!(matches!(
            scrub(&dir.path().join("none.tsvz"), &opts()),
            Err(Error::Missing(_))
        ));
        assert!(!dir.path().join("none.tsvz").exists());
    }

    #[test]
    fn scrub_of_damaged_data_keeps_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let damaged = "#_on_corruption_#\tstop\na\t1\n\0\0c\t3\nd\t4\n";
        fs::write(&p, damaged).unwrap();
        let Outcome::Partial { backup: Some(copy) } = scrub(&p, &opts()).unwrap() else {
            panic!("not partial")
        };
        assert_eq!(fs::read_to_string(&copy).unwrap(), damaged);
        assert!(
            copy.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("s.tsvz.damaged-")
        );
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "#_version_#\t1\n#_on_corruption_#\tstop\na\t1\n"
        );
        assert_eq!(
            crate::parts::list(&p).unwrap().len(),
            1,
            "the copy is not a part"
        );
    }

    /// `options` that collect their warnings.
    fn telling() -> (Options, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = told.clone();
        let warnings: crate::WarnFn =
            std::sync::Arc::new(move |w: &Warning| sink.lock().unwrap().push(w.message.clone()));
        let options = Options {
            warnings: Some(warnings),
            ..opts()
        };
        (options, told)
    }

    #[test]
    fn a_scrub_keeps_a_copy_of_what_it_does_not_write_as_it_was() {
        // Checksum lines whose digest does not match, the only sign that a store is damaged, went without
        // a word; bytes that are not UTF-8, which can be all that two keys differ in, went for good.
        let failed = b"#_checksum_crc32_#\na\t1\n#_checksum_crc32_#\tdeadbeef\n";
        let latin = b"caf\xe9\t1\ncaf\xe8\t2\n";
        // (TSVZ.py checks these too: whether the digest matches is not known here)
        let unknown = b"#_checksum_md5_#\na\t1\n#_CHECKSUM_md5_#\tdead\n";
        let whole = b"#_checksum_crc32_#\na\t1\na\t2\n#_checksum_crc32_#\t04c5e7f2\n";
        for (text, says) in [
            (&failed[..], "mismatch: expected deadbeef, computed "),
            (&latin[..], "line 1 is not valid UTF-8"),
            (
                &unknown[..],
                "#_checksum_md5_# not verified: this tsvz does not know",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, text).unwrap();
            let (options, told) = telling();
            assert_eq!(scrub(&p, &options).unwrap(), Outcome::Written);
            let told = told.lock().unwrap();
            let said = told.iter().filter(|m| m.contains(says)).count();
            assert_eq!(said, 1, "{told:?}");
            let copy = |n: &String| n.starts_with("s.tsvz.damaged-");
            let copies: Vec<String> = files(dir.path()).into_iter().filter(copy).collect();
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(fs::read(dir.path().join(&copies[0])).unwrap(), text);
            // What was written has nothing of it left, so the next scrub keeps no other one.
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged);
            assert_eq!(files(dir.path()).len(), 2);
        }
        // One that matches is no reason for a copy.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let digest = format!("{:08x}", crc32fast::hash(b"a\t1\na\t2\n"));
        let text = String::from_utf8_lossy(whole).replace("04c5e7f2", &digest);
        fs::write(&p, text).unwrap();
        let (options, told) = telling();
        assert_eq!(scrub(&p, &options).unwrap(), Outcome::Written);
        assert!(told.lock().unwrap().is_empty());
        assert_eq!(files(dir.path()), ["s.tsvz"]);
        // And of several parts one with such bytes is not deleted.
        let history = b"a\t1\n".repeat(200); // (more than a snapshot takes, or none is made)
        fs::write(&p, [&b"#_rotate_#\tdelete\n"[..], &history, latin].concat()).unwrap();
        fs::write(dir.path().join("s.tsvz.8"), "b\t2\n").unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert!(files(dir.path()).contains(&"s.tsvz.0.rotated".to_string()));
    }

    #[test]
    fn a_scrub_and_a_clear_keep_the_line_that_took_the_defaults_off() {
        // A `TSVZed` with defaults of its own writes them into a file that has no line for them: they were back,
        // and filled the cells of every row set since.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        // (a row is as wide as the last defaults line, blank cells or not)
        for (reset, pad) in [
            ("#_defaults_#", ""),
            ("#_defaults_#\t\t", "\t"),
            ("#_DEFAULTS_#", ""),
        ] {
            let text = format!("#_defaults_#\td\na\t1\na\t2\n{reset}\nb\t3\n");
            fs::write(&p, &text).unwrap();
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
            let left = fs::read_to_string(&p).unwrap();
            let rows = format!("a\t2{pad}\nb\t3{pad}\n");
            assert_eq!(left, format!("#_version_#\t1\n#_defaults_#\n{rows}"));
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged);
            assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
            assert_eq!(fs::read_to_string(&p).unwrap(), "#_defaults_#\n");
        }
        // Defaults set again since, or never: no such line. A snapshot of several parts has it too.
        fs::write(&p, "#_defaults_#\n#_defaults_#\td\na\t1\na\t2\n").unwrap();
        scrub(&p, &opts()).unwrap();
        let left = fs::read_to_string(&p).unwrap();
        assert_eq!(left, "#_version_#\t1\n#_defaults_#\td\na\t2\n");
        let old = "a\t1\n".repeat(100);
        fs::write(&p, format!("#_defaults_#\td\n{old}#_defaults_#\n")).unwrap();
        fs::write(dir.path().join("s.tsvz.8"), "b\t2\n").unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let part = fs::read_to_string(dir.path().join("s.tsvz.4")).unwrap();
        assert!(part.contains("\n#_defaults_#\n"), "{part}");
    }

    #[test]
    fn a_signal_waits_until_the_part_that_is_overwritten_is_whole() {
        // A Ctrl-C, or systemd's SIGTERM, in the middle of it ended the command there, and a store of
        // several parts read without a third of its rows, exit 0. (Since 0.2.15 it reads whole there too, but is
        // longer than its content.)
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        static CAME: AtomicBool = AtomicBool::new(false);
        static SIZE: AtomicU64 = AtomicU64::new(0);
        static AT: Mutex<Option<PathBuf>> = Mutex::new(None);
        extern "C" fn came(_: libc::c_int) {
            CAME.store(true, Ordering::SeqCst);
            // (it comes as it is let through, in the middle of nothing)
            let at = AT.lock().unwrap();
            let size = fs::metadata(at.as_ref().unwrap()).unwrap().len();
            SIZE.store(size, Ordering::SeqCst);
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\na\t2\n".repeat(9)).unwrap();
        *AT.lock().unwrap() = Some(p.clone());
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        // SAFETY: the handler comes where this thread holds nothing that it takes; the action before is put back.
        let old = unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            let mut old: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = came as extern "C" fn(libc::c_int) as usize;
            assert_eq!(libc::sigaction(libc::SIGHUP, &act, &mut old), 0);
            old
        };
        let sees = seen.clone();
        within(Box::new(move || {
            // SAFETY: a signal to this thread, whose action is the handler above.
            unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGHUP) };
            sees.set(Some(CAME.load(Ordering::SeqCst)));
        }));
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(seen.get(), Some(false), "it came in the middle");
        assert!(CAME.load(Ordering::SeqCst), "it comes afterwards");
        let left = fs::read(&p).unwrap();
        assert_eq!(left, b"#_version_#\t1\na\t2\n");
        assert_eq!(
            SIZE.load(Ordering::SeqCst),
            left.len() as u64,
            "cut by then"
        );
        // SAFETY: `old` is the action that was read above.
        unsafe { libc::sigaction(libc::SIGHUP, &old, std::ptr::null_mut()) };
    }

    #[test]
    fn a_rotation_goes_no_further_than_the_active_part_says() {
        // `set s.tsvz '#_rotate_#' keep`, which goes to the active part, came too late for the parts
        // before it: the scrub deleted them all the same, and their history with them.
        for (set, first) in [
            ("#_rotate_#\tkeep\n", Some("s.tsvz")),
            ("#_rotate_#\trename\n", Some("s.tsvz.0.rotated")),
            ("", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "#_rotate_#\tdelete\na\t1\n").unwrap();
            fs::write(dir.path().join("s.tsvz.3"), "b\t2\na\t5\n").unwrap();
            fs::write(dir.path().join("s.tsvz.8"), format!("c\t3\n{set}")).unwrap();
            let before = rows(&p);
            for _ in 0..2 {
                scrub(&p, &opts()).unwrap();
                assert_eq!(rows(&p), before, "{set:?}");
            }
            let names = files(dir.path());
            assert!(names.contains(&"s.tsvz.8".to_string()), "{names:?}");
            match first {
                Some(first) => assert!(names.contains(&first.to_string()), "{set:?}: {names:?}"),
                None => assert_eq!(names.len(), 2, "{names:?}"),
            }
        }
    }

    #[test]
    fn the_warning_of_a_backup_is_sent_after_the_lock_is_let_go() {
        // The callback asks, from another process, whether the part is locked: it is not, so the
        // lock is let go before the warning is sent. The lock taken here is the open file
        // description lock (`flock` on macOS); the classic fallback has tests of its own in
        // lock.rs.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n\0\0c\t3\n").unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (sink, part) = (seen.clone(), p.clone());
        let mut options = opts();
        options.warnings = Some(std::sync::Arc::new(move |_: &Warning| {
            sink.lock().unwrap().push(lock::locked_elsewhere(&part))
        }));
        backup(&p, &took(&p), None, &options).unwrap();
        assert_eq!(*seen.lock().unwrap(), [false], "locked while it was sent");
    }

    #[test]
    fn a_damaged_part_is_copied_only_as_it_was_read() {
        // Not where another file was moved over the store since. And a part that another scrub was
        // rewriting under the read is not damaged: a copy of it would say so.
        let dir = tempfile::tempdir().unwrap();
        let (p, new) = (dir.path().join("s.tsvz"), dir.path().join("new"));
        fs::write(&p, "a\t1\n").unwrap();
        fs::write(&new, "b\t1\n\0\0c\t3\n").unwrap();
        let read = took(&p);
        fs::rename(&new, &p).unwrap();
        assert_eq!(backup(&p, &read, None, &opts()).unwrap(), None);
        let read = took(&p);
        fs::write(&p, "b\t1\nc\t3\n").unwrap();
        assert_eq!(backup(&p, &read, None, &opts()).unwrap(), None);
        assert_eq!(files(dir.path()), ["s.tsvz"], "no copy");
    }

    /// Append `text` to `p` as a program does that takes no lock.
    fn unlocked(p: &Path, text: impl AsRef<[u8]>) -> Box<dyn FnOnce()> {
        let (p, text) = (p.to_path_buf(), text.as_ref().to_vec());
        Box::new(move || {
            let mut f = OpenOptions::new().append(true).open(p).unwrap();
            f.write_all(&text).unwrap();
        })
    }

    /// `act` is what another program does at `step` of this thread's next rewrite ([`crate::write::meanwhile`]).
    fn at_step(step: &'static str, act: Box<dyn FnOnce()>) {
        let mut act = Some(act);
        crate::write::another_program(move |at| {
            if at == step {
                act.take().into_iter().for_each(|act| act());
            }
        });
    }

    /// `act` is what another program does once this thread's next rewrite has written the content, before the cut to it.
    fn within(act: Box<dyn FnOnce()>) {
        at_step("written", act);
    }

    /// `text` as a rewrite gives it to the part `p`.
    fn given(p: &Path, text: &str) -> New {
        let format = crate::name::format_of(p).unwrap();
        let codec = crate::name::split_codec(p.to_str().unwrap()).1;
        stored(p, text.into(), format, codec, DEFAULT_MEMBER_SIZE).unwrap()
    }

    /// Set `key` in the store `p`, here and now: nobody else holds its lock.
    fn set(p: &Path, key: &str) -> Box<dyn FnOnce()> {
        let (p, key) = (p.to_path_buf(), key.to_string());
        Box::new(move || {
            let row = crate::write::Record::from_args(&key, &["1".into()]);
            Writer::open(&p).unwrap().append(&[row]).unwrap();
        })
    }

    /// Set `key` in the store `p` from another thread, as another process does, and go on once that set
    /// waits for the lock.
    fn set_that_waits(p: &Path, key: &str) -> Box<dyn FnOnce()> {
        use std::time::{Duration, Instant};
        let (p, key) = (p.to_path_buf(), key.to_string());
        Box::new(move || {
            let q = p.clone();
            let waiting = std::thread::spawn(move || set(&q, &key)());
            let deadline = Instant::now() + Duration::from_secs(10);
            while lock::waiters_on(&p) == 0 {
                assert!(!waiting.is_finished(), "nothing held the set back");
                assert!(Instant::now() < deadline, "the set never came to the lock");
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    }

    /// Every key of `p`, once `n` rows are there: a set that waited for the lock is made after it.
    fn keys_once(p: &Path, n: usize) -> Vec<String> {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let keys: Vec<String> = rows(p).into_iter().map(|r| r[0].clone()).collect();
            if keys.len() >= n || Instant::now() > deadline {
                return keys;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn nothing() -> Box<dyn FnOnce()> {
        Box::new(|| {})
    }

    /// `text` as a part named `name` holds it.
    fn bytes_of(name: &str, text: &str) -> Vec<u8> {
        match crate::name::split_codec(name).1 {
            Some(codec) => codec::encode_member(codec, text.as_bytes()).unwrap(),
            None => text.into(),
        }
    }

    #[test]
    fn a_scrub_and_a_clear_beside_a_program_that_keeps_writing_get_through() {
        // Another program sets a row after the read, which stays, behind the new content; and one that comes while
        // the part is written waits for that alone. 0.2.13 read again with every other writer held back, and before
        // 0.2.10 it gave up. A clear of a loose file takes a set that came during its read with it, as if it had come before.
        for name in ["s.tsvz", "s.tsvz.gz", "s.tsv", "s.tsv.gz"] {
            let loose = !name.contains("tsvz");
            for (op, left, reads) in [
                (scrub as fn(&Path, &Options) -> _, &["a", "w1", "w2"][..], 1),
                (
                    clear,
                    if loose { &["w2"][..] } else { &["w1", "w2"] },
                    1 + usize::from(loose),
                ),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(name);
                fs::write(&p, bytes_of(name, "#h\na\t0\na\t1\n")).unwrap();
                within(set_that_waits(&p, "w2"));
                let acts = 2 * reads;
                meanwhile(vec![nothing(), set(&p, "w1"), nothing(), nothing()]);
                assert_eq!(op(&p, &opts()).unwrap(), Outcome::Written, "{name}");
                assert_eq!(BETWEEN.with(|b| b.take().len()), 4 - acts, "{name}");
                assert_eq!(keys_once(&p, left.len()), left, "{name}");
                assert_eq!(files(dir.path()), [name], "no other file is left");
            }
        }
    }

    #[test]
    fn rows_that_come_during_a_scrub_or_a_clear_are_there_as_if_they_had_come_after_it() {
        // Byte for byte, whatever state the store was in.
        let rows = "b\t2\nn\t\nd\nk \t v \nb\n#_defaults_#\tz\nk\t\t5\nb\t3\tx\n";
        for (op, loose_too) in [(scrub as fn(&Path, &Options) -> _, true), (clear, false)] {
            for text in [
                "#h\na\t1\na\t2\n",
                "a\t1\nb\t1\nd\t1\nd\na\nb\nk\t3\n",
                "#_defaults_#\tx\ty\na\t1\na\nb\t\t2\nd\t1\n",
                "#_defaults_#\tx\nb\t1\n#_defaults_#\nb\t1\t\nb\t1\n",
                "#_strip_trailing_whites_#\tfalse\n#_defaults_#\t \nk \t1 \nk \t2 \n",
                "#_fill_empty_with_default_#\ttrue\n#_defaults_#\tq\nb\t\t1\nb\t\t2\nk\t\n",
                "a\nb\nb\nd\t1\n",
            ] {
                for name in ["s.tsvz", "s.tsvz.gz", "s.tsv", "s.nsv"] {
                    if name.ends_with("sv") && !loose_too {
                        continue;
                    }
                    let d = if name == "s.nsv" { "\0" } else { "\t" };
                    let (text, rows) = (text.replace('\t', d), rows.replace('\t', d));
                    let (dir, late) = (tempfile::tempdir().unwrap(), bytes_of(name, &rows));
                    let two = dir.path().join(format!("2{name}"));
                    let one = dir.path().join(name);
                    for p in [&one, &two] {
                        fs::write(p, bytes_of(name, &text)).unwrap();
                    }
                    let append = |p: &Path| {
                        let (p, late) = (p.to_path_buf(), late.clone());
                        move || {
                            let mut f = OpenOptions::new().append(true).open(p).unwrap();
                            f.write_all(&late).unwrap();
                        }
                    };
                    meanwhile(vec![nothing(), Box::new(append(&one))]);
                    op(&one, &opts()).unwrap();
                    op(&two, &opts()).unwrap();
                    append(&two)();
                    let (one, two) = (fs::read(one).unwrap(), fs::read(two).unwrap());
                    assert_eq!(one, two, "{name}: {text:?}");
                }
            }
        }
    }

    #[test]
    fn the_last_read_of_a_scrub_or_a_clear_holds_other_writers_back() {
        // Other scrubs came between each time, or an append of many MB was half done as the part was opened: both
        // gave up after three reads, where 0.2.13 got through.
        for (op, left) in [
            (scrub as fn(&Path, &Options) -> _, &["c", "w"][..]),
            (clear, &["w"]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "a\t1\na\t2\n").unwrap();
            let anew = |key: &str| {
                let (p, text) = (p.clone(), format!("{key}\t1\n{key}\t2\n"));
                Box::new(move || fs::write(p, text).unwrap()) as Box<dyn FnOnce()>
            };
            let waits = set_that_waits(&p, "w");
            meanwhile(vec![nothing(), anew("b"), nothing(), anew("c"), waits]);
            assert_eq!(op(&p, &opts()).unwrap(), Outcome::Written);
            assert_eq!(keys_once(&p, left.len()), left);
        }
        // A damaged part is copied under the lock that is held then.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let q = p.clone();
        let anew = move |text: &'static str| {
            let p = q.clone();
            Box::new(move || fs::write(p, text).unwrap()) as Box<dyn FnOnce()>
        };
        meanwhile(vec![
            nothing(),
            anew("b\t1\n"),
            nothing(),
            anew("c\t1\n\0d\t1\n"),
        ]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let names = files(dir.path());
        let copy = names.iter().find(|n| n.contains(".damaged-")).unwrap();
        let copy = fs::read(dir.path().join(copy)).unwrap();
        assert_eq!(copy, b"c\t1\n\0d\t1\n");
        assert_eq!(rows(&p), [["c", "1"], ["d", "1"]]);
    }

    #[test]
    fn a_damaged_compressed_store_whose_reads_stop_is_scrubbed_beside_a_writer() {
        // A read that stops at the damage does not come to the part's end, so whatever is appended has the part read
        // again; under the lock of the last read nothing is.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let mut damaged = bytes_of("s.tsvz.gz", &"b\t2\n".repeat(20));
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xff;
        let whole = bytes_of("s.tsvz.gz", "#_on_corruption_#\tstop\na\t1\n");
        fs::write(&p, [whole, damaged].concat()).unwrap();
        meanwhile(vec![
            nothing(),
            set(&p, "w1"),
            nothing(),
            set(&p, "w2"),
            set_that_waits(&p, "w3"),
        ]);
        let Outcome::Partial { backup: Some(copy) } = scrub(&p, &opts()).unwrap() else {
            panic!("not partial")
        };
        assert_eq!(keys_once(&p, 2), ["a", "w3"]);
        let copy = fs::read(copy).unwrap();
        let late = codec::encode_member(Codec::Gzip, b"w2\t1\n").unwrap();
        assert!(copy.ends_with(&late), "what came behind the damage");
    }

    #[test]
    fn a_clear_that_finds_a_part_added_under_its_lock_appends_its_deletions() {
        // At its last read it holds the lock of what was the only part, and that is not to wait for itself.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let (q, two) = (p.clone(), dir.path().join("s.tsvz.1"));
        let anew = |key: &str| {
            let (p, text) = (p.clone(), format!("{key}\t1\n"));
            Box::new(move || fs::write(p, text).unwrap()) as Box<dyn FnOnce()>
        };
        let begun = Box::new(move || {
            fs::rename(&q, &two).unwrap(); // (the part it holds is the one appended to now)
            fs::write(&q, "z\t1\n").unwrap();
        });
        meanwhile(vec![nothing(), anew("b"), nothing(), anew("c"), begun]);
        assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
        assert!(rows(&p).is_empty());
        let active = fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap();
        assert_eq!(active, "c\t1\nz\nc\n");
    }

    #[test]
    fn a_compressed_copy_that_became_part_0_is_never_deleted() {
        // `gzip -k s.tsvz`, a backup: once a scrub had deleted s.tsvz it was part 0, and the next scrub deleted it.
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let old = format!("#_rotate_#\tdelete\n{}", "a\t1\n".repeat(200));
        fs::write(at("s.tsvz"), &old).unwrap();
        fs::write(at("s.tsvz.8"), "b\t2\n").unwrap();
        let copy = bytes_of("s.tsvz.gz", &old);
        fs::write(at("s.tsvz.gz"), &copy).unwrap();
        for left in [
            ["s.tsvz.4", "s.tsvz.8", "s.tsvz.gz"],
            ["s.tsvz.0.rotated.gz", "s.tsvz.4", "s.tsvz.8"],
            ["s.tsvz.0.rotated.gz", "s.tsvz.4", "s.tsvz.8"],
        ] {
            scrub(&at("s.tsvz"), &opts()).unwrap();
            assert_eq!(files(dir.path()), left);
            assert_eq!(rows(&at("s.tsvz")), [["a", "1"], ["b", "2"]]);
        }
        assert_eq!(fs::read(at("s.tsvz.0.rotated.gz")).unwrap(), copy);
    }

    #[test]
    fn a_scrub_of_a_store_in_a_directory_that_takes_no_file_makes_no_copy() {
        // The store may be written, its directory not (root's, or the store alone mounted into a container):
        // the scrub failed at its recovery copy, where `set`, `clear` and TSVZ.py's scrub work; and from 0.2.13 it warned that it
        // made none. The bytes of a damaged part are kept, or it is not rewritten.
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root writes to every directory");
            return;
        }
        let shut = |dir: &Path, mode| {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        };
        for (text, done) in [("a\t0\na\t1\n", true), ("a\t0\n\0\0a\t1\n", false)] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, text).unwrap();
            let (options, said) = telling();
            shut(dir.path(), 0o555);
            let outcome = scrub(&p, &options);
            shut(dir.path(), 0o755);
            assert_eq!(outcome.is_ok(), done, "{outcome:?}");
            let now = fs::read_to_string(&p).unwrap();
            assert_eq!(now == text, !done, "{now:?}");
            assert_eq!(said.lock().unwrap().is_empty(), done);
        }
    }

    #[test]
    fn a_scrub_and_a_clear_give_up_beside_a_program_whose_line_is_never_whole() {
        // The new content would go where that program writes on. After three reads the store is as it left it. One
        // that is there at the second read, and goes on no further, was never committed (§4.3).
        for op in [scrub, clear] {
            for writes in [1, 3] {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join("s.tsvz");
                fs::write(&p, "a\t0\na\t1\n").unwrap();
                let mut acts: Vec<Box<dyn FnOnce()>> = Vec::new();
                for n in 0..writes {
                    acts.push(nothing());
                    acts.push(unlocked(&p, format!("w{n}")));
                }
                meanwhile(acts);
                let done = op(&p, &opts());
                if writes == 1 {
                    assert_eq!(done.unwrap(), Outcome::Written);
                    continue;
                }
                let e = done.unwrap_err().to_string();
                assert!(e.contains("kept changing"), "{e}");
                assert_eq!(fs::read_to_string(&p).unwrap(), "a\t0\na\t1\nw0w1w2");
                assert_eq!(files(dir.path()), ["s.tsvz"], "no copy is left");
            }
        }
    }

    #[test]
    fn a_clear_of_a_loose_file_holds_no_lock_that_a_read_would_lose() {
        // Where there is only the classic lock, which goes with the first close of a read, no read is
        // made under it: a set gets in between each, from this very thread too (a lock held here would
        // have it wait for good), and the file's bytes say so.
        let _classic = lock::Classic::here();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "a\t0\na\t1\n").unwrap();
        let set = |key| set(&p, key);
        meanwhile(vec![nothing(), set("w1"), set("w2"), nothing()]);
        assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(fs::read_to_string(&p).unwrap(), "\n", "the second read");
        let sets = [set("x"), set("y"), set("z")];
        meanwhile(sets.into_iter().flat_map(|s| [nothing(), s]).collect());
        let e = clear(&p, &opts()).unwrap_err().to_string();
        assert!(e.contains("kept changing"), "{e}");
        assert!(rows(&p).ends_with(&[vec!["z".to_string(), "1".into()]]));
    }

    #[test]
    fn a_store_put_in_place_during_the_read_is_the_one_rewritten() {
        // Another file is moved over the name after the read, or, for a loose clear, during the read under the
        // lock of the one that was there. The next read takes the one that is there now, and the one moved
        // away stays.
        for (op, name, left) in [
            (scrub as fn(&Path, &Options) -> _, "s.tsvz", 1),
            (clear, "s.tsvz", 0),
            (clear, "s.tsv", 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let (new, old) = (dir.path().join("new"), dir.path().join("old"));
            fs::write(&p, "a\t0\na\t1\n").unwrap();
            fs::write(&new, "b\t0\nb\t1\n").unwrap();
            let q = p.clone();
            let mv = Box::new(move || {
                fs::hard_link(&q, &old).unwrap();
                fs::rename(&new, &q).unwrap();
            });
            let locked = name == "s.tsv";
            let mut acts: Vec<Box<dyn FnOnce()>> = vec![nothing(), mv];
            if locked {
                acts = [nothing(), unlocked(&p, "w\t1\n")]
                    .into_iter()
                    .chain(acts)
                    .collect();
            }
            meanwhile(acts);
            assert_eq!(op(&p, &opts()).unwrap(), Outcome::Written);
            assert_eq!(rows(&p), vec![vec!["b".to_string(), "1".into()]; left]);
            let old = fs::read_to_string(dir.path().join("old")).unwrap();
            let w = if locked { "w\t1\n" } else { "" };
            assert_eq!(old, format!("a\t0\na\t1\n{w}"));
        }
    }

    #[test]
    fn a_scrub_tried_again_keeps_the_copy_of_the_damaged_part_of_each_try() {
        // Each as it was then. What comes after a read that stopped is no damage of the part's: it stays.
        let damaged = "#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n";
        let marker = "#_on_corruption_#\tstop\n";
        for (comes, then, left, copies) in [
            ("w\t1\n", "", "a\t1\nw\t1\n", 1),
            ("w\t1", "\n", "a\t1\n", 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, damaged).unwrap();
            meanwhile(vec![nothing(), unlocked(&p, comes), unlocked(&p, then)]);
            let Outcome::Partial { backup: Some(copy) } = scrub(&p, &opts()).unwrap() else {
                panic!("not partial")
            };
            let ended = if copies == 1 { "" } else { "w\t1\n" };
            let copy = fs::read_to_string(&copy).unwrap();
            assert_eq!(copy, format!("{damaged}{ended}"));
            let text = fs::read_to_string(&p).unwrap();
            assert_eq!(text, format!("#_version_#\t1\n{marker}{left}"));
            assert_eq!(files(dir.path()).len(), 1 + copies);
            BETWEEN.with(|b| b.take());
        }
    }

    #[test]
    fn the_second_read_of_a_loose_file_ends_where_the_first_did() {
        // A row that comes between the two has no place in the plan: it stays behind what the plan makes.
        for name in ["s.tsv", "s.tsv.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, bytes_of(name, "#h\na\t0\nb\t1\na\t2\n")).unwrap();
            let plan = Arc::new(Mutex::new(loose::ScrubPlan::new(b'\t')));
            let s = Store::open(&p, planned(&opts(), &plan)).unwrap();
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(&bytes_of(name, "c\t3\n")).unwrap();
            let kept = plan.lock().unwrap().finish();
            let content = write_kept(&p, &opts(), kept, s.took().unwrap()).unwrap();
            assert_eq!(content.as_deref(), Some(&b"#h\na\t2\nb\t1\n"[..]), "{name}");
        }
    }

    #[test]
    fn a_scrub_of_a_large_part_whose_read_stopped_early_is_made() {
        // What the read left out is part of what the part has to hold still when it is rewritten.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let after = "b\t2\n".repeat(700_000); // (longer than what is read at a time, 1 MiB)
        let head = "#_on_corruption_#\tstop\na\t1\n";
        fs::write(&p, format!("{head}\0\0\n{after}")).unwrap();
        meanwhile(vec![nothing(), unlocked(&p, "c\t3\n")]);
        assert!(matches!(scrub(&p, &opts()), Ok(Outcome::Partial { .. })));
        let text = fs::read_to_string(&p).unwrap();
        assert_eq!(text, format!("#_version_#\t1\n{head}c\t3\n"));
    }

    #[test]
    fn a_clear_that_finds_a_part_added_still_appends_its_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(dir.path().join("s.tsvz.5"), "a\t1\n").unwrap();
        let before = dir.path().join("s.tsvz.3");
        let part = move || fs::write(before, "b\t1\n").unwrap();
        meanwhile(vec![Box::new(part)]);
        assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
        assert!(rows(&p).is_empty());
        assert_eq!(files(dir.path()), ["s.tsvz.3", "s.tsvz.5"]);
    }

    #[test]
    fn clear_keeps_header_and_markers_without_a_version_line() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(
            &p,
            "#hdr\n#_version_#\t1\n#_defaults_#\td\n#_strip_trailing_whites_#\tfalse\na\tx\n",
        )
        .unwrap();
        assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "#hdr\n#_strip_trailing_whites_#\tfalse\n#_defaults_#\td\n"
        );
    }

    #[test]
    fn clear_of_multipart_appends_tombstones_and_of_missing_creates() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("s.tsvz"), "#_defaults_#\td\na\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "b\t2\nc\t3\n").unwrap();
        assert_eq!(
            clear(&dir.path().join("s.tsvz"), &opts()).unwrap(),
            Outcome::Written
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap(),
            "b\t2\nc\t3\na\nb\nc\n"
        );
        let none = dir.path().join("new.tsvz");
        assert_eq!(clear(&none, &opts()).unwrap(), Outcome::Written);
        assert_eq!(fs::read(&none).unwrap(), b"");
        // (a loose one too: 0.2.12 made it and said that it was unchanged)
        let loose = dir.path().join("new.tsv");
        assert_eq!(clear(&loose, &opts()).unwrap(), Outcome::Written);
        assert_eq!(fs::read(&loose).unwrap(), b"\n");
        assert_eq!(clear(&loose, &opts()).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn a_clear_of_several_parts_deletes_no_key_that_was_written_since_it_read_them() {
        // The new value of `k` went with the old one, though the program that wrote it had been told that it was stored.
        let new = "k\tnew\nc\n#_strip_trailing_whites_#\tfalse\nb \tnew\n";
        let row = |k: &str, v: &str| vec![k.to_string(), v.to_string()];
        for name in ["s.tsvz.1", "s.tsvz.1.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let (p, active) = (dir.path().join("s.tsvz"), dir.path().join(name));
            fs::write(&p, "a\t1\nk\told\nb\t1\n").unwrap();
            fs::write(&active, bytes_of(name, "c\t1\n")).unwrap();
            meanwhile(vec![nothing(), unlocked(&active, bytes_of(name, new))]);
            assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
            assert_eq!(rows(&p), [row("k", "new"), row("b ", "new")], "{name}");
            // One that has been written anew since, not only appended to, is read again.
            let (again, text) = (active.clone(), bytes_of(name, "d\t1\n"));
            meanwhile(vec![
                nothing(),
                Box::new(move || fs::write(again, text).unwrap()),
            ]);
            assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
            assert!(rows(&p).is_empty(), "{name}");
            assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Unchanged);
        }
    }

    #[test]
    fn a_loose_scrub_keeps_every_row_of_keys_that_differ_in_bytes_that_are_not_utf_8() {
        // A CSV file of Excel's, in cp1252: both keys read as `M<U+FFFD>ller`, and the second row took the
        // first one's place.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.csv");
        fs::write(&p, b"\na,0\nM\xfcller,1\na,1\nM\xf6ller,2\nM\xfcller,3\n").unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let left = b"\na,1\nM\xfcller,1\nM\xf6ller,2\nM\xfcller,3\n";
        assert_eq!(fs::read(&p).unwrap(), left);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn a_loose_scrub_makes_one_line_of_a_key_whose_lines_have_the_same_bytes() {
        // Bytes that are not UTF-8, or a U+FFFD written as it is, in one spelling: one key, and a file that
        // updates it must not grow at each update. A blank at the key's end is no part of it, and a deleted
        // one goes.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.csv");
        let text = b"\nM\xfcller ,1\na,1\nM\xfcller,2\ngone\xf6,1\nM\xfcller,3\ngone\xf6\ncaf\xef\xbf\xbd,1\ncaf\xef\xbf\xbd,2\n";
        fs::write(&p, text).unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let left = b"\nM\xfcller,3\na,1\ncaf\xef\xbf\xbd,2\n";
        assert_eq!(fs::read(&p).unwrap(), left);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn a_loose_scrub_keeps_all_lines_of_keys_that_read_alike_also_deleted_and_compressed() {
        // The second spelling comes after two lines of the first, which stay too, as do the deletion of
        // one of them and a deletion written with U+FFFD itself. Another key beside them is compacted.
        let text =
            b"\ncaf\xe9,0\ncaf\xe9,1\nb,1\ncaf\xe8,2\ncaf\xe9\nM\xfc,1\nM\xef\xbf\xbd\nb,2\n";
        let left = b"\ncaf\xe9,0\ncaf\xe9,1\nb,2\ncaf\xe8,2\ncaf\xe9\nM\xfc,1\nM\xef\xbf\xbd\n";
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("f.csv");
        fs::write(&plain, text).unwrap();
        assert_eq!(scrub(&plain, &opts()).unwrap(), Outcome::Written);
        assert_eq!(fs::read(&plain).unwrap(), left);
        assert_eq!(scrub(&plain, &opts()).unwrap(), Outcome::Unchanged);
        // Compressed, in two members.
        let gz = dir.path().join("f.csv.gz");
        let member = |data| crate::codec::encode_member(crate::name::Codec::Gzip, data).unwrap();
        fs::write(&gz, [member(&text[..24]), member(&text[24..])].concat()).unwrap();
        assert_eq!(scrub(&gz, &opts()).unwrap(), Outcome::Written);
        let mut got = Vec::new();
        let written = fs::read(&gz).unwrap();
        std::io::Read::read_to_end(
            &mut flate2::read::MultiGzDecoder::new(&written[..]),
            &mut got,
        )
        .unwrap();
        assert_eq!(got, left);
    }

    #[test]
    fn a_scrub_of_several_parts_keeps_the_part_in_which_two_keys_read_alike() {
        // A loose file has no parts (§20.2.4). In a store the two keys read as one and the last row
        // counts, so what tells them apart is in the part that the scrub keeps instead of deleting.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let history = b"a\t1\n".repeat(200); // (more than a snapshot takes, or none is made)
        let first = [
            &b"#_rotate_#\tdelete\n"[..],
            &history,
            b"caf\xe9\t1\ncaf\xe8\t2\ncaf\xe9\t3\nM\xfc\t1\nM\xfc\n",
        ]
        .concat();
        fs::write(&p, &first).unwrap();
        fs::write(dir.path().join("s.tsvz.8"), "b\t2\n").unwrap();
        let before = rows(&p);
        assert_eq!(before, [["a", "1"], ["caf\u{fffd}", "3"], ["b", "2"]]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(rows(&p), before);
        let kept = fs::read(dir.path().join("s.tsvz.0.rotated")).unwrap();
        assert_eq!(kept, first);
    }

    #[test]
    fn a_scrub_or_a_clear_that_a_write_overtook_warns_once() {
        // Each of its reads met the damage, and said so.
        for op in [scrub, clear] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "a\t0\n\0\0b\t1\na\t1\n").unwrap();
            let said = Arc::new(Mutex::new(Vec::new()));
            let log = said.clone();
            let mut options = opts();
            options.warnings = Some(Arc::new(move |w: &Warning| {
                log.lock().unwrap().push(w.message.clone())
            }));
            meanwhile(vec![nothing(), unlocked(&p, "w")]);
            assert_eq!(op(&p, &options).unwrap(), Outcome::Written);
            let said = said.lock().unwrap();
            let zeros = said.iter().filter(|m| m.contains("holds zero bytes"));
            assert_eq!(zeros.count(), 1, "{said:?}");
        }
    }

    #[test]
    fn clear_refuses_a_stopped_read() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_on_corruption_#\tstop\na\t1\n\0\0\n").unwrap();
        assert!(matches!(clear(&p, &opts()), Err(Error::Refused(_))));
    }

    /// What a read for a rewrite takes of the file `p` as it is now.
    fn took(p: &Path) -> Took {
        let s = Store::open(p, whole(&opts())).unwrap();
        s.took().unwrap().clone()
    }

    #[test]
    fn a_part_is_rewritten_only_where_others_have_appended_whole_lines_to_it() {
        let gz = |t: &str| codec::encode_member(Codec::Gzip, t.as_bytes()).unwrap();
        let half = gz("b\t2\n")[..9].to_vec();
        for (name, read, now, kept) in [
            ("s.tsvz", b"a\t1\n".to_vec(), b"a\t1\nb\t2\n".to_vec(), true),
            // begun since, with a header
            ("s.tsvz", b"".to_vec(), b"#h\nb\t2\n".to_vec(), false),
            // written anew, at another size or at the same one, and cut
            (
                "s.tsvz",
                b"a\t1\n".to_vec(),
                b"c\t1\nb\t2\n".to_vec(),
                false,
            ),
            ("s.tsvz", b"a\t1\n".to_vec(), b"a\t2\n".to_vec(), false),
            ("s.tsvz", b"a\t1\n".to_vec(), b"a\t".to_vec(), false),
            // a copy of a newer file over it, which has come to where the older one ends
            ("s.tsvz", b"a\t1\n".to_vec(), b"a\t1\n".to_vec(), false),
            // within a line
            ("s.tsvz", b"a\t1\n".to_vec(), b"a\t1\nb\t2".to_vec(), false),
            (
                "s.tsvz",
                b"a\t1\nb".to_vec(),
                b"a\t1\nb\t2\n".to_vec(),
                false,
            ),
            // whole members; one that is not whole, read so or appended so; half a line in one
            (
                "s.tsvz.gz",
                gz("a\t1\n"),
                [gz("a\t1\n"), gz("b\t2\n")].concat(),
                true,
            ),
            (
                "s.tsvz.gz",
                gz("a\t1\n"),
                [gz("a\t1\n"), half.clone()].concat(),
                false,
            ),
            (
                "s.tsvz.gz",
                gz("a\t1\n"),
                [gz("a\t1\n"), gz("b\t2\n"), half.clone()].concat(),
                false,
            ),
            ("s.tsvz.gz", half.clone(), gz("b\t2\n"), false),
            (
                "s.tsvz.gz",
                gz("a\t1\n"),
                [gz("a\t1\n"), gz("b\t2")].concat(),
                false,
            ),
            (
                "s.tsvz.gz",
                gz("a\t1\nb"),
                [gz("a\t1\nb"), gz("\t2\n")].concat(),
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, &read).unwrap();
            let mut took = took(&p);
            fs::write(&p, &now).unwrap();
            if now == read {
                took.stamp.mtime -= 1;
            } else {
                // (within one tick of the clock that file times are taken from, too)
                took.stamp = Stamp {
                    size: read.len() as u64,
                    ..stamp(&p).unwrap()
                };
            }
            let keep = |keep| How {
                keep,
                ..How::default()
            };
            let refused = rewrite(&p, given(&p, "x\n"), &took, keep(false)).unwrap();
            assert_eq!(refused, None, "{name}: {now:?}");
            assert_eq!(fs::read(&p).unwrap(), now);
            let done = rewrite(&p, given(&p, "x\n"), &took, keep(true)).unwrap();
            assert_eq!(done, kept.then_some(true), "{name}: {now:?}");
            let rest = now.get(read.len()..).unwrap_or_default();
            let rest = [&given(&p, "x\n").bytes, rest].concat();
            assert_eq!(fs::read(&p).unwrap(), if kept { rest } else { now });
        }
    }

    #[test]
    fn a_rewrite_keeps_what_a_program_without_the_lock_appends_meanwhile() {
        // A `>>` comes just before the first copy is written, once it is there, and once the content is written, before
        // the cut to it: its row was cut off without a word, and since 0.2.13 it had the store read again, until a `scrub` gave up. Now
        // it is moved up, whatever became of the length.
        let dir = tempfile::tempdir().unwrap();
        let old = |n: usize| "k\told\nk\tolder\n".repeat(n);
        for name in ["s.tsvz", "s.tsvz.gz", "s.tsv.gz"] {
            let p = dir.path().join(name);
            for (n, rows) in [(1, 1), (1, 3), (1, 900), (900, 1), (900, 900)] {
                let new: String = (0..rows).map(|i| format!("k{i}\t{i}\n")).collect();
                for step in ["looked", "copied", "written"] {
                    fs::write(&p, bytes_of(name, &old(n))).unwrap();
                    let row = bytes_of(name, "b\t3\n");
                    let (came, act) = (
                        std::rc::Rc::new(std::cell::Cell::new(false)),
                        unlocked(&p, &row),
                    );
                    let comes = came.clone();
                    at_step(
                        step,
                        Box::new(move || {
                            act();
                            comes.set(true);
                        }),
                    );
                    let read = took(&p);
                    let done = rewrite(&p, given(&p, &new), &read, How::default()).unwrap();
                    assert_eq!(done, Some(true));
                    // (what is in one page has the last step alone)
                    assert!(
                        came.get() || step != "written" && (n, rows) != (900, 900),
                        "{name} {step}"
                    );
                    let row = if came.get() { &row[..] } else { b"" };
                    let left = [&given(&p, &new).bytes, row].concat();
                    assert!(fs::read(&p).unwrap() == left, "{name} {n} {rows} {step}");
                }
            }
        }
        // So a scrub keeps it.
        for (name, left) in [
            ("s.tsvz", "#h\n#_version_#\t1\na\t2\nb\t3\n"),
            ("s.tsv", "#h\na\t2\nb\t3\n"),
        ] {
            let p = dir.path().join(name);
            fs::write(&p, format!("#h\n{}a\t2\n", "a\t1\n".repeat(9))).unwrap();
            within(unlocked(&p, "b\t3\n"));
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
            assert_eq!(fs::read_to_string(&p).unwrap(), left);
        }
    }

    #[test]
    fn a_line_whose_end_comes_during_a_scrub_or_a_clear_is_whole_after_it() {
        // A program whose output is written in blocks ends most of them within a line. What was there of that line was dropped, and what came
        // next was a line that nobody wrote.
        let row = "k1\tthe value of its last row\n";
        for (name, n, act) in [
            ("s.tsvz", 1, false),
            ("s.tsvz", 900, false),
            ("s.tsvz", 1, true),
            ("s.tsvz", 900, true),
            ("s.tsv", 5, false),
            ("s.tsv", 900, false),
        ] {
            let old: String = (0..2 * n).map(|i| format!("k{}\t{i}\n", i % n)).collect();
            // (`k`, no key; `k1` alone, which would delete one; a value cut short; the end alone still to come)
            for at in [1, 2, 9, row.len() - 1] {
                let (half, rest) = row.split_at(at);
                for step in ["tried", "looked", "copied", "written", "cuts", "sure", ""] {
                    let what = format!("{name} {n} {act} {at} {step}");
                    let dir = tempfile::tempdir().unwrap();
                    let p = dir.path().join(name);
                    fs::write(&p, old.clone() + half).unwrap();
                    let (came, comes) = (
                        std::rc::Rc::new(std::cell::Cell::new(false)),
                        unlocked(&p, rest),
                    );
                    let (seen, mut comes) = (came.clone(), Some(comes));
                    crate::write::another_program(move |now| {
                        if let Some(comes) = (now == step).then(|| comes.take()).flatten() {
                            comes();
                            seen.set(true);
                        }
                    });
                    let done = if act {
                        clear(&p, &opts())
                    } else {
                        scrub(&p, &opts())
                    };
                    crate::write::another_program(|_| ());
                    assert_eq!(done.unwrap(), Outcome::Written, "{what}");
                    let text = fs::read_to_string(&p).unwrap();
                    let left = if act { 0 } else { n };
                    let end = if came.get() { row } else { half };
                    assert!(
                        text.ends_with(&format!("\n{end}")) || act && text == end,
                        "{what}: {text:?}"
                    );
                    // (so it is whole once its end has come)
                    if !came.get() {
                        unlocked(&p, rest)();
                    }
                    let read = rows(&p);
                    assert_eq!(
                        read.len(),
                        left + usize::from(act || n == 1),
                        "{what}: {read:?}"
                    );
                    let last = read.iter().find(|row| row[0] == "k1").unwrap();
                    assert_eq!(last[1], "the value of its last row", "{what}");
                }
            }
        }
    }

    #[test]
    fn a_half_line_that_ends_behind_a_zero_byte_stays_where_that_is_the_delimiter() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.nsvz");
        let kept = "#_version_#\x001\na\x002\n";
        for (half, stays) in [("k\0", "k\0"), ("k\0v\0", "k\0v\0"), ("\0\0\0", "")] {
            for (act, rows) in [(scrub as fn(&Path, &Options) -> _, kept), (clear, "")] {
                fs::write(&p, format!("a\x001\na\x002\n{half}")).unwrap();
                assert_eq!(act(&p, &opts()).unwrap(), Outcome::Written);
                assert_eq!(fs::read_to_string(&p).unwrap(), format!("{rows}{stays}"));
            }
        }
    }

    #[cfg(feature = "cli")]
    #[test]
    fn a_part_that_a_program_goes_on_appending_to_keeps_its_rows() {
        for name in ["s.tsvz", "s.tsvz.gz", "s.tsvz.zst", "s.tsv", "jobs.tsv"] {
            // (one row, some, and one at each look: then it is not cut, and what is left is passed over)
            for (rows, times) in [(3, 1), (3, 3), (3, usize::MAX), (900, 3), (900, usize::MAX)] {
                let what = format!("{name} {rows} {times}");
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(name);
                let one = name == "jobs.tsv";
                let line = move |k: String, v: &str| k + if one { "" } else { v } + "\n";
                let all = |v: &'static str| (0..rows).map(move |i| line(format!("k{i}"), v));
                let old: String = all("\told").chain(all("\tnew")).collect();
                fs::write(&p, bytes_of(name, &old)).unwrap();
                let (file, came) = (p.clone(), std::rc::Rc::new(std::cell::Cell::new(0)));
                let count = came.clone();
                let row = move |n: usize| bytes_of(name, &line(format!("w{n}"), "\t1"));
                crate::write::another_program(move |at| {
                    let n = count.get();
                    if n < times && ["written", "cuts"].contains(&at) {
                        unlocked(&file, row(n))();
                        count.set(n + 1);
                    }
                });
                let left = if one {
                    let mut keys = |_| Ok(vec![format!("k{}", rows - 1)]);
                    let done = take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
                    assert_eq!(done, Some(LooseDelete::Rewrote), "{what}");
                    rows - 1
                } else {
                    assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written, "{what}");
                    rows
                };
                crate::write::another_program(|_| ());
                let came = came.get();
                assert!(came > 3 || came == times, "{what}: {came}");
                let read = self::rows(&p);
                assert_eq!(read.len(), left + came, "{what}");
                let of = |i: usize| match i.checked_sub(left) {
                    None => line(format!("k{i}"), "\tnew"),
                    Some(n) => line(format!("w{n}"), "\t1"),
                };
                let same = |(i, row): (usize, &Vec<String>)| row.join("\t") + "\n" == of(i);
                assert!(read.iter().enumerate().all(same), "{what}: {read:?}");
                let text = fs::read(&p).unwrap();
                let odd = |line: &[u8]| {
                    line.is_empty() || line.starts_with(b"#_r") || line.starts_with(b"##")
                };
                let long = text.trim_ascii_end().split(|b| *b == b'\n').any(odd);
                assert!(
                    !long || times == usize::MAX || name.contains("z."),
                    "{what}"
                );
            }
        }
    }

    #[test]
    fn a_store_beside_a_program_that_never_pauses_is_rewritten_but_beside_one_on_another_host() {
        // On a local disk no row is lost, and what is left uncut is passed over until the next scrub.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let old = "a\t1\na\t2\n".repeat(9);
        fs::write(&p, &old).unwrap();
        let beside = |steps: &'static [&'static str]| {
            let (file, count) = (p.clone(), Arc::new(Mutex::new(0)));
            let rows = count.clone();
            crate::write::another_program(move |at| {
                if steps.contains(&at) {
                    let mut n = count.lock().unwrap();
                    unlocked(&file, format!("w{n}\t1\n"))();
                    *n += 1;
                    std::thread::sleep(std::time::Duration::from_micros(50));
                }
            });
            rows
        };
        let rows_of = |n: usize| (0..n).map(|i| format!("w{i}\t1\n")).collect::<String>();
        let came = beside(&["written", "cuts"]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        crate::write::another_program(|_| ());
        let all = "#_version_#\t1\na\t2\n".to_string() + &rows_of(*came.lock().unwrap());
        let left = fs::read_to_string(&p).unwrap();
        let passed = left
            .lines()
            .filter(|line| line.starts_with("#_rewriting_#"));
        assert_eq!(passed.count(), 1);
        assert_eq!(rows(&p).len(), *came.lock().unwrap() + 1);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert!(fs::read_to_string(&p).unwrap() == all);
        // So too on a network mount beside one on this host. Beside one on another, where it could not be cut each time, nothing is written.
        parts::ON_NFS.with(|on| on.set(true));
        fs::write(&p, &old).unwrap();
        let came = beside(&["waits", "cuts"]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        crate::write::another_program(|_| ());
        assert_eq!(rows(&p).len(), *came.lock().unwrap() + 1);
        fs::write(&p, &old).unwrap();
        let came = beside(&["asks"]);
        let e = scrub(&p, &opts()).unwrap_err().to_string();
        assert!(e.contains("kept changing"), "{e}");
        crate::write::another_program(|_| ());
        let rows = rows_of(*came.lock().unwrap());
        assert_eq!(fs::read_to_string(&p).unwrap(), old + &rows);
        // (a `clear` goes on)
        crate::write::another_program(|at| assert!(at != "waits" && at != "asks"));
        assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
        crate::write::another_program(|_| ());
        parts::ON_NFS.with(|on| on.set(false));
    }

    #[test]
    fn a_copy_over_a_part_that_goes_on_while_it_is_rewritten_keeps_its_rows() {
        // `cp` goes on where it was, at the old end, over the first copy of the new content: the cut would take its rows, and what is
        // left of that copy would undo them.
        use std::os::unix::fs::FileExt;
        // (it writes whole pages, and the last keys, which are in what it leaves of that copy)
        let text = |keys: std::ops::Range<usize>, v: &str| {
            let rows: String = keys.map(|i| format!("k{i}\t{v}\n")).collect();
            let end = "#".repeat(4095 - rows.len() % 4096);
            rows + &end + "\n"
        };
        let old = text(0..900, "old") + &text(0..900, "older");
        for n in [3, 700, 1900] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, &old).unwrap();
            let new = 900usize.saturating_sub(n)..n.max(900);
            let more = text(new.clone(), "new");
            let (at, file) = (old.len() as u64, p.clone());
            let goes_on = move || {
                let file = OpenOptions::new().write(true).open(file).unwrap();
                file.write_all_at(more.as_bytes(), at).unwrap();
            };
            at_step("copied", Box::new(goes_on));
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
            let left = rows(&p);
            assert_eq!(left.len(), n.max(900), "{n}");
            for (i, row) in left.iter().enumerate() {
                let value = if new.contains(&i) { "new" } else { "older" };
                assert_eq!(row[..], [format!("k{i}"), value.to_string()], "{n}");
            }
        }
    }

    #[test]
    fn a_part_renamed_away_while_its_lock_is_waited_for_is_not_rewritten() {
        // Another scrub's rotation renames the part (to `.rotated`) between the rewrite's open and
        // its lock: written into, it would change nothing the store reads, and the scrub or clear
        // would say it had.
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\na\t2\n").unwrap();
        let before = took(&p);
        let holder = OpenOptions::new().read(true).write(true).open(&p).unwrap();
        let held = lock::lock(&holder).unwrap();
        let rewriting = {
            let p = p.clone();
            std::thread::spawn(move || {
                let how = How {
                    keep: true,
                    ..How::default()
                };
                rewrite(&p, given(&p, "a\t2\n"), &before, how)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock::waiters_on(&p) == 0 {
            assert!(
                Instant::now() < deadline,
                "the rewrite never waited for the lock"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        unlocked(&p, "b\t3\n")(); // (its new time and length alone do not have it read again)
        let rotated = dir.path().join("s.tsvz.0.rotated");
        fs::rename(&p, &rotated).unwrap();
        drop(held);
        assert_eq!(rewriting.join().unwrap().unwrap(), None);
        assert_eq!(fs::read_to_string(&rotated).unwrap(), "a\t1\na\t2\nb\t3\n");
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_loose_delete_waiting_for_the_lock_while_the_file_is_cleared_writes_no_key_alone() {
        // The file had two columns when the delete came; a clear lands before it gets the lock. A key
        // alone, written to the file as it is now, with no keyed line, would be a row of one column.
        // The delete counts the columns under the lock, and finds none.
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "a\t1\nb\t2\n").unwrap();
        let holder = OpenOptions::new().read(true).write(true).open(&p).unwrap();
        let held = lock::lock(&holder).unwrap();
        let deleting = {
            let p = p.clone();
            std::thread::spawn(move || delete(&p, &opts(), "a"))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock::waiters_on(&p) == 0 {
            assert!(
                Instant::now() < deadline,
                "the delete never waited for the lock"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        fs::write(&p, "").unwrap(); // the clear
        drop(held);
        assert_eq!(deleting.join().unwrap().unwrap(), LooseDelete::Nothing);
        assert_eq!(fs::read_to_string(&p).unwrap(), "");
    }

    /// `delete KEY` in the loose file `p`.
    #[cfg(feature = "cli")]
    fn delete(p: &Path, options: &Options, key: &str) -> Result<LooseDelete, Error> {
        delete_loose(p, options, &[key.to_string()])
    }

    /// Queue what another process does at each step of the next scrub, clear or loose delete in this thread.
    fn meanwhile(acts: Vec<Box<dyn FnOnce()>>) {
        BETWEEN.with(|b| *b.borrow_mut() = acts.into());
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_pop_in_a_file_that_has_two_columns_by_now_writes_nothing() {
        // `pop` found one column, where it asks for the row's lines to go; another program then wrote
        // the file anew with two, or removed it: a deletion appended for the row named before would
        // take one that nobody was given.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        let pop = || {
            let mut keys = |_| Ok(vec!["k".to_string()]);
            take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap()
        };
        fs::write(&p, "k\t1\n").unwrap();
        assert_eq!(pop(), None);
        assert_eq!(fs::read(&p).unwrap(), b"k\t1\n");
        fs::remove_file(&p).unwrap();
        assert_eq!(pop(), None);
        assert!(!p.exists());
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_pop_does_not_take_a_row_that_came_once_it_had_read_its_own() {
        // Between the read that gives a `pop` its row and the one that its rewrite is planned from another program
        // appended a line of the same key: it went with the row, and was printed by nobody. (And up to 0.2.15 each row that came had it begin again.)
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "k\nm\n").unwrap();
        let mut ends = Vec::new();
        let mut keys = |end| {
            ends.push(end);
            unlocked(&p, "k\t2\n")();
            Ok(vec!["k".to_string()])
        };
        let done = take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
        assert_eq!(done, Some(LooseDelete::Rewrote));
        assert_eq!(ends, [4]);
        assert_eq!(rows(&p), [vec!["m"], vec!["k", "2"]]);
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_pop_goes_as_far_as_the_list_was_whole_and_ends_whatever_a_program_appends() {
        // A program that writes the line end first leaves the list within a line at every look: no try is made again for what comes behind that. (In a unit
        // test no lease is asked for, as on a share: a last line without its end is a job at once, and one that goes on just then is looked at again.)
        let dir = tempfile::tempdir().unwrap();
        let run = |begun: &str, then: &str, key: &str| {
            let p = dir.path().join("s.tsv");
            fs::write(&p, begun).unwrap();
            let (mut ends, mut then) = (Vec::new(), Some(unlocked(&p, then)));
            let mut keys = |end| {
                ends.push(end);
                then.take().into_iter().for_each(|act| act());
                Ok(vec![key.to_string()])
            };
            let done = take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
            assert_eq!(done, Some(LooseDelete::Rewrote));
            (ends, fs::read_to_string(&p).unwrap())
        };
        let left = "job1\n\njob3".to_string();
        assert_eq!(run("job1\njob2", "\njob3", "job2"), (vec![9], left));
        assert_eq!(
            run("job1\njo", "b2\n", "job1"),
            (vec![7, 10], "job2\n".into())
        );
        // (one that goes on under each of three tries was refused, exit 1: at the second one it is left to its program)
        let (p, mut more) = (dir.path().join("s.tsv"), 3);
        crate::write::another_program(move |at| {
            if at == "settles" && more > 0 {
                more -= 1;
                unlocked(&p, "b")();
            }
        });
        let done = run("job1\njo", "", "job1");
        crate::write::another_program(|_| ());
        assert_eq!(done, (vec![7, 5], "jobbb".into()));
    }

    #[test]
    #[cfg(all(feature = "cli", target_os = "linux"))]
    fn a_pop_leaves_a_last_line_without_its_end_to_a_program_that_has_the_list_open() {
        // Each `popitem` waited 10 ms for it, and four workers took a third of the jobs that a shell added with `printf '\njob'`; a program that paused longer had the front of a job
        // given. It is a job where nobody else has the list open, or where no line in front of it is one to take.
        let _quiet = crate::lock::quiet(); // (a child has it open too)
        crate::parts::LEASES.with(|leases| leases.set(true));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        for (open, key, ends, left) in [
            (true, "job1", &[5][..], "jo"),
            (true, "jo", &[5], "job1\n"),
            (true, "job1 jo", &[5], ""), // (it stayed, and the `delete` exited 0)
            (false, "job1", &[7], "jo"),
            (false, "jo", &[7], "job1\n"),
        ] {
            fs::write(&p, "job1\njo").unwrap();
            std::thread::sleep(JUST_WRITTEN * 2); // (one that nobody has open is a job once it is still)
            let _open = open.then(|| File::open(&p).unwrap());
            let mut seen = Vec::new();
            let mut keys = |end| {
                seen.push(end);
                Ok(key.split(' ').map(str::to_string).collect())
            };
            take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
            assert_eq!(seen, ends, "{open} {key}");
            assert_eq!(fs::read_to_string(&p).unwrap(), left, "{open} {key}");
        }
        crate::parts::LEASES.with(|leases| leases.set(false));
    }

    #[test]
    #[cfg(all(feature = "cli", target_os = "linux"))]
    fn where_the_system_gives_no_lease_a_last_line_is_left_only_while_there_is_another_job() {
        // (`fs.leases-enable=0`, or another user's file: TSVZ.py's rule since 5.38) The refusal was once taken for a program that has the list open, and the job was
        // left for good.
        crate::parts::LEASES.with(|leases| leases.set(true));
        lock::NO_LEASES.set(true);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "job1\njo").unwrap();
        assert_eq!(
            list_end(&File::open(&p).unwrap(), None, false).unwrap(),
            Some((5, 7))
        );
        fs::write(&p, "jo").unwrap();
        let mut keys = |end| {
            Ok(if end > 0 {
                vec!["jo".to_string()]
            } else {
                Vec::new()
            })
        };
        take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "");
        lock::NO_LEASES.set(false);
        crate::parts::LEASES.with(|leases| leases.set(false));
    }

    #[test]
    #[cfg(all(feature = "cli", target_os = "linux"))]
    fn a_popitem_gives_no_beginning_of_a_job_with_whole_ones_in_front() {
        // The open last line went with the job in front of it, whose name it began with, or was the only one to take; its program went on just then, and the
        // list was gone over once more with whatever stood at its end by then: the beginning of another job.
        crate::parts::LEASES.with(|leases| leases.set(true));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        for (begun, left) in [("job1\njob1", "job1\njob10\njo"), ("job1", "job10\njo")] {
            fs::write(&p, begun).unwrap();
            let _open = File::open(&p).unwrap();
            let mut then = Some(unlocked(&p, "0\njob11\njo"));
            let mut given = None;
            // (as a `popitem`: the last job as far as the list goes)
            let mut keys = |end| {
                let text = fs::read_to_string(&p).unwrap();
                given = text[..end as usize].lines().last().map(str::to_string);
                then.take().into_iter().for_each(|act| act());
                Ok(given.clone().into_iter().collect())
            };
            take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
            assert_eq!(given.as_deref(), Some("job11"), "{begun:?}");
            assert_eq!(fs::read_to_string(&p).unwrap(), left, "{begun:?}");
        }
        crate::parts::LEASES.with(|leases| leases.set(false));
    }

    #[test]
    #[cfg(all(feature = "cli", target_os = "linux"))]
    fn a_last_line_of_another_users_list_is_left_while_there_is_another_job() {
        // No lease of it is ever had, so that a refusal says nothing of who has it open: one look tells. (It takes root, which alone can be another user for a while.)
        // SAFETY: the call only reads.
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "job1\njo").unwrap();
        let file = File::open(&p).unwrap();
        let end = std::thread::spawn(move || {
            crate::parts::LEASES.with(|leases| leases.set(true));
            // SAFETY: the system call changes the user of this thread alone, which ends here (the C library's `seteuid` changes that of every thread).
            let done = unsafe { libc::syscall(libc::SYS_setresuid, -1i64, 65534i64, -1i64) };
            assert_eq!(done, 0);
            let looks = std::rc::Rc::new(std::cell::Cell::new(0));
            let looked = looks.clone();
            crate::write::another_program(move |at| {
                looked.set(looked.get() + usize::from(at == "sized"));
            });
            (list_end(&file, None, false).unwrap(), looks.get())
        });
        assert_eq!(end.join().unwrap(), (Some((5, 7)), 1));
    }

    #[test]
    #[cfg(feature = "cli")]
    fn how_far_a_compressed_job_list_goes_shows_from_its_last_member() {
        // Every member was decoded for it once more: a `popitem` from a list of many small ones took half as much processor time again.
        let member = |text: &str| codec::encode_member(Codec::Gzip, text.as_bytes()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv.gz");
        let many: Vec<u8> = (0..500)
            .flat_map(|i| member(&format!("job{i}\n")))
            .collect();
        let cut = &member("late\n")[..12];
        for (behind, steps) in [(&b""[..], 1..10), (cut, 500..2000)] {
            let all = [&many[..], behind].concat();
            fs::write(&p, &all).unwrap();
            let file = File::open(&p).unwrap();
            let mut end = None;
            let took = codec::tests::steps(|| {
                end = list_end(&file, Some(Codec::Gzip), false).unwrap();
            });
            assert_eq!(end.unwrap().0, many.len() as u64);
            assert!(steps.contains(&took), "{}: {took}", behind.len());
        }
        // The rest of a block comes just after the size was asked for: the list never ends within that block, whose jobs would be gone.
        let (one, two) = many.split_at(many.len() - 12);
        fs::write(&p, one).unwrap();
        let (file, mut rest) = (p.clone(), Some(two.to_vec()));
        crate::write::another_program(move |at| {
            if at == "sized" {
                let rest = rest.take();
                rest.into_iter().for_each(|rest| unlocked(&file, rest)());
            }
        });
        let end = list_end(&File::open(&p).unwrap(), Some(Codec::Gzip), false).unwrap();
        crate::write::another_program(|_| ());
        assert_eq!(end.unwrap().0, many.len() as u64);
    }

    #[test]
    #[cfg(all(feature = "cli", target_os = "linux"))]
    fn a_compressed_job_list_goes_no_further_than_a_lines_end_while_more_comes() {
        // bgzip, pbzip2 and pzstd end a member anywhere, within a line too: a `popitem` that came between two of them gave the front of a job for a job.
        let member = |text: &str| codec::encode_member(Codec::Gzip, text.as_bytes()).unwrap();
        let comes = |p: &Path, bytes: &[u8]| {
            use std::io::Write;
            let mut file = OpenOptions::new().append(true).open(p).unwrap();
            file.write_all(bytes).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv.gz");
        let end = || {
            let end = list_end(&File::open(&p).unwrap(), Some(Codec::Gzip), false).unwrap();
            end.map(|(end, _)| end)
        };
        let len = || fs::metadata(&p).unwrap().len();
        // (a line that nobody ends counts as it is, as of `printf 'a\nb' | gzip > list.gz`; and where no lease is asked for, as on a share, at once)
        let begun = member("job0\njob");
        fs::write(&p, &begun).unwrap();
        crate::write::another_program(|at| assert_ne!(at, "held"));
        assert_eq!(end(), Some(len()));
        crate::write::another_program(|_| ());
        crate::parts::LEASES.with(|leases| leases.set(true));
        let _open = File::open(&p).unwrap();
        assert_eq!(end(), Some(len()));
        // The rest of the line comes while it is waited for.
        let (file, mut rest) = (p.clone(), Some(member("2\n")));
        crate::write::another_program(move |at| {
            if at == "held" {
                rest.take().into_iter().for_each(|rest| comes(&file, &rest));
            }
        });
        let got = end();
        crate::write::another_program(|_| ());
        assert!(len() > begun.len() as u64);
        assert_eq!(got, Some(len()));
        // What comes begins with a line end, as of `printf "\njob3" | gzip -c >>`: a line ends where the file was read to.
        fs::write(&p, &begun).unwrap();
        let (file, next) = (p.clone(), member("\njob3"));
        crate::write::another_program(move |at| {
            if at == "held" {
                comes(&file, &next);
            }
        });
        let got = end();
        crate::write::another_program(|_| ());
        assert_eq!(got, Some(begun.len() as u64));
        // A program that goes on within the line is waited for 1 s, and then nothing is taken.
        fs::write(&p, &begun).unwrap();
        let (file, more) = (p.clone(), member("x"));
        crate::write::another_program(move |at| {
            if at == "held" {
                comes(&file, &more);
            }
        });
        let start = Instant::now();
        let mut keys = |_| Ok(vec!["job0".to_string()]);
        let done = take_out(&p, &opts(), &mut false, &mut keys, &|_| ());
        crate::write::another_program(|_| ());
        let err = done.unwrap_err().to_string();
        assert!(err.contains("kept changing"), "{err}");
        assert!(start.elapsed() >= inplace::LONGEST);
        assert!(fs::read(&p).unwrap().starts_with(&begun));
        crate::parts::LEASES.with(|leases| leases.set(false));
    }

    #[test]
    fn a_compressed_part_is_compared_by_the_bytes_that_were_decoded() {
        // Hashed by one read and decoded by another, a part that another rewrite changed in between, and then put
        // back with a row behind it, was compacted from what was never in it.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let was = bytes_of("s.tsvz.gz", "a\t1\nb\t2\n");
        fs::write(&p, &was).unwrap();
        let (q, other) = (p.clone(), bytes_of("s.tsvz.gz", "z\t9\n"));
        crate::store::PACKED.set(Some(Box::new(move || fs::write(q, other).unwrap())));
        let q = p.clone();
        let back = move || {
            let row = bytes_of("s.tsvz.gz", "w\t1\n");
            fs::write(q, [was, row].concat()).unwrap();
        };
        meanwhile(vec![nothing(), Box::new(back)]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(rows(&p), [["a", "1"], ["b", "2"], ["w", "1"]]);
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_loose_delete_that_loses_its_race_backs_the_damaged_file_up_once() {
        // A damaged one-column file whose rewrite is overtaken by another writer's append: that stays, behind what is left, and there is one
        // `.damaged-` copy, of what was rewritten (0.2.1 made one for each attempt, and said the damage twice).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("d.tsv.gz");
        let gz = |t: &str| codec::encode_member(Codec::Gzip, t.as_bytes()).unwrap();
        let mut second = gz(&"b\nc\n".repeat(20));
        let middle = second.len() / 2;
        second[middle] ^= 0xff;
        let begun = [gz("#h\na\n"), second].concat();
        fs::write(&p, &begun).unwrap();
        let q = p.clone();
        let append = move || {
            let mut f = OpenOptions::new().append(true).open(q).unwrap();
            f.write_all(&gz("d\n")).unwrap();
        };
        meanwhile(vec![Box::new(append)]);
        let said = Arc::new(Mutex::new(Vec::new()));
        let hear = said.clone();
        let options = Options {
            warnings: Some(Arc::new(move |w: &Warning| {
                hear.lock().unwrap().push(w.message.clone())
            })),
            ..opts()
        };
        assert_eq!(delete(&p, &options, "a").unwrap(), LooseDelete::Rewrote);
        let copies: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".damaged-"))
            .collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        let kept = said
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.starts_with("kept the bytes"))
            .count();
        assert_eq!(kept, 1, "{:?}", said.lock().unwrap());
        let copy = fs::read(dir.path().join(&copies[0])).unwrap();
        assert!(copy == begun, "what the rewrite went over");
        assert!(fs::read(&p).unwrap().ends_with(&gz("d\n")));
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_loose_delete_waiting_for_the_lock_while_another_writer_appends_still_deletes() {
        // Its deletion goes behind the row that came while it waited.
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        for name in ["s.tsv", "s.tsv.gz"] {
            let p = dir.path().join(name);
            let text = |t: &str| t.as_bytes().to_vec();
            let member = |t: &str| match name.ends_with(".gz") {
                true => {
                    crate::codec::encode_member(crate::name::Codec::Gzip, t.as_bytes()).unwrap()
                }
                false => text(t),
            };
            fs::write(&p, member("a\t1\nb\t2\n")).unwrap();
            let holder = OpenOptions::new().read(true).write(true).open(&p).unwrap();
            let held = lock::lock(&holder).unwrap();
            let deleting = {
                let p = p.clone();
                std::thread::spawn(move || delete(&p, &opts(), "a"))
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while lock::waiters_on(&p) == 0 {
                assert!(Instant::now() < deadline, "{name}: no wait for the lock");
                std::thread::sleep(Duration::from_millis(1));
            }
            OpenOptions::new()
                .append(true)
                .open(&p)
                .unwrap()
                .write_all(&member("c\t3\n"))
                .unwrap();
            drop(held);
            assert_eq!(
                deleting.join().unwrap().unwrap(),
                LooseDelete::Appended(1),
                "{name}"
            );
            // In a compressed file the key alone begins with a newline (an empty line), as every
            // append to one that holds something does.
            let alone = if name.ends_with(".gz") {
                "\na\n"
            } else {
                "a\n"
            };
            let want = ["a\t1\nb\t2\n", "c\t3\n", alone].map(member).concat();
            assert_eq!(fs::read(&p).unwrap(), want, "{name}");
            assert_eq!(
                rows(&p),
                vec![
                    vec!["b".to_string(), "2".into()],
                    vec!["c".to_string(), "3".into()]
                ],
                "{name}"
            );
        }
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_loose_delete_beside_a_writer_that_keeps_appending_is_never_refused_for_it() {
        // Decided from a read before the lock, a delete that each of its three tries found overtaken by
        // an append was once refused (`kept changing`; 2 of 150 beside six writers).
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "a\t1\n").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let appender = {
            let (p, stop) = (p.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut writer = Writer::open(&p).unwrap();
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    let row = crate::write::Record::from_args(&format!("r{n}"), &["1".into()]);
                    writer.append(&[row]).unwrap();
                    n += 1;
                }
                n
            })
        };
        let deleted: Vec<_> = (0..500)
            .map(|i| delete(&p, &opts(), &format!("k{i}")))
            .collect();
        stop.store(true, Ordering::Relaxed);
        let appended = appender.join().unwrap();
        for (i, d) in deleted.into_iter().enumerate() {
            assert_eq!(
                d.unwrap(),
                LooseDelete::Appended(1),
                "{i} of {appended} appends"
            );
        }
    }

    #[test]
    fn scrub_of_a_compressed_part_and_a_loose_file() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("s.tsvz.gz");
        let mut data =
            crate::codec::encode_member(crate::name::Codec::Gzip, b"a\t1\na\t2\n").unwrap();
        data.extend(crate::codec::encode_member(crate::name::Codec::Gzip, b"b\t3\n").unwrap());
        fs::write(&gz, data).unwrap();
        scrub(&gz, &opts()).unwrap();
        assert_eq!(
            rows(&gz),
            vec![
                vec!["a".to_string(), "2".into()],
                vec!["b".to_string(), "3".into()]
            ]
        );
        let tsv = dir.path().join("l.tsv");
        fs::write(&tsv, "#h\na\t1\nb\na\t2\n").unwrap();
        scrub(&tsv, &opts()).unwrap();
        assert_eq!(fs::read_to_string(&tsv).unwrap(), "#h\na\t2\n");
        clear(&tsv, &opts()).unwrap();
        assert_eq!(fs::read_to_string(&tsv).unwrap(), "#h\n");
    }

    #[test]
    fn the_backup_of_a_private_part_is_as_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        let Outcome::Partial { backup: Some(copy) } = scrub(&p, &opts()).unwrap() else {
            panic!("not partial")
        };
        let mode = fs::metadata(&copy).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "backup mode {mode:o} opens a private part to others"
        );
    }

    #[test]
    fn the_backup_keeps_the_part_owner() {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: only root can give a file to another owner");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n").unwrap();
        std::os::unix::fs::chown(&p, Some(65534), Some(65534)).unwrap();
        let Outcome::Partial { backup: Some(copy) } = scrub(&p, &opts()).unwrap() else {
            panic!("not partial")
        };
        let meta = fs::metadata(&copy).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (65534, 65534));
    }

    /// Every file of `dir`: name, bytes, mode and owner.
    fn files_of(dir: &Path) -> Vec<(String, Vec<u8>, u32, u32)> {
        use std::os::unix::fs::MetadataExt;
        let mut all: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                (name, fs::read(e.path()).unwrap(), m.mode(), m.uid())
            })
            .collect();
        all.sort();
        all
    }

    fn give(p: &Path, uid: u32, gid: u32, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::os::unix::fs::chown(p, Some(uid), Some(gid)).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_scrub_never_moves_rows_into_a_part_whose_owner_could_not_read_them() {
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: only root can give files to other owners");
            return;
        }
        // Consecutive ordinals compact in place into .1; sparse ones write a new part .5. Both
        // would belong to uid 12345, who cannot read the private part of uid 65534.
        for (middle, active) in [("s.tsvz.1", "s.tsvz.2"), ("s.tsvz.3", "s.tsvz.8")] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "secret\tB-only\n").unwrap();
            give(&p, 65534, 65534, 0o600);
            let m = dir.path().join(middle);
            fs::write(&m, "x\t1\n").unwrap();
            give(&m, 12345, 12345, 0o644);
            fs::write(dir.path().join(active), "y\t2\n").unwrap();
            let before = files_of(dir.path());
            let err = scrub(&p, &opts()).unwrap_err().to_string();
            assert!(
                err.contains("12345") && err.contains("nothing was written"),
                "{err}"
            );
            assert_eq!(files_of(dir.path()), before, "{middle}");
        }
    }

    #[cfg(all(feature = "cli", target_os = "linux"))]
    #[test]
    fn a_list_s_last_line_without_its_end_is_a_job_once_the_file_is_still() {
        // A job that a program writes in two commands (`printf job >> list; echo "$n" >> list`) was given half, as nobody has the file open between the two.
        parts::LEASES.with(|leases| leases.set(true));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv");
        let written = |text: &str| fs::write(&p, text).unwrap();
        let end = || {
            list_end(&File::open(&p).unwrap(), None, false)
                .unwrap()
                .unwrap()
        };
        // (just written: left where there is a job in front of it; this process can be held up for 30 ms, so once in ten)
        assert!((0..10).any(|_| {
            written("a\nb");
            end() == (2, 3)
        }));
        // (the only job, whose program ends it after 10 ms, while another worker has the list open; a comment in front of it is no job)
        for front in ["", "# jobs\n"] {
            assert!((0..10).any(|_| {
                written(&(front.to_string() + "b"));
                let (_other, mut given) = (File::open(&p).unwrap(), None);
                let mut rest = File::options().append(true).open(&p).unwrap();
                let rest = std::thread::spawn(move || {
                    std::thread::sleep(JUST_WRITTEN / 3);
                    std::io::Write::write_all(&mut rest, b"7\n").unwrap();
                });
                let mut keys = |end| {
                    let text = fs::read_to_string(&p).unwrap();
                    let mut jobs = text[..end as usize].lines().filter(|l| !l.starts_with('#'));
                    given = jobs.next_back().map(str::to_string);
                    Ok(given.clone().into_iter().collect())
                };
                take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
                rest.join().unwrap();
                given.as_deref() == Some("b7") && fs::read_to_string(&p).unwrap() == front
            }));
        }
        written("a\nb");
        std::thread::sleep(JUST_WRITTEN * 2);
        assert_eq!(end(), (3, 3));
        // A line of more than a page is taken as it stands: left, it would go over the old content in several pages, and a kill can cut it short.
        written(&("a\n".to_string() + &"b".repeat(5000)));
        assert_eq!(end(), (5002, 5002));
        // Where no lease tells who has it (another user's file), it is left to its program where there is a job in front of it.
        lock::NO_LEASES.set(true);
        written("a\nb");
        std::thread::sleep(JUST_WRITTEN * 2);
        assert_eq!(end(), (2, 3));
        lock::NO_LEASES.set(false);
        parts::LEASES.with(|leases| leases.set(false));
    }

    #[cfg(all(feature = "cli", target_os = "linux"))]
    #[test]
    fn a_job_that_a_shell_adds_after_the_first_popitem_is_not_joined_to_the_last_line() {
        // ('\n'.join(jobs), and a worker that puts a failed job back with `echo "$job" >> list`) Left for 30 ms behind each write, the last line stayed there while workers
        // took jobs without a pause, and the two were given as one.
        parts::LEASES.with(|leases| leases.set(true));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv");
        fs::write(&p, "a\nb\nc").unwrap();
        let mut keys = |end| {
            let text = fs::read_to_string(&p).unwrap();
            let last = text[..end as usize].lines().next_back();
            Ok(last.map(str::to_string).into_iter().collect())
        };
        take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
        unlocked(&p, "again\n")();
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\nb\nagain\n");
        parts::LEASES.with(|leases| leases.set(false));
    }

    #[cfg(all(feature = "cli", target_os = "linux"))]
    #[test]
    fn a_list_s_wide_last_line_that_was_just_written_sets_no_columns() {
        // Left as the only line it made the list one of two columns: a job of one cell that came next was a deletion, and never given.
        parts::LEASES.with(|leases| leases.set(true));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv");
        fs::write(&p, "a\nb\tx").unwrap();
        let mut keys = |_| Ok(vec!["a".to_string()]);
        take_out(&p, &opts(), &mut false, &mut keys, &|_| ()).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "b\nb\tx");
        parts::LEASES.with(|leases| leases.set(false));
    }

    #[test]
    fn a_part_that_is_another_file_by_the_rewrite_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let [p, last, active] =
            ["s.tsvz", "s.tsvz.1", "s.tsvz.2"].map(|name| dir.path().join(name));
        let open = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode));
        fs::write(&p, "a\tfirst\na\tfirst\n").unwrap();
        fs::write(&last, "b\t1\n").unwrap();
        fs::write(&active, "c\t1\n").unwrap();
        open(&p, 0o600).unwrap();
        open(&last, 0o644).unwrap();
        let (at, other) = (p.clone(), dir.path().join("other"));
        fs::write(&other, "a\t2\n").unwrap();
        open(&other, 0o644).unwrap();
        // (once the parts are read, just before the last of them is locked)
        let put = move || fs::rename(&other, &at).unwrap();
        meanwhile(vec![nothing(), Box::new(put)]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let holds = fs::read_to_string(&last).unwrap();
        assert!(
            !holds.contains("first") && holds.contains("a\t2"),
            "{holds}"
        );
    }

    #[test]
    fn a_part_that_another_scrub_rotated_away_meanwhile_is_read_again() {
        // Two scrubs at once: the other one had renamed a part away as this one asked for its access list, which
        // failed with "No such file or directory".
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_rotate_#\trename\na\t1\na\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.3"), "b\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.8"), "c\t1\n").unwrap();
        let q = p.clone();
        JUDGED.set(Some(Box::new(move || {
            scrub(&q, &opts()).unwrap();
        })));
        scrub(&p, &opts()).unwrap();
        assert_eq!(rows(&p), [["a", "2"], ["b", "1"], ["c", "1"]]);
        let names = files(dir.path());
        assert!(names.contains(&"s.tsvz.3.rotated".to_string()), "{names:?}");
    }

    #[test]
    fn the_others_of_a_new_part_get_no_more_than_a_group_that_is_not_kept() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "").unwrap();
        // The mode of a new part for this one, the new part of the same group (0) or of another (1).
        let new = |mode, other: u32| {
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            let metas = [fs::metadata(&p).unwrap()];
            closed_mode(0o666, &metas, metas[0].gid() + other)
        };
        assert_eq!(new(0o604, 0), 0o604);
        // Its group, which may not read it, counts as others of the new part.
        assert_eq!(new(0o604, 1), 0o600);
        assert_eq!(new(0o646, 1), 0o604);
    }

    #[test]
    fn group_membership_counts_the_primary_group_and_the_others() {
        let root = groups_of(0, 1 << 14).expect("root is known");
        assert_eq!(root[0], 0, "root's primary group first");
        assert!(!root.contains(&4_000_000_000));
        assert_eq!(
            groups_of(4_000_000_000, 1 << 14),
            None,
            "a user the system does not know"
        );
        // A member listed in /etc/group whose primary group is another one, if any.
        let users: std::collections::HashMap<String, (u32, u32)> =
            fs::read_to_string("/etc/passwd")
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    let f: Vec<&str> = l.split(':').collect();
                    Some((
                        f.first()?.to_string(),
                        (f.get(2)?.parse().ok()?, f.get(3)?.parse().ok()?),
                    ))
                })
                .collect();
        let other = fs::read_to_string("/etc/group")
            .unwrap_or_default()
            .lines()
            .find_map(|l| {
                let f: Vec<&str> = l.split(':').collect();
                let gid: u32 = f.get(2)?.parse().ok()?;
                f.get(3)?.split(',').find_map(|m| {
                    let &(uid, primary) = users.get(m)?;
                    (primary != gid).then_some((uid, gid))
                })
            });
        if let Some((uid, gid)) = other {
            let groups = groups_of(uid, 1 << 14).unwrap();
            assert!(groups.contains(&gid), "uid {uid}, group {gid}");
        }
    }

    #[test]
    fn a_new_part_s_owner_is_judged_before_any_row_is_in_it() {
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: only root can give files to other owners");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "secret\tB-only\n").unwrap();
        give(&p, 65534, 65534, 0o600);
        let m = dir.path().join("s.tsvz.3");
        fs::write(&m, "x\t1\n").unwrap();
        give(&m, 12345, 12345, 0o644);
        fs::write(dir.path().join("s.tsvz.8"), "y\t2\n").unwrap();
        assert!(scrub(&p, &opts()).is_err());
        let checked: Vec<u64> = OWNERS_CHECKED
            .lock()
            .unwrap()
            .iter()
            .filter(|(tmp, _)| tmp.starts_with(dir.path()))
            .map(|(_, len)| *len)
            .collect();
        assert_eq!(checked, [0], "the file uid 12345 owned held no row yet");
    }

    #[test]
    fn a_users_groups_are_found_however_long_their_entry() {
        // A buffer too small for the entry (ERANGE) is grown, not taken for an unknown user.
        let groups = groups_of(0, 8).expect("root is known");
        assert!(groups.contains(&0), "{groups:?}");
        assert_eq!(groups_of(4_000_000_000, 8), None);
    }

    #[test]
    fn two_snapshots_of_one_process_never_share_a_temporary_name() {
        let store = Path::new("/d/s.tsvz");
        let target = Path::new("/d/s.tsvz.5.gz");
        let a = snapshot_temp(store, target, Some("gz"));
        let b = snapshot_temp(store, target, Some("gz"));
        assert_ne!(a, b);
        assert!(a.to_string_lossy().ends_with(".tsvz.gz"), "{}", a.display());
    }

    #[test]
    fn a_snapshot_never_removes_a_file_it_did_not_make() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = dir.path().join("s.snapshot-x.tsvz");
        fs::write(&theirs, "another scrub's\n").unwrap();
        let like = File::open(&theirs).unwrap();
        assert!(new_snapshot(&theirs, &like).is_err());
        assert_eq!(fs::read(&theirs).unwrap(), b"another scrub's\n");
    }

    #[test]
    fn a_part_that_stays_missing_is_reported_by_name() {
        // A numbered part that is a dangling link: every attempt finds it missing, and the
        // scrub says so, naming it, rather than that the store kept changing.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("nowhere"), dir.path().join("s.tsvz.1"))
            .unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "b\t2\n").unwrap();
        let err = scrub(&p, &opts()).unwrap_err().to_string();
        assert!(
            err.contains("s.tsvz.1") && !err.contains("kept changing"),
            "{err}"
        );
    }

    #[test]
    fn a_part_another_scrub_rotated_already_counts_as_rotated() {
        for action in ["delete", "rename"] {
            let dir = tempfile::tempdir().unwrap();
            let gone = dir.path().join("s.tsvz.1");
            let here = dir.path().join("s.tsvz.2");
            fs::write(&here, "a\t1\n").unwrap();
            let parts = [
                parts::Part {
                    path: gone,
                    ordinal: Some("1".into()),
                    codec: None,
                },
                parts::Part {
                    path: here.clone(),
                    ordinal: Some("2".into()),
                    codec: None,
                },
            ];
            rotate(Path::new("s.tsvz"), &parts, action, &opts()).unwrap();
            assert!(!here.exists(), "{action}");
        }
    }

    #[test]
    fn a_part_gone_under_a_scrub_means_the_parts_changed() {
        let dir = tempfile::tempdir().unwrap();
        let gone_part = parts::Part {
            path: dir.path().join("s.tsvz.1"),
            ordinal: Some("1".into()),
            codec: None,
        };
        let err = metas(&[gone_part]).unwrap_err();
        assert!(gone(&err), "{err}");
        assert!(!gone(&Error::Refused("no".into())));
    }

    #[test]
    fn a_scrub_moves_rows_into_a_part_whose_owner_could_read_them() {
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: only root can give files to other owners");
            return;
        }
        // Part 0 belongs to uid 12345 but its group, nobody's own, may read it: nobody, who
        // owns the part the rows go to, could read them before.
        for (middle, active) in [("s.tsvz.1", "s.tsvz.2"), ("s.tsvz.3", "s.tsvz.8")] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "shared\tby group\n").unwrap();
            give(&p, 12345, 65534, 0o640);
            let m = dir.path().join(middle);
            fs::write(&m, "x\t1\n").unwrap();
            give(&m, 65534, 65534, 0o644);
            fs::write(dir.path().join(active), "y\t2\n").unwrap();
            assert!(
                matches!(scrub(&p, &opts()), Ok(Outcome::Written)),
                "{middle}"
            );
        }
    }

    #[test]
    fn the_backup_never_carries_special_execute_or_shared_write_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o6777)).unwrap();
        let Outcome::Partial { backup: Some(copy) } = scrub(&p, &opts()).unwrap() else {
            panic!("not partial")
        };
        let mode = fs::metadata(&copy).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode & 0o7133,
            0,
            "backup mode {mode:o} has setuid, setgid, sticky, execute or shared write bits"
        );
    }

    #[test]
    fn clear_never_reads_past_an_unreadable_part() {
        // Tombstones for the keys a partial read saw would miss the unread part's keys.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        std::os::unix::fs::symlink("s.tsvz.1", dir.path().join("s.tsvz.1")).unwrap();
        let last = dir.path().join("s.tsvz.2");
        fs::write(&last, "b\t2\n").unwrap();
        let skipping = Options {
            skip_unreadable: true,
            ..opts()
        };
        assert!(matches!(clear(&p, &skipping), Err(Error::Io { .. })));
        assert_eq!(fs::read_to_string(&last).unwrap(), "b\t2\n");
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn scrub_of_a_multipart_store_compacts_the_parts_before_the_active_one_into_the_last() {
        // The conformance store of 20.2-scrub-of-a-multipart-store: part 0 is compacted in place.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#hdr\n#_defaults_#\td1\td2\na\t1\na\t3\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "b\t2\na\n").unwrap();
        let before = rows(&p);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(
            files(dir.path()),
            ["s.tsvz", "s.tsvz.1"],
            "no new part, nothing left over"
        );
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "#hdr\n#_version_#\t1\n#_defaults_#\td1\td2\na\t3\td2\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap(),
            "b\t2\na\n"
        );
        assert_eq!(rows(&p), before);
        // Appends still go to the active part, after the compacted one.
        crate::Writer::open(&p)
            .unwrap()
            .append(&[crate::Record::Data {
                key: "a".into(),
                values: vec!["9".into()],
            }])
            .unwrap();
        assert_eq!(rows(&p), [["b", "2", "d2"], ["a", "9", "d2"]]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn the_rotate_marker_renames_deletes_or_keeps_the_parts_a_snapshot_part_holds() {
        // An ordinal fits between .3 and the active .8: the snapshot is the new part .5, in the
        // codec of the part before it, holding every row of the parts before it.
        let cases = [
            (
                "rename",
                &[
                    "s.tsvz.0.rotated",
                    "s.tsvz.3.rotated.gz",
                    "s.tsvz.5.gz",
                    "s.tsvz.8",
                ][..],
            ),
            ("delete", &["s.tsvz.5.gz", "s.tsvz.8"][..]),
            (
                "keep",
                &["s.tsvz", "s.tsvz.3.gz", "s.tsvz.5.gz", "s.tsvz.8"][..],
            ),
        ];
        for (action, left) in cases {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, format!("#_rotate_#\t{action}\na\t1\n")).unwrap();
            let gz = crate::codec::encode_member(crate::name::Codec::Gzip, b"b\t2\n").unwrap();
            fs::write(dir.path().join("s.tsvz.3.gz"), gz).unwrap();
            fs::write(dir.path().join("s.tsvz.8"), "c\t3\na\n").unwrap();
            let before = rows(&p);
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written, "{action}");
            assert_eq!(files(dir.path()), left, "{action}");
            assert_eq!(rows(&p), before, "{action}");
            let gz = fs::read(dir.path().join("s.tsvz.5.gz")).unwrap();
            assert_eq!(&gz[..2], b"\x1f\x8b", "{action}");
            let alone = Store::open(dir.path().join("s.tsvz.5.gz"), opts()).unwrap();
            let keys: Vec<&str> = alone.iter().map(|(k, _)| k).collect();
            assert_eq!(keys, ["a", "b"], "{action}");
        }
    }

    #[test]
    fn scrub_refuses_a_prefix_it_cannot_snapshot_faithfully() {
        for (prefix, why) in [
            ("#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n", "read whole"),
            ("#_checksum_crc32_#\na\t1\n", "checksum"),
            ("#_checksum_sha512_#\na\t1\n", "checksum"), // (which TSVZ.py checks)
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, prefix).unwrap();
            fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
            match scrub(&p, &opts()) {
                Err(Error::Refused(message)) => assert!(message.contains(why), "{message}"),
                other => panic!("{why}: {other:?}"),
            }
            assert_eq!(files(dir.path()), ["s.tsvz", "s.tsvz.1"], "{why}");
            assert_eq!(fs::read_to_string(&p).unwrap(), prefix);
        }
        // A part that can be looked at and not read is an error, and nothing is written either.
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads every file");
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let shut = dir.path().join("s.tsvz.1");
        fs::write(&shut, "x\t9\n").unwrap();
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).unwrap();
        fs::write(dir.path().join("s.tsvz.4"), "b\t2\n").unwrap();
        assert!(matches!(scrub(&p, &opts()), Err(Error::Io { .. })));
        assert_eq!(files(dir.path()), ["s.tsvz", "s.tsvz.1", "s.tsvz.4"]);
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\t1\n");
    }

    #[test]
    fn narrowing_keeps_the_owner_able_to_rewrite_and_others_no_freer() {
        use std::os::unix::fs::PermissionsExt;
        // The part compacted into holds every prefix part's rows: no one but its owner may read
        // or write them more than before; its owner keeps reading and writing it (to rewrite it,
        // and to scrub again), even when old parts were made read-only.
        for (part0, target, after) in [
            (0o444, 0o664, 0o644),
            (0o644, 0o666, 0o644),
            (0o600, 0o644, 0o600),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "a\t1\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(part0)).unwrap();
            let t = dir.path().join("s.tsvz.1");
            fs::write(&t, "a\t2\nb\t3\n").unwrap();
            fs::set_permissions(&t, fs::Permissions::from_mode(target)).unwrap();
            fs::write(dir.path().join("s.tsvz.2"), "c\t3\n").unwrap();
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
            let mode = fs::metadata(&t).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, after, "{part0:o} + {target:o} -> {mode:o}");
        }
    }

    #[test]
    fn a_row_that_comes_to_the_part_that_others_are_compacted_into_stays() {
        // From a program that listed the parts before the last one was begun.
        let dir = tempfile::tempdir().unwrap();
        let (p, one) = (dir.path().join("s.tsvz"), dir.path().join("s.tsvz.1"));
        fs::write(&p, "a\t1\nd\t1\n").unwrap();
        fs::write(&one, "a\t2\nb\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "c\t3\n").unwrap();
        meanwhile(vec![nothing(), unlocked(&one, "a\nb\t2\n"), nothing()]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(BETWEEN.with(|b| b.take().len()), 1, "one read");
        let row = |k: &str, v: &str| vec![k.to_string(), v.to_string()];
        assert_eq!(rows(&p), [row("d", "1"), row("b", "2"), row("c", "3")]);
    }

    #[test]
    fn a_compacted_part_stays_as_narrow_as_its_rows_ask() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // A part that holds a private part's row stays private.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let one = dir.path().join("s.tsvz.1");
        fs::write(&p, "secret\t1\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&one, "b\t2\n").unwrap();
        fs::set_permissions(&one, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "c\t3\n").unwrap();
        let q = p.clone();
        let another = move || {
            let rest = BETWEEN.with(|b| std::mem::take(&mut *b.borrow_mut()));
            assert_eq!(scrub(&q, &opts()).unwrap(), Outcome::Written);
            BETWEEN.with(|b| *b.borrow_mut() = rest);
        };
        let seen = std::rc::Rc::new(std::cell::Cell::new(0));
        let (at, tell) = (one.clone(), seen.clone());
        let look = move || {
            assert!(fs::read_to_string(&at).unwrap().contains("secret"));
            tell.set(fs::metadata(&at).unwrap().permissions().mode() & 0o777);
        };
        meanwhile(vec![Box::new(|| {}), Box::new(another), Box::new(look)]);
        scrub(&p, &opts()).unwrap();
        assert_eq!(seen.get(), 0o600, "with the row of a private part in it");
        assert_eq!(mode(&one), 0o600);
    }

    #[test]
    fn a_rewrite_that_comes_to_nothing_leaves_the_part_as_open_as_it_was() {
        // Here since a program without the lock cuts it in the middle.
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let (p, one) = (dir.path().join("s.tsvz"), dir.path().join("s.tsvz.1"));
        fs::write(&p, "secret\t1\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        let part = |path: &Path, ordinal: Option<&str>| parts::Part {
            path: path.to_path_buf(),
            ordinal: ordinal.map(str::to_string),
            codec: None,
        };
        let rows_of = [part(&p, None), part(&one, Some("1"))];
        for (cut, left) in [(true, 0o644), (false, 0o600)] {
            fs::write(&one, "b\t2\nb\t2\n").unwrap();
            fs::set_permissions(&one, fs::Permissions::from_mode(0o644)).unwrap();
            if cut {
                let one = one.clone();
                at_step("looked", Box::new(move || drop(File::create(one))));
            }
            let read = took(&one);
            let how = How {
                rows_of: &rows_of,
                ..How::default()
            };
            let got = rewrite(&one, given(&one, "b\t2\nsecret\t1\n"), &read, how);
            assert_eq!((got.is_err(), mode(&one)), (cut, left), "{got:?}");
        }
    }

    #[test]
    fn a_part_holding_the_rows_of_a_private_part_is_as_private() {
        use std::os::unix::fs::PermissionsExt;
        // Part 0 is private; the part that ends holding its rows is too: the part compacted
        // into (consecutive ordinals), or the new snapshot part (one fits: .5).
        for (second, active, holder) in [("1", "2", "1"), ("2", "8", "5")] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "secret\t1\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
            let open = dir.path().join(format!("s.tsvz.{second}"));
            fs::write(&open, "b\t2\n").unwrap();
            fs::set_permissions(&open, fs::Permissions::from_mode(0o644)).unwrap();
            fs::write(dir.path().join(format!("s.tsvz.{active}")), "c\t3\n").unwrap();
            scrub(&p, &opts()).unwrap();
            let holder = dir.path().join(format!("s.tsvz.{holder}"));
            let mode = fs::metadata(&holder).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "{second}/{active}: mode {:o}",
                mode & 0o777
            );
            assert!(fs::read_to_string(&holder).unwrap().contains("secret"));
        }
    }

    #[test]
    fn a_damaged_prefix_is_backed_up_and_never_deleted() {
        // Recovered damage (a corrupt member under `recover`): `delete` is downgraded to
        // `rename` (§19.5), and a part rewritten in place is copied first, so no damaged byte
        // is destroyed. With a free ordinal (active .5) the snapshot is a new part, .3, and the
        // damaged part is only renamed; with none (active .3), it is compacted into, backed up.
        for (active, snapshot, backup) in [("5", Some("s.tsvz.3"), false), ("3", None, true)] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "#_rotate_#\tdelete\na\t1\n").unwrap();
            let mut bad = crate::codec::encode_member(crate::name::Codec::Gzip, b"b\t2\n").unwrap();
            let n = bad.len();
            bad[n - 8] ^= 1; // a CRC mismatch: corrupt, but what it decoded is used
            fs::write(dir.path().join("s.tsvz.2.gz"), &bad).unwrap();
            fs::write(dir.path().join(format!("s.tsvz.{active}")), "c\t3\n").unwrap();
            let before = rows(&p);
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written, "{active}");
            let names = files(dir.path());
            assert!(names.contains(&"s.tsvz.0.rotated".to_string()), "{names:?}");
            if let Some(part) = snapshot {
                assert!(names.iter().any(|n| n.starts_with(part)), "{names:?}");
                let renamed = dir.path().join("s.tsvz.2.rotated.gz");
                assert_eq!(fs::read(renamed).unwrap(), bad, "kept, renamed");
            }
            let copy = names.iter().find(|n| n.contains(".damaged-"));
            assert_eq!(copy.is_some(), backup, "{names:?}");
            if let Some(copy) = copy {
                assert_eq!(fs::read(dir.path().join(copy)).unwrap(), bad);
            }
            assert_eq!(rows(&p), before, "{active}");
        }
    }

    #[test]
    fn a_healthy_part_is_not_copied_for_the_damage_of_an_earlier_one() {
        // Compacted in place into part 1, whose own bytes alone a rewrite drops: a damaged part before
        // it stays under `keep`, and is renamed under the others. 0.2.10 copied part 1 whichever was
        // damaged and called it damaged, under `keep` once more at every scrub.
        let healthy = "b\t1\nb\t2\n";
        for action in ["keep", "rename", "delete"] {
            for (first, last) in [(true, false), (false, true), (true, true)] {
                let what = format!("{action}, damaged: {first} {last}");
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join("s.tsvz");
                let zeros = |damaged| if damaged { "\0\0z\t9\n" } else { "" };
                let old = format!("#_rotate_#\t{action}\na\t1\n{}", zeros(first));
                let part = format!("{healthy}{}", zeros(last));
                fs::write(&p, &old).unwrap();
                fs::write(dir.path().join("s.tsvz.1"), &part).unwrap();
                fs::write(dir.path().join("s.tsvz.2"), "c\t3\n").unwrap();
                let before = rows(&p);
                let said = Arc::new(Mutex::new(Vec::new()));
                let log = said.clone();
                let mut options = opts();
                options.warnings = Some(Arc::new(move |w: &Warning| {
                    log.lock().unwrap().push(w.message.clone())
                }));
                for _ in 0..2 {
                    scrub(&p, &options).unwrap();
                }
                let names = files(dir.path());
                let copies: Vec<&String> =
                    names.iter().filter(|n| n.contains(".damaged-")).collect();
                assert_eq!(copies.len(), usize::from(last), "{what}: {names:?}");
                for copy in copies {
                    let copy = fs::read_to_string(dir.path().join(copy)).unwrap();
                    assert_eq!(copy, part, "{what}");
                }
                let said = said.lock().unwrap();
                let kept = said
                    .iter()
                    .filter(|m| m.starts_with("kept the bytes"))
                    .count();
                assert_eq!(kept, usize::from(last), "{what}: {said:?}");
                let stays = match action {
                    "keep" => "s.tsvz",
                    _ => "s.tsvz.0.rotated",
                };
                if first || action != "delete" {
                    let stays = fs::read_to_string(dir.path().join(stays)).unwrap();
                    assert_eq!(stays, old, "{what}: its damage in it");
                }
                assert_eq!(rows(&p), before, "{what}");
            }
        }
    }

    #[test]
    fn no_other_file_is_left_after_a_scrub() {
        // Nor a snapshot's temporary file: in place (no ordinal free between .4 and .5), as a
        // new part (.6 between .4 and .9).
        for (active, left) in [
            ("5", &["s.tsvz", "s.tsvz.4", "s.tsvz.5"][..]),
            ("9", &["s.tsvz", "s.tsvz.4", "s.tsvz.6", "s.tsvz.9"][..]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "a\t1\na\t2\n").unwrap();
            scrub(&p, &opts()).unwrap();
            fs::write(dir.path().join("s.tsvz.4"), "b\t2\nb\t3\n").unwrap();
            fs::write(dir.path().join(format!("s.tsvz.{active}")), "c\t3\n").unwrap();
            scrub(&p, &opts()).unwrap();
            assert_eq!(files(dir.path()), left);
        }
    }

    /// An access control list as the system keeps it: whose each entry is (1 the owner, 2 a user, 4 the group, 0x10
    /// the most that users and groups may do, 0x20 all others), what they may do, and the user.
    #[cfg(target_os = "linux")]
    fn acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let entry = |&(kind, may, id): &(u16, u16, u32)| {
            [
                &kind.to_le_bytes()[..],
                &may.to_le_bytes(),
                &id.to_le_bytes(),
            ]
            .concat()
        };
        let entries: Vec<_> = entries.iter().map(entry).collect();
        [vec![2, 0, 0, 0], entries.concat()].concat()
    }

    /// Give the file at `path` the access control list `list`: false where there are none.
    #[cfg(target_os = "linux")]
    fn listed(path: &Path, list: &[u8]) -> bool {
        set_access_list(&File::open(path).unwrap(), Some(list)).is_ok()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_list_that_names_somebody_without_a_number_here_is_known() {
        const NONE: u32 = u32::MAX;
        let rest = [(1, 6, NONE), (4, 4, NONE), (0x10, 4, NONE), (0x20, 0, NONE)];
        for (kind, id, nobody) in [
            (2, 33, false),
            (2, NONE, true),
            (8, 4, false),
            (8, NONE, true),
        ] {
            let list = acl(&[&[(kind, 4, id)][..], &rest].concat());
            assert_eq!(names_nobody(&list), nobody, "{kind} {id}");
        }
        assert!(!names_nobody(&acl(&rest)) && !names_nobody(b""));
    }

    #[test]
    fn a_user_namespace_that_gives_some_no_number_is_known() {
        for (map, all) in [
            ("         0          0 4294967295\n", true),
            ("0 0 1000\n1000 1000 4294966295\n", true),
            ("         0       1000          1\n", false),
            ("0 1000 1\n1 100000 65536\n", false),
            ("", false),
        ] {
            assert_eq!(all_numbered(map), all, "{map}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_scrub_goes_by_the_access_control_lists_of_the_parts() {
        const NONE: u32 = u32::MAX;
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        let list = |user: u32, group: u16| {
            let rest = [(0x10, 4, NONE), (0x20, 0, NONE)];
            acl(&[&[(1, 6, NONE), (2, 4, user), (4, group, NONE)][..], &rest].concat())
        };
        let ours = list(33, 0);
        // A store of one part keeps its list, and a copy of it is its owner's alone.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, b"caf\xe9\t1\n").unwrap();
        if !listed(&p, &ours) {
            eprintln!("skipped: no access control lists here");
            return;
        }
        scrub(&p, &opts()).unwrap();
        let names = files(dir.path());
        let copy = names.iter().find(|n| n.contains(".damaged-")).unwrap();
        assert_eq!(mode(&dir.path().join(copy)), 0o600);
        assert_eq!(access_list(&p).unwrap(), Some(ours.clone()));
        // Of several parts, in a new part, and in the last of the old ones where no number is free. Where their lists or
        // groups differ nothing says who may read all of their rows: they stay as they are.
        for (active, takes) in [("8", "s.tsvz.5"), ("3", "s.tsvz.2")] {
            for (second, alike) in [
                (Some(ours.clone()), true),
                (Some(list(34, 0)), false),
                (Some(list(33, 4)), false),
                (None, false),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let at = |name: &str| dir.path().join(name);
                fs::write(at("s.tsvz"), "a\t1\na\t2\n").unwrap();
                fs::write(at("s.tsvz.2"), "b\t1\nb\t2\n").unwrap();
                fs::write(at(&format!("s.tsvz.{active}")), "c\t3\n").unwrap();
                fs::set_permissions(at("s.tsvz.2"), fs::Permissions::from_mode(0o644)).unwrap();
                assert!(listed(&at("s.tsvz"), &ours));
                assert!(second.is_none_or(|list| listed(&at("s.tsvz.2"), &list)));
                let stands = || {
                    let second = at("s.tsvz.2");
                    let (list, text) = (access_list(&second).unwrap(), fs::read(&second).unwrap());
                    (files(dir.path()), mode(&second), list, text)
                };
                let was = stands();
                let done = scrub(&at("s.tsvz"), &opts());
                if alike {
                    done.unwrap();
                    assert_eq!(access_list(&at(takes)).unwrap(), Some(ours.clone()));
                    assert_eq!(mode(&at(takes)), 0o640, "{takes}");
                    continue;
                }
                let e = done.unwrap_err().to_string();
                let two = "s.tsvz.2 do not have the same access control list and group";
                assert!(e.contains(two), "{e}");
                assert!(e.ends_with("nothing was written"), "{e}");
                assert_eq!(stands(), was);
            }
        }
        // Where no part has one, a new part does not take the folder's list for new files.
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let old = "a\t1\n".repeat(20); // (more than a snapshot of it takes)
        for (name, text) in [("s.tsvz", &old[..]), ("s.tsvz.8", "c\t3\n")] {
            fs::write(at(name), text).unwrap();
            fs::set_permissions(at(name), fs::Permissions::from_mode(0o640)).unwrap();
        }
        let folder = std::ffi::CString::new(dir.path().to_str().unwrap()).unwrap();
        // SAFETY: setxattr reads the two names and the list, of the length given.
        let given = unsafe {
            let name = c"system.posix_acl_default".as_ptr();
            libc::setxattr(folder.as_ptr(), name, ours.as_ptr().cast(), ours.len(), 0)
        };
        assert_eq!(given, 0);
        scrub(&at("s.tsvz"), &opts()).unwrap();
        assert_eq!(access_list(&at("s.tsvz.4")).unwrap(), None);
        assert_eq!(mode(&at("s.tsvz.4")), 0o640);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_scrub_by_a_user_outside_the_group_of_the_parts_goes_into_the_last_of_them() {
        // Their one access control list lets this user write them, but a new part could not have their group: the scrub
        // was refused as if their lists differed, each night. The last of them has both, and its owner goes on reading it.
        const NONE: u32 = u32::MAX;
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: only root can give files to other owners");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let rest = [(4, 4, NONE), (0x10, 6, NONE), (0x20, 0, NONE)];
        let list = acl(&[&[(1, 6, NONE), (2, 6, 12345)][..], &rest].concat());
        for (name, text) in [
            ("s.tsvz", "a\t1\na\t2\n"),
            ("s.tsvz.2", "b\t1\nb\t2\n"),
            ("s.tsvz.8", "c\t3\n"),
        ] {
            fs::write(at(name), text).unwrap();
            give(&at(name), 65534, 65534, 0o640);
            if !listed(&at(name), &list) {
                eprintln!("skipped: no access control lists here");
                return;
            }
        }
        // One list and two groups: refused, whoever scrubs, and for that, also where the owner of the last could not read the first.
        std::os::unix::fs::chown(at("s.tsvz"), Some(12345), Some(1)).unwrap();
        let was = files_of(dir.path());
        let e = scrub(&at("s.tsvz"), &opts()).unwrap_err().to_string();
        let two = "s.tsvz.2 do not have the same access control list and group";
        assert!(e.contains(two), "{e}");
        assert_eq!(files_of(dir.path()), was);
        std::os::unix::fs::chown(at("s.tsvz"), Some(65534), Some(65534)).unwrap();
        let p = at("s.tsvz");
        let scrubbed = std::thread::spawn(move || {
            // SAFETY: the system calls themselves, which make this one thread that user (libc's functions would make
            // every thread it).
            let left = unsafe {
                let none = std::ptr::null::<libc::gid_t>();
                [
                    libc::syscall(libc::SYS_setgroups, 0, none),
                    libc::syscall(libc::SYS_setresgid, 12345, 12345, 12345),
                    libc::syscall(libc::SYS_setresuid, 12345, 12345, 12345),
                ]
            };
            assert_eq!(left, [0; 3]);
            scrub(&p, &opts())
        });
        assert_eq!(scrubbed.join().unwrap().unwrap(), Outcome::Written);
        assert_eq!(files(dir.path()), ["s.tsvz", "s.tsvz.2", "s.tsvz.8"]);
        let part = fs::metadata(at("s.tsvz.2")).unwrap();
        assert_eq!((part.uid(), part.gid()), (65534, 65534));
        assert_eq!(access_list(&at("s.tsvz.2")).unwrap(), Some(list));
        let text = fs::read_to_string(at("s.tsvz.2")).unwrap();
        assert!(
            text.contains("a\t2\n") && !text.contains("b\t1\n"),
            "{text}"
        );
        assert_eq!(rows(&at("s.tsvz")), [["a", "2"], ["b", "2"], ["c", "3"]]);
    }

    #[test]
    fn clear_in_place_refuses_a_part_that_declares_a_newer_spec_version() {
        // Its active markers cannot be kept for a version this tsvz does not know (§19.8).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let long = "9".repeat(5000);
        for text in [
            "#hdr\n#_version_#\t2\na\tx\n".to_string(),
            "#_version_#\t2\na\tx\n#_version_#\t1\nb\ty\n".to_string(),
            format!("#_version_#\t{long}\na\tx\n"),
        ] {
            fs::write(&p, &text).unwrap();
            let e = clear(&p, &opts()).unwrap_err();
            assert!(matches!(e, Error::Refused(_)), "{e}");
            assert_eq!(fs::read_to_string(&p).unwrap(), text, "nothing written");
            assert!(
                matches!(scrub(&p, &opts()), Err(Error::Refused(_))),
                "nor scrubbed"
            );
        }
        // Several parts are cleared by appending tombstones, not in place.
        fs::write(&p, "#_version_#\t2\na\tx\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "b\ty\n").unwrap();
        assert_eq!(clear(&p, &opts()).unwrap(), Outcome::Written);
        assert!(rows(&p).is_empty());
    }

    #[test]
    fn scrub_refuses_to_rewrite_parts_that_declare_a_newer_spec_version() {
        // This tsvz reads version-2 lines as version 1 (§6.3); a rewrite would make that
        // degraded reading permanent for every reader.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_version_#\t2\na\t1\n").unwrap();
        let e = scrub(&p, &opts()).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        assert!(e.to_string().contains("version 2"), "{e}");
        assert_eq!(fs::read(&p).unwrap(), b"#_version_#\t2\na\t1\n");
        // Declared in the parts to compact, even when set back to 1 later.
        fs::write(dir.path().join("s.tsvz.1"), "#_version_#\t1\nb\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "c\t3\n").unwrap();
        assert!(matches!(scrub(&p, &opts()), Err(Error::Refused(_))));
        assert_eq!(
            fs::read(dir.path().join("s.tsvz.1")).unwrap(),
            b"#_version_#\t1\nb\t2\n"
        );
        // Declared only in the active part, which a scrub never rewrites: compacted.
        fs::write(&p, "a\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "#_version_#\t2\nc\t3\n").unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
    }

    #[test]
    fn every_state_a_rotation_cut_short_can_leave_reads_as_the_store() {
        // The newest earlier part goes first, so what a crash (or a failed unlink) leaves is the
        // oldest parts, read from the start as written, then the compacted part: it must undo
        // what each such prefix leaves live, not only what all of them leave (p1 deletes a).
        // Also: part 0 turns stripping off, so "k " is a key of its own only after it.
        for (p0, p1) in [
            ("a\t1\nb\t2\n", "a\n"),
            ("#_strip_trailing_whites_#\tfalse\n", "k \tv\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, p0).unwrap();
            fs::write(dir.path().join("s.tsvz.1"), p1).unwrap();
            fs::write(dir.path().join("s.tsvz.2"), "c\t3\n").unwrap();
            fs::write(dir.path().join("s.tsvz.3"), "z\t9\n").unwrap();
            let before = rows(&p);
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
            for kept in 0..=2 {
                let state = tempfile::tempdir().unwrap();
                let earlier = ["s.tsvz", "s.tsvz.1"];
                for name in earlier[..kept].iter().chain(&["s.tsvz.2", "s.tsvz.3"]) {
                    fs::copy(dir.path().join(name), state.path().join(name)).unwrap();
                }
                let after = rows(&state.path().join("s.tsvz"));
                assert_eq!(after, before, "{p1:?}: {kept} earlier parts kept");
            }
        }
    }

    #[test]
    fn a_rotation_removes_the_newest_earlier_part_first() {
        let dir = tempfile::tempdir().unwrap();
        let part = |name: &str, ordinal: Option<&str>| parts::Part {
            path: dir.path().join(name),
            ordinal: ordinal.map(String::from),
            codec: None,
        };
        fs::create_dir(dir.path().join("s.tsvz")).unwrap(); // cannot be removed as a file
        fs::write(dir.path().join("s.tsvz.1"), "a\n").unwrap();
        let earlier = [part("s.tsvz", None), part("s.tsvz.1", Some("1"))];
        let store = dir.path().join("s.tsvz");
        assert!(rotate(&store, &earlier, "delete", &opts()).is_err());
        assert!(
            !dir.path().join("s.tsvz.1").exists(),
            "the newest went first"
        );
    }

    #[test]
    fn clear_refuses_a_read_torn_by_a_part_rewritten_under_it() {
        // A part that keeps changing while it is read (an in-place scrub) makes the read torn;
        // tombstones for the keys of that read could leave rows live.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n#_version_#\tx\nb\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "z\t9\n").unwrap();
        crate::store::TORN.with(|t| t.set(crate::store::READS)); // changes on every read
        let e = clear(&p, &opts()).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        assert_eq!(
            fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap(),
            "z\t9\n"
        );
    }

    #[test]
    fn a_key_live_only_after_a_middle_part_is_undone_too() {
        // p1 adds b, p2 deletes it: a rotation cut short after p1 would show b, unless the
        // snapshot part deletes it; the keys of every prefix count, not only the first and all.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let earlier = [
            ("s.tsvz", "#_rotate_#\tdelete\na\t1\n"),
            ("s.tsvz.1", "b\t2\n"),
            ("s.tsvz.2", "b\n"),
        ];
        for (name, text) in earlier {
            fs::write(dir.path().join(name), text).unwrap();
        }
        fs::write(dir.path().join("s.tsvz.8"), "z\t9\n").unwrap();
        let before = rows(&p);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(files(dir.path()), ["s.tsvz.5", "s.tsvz.8"]);
        for kept in 0..=3 {
            let state = tempfile::tempdir().unwrap();
            for (name, text) in &earlier[..kept] {
                fs::write(state.path().join(name), text).unwrap();
            }
            for name in ["s.tsvz.5", "s.tsvz.8"] {
                fs::copy(dir.path().join(name), state.path().join(name)).unwrap();
            }
            assert_eq!(rows(&state.path().join("s.tsvz")), before, "{kept} kept");
        }
    }

    #[test]
    fn scrubbing_again_adds_no_copy() {
        // A snapshot part already holding the whole prefix, no larger than a new one would be:
        // a scrub adds nothing (cron could otherwise add a full copy each time). A part with
        // superseded rows, so that it is larger than a new one, is still compacted.
        for action in ["keep", "rename", "delete"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            let old = "a\t1\n".repeat(80);
            fs::write(&p, format!("#_rotate_#\t{action}\n{old}a\t2\nb\t3\nb\n")).unwrap();
            fs::write(dir.path().join("s.tsvz.ff"), "z\t9\n").unwrap();
            let before = rows(&p);
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written, "{action}");
            let mut outcome = scrub(&p, &opts()).unwrap();
            if outcome == Outcome::Written {
                outcome = scrub(&p, &opts()).unwrap(); // a rotation's restating part shrinks once
            }
            assert_eq!(outcome, Outcome::Unchanged, "{action}");
            let names = files(dir.path());
            let parts = names.iter().filter(|n| !n.contains("rotated")).count();
            assert!(parts <= 3, "{action}: {names:?}");
            assert_eq!(
                scrub(&p, &opts()).unwrap(),
                Outcome::Unchanged,
                "{action}: {names:?}"
            );
            assert_eq!(rows(&p), before, "{action}");
        }
    }

    #[test]
    fn compacting_in_place_for_want_of_an_ordinal_says_so() {
        // Readers that take no lock (TSVZ.py's) can see a part being rewritten in place: the
        // fallback is named, with the way to avoid it; a new snapshot part needs no word.
        for (active, warned) in [("2", true), ("8", false)] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "a\t1\n").unwrap();
            fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
            fs::write(dir.path().join(format!("s.tsvz.{active}")), "c\t3\n").unwrap();
            let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = said.clone();
            let mut options = opts();
            options.warnings = Some(std::sync::Arc::new(move |w: &Warning| {
                log.lock().unwrap().push(w.message.clone())
            }));
            assert_eq!(scrub(&p, &options).unwrap(), Outcome::Written);
            let said = said.lock().unwrap();
            let note = said.iter().find(|m| m.contains("in place"));
            assert_eq!(note.is_some(), warned, "{active}: {said:?}");
            if let Some(note) = note {
                assert!(
                    note.contains("s.tsvz.1") && note.contains("UUIDv7"),
                    "{note}"
                );
            }
        }
    }

    #[test]
    fn a_snapshot_goes_into_a_new_part_when_an_ordinal_fits() {
        // Readers take no lock: the parts they may be reading are never rewritten, the snapshot
        // appears whole under its name (§19.2), or not at all.
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#h\na\t1\nb\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "a\nc\t3\n").unwrap();
        fs::write(dir.path().join("s.tsvz.8"), "z\t9\n").unwrap();
        let kept = |name: &str| {
            let path = dir.path().join(name);
            (fs::metadata(&path).unwrap().ino(), fs::read(&path).unwrap())
        };
        let (zero, two) = (kept("s.tsvz"), kept("s.tsvz.2"));
        let before = rows(&p);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(
            files(dir.path()),
            ["s.tsvz", "s.tsvz.2", "s.tsvz.5", "s.tsvz.8"]
        );
        assert_eq!(
            (kept("s.tsvz"), kept("s.tsvz.2")),
            (zero, two),
            "nothing rewritten"
        );
        assert_eq!(rows(&p), before);
        let alone = Store::open(dir.path().join("s.tsvz.5"), opts()).unwrap();
        assert_eq!(
            trimmed_rows(&alone),
            trimmed_rows(&Store::open_prefix(&p, opts(), 2).unwrap())
        );
        assert_eq!(alone.header(), Some("#h"));
        // After part 0 alone, an ordinal from 1 up: .1 between it and .2. Where nothing in part 0 is to be
        // compacted, nothing is written, whatever is in the part after it (which 0.2.12 read as part 0's,
        // so that it wrote a copy of it).
        for (part0, left) in [
            (
                "a\t0\na\t1\n#a comment that is longer than all that a new part has\n",
                &["s.tsvz", "s.tsvz.1", "s.tsvz.2"][..],
            ),
            ("a\t1\n", &["s.tsvz", "s.tsvz.2"]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, part0).unwrap();
            fs::write(dir.path().join("s.tsvz.2"), "z\t9\n").unwrap();
            let done = scrub(&p, &opts()).unwrap();
            assert_eq!(done == Outcome::Written, left.len() == 3, "{part0:?}");
            assert_eq!(files(dir.path()), left);
            assert_eq!(rows(&p), [["a", "1"], ["z", "9"]]);
        }
    }

    #[test]
    fn a_snapshot_part_that_other_parts_precede_begins_with_the_snapshot_marker() {
        // §19.10.2, after the header comment: a reader that implements §19.10 begins there and
        // reads as one that replays every part does (§19.10.3). `from` is what such a reader
        // reads: the snapshot part (as part 0) and the parts after it.
        let read = |p: &Path| trimmed_rows(&Store::open(p, opts()).unwrap());
        let from = |dir: &Path, snapshot: &str, after: &[&str]| {
            let copy = tempfile::tempdir().unwrap();
            fs::copy(dir.join(snapshot), copy.path().join("s.tsvz")).unwrap();
            for (i, name) in after.iter().enumerate() {
                fs::copy(
                    dir.join(name),
                    copy.path().join(format!("s.tsvz.{}", i + 1)),
                )
                .unwrap();
            }
            read(&copy.path().join("s.tsvz"))
        };
        for (rotate, part0) in [
            ("keep", "#h\na\t1\nb\t2\n"),
            ("rename", "#h\n#_rotate_#\trename\na\t1\nb\t2\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, part0).unwrap();
            fs::write(dir.path().join("s.tsvz.2"), "a\nc\t3\n").unwrap();
            fs::write(dir.path().join("s.tsvz.8"), "z\t9\n").unwrap();
            let before = read(&p);
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written, "{rotate}");
            let snapshot = fs::read_to_string(dir.path().join("s.tsvz.5")).unwrap();
            assert!(
                snapshot.starts_with("#h\n#_snapshot_#\n#_version_#\t1\n"),
                "{rotate}: {snapshot:?}"
            );
            assert_eq!(read(&p), before, "{rotate}");
            assert_eq!(
                from(dir.path(), "s.tsvz.5", &["s.tsvz.8"]),
                before,
                "{rotate}"
            );
            if rotate == "keep" {
                assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged, "run again");
            }
        }
        // Compacted in place into the last of the parts before the active one (no ordinal is free
        // between .1 and .2), which part 0 precedes: marked too.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "a\nb\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "z\t9\n").unwrap();
        let before = read(&p);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let compacted = fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap();
        assert!(
            compacted.starts_with("#_snapshot_#\n#_version_#\t1\n"),
            "{compacted:?}"
        );
        assert_eq!(read(&p), before);
        assert_eq!(from(dir.path(), "s.tsvz.1", &["s.tsvz.2"]), before);
        // With no part before the one compacted (a one-part store, or part 0): TSVZ.py's
        // content, unmarked.
        for others in [&[][..], &["s.tsvz.1"][..]] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, "#h\na\t1\na\t2\n").unwrap();
            for name in others {
                fs::write(dir.path().join(name), "z\t9\n").unwrap();
            }
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
            assert!(
                !fs::read_to_string(&p).unwrap().contains("#_snapshot_#"),
                "{others:?}"
            );
        }
    }

    #[test]
    fn a_scrub_gives_back_no_row_that_a_snapshot_part_no_longer_holds() {
        // A scrub wrote part 5: `a` was deleted in part 2. Then part 2 goes, removed to free space, or
        // rots. Every reader begins at part 5 and has no `a`; the scrub replayed the parts before it, and
        // wrote `a` for good. What it writes must read as before to a reader that replays every part too
        // (`verify`, a reader that knows no snapshot parts). With a free ordinal and without one.
        for rotten in [false, true] {
            for (last, rotate) in [
                ("a", "keep"),
                ("9", "keep"),
                ("a", "rename"),
                ("9", "rename"),
            ] {
                let what = format!("rotten {rotten}, active .{last}, {rotate}");
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join("s.tsvz");
                let at = |name: &str| dir.path().join(name);
                fs::write(&p, "a\t1\nx\t0\n").unwrap();
                fs::write(at("s.tsvz.2"), "a\nb\t2\n").unwrap();
                fs::write(at("s.tsvz.8"), "x\nc\t3\nc\t4\n").unwrap();
                assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written, "{what}");
                let marker = format!("#_rotate_#\t{rotate}\n");
                let text = fs::read_to_string(at("s.tsvz.5")).unwrap();
                fs::write(at("s.tsvz.5"), text + &marker).unwrap();
                if rotten {
                    fs::write(at("s.tsvz.2"), "\0\0\nb\t2\n").unwrap();
                } else {
                    fs::remove_file(at("s.tsvz.2")).unwrap();
                }
                let before = rows(&p);
                assert_eq!(before, [["b", "2"], ["c", "4"]], "{what}");
                scrub(&p, &opts()).unwrap();
                assert_eq!(rows(&p), before, "{what}: once more, nothing to write");
                fs::write(at(&format!("s.tsvz.{last}")), "d\t5\n").unwrap();
                let before = [["b", "2"], ["c", "4"], ["d", "5"]];
                for _ in 0..3 {
                    scrub(&p, &opts()).unwrap();
                    assert_eq!(rows(&p), before, "{what}: {:?}", files(dir.path()));
                    let mut every = opts();
                    every.verify = true;
                    let every = Store::open(&p, every).unwrap();
                    assert_eq!(trimmed_rows(&every).len(), 3, "{what}: every part");
                }
            }
        }
    }

    #[test]
    fn a_scrub_keeps_what_readers_read_where_a_snapshot_part_restates_nothing() {
        // Part 1, which no scrub of this tool wrote, says nothing of part 0's `a` (against §19.10.2), so
        // no reader has it; the new part deletes it for one that replays every part.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        fs::write(
            dir.path().join("s.tsvz.1"),
            "#_snapshot_#\nb\t0\nb\t2\n#c\n".repeat(9),
        )
        .unwrap();
        fs::write(dir.path().join("s.tsvz.5"), "c\t3\n").unwrap();
        let before = rows(&p);
        assert_eq!(before, [["b", "2"], ["c", "3"]]);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let snapshot = fs::read_to_string(dir.path().join("s.tsvz.3")).unwrap();
        assert!(snapshot.contains("\na\n"), "{snapshot:?}");
        assert_eq!(rows(&p), before);
    }

    #[test]
    fn a_snapshot_part_a_scrub_wrote_unmarked_gets_a_marked_copy_once() {
        // 0.1.3 wrote no #_snapshot_#: the part reads as the prefix, but readers would go on
        // replaying the parts before it.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#h\na\t1\nb\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "a\nc\t3\n").unwrap();
        fs::write(dir.path().join("s.tsvz.8"), "z\t9\n").unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let five = dir.path().join("s.tsvz.5");
        let unmarked = fs::read_to_string(&five)
            .unwrap()
            .replacen("#_snapshot_#\n", "", 1);
        fs::write(&five, unmarked).unwrap();
        let before = rows(&p);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let added: Vec<String> = files(dir.path())
            .into_iter()
            .filter(|n| !["s.tsvz", "s.tsvz.2", "s.tsvz.5", "s.tsvz.8"].contains(&n.as_str()))
            .collect();
        assert_eq!(added.len(), 1, "{added:?}");
        let copy = fs::read_to_string(dir.path().join(&added[0])).unwrap();
        assert!(copy.starts_with("#h\n#_snapshot_#\n"), "{copy:?}");
        assert_eq!(rows(&p), before);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged, "once");
    }

    #[test]
    fn a_scrub_of_a_copy_that_holds_the_gzip_magic_writes_it_once() {
        // The copy a scrub writes is a compressed part the next scrub looks at. When that part's
        // first member held `1f 8b 08` in what the look had read, the look judged it unmarked
        // (a magic in a member that runs past what was read took for the next member's start),
        // so each scrub wrote another copy of the whole store (32 to 39 KB here) while an
        // ordinal was free, then compacted it in place with the §19.8 warning. Seed 25 is one of
        // 3 of 3,000 such stores; if an encoder change loses the magic, pick another seed.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let (mut x, mut state) = (26u64.wrapping_mul(0x9E37_79B9_7F4A_7C15), String::new());
        for i in 0..2700 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state.push_str(&format!("k{i}\t{x:016x}\n"));
        }
        fs::write(&p, state).unwrap();
        let part1 = crate::codec::encode_member(crate::name::Codec::Gzip, b"z\t0\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1.gz"), part1).unwrap();
        fs::write(dir.path().join("s.tsvz.5"), "y\t9\n").unwrap();
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        let copy = dir.path().join("s.tsvz.3.gz");
        let bytes = fs::read(&copy).unwrap();
        let at = memchr::memmem::find(&bytes[1..], crate::name::Codec::Gzip.magic());
        assert!(
            at.is_some_and(|i| 2 * (i + 4) < bytes.len()),
            "{at:?} of {} bytes",
            bytes.len()
        );
        let written = files(dir.path());
        for scrub_no in 2..=4 {
            assert_eq!(
                scrub(&p, &opts()).unwrap(),
                Outcome::Unchanged,
                "{scrub_no}"
            );
            assert_eq!(files(dir.path()), written, "{scrub_no}");
        }
        assert_eq!(fs::read(&copy).unwrap(), bytes);
    }

    #[test]
    fn every_state_a_rotation_after_a_snapshot_part_can_leave_reads_as_the_store() {
        // Cut short (newest first), a rotation leaves the oldest parts, then the snapshot part.
        for (p0, p2) in [
            ("#_rotate_#\tdelete\na\t1\nb\t2\n", "a\n"),
            (
                "#_rotate_#\trename\n#_strip_trailing_whites_#\tfalse\n",
                "k \tv\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, p0).unwrap();
            fs::write(dir.path().join("s.tsvz.2"), p2).unwrap();
            fs::write(dir.path().join("s.tsvz.8"), "z\t9\n").unwrap();
            let originals = [
                fs::read(&p).unwrap(),
                fs::read(dir.path().join("s.tsvz.2")).unwrap(),
            ];
            let before = rows(&p);
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
            for kept in 0..=2 {
                let state = tempfile::tempdir().unwrap();
                for (name, bytes) in ["s.tsvz", "s.tsvz.2"].iter().zip(&originals).take(kept) {
                    fs::write(state.path().join(name), bytes).unwrap();
                }
                for name in ["s.tsvz.5", "s.tsvz.8"] {
                    fs::copy(dir.path().join(name), state.path().join(name)).unwrap();
                }
                let after = rows(&state.path().join("s.tsvz"));
                assert_eq!(after, before, "{p2:?}: {kept} earlier parts kept");
            }
        }
    }

    #[test]
    fn a_rename_rotation_gets_through_without_hard_links_and_beside_a_name_that_is_taken() {
        // Where the link was refused, or another file had the name (part 0 rotated a second time), every
        // scrub failed (`Operation not permitted`, `File exists`), at a part that it did not name. A part
        // whose name is taken stays, and so do those before it; no file is replaced.
        for links in [true, false] {
            for taken in [false, true] {
                let what = format!("links {links}, taken {taken}");
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join("s.tsvz");
                fs::write(&p, "#_rotate_#\trename\na\t1\n").unwrap();
                fs::write(dir.path().join("s.tsvz.3"), "b\t2\n").unwrap();
                fs::write(dir.path().join("s.tsvz.8"), "c\t3\n").unwrap();
                let rotated = dir.path().join("s.tsvz.0.rotated");
                if taken {
                    fs::write(&rotated, "x\t9\n").unwrap();
                }
                let before = rows(&p);
                let said = Arc::new(Mutex::new(Vec::new()));
                let log = said.clone();
                let mut options = opts();
                options.warnings = Some(Arc::new(move |w: &Warning| {
                    log.lock().unwrap().push(w.message.clone())
                }));
                NO_LINKS.with(|no| no.set(!links));
                let done = [scrub(&p, &options), scrub(&p, &options)];
                NO_LINKS.with(|no| no.set(false));
                assert!(done.iter().all(Result::is_ok), "{what}: {done:?}");
                let left = files(dir.path());
                assert_eq!(
                    left.contains(&"s.tsvz".to_string()),
                    taken,
                    "{what}: {left:?}"
                );
                assert_eq!(
                    left.contains(&"s.tsvz.3".to_string()),
                    !links,
                    "{what}: {left:?}"
                );
                assert_eq!(rows(&p), before, "{what}");
                let kept = fs::read_to_string(&rotated).unwrap();
                assert_eq!(kept == "x\t9\n", taken, "{what}: {kept:?}");
                let said = said.lock().unwrap();
                let named = said
                    .iter()
                    .any(|m| m.contains("s.tsvz.0.rotated is another file"));
                assert_eq!(named, taken, "{what}: {said:?}");
            }
        }
    }

    #[test]
    fn a_rename_rotation_cut_short_is_finished_by_the_next_scrub() {
        // A crash between the link and the unlink leaves both names: the next scrub finishes it
        // rather than fail on "File exists" forever.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_rotate_#\trename\na\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.2"), "c\t3\n").unwrap();
        let before = rows(&p);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        fs::hard_link(dir.path().join("s.tsvz.0.rotated"), &p).unwrap();
        assert_eq!(rows(&p), before, "the cut-short state reads the same");
        scrub(&p, &opts()).unwrap();
        assert_eq!(
            files(dir.path()),
            ["s.tsvz.0.rotated", "s.tsvz.1", "s.tsvz.2"]
        );
        assert_eq!(rows(&p), before);
    }

    #[test]
    fn defaults_of_empty_values_only_do_not_refuse_a_two_part_scrub() {
        // The snapshot leaves out a #_defaults_# of empty values (it reads the same: §3.6, §14),
        // so the guard must not take that for a difference (difftest seed 610).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "#_defaults_#\t\t\na\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
        let before = rows(&p);
        assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written);
        assert_eq!(rows(&p), before);
    }

    #[test]
    fn the_guard_reads_the_new_content_after_the_parts_left_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\nb\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "a\n").unwrap();
        let s = Store::open_prefix(&p, opts(), 2).unwrap();
        let earlier = || Store::open_prefix(&p, opts(), 1).unwrap();
        let copy = dir.path().join("copy.tsvz");
        // A plain snapshot reads right alone but brings `a` back after the part before it.
        fs::write(&copy, snapshot(&s)).unwrap();
        assert!(reads_as(&copy, &s).unwrap());
        assert!(
            !reads_as_after(earlier(), &copy, &s).unwrap(),
            "seed 107: `a` resurrects"
        );
        let deleted: Vec<String> = earlier().iter().map(|(k, _)| k.to_string()).collect();
        fs::write(&copy, restating_snapshot(&s, &deleted)).unwrap();
        assert!(reads_as(&copy, &s).unwrap());
        assert!(reads_as_after(earlier(), &copy, &s).unwrap());
    }

    #[test]
    fn compacting_into_the_last_part_keeps_what_the_parts_before_it_read_as() {
        // The parts before the one compacted into are still read first (#_rotate_# keep): what
        // that part deleted, re-ordered or reset must stay so (difftest seed 107).
        for (first, last) in [
            ("a\t1\nb\t2\n", "a\n"),
            ("x\t1\ny\t2\n", "x\nx\t3\n"),
            (
                "#_fill_empty_with_default_#\ttrue\n#_defaults_#\td\na\t\n",
                "#_fill_empty_with_default_#\n#_defaults_#\nb\t\n",
            ),
            (
                "k \tv\n#_strip_trailing_whites_#\tfalse\nk \tw\n",
                "#_strip_trailing_whites_#\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            fs::write(&p, first).unwrap();
            fs::write(dir.path().join("s.tsvz.1"), last).unwrap();
            fs::write(dir.path().join("s.tsvz.2"), "z\t9\nc\t\n").unwrap();
            let before = rows(&p);
            let markers = Store::open(&p, opts()).unwrap().markers().clone();
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Written, "{first:?}");
            assert_eq!(rows(&p), before, "{first:?} then {last:?}");
            assert_eq!(
                Store::open(&p, opts()).unwrap().markers(),
                &markers,
                "{first:?}"
            );
            // Read alone, as a reader starting at it would, it holds the same rows.
            let alone = Store::open(dir.path().join("s.tsvz.1"), opts()).unwrap();
            let all = Store::open_prefix(&p, opts(), 2).unwrap();
            assert_eq!(trimmed_rows(&alone), trimmed_rows(&all), "{first:?}");
            assert_eq!(scrub(&p, &opts()).unwrap(), Outcome::Unchanged, "{first:?}");
        }
    }
}
