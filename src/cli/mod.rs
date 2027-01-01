//! The command-line tool of §20.

/// Print a diagnostic on stderr (§20.5.2). One that cannot be written is dropped: there is
/// nowhere left to report it, and the exit status still tells.
macro_rules! diag {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub mod args;
mod maint;
pub(crate) mod output;
mod read;
mod route;
mod serve;
mod table;
mod width_table;
mod write;

use std::ffi::OsString;
use std::io::{BufWriter, StdoutLock, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::name::{self, Format};
use crate::{Error, Options, Record, Scope, Store, WarnFn, Warning, lock, ops};
use args::{Args, OutputFormat, Parsed};

pub const USAGE: &str = "\
usage: tsvz [OPTION ...] OPERATION STORE [ARG ...]
       tsvz [OPTION ...] STORE [OPERATION] [ARG ...]

Read and write tsvz-spec-v1 key-value stores (.tsvz .csvz .nsvz .psvz, and .tsv .csv .nsv .psv).

operations:
  read STORE                   print every live row
  get STORE KEY [KEY ...]      print the rows of KEYs (exit 3 if one is missing)
  set STORE KEY [VALUE ...]    write a row; KEY alone deletes it; '-' reads rows from stdin
  append ...                   same as set
  delete STORE KEY [KEY ...]   delete KEYs; '-' reads keys from stdin
  clear STORE                  empty the store, keeping its header and markers
  scrub STORE                  compact the store: a one-part store in place; the older parts of
                               a multi-part store into a new part before the active one (§19.2),
                               or into the last of them when no ordinal is free there
  verify STORE                 check #_checksum_<algo>_# segments (exit 4 on a mismatch, 1 on
                               damaged data)
  parts STORE                  list the parts of the store
  has STORE KEY                exit 0 if KEY is live, 3 if not
  len STORE                    print the number of live keys
  keys STORE                   print the live keys
  pop STORE KEY                print the row of KEY and delete it (exit 3 if missing)
  popitem STORE [first|last]   pop the first or last live key (default: last)
  setdefault STORE KEY VALUE [VALUE ...]
                               print the row of KEY, setting it to the VALUEs if missing
  serve STORE                  run a write handler for STORE in the foreground (§21)
  stop STORE                   stop the handler of STORE

options:
  -h, --help                   show this help
  -V, --version                show the version
  --format table|records       output format (default: table on a terminal, else records)
  -q, --quiet                  print errors only (verify still names the checksum lines that it did not check)
  -v, --verbose                print informational messages
  -d, --delimiter D            delimiter of a .tsv-family file: tab, comma, pipe, null or one character
  --x-direct                   work on the files even when a handler serves the store
  --x-idle-timeout S           serve: stop after S seconds without connections
  --x-group G, --x-mode M      serve: let group G connect / set the socket's octal mode
  --                           every argument after this is positional

exit status: 0 done, 1 failed or refused, 2 usage error, 3 missing key, 4 checksum mismatch
";

/// SIGPIPE ignored while this lives, so that writing to a closed pipe or socket fails instead of
/// ending the process; its default action is restored after. `main` leaves the default for the
/// standard output, which should end the process quietly; every write to a handler's socket runs
/// under this, because std passes `MSG_NOSIGNAL` to a Unix socket's writes only on Linux and only
/// from Rust 1.90 (a write to a closed socket ends a Mac's process with Rust 1.100 too), and the
/// crate builds with 1.85.
struct NoSigpipe;

impl NoSigpipe {
    fn new() -> NoSigpipe {
        // SAFETY: this only changes SIGPIPE's action.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        NoSigpipe
    }

    /// From now until the process ends: for a command that deletes a row and then holds its only
    /// copy, and for one whose write has waited long for a lock, which says so. No row, warning or
    /// message that it writes to a closed pipe may end it.
    fn for_good() {
        std::mem::forget(NoSigpipe::new());
    }
}

impl Drop for NoSigpipe {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
}

/// Run the tool with `argv` (without the program name) and return its exit status (§20.6).
pub fn main(argv: Vec<OsString>) -> i32 {
    // SAFETY: restores the default action for SIGPIPE before any other thread exists, so writing
    // to a closed pipe ends the process quietly, as it does other Unix tools. And ignores SIGXFSZ, so that a
    // write past a file-size limit (`ulimit -f`) fails, and is cut back, where the signal would end the process
    // with half of it made.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
    }
    let mut text = Vec::with_capacity(argv.len());
    for arg in argv {
        match arg.into_string() {
            Ok(s) => text.push(s),
            Err(bad) => {
                diag!(
                    "tsvz: an argument is not valid UTF-8: {}",
                    bad.to_string_lossy()
                );
                return 2;
            }
        }
    }
    match args::parse(&text) {
        Err(message) => {
            diag!("tsvz: {message}\nTry 'tsvz --help'.");
            2
        }
        Ok(Parsed::Help) => print_stdout(USAGE),
        Ok(Parsed::Version) => print_stdout(&format!("tsvz-rs {}\n", env!("CARGO_PKG_VERSION"))),
        Ok(Parsed::Run(args)) => match Ctx::new(args) {
            Ok(mut ctx) => ctx.run(),
            Err(e) => {
                diag!("tsvz: {e}");
                1
            }
        },
    }
}

/// Write `text` to stdout: 0, or 1 when it cannot be written.
fn print_stdout(text: &str) -> i32 {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) => {
            diag!("tsvz: stdout: {e}");
            1
        }
    }
}

