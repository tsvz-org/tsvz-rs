//! The pointer file of a store (§21.2): how a handler announces itself, and how a client decides
//! whether to use it (§21.2.4).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::handler::protocol::{decode, field};
use crate::maint::numberless;
use crate::parts;

/// The first line of a pointer file: its format and protocol version (§21.2.2).
pub const MAGIC: &str = "tsvz-handler\t1";
/// A larger file is not a pointer file.
const SIZE_LIMIT: u64 = 64 << 10;

/// The pointer file of `store`: the store path as given, plus `.serve` (§21.2.1).
pub fn path_of(store: &Path) -> PathBuf {
    let mut path = store.as_os_str().to_owned();
    path.push(".serve");
    PathBuf::from(path)
}

/// This host's name, as pointer files name it (§21.2.2).
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into buf.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// Take `flock(LOCK_EX|LOCK_NB)` on `file`: false when another open file holds it.
fn try_flock(file: &File) -> io::Result<bool> {
    // SAFETY: flock only operates on the descriptor, which `file` keeps open.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(e)
    }
}

/// Whether the lock that another open file holds on `file` is a shared one: a look whether a handler holds
/// it ([`held`]), and no handler, which holds it alone.
fn looked_at(file: &File) -> bool {
    // SAFETY: flock only operates on the descriptor, which `file` keeps open.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) == 0
            && libc::flock(file.as_raw_fd(), libc::LOCK_UN) == 0
    }
}

