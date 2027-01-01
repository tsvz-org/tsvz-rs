//! Appending records (§13.3, §16.4, §16.7, §17.7, §18.2).

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::escape::{self, is_marker_key};
use crate::name::{self, Format};
use crate::replay::DEFAULT_MEMBER_SIZE;
use crate::store::{first_count, is_list, unsupported};
use crate::{Error, WarnFn, Warning, codec, lock, loose, parts};

/// A record to append.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// A data key and its value cells (an empty `values` writes a tombstone).
    Data { key: String, values: Vec<String> },
    /// A lone data key: deletes it (§9).
    Tombstone { key: String },
    /// A marker line: the key as written, then its values; no values resets it (§12.1). The key
    /// must match the reserved pattern `#_name_#` (§12.2): a write of any other is refused.
    Marker { key: String, values: Vec<String> },
}

impl Record {
    /// What `set STORE KEY [VALUE ...]` and `delete STORE KEY` write (§20.2): a key matching the
    /// reserved pattern is a marker line; a lone data key is a tombstone.
    pub fn from_args(key: &str, values: &[String]) -> Record {
        if is_marker_key(key) {
            Record::Marker {
                key: key.into(),
                values: values.to_vec(),
            }
        } else if values.is_empty() {
            Record::Tombstone { key: key.into() }
        } else {
            Record::Data {
                key: key.into(),
                values: values.to_vec(),
            }
        }
    }
}

/// Whether a key is a marker key (§12.2.1) or a data key: what a key given as an argument or a
/// request field means (§20.2, §21.4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Marker,
    Data,
}

pub fn classify_key(key: &str) -> KeyKind {
    if is_marker_key(key) {
        KeyKind::Marker
    } else {
        KeyKind::Data
    }
}

/// Tombstones that delete exactly these stored keys, for a store with this `delimiter`. While
/// the store's final stripping is on (`strip`), a reader strips a tombstone's key before
/// deleting it (§9.1), so a key whose encoding ends in a raw space or tab would delete another
/// key: such tombstones are written with stripping off around them, then on again (§9.6). A
/// trailing tab in a .tsvz key is written `<sep>`, which needs no guard.
pub fn tombstones<'k>(
    keys: impl IntoIterator<Item = &'k str>,
    strip: bool,
    delimiter: u8,
) -> Vec<Record> {
    let mut records: Vec<Record> = keys
        .into_iter()
        .map(|k| Record::Tombstone { key: k.to_string() })
        .collect();
    let exposed = |r: &Record| matches!(r, Record::Tombstone { key } if strippable(key, delimiter));
    if strip && records.iter().any(exposed) {
        let set = |value: &str| Record::Marker {
            key: "#_strip_trailing_whites_#".into(),
            values: vec![value.into()],
        };
        records.insert(0, set("false"));
        records.push(set("true"));
    }
    records
}

/// Whether a reader that strips (§7.7) would change `key` in a store with this `delimiter`:
/// its encoded form (§13) ends in a space or tab.
pub fn strippable(key: &str, delimiter: u8) -> bool {
    key.ends_with([' ', '\t']) && escape::encode(key, delimiter, true).ends_with([' ', '\t'])
}

/// What a reader that strips resolves `key` to (§7.7): the key without the trailing spaces and
/// tabs of its encoded form.
pub fn resolve(key: &str, delimiter: u8) -> Cow<'_, str> {
    if !strippable(key, delimiter) {
        return Cow::Borrowed(key);
    }
    let encoded = escape::encode(key, delimiter, true);
    let trimmed = encoded.trim_end_matches([' ', '\t']);
    Cow::Owned(escape::decode(trimmed, delimiter).into_owned())
}

/// The key a requested `key` names (§20.2.7) in a strict store whose final stripping is
/// `strip` and whose live keys `live` tells: while stripping is on, a key a reader would strip
/// names the live key equal to it if there is one, else what a reader resolves it to; while it
/// is off, a key names itself.
pub fn name_key<'k>(
    key: &'k str,
    delimiter: u8,
    strip: bool,
    live: impl Fn(&str) -> bool,
) -> Cow<'k, str> {
    if !strip || live(key) {
        Cow::Borrowed(key)
    } else {
        resolve(key, delimiter)
    }
}

/// Whether `key` is `#_snapshot_#`, which a writer appending records never writes in a strict
/// store: as the first line of a part it would make readers skip every part before it
/// (§19.10.2, §19.10.3). A loose file carries no marker semantics (§19.10.2): there it is a
/// comment, as TSVZ.py writes it.
fn is_snapshot_marker(key: &[u8]) -> bool {
    key.eq_ignore_ascii_case(b"#_snapshot_#")
}

fn snapshot_refused(key: &str) -> Error {
    Error::Refused(format!(
        "{key} is not written by a writer appending records: it marks a part that holds the store's whole state, written by a snapshot (§19.10.2); nothing was written"
    ))
}

/// Append `record` and its `\n` to `out`, encoded for `format` (§13.3). A loose file's fields are
/// encoded as TSVZ.py writes them ([`crate::loose::sanitize`]); a record whose line would not read
/// back as it (`loose::reads_back`) is refused.
pub fn encode_record(record: &Record, format: Format, out: &mut String) -> Result<(), Error> {
    let d = format.delimiter;
    let (key, values, marker) = match record {
        Record::Data { key, values } => (key, &values[..], false),
        Record::Tombstone { key } => (key, &[][..], false),
        Record::Marker { key, values } => (key, &values[..], true),
    };
    if marker && !is_marker_key(key) {
        // Else it would be a data row or a tombstone, or, with a line break, lines of its own.
        return Err(Error::Refused(format!(
            "{key:?} is not a marker key (#_name_#, §12.2); nothing was written"
        )));
    }
    if marker && format.strict && is_snapshot_marker(key.as_bytes()) {
        return Err(snapshot_refused(key));
    }
    if !format.strict {
        if !name::usable_delimiter(d) {
            return Err(Error::Refused(format!(
                "the delimiter {d:#04x} is not one ASCII character other than a line break; nothing was written"
            )));
        }
        // What is written must read back as the record, less the whitespace a reader trims at a
        // cell's end (`loose::reads_back`): the reader's own rule, so a key alone too, which in a
        // file of one column, or with no keyed line yet, is a row. A delete never asks for a
        // tombstone that would not ([`crate::maint::delete_loose`] names keys by that rule). A record
        // whose values are all blank is written, and a reader reads it as a deletion at more than one
        // column (the approved C2 rule). Each cell is written as the reader names it, without that
        // whitespace.
        let fields: Vec<&str> = std::iter::once(key.as_str())
            .chain(values.iter().map(String::as_str))
            .collect();
        let start = out.len();
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push(d as char);
            }
            out.push_str(crate::loose::sanitize(f, d).trim_end_matches(crate::loose::py_space));
        }
        if let Err(cells) = crate::loose::reads_back(&out[start..], d, &fields) {
            let read = match cells {
                None => "nothing".to_string(),
                Some(cells) => format!("{cells:?}"),
            };
            out.truncate(start);
            return Err(Error::Refused(format!(
                "{fields:?} would be read from a loose file as {read}: {}; nothing was written",
                crate::loose::cause(&fields, d)
            )));
        }
        out.push('\n');
        return Ok(());
    }
    if marker {
        out.push_str(key);
    } else {
        escape::encode_into(out, key, d, true);
    }
    for v in values {
        out.push(d as char);
        escape::encode_into(out, v, d, false);
    }
    out.push('\n');
    Ok(())
}

/// The key of marker record `r`, lowercased, and the markers it leaves (§12), when its value is
/// valid; None for other records and invalid values, which change nothing (§12.5).
pub(crate) fn marker_effect(r: &Record) -> Option<(String, crate::Markers)> {
    let Record::Marker { key, values } = r else {
        return None;
    };
    let key = key.to_ascii_lowercase();
    let mut m = crate::Markers::default();
    let value = values.first().map_or("", String::as_str);
    crate::replay::apply_marker(&mut m, &key, value).then_some((key, m))
}

/// `records` encoded for `format`, one after another.
pub(crate) fn encode(records: &[Record], format: Format) -> Result<String, Error> {
    let mut out = String::new();
    for r in records {
        encode_record(r, format, &mut out)?;
    }
    Ok(out)
}

/// Where [`Writer::append_at`] appended, the part's stamp just before and after, and
/// the file it appended through (still open: it syncs that file even once renamed).
#[doc(hidden)]
pub struct Appended {
    pub part: PathBuf,
    pub before: parts::Stamp,
    pub after: parts::Stamp,
    pub file: File,
    /// What was written is synced.
    pub synced: bool,
    /// Why it is not, where it was to be and what was written stands all the same: a row taken ([`crate::ops::settle`]).
    pub(crate) unsynced: Option<Error>,
}

/// Encoded records to append.
pub(crate) struct Batch<'a> {
    pub payload: Cow<'a, [u8]>,
    /// The most uncompressed bytes per member of a compressed part (§16.7).
    pub member_size: u64,
    pub fsync: bool,
}

/// `text`, what `batch` appends, as `part` stores it.
fn stored<'t>(
    text: Cow<'t, [u8]>,
    batch: &Batch<'_>,
    part: &parts::Part,
) -> Result<Cow<'t, [u8]>, Error> {
    let Some(codec) = part.codec else {
        return Ok(text);
    };
    let size = usize::try_from(batch.member_size)
        .unwrap_or(usize::MAX)
        .max(1);
    codec::encode_members(codec, &text, size)
        .map(Cow::Owned)
        .map_err(|e| Error::io(&part.path, e))
}

/// `text`, with an empty line before it where `lead`.
fn behind_newline(lead: bool, text: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    match lead {
        true => Cow::Owned([&b"\n"[..], &text].concat()),
        false => text,
    }
}

/// What [`Writer::append_decided`] asks once the part is locked, by this lock; again at each turn, where
/// the file did not hold still ([`last_line`]).
pub(crate) type Decide<'a> = dyn FnMut(&lock::Guard<'_>) -> Result<Option<Batch<'a>>, Error> + 'a;

/// What an append writes.
enum What<'d, 'a> {
    /// This, compressed before the part is locked.
    Given(&'d Batch<'a>),
    /// What this gives then, if anything, to a store that is there.
    Decided(&'d mut Decide<'a>),
}

/// Whether `path` still names the file `file` is open on.
pub(crate) fn names(path: &Path, file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(open), Ok(named)) = (file.metadata(), std::fs::metadata(path)) else {
        return false;
    };
    named.dev() == open.dev() && named.ino() == open.ino()
}

/// A word on `part`, to which rows of `store` went, where its number is one that a backup is given (`cp s.tsvz
/// s.tsvz.1`): such a copy is a part of the store by its name, and takes every row from then on. Once for each store
/// in a program, as TSVZ.py says it.
fn rows_go_to_a_copy(store: &Path, part: &parts::Part) -> Option<Warning> {
    static SAID: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    if !part.ordinal.as_deref().is_some_and(parts::given_by_hand)
        || !SAID
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(store.into())
    {
        return None;
    }
    let base = name::split_codec(store.to_str()?).0;
    Some(Warning {
        part: part.path.clone(),
        offset: None,
        message: format!(
            "rows are written to this file, which is a part of the store {base} by its name (§17). If it is a backup, do not remove it: it holds what is written from now on. Name the next one {base}.bak"
        ),
    })
}

/// Sync `file` with `how` (`File::sync_data`, `File::sync_all`). Done where it cannot be synced and what was
/// written stands all the same: EINVAL (a device, say), ENOTSUP and EOPNOTSUPP (some FUSE and network file
/// systems). Not EROFS, which TSVZ.py takes so too: a file system answers it that a disk error made read-only
/// since the write (ext4, btrfs), and what was written is lost. `how` asks macOS to have the disk write its own
/// cache too, which a network mount or a device can refuse (ENOTTY, ENODEV): `fsync`, which does not, is then
/// asked for, and decides.
pub(crate) fn sync(file: &File, how: fn(&File) -> io::Result<()>) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let cannot = |e: &io::Error| e.raw_os_error().is_some_and(|e| CANNOT_SYNC.contains(&e));
    let refused = |e: &io::Error| {
        cfg!(target_vendor = "apple")
            && matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::ENODEV))
    };
    match how(file) {
        Err(e) if cannot(&e) || refused(&e) => {}
        result => return result,
    }
    // SAFETY: fsync only takes the descriptor, which `file` keeps open.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if cannot(&e) { Ok(()) } else { Err(e) }
}

