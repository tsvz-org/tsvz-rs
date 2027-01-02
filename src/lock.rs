//! The write lock shared with TSVZ.py: an exclusive lock on the file that belongs to the
//! open file description, of the kind TSVZ.py 5.3 and later take: an open file description lock
//! on Linux, `flock` elsewhere. It excludes every lock TSVZ.py takes on the store file (on Linux
//! its appends lock byte 1, its readers byte 0), so an append here also waits for its readers.
//! Closing another descriptor of the file never releases it, and two descriptors exclude each
//! other in one process as in two. Where the kernel or the file system refuses it (Linux before
//! 3.15), a classic POSIX lock, behind an in-process gate: the process loses that one when it
//! closes any descriptor of the file (docs/limitations.md). Readers take no lock.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::Duration;

/// The write lock on one file, held until dropped.
pub struct Guard<'f> {
    file: &'f File,
    /// The file (device and inode) of a classic POSIX lock, in the in-process gate; None for
    /// the open file description's own lock.
    classic: Option<(u64, u64)>,
    /// The flags that `file` had before [`Guard::past`]; None where it is not on NFS.
    had: Option<libc::c_int>,
    /// (dropped last, once the lock is let go of)
    _quiet: Quiet,
}

thread_local! {
    /// How many [`Quiet`] there are in this thread, and what it is to say once there is none.
    static QUIET: Cell<usize> = const { Cell::new(0) };
    static LATER: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// While one is there [`say`] waits.
pub(crate) struct Quiet;

impl Quiet {
    pub(crate) fn new() -> Quiet {
        QUIET.set(QUIET.get() + 1);
        Quiet
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        QUIET.set(QUIET.get().saturating_sub(1));
        if QUIET.get() == 0 {
            LATER.take().into_iter().for_each(|say| say());
        }
    }
}

/// `say` something on standard error, once this thread holds no lock and no signal back: where nobody reads that the write can stand still, and others would
/// wait for the lock as long.
#[cfg(feature = "cli")]
pub(crate) fn say(say: impl FnOnce() + 'static) {
    match QUIET.get() {
        0 => say(),
        // (the first 65,535 and the last, some 10 MB: a file in another encoding can warn at each of its lines, and nobody reads more)
        _ => LATER.with_borrow_mut(|later| {
            if later.len() == 1 << 16 {
                later.pop();
            }
            later.push(Box::new(say));
        }),
    }
}

impl<'f> Guard<'f> {
    /// The locked file.
    pub(crate) fn file(&self) -> &'f File {
        self.file
    }

    /// Whether this process loses the lock when it closes any other descriptor of the file: its
    /// holder must then open none.
    pub(crate) fn classic(&self) -> bool {
        self.classic.is_some()
    }

    /// Have `file`, which is on NFS, read past the pages that its client keeps, for as long as the lock is held. One of them can have been read by the size from
    /// before another host's append, and has zero bytes for the rest, which the client takes for right: a `popitem` moved them up in the place of jobs. And it
    /// drops none of them for a lock that it grants by itself, as while the server has left the file to it (NFSv4). A look at the file's end asks the server then,
    /// too (`nfs_revalidate_file_size`), and no older answer counts any more.
    fn past(&mut self, device: u64) {
        let had = flags(self.file);
        // (the kernel refuses it beside O_APPEND)
        if had >= 0 && set_flags(self.file, had & !libc::O_APPEND | PAST).is_ok() {
            self.had = Some(had);
            // (not under a classic lock, which goes with any other descriptor of the file that is closed: nothing is read by its name then)
            PAST_ON.set(self.classic.is_none().then_some(device));
        }
    }
}

/// What a file is open with to be read past the pages that an NFS client keeps. (For tests, whose files are on a disk of this host, another one, which does nothing to a file: there a
/// read with that one has to begin and to end where a block does.)
#[cfg(target_os = "linux")]
const PAST: libc::c_int = if cfg!(test) {
    libc::O_NONBLOCK
} else {
    libc::O_DIRECT
};
/// Not asked for elsewhere.
#[cfg(not(target_os = "linux"))]
const PAST: libc::c_int = 0;