/// [`try_flock`], tried again for up to a second while only looks hold `file` (§21.2.4): a command that looks
/// whether a handler holds it locks it for microseconds; on a busy machine, put aside in the middle of its
/// look, for over 60 ms.
fn take_flock(file: &File) -> io::Result<bool> {
    let started = Instant::now();
    while !try_flock(file)? {
        if !looked_at(file) || started.elapsed() > Duration::from_secs(1) {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(true)
}

/// Whether `path` still names the open `file` (no link is followed).
fn names(path: &Path, file: &File) -> bool {
    match (std::fs::symlink_metadata(path), file.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// A handler's pointer file as a name: where it is, and which file (its device and inode, which no other file
/// gets while the handler holds it open).
#[derive(Clone)]
pub struct Place {
    path: PathBuf,
    file: (u64, u64),
}

impl Place {
    /// Whether the path, as the store's was given, still names the handler's file (§21.2.3). Not so where it is
    /// gone or another is there: the file was removed, or a folder on the path renamed, and the store's own path
    /// then leads to whatever is at the old name now. A look that fails otherwise says nothing (a mount that is
    /// away for a moment).
    pub fn holds(&self) -> bool {
        use io::ErrorKind::{NotADirectory, NotFound};
        match std::fs::symlink_metadata(&self.path) {
            Ok(now) => (now.dev(), now.ino()) == self.file,
            Err(e) => !matches!(e.kind(), NotFound | NotADirectory),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Open a pointer file for reading without following a link or blocking on a FIFO.
fn open_pointer(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// Read a pointer file: Ok(None) when there is none, its fields (None when it is not a pointer
/// file of protocol 1) and metadata, or why the file there cannot be one.
#[allow(clippy::type_complexity)]
fn read(
    path: &Path,
) -> Result<Option<(Option<HashMap<String, String>>, std::fs::Metadata)>, String> {
    let mut file = match open_pointer(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} is not a regular file ({e})", path.display())),
    };
    let kind = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !kind.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut data = Vec::new();
    Read::by_ref(&mut file)
        .take(SIZE_LIMIT + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // Taken after the read, so that a pointer removed while it was read has no name left in it.
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if data.len() as u64 > SIZE_LIMIT {
        return Err(format!(
            "{} is too large to be a pointer file",
            path.display()
        ));
    }
    Ok(Some((parse(&data), meta)))
}

/// The fields of a pointer file's bytes; None when it is not a pointer file of protocol 1.
fn parse(data: &[u8]) -> Option<HashMap<String, String>> {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.split('\n');
    if lines.next() != Some(MAGIC) {
        return None;
    }
    let fields = lines
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, value)| (name.to_string(), decode(value)))
        .collect();
    Some(fields)
}

/// What a trusted pointer file says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// `unix:PATH`.
    pub address: String,
    pub host: String,
    pub pid: String,
    /// The uid owning the pointer file: the socket and the handler must run as it.
    pub owner: u32,
}

/// The uid owning `store` (its first part), if it has one. A part 0 under another name than the store's (§20.1.3) does
/// not say whose store it is.
fn store_owner(store: &Path) -> Option<u32> {
    let list = parts::list(store).ok()?;
    list.iter()
        .filter(|p| p.ordinal.is_some() || p.path == store)
        .find_map(|p| std::fs::metadata(&p.path).ok().map(|m| m.uid()))
}

/// The pointer file of `store`, checked as §21.2.4 says: Ok(None) when there is no usable
/// pointer file and nothing to report (none, not of this protocol, incomplete, or removed as it
/// was read: its handler stopped); Err with why one that exists is not trusted (a client warns,
/// §20.8.2).
pub fn lookup(store: &Path) -> Result<Option<Info>, String> {
    let path = path_of(store);
    let mut found = None;
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(50)); // a handler may be writing it
        }
        match read(&path)? {
            None => return Ok(None),
            Some((Some(fields), meta))
                if fields.contains_key("address") && fields.contains_key("host") =>
            {
                found = Some((fields, meta));
                break;
            }
            Some(_) => continue,
        }
    }
    let Some((fields, meta)) = found else {
        return Ok(None);
    };
    trust(store, &path, fields, &meta)
}

/// Whether a handler holds the pointer file of `store`: its `flock`, which the system lets go when
/// the handler's process ends, so that a handler killed before it removed its pointer file holds
/// none. True when that cannot be told (the file cannot be opened, or locking it fails otherwise
/// than because the lock is held). The look takes a shared lock for a moment, when none is held: a
/// `serve` that starts in that moment looks again ([`take`]).
pub fn held(store: &Path) -> bool {
    let Ok(file) = open_pointer(&path_of(store)) else {
        return true;
    };
    // SAFETY: flock only operates on the descriptor, which `file` keeps open; closing it lets go
    // of the lock taken here.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

/// Whether `store`'s pointer file still names the handler `handler`: the same process id and
/// address (another handler may have the same id, reused), and a handler holds it ([`held`]). One
/// that cannot be read or is not trusted says nothing of the handler, so it counts as still naming
/// it.
pub fn names_handler(store: &Path, handler: &Info) -> bool {
    match lookup(store) {
        Ok(None) => false,
        Ok(Some(now)) => now.pid == handler.pid && now.address == handler.address && held(store),
        Err(_) => true,
    }
}

/// Wait until the pointer file of `store` no longer names the handler `handler`, which removes it
/// once every write it acknowledged is written, or holds it no longer (its process ended); false
/// when `deadline` comes first.
pub fn wait_gone(store: &Path, handler: &Info, deadline: Instant) -> bool {
    while names_handler(store, handler) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Whether the pointer file at `path`, read as `fields` with `meta` (its open file's), may be used
/// (§21.2.4): its handler's [`Info`], Ok(None) when it names no handler, or why it is not trusted.
fn trust(
    store: &Path,
    path: &Path,
    fields: HashMap<String, String>,
    meta: &std::fs::Metadata,
) -> Result<Option<Info>, String> {
    if meta.nlink() == 0 {
        // Removed before `meta` was taken, after the file was read: its handler has stopped, as if
        // there were none. A removal after that is not seen: the socket it names is gone or
        // refuses, which a client reports as a handler that does not answer.
        return Ok(None);
    }
    // SAFETY: geteuid only reads the process's user id.
    let me = unsafe { libc::geteuid() };
    // (one who has no number here is not known to be it)
    let theirs = || Some(meta.uid()) == store_owner(store) && !numberless(meta.uid(), "u");
    if meta.uid() != me && !theirs() {
        return Err(format!(
            "{} is owned by uid {}, neither you nor the owner of the store",
            path.display(),
            meta.uid()
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} is writable by others than its owner",
            path.display()
        ));
    }
    if meta.nlink() > 1 {
        // Its owner wrote it, but not necessarily here: anyone may link a file they can see.
        return Err(format!(
            "{} has another name (a hard link), so its owner may not have put it there",
            path.display()
        ));
    }
    if let Some(name) = fields
        .iter()
        .find(|(_, value)| value.chars().any(|c| (c as u32) < 32))
        .map(|(name, _)| name)
    {
        return Err(format!(
            "{} has a control character in its {name}",
            path.display()
        ));
    }
    let address = fields["address"].clone();
    if !address.starts_with("unix:") {
        return Err(format!(
            "{} names {address}, which is not a Unix-domain socket",
            path.display()
        ));
    }
    Ok(Some(Info {
        address,
        host: fields["host"].clone(),
        pid: fields.get("pid").cloned().unwrap_or_default(),
        owner: meta.uid(),
    }))
}

/// Why a trusted pointer's handler cannot be used; `quiet` when that is expected (another host,
/// no permission to connect), so a client need not warn.
#[derive(Debug)]
pub struct Unreachable {
    pub quiet: bool,
    pub message: String,
}

fn unreachable(message: String) -> Unreachable {
    Unreachable {
        quiet: false,
        message,
    }
}

/// Connect to the socket at `path`, waiting at most `patience` while its listen queue is full: a
/// handler that does not accept (stuck, or stopped by a signal) is given up on, not waited for
/// forever, as a blocking `connect` would.
fn connect_within(path: &Path, patience: Duration) -> io::Result<UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: sockaddr_un is plain data, for which all zeroes is a valid value.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path is too long for a socket",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    #[cfg(target_vendor = "apple")]
    {
        addr.sun_len = len as u8;
    }
    // Close-on-exec as the socket is made, where the system can (a child that another thread
    // spawns meanwhile would keep the connection open); else right after, checked.
    #[cfg(not(target_vendor = "apple"))]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(target_vendor = "apple")]
    let kind = libc::SOCK_STREAM;
    // SAFETY: socket makes a new descriptor, owned below.
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let raw = fd.as_raw_fd();
    // SAFETY: fcntl sets the descriptor flags of the descriptor `fd` owns.
    #[cfg(target_vendor = "apple")]
    if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl reads the file status flags of the descriptor `fd` owns.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let deadline = Instant::now() + patience;
    loop {
        // SAFETY: connect reads `len` bytes of `addr`, a sockaddr_un.
        let r = unsafe { libc::connect(raw, (&raw const addr).cast::<libc::sockaddr>(), len) };
        if r == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10)); // the listen queue is full
            }
            Some(libc::EAGAIN) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the handler is not accepting connections",
                ));
            }
            Some(libc::EINPROGRESS) => {
                let mut poll = libc::pollfd {
                    fd: raw,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let wait = deadline.saturating_duration_since(Instant::now());
                // SAFETY: poll reads and writes the one pollfd entry.
                if unsafe { libc::poll(&mut poll, 1, wait.as_millis() as libc::c_int) } != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the handler is not accepting connections",
                    ));
                }
                let mut error: libc::c_int = 0;
                let mut size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: getsockopt writes one c_int and its size.
                unsafe {
                    libc::getsockopt(
                        raw,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&raw mut error).cast(),
                        &mut size,
                    )
                };
                if error != 0 {
                    return Err(io::Error::from_raw_os_error(error));
                }
                break;
            }
            _ => return Err(e),
        }
    }
    // SAFETY: as above: the connection blocks again, as callers expect.
    if unsafe { libc::fcntl(raw, libc::F_SETFL, flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixStream::from(fd))
}