/// What closing `file` would answer, with `file` still open and as locked as it was: NFS can hold a refusal of what
/// was written back until then (a full share, a quota), and the bytes are lost. A copy of the descriptor is closed
/// for it, which has a network or FUSE file system send what it holds, as the close that follows would; others do
/// nothing. A file system that knows no such question says so with the errors of [`CANNOT_SYNC`]. An error is told once:
/// NFS goes on answering every close with it until a sync has taken it, that of an old write (a server that was away for a
/// moment) too, and each later one would be refused for it (read from the kernel's source, not run on a share). So
/// [`Writer::write_batch`] writes what is refused once more.
///
/// macOS asks a file system for it only as the last descriptor of the open file goes, and the lock with it: a file on NFS is
/// synced there instead, which costs each write one more trip to the server and its disk.
pub(crate) fn taken(file: &impl std::os::fd::AsRawFd) -> io::Result<()> {
    // SAFETY: fcntl makes a new descriptor of the one that `file` keeps open, and close closes that one alone.
    #[cfg(not(target_vendor = "apple"))]
    let taken = unsafe {
        let copy = libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0);
        copy < 0 || libc::close(copy) == 0 // (no descriptor to spare says nothing of the file)
    };
    // SAFETY: an all-zero statfs is valid, fstatfs only writes to it, and fsync only uses the descriptor.
    #[cfg(target_vendor = "apple")]
    let taken = unsafe {
        let mut fs: libc::statfs = std::mem::zeroed();
        let nfs = b"nfs\0".map(|b| b as libc::c_char);
        let asked = libc::fstatfs(file.as_raw_fd(), &mut fs) == 0;
        !(asked && fs.f_fstypename.starts_with(&nfs)) || libc::fsync(file.as_raw_fd()) == 0
    };
    if taken {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // SAFETY: fsync only uses the descriptor.
    unsafe { libc::fsync(file.as_raw_fd()) };
    match e.raw_os_error() {
        Some(code) if CANNOT_SYNC.contains(&code) => Ok(()),
        _ => Err(e),
    }
}

/// What a sync fails with where a file cannot be synced ([`sync`]).
const CANNOT_SYNC: [i32; 3] = [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP];

fn stamp(file: &File) -> io::Result<parts::Stamp> {
    file.metadata().map(|m| parts::Stamp::of(&m))
}

/// How `file` ends: how long it is, and where its last whole line ends, 0 where it holds none. None
/// for that where it was not that long when it was read: a program that takes no lock cut it in
/// between.
///
/// Only an end with a line's end is taken as it is. Any other can be the end of a copy under way (`cp new
/// store`, which cuts the file, then writes it piece by piece), whose next piece is written over what is
/// appended now, and which misses what is cut off now. So the file is let go of and looked at again
/// after [`HOLD_STILL`]: an end that is the same then is what an earlier writer left.
pub(crate) fn last_line(file: &File) -> io::Result<End> {
    let size = file.metadata()?.len();
    meanwhile("sized");
    let (mut end, mut len) = (size, 1); // (the last byte alone first: it nearly always ends a line)
    while end > 0 {
        let at = end.saturating_sub(len);
        let Some(bytes) = bytes_at(file, at, (end - at) as usize)? else {
            return Ok((size, None));
        };
        if let Some(i) = memchr::memrchr(b'\n', &bytes) {
            return Ok((size, Some(at + i as u64 + 1)));
        }
        (end, len) = (at, 1 << 16);
    }
    Ok((size, Some(0)))
}

/// How long an append waits before it looks again at a file that does not end where a line does
/// ([`last_line`]). Longer than a copy stands still part way: in 200 copies of 5 MB by `cp`, to a memory
/// disk and to a disk, on a host with twice as many busy processes as cores, the file's size did for 8 ms
/// at most (of 100 MB: 5 ms in the median copy, 52 at most). And no shorter with more looks: each is a
/// chance to come upon the end of a line in the middle of the copy (1 ms apart, 10 of 200 writes were lost
/// under a copy of 5 MB, and none 10 ms apart).
///
/// Also how long a name has to lead elsewhere than to the file that it opens, with neither file changed,
/// for that to be how the name is ([`Writer::append_batch`]): no shorter than a tick of the clock that file
/// times are taken from (10 ms at most; a file system that keeps whole seconds is not covered), so that a
/// file put at the name since shows a newer time.
pub(crate) const HOLD_STILL: Duration = Duration::from_millis(10);

/// How a turn of an append ended ([`Writer::append_batch`]).
enum Turn {
    /// Written: the part's stamps before and after it, and whether it is synced.
    Written(parts::Stamp, parts::Stamp, bool),
    /// There was nothing to write.
    Nothing,
    /// The file does not end where a line does.
    Unsettled(End),
}

/// How long a file is, and where its last whole line ends, as [`last_line`] says.
pub(crate) type End = (u64, Option<u64>);