thread_local! {
    /// The device of the file on NFS that this thread has locked, or looks at ([`Past`]).
    static PAST_ON: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Whether this thread has a file on NFS locked, or looks at it past the client's pages ([`Past`]): what it has read of it by those pages can be wrong.
pub(crate) fn on_nfs() -> bool {
    PAST_ON.get().is_some()
}

/// Open `path` to read it: past the client's pages too where this thread has a file of that mount locked ([`Guard::past`]).
pub(crate) fn open(path: &std::path::Path) -> io::Result<File> {
    let file = File::open(path)?;
    if on_nfs() && file.metadata().ok().map(|it| it.dev()) == PAST_ON.get() {
        set_flags(&file, flags(&file) | PAST)?;
    }
    Ok(file)
}

/// While it is there [`open`] reads past the client's pages on the mount of a file on NFS as under a lock, and no lock is taken.
pub(crate) struct Past;

impl Past {
    /// With the file `path` open so; None where it is not on NFS, or is no plain file. It waits for none.
    pub(crate) fn on(path: &std::path::Path) -> Option<(Past, File)> {
        // (one open, which waits for nothing: in a `tsvz serve` the other requests wait for this one)
        let mut how = File::options();
        let file = how.read(true).custom_flags(libc::O_NONBLOCK).open(path);
        let file = file.ok().filter(crate::parts::by_nfs)?;
        let meta = file.metadata().ok().filter(|it| it.is_file())?;
        set_flags(&file, flags(&file) & !libc::O_NONBLOCK | PAST).ok()?;
        PAST_ON.set(Some(meta.dev()));
        Some((Past, file))
    }
}

impl Drop for Past {
    fn drop(&mut self) {
        PAST_ON.set(None);
    }
}

/// `act` on `file` by the pages and the size that its client keeps, whether it is locked or not, and with `appends` behind its end: for a write, which would go to
/// the server's disk a page at a time without them, and for a look that is to see the programs of this host alone.
pub(crate) fn by_pages<T>(
    file: &File,
    appends: bool,
    act: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let had = flags(file);
    let now = had & !PAST | if appends { libc::O_APPEND } else { 0 };
    if now == had {
        return act();
    }
    set_flags(file, now)?;
    let done = act();
    set_flags(file, had).and(done)
}

/// The flags that `file` is open with.
fn flags(file: &File) -> libc::c_int {
    // SAFETY: fcntl only reads the flags of the open file that `file` keeps.
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) }
}

fn set_flags(file: &File, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: fcntl only sets the flags of the open file that `file` keeps.
    match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags) } {
        0.. => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

type Held = HashSet<(u64, u64)>;

/// The files this process holds a classic lock on: POSIX record locks do not exclude two
/// descriptors of one process.
fn gate() -> (MutexGuard<'static, Held>, &'static Condvar) {
    static GATE: OnceLock<(Mutex<Held>, Condvar)> = OnceLock::new();
    let (held, cv) = GATE.get_or_init(Default::default);
    (held.lock().unwrap_or_else(|e| e.into_inner()), cv)
}

/// Take the write lock on `file` (open for writing); waits as long as another descriptor holds
/// it, in this process or another. With the open file description lock or `flock`, a second
/// call on the same open file description (a `try_clone` of the file, or one `File` used by two
/// threads) is not another descriptor: the lock is granted at once, and the first guard's drop
/// releases it for both. With the classic fallback the second call waits at the in-process gate
/// until the first guard is dropped. Nothing in the crate does either; each caller opens its own
/// `File`.
pub fn lock(file: &File) -> io::Result<Guard<'_>> {
    #[cfg(test)]
    let _waiting = Waiting::on(file)?;
    let free = at_once(file);
    // (asked before the lock: right behind it the client would ask the server for that once more)
    let nfs = (!free && crate::parts::by_nfs(file)).then(|| file.metadata());
    let nfs = nfs.transpose()?.map(|it| it.dev());
    let len = nfs.map_or(0, |_| ALL_BUT_ONE);
    let taken = match free {
        true => Ok(true),
        false => told_of_a_wait(|| own(file, Some(len))),
    };
    let guard = match taken {
        Ok(true) => Ok(Guard {
            file,
            classic: None,
            had: None,
            _quiet: Quiet::new(),
        }),
        Ok(false) => told_of_a_wait(|| lock_classic(file, len)),
        Err(e) => Err(e),
    };
    let mut guard = guard.map_err(|e| match e.raw_os_error() {
        Some(libc::ENOLCK) => io::Error::new(e.kind(), format!("{e}: {NO_SERVICE}")),
        _ => e,
    })?;
    if let Some(device) = nfs {
        guard.past(device);
    }
    ask_for_its_end(file);
    Ok(guard)
}