/// The uid of the process on the other end of `stream`.
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: getsockopt writes at most `len` bytes into `cred`.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: getpeereid writes the two ids.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid)
    }
}

/// Connect to the handler a trusted pointer names (§21.2.4): on this host, through a socket
/// owned by the pointer's owner, to a process running as that user. `timeout` limits each
/// answer.
pub fn connect(info: &Info, timeout: Option<Duration>) -> Result<UnixStream, Unreachable> {
    if info.host != hostname() {
        return Err(Unreachable {
            quiet: true,
            message: format!("it runs on host {}", info.host),
        });
    }
    let path = Path::new(&info.address["unix:".len()..]);
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| unreachable(format!("{}: {e}", path.display())))?;
    if !meta.file_type().is_socket() {
        return Err(unreachable(format!("{} is not a socket", path.display())));
    }
    if meta.uid() != info.owner {
        return Err(unreachable(format!(
            "the socket {} is owned by uid {}, not by the owner of the pointer file",
            path.display(),
            meta.uid()
        )));
    }
    let stream = connect_within(path, Duration::from_millis(500)).map_err(|e| Unreachable {
        quiet: e.kind() == io::ErrorKind::PermissionDenied,
        message: format!("{}: {e}", path.display()),
    })?;
    let uid = peer_uid(&stream).map_err(|e| unreachable(format!("{}: {e}", path.display())))?;
    if uid != info.owner {
        return Err(unreachable(format!(
            "the process behind {} runs as uid {uid}, not as the owner of the pointer file",
            path.display()
        )));
    }
    let _ = stream.set_read_timeout(timeout);
    Ok(stream)
}

/// Connect to the handler that serves `store`, which its pointer file, read as `info`, names
/// ([`connect`]), and which holds that file ([`held`]). A copy of a served store's directory (`cp -r`, a
/// snapshot) holds a copy of the pointer file: that one names the original's handler and is held by none,
/// and what was meant for the copy would be done to the original. Looked at once connected, so that a
/// handler that does not answer is said to be that; one that stops meanwhile is found gone as ever.
pub fn reach(store: &Path, info: &Info) -> Result<UnixStream, Unreachable> {
    let stream = connect(info, None)?;
    if held(store) {
        return Ok(stream);
    }
    Err(unreachable(
        "no process holds that file: it is a copy, or its handler has ended; it can be removed"
            .into(),
    ))
}

