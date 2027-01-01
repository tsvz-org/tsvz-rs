//! A store's parts in replay order (§17).

use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::Error;
use crate::name::{self, Codec};

/// One part of a store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub path: PathBuf,
    /// The ordinal as written in the file name; None for the unnumbered part 0 (§17.1).
    pub ordinal: Option<String>,
    pub codec: Option<Codec>,
}

/// What identifies a part's bytes between a read and a later check: inode, size, modification and
/// change time (ns). The last one shows a rewrite to the same size whose modification time was set
/// back (`cp -p`, `rsync -t`): no program sets that one back ([`DirStamp`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub ino: u64,
    pub size: u64,
    pub mtime: i128,
    pub ctime: i128,
}

impl Stamp {
    pub fn of(meta: &std::fs::Metadata) -> Stamp {
        Stamp {
            ino: meta.ino(),
            size: meta.size(),
            mtime: meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
            ctime: meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128,
        }
    }

    /// Whether the file was written to so lately that a program that goes on writing to it may well overtake a read
    /// of it: in the last second, or, of a larger one, whose read takes longer, in the last second for each 100 MB
    /// (which take 0.15 s). One that writes less often than that does to one read in seven at most.
    pub(crate) fn lately(&self) -> bool {
        let within = (i128::from(self.size) * 10).max(1_000_000_000);
        (0..within).contains(&(now_ns() - self.mtime))
    }

    /// Whether the file was written so lately that it can be written again within the same tick of
    /// the clock that file times are taken from, at the same size, and keep this stamp: Linux
    /// before 6.13 moves that clock on 100 to 1,000 times a second, 10 ms at most; a file system
    /// that keeps whole seconds (ext3, HFS+) does once a second.
    pub(crate) fn recent(&self) -> bool {
        let tick = if self.ctime % 1_000_000_000 == 0 {
            1_000_000_000
        } else {
            10_000_000
        };
        (0..tick).contains(&(now_ns() - self.ctime))
    }
}

/// The parts of the store at `store`, in replay order (§17.3): the unnumbered file when it
/// exists (beside numbered parts, where the named one is gone, the one that is there under another
/// codec's suffix, §20.1.3), then the numbered parts `<store-without-codec>.<ordinal>[.<codec>]` by ordinal
/// value. `.rotated` parts and unknown codec suffixes are skipped (§19.5), and so is what is no
/// file (§17.2), such as a directory, at a numbered name or the store's own; a numbered link that
/// leads nowhere is a part. A missing directory gives no parts. It is an error where no numbered
/// part is listed and the store path is a directory, a FIFO or a socket, or cannot be looked at;
/// and where the parts' directory cannot be listed.
pub fn list(store: &Path) -> Result<Vec<Part>, Error> {
    listing(store).map(|l| l.parts)
}

/// What [`listing`] gives.
pub(crate) struct Listing {
    pub parts: Vec<Part>,
    /// Part 0 was looked up through a symbolic link (or could not be looked at): then the listing depends
    /// on the link's target, which the directory's timestamp does not follow, and that timestamp vouches
    /// for nothing ([`DirTrust`]). Always false for a loose file, whose directory is never listed nor
    /// vouched for (§20.2.4).
    pub linked: bool,
    /// What a reader is told of the names (in TSVZ.py's words): which files beside part 0 hold a part 0
    /// too, under another codec's suffix, and are left out, and which parts share an ordinal.
    pub notes: Vec<String>,
}

/// [`list`], and what else the names say ([`Listing`]).
pub(crate) fn listing(store: &Path) -> Result<Listing, Error> {
    #[cfg(test)]
    LISTINGS.with(|n| n.set(n.get() + 1));
    let text = store
        .to_str()
        .ok_or_else(|| Error::BadPath(store.to_path_buf()))?;
    let (base, codec) = name::split_codec(text);
    let named = std::fs::metadata(store);
    if name::format_of(store).is_some_and(|f| !f.strict) {
        // A loose file is one file (§20.2.4): numbered siblings such as rotated logs are not parts.
        let parts = if is_part0(store, named, true)? {
            vec![Part {
                path: store.to_path_buf(),
                ordinal: None,
                codec,
            }]
        } else {
            Vec::new()
        };
        return Ok(Listing {
            parts,
            linked: false,
            notes: Vec::new(),
        });
    }
    let base = Path::new(base);
    let file_name = base
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::BadPath(store.to_path_buf()))?;
    let prefix = format!("{file_name}.");
    let own = store.file_name().and_then(|n| n.to_str()).unwrap_or(text);
    let parent = base.parent().filter(|p| !p.as_os_str().is_empty());
    let in_dir = |name: &str| parent.map_or_else(|| PathBuf::from(name), |dir| dir.join(name));
    // The numbered parts, and the unnumbered file under another codec's suffix.
    let (mut numbered, mut others) = (Vec::new(), Vec::new());
    let dir = parent.unwrap_or(Path::new("."));
    // A missing directory has no parts; one that cannot be listed is an error, or its numbered
    // parts would be skipped and appends would land in part 0, behind them.
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => Some(entries),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(Error::io(dir, e)),
    };
    if let Some(entries) = entries {
        for entry in entries {
            let entry = entry.map_err(|e| Error::io(dir, e))?;
            let entry_name = entry.file_name();
            let Some(entry_name) = entry_name.to_str() else {
                continue;
            };
            let rest = entry_name.strip_prefix(&prefix);
            if entry_name == file_name || rest.is_some_and(|r| Codec::from_suffix(r).is_some()) {
                if entry_name != own {
                    others.push(entry_name.to_string());
                }
                continue;
            }
            let Some(rest) = rest else {
                continue;
            };
            let Some(n) = name::parse_numbered(rest) else {
                continue;
            };
            if n.rotated {
                continue;
            }
            // Only a file is a part (§17.2), not a directory or a FIFO of such a name. A link whose
            // target cannot be looked at is one that cannot be read.
            let kind = match entry.file_type() {
                Ok(link) if link.is_symlink() => {
                    std::fs::metadata(entry.path()).map(|m| m.file_type())
                }
                kind => kind,
            };
            if kind.is_ok_and(|k| !k.is_file()) {
                continue;
            }
            numbered.push((name::ordinal_key(&n.ordinal), entry_name.to_string(), n));
        }
    }
    numbered.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let mut parts = Vec::with_capacity(numbered.len() + 1);
    let is_link = |path: &Path| match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(e) => e.kind() != ErrorKind::NotFound,
    };
    let mut linked = is_link(store);
    if is_part0(store, named, numbered.is_empty())? {
        parts.push(Part {
            path: store.to_path_buf(),
            ordinal: None,
            codec,
        });
    } else if !numbered.is_empty() {
        // Compressed since (`gzip s.tsvz`), or unpacked: beside numbered parts it is part 0 all the same, where
        // one file is it (§20.1.3).
        let is_file = |name: &str| std::fs::metadata(in_dir(name)).is_ok_and(|m| m.is_file());
        let mut there = (0..others.len()).filter(|&i| is_file(&others[i]));
        if let (Some(i), None) = (there.next(), there.next()) {
            let name = others.remove(i);
            let path = in_dir(&name);
            linked |= is_link(&path);
            parts.push(Part {
                path,
                ordinal: None,
                codec: name::split_codec(&name).1,
            });
        }
    }
    let mut notes: Vec<String> = others
        .iter()
        .map(|other| format!("ignored {other} beside {own}: only the named file is part 0"))
        .collect();
    for pair in numbered.windows(2).filter(|pair| pair[0].0 == pair[1].0) {
        notes.push(format!(
            "parts {} and {} share an ordinal; ordered by name",
            pair[0].1, pair[1].1
        ));
    }
    parts.extend(numbered.into_iter().map(|(_, name, n)| Part {
        path: in_dir(&name),
        ordinal: Some(n.ordinal),
        codec: n.codec,
    }));
    Ok(Listing {
        parts,
        linked,
        notes,
    })
}