/// What a lock that is refused with ENOLCK comes from, and what ends it (run on NFSv3 mounts of CentOS 7 and Rocky 8). On a disk of the host's own no lock is.
const NO_SERVICE: &str = "on NFS the lock service of this host or of the server is not running: start it (`systemctl start rpc-statd`), or mount with `nolock` where one host alone writes";

/// Called once by each thread that has waited [`LONG_WAIT`] for a lock, and goes on waiting. Set by the command, which says so: where an NFS server's lock service
/// cannot be reached such a wait has no end. The library itself says nothing.
pub(crate) static WAITS: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// How long a lock is waited for before that is said: up to 1 to 3 s were measured for one beside busy writers.
pub(crate) const LONG_WAIT: Duration = Duration::from_secs(5);

/// Whether the lock on `file` was free, and is taken. Asked where [`WAITS`] is to be told, as the thread for that takes a quarter as long as a whole `set`; and on a disk
/// of the host's own alone, where this cannot hang.
fn at_once(file: &File) -> bool {
    #[cfg(test)]
    if CLASSIC.with(|c| c.get()) {
        return false; // (a thread of a test that is to find no lock but a classic one, whoever has set [`WAITS`] in this process)
    }
    #[cfg(target_os = "linux")]
    if WAITS.get().is_some() && crate::parts::on_own_disk(file) {
        let kind = libc::F_WRLCK as libc::c_int;
        return fcntl(file.as_raw_fd(), F_OFD_SETLK, kind, 0).is_ok();
    }
    let _ = file;
    false
}

/// `wait`, of which [`WAITS`] is told where it takes long. (By a thread of its own, which ends by itself: a kernel that waits for a server runs no
/// signal's handler, and hangs in a lock that is not to be waited for, too.)
fn told_of_a_wait<T>(wait: impl FnOnce() -> T) -> T {
    let Some(tell) = WAITS.get() else {
        return wait();
    };
    let (done, waits) = mpsc::channel::<()>();
    aside(move || {
        if waits.recv_timeout(LONG_WAIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            tell();
        }
    });
    let got = wait();
    drop(done);
    got
}

/// Run `tell`, which says something of a wait, on a thread of its own, which is not waited for: where nobody reads standard error it can stand still there, and who waits goes on all
/// the same; and what this thread holds its warnings back for ([`Quiet`]) is not in its way. It takes no signal, as it can still be there as a part is rewritten: a Ctrl-C would end
/// the program through it. Where no thread can be had, or there is no room for one ([`crate::codec::limited`]), nothing is told.
pub(crate) fn aside(tell: impl FnOnce() + Send + 'static) {
    if !crate::codec::limited() {
        let _ = crate::maint::uninterrupted(|_| std::thread::Builder::new().spawn(tell));
    }
}