/// The `len` bytes of `file` at `at`; None when it ends before them: a file that another process
/// truncated since its length was taken is a file that changed, not an I/O error.
fn bytes_at(file: &File, at: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = vec![0u8; len];
    match file.read_exact_at(&mut bytes, at) {
        Ok(()) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

/// Appends batches of records to a store's active part (§17.7).
///
/// Each append holds the write lock shared with TSVZ.py (an open file description lock on
/// Linux, `flock` on macOS). Where the kernel or file system refuses it, the lock is a classic
/// POSIX lock, which closing any other descriptor of the part in this process releases
/// (docs/limitations.md). Where a part that is not compressed does not end with a newline, an append
/// waits until it does, or has held still for 10 ms: another program may be writing it (`cp` over it).
pub struct Writer {
    store: PathBuf,
    format: Format,
    member_size: usize,
    fsync: bool,
    warn: Option<WarnFn>,
    dirs: parts::DirTrust,
    /// Of a command: how long the active compressed part was as its wait for a block ended, how many more times it goes back to that wait, until when for the rest of a line too, and the
    /// wait ([`Writer::behind`]).
    rest: Option<(u64, u32, Instant, Box<Rest>)>,
}

/// Waits for a block that another program is writing into a store: how long the part was as that ended; None where nothing is waited for any more.
type Rest = dyn Fn() -> Option<u64> + Send + Sync;

/// How many times in all a command goes back to that wait, before it writes as the part is then, as 0.2.17 does at once: beside a program that writes blocks without a pause a `popitem`,
/// which reads the store anew each time, never ended, nor did a `set` that waited for the lock beside workers that take jobs. Three, as the wait itself takes three looks.
#[cfg(feature = "cli")]
const GO_BACKS: u32 = 3;

impl Writer {
    pub fn open(store: impl AsRef<Path>) -> Result<Writer, Error> {
        let store = store.as_ref().to_path_buf();
        let format = name::format_of(&store).ok_or_else(|| Error::BadPath(store.clone()))?;
        Ok(Writer {
            store,
            format,
            member_size: DEFAULT_MEMBER_SIZE as usize,
            fsync: false,
            warn: None,
            dirs: parts::DirTrust::default(),
            rest: None,
        })
    }

    /// Have `wait` go on, which found the active compressed part at rest as it was `rest` bytes long, where a block has begun since, [`GO_BACKS`] times at the most, and until
    /// `lines` also where one has come whose last line goes on in the next. (Neither this library nor a server waits: others stand behind them.)
    #[cfg(feature = "cli")]
    pub(crate) fn behind(mut self, rest: u64, lines: Instant, wait: Box<Rest>) -> Writer {
        self.rest = Some((rest, GO_BACKS, lines, wait));
        self
    }

    /// What an earlier writer of the store learnt of its directory ([`Writer::dirs_known`]),
    /// so that its file system is not asked again at every batch.
    pub(crate) fn dirs(mut self, known: parts::DirTrust) -> Writer {
        self.dirs = known;
        self
    }

    pub(crate) fn dirs_known(&self) -> parts::DirTrust {
        self.dirs
    }

    /// The most uncompressed bytes per compressed member (§16.7); default 1 MiB.
    pub fn member_size(mut self, bytes: usize) -> Writer {
        self.member_size = bytes.max(1);
        self
    }

    pub fn fsync(mut self, on: bool) -> Writer {
        self.fsync = on;
        self
    }

    pub fn warnings(mut self, warn: Option<WarnFn>) -> Writer {
        self.warn = warn;
        self
    }

    /// The delimiter of a loose file (`-d`); ignored for strict variants (§5.1).
    pub fn delimiter(mut self, delimiter: Option<u8>) -> Writer {
        if let (false, Some(d)) = (self.format.strict, delimiter) {
            self.format.delimiter = d;
        }
        self
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Append `records` as one batch (§18.2), creating a missing store (§20.2.2): a loose file
    /// begins with an empty line 1 (a newline), as TSVZ.py creates one, also when `records` is
    /// empty, and a row of fewer cells than its first keyed line gets empty ones to as many
    /// (TSVZ.py's strict readers leave a shorter one out). A compressed batch is written in members of the writer's member size, also when it
    /// sets `#_member_size_#` itself (§16.7 is a SHOULD): the writer's size does not follow the
    /// marker (the handler passes it on to its next batch with [`Writer::append_at`]).
    pub fn append(&mut self, records: &[Record]) -> Result<(), Error> {
        let payload = encode(records, self.format)?;
        self.append_at(payload.as_bytes(), self.member_size as u64)
            .map(|_| ())
    }

    /// Append encoded records (each ending in `\n`) as one batch; a loose file's get empty cells as
    /// [`Writer::append`] gives them. A `#_snapshot_#` line in a strict store is refused, as it
    /// refuses it.
    pub fn append_payload(&mut self, payload: &[u8]) -> Result<(), Error> {
        if self.format.strict {
            let d = self.format.delimiter;
            for line in payload.split(|&b| b == b'\n') {
                let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
                let key = line.split(|&b| b == d).next().unwrap_or(line);
                let key = key.strip_suffix(b"\r").unwrap_or(key);
                if is_snapshot_marker(key) {
                    return Err(snapshot_refused(&String::from_utf8_lossy(key)));
                }
            }
        }
        self.append_at(payload, self.member_size as u64).map(|_| ())
    }

    /// Append encoded records as one batch, in members of `member_size` bytes on a compressed
    /// part (§16.7). Says where the batch went and how the part looked, under the lock, just
    /// before and after it: what the handler needs to tell its own appends from other writers'.
    #[doc(hidden)]
    pub fn append_at(&mut self, payload: &[u8], member_size: u64) -> Result<Appended, Error> {
        let appended = self.append_batch(What::Given(&Batch {
            payload: payload.into(),
            member_size,
            fsync: self.fsync,
        }))?;
        Ok(appended.expect("appended: a batch that is given is written"))
    }

    /// Append what `decide` gives once the part's lock is taken, so that no other writer's append
    /// comes between what it looks at and the write; None, with nothing written, when it gives
    /// nothing. No store is created for it: [`Error::Missing`].
    pub(crate) fn append_decided<'a>(
        &mut self,
        decide: &mut Decide<'a>,
    ) -> Result<Option<Appended>, Error> {
        self.append_batch(What::Decided(decide))
    }

    fn append_batch(&mut self, mut what: What<'_, '_>) -> Result<Option<Appended>, Error> {
        // Each turn takes the store's active part, locks it, and writes where that part is still the
        // active one (none was started meanwhile, §17.7), its name still leads to the locked file (it
        // was not rotated away, nor another file put in its place) and the file holds still
        // ([`last_line`]). There is no count of turns: past the second look at an end, another one follows
        // only a change that another program made since the last, and what would stay as it is, however
        // often it was looked at, is an answer (a link that leads nowhere, an end that is as the turn
        // before found it, a name that opens another file than it names). So an append waits as long as
        // others go on, as it does for the lock. Only a store with no part yet is created: a part's name
        // is never made anew once it has gone.
        let mut unsettled: Option<End> = None;
        // Where the name did not lead to the file that it opened: the stamps of that file and of what the
        // name led to, and since when they have been so.
        let mut elsewhere: Option<([Option<parts::Stamp>; 2], Instant)> = None;
        loop {
            // Sampled before the listing, so that a name made meanwhile shows as a change.
            let dir = self.dirs.stamp(&self.store);
            let parts::Listing {
                parts: listed,
                linked,
                notes,
            } = parts::listing(&self.store)?;
            let create = listed.is_empty();
            if create && matches!(what, What::Decided(_)) {
                return Err(Error::Missing(self.store.clone()));
            }
            let part = match listed.into_iter().last() {
                Some(part) => part,
                None => parts::unnumbered(&self.store)?,
            };
            if part.codec.is_some_and(|c| !c.supported()) {
                return Err(unsupported(&part)); // before a file is made
            }
            let path = part.path.as_path();
            let io = |e: io::Error| Error::io(path, e);
            // Compressed before the part is locked, where what is written is known by then: a loose
            // file's first lines say, under the lock, how wide its rows are. A new one has none yet:
            // its text is made before the file is, so that a codec that gets no memory leaves none behind,
            // empty, whose first row would then be on line 1.
            let encoded = match what {
                What::Given(batch) if self.format.strict => {
                    Some(stored(Cow::Borrowed(&batch.payload[..]), batch, &part)?)
                }
                What::Given(batch) if create => {
                    let rows = loose::as_wide(&batch.payload, self.format.delimiter, || {
                        Ok::<_, Error>(None)
                    })?;
                    Some(stored(behind_newline(true, rows), batch, &part)?)
                }
                _ => None,
            };
            let mut options = OpenOptions::new();
            options.append(true).create(create);
            meanwhile("listed");
            let mut opened = options.read(true).open(path);
            if self.format.strict
                && part.codec.is_some()
                && opened
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
            {
                opened = options.read(false).open(path); // one that this user may only add to
            }
            let file = match opened {
                Ok(file) => file,
                // Gone since the listing: listed again, not at once, as a network file system can go on
                // listing it for a while. A link that leads nowhere is still there.
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        && !create
                        && !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) =>
                {
                    meanwhile("gone");
                    std::thread::sleep(HOLD_STILL);
                    continue;
                }
                Err(e) => return Err(io(e)),
            };
            meanwhile("opened");
            let guard = lock::lock(&file).map_err(io)?;
            // Still the active part: the directory kept its timestamp, and shows no name made,
            // renamed or removed since the listing (parts::DirTrust), in which part 0 was no
            // symbolic link (its target is elsewhere); else listed again.
            let unchanged = !linked && dir.is_some() && parts::DirStamp::of(&self.store) == dir;
            let active = unchanged || parts::active(&self.store)?.path == part.path;
            if !active {
                continue;
            }
            if !names(path, &file) {
                // A file put at the name meanwhile is for the next turn. Moving or linking it there moves
                // its change time, so where both stamps stay for longer than a tick of that clock, none
                // was: the name opens another file than its `stat` describes (on macOS a link to
                // /dev/stdout: two devices), and no further turn would find it otherwise.
                let named = std::fs::metadata(path).ok().map(|m| parts::Stamp::of(&m));
                let seen = [stamp(&file).ok(), named];
                match elsewhere {
                    Some((before, since)) if before == seen => {
                        if since.elapsed() >= HOLD_STILL {
                            return Err(Error::Refused(format!(
                                "{}: the file that this name opens is not the one that its stat describes; nothing was written",
                                path.display()
                            )));
                        }
                        drop(guard);
                        std::thread::sleep(HOLD_STILL);
                    }
                    _ => elsewhere = Some((seen, Instant::now())),
                }
                continue;
            }
            // The warning of a cut tail is sent once the lock is let go, whatever else happened:
            // a callback that opens this part would otherwise release a classic lock
            // (docs/limitations.md).
            let mut cut = None;
            let locked = (|| {
                let before = stamp(&file).map_err(io)?;
                let decided;
                let batch = match &mut what {
                    What::Given(batch) => *batch,
                    What::Decided(decide) => match decide(&guard)? {
                        Some(batch) => {
                            decided = batch;
                            &decided
                        }
                        None => return Ok(Turn::Nothing),
                    },
                };
                // Where the batch goes, and whether it goes behind bytes that may end no line. As a last look
                // finds it, not `before`: a program that takes no lock can have appended while a pop decided.
                let (start, open) = if part.codec.is_none() {
                    let now = last_line(&file).map_err(io)?;
                    let (size, line) = now;
                    if line != Some(size) && unsettled != Some(now) {
                        return Ok(Turn::Unsettled(now));
                    }
                    let line = line.ok_or_else(|| {
                        io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "ends before the {size} bytes that its size says; nothing was written"
                            ),
                        ))
                    })?;
                    if line < size && self.format.strict {
                        // An uncommitted tail would join the first appended record, so it is cut
                        // first, as TSVZ.py does in a store (§4.3).
                        file.set_len(line).map_err(io)?;
                        cut = Some(Warning {
                            part: path.to_path_buf(),
                            offset: Some(line),
                            message: format!(
                                "cut {} uncommitted bytes after the last newline before appending",
                                size - line
                            ),
                        });
                    }
                    match self.format.strict {
                        true => (line, false),
                        false => (size, line < size),
                    }
                } else {
                    let size = file.metadata().map_err(io)?.len();
                    let open = match part.codec {
                        // Looked at, not taken for open: the newline would count in a checksum segment
                        // that goes on over the appends (§15.4). Taken so where it cannot be read.
                        Some(codec) if self.format.strict && !batch.payload.is_empty() => {
                            codec::ends_within_line(codec, &file, size)
                                .map_or(true, |within| within == Some(true))
                        }
                        _ => size > 0,
                    };
                    (size, open)
                };
                // A newline first, read as nothing, where what is there does not end with one, or may
                // not: a compressed loose file's last line is not decoded to be looked at. (Not for an
                // append of nothing: 0.2.2's first build added a member of a newline to each.) An
                // uncompressed store's end was cut to a whole line above.
                // And before a key that begins with a byte-order mark, as a store's first line: a reader takes
                // the mark that begins a file for the file's (§4.7).
                let open = match self.format.strict && start == 0 {
                    true => batch.payload.starts_with(b"\xef\xbb\xbf"),
                    false => open && !(part.codec.is_some() && batch.payload.is_empty()),
                };
                let bytes = match encoded {
                    // (one that another program filled meanwhile is as any other)
                    Some(bytes) if self.format.strict && !open => bytes,
                    Some(bytes) if !self.format.strict && start == 0 => bytes,
                    _ if self.format.strict => {
                        let text = Cow::Borrowed(&batch.payload[..]);
                        stored(behind_newline(open, text), batch, &part)?
                    }
                    _ => {
                        let d = self.format.delimiter;
                        let rows = loose::as_wide(&batch.payload, d, || {
                            first_count(&file, start, part.codec, d, true).map_err(io)
                        })?;
                        // (In a file that this append creates, above, that newline is line 1, empty,
                        // as TSVZ.py writes it: a program that reads the file with a header takes
                        // line 1 for it. One that is there and empty gets none, as TSVZ.py's gets none.
                        // And TSVZ.py reads a last line without one as a row, and ends it before it
                        // appends.)
                        let text = behind_newline(open, rows);
                        stored(text, batch, &part)?
                    }
                };
                // As the last thing before the write: a block that another program has begun since the command waited for one is waited for too, as the batch would break it. What came whole
                // stays in front of the batch, which is then not compressed anew for it (but where it has to begin with a line end now). Asked again where more came during a look, three
                // times as in that wait: writers of whole blocks who are faster than a look do not hold it.
                meanwhile("encoded");
                let mut start = start;
                if let (Some((rest, _, lines, _)), Some(codec)) = (&self.rest, part.codec) {
                    // (a job list's last line often has no end: [`crate::cli::write::ready`])
                    let goes_on =
                        |now| Instant::now() < *lines && !is_list(&file, now, codec, self.format);
                    let mut seen = *rest;
                    for _ in 0..3 {
                        let now = file.metadata().map_err(io)?.len();
                        if now == seen {
                            break;
                        }
                        match codec::ends_within_line(codec, &file, now) {
                            Ok(None) => return Ok(Turn::Unsettled((now, None))),
                            Ok(Some(true)) if !open || goes_on(now) => {
                                return Ok(Turn::Unsettled((now, None)));
                            }
                            _ => (seen, start) = (now, now),
                        }
                        meanwhile("decoded");
                    }
                }
                let ask = !guard.classic(); // (closing a copy of the descriptor would let go of that lock)
                Writer::write_batch(&file, path, &bytes, batch.fsync, ask)?;
                // The part's stamp is this append's only where the part grew by that and nothing else:
                // a program that takes no lock (`cp` over it) can come in the time a sync takes. Else,
                // as where this look fails, the one before, which the next look finds moved.
                let grown = before.size + bytes.len() as u64;
                let after = stamp(&file).ok().filter(|now| now.size == grown);
                // Such a program that writes in blocks (`prog >> store &`) can have come between the look at the end and the write, too, with one that ends
                // within a line: the first row went on in that line, told as written, and was gone. So the batch goes in once more, behind a line end; two
                // lines that say the same are one to a reader.
                if after.is_none() && !open {
                    let at = (&file).stream_position().unwrap_or(0); // (a device has none)
                    let at = at.saturating_sub(bytes.len() as u64);
                    let ends_line = |at: u64| match part.codec {
                        None => matches!(bytes_at(&file, at - 1, 1), Ok(Some(b)) if b == b"\n"),
                        Some(codec) => {
                            matches!(codec::ends_within_line(codec, &file, at), Ok(Some(false)))
                        }
                    };
                    if at > start && !ends_line(at) {
                        let line = stored(Cow::Borrowed(&b"\n"[..]), batch, &part)?;
                        let again = [&line[..], &bytes].concat();
                        Writer::write_batch(&file, path, &again, batch.fsync, ask)?;
                    }
                }
                let after = after.unwrap_or(before);
                Ok::<_, Error>(Turn::Written(before, after, batch.fsync))
            })();
            drop(guard);
            let started = notes.into_iter().filter(|_| create).map(|message| Warning {
                part: path.to_path_buf(),
                offset: None,
                message,
            });
            if let Some(w) = &self.warn {
                let written = matches!(locked, Ok(Turn::Written(..)));
                let backup = written.then(|| rows_go_to_a_copy(&self.store, &part));
                let all = started.chain(cut).chain(backup.flatten());
                all.for_each(|warning| w(&warning));
            }
            match locked? {
                Turn::Written(before, after, synced) => {
                    return Ok(Some(Appended {
                        part: part.path.clone(),
                        before,
                        after,
                        file,
                        synced,
                        unsynced: None,
                    }));
                }
                Turn::Nothing => return Ok(None),
                Turn::Unsettled(end) => {
                    meanwhile("waited");
                    match self.rest.take() {
                        // After the last time, or where nothing is waited for there any more, it is written as the part is then.
                        Some((_, left, lines, wait)) if part.codec.is_some() => {
                            let rest = wait().filter(|_| left > 1);
                            self.rest = rest.map(|rest| (rest, left - 1, lines, wait));
                        }
                        other => {
                            self.rest = other;
                            unsettled = Some(end);
                            std::thread::sleep(HOLD_STILL);
                        }
                    }
                }
            }
        }
    }

    /// Write `bytes` at the end of `file`, which is open to append, synced with `fsync`, all or
    /// nothing: a batch that fails part-way (a full disk, a size limit, a failed sync; with `ask`, what [`taken`] says) is cut
    /// off again before the error is returned, so that a write answered as failed is not
    /// partly made. The cut begins where the batch does: what another program has added before it stays. When even that fails, the
    /// error says the part may hold part of the batch.
    fn write_batch(
        file: &File,
        path: &Path,
        bytes: &[u8],
        fsync: bool,
        ask: bool,
    ) -> Result<(), Error> {
        let synced = |()| match fsync {
            true => sync(file, File::sync_data),
            false if ask => taken(file),
            false => Ok(()),
        };
        let put = |wrote: &mut usize| {
            *wrote = 0;
            lock::by_pages(file, true, || {
                while *wrote < bytes.len() {
                    match (&*file).write(&bytes[*wrote..]) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(n) => *wrote += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            })
            .and_then(synced)
        };
        // Cut off what of the batch is in: it ends where the file's position is. (Nothing is cut where none got in.)
        let cut = |wrote: usize| {
            if wrote > 0 {
                let end = (&*file).stream_position()?;
                file.set_len(end.saturating_sub(wrote as u64))?;
            }
            synced(())
        };
        let mut wrote = 0;
        let mut done = put(&mut wrote);
        if done.is_err() && ask && !fsync && cut(wrote).is_ok() {
            done = put(&mut wrote); // (what an old write was refused for is told no more: see `taken`)
        }
        let Err(e) = done else {
            return Ok(());
        };
        let undone = cut(wrote);
        Err(Error::io(
            path,
            match undone {
                Ok(()) => e,
                Err(cut) => io::Error::new(
                    e.kind(),
                    format!(
                        "{e}; the part may hold part of the batch, which could not be cut back ({cut})"
                    ),
                ),
            },
        ))
    }
}

#[cfg(test)]
type Act = Box<dyn FnMut(&str)>;

#[cfg(test)]
thread_local! {
    /// What another program, which takes no lock, does while an append in this thread is at work
    /// ([`meanwhile`]).
    static MEANWHILE: std::cell::RefCell<Option<Act>> = const { std::cell::RefCell::new(None) };
}

/// Have `act` be what another program does at each step of this thread's appends from here on.
#[cfg(test)]
pub(crate) fn another_program(act: impl FnMut(&str) + 'static) {
    MEANWHILE.with(|m| *m.borrow_mut() = Some(Box::new(act)));
}