/// Whether the store's own, unnumbered name is a part, from the look `named` at what is there, a
/// link followed; `alone`: no numbered part is beside it. Only a file is one (§17.2). A directory,
/// a FIFO or a socket can be no store either: alone it is the error, and it is never opened (a
/// FIFO's open may wait, or take a row that is then in no file). A device, such as /dev/null, is no
/// part and is written to all the same. A look that fails (in a directory one may not enter) says
/// nothing of what is there.
fn is_part0(
    store: &Path,
    named: std::io::Result<std::fs::Metadata>,
    alone: bool,
) -> Result<bool, Error> {
    let why = match named {
        Ok(meta) if alone && meta.is_dir() => ErrorKind::IsADirectory.into(),
        Ok(meta) if alone && (meta.file_type().is_fifo() || meta.file_type().is_socket()) => {
            std::io::Error::other("not a regular file")
        }
        Ok(meta) => return Ok(meta.is_file()),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(false);
        }
        Err(e) if alone => e,
        // Listed beside other parts: a read that cannot open it is incomplete, and appends go to
        // the last part.
        Err(_) => return Ok(true),
    };
    Err(Error::io(store, why))
}

/// The part appends go to: the store's last part in replay order, or the store path itself
/// when the store has no part yet (§17.7, §20.2.2).
pub fn active(store: &Path) -> Result<Part, Error> {
    match list(store)?.pop() {
        Some(last) => Ok(last),
        None => unnumbered(store),
    }
}

/// The directory a store's parts are in, as [`list`] reads it.
pub(crate) fn dir_of(store: &Path) -> &Path {
    store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// A directory timestamp this recent may yet change again within the same tick.
const RACY_NS: i128 = 2_000_000_000;

/// What identifies the directory of a store's parts between a listing and a later check: its
/// device and inode (another file system mounted there changes them) and its change time, which
/// every name made, renamed or removed in it sets and which, unlike its modification time, no
/// program sets back on Linux (setting the modification time sets it to now; on macOS
/// setattrlist can set it). The kernel takes it from a coarse clock, so a change within the
/// same tick may leave it as it was, on every file system: only a stamp at least 2 s old
/// (`RACY_NS`) is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirStamp {
    pub dev: u64,
    pub ino: u64,
    pub ctime: i128,
}

impl DirStamp {
    fn from_meta(meta: &std::fs::Metadata) -> DirStamp {
        DirStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }

    /// The directory of `store` as it is now; None when it cannot be read.
    pub(crate) fn of(store: &Path) -> Option<DirStamp> {
        #[cfg(test)]
        STATS.with(|n| n.set(n.get() + 1));
        std::fs::metadata(dir_of(store))
            .ok()
            .map(|meta| DirStamp::from_meta(&meta))
    }

    /// Whether its change time is in whole seconds: a file system that keeps no finer (ext2,
    /// ext4 with 128-byte inodes), where a clock stepped back could give a later change the very
    /// time of an earlier one.
    fn whole_seconds(&self) -> bool {
        self.ctime % 1_000_000_000 == 0
    }
}

/// The time now, in nanoseconds since the epoch (in tests, as far ahead as this thread runs its
/// clock, [`RunAhead`], or where it stopped it, [`Stopped`]).
fn now_ns() -> i128 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128);
    #[cfg(test)]
    let now = STOPPED.with(|s| s.get()).unwrap_or(now) + AHEAD.with(|a| a.get());
    now
}

/// While it lives, this thread's clock stands `ns` after the last change of a file, however long the
/// test takes: for tests.
#[cfg(test)]
pub(crate) struct Stopped;

#[cfg(test)]
impl Stopped {
    pub(crate) fn after(path: &Path, ns: i128) -> Stopped {
        let stamp = Stamp::of(&std::fs::metadata(path).unwrap());
        STOPPED.with(|s| s.set(Some(stamp.ctime + ns)));
        Stopped
    }
}

#[cfg(test)]
impl Drop for Stopped {
    fn drop(&mut self) {
        STOPPED.with(|s| s.set(None));
    }
}

/// While it lives, this thread's clock (as the directory checks read it) runs `secs` seconds
/// ahead, so that a store's directory looks as if last changed that long ago: for tests.
#[cfg(test)]
pub(crate) struct RunAhead(i128);

#[cfg(test)]
impl RunAhead {
    pub(crate) fn by(secs: u64) -> RunAhead {
        RunAhead(AHEAD.with(|a| a.replace(a.get() + i128::from(secs) * 1_000_000_000)))
    }
}

#[cfg(test)]
impl Drop for RunAhead {
    fn drop(&mut self) {
        AHEAD.with(|a| a.set(self.0));
    }
}

/// Whether the directory of a store's parts keeps a timestamp that shows every change of its
/// names, and that timestamp. Its file system is asked from the directory as it was opened, so
/// that the answer and the timestamp are of one file system; and asked again whenever the
/// directory's stamp is other than the last one asked about (another directory, another file
/// system mounted there, which may even reuse the device and inode numbers: a moved stamp means
/// a listing anyway). Where the timestamp is not kept, or kept in whole seconds, the directory is
/// not looked at again: the answer stands for the life of this value (a store keeps it across
/// its reloads). A loose file's directory is never looked at: it is never listed (§20.2.4). A
/// stamp vouches for no listing in which part 0 is a symbolic link ([`Listing::linked`]).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DirTrust {
    kept: Kept,
    /// Until when (ns since the epoch) the timestamp last seen too recent must still be so,
    /// changed since or not: the directory is not stat'ed before then.
    racy_until: i128,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kept {
    #[default]
    Unasked,
    No,
    /// Kept, as the stamp last asked about showed: a stamp other than it is asked about again.
    Yes(DirStamp),
}