/// Linux's SMB client goes on for a second with the size and times it has of a file, under the lock
/// too: a look finds nothing new, and an append is written over another host's. Asked for the file's
/// end, it asks the server (`cifs_llseek`): a longer file shows; a shorter one does not while this
/// host has it open for writing (`is_size_safe_to_change`). An NFS client does so as well
/// ([`Guard::past`]). The file's position stays as it was.
fn ask_for_its_end(mut file: &File) {
    if let Ok(at) = file.stream_position() {
        let _ = end(file);
        let _ = file.seek(SeekFrom::Start(at));
    }
}

/// Where `file`, which this process has locked, ends now, also where another host has appended to it: a client of NFS or SMB asks its server.
pub(crate) fn end(mut file: &File) -> io::Result<u64> {
    #[cfg(test)] // (by the one bit of PAST, which off Linux has none)
    ASKED.set(ASKED.get() + (flags(file) & PAST).count_ones() as usize);
    file.seek(SeekFrom::End(0))
}

#[cfg(test)]
thread_local! {
    /// How many looks of this thread at a file's end asked an NFS server: for tests.
    pub(crate) static ASKED: Cell<usize> = const { Cell::new(0) };
}

/// No other program has this file open, and who opens it, as a shell does for each `>>`, waits until this is dropped ([`alone`]).
pub(crate) struct Alone<'f>(&'f File);

/// Have `file`, on a disk of this host's own ([`crate::parts::local`]), for this process alone; None where anything else has it open, another descriptor of
/// this process too, or it is another user's, or this program handles the signal of [`lease`] itself: its handler would be called each time somebody waits.
pub(crate) fn alone(file: &File) -> Option<Alone<'_>> {
    ask(file).flatten()
}

/// [`alone`], but None where it cannot be told whether anything else has the file open: the lease is refused otherwise than for that (EAGAIN), as of another
/// user's file (EACCES), or where the system gives none at all (`fs.leases-enable=0`: EINVAL). (One question for all: whoever opens the file between two waits
/// for the first and is at work by the second.)
pub(crate) fn ask(file: &File) -> Option<Option<Alone<'_>>> {
    if ![libc::SIG_DFL, libc::SIG_IGN].contains(&on_signal(libc::SIGURG)) {
        return Some(None);
    }
    match lease(file, true) {
        Ok(()) => Some(Some(Alone(file))),
        Err(e) => (e.raw_os_error() == Some(libc::EAGAIN)).then_some(None),
    }
}

/// What this program does on `signal`: SIG_DFL, SIG_IGN, or a handler of its own.
pub(crate) fn on_signal(signal: libc::c_int) -> libc::sighandler_t {
    // SAFETY: an all-zero sigaction is valid, and this call only reads the one in force.
    unsafe {
        let mut now: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut now);
        now.sa_sigaction
    }
}

/// Take a lease of `file`, or give it back. (Whoever waits for one has the kernel send this process a signal: SIGIO, which ends it, unless another is named.
/// This one, SIGURG, is passed over. Named each time: a lease that is given back sets it back.)
#[cfg(target_os = "linux")]
fn lease(file: &File, takes: bool) -> io::Result<()> {
    #[cfg(test)]
    if NO_LEASES.get() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    const F_SETSIG: libc::c_int = 10; // (the libc crate does not name it)
    let fd = file.as_raw_fd();
    let kind = if takes { libc::F_WRLCK } else { libc::F_UNLCK };
    // SAFETY: both only use the descriptor.
    let done = unsafe {
        libc::fcntl(fd, F_SETSIG, libc::SIGURG) == 0 && libc::fcntl(fd, libc::F_SETLEASE, kind) == 0
    };
    done.then_some(()).ok_or_else(io::Error::last_os_error)
}

#[cfg(test)]
thread_local! {
    /// The system gives this thread no lease: for tests.
    pub(crate) static NO_LEASES: Cell<bool> = const { Cell::new(false) };
}