/// Where another program can come between two steps of an append, for a test ([`MEANWHILE`]): once the
/// parts are `listed`, the part `opened`, or found `gone`, its size `sized`, the last member of a block that is waited for `decoded`, what is to be written `encoded`, and while a file that did not
/// hold still is `waited` for. And of a rewrite ([`crate::inplace`]): as it looks whether another program appends (`waits`) and has the
/// server asked (`asks`), once its room is `tried` and its end `looked` at, as it `places` the first copy, that `copied` and the content `written`,
/// without room the old content `kept` before it is written over, and, before each look for what came, as it `cuts` the file, as it waits for
/// one that is at work (`settles`), and before it makes `sure` of the end that it is to cut at. Of a `pop` from a compressed job list: as its text
/// ends within a line and is `held` for the rest of it.
pub(crate) fn meanwhile(_at: &str) {
    #[cfg(test)]
    MEANWHILE.with(|m| {
        if let Some(act) = m.borrow_mut().as_mut() {
            act(_at);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, Store};
    use std::fs;

    const TSVZ: Format = Format {
        delimiter: b'\t',
        strict: true,
    };

    fn enc(r: Record, f: Format) -> Result<String, Error> {
        let mut s = String::new();
        encode_record(&r, f, &mut s).map(|()| s)
    }

    #[test]
    fn a_loose_writer_refuses_a_delimiter_it_could_not_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.tsv");
        for d in [0xA7, b'\n'] {
            let row = Record::Data {
                key: "a".into(),
                values: vec!["1".into()],
            };
            let e = Writer::open(&p)
                .unwrap()
                .delimiter(Some(d))
                .append(&[row])
                .unwrap_err();
            assert!(e.to_string().contains("delimiter"), "{d:#x}: {e}");
        }
        assert!(
            !p.exists() || std::fs::read(&p).unwrap().is_empty(),
            "nothing written"
        );
    }

    #[test]
    fn an_append_does_not_take_for_its_own_what_came_without_the_lock_meanwhile() {
        // A handler compares nothing after its own appends, which it knows by this stamp: a `cp`
        // over the store during one's sync left the handler with the old rows (0.2.6 found it).
        let dir = tempfile::tempdir().unwrap();
        for name in ["s.tsvz", "s.tsvz.gz", "s.tsv"] {
            let p = dir.path().join(name);
            let mut w = Writer::open(&p).unwrap();
            w.append(&[Record::from_args("k", &["old".into()])])
                .unwrap();
            let mut appended = |over: Option<&[u8]>| {
                let mut decide = |_: &lock::Guard<'_>| {
                    if let Some(bytes) = over {
                        fs::write(&p, bytes).unwrap();
                    }
                    Ok(Some(Batch {
                        payload: (&b"a\t1\n"[..]).into(),
                        member_size: DEFAULT_MEMBER_SIZE,
                        fsync: false,
                    }))
                };
                let done = w.append_decided(&mut decide).unwrap().unwrap();
                done.after == parts::Stamp::of(&fs::metadata(&p).unwrap())
            };
            assert!(appended(None), "{name}: its own");
            assert!(!appended(Some(&[b'\n'; 300])), "{name}: written over");
            assert!(appended(None), "{name}: its own again");
        }
    }

    #[test]
    fn a_writer_never_writes_the_snapshot_marker() {
        // As the first line of a new part, it would make readers skip the parts before it.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, "a\t1\n").unwrap();
        // With a value or without one (§19.10.2).
        for (key, values) in [
            ("#_snapshot_#", vec![]),
            ("#_SNAPSHOT_#", vec![]),
            ("#_snapshot_#", vec!["x".to_string()]),
        ] {
            let marker = Record::Marker {
                key: key.into(),
                values,
            };
            let e = Writer::open(&p).unwrap().append(&[marker]).unwrap_err();
            assert!(e.to_string().contains("§19.10.2"), "{key:?}: {e}");
        }
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "a\t1\n",
            "nothing written"
        );
    }

    #[test]
    fn a_payload_never_writes_the_snapshot_marker_into_a_strict_store() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, "a\t1\n").unwrap();
        for payload in [
            &b"b\t2\n#_SNAPSHOT_#\r\n"[..],
            b"#_snapshot_#\t\n",
            b"#_snapshot_#\tx\n",
            b"\xef\xbb\xbf#_snapshot_#\n",
        ] {
            let e = Writer::open(&p)
                .unwrap()
                .append_payload(payload)
                .unwrap_err();
            assert!(e.to_string().contains("§19.10.2"), "{payload:?}: {e}");
        }
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "a\t1\n",
            "nothing written"
        );
        Writer::open(&p)
            .unwrap()
            .append_payload(b"<#>_snapshot_#\tdata\n")
            .unwrap();
        // The delimiter of the store's variant ends the key: a .csvz store's is a comma.
        let csv = dir.path().join("c.csvz");
        std::fs::write(&csv, "a,1\n").unwrap();
        let e = Writer::open(&csv)
            .unwrap()
            .append_payload(b"#_snapshot_#,\n")
            .unwrap_err();
        assert!(e.to_string().contains("§19.10.2"), "{e}");
        Writer::open(&csv)
            .unwrap()
            .append_payload(b"b,2\n")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&csv).unwrap(), "a,1\nb,2\n");
        // A loose file carries no marker semantics (§19.10.2): there the line is a comment, which a
        // payload may hold; a record is refused, since no reader would read it.
        let loose = dir.path().join("l.tsv");
        let marker = Record::Marker {
            key: "#_snapshot_#".into(),
            values: Vec::new(),
        };
        assert!(Writer::open(&loose).unwrap().append(&[marker]).is_err());
        Writer::open(&loose)
            .unwrap()
            .append_payload(b"#_snapshot_#\n")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&loose).unwrap(), "\n#_snapshot_#\n");
    }

    #[test]
    fn a_marker_record_must_have_a_marker_key() {
        // Else it writes a data row or a tombstone, or, with a line break, lines of its own.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, "a\t1\n").unwrap();
        for key in ["a", "defaults", "#_x_#\nevil", "#_x_", "#__#"] {
            let marker = Record::Marker {
                key: key.into(),
                values: vec!["v".into()],
            };
            let e = Writer::open(&p).unwrap().append(&[marker]).unwrap_err();
            assert!(e.to_string().contains("not a marker key"), "{key:?}: {e}");
        }
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "a\t1\n",
            "nothing written"
        );
        let marker = Record::Marker {
            key: "#_X-y_#".into(),
            values: vec!["v".into()],
        };
        Writer::open(&p).unwrap().append(&[marker]).unwrap();
    }

    #[test]
    fn records_encode_per_variant() {
        let d = |k: &str, v: &[&str]| Record::Data {
            key: k.into(),
            values: v.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(
            enc(d("#k", &["a\tb", "<", "#v"]), TSVZ).unwrap(),
            "<#>k\ta<sep>b\t<lt>\t#v\n"
        );
        assert_eq!(
            enc(d("#_defaults_#", &["x"]), TSVZ).unwrap(),
            "<#>_defaults_#\tx\n"
        );
        assert_eq!(
            enc(
                Record::Tombstone {
                    key: "#_x_#".into()
                },
                TSVZ
            )
            .unwrap(),
            "<#>_x_#\n"
        );
        assert_eq!(
            enc(
                Record::Marker {
                    key: "#_defaults_#".into(),
                    values: vec!["a,b".into()]
                },
                Format {
                    delimiter: b',',
                    strict: true
                }
            )
            .unwrap(),
            "#_defaults_#,a<sep>b\n"
        );
        assert_eq!(
            enc(
                d("k", &["a\0b"]),
                Format {
                    delimiter: 0,
                    strict: true
                }
            )
            .unwrap(),
            "k\0a<sep>b\n"
        );
        assert_eq!(enc(d("k", &["", ""]), TSVZ).unwrap(), "k\t\t\n");
        let loose = Format {
            delimiter: b',',
            strict: false,
        };
        // A loose file's cells as TSVZ.py writes them (`_sanitize`), without the whitespace a
        // reader trims at a cell's end: what reads back as another token is refused.
        assert_eq!(enc(d("k", &["a<b", "#c"]), loose).unwrap(), "k,a<b,#c\n");
        assert_eq!(enc(d("k", &["a,b"]), loose).unwrap(), "k,a<sep>b\n");
        assert_eq!(
            enc(d("k\nl", &["a\nb<sep>", "x<LF>\r"]), loose).unwrap(),
            "k<LF>l,a<LF>b</sep/>,x</LF/>\n"
        );
        assert!(matches!(
            enc(d("k", &["a</sep/>b"]), loose),
            Err(Error::Refused(_))
        ));
    }

    /// A loose file takes no field whose encoding holds the delimiter (`-d e`: `<sep>` has an
    /// `e`), nor a key it could not read back.
    #[test]
    fn a_loose_record_that_could_not_be_read_back_is_refused() {
        let loose = |d: u8| Format {
            delimiter: d,
            strict: false,
        };
        let data = |k: &str, v: &[&str]| Record::Data {
            key: k.into(),
            values: v.iter().map(|v| v.to_string()).collect(),
        };
        let refused = |r: Record, f: Format| matches!(enc(r, f), Err(Error::Refused(_)));
        // The delimiter is a character of the tokens: `h` + the delimiter, or the newline `<LF>`
        // and the token `<sep>`, which a `/` or an `L` delimiter meets in their encodings.
        for (d, field) in [
            (b'<', "h<"),
            (b'>', "h>"),
            (b's', "hs"),
            (b'e', "he"),
            (b'p', "hp"),
            (b'L', "h\nh"),
            (b'F', "h\nh"),
            (b'/', "h<sep>"),
        ] {
            assert!(refused(data("k", &[field]), loose(d)), "{d} {field:?}");
            assert!(refused(data(field, &["1"]), loose(d)), "{d} {field:?}");
        }
        // Any other delimiter is encoded away (`<sep>`), and a field without it is no concern.
        assert_eq!(
            enc(data("k", &["h,llo"]), loose(b',')).unwrap(),
            "k,h<sep>llo\n"
        );
        assert_eq!(enc(data("k", &["hllo"]), loose(b'e')).unwrap(), "kehllo\n");
        for key in ["#tag", " ", " \r", "", "\0a"] {
            assert!(refused(data(key, &["1"]), loose(b'\t')), "{key:?}");
            assert!(refused(data(key, &[]), loose(b'\t')), "{key:?}");
        }
        // `#_defaults_#` is a marker a loose file reads; any other marker is a comment there.
        let marker = |key: &str| Record::Marker {
            key: key.into(),
            values: vec!["a".into()],
        };
        assert_eq!(
            enc(marker("#_defaults_#"), loose(b'\t')).unwrap(),
            "#_defaults_#\ta\n"
        );
        assert!(refused(marker("#_rotate_#"), loose(b'\t')));
        // A key alone is refused as a key with a value is: in a file of one column, or with no
        // keyed line yet, it is a row. (`maint::delete_loose` asks for no tombstone of such a key.)
        let tomb = |key: &str| Record::Tombstone { key: key.into() };
        for key in ["#tag", " ", "\0a"] {
            assert!(refused(tomb(key), loose(b'\t')), "{key:?}");
        }
        assert!(refused(tomb("hello"), loose(b'e')));
        assert_eq!(enc(tomb("k"), loose(b'\t')).unwrap(), "k\n");
    }

    #[test]
    fn records_from_arguments() {
        assert_eq!(
            Record::from_args("#_defaults_#", &[]),
            Record::Marker {
                key: "#_defaults_#".into(),
                values: vec![]
            }
        );
        assert_eq!(
            Record::from_args("k", &[]),
            Record::Tombstone { key: "k".into() }
        );
        assert_eq!(
            Record::from_args("k", &["".into()]),
            Record::Data {
                key: "k".into(),
                values: vec!["".into()]
            }
        );
        assert_eq!(classify_key("#_x_#"), KeyKind::Marker);
        assert_eq!(classify_key("#x"), KeyKind::Data);
    }

    #[test]
    fn tombstones_guard_keys_that_stripping_would_change() {
        assert_eq!(
            tombstones(["a", "b"], true, b'\t'),
            vec![
                Record::Tombstone { key: "a".into() },
                Record::Tombstone { key: "b".into() }
            ]
        );
        let guarded = tombstones(["a", "k "], true, b'\t');
        assert_eq!(guarded.len(), 4);
        assert_eq!(
            guarded[0],
            Record::Marker {
                key: "#_strip_trailing_whites_#".into(),
                values: vec!["false".into()]
            }
        );
        assert_eq!(
            guarded[3],
            Record::Marker {
                key: "#_strip_trailing_whites_#".into(),
                values: vec!["true".into()]
            }
        );
        assert_eq!(
            tombstones(["k "], false, b'\t'),
            vec![Record::Tombstone { key: "k ".into() }]
        );
    }

    #[test]
    fn only_a_key_whose_encoding_ends_in_white_space_is_guarded() {
        // §9.6: in .tsvz a trailing tab is written `<sep>`, which stripping leaves alone.
        assert_eq!(
            tombstones(["k\t"], true, b'\t'),
            vec![Record::Tombstone { key: "k\t".into() }]
        );
        assert_eq!(tombstones(["k "], true, b'\t').len(), 3);
        for d in [b',', b'|', 0] {
            assert_eq!(tombstones(["k\t"], true, d).len(), 3, "{d}");
        }
    }

    fn read(path: &Path) -> Vec<(String, Vec<String>)> {
        let s = Store::open(path, Options::default()).unwrap();
        s.iter().map(|(k, r)| (k.to_string(), r.to_vec())).collect()
    }

    #[test]
    fn appends_create_append_and_cut_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let mut w = Writer::open(&p).unwrap();
        w.append(&[Record::from_args("a", &["1".into()])]).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"a\t1\n");
        fs::write(&p, b"a\t1\ntorn").unwrap();
        let warned = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = warned.clone();
        let mut w =
            Writer::open(&p)
                .unwrap()
                .warnings(Some(std::sync::Arc::new(move |w: &Warning| {
                    sink.lock().unwrap().push(w.message.clone())
                })));
        w.append(&[Record::from_args("b", &["2".into()])]).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"a\t1\nb\t2\n");
        assert_eq!(warned.lock().unwrap().len(), 1);
        Writer::open(dir.path().join("e.tsvz"))
            .unwrap()
            .append(&[])
            .unwrap();
        assert_eq!(fs::read(dir.path().join("e.tsvz")).unwrap(), b"");
    }

    /// Append `text` to `p` as a program that takes no lock does.
    fn echo(p: &Path, text: &str) {
        let mut f = OpenOptions::new().append(true).open(p).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_file_that_is_cut_as_an_append_looks_at_its_end_takes_the_write_once_it_holds_still() {
        // `cp new.tsvz s.tsvz` cuts the file between the look at its size and the read of its last
        // byte, which is then not there (0.2.8: `failed to fill whole buffer`, and the batch was gone);
        // written at once, the batch would be under what the copy writes next.
        for name in ["s.tsvz", "s.tsv"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, "a\t1\nb\t2\n").unwrap();
            let (q, mut cut) = (p.clone(), false);
            another_program(move |at| match at {
                "sized" if !cut => {
                    cut = true;
                    fs::write(&q, "").unwrap();
                }
                "waited" => fs::write(&q, "n\t1\n").unwrap(),
                _ => {}
            });
            let mut w = Writer::open(&p).unwrap();
            w.append(&[Record::from_args("c", &["3".into()])]).unwrap();
            assert_eq!(fs::read_to_string(&p).unwrap(), "n\t1\nc\t3\n", "{name}");
        }
    }

    #[test]
    fn half_a_line_that_goes_on_growing_is_neither_cut_nor_ended() {
        // The end of a copy under way, or of a line that another program writes in two pieces: 0.2.8 cut
        // it off (in a loose file, ended it there), and the rest of it came as a line of its own.
        for name in ["s.tsvz", "s.tsv"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, "a\t1\nb\tha").unwrap();
            let q = p.clone();
            let mut rest = vec!["y\nc\t3\n", "lfwa"];
            another_program(move |at| {
                if at == "waited" {
                    echo(&q, rest.pop().expect("waited for more than once too often"));
                }
            });
            let warned = std::sync::Arc::new(std::sync::Mutex::new(0));
            let count = warned.clone();
            let mut w = Writer::open(&p).unwrap();
            w = w.warnings(Some(std::sync::Arc::new(move |_: &Warning| {
                *count.lock().unwrap() += 1
            })));
            let begun = std::time::Instant::now();
            w.append(&[Record::from_args("d", &["4".into()])]).unwrap();
            assert!(begun.elapsed() >= 2 * HOLD_STILL, "{name}: no wait");
            let got = fs::read_to_string(&p).unwrap();
            assert_eq!(got, "a\t1\nb\thalfway\nc\t3\nd\t4\n", "{name}");
            assert_eq!(*warned.lock().unwrap(), 0, "{name}");
        }
    }

    #[test]
    fn a_file_that_twice_ends_before_its_size_is_an_error() {
        // Not a copy, but a file whose size is not what can be read of it, as an SMB mount can say for as
        // long as the file is open: an append that looked again until it was would never end.
        for name in ["s.tsvz", "s.tsv"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, "a\t1\n").unwrap();
            let (q, mut looks) = (p.clone(), 0);
            another_program(move |at| match at {
                "sized" => {
                    looks += 1;
                    assert!(looks < 3, "looked at without end");
                    fs::write(&q, "").unwrap()
                }
                "waited" => fs::write(&q, "a\t1\n").unwrap(),
                _ => {}
            });
            let mut w = Writer::open(&p).unwrap();
            let e = w.append(&[Record::from_args("c", &["3".into()])]);
            let e = e.unwrap_err().to_string();
            assert!(e.contains("ends before the 4 bytes"), "{name}: {e}");
            assert_eq!(fs::read(&p).unwrap(), b"", "{name}: nothing written");
        }
    }

    #[test]
    fn an_append_goes_on_while_other_files_are_put_in_the_store_s_place() {
        // 0.2.8 gave up after three (`the active part kept changing`), for no reason that it told.
        for name in ["s.tsvz", "s.tsv", "s.tsvz.gz"] {
            for moved_away in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(name);
                fs::write(&p, "").unwrap();
                let (q, new, mut left) = (p.clone(), dir.path().join("new"), 10);
                another_program(move |at| {
                    // `mv new s.tsvz` as it waits for the lock; or `mv s.tsvz old`, and the new one put
                    // there only once the open has found nothing
                    match at {
                        "opened" if !moved_away && left > 0 => {
                            left -= 1;
                            fs::write(&new, "").unwrap();
                            fs::rename(&new, &q).unwrap();
                        }
                        "listed" if moved_away && left > 0 => {
                            left -= 1;
                            fs::rename(&q, new.with_extension(left.to_string())).unwrap();
                        }
                        "gone" => fs::write(&q, "").unwrap(),
                        _ => {}
                    }
                });
                let mut w = Writer::open(&p).unwrap();
                let begun = Instant::now();
                w.append(&[Record::from_args("c", &["3".into()])]).unwrap();
                // Each time that it was gone: a mount can go on listing it, and would keep a CPU busy.
                let waited = begun.elapsed() >= 10 * HOLD_STILL;
                assert!(waited || !moved_away, "{name}: no wait");
                assert_eq!(
                    read(&p),
                    [("c".to_string(), vec!["3".to_string()])],
                    "{name}"
                );
            }
        }
    }

    /// Put a link to `target` at `name`, in one step.
    fn relink(target: &Path, name: &Path) {
        let new = name.with_extension("new");
        std::os::unix::fs::symlink(target, &new).unwrap();
        fs::rename(&new, name).unwrap();
    }

    #[test]
    fn a_name_that_opens_another_file_than_it_names_is_an_error() {
        // On macOS `stat` of a link to /dev/stdout and `fstat` of the file that it opens give two devices,
        // so no turn finds the name to lead to its file: an append went round without end. Here a link
        // leads to one file as it is opened and to another as it is looked at, and neither file changes.
        for name in ["s.tsvz", "s.tsv"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let (opened, looked) = (dir.path().join("opened"), dir.path().join("looked"));
            fs::write(&opened, "a\t1\n").unwrap();
            fs::write(&looked, "b\t2\n").unwrap();
            relink(&opened, &p);
            let (q, one, other, mut turns) = (p.clone(), opened.clone(), looked.clone(), 0);
            another_program(move |at| match at {
                "listed" => relink(&one, &q),
                "opened" => {
                    turns += 1;
                    assert!(turns < 10, "goes round without end");
                    relink(&other, &q);
                }
                _ => {}
            });
            let done = Writer::open(&p)
                .unwrap()
                .append(&[Record::from_args("c", &["3".into()])]);
            let e = done.unwrap_err().to_string();
            assert!(e.contains("not the one that its stat"), "{name}: {e}");
            assert_eq!(fs::read_to_string(&opened).unwrap(), "a\t1\n", "{name}");
            assert_eq!(fs::read_to_string(&looked).unwrap(), "b\t2\n", "{name}");
        }
    }

    #[test]
    fn an_append_goes_on_while_two_files_take_turns_at_the_store_s_name() {
        // Links to the same two files, renamed over the store in turn: each turn can open the file that the
        // one before opened and find the name at the other, as where a name never leads to what it opens.
        // Their change times tell the two apart.
        for name in ["s.tsvz", "s.tsv"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let (a, b, new) = (
                dir.path().join("a"),
                dir.path().join("b"),
                dir.path().join("t"),
            );
            fs::write(&a, "").unwrap();
            fs::write(&b, "").unwrap();
            fs::hard_link(&a, &p).unwrap();
            let (q, one, other, mut left) = (p.clone(), a.clone(), b.clone(), 10);
            let put = move |file: &Path| {
                fs::hard_link(file, &new).unwrap();
                fs::rename(&new, &q).unwrap();
                let _ = fs::remove_file(&new); // (renamed onto a link of the same file, it stays)
            };
            another_program(move |at| match at {
                "listed" if left > 0 => put(&one),
                "opened" if left > 0 => {
                    left -= 1;
                    put(&other);
                }
                _ => {}
            });
            Writer::open(&p)
                .unwrap()
                .append(&[Record::from_args("c", &["3".into()])])
                .unwrap();
            assert_eq!(fs::read_to_string(&b).unwrap(), "c\t3\n", "{name}");
            assert_eq!(fs::read_to_string(&a).unwrap(), "", "{name}");
        }
    }

    /// The fault itself: Linux has no such name.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_append_to_a_link_to_an_open_descriptor_is_an_error() {
        use std::os::fd::AsRawFd;
        for name in ["s.tsvz", "s.tsv"] {
            let dir = tempfile::tempdir().unwrap();
            let (real, p) = (dir.path().join("real"), dir.path().join(name));
            fs::write(&real, "a\t1\n").unwrap();
            let held = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&real)
                .unwrap();
            std::os::unix::fs::symlink(format!("/dev/fd/{}", held.as_raw_fd()), &p).unwrap();
            let mut turns = 0;
            another_program(move |at| {
                if at == "opened" {
                    turns += 1;
                    assert!(turns < 10, "goes round without end");
                }
            });
            let done = Writer::open(&p)
                .unwrap()
                .append(&[Record::from_args("c", &["3".into()])]);
            let e = done.unwrap_err().to_string();
            assert!(e.contains("not the one that its stat"), "{name}: {e}");
            assert_eq!(fs::read_to_string(&real).unwrap(), "a\t1\n", "{name}");
        }
    }

    #[test]
    fn the_warning_of_a_cut_tail_is_sent_after_the_lock_is_let_go() {
        // The callback asks, from another process, whether the part is locked: it is not, so the
        // lock is let go before the warning is sent. The lock taken here is the open file
        // description lock (`flock` on macOS); the classic fallback has tests of its own in
        // lock.rs.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, b"a\t1\ntorn").unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (sink, part) = (seen.clone(), p.clone());
        let mut w =
            Writer::open(&p)
                .unwrap()
                .warnings(Some(std::sync::Arc::new(move |_: &Warning| {
                    sink.lock().unwrap().push(lock::locked_elsewhere(&part))
                })));
        w.append(&[Record::from_args("b", &["2".into()])]).unwrap();
        assert_eq!(*seen.lock().unwrap(), [false], "locked while it was sent");
        assert_eq!(fs::read(&p).unwrap(), b"a\t1\nb\t2\n");
    }

    #[test]
    fn appends_go_to_the_last_part() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("s.tsvz"), "a\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.f"), "b\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.10"), "c\t3\n").unwrap();
        Writer::open(dir.path().join("s.tsvz"))
            .unwrap()
            .append(&[Record::Tombstone { key: "a".into() }])
            .unwrap();
        assert_eq!(
            fs::read(dir.path().join("s.tsvz.10")).unwrap(),
            b"c\t3\na\n"
        );
        assert_eq!(fs::read(dir.path().join("s.tsvz")).unwrap(), b"a\t1\n");
    }

    #[test]
    fn compressed_appends_add_members() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let mut w = Writer::open(&p).unwrap().member_size(16);
        w.append(&[
            Record::from_args("a", &["1".into()]),
            Record::from_args("bbbbbbbbbbbbbbbbbbbb", &["2".into()]),
        ])
        .unwrap();
        let first = fs::read(&p).unwrap();
        w.append(&[Record::from_args("c", &["3".into()])]).unwrap();
        let all = fs::read(&p).unwrap();
        assert!(all.starts_with(&first));
        assert_eq!(
            crate::codec::items(crate::name::Codec::Gzip, &all)
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            read(&p).into_iter().map(|r| r.0).collect::<Vec<_>>(),
            vec!["a", "bbbbbbbbbbbbbbbbbbbb", "c"]
        );
    }

    #[test]
    fn a_compressed_stores_last_line_is_never_joined_by_an_append() {
        // The text of one that was compressed by hand after a torn write can end within a line: the row
        // appended was read as more of it, so that `k` had the cells `va` and `1`, and `a` was set nowhere.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let gz = |t: &[u8]| codec::encode_member(name::Codec::Gzip, t).unwrap();
        let row = |k: &str| Record::from_args(k, &["1".into()]);
        for decided in [false, true] {
            fs::write(&p, gz(b"x\t1\nk\tv")).unwrap();
            let mut w = Writer::open(&p).unwrap();
            if decided {
                let mut decide = |_: &lock::Guard<'_>| {
                    Ok(Some(Batch {
                        payload: (&b"a\t1\n"[..]).into(),
                        member_size: DEFAULT_MEMBER_SIZE,
                        fsync: false,
                    }))
                };
                w.append_decided(&mut decide).unwrap();
            } else {
                w.append(&[row("a")]).unwrap();
            }
            assert_eq!(text_at(&p), "x\t1\nk\tv\na\t1\n");
            w.append(&[]).unwrap();
            assert_eq!(text_at(&p), "x\t1\nk\tv\na\t1\n", "nothing was appended");
        }
        // Nothing comes before the first row of a file that holds nothing, one another program emptied too.
        fs::write(&p, "").unwrap();
        Writer::open(&p).unwrap().append(&[row("a")]).unwrap();
        assert_eq!(text_at(&p), "a\t1\n");
        let at = p.clone();
        another_program(move |step| {
            if step == "listed" {
                fs::write(&at, "").unwrap();
            }
        });
        Writer::open(&p).unwrap().append(&[row("b")]).unwrap();
        another_program(|_| {});
        assert_eq!(text_at(&p), "b\t1\n");
    }

    #[test]
    fn a_first_key_that_begins_with_a_byte_order_mark_reads_back() {
        // A mark that begins a file is the file's, so the key lost it, and one whose next character is
        // `#` was a comment: the row was gone.
        let dir = tempfile::tempdir().unwrap();
        for name in ["s.tsvz", "s.tsvz.gz"] {
            for there in [false, true] {
                let p = dir.path().join(name);
                if there {
                    fs::write(&p, "").unwrap();
                }
                for key in ["\u{feff}#id", "\u{feff}b"] {
                    Writer::open(&p)
                        .unwrap()
                        .append(&[Record::from_args(key, &["1".into()])])
                        .unwrap();
                }
                let keys: Vec<String> = read(&p).into_iter().map(|r| r.0).collect();
                assert_eq!(keys, ["\u{feff}#id", "\u{feff}b"], "{name}, {there}");
                assert_eq!(text_at(&p), "\n\u{feff}#id\t1\n\u{feff}b\t1\n");
                fs::remove_file(&p).unwrap();
            }
        }
    }

    #[test]
    fn a_compressed_store_that_may_be_added_to_and_not_read_takes_an_append() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let mut w = Writer::open(&p).unwrap();
        let row = |k: &str| [Record::from_args(k, &["1".into()])];
        w.append(&row("a")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let may = |mode| fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        may(0o200);
        w.append(&row("b")).unwrap();
        may(0o600);
        assert_eq!(read(&p).len(), 2);
    }

    #[test]
    fn a_checksum_segment_goes_on_over_the_appends_to_a_compressed_store() {
        // Its digest is of the lines between the two markers, so none may come in between that nobody wrote.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let mut w = Writer::open(&p).unwrap();
        let digest = format!("{:08x}", crc32fast::hash(b"a\t1\nb\t1\n"));
        for line in [
            "#_checksum_crc32_#\n".to_string(),
            "a\t1\n".into(),
            "b\t1\n".into(),
            format!("#_checksum_crc32_#\t{digest}\n"),
        ] {
            w.append_payload(line.as_bytes()).unwrap();
        }
        let verify = crate::Options {
            verify: true,
            ..Default::default()
        };
        let read = crate::Store::open(&p, verify).unwrap();
        assert!(read.has_checksums() && read.mismatches().is_empty());
    }

    #[test]
    fn an_append_that_sets_a_member_size_is_written_at_the_size_it_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let row = |k: &str| Record::from_args(k, &["v".repeat(20)]);
        let marker = Record::Marker {
            key: "#_MEMBER_SIZE_#".into(),
            values: vec!["30".into()],
        };
        let mut w = Writer::open(&p).unwrap();
        w.append(&[row("a"), row("b"), marker, row("c"), row("d")])
            .unwrap();
        let members: Vec<usize> =
            crate::codec::items(crate::name::Codec::Gzip, &fs::read(&p).unwrap())
                .unwrap()
                .iter()
                .map(|i| match i {
                    crate::codec::Item::Data(out) => out.iter().filter(|&&b| b == b'\n').count(),
                    other => panic!("{other:?}"),
                })
                .collect();
        // One batch, one member size (§16.7 is a SHOULD, as TSVZ.py takes it): all five lines in
        // one 1 MiB member, where 30 bytes would give c and d one each.
        assert_eq!(members, [5]);
    }

    /// Wait until a thread waits at the lock of `path`.
    fn until_waiting(path: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while lock::waiters_on(path) == 0 {
            assert!(std::time::Instant::now() < deadline, "no writer came");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_write_that_waited_for_the_lock_goes_to_the_part_the_store_names_then() {
        // While a writer waits for the lock on part 0, a new part is started and part 0
        // rotated away (renamed `.0.rotated`): the write must not land in the rotated file.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let held = OpenOptions::new().append(true).open(&p).unwrap();
        let guard = lock::lock(&held).unwrap();
        let store = p.clone();
        let writer = std::thread::spawn(move || {
            Writer::open(&store)
                .unwrap()
                .append(&[Record::from_args("b", &["2".into()])])
        });
        until_waiting(&p);
        fs::write(dir.path().join("s.tsvz.1"), "c\t3\n").unwrap();
        let rotated = dir.path().join("s.tsvz.0.rotated");
        fs::rename(&p, &rotated).unwrap();
        drop(guard);
        writer.join().unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(&rotated).unwrap(),
            "a\t1\n",
            "into the rotated part"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap(),
            "c\t3\nb\t2\n"
        );
    }

    /// Run this thread's clock a minute ahead, so that the directory of `store` looks last
    /// changed a minute ago; None (the test is skipped) where its timestamp is not trusted.
    fn kept_and_aged(store: &Path) -> Option<parts::RunAhead> {
        parts::fine_times(store).then(|| parts::RunAhead::by(60))
    }

    use parts::listings;

    #[test]
    fn a_write_lists_the_parts_once_where_the_kept_directory_shows_no_change() {
        // The part chosen from the listing is still the active one after the lock: the
        // directory's timestamp, kept and old, shows no name made, renamed or removed since.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let one = dir.path().join("s.tsvz.1");
        fs::write(&one, "b\t2\n").unwrap();
        let Some(_ahead) = kept_and_aged(&p) else {
            return;
        };
        let before = listings();
        Writer::open(&p)
            .unwrap()
            .append(&[Record::from_args("c", &["3".into()])])
            .unwrap();
        assert_eq!(listings() - before, 1);
        assert_eq!(fs::read_to_string(&one).unwrap(), "b\t2\nc\t3\n");
    }

    #[test]
    fn a_write_lists_the_parts_again_after_the_lock_where_the_directory_is_not_kept() {
        // On mergerfs, NFS, SMB, … an old, unchanged timestamp proves nothing.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let one = dir.path().join("s.tsvz.1");
        fs::write(&one, "b\t2\n").unwrap();
        let Some(_ahead) = kept_and_aged(&p) else {
            return;
        };
        let before = listings();
        Writer::open(&p)
            .unwrap()
            .dirs(parts::DirTrust::not_kept())
            .append(&[Record::from_args("c", &["3".into()])])
            .unwrap();
        assert_eq!(listings() - before, 2);
    }

    #[test]
    fn a_write_lists_the_parts_again_after_the_lock_where_part_0_is_a_link() {
        // Part 0 is listed by its target, which the directory's timestamp does not follow.
        let root = tempfile::tempdir().unwrap();
        let (d, o) = (root.path().join("d"), root.path().join("o"));
        fs::create_dir(&d).unwrap();
        fs::create_dir(&o).unwrap();
        let real = o.join("real.tsvz");
        fs::write(&real, "a\t1\n").unwrap();
        let p = d.join("s.tsvz");
        std::os::unix::fs::symlink(&real, &p).unwrap();
        let Some(_ahead) = kept_and_aged(&d.join("other.tsvz")) else {
            return;
        };
        let before = listings();
        Writer::open(&p)
            .unwrap()
            .append(&[Record::from_args("b", &["2".into()])])
            .unwrap();
        assert_eq!(listings() - before, 2);
        assert_eq!(fs::read_to_string(&real).unwrap(), "a\t1\nb\t2\n");
    }

    #[test]
    fn a_loose_store_s_writer_does_not_look_at_its_directory() {
        // A loose file is one file (§20.2.4): its directory is never listed, so its timestamp
        // would tell nothing.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "a\t1\n").unwrap();
        let looks = || parts::stats() + parts::asked();
        let before = looks();
        Writer::open(&p)
            .unwrap()
            .append(&[Record::from_args("b", &["2".into()])])
            .unwrap();
        assert_eq!(looks() - before, 0);
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\t1\nb\t2\n");
    }

    #[test]
    fn a_write_lists_the_parts_again_after_the_lock_where_the_directory_changed_just_now() {
        // A timestamp this recent may not show a name made within the same tick.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let before = listings();
        Writer::open(&p)
            .unwrap()
            .append(&[Record::from_args("b", &["2".into()])])
            .unwrap();
        assert_eq!(listings() - before, 2);
    }

    #[test]
    fn a_part_started_while_the_writer_waits_takes_the_write_in_a_kept_directory_too() {
        // The directory was listed while its timestamp was old: the new part moves it, so the
        // parts are listed again after the lock and the write goes to the new part (§17.7).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let one = dir.path().join("s.tsvz.1");
        fs::write(&one, "b\t2\n").unwrap();
        let Some(_ahead) = kept_and_aged(&p) else {
            return;
        };
        let held = OpenOptions::new().append(true).open(&one).unwrap();
        let guard = lock::lock(&held).unwrap();
        let store = p.clone();
        let writer = std::thread::spawn(move || {
            let _ahead = parts::RunAhead::by(60);
            Writer::open(&store)
                .unwrap()
                .append(&[Record::from_args("c", &["3".into()])])
        });
        until_waiting(&one);
        fs::write(dir.path().join("s.tsvz.2"), "").unwrap();
        drop(guard);
        writer.join().unwrap().unwrap();
        assert_eq!(fs::read_to_string(&one).unwrap(), "b\t2\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("s.tsvz.2")).unwrap(),
            "c\t3\n"
        );
    }

    #[test]
    fn a_write_that_waited_for_the_lock_goes_to_the_part_started_meanwhile() {
        // Another writer starts a new part while this one waits for the lock on the active
        // part: the write goes to the new last part, not to the one now before it (§17.7).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let one = dir.path().join("s.tsvz.1");
        fs::write(&one, "b\t2\n").unwrap();
        let held = OpenOptions::new().append(true).open(&one).unwrap();
        let guard = lock::lock(&held).unwrap();
        let store = p.clone();
        let writer = std::thread::spawn(move || {
            Writer::open(&store)
                .unwrap()
                .append(&[Record::from_args("c", &["3".into()])])
        });
        until_waiting(&one);
        fs::write(dir.path().join("s.tsvz.2"), "").unwrap();
        drop(guard);
        writer.join().unwrap().unwrap();
        assert_eq!(fs::read_to_string(&one).unwrap(), "b\t2\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("s.tsvz.2")).unwrap(),
            "c\t3\n"
        );
    }

    #[test]
    fn a_last_part_that_stays_missing_is_reported_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("nowhere"), dir.path().join("s.tsvz.1"))
            .unwrap();
        another_program(|at| assert_ne!(at, "gone", "listed again, without end"));
        let err = Writer::open(&p)
            .unwrap()
            .append(&[Record::from_args("b", &["2".into()])])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("s.tsvz.1") && !err.contains("kept changing"),
            "{err}"
        );
        assert!(
            !dir.path().join("nowhere").exists(),
            "the link's target is not made"
        );
    }

    #[test]
    fn a_file_that_cannot_be_synced_takes_the_write_all_the_same() {
        // A device has no sync: 0.2.12 answered `Invalid argument` for a write that was made. Any other error
        // is one, also what a file system answers that a disk error made read-only since the write: 0.2.12 said
        // so, and the row may never reach the disk.
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("f")).unwrap();
        let fails = |errno| match errno {
            libc::EINVAL => sync(&file, |_| Err(io::Error::from_raw_os_error(libc::EINVAL))),
            libc::EROFS => sync(&file, |_| Err(io::Error::from_raw_os_error(libc::EROFS))),
            libc::ENOTSUP => sync(&file, |_| Err(io::Error::from_raw_os_error(libc::ENOTSUP))),
            _ => sync(&file, |_| Err(io::Error::from_raw_os_error(libc::EIO))),
        };
        for errno in [libc::EINVAL, libc::ENOTSUP] {
            fails(errno).unwrap();
        }
        for errno in [libc::EIO, libc::EROFS] {
            assert_eq!(fails(errno).unwrap_err().raw_os_error(), Some(errno));
        }
        sync(&file, File::sync_all).unwrap();
        let p = dir.path().join("s.tsvz");
        std::os::unix::fs::symlink("/dev/null", &p).unwrap();
        let mut w = Writer::open(&p).unwrap().fsync(true);
        w.append(&[Record::from_args("k", &["v".into()])]).unwrap();
    }

    #[test]
    fn bytes_beyond_the_end_of_a_file_truncated_meanwhile_are_none_not_an_error() {
        // `last_line` takes a length, then reads the bytes before it: another process may truncate
        // the file between the two.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "a\t1\nb\t2\n").unwrap();
        let file = File::open(&p).unwrap();
        assert_eq!(bytes_at(&file, 4, 4).unwrap().unwrap(), b"b\t2\n");
        fs::write(&p, "a\t1\n").unwrap(); // the same inode, shorter
        assert_eq!(bytes_at(&file, 4, 4).unwrap(), None);
        assert_eq!(bytes_at(&file, 0, 0).unwrap().unwrap(), b"");
    }

    #[test]
    fn a_loose_files_unterminated_last_line_is_ended_before_an_append() {
        // TSVZ.py reads it as a row, and ends it before it appends; a store's is cut (§4.3).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "a\t1\nb\t2").unwrap();
        Writer::open(&p)
            .unwrap()
            .append(&[Record::from_args("c", &["3".into()])])
            .unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"a\t1\nb\t2\nc\t3\n");
    }

    #[test]
    fn a_row_stays_though_a_block_that_ends_within_a_line_comes_right_before_it() {
        // `prog >> store &` writes in blocks: the row went on in the block's last line, told as written, and was gone.
        for name in ["s.tsvz", "s.tsv", "s.tsvz.gz", "s.tsvz.zst"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let codec = name::split_codec(name).1;
            let put = move |text: &str| match codec {
                Some(codec) => codec::encode_member(codec, text.as_bytes()).unwrap(),
                None => text.into(),
            };
            fs::write(&p, put("a\t1\n")).unwrap();
            let mut w = Writer::open(&p).unwrap();
            for (block, empty_behind, read) in [
                (
                    "w1\t1\nw2\tva",
                    false,
                    "w1\t1\nw2\tvak\t5\nm\t6\n\nk\t5\nm\t6\n",
                ),
                // (an empty member behind it, as `bgzip` ends each of its outputs with one, ends no line)
                (
                    "x1\t1\nx2\tva",
                    true,
                    "x1\t1\nx2\tvak\t5\nm\t6\n\nk\t5\nm\t6\n",
                ),
                ("w3\t3\n", false, "w3\t3\nk\t5\nm\t6\n"), // (written once behind whole lines)
            ] {
                let (at, mut came) = (p.clone(), false);
                let before = text_at(&p);
                let mut block = put(block);
                if empty_behind {
                    block.extend(put(""));
                }
                another_program(move |step| {
                    if step == "encoded" && !came {
                        came = true;
                        let mut f = OpenOptions::new().append(true).open(&at).unwrap();
                        f.write_all(&block).unwrap();
                    }
                });
                let done = w.append_at(b"k\t5\nm\t6\n", DEFAULT_MEMBER_SIZE).unwrap();
                another_program(|_| {});
                assert_eq!(text_at(&p), before + read, "{name}");
                assert!(done.after == done.before, "{name}: taken for its own alone");
            }
        }
    }

    /// What the file at `p` holds, decompressed.
    fn text_at(p: &Path) -> String {
        let bytes = fs::read(p).unwrap();
        let Some(codec) = name::split_codec(p.to_str().unwrap()).1 else {
            return String::from_utf8_lossy(&bytes).into_owned();
        };
        let mut out = Vec::new();
        for item in codec::items(codec, &bytes).unwrap() {
            match item {
                codec::Item::Data(d) => out.extend_from_slice(&d),
                other => panic!("{other:?}"),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn a_loose_row_is_written_as_wide_as_the_files_first_keyed_line() {
        // A strict reader leaves a shorter row out, and goes on giving the key's old one (0.2.8 wrote
        // it as it was). (the file, what is written, what that is in the file)
        #[rustfmt::skip]
        let table = [
            ("id\tv\tw\nx\t1\t2\n", "x\tNEW\n", "x\tNEW\t\n"),
            ("x\t1\t2\n", "x\tNEW\n#_defaults_#\tP\ny\t\tb\n", "x\tNEW\t\n#_defaults_#\tP\t\ny\t\tb\n"),
            // a `#_defaults_#` line and a deletion are keyed lines, a comment is none, on line 1 either
            ("#_defaults_#\tP\tQ\n", "x\t1\n", "x\t1\t\n"),
            ("#h\n\n#c\ta\tb\tc\n \t1\na\t\t\nb\t1\n", "x\t1\n", "x\t1\t\n"),
            ("#id\tv\tw\n", "x\t1\n", "x\t1\n"),
            // but behind a byte-order mark, where it is no comment to a reader
            ("\u{feff}#id\tv\tw\n", "x\t1\n", "x\t1\t\n"),
            // a wider row is whole, and what holds no value as it was: a deletion, a row of one column
            ("x\t1\n", "x\t1\t2\t3\n", "x\t1\t2\t3\n"),
            ("x\t1\t2\n", "x\nx\t\n", "x\nx\t\n"),
            ("a\nb\n", "c\nd\t1\n", "c\nd\t1\n"),
            // where no line is keyed yet, the first that is written says it, a deletion too
            ("#h\n", "x\t1\t2\ny\t1\nz\nw\t1\t2\t3\n", "x\t1\t2\ny\t1\t\nz\nw\t1\t2\t3\n"),
            ("", "x\ny\t1\nz\t1\t2\n", "x\ny\t1\nz\t1\t2\n"),
            ("a\t1\t2\r\n", "x\t1\n", "x\t1\t\n"),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (i, (text, rows, want)) in table.into_iter().enumerate() {
            let put = |p: &Path, text: &str| {
                let bytes = match name::split_codec(p.to_str().unwrap()).1 {
                    Some(codec) if !text.is_empty() => {
                        codec::encode_member(codec, text.as_bytes()).unwrap()
                    }
                    _ => text.into(),
                };
                fs::write(p, bytes).unwrap();
            };
            for ext in ["tsv", "tsv.gz", "csv"] {
                let d = |s: &str| match ext {
                    "csv" => s.replace('\t', ","),
                    _ => s.to_string(),
                };
                let p = dir.path().join(format!("{i}.{ext}"));
                put(&p, &d(text));
                Writer::open(&p)
                    .unwrap()
                    .append_payload(d(rows).as_bytes())
                    .unwrap();
                let got = text_at(&p);
                let got = got.strip_prefix(&d(text)).unwrap();
                let got = got.strip_prefix('\n').unwrap_or(got); // (a compressed append's)
                assert_eq!(got, d(want), "{i} {ext}");
            }
        }
        // The last line, which no newline ends, is a line; and a file that the append makes.
        let p = dir.path().join("t.tsv");
        fs::write(&p, "a\t1\t2").unwrap();
        let mut w = Writer::open(&p).unwrap();
        w.append(&[Record::from_args("x", &["1".into()])]).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\t1\t2\nx\t1\t\n");
        let p = dir.path().join("n.tsv");
        let rows = [
            Record::from_args("a", &["1".into(), "2".into()]),
            Record::from_args("x", &["1".into()]),
        ];
        Writer::open(&p).unwrap().append(&rows).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "\na\t1\t2\nx\t1\t\n");
    }

    #[test]
    fn the_first_keyed_line_is_found_wherever_a_loose_file_has_it() {
        // Behind more comments than a page holds, longer than a page itself, over the end of a page
        // and of a member, for each codec.
        use crate::name::Codec::{Bzip2, Gzip, Xz, Zstd};
        let comments: String = (0..2000).map(|i| format!("# note {i}\n")).collect();
        let wide = format!("k\t{}\t\n", "v".repeat(300_000));
        let dir = tempfile::tempdir().unwrap();
        for (ext, codec) in [
            ("", None),
            (".gz", Some(Gzip)),
            (".bz2", Some(Bzip2)),
            (".xz", Some(Xz)),
            (".zst", Some(Zstd)),
        ] {
            if codec.is_some_and(|c| !c.supported()) {
                continue;
            }
            for (i, pieces) in [
                [&comments[..], "k\t1\t2\n"],
                [&comments[..], &wide],
                ["#h\nk\t1", "\t2\nz\t1\n"],
                ["\n", "k\t1\t2\n"],
            ]
            .iter()
            .enumerate()
            {
                let p = dir.path().join(format!("{i}.tsv{ext}"));
                let mut bytes = Vec::new();
                for piece in pieces {
                    match codec {
                        Some(c) => bytes.extend(codec::encode_member(c, piece.as_bytes()).unwrap()),
                        None => bytes.extend_from_slice(piece.as_bytes()),
                    }
                }
                fs::write(&p, bytes).unwrap();
                let mut w = Writer::open(&p).unwrap();
                w.append(&[Record::from_args("x", &["1".into()])]).unwrap();
                assert!(text_at(&p).ends_with("\nx\t1\t\n"), "{i} {ext}");
            }
        }
    }

    #[test]
    fn a_loose_row_is_as_wide_as_the_file_says_once_it_is_locked() {
        // Rewritten while the append waited for its lock.
        for name in ["s.tsv", "s.tsv.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let stored = |text: &str| match name {
                "s.tsv" => text.as_bytes().to_vec(),
                _ => codec::encode_member(name::Codec::Gzip, text.as_bytes()).unwrap(),
            };
            fs::write(&p, stored("a\t1\n")).unwrap();
            let (q, new) = (p.clone(), stored("a\t1\t2\t3\n"));
            another_program(move |at| {
                if at == "opened" {
                    fs::write(&q, &new).unwrap();
                }
            });
            let mut w = Writer::open(&p).unwrap();
            w.append(&[Record::from_args("x", &["1".into()])]).unwrap();
            assert!(text_at(&p).ends_with("\nx\t1\t\t\n"), "{name}");
        }
    }

    #[cfg(target_os = "linux")] // (elsewhere a device may take no lock)
    #[test]
    fn a_device_at_a_loose_files_name_is_not_read() {
        // /dev/zero has no first line, and no end; a terminal has no start to seek to.
        for device in ["/dev/zero", "/dev/ptmx"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsv");
            std::os::unix::fs::symlink(device, &p).unwrap();
            let mut w = Writer::open(&p).unwrap();
            w.append(&[Record::from_args("x", &["1".into()])]).unwrap();
        }
    }

    #[cfg(target_os = "linux")] // (elsewhere no file can be made that takes no more)
    #[test]
    fn a_failed_write_is_cut_back_to_what_another_program_appended_meanwhile() {
        // By a program that takes no lock, while a pop decided: its row went with the pop's batch.
        use std::os::fd::{AsRawFd, FromRawFd};
        for name in ["s.tsvz", "s.tsv", "s.tsvz.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            // SAFETY: the name ends in a NUL, and the descriptor is this test's alone. (Asked for by its
            // number: glibc before 2.27, as on CentOS 7, has no `memfd_create`, and no test would link.)
            let mut f = unsafe {
                let fd = libc::syscall(
                    libc::SYS_memfd_create,
                    c"s".as_ptr(),
                    libc::MFD_ALLOW_SEALING,
                );
                assert!(fd >= 0, "{}", io::Error::last_os_error());
                File::from_raw_fd(fd as i32)
            };
            std::os::unix::fs::symlink(format!("/proc/self/fd/{}", f.as_raw_fd()), &p).unwrap();
            f.write_all(b"a\t1\n").unwrap();
            let mut w = Writer::open(&p).unwrap();
            let done = w.append_decided(&mut |_| {
                f.write_all(b"b\t2\n").unwrap();
                // SAFETY: a call on a descriptor that is open. From here on the file grows no more.
                let sealed =
                    unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_GROW) };
                assert_eq!(sealed, 0, "{}", io::Error::last_os_error());
                Ok(Some(Batch {
                    payload: (&b"c\t3\n"[..]).into(),
                    member_size: DEFAULT_MEMBER_SIZE,
                    fsync: false,
                }))
            });
            assert!(done.is_err(), "{name}: written");
            assert_eq!(fs::read(&p).unwrap(), b"a\t1\nb\t2\n", "{name}");
        }
    }

    #[test]
    fn a_compressed_loose_files_last_line_is_never_joined_by_an_append() {
        // Its decoded text may not end with a newline, which an append does not decode to see:
        // each member it appends to a file that holds something begins with one (an empty line,
        // read as nothing), so the last line is ended (0.2.1 joined it: `b<TAB>2c<TAB>3`).
        use crate::name::Codec;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv.gz");
        let text = text_at;
        let row = |k: &str, v: &str| Record::from_args(k, &[v.into()]);
        fs::write(
            &p,
            crate::codec::encode_member(Codec::Gzip, b"a\t1\nb\t2").unwrap(),
        )
        .unwrap();
        Writer::open(&p).unwrap().append(&[row("c", "3")]).unwrap();
        assert_eq!(text(&p), "a\t1\nb\t2\nc\t3\n");
        assert_eq!(
            read(&p),
            [("a", "1"), ("b", "2"), ("c", "3")].map(|(k, v)| (k.to_string(), vec![v.to_string()]))
        );
        // A file that exists and holds nothing gets none: its first line is the row.
        let q = dir.path().join("e.tsv.gz");
        fs::write(&q, "").unwrap();
        Writer::open(&q).unwrap().append(&[row("c", "3")]).unwrap();
        assert_eq!(text(&q), "c\t3\n");
        Writer::open(&q).unwrap().append(&[row("d", "4")]).unwrap();
        assert_eq!(text(&q), "c\t3\n\nd\t4\n");
        // One that another program filled while the append waited for its lock holds something.
        fs::write(&q, "").unwrap();
        let holder = OpenOptions::new().append(true).open(&q).unwrap();
        let held = lock::lock(&holder).unwrap();
        let appending = {
            let (q, row) = (q.clone(), row("c", "3"));
            std::thread::spawn(move || Writer::open(&q).unwrap().append(&[row]).unwrap())
        };
        until_waiting(&q);
        fs::write(
            &q,
            crate::codec::encode_member(Codec::Gzip, b"b\t2").unwrap(),
        )
        .unwrap();
        drop(held);
        appending.join().unwrap();
        assert_eq!(text(&q), "b\t2\nc\t3\n");
    }

    #[test]
    fn an_append_of_nothing_to_a_compressed_loose_file_writes_nothing() {
        // `set f.tsv.gz -` with empty input, or comments only, appends no record: no member, so a
        // job that pipes in a possibly empty list does not grow the file (0.2.1 wrote nothing;
        // 0.2.2's first build wrote a member of a newline each time).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv.gz");
        let held = crate::codec::encode_member(crate::name::Codec::Gzip, b"a\t1\nb\t2").unwrap();
        fs::write(&p, &held).unwrap();
        Writer::open(&p).unwrap().append(&[]).unwrap();
        Writer::open(&p).unwrap().append(&[]).unwrap();
        assert_eq!(fs::read(&p).unwrap(), held);
        // and the next record still begins with its newline
        Writer::open(&p)
            .unwrap()
            .append(&[Record::from_args("c", &["3".into()])])
            .unwrap();
        assert_eq!(
            read(&p),
            [("a", "1"), ("b", "2"), ("c", "3")].map(|(k, v)| (k.to_string(), vec![v.to_string()]))
        );
    }

    #[test]
    fn a_new_loose_file_that_another_program_fills_first_is_appended_to_as_any_other() {
        // What a new file begins with is made before the file is. Another program made it meanwhile, and
        // wrote rows of three cells: this one gets as many, and no line 1.
        for name in ["s.tsv", "s.tsv.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let first = match name.ends_with("gz") {
                true => codec::encode_member(name::Codec::Gzip, b"b\t1\t2").unwrap(),
                false => b"b\t1\t2".to_vec(),
            };
            let at = p.clone();
            another_program(move |step| {
                if step == "listed" && !at.exists() {
                    fs::write(&at, &first).unwrap();
                }
            });
            let row = Record::from_args("a", &["3".into()]);
            Writer::open(&p).unwrap().append(&[row]).unwrap();
            another_program(|_| {});
            assert_eq!(text_at(&p), "b\t1\t2\na\t3\t\n", "{name}");
        }
    }

    #[test]
    fn a_loose_file_the_writer_creates_begins_with_an_empty_line_1() {
        // As TSVZ.py creates one: a program that reads it with a header takes line 1 for it (0.2.3
        // wrote the first row there). Also for an append of nothing (a delete of a missing file),
        // and compressed: line 1 is in the decoded text. A file that exists and holds no byte gets
        // none, as in TSVZ.py (`clear` writes its line 1 either way); nor does a strict store.
        let dir = tempfile::tempdir().unwrap();
        let row = [Record::from_args("k", &["v".into()])];
        let text = |p: &Path| {
            let bytes = fs::read(p).unwrap();
            if p.extension() != Some("gz".as_ref()) {
                return bytes;
            }
            let mut out = Vec::new();
            let mut decoded = flate2::read::MultiGzDecoder::new(&bytes[..]);
            std::io::Read::read_to_end(&mut decoded, &mut out).unwrap();
            out
        };
        for name in ["a.tsv", "a.tsv.gz", "e.tsv", "e.tsv.gz"] {
            let p = dir.path().join(name);
            let records: &[Record] = if name.starts_with('a') { &row } else { &[] };
            Writer::open(&p).unwrap().append(records).unwrap();
            let want: &[u8] = if records.is_empty() {
                b"\n"
            } else {
                b"\nk\tv\n"
            };
            assert_eq!(text(&p), want, "{name}");
        }
        let empty = dir.path().join("x.tsv");
        fs::write(&empty, "").unwrap();
        Writer::open(&empty).unwrap().append(&row).unwrap();
        assert_eq!(fs::read(&empty).unwrap(), b"k\tv\n");
        let strict = dir.path().join("s.tsvz");
        Writer::open(&strict).unwrap().append(&row).unwrap();
        assert_eq!(fs::read(&strict).unwrap(), b"k\tv\n");
    }

    #[test]
    fn loose_writer_with_a_delimiter() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        let mut w = Writer::open(&p).unwrap().delimiter(Some(b';'));
        w.append(&[Record::from_args("k", &["a\tb".into()])])
            .unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"\nk;a\tb\n");
        w.append(&[Record::from_args("k", &["x;y".into()])])
            .unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"\nk;a\tb\nk;x<sep>y\n");
    }

    #[test]
    fn a_key_names_itself_unless_a_reader_would_strip_it() {
        let live = |k: &str| k == "k ";
        assert!(strippable("k ", b'\t') && strippable("k\t", b','));
        assert!(!strippable("k\t", b'\t'), "written k<sep>");
        assert!(!strippable("k", b'\t'));
        assert_eq!(resolve("#k \t ", b','), "#k");
        assert_eq!(
            resolve("k\t ", b'\t'),
            "k\t",
            "only the encoded form's white space"
        );
        assert_eq!(
            name_key("k ", b'\t', true, live),
            "k ",
            "the live key equal to it"
        );
        assert_eq!(name_key("x  ", b'\t', true, live), "x");
        assert_eq!(
            name_key("x  ", b'\t', false, live),
            "x  ",
            "stripping is off"
        );
        assert_eq!(name_key("k\t", b'\t', true, live), "k\t");
    }

    #[test]
    fn a_row_behind_an_open_last_line_is_as_wide_as_that_line_is_once_it_ends() {
        // In a `.nsv` file the NULs at the end of a last line without a newline are none of its cells; the append
        // ends that line, and they are: TSVZ.py's strict reader then left the row out, one cell too short.
        let dir = tempfile::tempdir().unwrap();
        for (name, line, row) in [
            ("s.nsv", "#_defaults_#\0\r\0", "k\0v\0\n"),
            ("t.nsv", "h\0\0\0", "k\0v\0\0\n"),
            ("u.tsv", "h\tx\0\0", "k\tv\n"),
            ("v.nsv", "", "k\0v\n"),
        ] {
            let p = dir.path().join(name);
            fs::write(&p, line).unwrap();
            let mut w = Writer::open(&p).unwrap();
            w.append(&[Record::from_args("k", &["v".into()])]).unwrap();
            let end = if line.is_empty() { "" } else { "\n" };
            let left = fs::read_to_string(&p).unwrap();
            assert_eq!(left, format!("{line}{end}{row}"), "{name}");
        }
    }

    #[test]
    fn a_copy_that_takes_the_rows_is_said_once_for_each_store() {
        // `cp s.tsvz s.tsvz.1` as a backup is a part of the store by its name, and nothing said so.
        let dir = tempfile::tempdir().unwrap();
        let said = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = said.clone();
        let warn: WarnFn =
            std::sync::Arc::new(move |w: &Warning| sink.lock().unwrap().push(w.clone()));
        let set = |store: &Path| {
            let mut w = Writer::open(store).unwrap().warnings(Some(warn.clone()));
            w.append(&[Record::from_args("k", &["v".into()])]).unwrap();
        };
        let warned = |ordinal: &str| {
            let store = dir.path().join(format!("s{ordinal}.tsvz"));
            fs::write(&store, "a\t1\n").unwrap();
            fs::write(dir.path().join(format!("s{ordinal}.tsvz.{ordinal}")), "").unwrap();
            set(&store);
            set(&store);
            let said = std::mem::take(&mut *said.lock().unwrap());
            for w in &said {
                let next = format!("Name the next one {}.bak", store.display());
                assert!(w.message.ends_with(&next), "{}", w.message);
            }
            said.len()
        };
        // A count, a date, `date +%s`.
        for ordinal in ["1", "02", "0", "20261224", "1798000000", "20261224101500"] {
            assert_eq!(warned(ordinal), 1, "{ordinal}");
        }
        // A time as a program gives it (§17.6): the seconds in hexadecimal, a UUIDv7.
        for ordinal in ["6b2af180", "67F00000", "0192f3c0000070008000000000000000"] {
            assert_eq!(warned(ordinal), 0, "{ordinal}");
        }
        // A store with no numbered part is its own file.
        set(&dir.path().join("t.tsvz"));
        assert!(said.lock().unwrap().is_empty());
    }
}