impl DirTrust {
    /// A directory found not to keep its timestamp, as on mergerfs: for tests.
    #[cfg(test)]
    pub(crate) fn not_kept() -> DirTrust {
        DirTrust {
            kept: Kept::No,
            ..DirTrust::default()
        }
    }

    /// The directory of `store` as it is now, where its timestamp is kept, in finer steps than
    /// whole seconds, and old enough to show any change from now on; else None.
    pub(crate) fn stamp(&mut self, store: &Path) -> Option<DirStamp> {
        let at = now_ns();
        if self.kept == Kept::No || at < self.racy_until {
            return None;
        }
        let now = match self.kept {
            Kept::Yes(last) => match DirStamp::of(store)? {
                now if now == last => now,
                _ => self.ask(store)?,
            },
            _ if name::format_of(store).is_some_and(|f| !f.strict) => {
                self.kept = Kept::No;
                return None;
            }
            _ => self.ask(store)?,
        };
        self.judge(now, at)
    }

    /// `now`, a kept directory's stamp at `at` (ns since the epoch), if it can be trusted.
    fn judge(&mut self, now: DirStamp, at: i128) -> Option<DirStamp> {
        if now.whole_seconds() {
            self.kept = Kept::No;
            return None;
        }
        if at - now.ctime < RACY_NS {
            // Not waited out further than 2 s from now: a time ahead of the clock (a clock
            // stepped back since) is looked at again then.
            self.racy_until = now.ctime.min(at) + RACY_NS;
            return None;
        }
        Some(now)
    }

    /// Ask the directory of `store` ([`ask`]) and record the answer; None when it is not kept,
    /// or the directory could not be opened (it is asked again next time).
    fn ask(&mut self, store: &Path) -> Option<DirStamp> {
        match ask(store) {
            Ok(Some(now)) => {
                self.kept = Kept::Yes(now);
                Some(now)
            }
            Ok(None) => {
                self.kept = Kept::No;
                None
            }
            Err(_) => None,
        }
    }
}

/// Whether the file system holding the directory of `store` keeps the directory's timestamp,
/// and if so the directory as it is now, both from one open directory. Kept on a local kernel
/// file system (ext2/3/4, XFS, btrfs, ZFS, f2fs, tmpfs; APFS), which sets it at every name made,
/// renamed or removed in it (POSIX). Never FUSE (mergerfs shows one branch's directory),
/// network or overlay file systems, nor one this does not know; nor HFS+, whose whole seconds
/// let a clock stepped back repeat a timestamp. There the directory is listed. An error when
/// the directory cannot be opened as one (a FIFO there is not waited on).
fn ask(store: &Path) -> std::io::Result<Option<DirStamp>> {
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(test)]
    ASKED.with(|n| n.set(n.get() + 1));
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(dir_of(store))?;
    if !place(&dir).0 {
        return Ok(None);
    }
    #[cfg(test)]
    STATS.with(|n| n.set(n.get() + 1));
    Ok(Some(DirStamp::from_meta(&dir.metadata()?)))
}

/// Whether the directory of `store` keeps its timestamp ([`ask`]): for tests.
#[cfg(test)]
pub(crate) fn keeps_dir_times(store: &Path) -> bool {
    matches!(ask(store), Ok(Some(_)))
}

/// Whether the directory of `store` keeps its timestamp in finer steps than whole seconds, as
/// the tests of trusting it need; else they are skipped, saying so.
#[cfg(test)]
pub(crate) fn fine_times(store: &Path) -> bool {
    let fine = matches!(ask(store), Ok(Some(d)) if !d.whole_seconds());
    if !fine {
        eprintln!(
            "skipped: the temporary directory is not on a local kernel file system keeping sub-second timestamps"
        );
    }
    fine
}