/// Not looked for elsewhere.
#[cfg(not(target_os = "linux"))]
fn lease(_file: &File, _takes: bool) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Drop for Alone<'_> {
    fn drop(&mut self) {
        let _ = lease(self.0, false);
    }
}

/// [`lock`] by a classic POSIX lock on the first `len` bytes, behind the in-process gate.
pub(crate) fn lock_classic(file: &File, len: libc::off_t) -> io::Result<Guard<'_>> {
    let meta = file.metadata()?;
    let id = (meta.dev(), meta.ino());
    let (mut held, cv) = gate();
    while held.contains(&id) {
        held = cv.wait(held).unwrap_or_else(|e| e.into_inner());
    }
    held.insert(id);
    drop(held);
    let guard = Guard {
        file,
        classic: Some(id),
        had: None,
        _quiet: Quiet::new(),
    };
    // Dropped on failure: the gate is opened again.
    fcntl(
        file.as_raw_fd(),
        libc::F_SETLKW,
        libc::F_WRLCK as libc::c_int,
        len,
    )?;
    Ok(guard)
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if let Some(had) = self.had {
            let _ = set_flags(self.file, had);
            PAST_ON.set(None);
        }
        let Some(id) = self.classic else {
            let _ = own(self.file, None);
            return;
        };
        let _ = fcntl(
            self.file.as_raw_fd(),
            libc::F_SETLK,
            libc::F_UNLCK as libc::c_int,
            0,
        );
        let (mut held, cv) = gate();
        held.remove(&id);
        cv.notify_all();
    }
}

#[cfg(target_os = "linux")]
const F_OFD_SETLK: libc::c_int = 37;
#[cfg(target_os = "linux")]
const F_OFD_SETLKW: libc::c_int = 38;

/// Lock (the first `len` bytes of) or unlock (None) the file by its open file description: an open file description
/// lock on Linux, `flock` elsewhere. Ok(false) when the kernel or file system has no such lock.
fn own(file: &File, len: Option<libc::off_t>) -> io::Result<bool> {
    #[cfg(test)]
    if CLASSIC.with(|c| c.get()) {
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    {
        let (cmd, kind, len) = match len {
            Some(len) => (F_OFD_SETLKW, libc::F_WRLCK as libc::c_int, len),
            None => (F_OFD_SETLK, libc::F_UNLCK as libc::c_int, 0),
        };
        match fcntl(file.as_raw_fd(), cmd, kind, len) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(false), // before Linux 3.15
            Err(e) => Err(e),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let op = if len.is_some() {
            libc::LOCK_EX
        } else {
            libc::LOCK_UN
        };
        loop {
            // SAFETY: flock only operates on the descriptor, which `file` keeps open.
            if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
                return Ok(true);
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => {}
                // A file system without flock, as TSVZ.py tells it.
                Some(n) if n == libc::ENOTSUP || n == libc::EOPNOTSUPP || n == libc::EINVAL => {
                    return Ok(false);
                }
                _ => return Err(e),
            }
        }
    }
}

/// The length of a lock on every byte but the last one that a file can have: what a write locks on NFS, and of any other file all (0: to the end, wherever that is). Under a lock
/// on the whole file Linux's NFS client takes its pages for right and sends them whole (`nfs_can_extend_write`), with zero bytes for what another host has appended since it looked: 52 of
/// 20,831 rows were gone so, with this length 3 of 38,220. It meets every lock that the other one does. Not elsewhere: AFS's clients keep any lock but one on the whole
/// file on their own host (by their sources).
const ALL_BUT_ONE: libc::off_t = libc::off_t::MAX;