/// The loose writer's rule against the reader's, over many records (the 0.2.1 re-review's
/// property check, rr021b): a record is written exactly when its line, encoded as TSVZ.py
/// encodes it, reads back ([`crate::loose::parse`]) as its fields less the whitespace at their
/// ends; and what is written reads back so.
#[cfg(test)]
mod loose_round_trip {
    use super::*;
    use crate::loose::{parse, py_space, sanitize};

    #[rustfmt::skip]
    const ATOMS: &[&str] = &[
        "a", "e", "s", "p", "L", "F", "<", ">", "/", "#", "_", "\0", " ", "\t", "\n", "\r",
        "<sep>", "<LF>", "</sep/>", "</LF/>", "#_defaults_#", "\u{1c}", "\u{a0}", ",", "x",
    ];
    const DS: &[u8] = b"\t,e</#>L \0s_x";

    /// The cells `line` reads back as equal `fields` less some whitespace at their ends.
    fn same(line: &str, d: u8, fields: &[String]) -> bool {
        parse(line, d, true).is_some_and(|cells| {
            cells.len() == fields.len()
                && cells.iter().zip(fields).all(|(c, f)| {
                    f.strip_prefix(&**c)
                        .is_some_and(|r| r.chars().all(py_space))
                })
        })
    }

