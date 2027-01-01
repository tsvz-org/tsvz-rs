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
use std::os::unix::fs::MetadataExt;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::Duration;

/// The write lock on one file, held until dropped.
pub struct Guard<'f> {
    file: &'f File,
    /// The file (device and inode) of a classic POSIX lock, in the in-process gate; None for
    /// the open file description's own lock.
    classic: Option<(u64, u64)>,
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
    taken(file, false)
}

/// [`lock`], for who reads the file and then writes over it. An NFS client can have read its last page by an old size meanwhile, for another program: zero bytes stand there for
/// the rows that came since, and a new size drops no page while the file is open to be written. Taken once more, now that the size is right, the lock drops them ([`end`]).
pub(crate) fn lock_to_rewrite(file: &File) -> io::Result<Guard<'_>> {
    taken(file, true)
}

fn taken(mut file: &File, rewrites: bool) -> io::Result<Guard<'_>> {
    #[cfg(test)]
    let _waiting = Waiting::on(file)?;
    let free = at_once(file);
    // (asked before the lock: behind it an NFS client has forgotten what it knew of the file, and asks its server for that too)
    let len = if free { 0 } else { range(file) };
    let taken = match free {
        true => Ok(true),
        false => told_of_a_wait(|| own(file, Some(len))),
    };
    let guard = match taken {
        Ok(true) => Ok(Guard {
            file,
            classic: None,
            _quiet: Quiet::new(),
        }),
        Ok(false) => told_of_a_wait(|| lock_classic(file)),
        Err(e) => Err(e),
    };
    let guard = guard.map_err(|e| match e.raw_os_error() {
        Some(libc::ENOLCK) => io::Error::new(e.kind(), format!("{e}: {NO_SERVICE}")),
        _ => e,
    })?;
    if let Ok(at) = file.stream_position() {
        ask_for_its_end(file, len != 0);
        if rewrites && len != 0 {
            let _ = end(file, true);
        }
        let _ = file.seek(SeekFrom::Start(at));
    }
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
/// signal's handler, and hangs in a lock that is not to be waited for, too. It is not waited for: where nobody reads what it says it can stand still, and
/// this program has the lock by then. Where no thread can be had, or there is no room for one ([`crate::codec::limited`]), nothing is told.)
fn told_of_a_wait<T>(wait: impl FnOnce() -> T) -> T {
    let Some(tell) = WAITS.get().filter(|_| !crate::codec::limited()) else {
        return wait();
    };
    let (done, waits) = mpsc::channel::<()>();
    let tells = move || {
        if waits.recv_timeout(LONG_WAIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            tell();
        }
    };
    // (it takes no signal, as it can still be there as a part is rewritten: a Ctrl-C would end the program through it)
    let _ = crate::maint::uninterrupted(|_| std::thread::Builder::new().spawn(tells));
    let got = wait();
    drop(done);
    got
}

/// Have the client of a network mount look at the end of `file`, which is locked now, as its server has it, so that all that the lock's holder looks at and writes goes by that.
///
/// Linux's SMB client goes on for a second with the size and times it has of a file, under the lock
/// too: a look finds nothing new, and an append is written over another host's. Asked for the file's
/// end, it asks the server (`cifs_llseek`): a longer file shows; a shorter one does not while this
/// host has it open for writing (`is_size_safe_to_change`).
///
/// An NFS client forgets the size as it takes a lock. But the answer to another program's open() or stat(), which the server gave before, can come behind the lock: the size in it then
/// counts, and an append goes over the rows that another host has added since. Not once the client has looked [`past_the_cache`].
fn ask_for_its_end(mut file: &File, nfs: bool) {
    let _ = past_the_cache(file, nfs, || file.seek(SeekFrom::End(0)));
}

/// `look` at `file`, on NFS with O_DIRECT set on it: the client then asks the server at each look at the end, whatever it knows, takes no older answer from then on, and reads nothing out
/// of its pages (`nfs_revalidate_file_size`, `nfs_inode_attrs_need_update`).
pub(crate) fn past_the_cache<T>(file: &File, _nfs: bool, look: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "linux")]
    if _nfs {
        #[cfg(test)]
        PAST.set(PAST.get() + 1);
        // SAFETY: both calls read and set the flags of the open file that `file` keeps.
        let set =
            |flags: libc::c_int| unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags) };
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        // (without O_APPEND, which NFS refuses beside it. Where O_DIRECT is refused the look is a plain one)
        if flags >= 0 && set(flags & !libc::O_APPEND | libc::O_DIRECT) >= 0 {
            let seen = look();
            set(flags);
            return seen;
        }
    }
    let _ = file;
    look()
}