fn fcntl(fd: libc::c_int, cmd: libc::c_int, kind: libc::c_int, len: libc::off_t) -> io::Result<()> {
    // SAFETY: an all-zero `flock` is valid; the fields set below describe the first `len` bytes of the file, all of it for 0.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = kind as _;
    fl.l_whence = libc::SEEK_SET as _;
    fl.l_len = len;
    loop {
        // SAFETY: `fd` stays open for the call; `fl` is a valid `flock`.
        if unsafe { libc::fcntl(fd, cmd, &fl as *const libc::flock) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EINVAL) if fl.l_len != 0 => fl.l_len = 0, // (NFSv2 takes no such length: `nfs_lock_check_bounds`, not run)
            _ => return Err(e),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// This thread takes classic locks only ([`Classic`]).
    static CLASSIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, this thread finds no lock but a classic one, as on a system without the others:
/// for tests.
#[cfg(test)]
pub(crate) struct Classic;

#[cfg(test)]
impl Classic {
    pub(crate) fn here() -> Classic {
        CLASSIC.with(|c| c.set(true));
        Classic
    }
}

#[cfg(test)]
impl Drop for Classic {
    fn drop(&mut self) {
        CLASSIC.with(|c| c.set(false));
    }
}

/// The files threads are in [`lock`] for, one entry each: for tests.
#[cfg(test)]
static WAITING: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

#[cfg(test)]
struct Waiting((u64, u64));

#[cfg(test)]
impl Waiting {
    fn on(file: &File) -> io::Result<Waiting> {
        let meta = file.metadata()?;
        let id = (meta.dev(), meta.ino());
        WAITING.lock().unwrap().push(id);
        Ok(Waiting(id))
    }
}

#[cfg(test)]
impl Drop for Waiting {
    fn drop(&mut self) {
        let mut w = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = w.iter().position(|id| *id == self.0) {
            w.swap_remove(i);
        }
    }
}

/// How many threads are inside [`lock`] for `path`, waiting for it (the holder has left it): for
/// tests.
#[cfg(test)]
pub(crate) fn waiters_on(path: &std::path::Path) -> usize {
    let meta = std::fs::metadata(path).unwrap();
    let id = (meta.dev(), meta.ino());
    WAITING.lock().unwrap().iter().filter(|w| **w == id).count()
}

/// Tests that start a child process hold this for writing while it lives ([`forking`]); a test
/// that takes a lock and then expects that dropping it lets the lock go holds it for reading
/// ([`quiet`]). A child holds a copy of every descriptor of the process until it exits (or
/// execs), and a lock goes with its open file description: one dropped meanwhile would still be
/// held, for a few milliseconds.
#[cfg(test)]
static FORKING: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Held by a test while it starts a child process and waits for it.
#[cfg(test)]
pub(crate) fn forking() -> std::sync::RwLockWriteGuard<'static, ()> {
    FORKING.write().unwrap_or_else(|e| e.into_inner())
}

/// Held by a test that expects a dropped lock to be let go of at once: no child is alive meanwhile.
#[cfg(test)]
pub(crate) fn quiet() -> std::sync::RwLockReadGuard<'static, ()> {
    FORKING.read().unwrap_or_else(|e| e.into_inner())
}