/// Why a handler could not take the pointer file.
#[derive(Debug)]
pub enum Take {
    /// Another handler holds it; what its pointer file says (pid, host, …).
    Busy(HashMap<String, String>),
    /// Anything else: a path that is not a regular file, a file system without locks.
    Other(String),
}

fn busy(path: &Path) -> Take {
    Take::Busy(
        read(path)
            .ok()
            .flatten()
            .and_then(|r| r.0)
            .unwrap_or_default(),
    )
}

/// The locked pointer file of a running handler (§21.2.3).
pub struct Held {
    file: File,
    path: PathBuf,
}

/// Take over the pointer file of `store` (§21.2.3): busy when another handler holds its lock;
/// a stale one is removed, never written into, with the socket its handler left ([`remove_left`]),
/// and a new one created exclusively without following a link, mode 0600 until it is published.
pub fn take(store: &Path) -> Result<Held, Take> {
    let path = path_of(store);
    let other = |e: io::Error| Take::Other(format!("{}: {e}", path.display()));
    // For writing where that is allowed, though nothing is written into it: NFS locks no other
    // descriptor exclusively (flock(2)).
    let writing = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path);
    let old = match writing.or_else(|_| open_pointer(&path)) {
        Ok(file) => Some(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Take::Other(format!(
                "{} is not a regular file ({e}); remove it",
                path.display()
            )));
        }
    };
    if let Some(old) = &old {
        if !old.metadata().map_err(other)?.is_file() {
            return Err(Take::Other(format!(
                "{} is not a regular file; remove it",
                path.display()
            )));
        }
        if !take_flock(old).map_err(other)? {
            return Err(busy(&path));
        }
        if names(&path, old) {
            remove_left(old);
            std::fs::remove_file(&path).map_err(other)?;
        }
    }
    // Closed before the new one is made: an SMB mount keeps the name of a removed file while it is
    // open. Who comes between the two is told apart by the exclusive create.
    drop(old);
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(busy(&path)),
        Err(e) => return Err(other(e)),
    };
    match take_flock(&file) {
        Ok(true) if names(&path, &file) => Ok(Held { file, path }),
        Ok(_) => Err(busy(&path)),
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(other(e))
        }
    }
}

/// Remove the socket that the handler of the stale pointer file `old` left (a handler that is
/// killed removes nothing), and the directory made for it, if then empty. Only when the pointer
/// file is this user's (a handler's own always is; one that anyone who can write the store's
/// directory may have put there names nothing of ours), and then only a socket of this user's, on
/// this host, named `s` in a directory named `tsvz-…` (both tools make their sockets so), that
/// refuses a connection (nobody listens on it): whatever else a pointer file names stays, a
/// handler's that still serves too (a copy of its store's directory holds its pointer).
fn remove_left(old: &File) {
    // SAFETY: geteuid only reads the process's user id.
    let me = unsafe { libc::geteuid() };
    if let Ok(meta) = old.metadata() {
        remove_left_of(old, meta.uid(), me);
    }
}

/// [`remove_left`] for a pointer file owned by `owner`, run by the user `me`: split off so that a
/// test can give the owner (a second user cannot be had in one).
fn remove_left_of(old: &File, owner: u32, me: u32) {
    if owner != me {
        return;
    }
    let mut data = Vec::new();
    if Read::by_ref(&mut &*old)
        .take(SIZE_LIMIT + 1)
        .read_to_end(&mut data)
        .is_err()
    {
        return;
    }
    let Some(fields) = parse(&data) else {
        return;
    };
    let (Some(address), Some(host)) = (fields.get("address"), fields.get("host")) else {
        return;
    };
    let Some(socket) = address.strip_prefix("unix:").map(Path::new) else {
        return;
    };
    let Some(dir) = socket.parent() else {
        return;
    };
    use std::os::unix::ffi::OsStrExt;
    let ours = *host == hostname()
        && socket.file_name() == Some("s".as_ref())
        && dir
            .file_name()
            .is_some_and(|name| name.as_bytes().starts_with(b"tsvz-"))
        && std::fs::symlink_metadata(socket)
            .is_ok_and(|m| m.file_type().is_socket() && m.uid() == me);
    let refused = || {
        connect_within(socket, Duration::ZERO)
            .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
    };
    if ours && refused() {
        let _ = std::fs::remove_file(socket);
        let _ = std::fs::remove_dir(dir);
    }
}