/// Wait until a change of `dir` gets a later time than its last one, for tests that change it twice: a kernel before 6.13 takes file times from a
/// clock that moves on once a tick, 1 to 10 ms, so two changes within one leave the same time. Where the clock is fine, there is no wait.
#[cfg(test)]
pub(crate) fn after_a_tick(dir: &Path) {
    let ctime = |m: std::fs::Metadata| (m.ctime(), m.ctime_nsec());
    let last = ctime(std::fs::metadata(dir).unwrap());
    // (a new file has that clock's time)
    while ctime(tempfile::tempfile().unwrap().metadata().unwrap()) <= last {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Whether a directory of the file system that `fs` describes gets a new change time at every name made, renamed or removed in it
/// ([`DirTrust`]): a local kernel file system that is known to, and none else (FUSE, network, overlay, HFS+).
#[cfg(target_os = "linux")]
fn kept(fs: &libc::statfs) -> bool {
    // ext2/3/4, XFS, F2FS, tmpfs, btrfs, ZFS. (As 32 bits: the field is narrower, and signed, on some 32-bit systems.)
    matches!(
        fs.f_type as u32,
        0xEF53 | 0x5846_5342 | 0xF2F5_2010 | 0x0102_1994 | 0x9123_683E | 0x2FC1_2FC1
    )
}

/// Whether the file system of `file` is a local kernel one ([`kept`]), and whether it is NFS. Asked once for each device in a process: a network mount asks its server each time.
fn place(file: &std::fs::File) -> (bool, bool) {
    use std::{collections::BTreeMap, os::fd::AsRawFd, sync::Mutex};
    static KNOWN: Mutex<BTreeMap<u64, (bool, bool)>> = Mutex::new(BTreeMap::new());
    let Ok(dev) = file.metadata().map(|m| m.dev()) else {
        return (false, false);
    };
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    *known.entry(dev).or_insert_with(|| {
        // SAFETY: an all-zero statfs is valid, and fstatfs only writes to it.
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        let asked = unsafe { libc::fstatfs(file.as_raw_fd(), &mut fs) } == 0;
        let nfs = cfg!(target_os = "linux") && fs.f_type as u32 == 0x6969;
        (asked && kept(&fs), asked && nfs)
    })
}

/// Whether `file` is on a local kernel file system ([`kept`]).
#[cfg(target_os = "linux")]
pub(crate) fn on_own_disk(file: &std::fs::File) -> bool {
    #[cfg(test)]
    if ON_NFS.with(|on| on.get()) {
        return false;
    }
    place(file).0
}

/// Whether `file` is on an NFS mount of Linux: for who takes a lock, each time.
pub(crate) fn by_nfs(file: &std::fs::File) -> bool {
    #[cfg(test)]
    if ON_NFS.with(|on| on.get()) {
        return true;
    }
    place(file).1
}
#[cfg(target_vendor = "apple")]
fn kept(fs: &libc::statfs) -> bool {
    // SAFETY: f_fstypename is a NUL-terminated name within its array.
    let name = unsafe { std::ffi::CStr::from_ptr(fs.f_fstypename.as_ptr()) };
    name.to_bytes() == b"apfs"
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn kept(_fs: &libc::statfs) -> bool {
    false
}

/// The file systems that write each block anew, by the type that Linux gives their mounts. A write over old content needs room there as well: on a full
/// disk it stops half way, and the old content cannot be put back either. On every other one but those of [`SERVED`] it goes over the blocks that are
/// there. TSVZ.py has both in one list (`_WRITES_ANEW`): change it too.
#[cfg(target_os = "linux")]
const WRITES_ANEW: &[&str] = &[
    "btrfs", "zfs", "bcachefs", // (but where `nocow` is set)
];

/// Those that a server keeps: it may write each block anew out of sight, and other hosts can append to a file there.
#[cfg(target_os = "linux")]
const SERVED: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "lustre",
    "gpfs",
    "beegfs",
    "ceph",
    "afs",
    "9p",
    "pvfs2", // (OrangeFS)
    "wekafs",
    "panfs",
    "virtiofs",
    "fuse.sshfs",
    "fuse.glusterfs",
    "fuse.ceph-fuse",
];

/// Whether `file` can be written over without room for more: not where [`WRITES_ANEW`] or [`SERVED`] names its file system. (One that
/// cannot be found out is taken for one that can.)
#[cfg(target_os = "linux")]
pub(crate) fn overwrites(file: &std::fs::File) -> bool {
    match type_of(file).as_deref() {
        Some("fuse.mergerfs") => branch(file).is_none_or(|kept| overwrites(&kept)),
        Some("overlay" | "fuse.fuse-overlayfs") => !counts_no_inodes(file),
        kind => !kind.is_some_and(|kind| WRITES_ANEW.contains(&kind) || SERVED.contains(&kind)),
    }
}

/// Whether a server keeps `file` ([`SERVED`]).
#[cfg(target_os = "linux")]
pub(crate) fn served(file: &std::fs::File) -> bool {
    match type_of(file).as_deref() {
        Some("fuse.mergerfs") => branch(file).is_some_and(|kept| served(&kept)),
        kind => kind.is_some_and(|kind| SERVED.contains(&kind)),
    }
}

/// [`served`], for what asks at every command: a disk of the host's own is told by one call. (The mount's type takes two files of /proc, which made a `set` in
/// a loop on a local disk about a third slower.)
#[cfg(feature = "cli")]
pub(crate) fn served_off_own_disk(file: &std::fs::File) -> bool {
    #[cfg(target_os = "linux")]
    if on_own_disk(file) {
        return false;
    }
    served(file)
}

/// Whether a rewrite asks for room for what goes over the old content of `file` too, beside the copy's: on btrfs and ZFS, and in an overlay on
/// btrfs, where one that asked for the copy's alone failed half way, could not put the old content back and could take a job out of its list. Not
/// where a server keeps the file, though it may write so: a client cannot tell which does, and to ask for both would refuse what goes through on the
/// others. A `delete` or a `pop` from a job list asks for both there all the same ([`crate::inplace`]): a line that it leaves made of two is a job.
/// TSVZ.py has the same rule (`_ROOM_TWICE`): change both.
#[cfg(target_os = "linux")]
pub(crate) fn asks_twice(file: &std::fs::File) -> bool {
    match type_of(file).as_deref() {
        Some("fuse.mergerfs") => branch(file).is_some_and(|kept| asks_twice(&kept)),
        Some("overlay" | "fuse.fuse-overlayfs") => counts_no_inodes(file),
        kind => matches!(kind, Some("btrfs" | "zfs")),
    }
}

/// The file systems of a host's own, to which nobody writes but by way of it. TSVZ.py has the same list (`_LOCAL`): change both.
#[cfg(target_os = "linux")]
const LOCAL: &[&str] = &[
    "xfs",
    "ext4",
    "ext3",
    "ext2",
    "btrfs",
    "zfs",
    "bcachefs",
    "f2fs",
    "tmpfs",
    "overlay",
    "fuse.fuse-overlayfs",
];

/// Whether nobody writes to `file` but by way of this host ([`LOCAL`]), so that [`crate::lock::alone`] holds back whoever opens it. (In a unit test the other
/// program is this thread mostly, which would wait for itself: only where [`LEASES`] says so.)
#[cfg(target_os = "linux")]
pub(crate) fn local(file: &std::fs::File) -> bool {
    #[cfg(test)]
    if !LEASES.with(|leases| leases.get()) {
        return false;
    }
    match type_of(file).as_deref() {
        Some("fuse.mergerfs") => branch(file).is_some_and(|kept| local(&kept)),
        kind => kind.is_some_and(|kind| LOCAL.contains(&kind)),
    }
}

/// Whether `file` is on an NFS mount, whose client asks the server for the file's end as a lock is taken ([`crate::lock::end`]).
#[cfg(target_os = "linux")]
pub(crate) fn on_nfs(file: &std::fs::File) -> bool {
    matches!(type_of(file).as_deref(), Some("nfs" | "nfs4"))
}

/// The type of the mount that `file` is on.
#[cfg(target_os = "linux")]
fn type_of(file: &std::fs::File) -> Option<String> {
    use std::os::fd::AsRawFd;
    #[cfg(test)]
    if ON_NFS.with(|on| on.get()) {
        return Some("nfs4".into());
    }
    let read =
        |path: &str| String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned();
    let info = read(&format!("/proc/self/fdinfo/{}", file.as_raw_fd()));
    mount_type(&info, &read("/proc/self/mountinfo")).map(String::from)
}

/// The type of the mount that an open file is on, of which `info` is /proc/self/fdinfo's text and `mounts` /proc/self/mountinfo's. (By the mount's
/// number: a btrfs subvolume has a device number of its own.)
#[cfg(target_os = "linux")]
fn mount_type<'m>(info: &str, mounts: &'m str) -> Option<&'m str> {
    let number = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    let of = |line: &&str| line.split(' ').next() == Some(number.trim());
    mounts
        .lines()
        .find(of)?
        .split_once(" - ")?
        .1
        .split(' ')
        .next()
}

/// Whether the file system of `file` counts no inodes. An overlay (a container's own layer) gives the figures of the one that it lies on, not its
/// type, and btrfs counts none. (So do UBIFS and JFFS2, which write anew too, and a tmpfs with `nr_inodes=0`.)
#[cfg(target_os = "linux")]
fn counts_no_inodes(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: an all-zero statfs is valid, and fstatfs only writes to it.
    unsafe {
        let mut fs: libc::statfs = std::mem::zeroed();
        libc::fstatfs(file.as_raw_fd(), &mut fs) == 0 && fs.f_files == 0
    }
}

/// The file that mergerfs, which joins several file systems, keeps `file` in on one of them, as it says itself.
#[cfg(target_os = "linux")]
fn branch(file: &std::fs::File) -> Option<std::fs::File> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStringExt};
    let (name, mut path) = (c"user.mergerfs.fullpath", vec![0; libc::PATH_MAX as usize]);
    let (at, size) = (path.as_mut_ptr().cast(), path.len());
    // SAFETY: fgetxattr reads the NUL-terminated name, and writes at most the `size` bytes that `path` has.
    let len = unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), at, size) };
    path.truncate(usize::try_from(len).ok()?);
    std::fs::File::open(std::ffi::OsString::from_vec(path)).ok()
}