/// Whether another process would find `path` locked now (a child process tries to lock it): for
/// tests. Panics when the child cannot open the file, which says nothing about its lock.
#[cfg(test)]
pub(crate) fn locked_elsewhere(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let _alone = forking();
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the child only calls async-signal-safe functions (open, fcntl, _exit).
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork");
    if pid == 0 {
        // SAFETY: as above; `c` was made before the fork, and `fl` is a plain struct.
        unsafe {
            let fd = libc::open(c.as_ptr(), libc::O_RDWR);
            if fd < 0 {
                libc::_exit(2);
            }
            let mut fl: libc::flock = std::mem::zeroed();
            fl.l_type = libc::F_WRLCK as _;
            fl.l_whence = libc::SEEK_SET as _;
            libc::_exit(if libc::fcntl(fd, libc::F_SETLK, &fl) != 0 {
                1
            } else {
                0
            });
        }
    }
    let mut status = 0;
    // SAFETY: waits for the child made above.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status));
    match libc::WEXITSTATUS(status) {
        0 => false,
        1 => true,
        n => panic!("the child could not open {}: {n}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Lock `second` on a thread while `first` holds `guard`: the thread gets it only once the
    /// guard is dropped. Waits until the thread is counted as waiting, not for a time that a
    /// busy host may not give it; a lock that does not exclude lets it through at once.
    fn excludes(
        guard: Guard<'_>,
        second: &Path,
        take: fn(&File) -> io::Result<Guard<'_>>,
    ) -> Vec<&'static str> {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (p2, o2) = (second.to_path_buf(), order.clone());
        let t = std::thread::spawn(move || {
            let file = OpenOptions::new().append(true).open(&p2).unwrap();
            let waiting = Waiting::on(&file).unwrap(); // `lock_classic` does not count itself
            let _g = take(&file).unwrap();
            drop(waiting);
            o2.lock().unwrap().push("second");
        });
        // 10 s: how long the other tests give a thread to get going.
        let deadline = Instant::now() + Duration::from_secs(10);
        while waiters_on(second) == 0 && !t.is_finished() {
            assert!(
                Instant::now() < deadline,
                "the thread never came to the lock"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // Counted, it is a few instructions from blocking; a lock that let it through would
        // have it done well within this.
        std::thread::sleep(Duration::from_millis(50));
        order.lock().unwrap().push("first");
        drop(guard);
        t.join().unwrap();
        order.lock().unwrap().clone()
    }

    #[test]
    fn two_descriptors_in_one_process_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.tsvz");
        std::fs::write(&path, "").unwrap();
        let first = OpenOptions::new().append(true).open(&path).unwrap();
        let guard = lock(&first).unwrap();
        assert_eq!(excludes(guard, &path, lock), ["first", "second"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn on_nfs_alone_the_lock_leaves_out_the_last_byte() {
        // An NFS client sends whole pages under a lock on the whole file, and a row that another host had just appended was gone. AFS keeps any other lock on its own host.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.tsvz");
        std::fs::write(&path, "a\t1\n").unwrap();
        for (on_nfs, len) in [(true, libc::off_t::MAX), (false, 0)] {
            crate::parts::ON_NFS.with(|on| on.set(on_nfs));
            let file = OpenOptions::new().append(true).open(&path).unwrap();
            let guard = lock(&file).unwrap();
            crate::parts::ON_NFS.with(|on| on.set(false));
            if guard.classic.is_some() {
                return; // (a process is not told of a classic lock of its own)
            }
            let other = OpenOptions::new().append(true).open(&path).unwrap();
            // SAFETY: an all-zero `flock` is valid, and `other` stays open for the calls, which write the lock that is in the way into it.
            let mut fl: libc::flock = unsafe { std::mem::zeroed() };
            const F_OFD_GETLK: libc::c_int = 36;
            let mut asks = || {
                fl.l_type = libc::F_WRLCK as _;
                (fl.l_start, fl.l_len, fl.l_pid) = (0, 0, 0);
                let got = unsafe { libc::fcntl(other.as_raw_fd(), F_OFD_GETLK, &mut fl) };
                assert_eq!(got, 0);
                (fl.l_type == libc::F_WRLCK as _, fl.l_start, fl.l_len)
            };
            assert_eq!(asks(), (true, 0, len));
            drop(guard);
            assert!(!asks().0, "the unlock left some of it");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_locked_file_on_nfs_is_read_past_its_clients_pages_and_written_by_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.tsvz");
        std::fs::write(&path, "a\t1\n").unwrap();
        let file = OpenOptions::new().read(true).append(true).open(&path);
        let file = file.unwrap();
        // (the locked file itself, and one that is opened by its name meanwhile)
        let open_with = || {
            let it = flags(&file) & (PAST | libc::O_APPEND);
            (it, flags(&open(&path).unwrap()) & PAST)
        };
        assert_eq!(open_with(), (libc::O_APPEND, 0));
        crate::parts::ON_NFS.with(|on| on.set(true));
        let guard = lock(&file).unwrap();
        crate::parts::ON_NFS.with(|on| on.set(false));
        assert_eq!(open_with(), (PAST, PAST));
        // (not one on another mount, which may take no such reads)
        let other = open(Path::new("/proc/self/status")).unwrap();
        assert_eq!(flags(&other) & PAST, 0);
        for (appends, with) in [(true, libc::O_APPEND), (false, 0)] {
            by_pages(&file, appends, || {
                assert_eq!(open_with().0, with);
                Ok(())
            })
            .unwrap();
            assert_eq!(open_with(), (PAST, PAST));
        }
        drop(guard);
        assert_eq!(open_with(), (libc::O_APPEND, 0));
        drop(lock(&file).unwrap());
        assert_eq!(open_with(), (libc::O_APPEND, 0));
        // A classic lock goes with any other descriptor of the file that is closed: nothing may be read by its name then.
        let _classic = Classic::here();
        crate::parts::ON_NFS.with(|on| on.set(true));
        let guard = lock(&file).unwrap();
        crate::parts::ON_NFS.with(|on| on.set(false));
        assert_eq!((open_with(), on_nfs()), ((PAST, 0), false));
        drop(guard);
        assert_eq!(open_with(), (libc::O_APPEND, 0));
    }

    #[test]
    fn the_second_look_takes_a_plain_file_alone_and_waits_for_none() {
        let dir = tempfile::tempdir().unwrap();
        let (path, fifo) = (dir.path().join("s.tsvz"), dir.path().join("f.tsvz"));
        std::fs::write(&path, "a\t1\n").unwrap();
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo reads the NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (said, hears) = mpsc::channel();
        std::thread::spawn(move || {
            crate::parts::ON_NFS.with(|on| on.set(true));
            let open_with = || (on_nfs(), flags(&open(&path).unwrap()) & PAST);
            // (reads go past the client's pages while the look is there, and no longer)
            let during = Past::on(&path).map(|_look| open_with());
            let after = open_with();
            said.send((during, after, Past::on(&fifo).is_some()))
        });
        // (a look that waits would never end; the others take no time, on a busy machine too)
        let got = hears.recv_timeout(Duration::from_secs(60));
        assert_eq!(got, Ok((Some((true, PAST)), (false, 0), false)));
    }

    #[test]
    fn the_lock_outlives_closing_another_descriptor_of_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.tsvz");
        std::fs::write(&path, "").unwrap();
        let file = OpenOptions::new().append(true).open(&path).unwrap();
        let guard = lock(&file).unwrap();
        if guard.classic.is_some() {
            return; // no open file description lock here: a classic one goes with any close
        }
        drop(File::open(&path).unwrap());
        assert!(locked_elsewhere(&path), "the lock went with the close");
        drop(guard);
        assert!(!locked_elsewhere(&path));
    }

    fn classic(file: &File) -> io::Result<Guard<'_>> {
        lock_classic(file, 0)
    }

    #[test]
    fn the_classic_fallback_excludes_other_processes_and_threads_by_file() {
        // Where the kernel refuses the description's own lock: the gate stands in for the
        // exclusion a classic lock does not give within one process, by file, under any name.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.tsvz.1");
        let other = dir.path().join("s.tsvz.1.rotated"); // a rotation's link, before the unlink
        std::fs::write(&path, "").unwrap();
        std::fs::hard_link(&path, &other).unwrap();
        let first = OpenOptions::new().append(true).open(&path).unwrap();
        let guard = classic(&first).unwrap();
        assert!(locked_elsewhere(&path));
        assert_eq!(excludes(guard, &other, classic), ["first", "second"]);
        assert!(!locked_elsewhere(&path), "released");
    }
}