/// What every operation needs.
pub(crate) struct Ctx {
    pub args: Args,
    pub store: PathBuf,
    pub format: Format,
    pub table: bool,
    pub warn: WarnFn,
    pub out: BufWriter<StdoutLock<'static>>,
    /// The records of a `set`, `append` or `delete`, once they are read ([`write::given`]).
    pub records: Option<Vec<Record>>,
    /// How long the store's last compressed part was as the wait for a block ended ([`write::ready`]), and until when the rest of a line is waited for; None where nothing is.
    pub rest: Option<(u64, Instant)>,
}

impl Ctx {
    fn new(args: Args) -> Result<Ctx, Error> {
        let store = PathBuf::from(&args.store);
        let mut format = name::format_of(&store).ok_or_else(|| Error::BadPath(store.clone()))?;
        let quiet = args.quiet;
        let warn: WarnFn = Arc::new(move |w: &Warning| {
            if !quiet {
                let said = format!("tsvz: {}: {}", w.part.display(), w.message);
                lock::say(move || diag!("{said}"));
            }
        });
        if let Some(d) = args.delimiter {
            if !format.strict {
                format.delimiter = d;
            } else if d != format.delimiter {
                warn(&Warning {
                    part: store.clone(),
                    offset: None,
                    message: "-d ignored: a strict store's extension decides its delimiter (§5.1)"
                        .into(),
                });
            }
        }
        let (told, part) = (warn.clone(), store.clone());
        let waits = move || {
            NoSigpipe::for_good(); // (else this would end the write that waits, where standard error's reader has gone)
            let seconds = lock::LONG_WAIT.as_secs();
            told(&Warning {
                part: part.clone(),
                offset: None,
                message: format!(
                    "waiting for its lock for {seconds} s now, and still waiting: another program holds it, or on NFS the server's lock service does not answer"
                ),
            });
        };
        let _ = lock::WAITS.set(Box::new(waits));
        // SAFETY: isatty only inspects file descriptor 1.
        let terminal = unsafe { libc::isatty(1) } == 1;
        let table = match args.format {
            Some(OutputFormat::Table) => true,
            Some(OutputFormat::Records) => false,
            None => terminal,
        };
        Ok(Ctx {
            args,
            store,
            format,
            table,
            warn,
            out: BufWriter::with_capacity(1 << 16, std::io::stdout().lock()),
            records: None,
            rest: None,
        })
    }

    pub(crate) fn options(&self, scope: Scope) -> Options {
        Options {
            scope,
            delimiter: self.args.delimiter,
            warnings: Some(self.warn.clone()),
            // Print what can be read and exit 1, as a handler answers (§21.8.5, §20.8.1).
            skip_unreadable: true,
            once: true,
            ..Options::default()
        }
    }

    pub(crate) fn open(&self, scope: Scope) -> Result<Store, Error> {
        Store::open(&self.store, self.options(scope))
    }

    /// An informational message, printed with -v (§20.7.1).
    pub(crate) fn info(&self, message: &str) {
        if self.args.verbose {
            diag!("tsvz: {}: {}", self.store.display(), message);
        }
    }

    fn run(&mut self) -> i32 {
        // (first, what it is given: a slow producer would hold a handler's connection all along, and what a handler that stops meanwhile was never sent would
        // fail with it)
        let result = match write::ready(self) {
            Ok(()) => route::route(self).unwrap_or_else(|| self.on_files()),
            Err(e) => Err(e),
        };
        self.finish(result)
    }

    /// Run the operation on the files (§20.2).
    fn on_files(&mut self) -> Result<i32, Error> {
        let done = match self.args.op.as_str() {
            "read" => read::read(self),
            "get" => read::get(self),
            "has" => read::has(self),
            "len" => read::len(self),
            "keys" => read::keys(self),
            "verify" => read::verify(self),
            "parts" => read::parts(self),
            "set" | "append" => write::set(self),
            "delete" => write::delete(self),
            "pop" => write::pop(self),
            "popitem" => write::popitem(self),
            "setdefault" => write::setdefault(self),
            "clear" => maint::run(self, true),
            "scrub" => maint::run(self, false),
            "serve" => serve::serve(self),
            "stop" => serve::stop(self),
            other => {
                diag!("tsvz: unknown operation {other}");
                Ok(2)
            }
        };
        // Status 1 with no error of its own is a read that missed something ([`ops::status`]): said as a handler
        // says it, an error, since what a read warns of is hidden by `-q`.
        if let (Ok(1), "read" | "get" | "has" | "len" | "keys" | "pop" | "popitem" | "setdefault") =
            (&done, self.args.op.as_str())
        {
            diag!("tsvz: {}: {}", self.store.display(), ops::INCOMPLETE);
        }
        done
    }

    /// Report an error once and flush what was printed: the exit status.
    fn finish(&mut self, result: Result<i32, Error>) -> i32 {
        let code = match result {
            Ok(code) => code,
            Err(e) => {
                diag!("tsvz: {e}"); // reported once; what was printed is flushed when Ctx drops
                return 1;
            }
        };
        if let Err(e) = self.flush() {
            if !matches!(&e, Error::Io { source, .. } if source.kind() == std::io::ErrorKind::BrokenPipe)
            {
                diag!("tsvz: {e}");
            }
            return 1;
        }
        code
    }

    /// Have standard output take what was printed; an error where a file on a network file system refuses it as
    /// it is closed, too.
    pub(crate) fn flush(&mut self) -> Result<(), Error> {
        let flushed = self.out.flush();
        let taken = flushed.and_then(|()| crate::write::taken(&std::io::stdout()));
        taken.map_err(output::stdout_error)
    }
}