    fn check(fields: &[String], d: u8, bad: &mut Vec<String>) {
        let rec = if fields.len() == 1 {
            Record::Tombstone {
                key: fields[0].clone(),
            }
        } else {
            Record::Data {
                key: fields[0].clone(),
                values: fields[1..].to_vec(),
            }
        };
        let raw: Vec<String> = fields.iter().map(|f| sanitize(f, d).into_owned()).collect();
        let readable = same(&raw.join(&(d as char).to_string()), d, fields);
        let mut out = String::new();
        let format = Format {
            delimiter: d,
            strict: false,
        };
        let written = encode_record(&rec, format, &mut out).is_ok();
        let reads = written && same(out.strip_suffix('\n').unwrap_or(&out), d, fields);
        if written != readable || written != reads || (!written && !out.is_empty()) {
            bad.push(format!("{:?} {fields:?} written={written}", d as char));
        }
    }

    /// A fixed table that shares nothing with `parse`: the line each record must write in a loose
    /// file, or None for the refusal. Each row was read by TSVZ.py 5.18 (`readTSV`, whose
    /// `_processLine` splits, strips and decodes a line): a written line gives back its cells; a
    /// refused one is read as a comment (`#tag`), skipped (`" "`), as `<sep>` (`</sep/>`), or as
    /// three cells (`-d e`, `hello`).
    #[test]
    fn a_loose_write_is_what_tsvz_py_reads_back() {
        #[rustfmt::skip]
        let table: &[(u8, &[&str], Option<&str>)] = &[
            (b'\t', &["a", "1"], Some("a\t1\n")),
            (b'\t', &["a ", "5 "], Some("a\t5\n")),
            (b'\t', &["a\n", "1"], Some("a<LF>\t1\n")),
            (b'\t', &["a<sep>", "1"], Some("a</sep/>\t1\n")),
            (b'\t', &["a", "b\tc"], Some("a\tb<sep>c\n")),
            (b'\t', &["#_defaults_#", "P"], Some("#_defaults_#\tP\n")),
            (b'\t', &["k"], Some("k\n")),
            (b'\t', &["k", "x", "a"], Some("k\tx\ta\n")),
            (b'e', &["k", "hllo"], Some("kehllo\n")),
            (b'#', &["#tag"], Some("<sep>tag\n")),
            (b' ', &[" "], Some("<sep>\n")),
            (b'\t', &["#tag", "1"], None),
            (b'\t', &[" ", "1"], None),
            (b'\t', &["k", "</sep/>"], None),
            (b'e', &["k", "hello"], None),
        ];
        for &(d, fields, line) in table {
            let rec = match fields {
                [key] => Record::Tombstone {
                    key: key.to_string(),
                },
                [key, values @ ..] => Record::Data {
                    key: key.to_string(),
                    values: values.iter().map(|v| v.to_string()).collect(),
                },
                [] => unreachable!(),
            };
            let format = Format {
                delimiter: d,
                strict: false,
            };
            let mut out = String::new();
            let written = encode_record(&rec, format, &mut out);
            match line {
                Some(line) => assert!(written.is_ok() && out == line, "{fields:?}: {out:?}"),
                None => assert!(written.is_err() && out.is_empty(), "{fields:?}: {out:?}"),
            }
        }
    }

    #[test]
    fn a_loose_write_is_refused_exactly_when_it_would_not_read_back() {
        let mut bad = Vec::new();
        let mut keys = vec![String::new()];
        for _ in 0..3 {
            let next: Vec<String> = keys
                .iter()
                .flat_map(|k| ATOMS.iter().map(move |a| format!("{k}{a}")))
                .collect();
            keys.extend(next);
            keys.sort();
            keys.dedup();
        }
        for &d in DS {
            for k in &keys {
                check(std::slice::from_ref(k), d, &mut bad);
            }
        }
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..300_000 {
            let d = DS[(next() % DS.len() as u64) as usize];
            let n = 1 + (next() % 4) as usize;
            let fields: Vec<String> = (0..n)
                .map(|_| {
                    (0..next() % 5)
                        .map(|_| ATOMS[(next() % ATOMS.len() as u64) as usize])
                        .collect()
                })
                .collect();
            check(&fields, d, &mut bad);
        }
        assert!(
            bad.is_empty(),
            "{} mismatches: {:?}",
            bad.len(),
            &bad[..bad.len().min(20)]
        );
    }
}