/// APFS writes each block anew; of others nothing is known.
#[cfg(not(target_os = "linux"))]
pub(crate) fn overwrites(_file: &std::fs::File) -> bool {
    false
}

/// A Mac's APFS was not seen to fail so; of others nothing is known.
#[cfg(not(target_os = "linux"))]
pub(crate) fn asks_twice(_file: &std::fs::File) -> bool {
    false
}

/// Linux alone has what holds them back.
#[cfg(not(target_os = "linux"))]
pub(crate) fn local(_file: &std::fs::File) -> bool {
    false
}

/// Not asked for elsewhere: how a client there sees what another host appends is not known.
#[cfg(not(target_os = "linux"))]
pub(crate) fn served(_file: &std::fs::File) -> bool {
    #[cfg(test)]
    return ON_NFS.with(|on| on.get());
    #[cfg(not(test))]
    false
}

/// No lock is taken for that elsewhere.
#[cfg(not(target_os = "linux"))]
pub(crate) fn on_nfs(_file: &std::fs::File) -> bool {
    false
}

/// How many times this thread listed a store's parts: for tests.
#[cfg(test)]
pub(crate) fn listings() -> usize {
    LISTINGS.with(|n| n.get())
}

/// How many times this thread asked whether a directory keeps its timestamp: for tests.
#[cfg(test)]
pub(crate) fn asked() -> usize {
    ASKED.with(|n| n.get())
}

/// How many times this thread stat'ed a store's directory: for tests.
#[cfg(test)]
pub(crate) fn stats() -> usize {
    STATS.with(|n| n.get())
}