#[cfg(test)]
thread_local! {
    /// How many looks of this thread went past the cache: for tests.
    static PAST: Cell<usize> = const { Cell::new(0) };
}

/// Where `file`, which this process has locked, ends now, also where another host has appended to it. An NFS client (`_nfs`: [`crate::parts::on_nfs`])
/// goes by the size and the pages that it keeps, for 3 s and more; it lets go of both, and asks the server, where a lock is taken: this one once more.
/// Not elsewhere: an SMB client keeps each of them, and hands all to the server in one request once another host opens the file; the server refuses the
/// second, and the first with it, and that host has the lock too (by the sources of both, not run). There the look at the end is what asks.
pub(crate) fn end(mut file: &File, _nfs: bool) -> io::Result<u64> {
    #[cfg(target_os = "linux")]
    if _nfs {
        let (fd, kind) = (file.as_raw_fd(), libc::F_WRLCK as libc::c_int);
        let again = |cmd| fcntl(fd, cmd, kind, ALL_BUT_ONE);
        let _ = again(F_OFD_SETLK).or_else(|_| again(libc::F_SETLK));
    }
    file.seek(SeekFrom::End(0))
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

/// [`lock`] by a classic POSIX lock, behind the in-process gate.
pub(crate) fn lock_classic(file: &File) -> io::Result<Guard<'_>> {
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
        _quiet: Quiet::new(),
    };
    // Dropped on failure: the gate is opened again.
    fcntl(
        file.as_raw_fd(),
        libc::F_SETLKW,
        libc::F_WRLCK as libc::c_int,
        range(file),
    )?;
    Ok(guard)
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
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

/// Lock `len` bytes of the file (0: all), or unlock (None) by its open file description: an open file description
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
        let op = len.map_or(libc::LOCK_UN, |_| libc::LOCK_EX);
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

/// The length of a lock on every byte but the last one that a file can have.
const ALL_BUT_ONE: libc::off_t = libc::off_t::MAX;

/// How much of `file` a write locks: all of it (0: to the end, wherever that is), but on NFS every byte but the last one that a file can have. Under a lock on the whole file
/// Linux's NFS client takes its pages for right and sends them whole (`nfs_can_extend_write`), with zero bytes for what another host has appended since it looked: 52 of
/// 20,831 rows were gone so, with this length 3 of 38,220. It meets every lock that the other one does. Not elsewhere: AFS's clients keep any lock but one on the whole
/// file on their own host (by their sources).
fn range(file: &File) -> libc::off_t {
    if crate::parts::by_nfs(file) {
        ALL_BUT_ONE
    } else {
        0
    }
}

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
    fn on_nfs_alone_the_look_behind_a_lock_goes_past_the_cache() {
        // An answer that the server gave before another host's append can come behind the lock, and its size counted: 3 of 38,220 rows were written over so. With O_DIRECT the client
        // asks at the look itself, and takes no older answer from then on. (No stand-in for the client: that the look is made so is all that is to be seen here.)
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.tsvz");
        std::fs::write(&path, "a\t1\n").unwrap();
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        // SAFETY: both calls read or set the flags of the open file that `file` keeps.
        let flags = || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        let before = flags();
        let takes = unsafe {
            libc::fcntl(
                file.as_raw_fd(),
                libc::F_SETFL,
                before & !libc::O_APPEND | libc::O_DIRECT,
            )
        } == 0;
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, before) };
        for on_nfs in [true, false] {
            crate::parts::ON_NFS.with(|on| on.set(on_nfs));
            let seen = past_the_cache(&file, on_nfs, flags);
            crate::parts::ON_NFS.with(|on| on.set(false));
            let direct = on_nfs && takes; // (some file systems refuse it: then the look is a plain one)
            assert_eq!(
                (seen & libc::O_DIRECT != 0, seen & libc::O_APPEND != 0),
                (direct, !direct)
            );
            assert_eq!(flags(), before);
        }
        crate::parts::ON_NFS.with(|on| on.set(true));
        PAST.set(0);
        let mut at = &file;
        at.seek(SeekFrom::Start(2)).unwrap();
        drop(lock(&file).unwrap());
        assert_eq!((PAST.get(), at.stream_position().unwrap()), (1, 2));
        drop(lock_to_rewrite(&file).unwrap());
        assert_eq!((PAST.get(), at.stream_position().unwrap()), (2, 2));
        crate::parts::ON_NFS.with(|on| on.set(false));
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
        let guard = lock_classic(&first).unwrap();
        assert!(locked_elsewhere(&path));
        assert_eq!(excludes(guard, &other, lock_classic), ["first", "second"]);
        assert!(!locked_elsewhere(&path), "released");
    }
}