impl Held {
    /// Write the pointer for a handler at `address` (`unix:PATH`): readable by all, writable
    /// by its owner only (§21.2.3), and synced; where it is.
    pub fn publish(&mut self, address: &str) -> io::Result<Place> {
        let text = format!(
            "{MAGIC}\naddress\t{}\nhost\t{}\npid\t{}\n",
            field(address, false),
            field(&hostname(), false),
            std::process::id()
        );
        self.file
            .set_permissions(std::fs::Permissions::from_mode(0o644))?;
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.file.write_all(text.as_bytes())?;
        crate::write::sync(&self.file, File::sync_all)?;
        let meta = self.file.metadata()?;
        Ok(Place {
            path: self.path.clone(),
            file: (meta.dev(), meta.ino()),
        })
    }

    /// Let go of it, as the drop does.
    pub fn release(self) {}
}

impl Drop for Held {
    /// Remove the pointer file if its path still names this handler's file; closing the file unlocks it.
    fn drop(&mut self) {
        if names(&self.path, &self.file) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;

    /// A socket at `path` listening with a backlog of 1 and never accepting: a stuck handler.
    /// (Not 0: macOS reads a backlog of 0 as the system maximum.)
    fn listen_without_room(path: &Path) -> std::os::fd::OwnedFd {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let std = UnixListener::bind(path).unwrap();
        // SAFETY: listen only changes the backlog of the socket that `std` owns.
        assert_eq!(unsafe { libc::listen(std.as_raw_fd(), 1) }, 0);
        // SAFETY: into_raw_fd hands over the descriptor, which the OwnedFd now owns.
        unsafe { OwnedFd::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(std)) }
    }