#[cfg(test)]
thread_local! {
    /// How many times this thread listed a store's parts: for tests.
    pub(crate) static LISTINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times this thread asked whether a directory keeps its timestamp: for tests.
    pub(crate) static ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times this thread stat'ed a store's directory: for tests.
    pub(crate) static STATS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How far ahead this thread's clock runs, in ns ([`RunAhead`]).
    static AHEAD: std::cell::Cell<i128> = const { std::cell::Cell::new(0) };
    /// Where this thread's clock stands ([`Stopped`]).
    static STOPPED: std::cell::Cell<Option<i128>> = const { std::cell::Cell::new(None) };
    /// This thread finds every file on an NFS mount: for tests.
    pub(crate) static ON_NFS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// This thread takes a file for itself as it cuts it ([`local`]): for tests.
    pub(crate) static LEASES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The unnumbered part 0 of `store`, the store's own path (§17.1).
pub fn unnumbered(store: &Path) -> Result<Part, Error> {
    let text = store
        .to_str()
        .ok_or_else(|| Error::BadPath(store.to_path_buf()))?;
    Ok(Part {
        path: store.to_path_buf(),
        ordinal: None,
        codec: name::split_codec(text).1,
    })
}

/// The codec suffix of a part's file name as it is spelled (`gz`, `GZ`, `zst`, …), if any.
pub fn codec_suffix(part: &Path) -> Option<String> {
    let name = part.file_name()?.to_str()?;
    match name::split_codec(name) {
        (root, Some(_)) => Some(name[root.len() + 1..].to_string()),
        _ => None,
    }
}

/// An ordinal's value (§17.3: hexadecimal, leading zeros insignificant); None past 128 bits.
fn ordinal_value(ordinal: &str) -> Option<u128> {
    let digits = ordinal.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    if digits.len() > 32 {
        return None;
    }
    u128::from_str_radix(digits, 16).ok()
}

/// Whether `ordinal` is one that a person or a script gives a copy (`cp s.tsvz s.tsvz.1`, `.20261224`, `date +%s`)
/// and not a time, as a program that begins a part gives it (§17.6): the seconds since 1970 in hexadecimal, 8 digits,
/// from 2020 on, or a UUIDv7 of 32. TSVZ.py's rule.
pub(crate) fn given_by_hand(ordinal: &str) -> bool {
    let digits = ordinal.trim_start_matches('0');
    ordinal_value(ordinal).is_some_and(|n| n < 0x5e0b_e100)
        || (9..=14).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

/// An ordinal strictly between the last part of a prefix (None: the unnumbered part 0) and the
/// active part, for a snapshot part (§19.2.3): the midpoint, spelled with the active ordinal's
/// width and letter case; None when none is free. After part 0 alone, 0 is never taken: §17.1
/// names a rotated part 0 `<store>.0.rotated`, the name a rotated part `.0` would take too.
pub fn snapshot_ordinal(prefix_last: Option<&str>, active: &str) -> Option<String> {
    let low = match prefix_last {
        Some(last) => ordinal_value(last)?.checked_add(1)?,
        None => 1,
    };
    let high = ordinal_value(active)?.checked_sub(1)?;
    if low > high {
        return None;
    }
    let value = low + (high - low) / 2;
    let width = active.len();
    Some(if active.bytes().any(|b| b.is_ascii_uppercase()) {
        format!("{value:0width$X}")
    } else {
        format!("{value:0width$x}")
    })
}

/// The path of the part `ordinal` of `store`, with the codec `suffix` (§17.2).
pub fn numbered_path(store: &Path, ordinal: &str, suffix: Option<&str>) -> Result<PathBuf, Error> {
    let text = store
        .to_str()
        .ok_or_else(|| Error::BadPath(store.to_path_buf()))?;
    let base = name::split_codec(text).0;
    Ok(PathBuf::from(match suffix {
        Some(s) => format!("{base}.{ordinal}.{s}"),
        None => format!("{base}.{ordinal}"),
    }))
}

/// The path a part takes when it is rotated (§19.5): `.rotated` before its codec suffix, and
/// `.0.rotated` for part 0 (§17.1: `s.tsvz` → `s.tsvz.0.rotated`). Neither is a part of the store.
pub fn rotated_path(part: &Path, part0: bool) -> PathBuf {
    let name = part
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rotated = if part0 { "0.rotated" } else { "rotated" };
    let renamed = match codec_suffix(part) {
        Some(suffix) => format!(
            "{}.{rotated}.{suffix}",
            &name[..name.len() - suffix.len() - 1]
        ),
        None => format!("{name}.{rotated}"),
    };
    part.with_file_name(renamed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn names(parts: &[Part]) -> Vec<String> {
        parts
            .iter()
            .map(|p| p.path.file_name().unwrap().to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_large_file_counts_as_written_to_lately_for_longer() {
        // A `get` in 600 MB took twice as long now and then beside a program that appends every 1.5 s: it was made
        // again, since nothing was there to compare.
        let now = now_ns();
        let written = |size, seconds: i128| Stamp {
            ino: 1,
            size,
            mtime: now - seconds * 1_000_000_000,
            ctime: now,
        };
        assert!(written(1, 0).lately() && !written(1, 2).lately());
        assert!(written(1 << 30, 5).lately() && !written(1 << 30, 20).lately());
    }

    #[test]
    fn a_snapshot_ordinal_lies_between_the_prefix_and_the_active_part() {
        // After the unnumbered part 0 alone, 0 is never taken: §17.1 names a rotated part 0
        // s.tsvz.0.rotated, the name a rotated part .0 would take too.
        assert_eq!(snapshot_ordinal(None, "1"), None);
        assert_eq!(snapshot_ordinal(None, "2").as_deref(), Some("1"));
        assert_eq!(snapshot_ordinal(None, "10").as_deref(), Some("08"));
        assert_eq!(snapshot_ordinal(Some("1"), "5").as_deref(), Some("3"));
        assert_eq!(
            snapshot_ordinal(Some("0"), "10").as_deref(),
            Some("08"),
            "the active width"
        );
        assert_eq!(
            snapshot_ordinal(Some("9"), "B").as_deref(),
            Some("A"),
            "its letter case"
        );
        assert_eq!(snapshot_ordinal(Some("a"), "c").as_deref(), Some("b"));
        for (prefix, active) in [
            (Some("0f"), "10"),
            (Some("1"), "2"),
            (None, "0"),
            (Some("5"), "3"),
        ] {
            assert_eq!(
                snapshot_ordinal(prefix, active),
                None,
                "{prefix:?} {active}"
            );
        }
        // UUIDv7 ordinals: 32 hex digits, 128 bits (§17.6).
        let a = "0192f3c0000070008000000000000000";
        let b = "0192f3c0000070008000000000000004";
        assert_eq!(
            snapshot_ordinal(Some(a), b).as_deref(),
            Some("0192f3c0000070008000000000000002")
        );
        assert_eq!(
            snapshot_ordinal(Some("1"), &format!("1{}", "0".repeat(32))),
            None,
            "33 digits"
        );
        assert_eq!(
            snapshot_ordinal(Some("00000000000000000000000000000000001"), "0003").as_deref(),
            Some("0002")
        );
        let store = std::path::Path::new("d/s.tsvz");
        assert_eq!(
            numbered_path(store, "5", None).unwrap(),
            std::path::Path::new("d/s.tsvz.5")
        );
        assert_eq!(
            numbered_path(std::path::Path::new("d/s.tsvz.gz"), "5", Some("gz")).unwrap(),
            std::path::Path::new("d/s.tsvz.5.gz")
        );
    }

    #[test]
    fn unnumbered_file_first_then_hex_order() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "s.tsvz",
            "s.tsvz.10",
            "s.tsvz.f",
            "s.tsvz.002",
            "s.tsvz.B",
            "s.tsvz.1",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let parts = list(&dir.path().join("s.tsvz")).unwrap();
        assert_eq!(
            names(&parts),
            [
                "s.tsvz",
                "s.tsvz.1",
                "s.tsvz.002",
                "s.tsvz.B",
                "s.tsvz.f",
                "s.tsvz.10"
            ]
        );
        assert_eq!(parts[0].ordinal, None);
        assert_eq!(parts[2].ordinal.as_deref(), Some("002"));
    }

    #[test]
    fn rotated_unknown_and_other_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "s.tsvz.1",
            "s.tsvz.2.rotated",
            "s.tsvz.3.rotated.gz",
            "s.tsvz.4.GZ",
            "s.tsvz.5.zip",
            "s.tsvz.serve",
            "s.tsvz.damaged-20261012T000000",
            "s.tsvzx.6",
            "t.tsvz.7",
            "s.csvz.8",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let parts = list(&dir.path().join("s.tsvz")).unwrap();
        assert_eq!(names(&parts), ["s.tsvz.1", "s.tsvz.4.GZ"]);
        assert_eq!(parts[1].codec, Some(Codec::Gzip));
    }

    #[test]
    fn compressed_store_path_and_its_parts() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["s.tsvz.gz", "s.tsvz.1", "s.tsvz.2.xz"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let parts = list(&dir.path().join("s.tsvz.gz")).unwrap();
        assert_eq!(names(&parts), ["s.tsvz.gz", "s.tsvz.1", "s.tsvz.2.xz"]);
        assert_eq!(parts[0].codec, Some(Codec::Gzip));
        assert_eq!(parts[2].codec, Some(Codec::Xz));
    }

    #[test]
    fn part_0_that_was_compressed_beside_numbered_parts_is_part_0() {
        // `gzip s.tsvz` in a store of several parts took its rows out of every read.
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::write(at("s.tsvz.1"), "").unwrap();
        fs::create_dir(at("s.tsvz.xz")).unwrap(); // (no file)
        fs::write(at("s.tsvz.gz"), "").unwrap();
        let parts = list(&at("s.tsvz")).unwrap();
        assert_eq!(names(&parts), ["s.tsvz.gz", "s.tsvz.1"]);
        assert_eq!(
            (&parts[0].ordinal, parts[0].codec),
            (&None, Some(Codec::Gzip))
        );
        // Also asked for by another suffix; and one that was unpacked.
        assert_eq!(names(&list(&at("s.tsvz.zst")).unwrap()), names(&parts));
        fs::rename(at("s.tsvz.gz"), at("s.tsvz")).unwrap();
        let unpacked = list(&at("s.tsvz.gz")).unwrap();
        assert_eq!(names(&unpacked), ["s.tsvz", "s.tsvz.1"]);
        assert_eq!(unpacked[0].codec, None);
        // The named file comes first, and of two others neither is it.
        fs::write(at("s.tsvz.gz"), "").unwrap();
        assert_eq!(names(&list(&at("s.tsvz")).unwrap()), names(&unpacked));
        assert_eq!(names(&list(&at("s.tsvz.zst")).unwrap()), ["s.tsvz.1"]);
        // With no numbered part the name is the store's.
        fs::remove_file(at("s.tsvz.1")).unwrap();
        assert!(list(&at("s.tsvz.zst")).unwrap().is_empty());
        // One that is a link: the directory does not show a change of what it leads to.
        fs::write(at("t.tsvz.1"), "").unwrap();
        std::os::unix::fs::symlink("s.tsvz.gz", at("t.tsvz.gz")).unwrap();
        let listed = listing(&at("t.tsvz")).unwrap();
        assert_eq!(names(&listed.parts), ["t.tsvz.gz", "t.tsvz.1"]);
        assert!(listed.linked && listed.notes.is_empty());
    }

    #[test]
    fn missing_store_and_active_part() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.tsvz");
        assert!(list(&store).unwrap().is_empty());
        assert_eq!(active(&store).unwrap().path, store);
        fs::write(dir.path().join("s.tsvz.a"), "").unwrap();
        fs::write(dir.path().join("s.tsvz.9"), "").unwrap();
        assert_eq!(active(&store).unwrap().path, dir.path().join("s.tsvz.a"));
    }

    #[test]
    fn relative_store_path_keeps_relative_part_paths() {
        let parts = list(std::path::Path::new("no-such-dir-xyz/s.tsvz")).unwrap();
        assert!(parts.is_empty());
    }

    #[test]
    fn only_a_file_or_a_link_to_one_is_a_part() {
        use std::os::unix::fs::symlink;
        // `s.tsvz.d` beside `s.tsvz`: every write went to the directory, and a FIFO took them.
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::write(at("s.tsvz"), "a\t1\n").unwrap();
        fs::write(at("far"), "b\t2\n").unwrap();
        fs::create_dir(at("s.tsvz.d")).unwrap();
        symlink(dir.path(), at("s.tsvz.e")).unwrap();
        let fifo = std::ffi::CString::new(at("s.tsvz.f").to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(names(&list(&at("s.tsvz")).unwrap()), ["s.tsvz"]);
        // A link counts as what it points to; one to nothing is a part that cannot be read.
        symlink("far", at("s.tsvz.1")).unwrap();
        symlink("gone", at("s.tsvz.2")).unwrap();
        assert_eq!(
            names(&list(&at("s.tsvz")).unwrap()),
            ["s.tsvz", "s.tsvz.1", "s.tsvz.2"]
        );
    }

    #[test]
    fn the_stores_own_name_is_part_0_only_where_a_file_is() {
        use std::os::unix::fs::symlink;
        // A directory `s.tsvz` beside `s.tsvz.1` made every operation fail; a FIFO alone took a
        // `set`'s row, which was then in no file.
        let make = |kind: &str, at: &Path| match kind {
            "dir" => fs::create_dir(at).unwrap(),
            "socket" => drop(std::os::unix::net::UnixListener::bind(at).unwrap()),
            _ => {
                let c = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
                // SAFETY: mkfifo reads the NUL-terminated path.
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            }
        };
        for (kind, why) in [
            ("dir", "is a directory"),
            ("fifo", "not a regular file"),
            ("socket", "not a regular file"),
        ] {
            for (name, linked) in [("s.tsvz", false), ("s.tsvz", true), ("s.tsv", false)] {
                let dir = tempfile::tempdir().unwrap();
                let store = dir.path().join(name);
                if linked {
                    make(kind, &dir.path().join("t"));
                    symlink("t", &store).unwrap();
                } else {
                    make(kind, &store);
                }
                // Alone, it is no store, and says why.
                let err = list(&store).unwrap_err().to_string();
                assert!(err.contains(why), "{kind} {name} {linked}: {err}");
                fs::write(dir.path().join(format!("{name}.1")), "b\t2\n").unwrap();
                if name == "s.tsvz" {
                    let parts = list(&store).unwrap();
                    assert_eq!(names(&parts), ["s.tsvz.1"], "{kind} {linked}");
                    assert_eq!(active(&store).unwrap(), parts[0]);
                } else {
                    // A loose file's numbered siblings are not its parts (§20.2.4).
                    assert!(list(&store).is_err(), "{kind}");
                }
            }
        }
        // A device, such as /dev/null, is no part either, and is written to as it was.
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.tsvz");
        symlink("/dev/null", &store).unwrap();
        assert!(list(&store).unwrap().is_empty());
    }

    #[test]
    fn a_directory_is_not_a_store() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("d.tsvz")).unwrap();
        let err = list(&dir.path().join("d.tsvz")).unwrap_err();
        assert!(err.to_string().contains("directory"), "{err}");
    }

    #[test]
    fn a_directory_that_cannot_be_listed_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root can list any directory");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let shut = dir.path().join("shut");
        fs::create_dir(&shut).unwrap();
        fs::write(shut.join("s.tsvz"), "a\t1\n").unwrap();
        fs::write(shut.join("s.tsvz.1"), "b\t2\n").unwrap();
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o300)).unwrap();
        let result = list(&shut.join("s.tsvz"));
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn a_store_in_a_directory_that_cannot_be_entered_is_an_error_not_a_missing_one() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root enters every directory");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        fs::write(closed.join("s.tsvz"), "a\t1\n").unwrap();
        // Part 0 of a store elsewhere is a link to a file in there.
        let linked = dir.path().join("l.tsvz");
        std::os::unix::fs::symlink(closed.join("s.tsvz"), &linked).unwrap();
        let mode = |m| fs::set_permissions(&closed, fs::Permissions::from_mode(m)).unwrap();
        mode(0o600);
        let denied = |store: &Path| match list(store) {
            Err(Error::Io { path, source }) => {
                assert_eq!(source.kind(), ErrorKind::PermissionDenied);
                assert_eq!(path, store);
            }
            other => panic!("{}: {other:?}", store.display()),
        };
        for name in ["s.tsvz", "s.tsv", "none.tsvz"] {
            denied(&closed.join(name));
        }
        denied(&linked);
        // Beside another part it is listed, so that a read says that it is incomplete.
        fs::write(dir.path().join("l.tsvz.1"), "b\t2\n").unwrap();
        let both = list(&linked);
        let options = crate::Options {
            skip_unreadable: true,
            ..Default::default()
        };
        let store = crate::Store::open(&linked, options);
        mode(0o700);
        assert_eq!(names(&both.unwrap()), ["l.tsvz", "l.tsvz.1"]);
        assert!(store.is_ok_and(|s| s.incomplete() && s.len() == 1));
    }

    #[test]
    fn stamp_changes_with_content() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\tx\n").unwrap();
        let one = Stamp::of(&fs::metadata(&p).unwrap());
        fs::write(&p, "a\tx\nb\ty\n").unwrap();
        let two = Stamp::of(&fs::metadata(&p).unwrap());
        assert_eq!(one.ino, two.ino);
        assert_ne!(one, two);
    }

    #[test]
    fn rotated_part_names() {
        let p = |s: &str| std::path::PathBuf::from(s);
        assert_eq!(
            rotated_path(&p("d/s.tsvz.1"), false),
            p("d/s.tsvz.1.rotated")
        );
        assert_eq!(
            rotated_path(&p("d/s.tsvz.1.gz"), false),
            p("d/s.tsvz.1.rotated.gz")
        );
        assert_eq!(
            rotated_path(&p("s.tsvz.1.GZ"), false),
            p("s.tsvz.1.rotated.GZ")
        );
        // Part 0 as §17.1 names it: <store>.0.rotated[.<compression>].
        assert_eq!(rotated_path(&p("s.tsvz"), true), p("s.tsvz.0.rotated"));
        assert_eq!(
            rotated_path(&p("s.tsvz.zst"), true),
            p("s.tsvz.0.rotated.zst")
        );
        assert_eq!(codec_suffix(&p("d/s.tsvz.1.GZ")).as_deref(), Some("GZ"));
        assert_eq!(codec_suffix(&p("d/s.tsvz.1")), None);
        // A rotated part, or a rotated part 0, is no part of the store (§19.5).
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.tsvz");
        fs::write(&store, "").unwrap();
        let part = dir.path().join("s.tsvz.0.gz");
        fs::write(&part, "").unwrap();
        assert_eq!(list(&store).unwrap()[1].path, part);
        fs::rename(&part, rotated_path(&part, false)).unwrap();
        assert_eq!(
            list(&store).unwrap().len(),
            1,
            "a rotated part is not loaded"
        );
        fs::rename(&store, rotated_path(&store, true)).unwrap();
        assert!(list(&store).unwrap().is_empty(), "nor is a rotated part 0");
    }

    #[test]
    fn a_directory_is_asked_once_whether_it_keeps_its_timestamp() {
        // Once per directory, not per batch: on mergerfs a statfs a batch would be wasted.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let _ahead = RunAhead::by(60); // old enough to be stat'ed at every look
        let mut trust = DirTrust::default();
        let before = asked();
        for _ in 0..3 {
            trust.stamp(&p);
        }
        assert_eq!(asked() - before, 1);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_directory_that_does_not_keep_its_timestamp_is_asked_once_too() {
        // procfs, like mergerfs, is no file system whose directory timestamps are trusted.
        if fs::File::open("/proc/self").is_err() {
            eprintln!("skipped: no /proc");
            return;
        }
        let p = Path::new("/proc/self/s.tsvz");
        let mut trust = DirTrust::default();
        let before = asked();
        for _ in 0..3 {
            assert_eq!(trust.stamp(p), None);
        }
        assert_eq!(asked() - before, 1);
    }

    #[test]
    fn another_directory_at_the_path_is_asked_again() {
        // As when another file system is mounted there: a mergerfs pool over a former ext4
        // directory must not inherit its answer.
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("d");
        fs::create_dir(&sub).unwrap();
        let p = sub.join("s.tsvz");
        if !fine_times(&p) {
            return;
        }
        let _ahead = RunAhead::by(60);
        let mut trust = DirTrust::default();
        let before = asked();
        assert!(trust.stamp(&p).is_some());
        fs::rename(&sub, root.path().join("d.old")).unwrap();
        fs::create_dir(&sub).unwrap();
        trust.stamp(&p);
        assert_eq!(asked() - before, 2);
    }

    #[test]
    fn a_directory_whose_timestamp_moved_is_asked_again() {
        // Another file system mounted there may reuse the device and inode numbers of the one
        // before (anonymous devices, root inodes): any stamp but the last one trusted is asked
        // about. A moved stamp means a listing anyway.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        if !fine_times(&p) {
            return;
        }
        let _ahead = RunAhead::by(60);
        let mut trust = DirTrust::default();
        let before = asked();
        assert!(trust.stamp(&p).is_some());
        assert!(trust.stamp(&p).is_some());
        after_a_tick(dir.path());
        fs::write(dir.path().join("s.tsvz.1"), "").unwrap();
        assert!(trust.stamp(&p).is_some());
        assert!(trust.stamp(&p).is_some());
        assert_eq!(asked() - before, 2);
    }

    #[test]
    fn a_timestamp_too_recent_is_not_looked_at_again_while_it_must_still_be() {
        // Changed or not, the directory's timestamp stays too recent until 2 s past the one
        // seen: until then each batch lists the parts without a stat first.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        if !fine_times(&p) {
            return;
        }
        let mut trust = DirTrust::default();
        let before = stats();
        assert_eq!(trust.stamp(&p), None);
        assert_eq!(trust.stamp(&p), None);
        assert_eq!(stats() - before, 1);
    }

    #[test]
    fn a_timestamp_too_recent_is_looked_at_again_once_it_may_be_old_enough() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        if !fine_times(&p) {
            return;
        }
        let mut trust = DirTrust::default();
        assert_eq!(trust.stamp(&p), None);
        let _ahead = RunAhead::by(3);
        assert!(
            trust.stamp(&p).is_some(),
            "stat'ed again, and old enough now"
        );
    }

    fn at(secs: i128, nanos: i128) -> DirStamp {
        DirStamp {
            dev: 1,
            ino: 2,
            ctime: secs * 1_000_000_000 + nanos,
        }
    }

    #[test]
    fn a_change_time_in_whole_seconds_is_never_trusted() {
        // ext2, or ext4 with 128-byte inodes, keeps whole seconds: a clock stepped back may give
        // a later change the very time of an earlier one. Such a file system is not asked again.
        let mut trust = DirTrust::default();
        assert_eq!(trust.judge(at(1_000, 0), 2_000 * 1_000_000_000), None);
        assert_eq!(trust.kept, Kept::No);
        let mut trust = DirTrust::default();
        let fine = at(1_000, 1);
        assert_eq!(trust.judge(fine, 2_000 * 1_000_000_000), Some(fine));
    }

    #[test]
    fn a_change_time_ahead_of_the_clock_is_looked_at_again_within_2_s() {
        // Too recent, but not waited out to an hour ahead (a clock stepped back since).
        let mut trust = DirTrust::default();
        let now = 1_000 * 1_000_000_000;
        assert_eq!(trust.judge(at(4_600, 1), now), None);
        assert_eq!(trust.racy_until, now + RACY_NS);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_file_systems_whose_directories_keep_their_times_are_named() {
        let of = |f_type: u32| {
            // SAFETY: an all-zero statfs is valid.
            let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
            fs.f_type = f_type as _;
            kept(&fs)
        };
        assert!(
            of(0xEF53) && of(0x0102_1994) && of(0x9123_683E),
            "ext4, tmpfs, btrfs"
        );
        assert!(!of(0x6573_5546) && !of(0xFE53_4D42), "FUSE, SMB");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_type_of_a_mount_is_found_by_its_number() {
        // (a mount point can have " - " in its name only with its blanks as \\040)
        let mounts = "22 1 8:2 / / rw shared:1 - ext4 /dev/sda2 rw\n36 22 0:31 / /a\\040-\\040b rw master:3 master:4 - fuse.sshfs h:/x rw\n";
        let of = |number| mount_type(&format!("pos:\t0\nflags:\t02\nmnt_id:\t{number}\n"), mounts);
        assert_eq!(
            (of(22), of(36), of(3)),
            (Some("ext4"), Some("fuse.sshfs"), None)
        );
        assert_eq!(mount_type("pos:\t0\n", mounts), None);
        assert!(overwrites(&fs::File::open("/proc/self/stat").unwrap()));
    }

    #[test]
    fn a_parent_that_is_no_directory_is_not_waited_on() {
        // Opening a FIFO waits for a writer: the directory is opened as a directory.
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("p");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo reads the NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let store = fifo.join("s.tsvz");
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            done.send(DirTrust::default().stamp(&store)).unwrap();
        });
        let answer = finished.recv_timeout(std::time::Duration::from_secs(5));
        if answer.is_err() {
            let _ = fs::OpenOptions::new().write(true).open(&fifo); // let it go
        }
        assert_eq!(answer, Ok(None));
    }
}