    #[test]
    fn a_handler_that_does_not_accept_is_given_up_on_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let _listener = listen_without_room(&path);
        for _ in 0..8 {
            // Fill the queue (Linux takes the backlog + 1, macOS up to 3/2 of it): a filler keeps
            // its connection queued, or blocks (Linux) or is refused (macOS), and is left behind.
            let path = path.clone();
            std::thread::spawn(move || {
                let _queued = UnixStream::connect(path);
                loop {
                    std::thread::park();
                }
            });
        }
        std::thread::sleep(Duration::from_millis(200));
        let info = Info {
            address: format!("unix:{}", path.display()),
            host: hostname(),
            pid: String::new(),
            // SAFETY: geteuid only reads the process's user id.
            owner: unsafe { libc::geteuid() },
        };
        let (done, outcome) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let _ = done.send(connect(&info, None).map(|_| ()).map_err(|e| e.message));
        });
        let result = outcome
            .recv_timeout(Duration::from_secs(3))
            .expect("connect hung on a handler that does not accept");
        assert!(result.is_err(), "nobody accepted: {result:?}");
        assert!(started.elapsed() >= Duration::from_millis(400) || cfg!(target_os = "macos"));
    }

    fn root() -> bool {
        // SAFETY: geteuid only reads the process's user id.
        unsafe { libc::geteuid() == 0 }
    }

    fn store(dir: &Path) -> PathBuf {
        let p = dir.join("s.tsvz");
        fs::write(&p, "k\tv\n").unwrap();
        p
    }

    fn plant(store: &Path, text: &str, mode: u32) {
        let p = path_of(store);
        fs::write(&p, text).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn text(address: &str, host: &str) -> String {
        format!("tsvz-handler\t1\naddress\t{address}\nhost\t{host}\npid\t1\n")
    }

    #[test]
    fn the_pointer_is_the_store_path_as_given_plus_serve() {
        assert_eq!(
            path_of(Path::new("d/s.tsvz.gz")),
            Path::new("d/s.tsvz.gz.serve")
        );
        assert!(!hostname().is_empty());
    }

    #[test]
    fn one_handler_holds_the_pointer_and_a_clean_release_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let mut held = take(&s).unwrap();
        held.publish("unix:/nowhere/s").unwrap();
        let meta = fs::metadata(path_of(&s)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o644);
        match take(&s) {
            Err(Take::Busy(fields)) => {
                assert_eq!(fields.get("pid"), Some(&std::process::id().to_string()))
            }
            other => panic!("second take: {:?}", other.err()),
        }
        let content = fs::read_to_string(path_of(&s)).unwrap();
        assert_eq!(
            content,
            format!(
                "tsvz-handler\t1\naddress\tunix:/nowhere/s\nhost\t{}\npid\t{}\n",
                field(&hostname(), false),
                std::process::id()
            )
        );
        held.release();
        assert!(!path_of(&s).exists());
        take(&s).unwrap().release();
    }

    #[test]
    fn a_stale_pointer_is_replaced_never_written_into() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        plant(&s, &text("unix:/gone", &hostname()), 0o600);
        let before = fs::metadata(path_of(&s)).unwrap().ino();
        // A hard link sees whether the old file was written into.
        let link = dir.path().join("old.serve");
        fs::hard_link(path_of(&s), &link).unwrap();
        let mut held = take(&s).unwrap();
        held.publish("unix:/new").unwrap();
        assert_ne!(fs::metadata(path_of(&s)).unwrap().ino(), before);
        assert_eq!(
            fs::read_to_string(&link).unwrap(),
            text("unix:/gone", &hostname())
        );
        held.release();
    }

    #[test]
    fn a_stale_pointer_s_dead_socket_goes_with_it_and_nothing_else_it_names() {
        // A handler that is killed leaves its socket and the directory it made for it: the next
        // one to take over its pointer file removes them (0.2.3 left them), and nothing else a
        // pointer file can name: a socket someone listens on, another file, another layout, a
        // socket named for another host.
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        // A socket nobody listens on any more, in a directory of its own.
        let left = |name: &str| {
            let d = dir.path().join(name);
            fs::create_dir(&d).unwrap();
            drop(UnixListener::bind(d.join("s")).unwrap());
            d
        };
        let host = hostname();
        let taken = |address: String, host: &str| {
            plant(&s, &text(&address, host), 0o600);
            take(&s).unwrap().release();
        };
        let dead = left("tsvz-a1B2c3");
        taken(format!("unix:{}", dead.join("s").display()), &host);
        assert!(
            !dead.exists(),
            "the dead handler's socket and directory are gone"
        );
        // Someone listens: it stays.
        let live = dir.path().join("tsvz-live01");
        fs::create_dir(&live).unwrap();
        let _listener = UnixListener::bind(live.join("s")).unwrap();
        taken(format!("unix:{}", live.join("s").display()), &host);
        assert!(live.join("s").exists(), "a socket someone listens on stays");
        // Not a socket.
        let file = dir.path().join("tsvz-file01");
        fs::create_dir(&file).unwrap();
        fs::write(file.join("s"), "keep").unwrap();
        taken(format!("unix:{}", file.join("s").display()), &host);
        assert_eq!(fs::read_to_string(file.join("s")).unwrap(), "keep");
        // Another layout: the directory, or the socket's name.
        let other = left("mine");
        taken(format!("unix:{}", other.join("s").display()), &host);
        assert!(other.join("s").exists());
        let named = dir.path().join("tsvz-name01");
        fs::create_dir(&named).unwrap();
        drop(UnixListener::bind(named.join("sock")).unwrap());
        taken(format!("unix:{}", named.join("sock").display()), &host);
        assert!(named.join("sock").exists());
        // Named for another host: not this host's socket.
        let far = left("tsvz-far001");
        taken(format!("unix:{}", far.join("s").display()), "elsewhere");
        assert!(far.join("s").exists());
    }

    #[test]
    fn a_dead_socket_named_by_a_pointer_file_of_another_user_stays() {
        // The pointer file is one that anyone who can write the store's directory may plant (a
        // sticky /tmp, a group directory), naming a dead socket of the victim's: acting on it
        // would unlink by a path that can be swapped meanwhile. Only the user's own pointer files
        // are acted on. A second user cannot be had in a test, so the owner is given.
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let left = dir.path().join("tsvz-a1B2c3");
        fs::create_dir(&left).unwrap();
        drop(UnixListener::bind(left.join("s")).unwrap());
        plant(
            &s,
            &text(&format!("unix:{}", left.join("s").display()), &hostname()),
            0o600,
        );
        let old = open_pointer(&path_of(&s)).unwrap();
        // SAFETY: geteuid only reads the process's user id.
        let me = unsafe { libc::geteuid() };
        remove_left_of(&old, me ^ 1, me);
        assert!(left.join("s").exists(), "another user's pointer file");
        remove_left_of(&old, me, me);
        assert!(!left.exists(), "this user's own: socket and directory go");
    }

    #[test]
    fn a_pointer_path_that_is_a_link_or_a_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "do not touch\n").unwrap();
        std::os::unix::fs::symlink(&victim, path_of(&s)).unwrap();
        match take(&s) {
            Err(Take::Other(why)) => assert!(why.contains("not a regular file"), "{why}"),
            other => panic!("symlink: {:?}", other.err()),
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "do not touch\n");
        assert!(lookup(&s).unwrap_err().contains("not a regular file"));
        fs::remove_file(path_of(&s)).unwrap();
        fs::create_dir(path_of(&s)).unwrap();
        assert!(matches!(take(&s), Err(Take::Other(_))));
    }

    #[test]
    fn clients_trust_only_a_safe_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let host = hostname();
        assert_eq!(lookup(&s), Ok(None), "no pointer file");
        plant(&s, &text("unix:/x/s", &host), 0o644);
        let info = lookup(&s).unwrap().unwrap();
        assert_eq!(
            (info.address.as_str(), info.host.as_str()),
            ("unix:/x/s", host.as_str())
        );
        assert_eq!(info.pid, "1");
        plant(&s, &text("unix:/x/s", &host), 0o620);
        assert!(lookup(&s).unwrap_err().contains("writable by others"));
        plant(
            &s,
            &text("unix:/x/s", &host).replace("handler\t1", "handler\t2"),
            0o600,
        );
        assert_eq!(lookup(&s), Ok(None), "not a pointer file of this protocol");
        plant(
            &s,
            &(text("unix:/x/s", &host) + "x-note\tbad\x07value\n"),
            0o600,
        );
        assert!(lookup(&s).unwrap_err().contains("control character"));
        plant(&s, &text("tcp:127.0.0.1:9", &host), 0o600);
        assert!(lookup(&s).unwrap_err().contains("not a Unix-domain socket"));
        plant(&s, "tsvz-handler\t1\npid\t1\n", 0o600);
        assert_eq!(lookup(&s), Ok(None), "an incomplete pointer is no handler");
        if root() {
            plant(&s, &text("unix:/x/s", &host), 0o600);
            std::os::unix::fs::chown(path_of(&s), Some(65534), Some(65534)).unwrap();
            assert!(lookup(&s).unwrap_err().contains("uid 65534"));
        }
        // A second name for the file: whoever linked it there need not be its owner.
        let _ = fs::remove_file(path_of(&s));
        plant(&s, &text("unix:/x/s", &host), 0o644);
        let other = dir.path().join("elsewhere");
        fs::hard_link(path_of(&s), &other).unwrap();
        assert!(lookup(&s).unwrap_err().contains("hard link"));
        fs::remove_file(&other).unwrap();
        assert!(lookup(&s).unwrap().is_some());
    }

    #[test]
    fn a_pointer_removed_after_it_was_opened_names_no_handler() {
        // A stopping handler removes its pointer file: a client that read it just before finds it
        // with no name left, which is no handler, not a second name (a hard link). `trust` is given
        // the open file's metadata as `read` takes it, after the read.
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        plant(&s, &text("unix:/x/s", &hostname()), 0o644);
        let file = open_pointer(&path_of(&s)).unwrap();
        fs::remove_file(path_of(&s)).unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(meta.nlink(), 0);
        let fields = [("address", "unix:/x/s"), ("host", hostname().as_str())]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(trust(&s, &path_of(&s), fields, &meta), Ok(None));
    }

    /// The handler `text` names: pid 1 at `address`.
    fn handler(address: &str) -> Info {
        Info {
            address: address.into(),
            host: hostname(),
            pid: "1".into(),
            owner: 0,
        }
    }

    /// The pointer file of `store`, locked as a handler holds it.
    fn hold(store: &Path) -> File {
        let file = open_pointer(&path_of(store)).unwrap();
        assert!(try_flock(&file).unwrap());
        file
    }

    #[test]
    fn a_pointer_that_cannot_be_trusted_still_names_its_handler() {
        // Only a pointer file that is gone, or names another handler, or that no handler holds,
        // says the handler stopped.
        let _quiet = crate::lock::quiet(); // the file's lock is taken again once dropped
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let one = handler("unix:/x/s");
        plant(&s, &text("unix:/x/s", &hostname()), 0o644);
        let lock = hold(&s);
        assert!(names_handler(&s, &one));
        assert!(!names_handler(
            &s,
            &Info {
                pid: "2".into(),
                ..one.clone()
            }
        ));
        // The same pid at another address: another handler, with a pid that was reused.
        assert!(!names_handler(&s, &handler("unix:/y/s")));
        drop(lock);
        plant(&s, &text("unix:/x/s", &hostname()), 0o620);
        let lock = hold(&s);
        assert!(lookup(&s).is_err());
        assert!(names_handler(&s, &one), "a pointer not trusted is no sign");
        let soon = Instant::now() + Duration::from_millis(120);
        assert!(
            !wait_gone(&s, &one, soon),
            "it still names it at the deadline"
        );
        drop(lock);
        fs::remove_file(path_of(&s)).unwrap();
        assert!(!names_handler(&s, &one));
        assert!(wait_gone(&s, &one, soon));
    }

    #[test]
    fn a_pointer_no_handler_holds_names_none() {
        // A handler killed before it removed its pointer file holds its lock no longer: the file
        // still names it, but it is gone, at once.
        let _quiet = crate::lock::quiet(); // no child holds the lock dropped below
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let one = handler("unix:/x/s");
        plant(&s, &text("unix:/x/s", &hostname()), 0o644);
        let lock = hold(&s);
        assert!(held(&s) && names_handler(&s, &one));
        drop(lock);
        assert!(!held(&s));
        assert!(!names_handler(&s, &one));
        let started = Instant::now();
        assert!(wait_gone(&s, &one, started + Duration::from_secs(10)));
        assert!(started.elapsed() < Duration::from_secs(1));
        // The look let go of its own lock: a handler can take the file.
        take(&s).unwrap().release();
        // And one that starts during such a look waits for it to end.
        plant(&s, &text("unix:/x/s", &hostname()), 0o644);
        let look = open_pointer(&path_of(&s)).unwrap();
        // SAFETY: flock only operates on the descriptor, which `look` keeps open.
        assert_eq!(unsafe { libc::flock(look.as_raw_fd(), libc::LOCK_SH) }, 0);
        let looking = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(look);
        });
        take(&s).unwrap().release();
        looking.join().unwrap();
        // Not for a handler, which holds the lock alone.
        plant(&s, &text("unix:/x/s", &hostname()), 0o644);
        let _lock = hold(&s);
        let started = Instant::now();
        assert!(matches!(take(&s), Err(Take::Busy(_))));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_pointer_file_is_at_its_place_until_its_folder_is_renamed_or_it_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (data, old) = (dir.path().join("data"), dir.path().join("data.old"));
        fs::create_dir(&data).unwrap();
        let s = store(&data);
        let mut held = take(&s).unwrap();
        let place = held.publish("unix:/x/s").unwrap();
        assert!(place.holds());
        // A look that fails otherwise than by finding nothing says nothing.
        let mode = |m| fs::set_permissions(&data, fs::Permissions::from_mode(m)).unwrap();
        mode(0o600);
        assert!(place.holds());
        mode(0o700);
        fs::rename(&data, &old).unwrap();
        assert!(!place.holds(), "nothing is there");
        fs::write(&data, "").unwrap();
        assert!(!place.holds(), "its folder is a file now");
        fs::remove_file(&data).unwrap();
        fs::create_dir(&data).unwrap();
        fs::copy(path_of(&old.join("s.tsvz")), path_of(&s)).unwrap();
        assert!(!place.holds(), "another file is there");
        fs::remove_dir_all(&data).unwrap();
        fs::rename(&old, &data).unwrap();
        assert!(place.holds(), "back");
        held.release();
    }

    #[test]
    fn a_handler_that_starts_beside_looks_is_not_told_that_the_store_is_served() {
        // The look of a command can come upon the pointer file that a starting handler has just made, and the
        // handler took its shared lock for another handler's, and gave up.
        use std::sync::atomic::{AtomicBool, Ordering};
        let _quiet = crate::lock::quiet(); // no child holds a lock dropped here
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    held(&s);
                }
            });
            let started: Vec<_> = (0..2000)
                .map(|_| take(&s).map(Held::release).is_ok())
                .collect();
            done.store(true, Ordering::Relaxed);
            let refused = started.iter().filter(|ok| !**ok).count();
            assert_eq!(refused, 0);
        });
    }

    #[test]
    fn a_part_0_under_another_name_than_the_stores_does_not_say_whose_store_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().join("s.tsvz");
        fs::write(dir.path().join("s.tsvz.gz"), "").unwrap();
        // (a part that leads nowhere has no owner to ask)
        std::os::unix::fs::symlink("nowhere", dir.path().join("s.tsvz.1")).unwrap();
        assert_eq!(store_owner(&s), None);
        fs::write(&s, "").unwrap();
        assert!(store_owner(&s).is_some(), "under its own name it does");
    }

    #[test]
    fn connections_go_only_to_a_socket_of_the_pointers_owner_on_this_host() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("h.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        // SAFETY: geteuid only reads the process's user id.
        let me = unsafe { libc::geteuid() };
        let info = |address: String, host: String| Info {
            address,
            host,
            pid: "1".into(),
            owner: me,
        };
        let address = format!("unix:{}", sock.display());
        let stream = connect(&info(address.clone(), hostname()), None).unwrap();
        assert_eq!(peer_uid(&stream).unwrap(), me);
        let elsewhere = connect(&info(address.clone(), "other-host.invalid".into()), None);
        assert!(elsewhere.unwrap_err().quiet);
        let file = dir.path().join("plain");
        fs::write(&file, "").unwrap();
        let not_a_socket = connect(&info(format!("unix:{}", file.display()), hostname()), None);
        assert!(not_a_socket.unwrap_err().message.contains("not a socket"));
        if root() {
            listener.set_nonblocking(true).unwrap();
            while listener.accept().is_ok() {}
            std::os::unix::fs::chown(&sock, Some(65534), Some(65534)).unwrap();
            let theirs = connect(&info(address, hostname()), None);
            assert!(theirs.unwrap_err().message.contains("uid 65534"));
            assert!(listener.accept().is_err(), "it must not even connect");
        }
    }
}
