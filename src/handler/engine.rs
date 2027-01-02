//! One store's live state for its handler (§21.7–§21.9).
//!
//! The state follows the files: every write is appended by one writer thread, or while that has
//! nothing to write by a `pop`, `popitem` or `setdefault` itself ([`ops::settle`]), and comes back
//! through `Store::refresh`, like any other writer's (§21.1.2). A request that reads waits until
//! every queued write is written, then refreshes, so it sees every write acknowledged before it
//! and every record committed to the files before it (§21.8.1), and what it answers is what a
//! reader of the files returns (§21.8.5). A `set`, `append` or `delete` looks at none
//! ([`Engine::submit`] says when it must), but a `delete` of a key that ends in whitespace reads
//! first (§20.2.7). Requests are serialized by one mutex; acknowledgements are waited for outside
//! it.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use crate::handler::protocol::{ERROR, Request, Response};
use crate::maint::{self, Outcome};
use crate::name::{self, Format};
use crate::ops::{self, INCOMPLETE, Out, Plan};
use crate::parts::Stamp;
use crate::write::{Appended, Record, Writer};
use crate::{Error, Options, Scope, Store, WarnFn, Warning, escape, parts};

/// The message of a read operation on a store that does not exist (§20.2.2).
pub const NO_STORE: &str = "no such store";

/// A mutex's guard, though a thread panicked holding it.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Entry {
    seq: u64,
    /// The request's records, encoded.
    payload: String,
    /// The member size in force where the entry lands (§16.7): the first entry's is its
    /// batch's.
    member_size: u64,
    durable: bool,
    /// A request waits for its outcome.
    waited: bool,
}

#[derive(Default)]
struct Queue {
    entries: Vec<Entry>,
    submitted: u64,
    written: u64,
    /// The outcome of each waited entry once its batch is written (and fsync'd when durable),
    /// until its request takes it.
    outcomes: HashMap<u64, Result<(), String>>,
    /// The last batch's error, until a batch is written again.
    failing: Option<String>,
    /// The last part's stamp while nothing but this handler's own appends came since the store
    /// last followed it: set by each follow, and moved on by each append that found the part so.
    /// None once an append found that another writer wrote, or failed.
    own: Option<Stamp>,
    /// Each part a batch was appended to without an fsync since, by path and inode, with the
    /// file it was appended through.
    unsynced: Vec<(PathBuf, u64, File)>,
    /// A sync of a part left behind that failed, until a flush reports it.
    sync_error: Option<String>,
    /// The first failure that lost a write acknowledged before it was made: a failed batch of
    /// such writes, or a failed sync of them. Kept for good: every flush (a stop) and the end of
    /// `serve` report it.
    lost: Option<String>,
    /// Syncs of parts left behind under way, which a flush waits for.
    syncing: usize,
    closing: bool,
}

impl Queue {
    /// Note an append of this handler's. The files of other parts that await an fsync are given
    /// back, for [`Batcher::sync_left`]: they get no more of our appends, so that open files do not
    /// pile up until stop.
    fn landed(&mut self, appended: Appended) -> Vec<(PathBuf, u64, File)> {
        let ours = self.own == Some(appended.before);
        self.own = ours.then_some(appended.after);
        self.failing = None;
        let (part, ino) = (appended.part, appended.after.ino);
        let listed = |(p, i, _): &(PathBuf, u64, File)| *p == part && *i == ino;
        let (this, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unsynced)
            .into_iter()
            .partition(listed);
        if !appended.synced {
            // (a durable append's fdatasync covers the file)
            self.unsynced = this;
            if self.unsynced.is_empty() {
                self.unsynced.push((part, ino, appended.file));
            }
        }
        // Counted until they are synced, so that a flush (stop) waits for them.
        self.syncing += usize::from(!others.is_empty());
        others
    }
}

/// The store's writer thread (§18.3): each turn appends everything queued as one batch. A `pop`,
/// `popitem` or `setdefault` appends itself, once nothing is queued ([`Engine::change`]).
struct Batcher {
    store: PathBuf,
    queue: Mutex<Queue>,
    changed: Condvar,
    /// Warnings of the writer (a torn tail cut, …).
    log: Option<WarnFn>,
    /// Failed batches and fsyncs.
    errors: Option<WarnFn>,
}

impl Batcher {
    /// Queue `payload` (records encoded for the store, each ending in `\n`), to land where
    /// `member_size` is in force; its sequence number. A `waited` entry's outcome is kept for
    /// [`Batcher::wait`].
    fn submit(&self, payload: String, member_size: u64, durable: bool, waited: bool) -> u64 {
        let mut q = lock(&self.queue);
        q.submitted += 1;
        let seq = q.submitted;
        q.entries.push(Entry {
            seq,
            payload,
            member_size,
            durable,
            waited,
        });
        self.changed.notify_all();
        seq
    }

    /// Wait for the outcome of the waited entry `seq`: written (and fsync'd when durable), or
    /// its batch's error.
    fn wait(&self, seq: u64) -> Result<(), String> {
        let mut q = lock(&self.queue);
        loop {
            if let Some(outcome) = q.outcomes.remove(&seq) {
                return outcome;
            }
            q = self.changed.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Sync the files [`Queue::landed`] gave back, without holding the queue, so that no request
    /// waits for it. A failure is kept for the next flush to answer.
    fn sync_left(&self, left: Vec<(PathBuf, u64, File)>) {
        if left.is_empty() {
            return;
        }
        let synced = sync(&left);
        drop(left);
        let mut q = lock(&self.queue);
        q.syncing -= 1;
        if let Err(e) = synced {
            let message = format!("fsync failed: {e}");
            q.lost.get_or_insert_with(|| message.clone());
            q.sync_error.get_or_insert(message.clone());
            if let Some(errors) = &self.errors {
                errors(&Warning {
                    part: self.store.clone(),
                    offset: None,
                    message,
                });
            }
        }
        self.changed.notify_all();
    }

    /// Wait until everything queued so far is written (§21.8.1).
    fn barrier(&self) {
        let mut q = lock(&self.queue);
        while q.written < q.submitted {
            q = self.changed.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wait until everything queued is written, then fsync what was not (§21.9.3); an error when a
    /// write acknowledged before it was made has been lost, now or before ([`Queue::lost`]).
    fn flush(&self) -> Result<(), String> {
        self.barrier();
        let mut q = lock(&self.queue);
        while q.syncing > 0 {
            q = self.changed.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        let synced = match q.sync_error.take() {
            Some(e) => Err(e),
            None => sync(&q.unsynced).map_err(|e| format!("fsync failed: {e}")),
        };
        if let Err(e) = &synced {
            q.lost.get_or_insert_with(|| e.clone());
        } else {
            q.unsynced.clear();
        }
        match &q.lost {
            Some(lost) => Err(lost.clone()),
            None => Ok(()),
        }
    }

    /// The first failure that lost an acknowledged write ([`Queue::lost`]).
    fn lost(&self) -> Option<String> {
        lock(&self.queue).lost.clone()
    }

    /// The parts awaiting an fsync.
    #[cfg(test)]
    fn unsynced(&self) -> Vec<PathBuf> {
        lock(&self.queue)
            .unsynced
            .iter()
            .map(|(part, _, _)| part.clone())
            .collect()
    }

    fn failing(&self) -> Option<String> {
        lock(&self.queue).failing.clone()
    }

    fn run(&self) {
        // What the batches learn of the store's directory, kept from one to the next.
        let mut dirs = crate::parts::DirTrust::default();
        loop {
            let batch = {
                let mut q = lock(&self.queue);
                while q.entries.is_empty() && !q.closing {
                    q = self.changed.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                if q.entries.is_empty() {
                    break;
                }
                std::mem::take(&mut q.entries)
            };
            let durable = batch.iter().any(|e| e.durable);
            let last = batch[batch.len() - 1].seq;
            // The whole batch at the member size in force where it starts, one size for a batch
            // as TSVZ.py writes it (§16.7 is a SHOULD); a size it sets applies from the next
            // batch (TSVZ.py's, once it has read its marker back: the layout alone differs).
            let member_size = batch[0].member_size;
            let payload: String = batch.iter().map(|e| e.payload.as_str()).collect();
            let result = Writer::open(&self.store).and_then(|w| {
                let mut w = w.fsync(durable).warnings(self.log.clone()).dirs(dirs);
                let appended = w.append_at(payload.as_bytes(), member_size);
                dirs = w.dirs_known();
                appended
            });
            let mut q = lock(&self.queue);
            q.written = last;
            let mut left = Vec::new();
            let outcome = result.as_ref().map(|_| ()).map_err(|e| e.to_string());
            for e in batch.iter().filter(|e| e.waited) {
                q.outcomes.insert(e.seq, outcome.clone());
            }
            match result {
                Ok(appended) => left = q.landed(appended),
                Err(e) => {
                    q.own = None;
                    let message = e.to_string();
                    if let Some(errors) = &self.errors {
                        errors(&Warning {
                            part: self.store.clone(),
                            offset: None,
                            message: format!("a batch of {} writes failed: {message}", batch.len()),
                        });
                    }
                    // A write answered before it was made is lost with its batch; one that waited
                    // for its outcome was answered with this error.
                    if batch.iter().any(|e| !e.waited) {
                        q.lost.get_or_insert_with(|| {
                            format!("writes answered before they were made were lost, in a batch that failed: {message}")
                        });
                    }
                    q.failing = Some(message);
                }
            }
            self.changed.notify_all();
            drop(q);
            self.sync_left(left);
        }
        let unsynced = std::mem::take(&mut lock(&self.queue).unsynced);
        if let Err(e) = sync(&unsynced) {
            let message = format!("fsync failed: {e}");
            if let Some(errors) = &self.errors {
                errors(&Warning {
                    part: self.store.clone(),
                    offset: None,
                    message: message.clone(),
                });
            }
            lock(&self.queue).lost.get_or_insert(message);
        }
    }
}

/// Fsync each of `files`; the first error, once every one was tried.
fn sync(files: &[(PathBuf, u64, File)]) -> Result<(), Error> {
    let mut first = Ok(());
    for (part, _, file) in files {
        if let Err(e) = crate::write::sync(file, File::sync_data) {
            if first.is_ok() {
                first = Err(Error::io(part, e));
            }
        }
    }
    first
}

struct State {
    store: Option<Store>,
    /// Warnings raised while handling the current request: its `#!` lines.
    said: Arc<Mutex<Vec<String>>>,
    /// The sequence number of the last `#_write_ack_#` queued that the store has not followed yet:
    /// until it has, later writes are made durable, whatever it says (its batch may fail).
    queued_ack: Option<u64>,
    /// The last `#_member_size_#` value queued that the store has not followed yet: it governs later
    /// writes until then.
    queued_member_size: Option<u64>,
}

/// Output lines of a response (§21.6.1): rows and keys as `read --format records` prints them
/// in the TSVZ variant, fields with a leading `#` written `<#>`.
#[derive(Default)]
struct Lines(Vec<String>);

impl Out for Lines {
    fn row<'a>(&mut self, key: &str, cells: impl Iterator<Item = &'a str>) -> Result<(), Error> {
        let mut line = String::new();
        ops::record_line(&mut line, key, cells, b'\t', true);
        line.pop();
        self.0.push(line);
        Ok(())
    }

    fn fields(&mut self, fields: &[&str]) -> Result<(), Error> {
        let mut line = String::new();
        ops::fields_line(&mut line, fields, true);
        line.pop();
        self.0.push(line);
        Ok(())
    }

    fn count(&mut self, n: usize) -> Result<(), Error> {
        self.0.push(n.to_string());
        Ok(())
    }
}

/// The record a request's KEY and VALUEs write: a marker line when the key is written as a
/// marker key (§21.4.3), a tombstone when there are no values.
fn record(raw: &str, key: &str, values: &[String]) -> Record {
    if escape::is_marker_key(raw) {
        Record::Marker {
            key: raw.to_string(),
            values: values.to_vec(),
        }
    } else if values.is_empty() {
        Record::Tombstone {
            key: key.to_string(),
        }
    } else {
        Record::Data {
            key: key.to_string(),
            values: values.to_vec(),
        }
    }
}

/// A write queued by a request: wait for it as §21.9 says before answering.
struct Queued {
    seq: u64,
    /// The request waits for its outcome ([`Batcher::wait`]).
    waited: bool,
}

/// One store's handler state: the store as its files give it, and its writer thread.
pub struct Engine {
    path: PathBuf,
    format: Format,
    state: Mutex<State>,
    batcher: Arc<Batcher>,
    thread: Mutex<Option<JoinHandle<()>>>,
    log: Option<WarnFn>,
}

impl Engine {
    /// Serve the strict store at `path`, creating it when it is missing (§21.13.1). `log` gets
    /// every warning, `errors` every failed batch and fsync and every row a `pop` took that was
    /// not put back (the server's), for `serve`'s standard error.
    pub fn open(path: &Path, log: Option<WarnFn>, errors: Option<WarnFn>) -> Result<Engine, Error> {
        let format = name::format_of(path).ok_or_else(|| Error::BadPath(path.to_path_buf()))?;
        if !format.strict {
            return Err(Error::Refused(format!(
                "{}: serve takes a strict store (.tsvz .csvz .nsvz .psvz)",
                path.display()
            )));
        }
        if parts::list(path)?.is_empty() {
            Writer::open(path)?.append(&[])?;
        }
        let said = Arc::new(Mutex::new(Vec::new()));
        let store = Store::open(path, Engine::options(&said, &log))?;
        let batcher = Arc::new(Batcher {
            store: path.to_path_buf(),
            queue: Mutex::new(Queue {
                own: store.last_look(),
                ..Queue::default()
            }),
            changed: Condvar::new(),
            log: log.clone(),
            errors,
        });
        let runner = batcher.clone();
        // (It takes no signal: `serve` blocks them only once the store is read, for the threads it starts then.)
        let writer = std::thread::Builder::new().name("tsvz-writer".into());
        let thread = maint::uninterrupted(|_| writer.spawn(move || runner.run()))
            .map_err(|e| Error::io(path, e))?;
        Ok(Engine {
            path: path.to_path_buf(),
            format,
            state: Mutex::new(State {
                store: Some(store),
                said,
                queued_ack: None,
                queued_member_size: None,
            }),
            batcher,
            thread: Mutex::new(Some(thread)),
            log,
        })
    }

    /// How the engine reads: the whole store, past unreadable parts, warnings into `said`.
    fn options(said: &Arc<Mutex<Vec<String>>>, log: &Option<WarnFn>) -> Options {
        let (said, log) = (said.clone(), log.clone());
        Options {
            scope: Scope::All,
            verify: false,
            delimiter: None,
            warnings: Some(Arc::new(move |w: &Warning| {
                lock(&said).push(format!("{}: {}", w.part.display(), w.message));
                if let Some(log) = &log {
                    log(w);
                }
            })),
            skip_unreadable: true,
            ..Options::default()
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Report `message` as an error of this store, which `serve`'s `-q` does not hide.
    pub(crate) fn error(&self, message: String) {
        if let Some(errors) = &self.batcher.errors {
            errors(&Warning {
                part: self.path.clone(),
                offset: None,
                message,
            });
        }
    }

    /// Run `f` on the state under the mutex; also return the warnings raised meanwhile.
    fn locked<R>(
        &self,
        f: impl FnOnce(&mut State) -> Result<R, Error>,
    ) -> (Result<R, Error>, Vec<String>) {
        let mut st = lock(&self.state);
        let result = f(&mut st);
        let said = std::mem::take(&mut *lock(&st.said));
        (result, said)
    }

    /// Catch up with the files (§21.8.1): once every queued write is written, follow them. What was
    /// queued is in the state then, or has failed.
    fn fresh(&self, st: &mut State) -> Result<(), Error> {
        self.batcher.barrier();
        let followed = match st.store.take() {
            Some(mut store) => {
                store.follow.own = lock(&self.batcher.queue).own;
                let refreshed = store.refresh();
                if !matches!(refreshed, Err(Error::Missing(_))) {
                    st.store = Some(store);
                }
                refreshed.map(|_| ())
            }
            None => Store::open(&self.path, Engine::options(&st.said, &self.log))
                .map(|store| st.store = Some(store)),
        };
        match followed {
            Ok(()) | Err(Error::Missing(_)) => {}
            Err(e) => return Err(e),
        }
        self.seen(st);
        Ok(())
    }

    /// Note that the state is the files' as they are now, everything queued in it.
    fn seen(&self, st: &mut State) {
        let look = st.store.as_ref().and_then(Store::last_look);
        lock(&self.batcher.queue).own = look;
        (st.queued_ack, st.queued_member_size) = (None, None);
    }

    /// Encode `records` for the store and queue them; None when there is nothing to write.
    /// It looks at no file: `#_write_ack_#` and `#_member_size_#` are as the last request that read
    /// the files found them, then as they are queued. The entry is made durable when the state says
    /// `#_write_ack_# disk`, when the request sets `#_write_ack_#` itself, and while a
    /// `#_write_ack_#` this handler queued is not yet followed, whatever that says: a `memory`
    /// whose batch fails leaves the files saying `disk` (§21.9), and a `disk` applies to the
    /// request's own writes after it. The request waits for a durable write, and for any when
    /// `written`.
    fn submit(
        &self,
        st: &mut State,
        records: &[Record],
        sync: bool,
        written: bool,
    ) -> Result<Option<Queued>, Error> {
        if records.is_empty() {
            return Ok(None);
        }
        // Another program's `#_write_ack_#` applies once a request that reads has come upon it: to
        // look for one here would cost each `set` a stat of every part and, each time that program
        // wrote, a compare of all that was read of the last. The files are followed only past a
        // marker of ours that is written or has failed, as they say which, and where no state is at
        // hand: the store was missing, or could not be read again after a `scrub`.
        let landed = |seq| seq <= lock(&self.batcher.queue).written;
        if st.store.is_none() || st.queued_ack.is_some_and(landed) {
            let _ = self.fresh(st);
        }
        let markers = st.store.as_ref().map(Store::markers);
        let ack_queued = st.queued_ack.is_some();
        let ack = markers.map(|m| m.write_ack);
        let member_size = st
            .queued_member_size
            .or(markers.map(|m| m.member_size))
            .unwrap_or(crate::replay::DEFAULT_MEMBER_SIZE);
        let payload = crate::write::encode(records, self.format)?;
        let own_ack = records
            .iter()
            .filter_map(crate::write::marker_effect)
            .any(|(key, _)| key == "#_write_ack_#");
        let durable = sync || ack_queued || own_ack || ack == Some("disk");
        let waited = durable || written;
        let seq = self.batcher.submit(payload, member_size, durable, waited);
        for (key, m) in records.iter().filter_map(crate::write::marker_effect) {
            match key.as_str() {
                "#_write_ack_#" => st.queued_ack = Some(seq),
                "#_member_size_#" => st.queued_member_size = Some(m.member_size),
                _ => {}
            }
        }
        Ok(Some(Queued { seq, waited }))
    }

    /// Answer one request (§21.7). Every failure is a status: the handler keeps serving
    /// (§21.10.3).
    pub fn handle(&self, req: &Request, bulk: Option<&[String]>) -> Response {
        self.warned(self.dispatch(req, bulk))
    }

    /// The answer to a request that cannot be parsed (`message`, from [`protocol::parse`]):
    /// status 2 (§21.10.1).
    ///
    /// [`protocol::parse`]: crate::handler::protocol::parse
    pub(crate) fn refuse(&self, message: &str) -> Response {
        self.warned(Response::failed(2, message))
    }

    /// `response`, with a warning while writes are failing that writes acknowledged before they
    /// were written may be lost: every answer carries it but `stop`'s, which fails when one was
    /// ([`Engine::flush`]; TSVZ.py's carries it too, and answers `#0`).
    fn warned(&self, mut response: Response) -> Response {
        if let Some(why) = self.batcher.failing() {
            response.diagnostics.push(format!(
                "{}: writes are failing ({why}); writes acknowledged before they were written may be lost",
                self.path.display()
            ));
        }
        response
    }

    fn dispatch(&self, req: &Request, bulk: Option<&[String]>) -> Response {
        match req.op.as_str() {
            "read" | "get" | "has" | "len" | "keys" => self.read(req),
            "set" | "append" | "delete" => self.write(req, bulk),
            "pop" | "popitem" | "setdefault" => self.change(req, false),
            "clear" | "scrub" => self.maintain(req.op == "clear"),
            "verify" => self.verify(),
            "parts" => self.parts(),
            other => Response::failed(1, format!("{other} is not answered here")),
        }
    }

    /// Build a response from a result and the warnings raised for it. A store without a part has words
    /// of its own, by which a client tells it from any other failure (§21.10.4). No message begins with
    /// the store's path: the client knows it, and says it (the command line before each message).
    fn answer(&self, result: Result<Response, Error>, said: Vec<String>) -> Response {
        let mut response = result.unwrap_or_else(|e| match e {
            Error::Missing(_) => Response::failed(1, NO_STORE),
            e => {
                let (message, store) = (e.to_string(), format!("{}: ", self.path.display()));
                Response::failed(1, message.strip_prefix(&store).unwrap_or(&message))
            }
        });
        response.diagnostics = said;
        response
    }

    fn read(&self, req: &Request) -> Response {
        let (result, said) = self.locked(|st| {
            self.fresh(st)?;
            let Some(store) = &st.store else {
                return Ok(Response::failed(1, NO_STORE));
            };
            let mut out = Lines::default();
            let status = match req.op.as_str() {
                "read" => ops::read(store, &mut out)?,
                "get" => ops::get(store, &req.args, &mut out)?,
                "has" => ops::has(store, &req.args[0]),
                "len" => ops::len(store, &mut out)?,
                _ => ops::keys(store, &mut out)?,
            };
            let message = if store.incomplete() { INCOMPLETE } else { "" };
            Ok(Response {
                status,
                lines: out.0,
                diagnostics: Vec::new(),
                message: message.into(),
            })
        });
        self.answer(result, said)
    }

    fn write(&self, req: &Request, bulk: Option<&[String]>) -> Response {
        let delete = req.op == "delete";
        let records: Vec<Record> = if req.bulk() {
            // (an empty line first: a byte-order mark that begins the input is a file's, and is left out;
            // one that begins the first key here is the key's own)
            let mut input = String::from("\n");
            for line in bulk.unwrap_or_default() {
                input.push_str(line);
                input.push('\n');
            }
            let tsvz = Format {
                delimiter: b'\t',
                strict: true,
            };
            ops::parse_records(input.as_bytes(), tsvz, delete, Path::new("request"), None)
        } else if delete {
            req.raw
                .iter()
                .zip(&req.args)
                .map(|(raw, key)| record(raw, key, &[]))
                .collect()
        } else {
            vec![record(&req.raw[0], &req.args[0], &req.args[1..])]
        };
        let (result, said) = self.locked(|st| {
            let d = self.format.delimiter;
            if delete && ops::delete_needs_store(&records, d) {
                // Naming a key a reader would strip needs the store as it is now (§20.2.7),
                // read under the lock so that the delete is atomic (§21.8.2).
                self.fresh(st)?;
                let records = match &st.store {
                    Some(store) if store.incomplete() => {
                        return Err(Error::Refused(format!("{INCOMPLETE}; nothing was written")));
                    }
                    Some(store) => {
                        let strip = store.markers().strip;
                        ops::delete_records(&records, d, strip, |k| store.get(k).is_some())
                    }
                    None => ops::delete_records(&records, d, true, |_| false),
                };
                return self.submit(st, &records, req.sync, req.written);
            }
            self.submit(st, &records, req.sync, req.written)
        });
        let result = result.and_then(|queued| match queued {
            Some(q) if q.waited => self.batcher.wait(q.seq).map_err(Error::Refused),
            _ => Ok(()),
        });
        self.answer(result.map(|()| Response::status(0)), said)
    }

    /// `pop`, `popitem` and `setdefault`, made by this thread as one step for the programs that work
    /// on the files too ([`ops::settle`]); with `put_back`, the `setdefault` of a put-back. The state
    /// at hand says whether there is something to write, so that the files are compared once, under
    /// the lock; where there is nothing, or much has come since, they are followed first.
    fn change(&self, req: &Request, put_back: bool) -> Response {
        let plan = |store: &Store| match req.op.as_str() {
            "setdefault" => ops::setdefault(store, &req.args[0], &req.args[1..]),
            "pop" => ops::pop(store, &req.args[0]),
            _ => ops::popitem(store, req.args.first().map(String::as_str) == Some("first")),
        };
        let (result, said) = self.locked(|st| {
            // Nothing is queued from here on: a write is queued under the state's mutex.
            self.batcher.barrier();
            let ready = |s: &Store| !s.far_behind() && !plan(s).records().is_empty();
            if !st.store.as_ref().is_some_and(ready) {
                self.fresh(st)?;
            }
            if st.store.is_none() && req.op == "setdefault" {
                Writer::open(&self.path)?.append(&[])?; // made as a command makes it
                self.fresh(st)?;
            }
            let Some(store) = &mut st.store else {
                return Ok((Response::failed(1, NO_STORE), Vec::new()));
            };
            store.follow.own = lock(&self.batcher.queue).own;
            let writer = Writer::open(&self.path)?.warnings(self.log.clone());
            let mut writer = writer.dirs(store.dirs);
            // A put-back is answered, and said to be back, only once it is synced: else a failed
            // sync would leave the row in no file and in no log.
            let sync = req.sync || put_back;
            let settled = ops::settle(store, &mut writer, sync, &plan);
            let (done, appended) = settled.inspect_err(|e| {
                if !put_back {
                    self.error(format!("a {} failed: {e}", req.op)); // as a batch that fails is said
                }
            })?;
            self.seen(st);
            let left = match appended {
                Some(appended) => {
                    if let Some(e) = &appended.unsynced {
                        // The row is answered all the same, and the stop says so too (§21.9.2, §21.13.1).
                        let message = format!("fsync failed: {e}");
                        let said = format!("{ERROR}{}: {message}", self.path.display());
                        lock(&st.said).push(said);
                        self.error(message.clone());
                        lock(&self.batcher.queue).lost.get_or_insert(message);
                    }
                    lock(&self.batcher.queue).landed(appended)
                }
                None => Vec::new(),
            };
            let response = match done {
                Plan::Exit(1) => Response::failed(1, INCOMPLETE),
                Plan::Exit(code) => Response::status(code),
                Plan::Show { key, cells }
                | Plan::Take { key, cells, .. }
                | Plan::Put { key, cells, .. } => Response {
                    lines: vec![ops::response_row(&key, &cells)],
                    ..Response::status(0)
                },
            };
            Ok((response, left))
        });
        let result = result.map(|(response, left)| {
            self.batcher.sync_left(left);
            response
        });
        self.answer(result, said)
    }

    fn maintain(&self, clear: bool) -> Response {
        let (result, said) = self.locked(|st| {
            self.batcher.barrier();
            st.store = None; // (read again after it: its room is the scrub's meanwhile)
            let options = Engine::options(&st.said, &self.log);
            let outcome = if clear {
                maint::clear(&self.path, &options)
            } else {
                maint::scrub(&self.path, &options)
            };
            self.fresh(st)?;
            Ok(match outcome? {
                Outcome::Written | Outcome::Unchanged => Response::status(0),
                Outcome::Partial { backup } => {
                    let kept = backup
                        .map(|b| format!("; its original bytes are in {}", b.display()))
                        .unwrap_or_default();
                    Response::failed(
                        1,
                        format!("the read stopped at damaged data; rewrote what was read{kept}"),
                    )
                }
            })
        });
        self.answer(result, said)
    }

    fn verify(&self) -> Response {
        let (result, said) = self.locked(|st| {
            self.batcher.barrier();
            let options = Engine::options(&st.said, &self.log);
            let mut out = Lines::default();
            let (status, message, _) = ops::verify(&self.path, &options, &mut out)?;
            Ok(Response {
                status,
                lines: out.0,
                diagnostics: Vec::new(),
                message: message.into(),
            })
        });
        self.answer(result, said)
    }

    fn parts(&self) -> Response {
        let (result, said) = self.locked(|_| {
            self.batcher.barrier();
            let mut out = Lines::default();
            let status = ops::parts(&self.path, &mut out)?;
            Ok(Response {
                lines: out.0,
                ..Response::status(status)
            })
        });
        self.answer(result, said)
    }

    /// Put back the row a `pop` or `popitem` took, whose answer could not be written: `req` is the
    /// `setdefault` of it, which keeps a row written for its key since. Made as that request is,
    /// under the engine's mutex, once every write queued before it is written, so that it reads them
    /// and the next put-back reads it, and synced before it is answered.
    pub(crate) fn put_back(&self, req: &Request) -> Response {
        self.change(req, true)
    }

    /// Make every acknowledged write durable (`stop`, §21.9.3), once the request the engine is on is
    /// done (a scrub too): an error when one was lost, now or before (a failed batch of writes
    /// answered before they were made, a failed sync).
    pub fn flush(&self) -> Result<(), Error> {
        let _done = lock(&self.state);
        self.batcher.flush().map_err(Error::Refused)
    }

    /// The first failure that lost a write acknowledged before it was made, a failed sync at
    /// close included: what `serve` reports as it ends.
    pub fn lost(&self) -> Option<String> {
        self.batcher.lost()
    }

    /// Write and fsync everything queued, and end the writer thread. No request may come any more: a stop closes
    /// the engine once every connection's thread has ended.
    pub fn close(&self) {
        lock(&self.batcher.queue).closing = true;
        self.batcher.changed.notify_all();
        let thread = lock(&self.thread).take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::time::Instant;

    use crate::handler::protocol::parse;

    fn engine(dir: &Path, name: &str) -> Engine {
        Engine::open(&dir.join(name), None, None).unwrap()
    }

    fn ask(e: &Engine, line: &str) -> Response {
        e.handle(&parse(line).unwrap(), None)
    }

    fn bulk(e: &Engine, line: &str, records: &[&str]) -> Response {
        let lines: Vec<String> = records.iter().map(|r| r.to_string()).collect();
        e.handle(&parse(line).unwrap(), Some(&lines))
    }

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn append(p: &Path, data: &[u8]) {
        fs::OpenOptions::new()
            .append(true)
            .open(p)
            .unwrap()
            .write_all(data)
            .unwrap();
    }

    #[test]
    fn a_part_rewritten_in_place_then_grown_past_its_old_size_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\nb\t2\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "len").lines, ["2"]);
        // Another tool rewrites the part in place (§19.8), then appends past its old size: the
        // same inode, and larger, but not an append.
        fs::write(&p, "c\t3\n").unwrap();
        append(&p, b"d\t4\ne\t5\n");
        assert_eq!(ask(&e, "keys").lines, ["c", "d", "e"]);
    }

    #[test]
    fn a_rewrite_between_two_of_its_own_writes_is_seen_by_the_next_read() {
        // No `set` looks at the files: each batch notes whether it found the part as the one before
        // left it ([`Queue::landed`]), and once one did not, the next read compares, however many
        // batches came after.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\nb\t2\n").unwrap();
        let _late = parts::RunAhead::by(5); // (a look right after a write is made again anyway)
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "--x-written\tset\tx\t1").status, 0);
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\t1\nb\t2\nx\t1\n");
        fs::write(&p, "a\t22\nb\t2\nx\t1\n").unwrap();
        assert_eq!(ask(&e, "--x-written\tset\ty\t1").status, 0);
        assert_eq!(ask(&e, "--x-written\tset\tz\t1").status, 0);
        assert_eq!(ask(&e, "get\ta").lines, ["a\t22"]);
        assert_eq!(ask(&e, "keys").lines, ["a", "b", "x", "y", "z"]);
    }

    #[test]
    fn what_was_read_is_compared_once_after_another_program_s_write_and_never_after_its_own() {
        use crate::store::COMPARED;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\nb\t2\nc\t3\nd\t4\n").unwrap();
        // Written long enough ago: a look at a file just written is made again (`Follow::racy`).
        let late = parts::RunAhead::by(5);
        let e = engine(dir.path(), "s.tsvz");
        let compared = |lines: &[&str]| {
            let before = COMPARED.with(|n| n.get());
            for line in lines {
                assert_eq!(ask(&e, line).status, 0, "{line}");
            }
            COMPARED.with(|n| n.get()) - before
        };
        let own = [
            "set\tk\t1",
            "get\tk",
            "pop\td",
            "get\tk",
            "setdefault\tn\t1",
            "popitem",
            "set\tk\t2",
            "pop\tk",
            "len",
        ];
        assert_eq!(compared(&own), 0);
        append(&p, b"x\t1\n");
        assert_eq!(compared(&["get\tx"]), 1);
        assert_eq!(compared(&own[..2]), 0);
        // A pop that has something to write looks once, under the lock.
        append(&p, b"y\t1\n");
        assert_eq!(compared(&["popitem"]), 1);
        assert_eq!(compared(&["get\ta", "len"]), 0);
        assert_eq!(ask(&e, "keys").lines, ["a", "b", "c", "x", "k"]);
        // Nor does a `set`, or the read after many, some of them asked while the one before was being
        // written. Another program's write among them is compared once, by the next request that
        // reads (on a big store each compare would cost more than all the sets).
        let sets = ["set\tk\t1"; 3000];
        assert_eq!(compared(&sets), 0);
        assert_eq!(compared(&["get\tk"]), 0); // (`append` takes no lock: the last batch is written)
        append(&p, b"w\t1\n");
        assert_eq!(compared(&sets), 0);
        assert_eq!(compared(&["get\tw", "get\tk"]), 1);
        // Where that write is only just made, the next look compares too, and no other: its own
        // writes, each as young, ask for none.
        drop(late);
        e.batcher.barrier();
        append(&p, b"z\t1\n");
        assert_eq!(compared(&["get\tz"]), 1);
        let more: usize = (0..20).map(|_| compared(&own[..2])).sum();
        assert!(more <= 1, "{more}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn on_nfs_a_pop_reads_a_store_that_is_not_compared_once_and_under_the_lock() {
        // A compressed one was read before the lock, by the client's pages, which nothing under it goes by, and then again under it.
        use crate::store::LOADED;
        for names in [&["s.tsvz.gz"][..], &["s.tsvz", "s.tsvz.1"]] {
            let dir = tempfile::tempdir().unwrap();
            let member = |text: &str| match names.len() {
                1 => crate::codec::encode_member(crate::Codec::Gzip, text.as_bytes()).unwrap(),
                _ => text.into(),
            };
            for (i, name) in names.iter().enumerate() {
                let text = format!("a{i}\t1\nb{i}\t2\n");
                fs::write(dir.path().join(name), member(&text)).unwrap();
            }
            let last = names.len() - 1;
            parts::ON_NFS.with(|on| on.set(true));
            let e = engine(dir.path(), names[0]);
            let pop = |row: &str| {
                let before = LOADED.get();
                assert_eq!(ask(&e, "popitem").lines, [row], "{names:?}");
                LOADED.get() - before
            };
            assert_eq!(pop(&format!("b{last}\t2")), 1, "{names:?}");
            // (its own deletion is all that is new: a compressed store is never followed, of several parts the last one is)
            assert_eq!(pop(&format!("a{last}\t1")), 1 - last, "{names:?}");
            // (another host's row)
            append(&dir.path().join(names[last]), &member("c\t3\n"));
            assert_eq!(pop("c\t3"), 1, "{names:?}");
            // (nor is any part read for what is not there, behind rows of its own)
            assert_eq!(ask(&e, "--x-written\tset\tn\t1").status, 0);
            let before = LOADED.get();
            assert_eq!(ask(&e, "pop\tnobody").status, 3);
            assert_eq!(LOADED.get() - before, 2 * (1 - last), "{names:?}");
            parts::ON_NFS.with(|on| on.set(false));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn on_nfs_an_answer_that_there_is_nothing_to_do_compares_nothing_behind_rows_of_its_own() {
        // The case of one plain part: where its own write had the last look taken by the client's pages, such an answer brought the whole store from the server.
        use crate::store::COMPARED;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        // Written long enough ago: a look at a file just written is made again (`Follow::racy`).
        let _late = parts::RunAhead::by(5);
        parts::ON_NFS.with(|on| on.set(true));
        let e = engine(dir.path(), "s.tsvz");
        let compared = |line: &str, status| {
            let before = COMPARED.with(|n| n.get());
            assert_eq!(ask(&e, line).status, status, "{line}");
            COMPARED.with(|n| n.get()) - before
        };
        // (the first one asks the server for what was read before any lock)
        assert_eq!(compared("pop\tnobody", 3), 1);
        for line in ["--x-written\tset\tn\t1", "--x-written\tdelete\ta"] {
            assert_eq!(compared(line, 0), 0);
            assert_eq!(compared("pop\tnobody", 3), 0, "{line}");
            assert_eq!(compared("setdefault\tn\t2", 0), 0, "{line}");
        }
        // (another program's row is compared as it is followed, and once more past the client's pages)
        append(&p, b"c\t3\n");
        assert_eq!(compared("setdefault\tc\t0", 0), 2);
        assert_eq!(compared("pop\tnobody", 3), 0);
        // (a `scrub` has the store read again, by the client's pages)
        assert_eq!(compared("scrub", 0), 0);
        assert_eq!(compared("pop\tnobody", 3), 1);
        parts::ON_NFS.with(|on| on.set(false));
    }

    #[test]
    fn a_pop_syncs_the_part_that_earlier_writes_went_to() {
        // Its deletion goes to a part another program began: the writes acknowledged before it are
        // in the part before, which gets no more, and must be on disk when a stop has answered.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "--x-written\tset\tb\t2").status, 0);
        assert_eq!(e.batcher.unsynced(), std::slice::from_ref(&p));
        let next = dir.path().join("s.tsvz.1");
        fs::write(&next, "c\t3\n").unwrap();
        assert_eq!(ask(&e, "pop\ta").lines, ["a\t1"]);
        assert_eq!(fs::read_to_string(&next).unwrap(), "c\t3\na\n");
        assert_eq!(e.batcher.unsynced(), std::slice::from_ref(&next));
        assert_eq!(lock(&e.batcher.queue).syncing, 0);
        // A store that asks for it as the pop finds it: synced, and no longer listed.
        append(&next, b"#_write_ack_#\tdisk\n");
        assert_eq!(ask(&e, "pop\tb").lines, ["b\t2"]);
        assert!(e.batcher.unsynced().is_empty());
    }

    #[test]
    fn a_missing_store_is_created_and_a_removed_one_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.csvz");
        let e = engine(dir.path(), "s.csvz");
        assert_eq!(fs::read(&p).unwrap(), b"");
        assert_eq!(ask(&e, "len").lines, ["0"]);
        fs::remove_file(&p).unwrap();
        // Every request that needs the store says so in the same words, by which a client tells a
        // missing store from one that could not be read (§21.10.4).
        for line in [
            "read", "get\tk", "has\tk", "keys", "len", "pop\tk", "popitem", "verify", "parts",
            "scrub",
        ] {
            let r = ask(&e, line);
            assert_eq!(
                (r.status, r.message.as_str()),
                (1, "no such store"),
                "{line}"
            );
        }
        assert_eq!(ask(&e, "--x-written\tset\tk\tv,w").status, 0);
        // The protocol is TAB-delimited whatever the store's variant (§21.4.2).
        assert_eq!(ask(&e, "read").lines, ["k\tv,w"]);
        assert_eq!(fs::read_to_string(&p).unwrap(), "k,v<sep>w\n");
        assert!(Engine::open(&dir.path().join("s.tsv"), None, None).is_err());
    }

    #[test]
    fn reads_see_acknowledged_writes_and_other_writers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\tx\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "set\tb\ty").status, 0);
        assert_eq!(ask(&e, "get\tb").lines, ["b\ty"]);
        append(&p, b"c\tz\n");
        fs::write(dir.path().join("s.tsvz.1"), "d\tw\n").unwrap();
        assert_eq!(ask(&e, "keys").lines, ["a", "b", "c", "d"]);
        // The handler appends to the last part (§17.7, §21.8.4).
        assert_eq!(ask(&e, "--x-written\tdelete\ta").status, 0);
        let last = fs::read_to_string(dir.path().join("s.tsvz.1")).unwrap();
        assert_eq!(last, "d\tw\na\n");
        let r = ask(&e, "get\ta\tzz");
        assert_eq!((r.status, r.lines.len()), (3, 2), "{r:?}");
        assert_eq!((ask(&e, "has\tb").status, ask(&e, "has\ta").status), (0, 3));
    }

    #[test]
    fn marker_keys_and_data_keys_are_told_apart_by_how_they_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path(), "s.tsvz");
        ask(&e, "set\t#_defaults_#\td1\td2");
        ask(&e, "set\t<#>_defaults_#\tq");
        let r = ask(&e, "get\tm");
        assert_eq!((r.status, r.lines), (3, lines(&["m\td1\td2"])));
        assert_eq!(
            ask(&e, "get\t<#>_defaults_#").lines,
            ["<#>_defaults_#\tq\td2"]
        );
        let r = ask(&e, "read");
        assert_eq!(r.lines, ["<#>_defaults_#\tq\td2"]);
    }

    #[test]
    fn bulk_requests_are_one_batch() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let e = engine(dir.path(), "s.tsvz");
        let r = bulk(
            &e,
            "--x-written\tset\t-",
            &["a\t1", "#comment", "#_defaults_#\td", "b\t", "c\t3", "c"],
        );
        assert_eq!(r.status, 0, "{r:?}");
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "a\t1\n#_defaults_#\td\nb\t\nc\t3\nc\n"
        );
        assert_eq!(ask(&e, "read").lines, ["a\t1", "b\t"]);
        assert_eq!(bulk(&e, "delete\t-", &["a\tignored", "zz"]).status, 0);
        assert_eq!(ask(&e, "keys").lines, ["b"]);
        assert_eq!(bulk(&e, "set\t-", &[]).status, 0);
    }

    #[test]
    fn pop_popitem_and_setdefault_answer_rows() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\t2\nb\t3\nc\t4\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let r = ask(&e, "pop\tb");
        assert_eq!((r.status, r.lines), (0, lines(&["b\t3\t"])));
        assert!(
            fs::read_to_string(&p).unwrap().ends_with("\nb\n"),
            "written before the answer"
        );
        assert_eq!(ask(&e, "pop\tb").status, 3);
        assert_eq!(ask(&e, "popitem\tfirst").lines, ["a\t1\t2"]);
        assert_eq!(ask(&e, "popitem").lines, ["c\t4\t"]);
        assert_eq!(ask(&e, "popitem").status, 3);
        let r = ask(&e, "setdefault\tn\tv");
        assert_eq!((r.status, r.lines), (0, lines(&["n\tv\t"])));
        assert_eq!(ask(&e, "setdefault\tn\tw").lines, ["n\tv\t"]);
    }

    #[test]
    fn concurrent_pops_of_one_key_have_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("s.tsvz"), "k\tv\n").unwrap();
        let e = Arc::new(engine(dir.path(), "s.tsvz"));
        let wins: usize = (0..8)
            .map(|_| {
                let e = e.clone();
                std::thread::spawn(move || ask(&e, "pop\tk").status == 0)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap() as usize)
            .sum();
        assert_eq!(wins, 1);
    }

    #[test]
    fn a_disk_acknowledged_or_synced_write_is_in_the_file_when_answered() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "--sync\tset\ta\t1").status, 0);
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\t1\n");
        assert_eq!(ask(&e, "--sync\tset\t#_write_ack_#\tdisk").status, 0);
        assert_eq!(ask(&e, "len").lines, ["1"], "the marker is read");
        assert_eq!(ask(&e, "set\tb\t2").status, 0);
        assert!(fs::read_to_string(&p).unwrap().ends_with("b\t2\n"));
    }

    #[test]
    fn write_ack_and_member_size_follow_other_writers_and_markers_not_yet_written() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let submit = |records: &[Record]| {
            let mut st = lock(&e.state);
            // Not `written`: a write is waited for exactly when it is durable.
            e.submit(&mut st, records, false, false).unwrap().unwrap()
        };
        let data = || {
            [Record::Data {
                key: "k".into(),
                values: vec!["v".into()],
            }]
        };
        let marker = |key: &str, value: &str| {
            [Record::Marker {
                key: key.into(),
                values: vec![value.into()],
            }]
        };
        // Another writer asks for acknowledgements on disk: a `set` looks at no file, so this
        // applies once a request that reads has come upon it.
        append(&p, b"#_write_ack_#\tdisk\n");
        assert!(!submit(&data()).waited, "a set looks at no file");
        assert_eq!(ask(&e, "has\ta").status, 0);
        assert!(submit(&data()).waited, "a marker another writer appended");
        // Markers queued but not yet written (the writer waits for the lock) govern what follows.
        e.batcher.barrier(); // written, so that the writer next takes the entry below alone
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        submit(&marker("#_WRITE_ACK_#", "Memory"));
        while !lock(&e.batcher.queue).entries.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(1)); // the writer takes it
        }
        submit(&marker("#_member_size_#", "7"));
        assert!(
            submit(&data()).waited,
            "#_write_ack_# memory, queued: its batch may yet fail"
        );
        let last_size = || lock(&e.batcher.queue).entries.last().unwrap().member_size;
        assert_eq!(last_size(), 7);
        submit(&marker("#_member_size_#", "zero")); // invalid: ignored, as a reader ignores it
        submit(&data());
        assert_eq!(last_size(), 7);
        drop(held);
        e.batcher.barrier();
        assert!(!submit(&data()).waited, "written: the files say memory");
        assert_eq!(ask(&e, "get\tk").lines, ["k\tv"]);
    }

    #[test]
    fn a_queued_write_ack_memory_relaxes_nothing_until_the_files_show_it() {
        // The store says disk, and a client sets #_write_ack_# memory whose batch fails (a full
        // disk): a write sent meanwhile is not acknowledged before it is written and synced, as
        // if the marker had been written.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let content = "#_write_ack_#\tdisk\na\t1\n";
        fs::write(&p, content).unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let submit = |records: &[Record]| {
            let mut st = lock(&e.state);
            // Not `written`: a write is waited for exactly when it is durable.
            e.submit(&mut st, records, false, false).unwrap().unwrap()
        };
        let data = |k: &str| {
            [Record::Data {
                key: k.into(),
                values: vec!["v".into()],
            }]
        };
        let memory = [Record::Marker {
            key: "#_write_ack_#".into(),
            values: vec!["memory".into()],
        }];
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        let marker = submit(&memory);
        assert!(marker.waited, "the store says disk");
        // The writer waits for the lock on this part, which it has opened: the part can go.
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while crate::lock::waiters_on(&p) == 0 {
            assert!(
                Instant::now() < deadline,
                "the writer never waited for the lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let row = submit(&data("b"));
        assert!(row.waited, "the marker is not written yet");
        // The marker's batch fails, and so does the row's: a directory where the part was.
        fs::remove_file(&p).unwrap();
        fs::create_dir(&p).unwrap();
        drop(held);
        assert!(e.batcher.wait(marker.seq).is_err());
        assert!(
            e.batcher.wait(row.seq).is_err(),
            "the row's client is told, not answered before it was written"
        );
        fs::remove_dir(&p).unwrap();
        fs::write(&p, content).unwrap();
        assert!(submit(&data("c")).waited, "the files still say disk");
        e.batcher.barrier();
        assert!(submit(&memory).waited);
        e.batcher.barrier();
        assert!(!submit(&data("d")).waited, "written and followed: memory");
    }

    #[test]
    fn a_queued_write_ack_disk_applies_at_once_and_a_memory_after_it_relaxes_nothing() {
        // A client sets #_write_ack_# disk and goes on writing before the marker is written: its
        // writes are made durable at once. A `memory` queued after it relaxes nothing either: the
        // `disk` may be written and the `memory` fail.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let submit = |records: &[Record]| {
            let mut st = lock(&e.state);
            // Not `written`: a write is waited for exactly when it is durable.
            e.submit(&mut st, records, false, false).unwrap().unwrap()
        };
        let data = [Record::Data {
            key: "k".into(),
            values: vec!["v".into()],
        }];
        let ack = |value: &str| {
            [Record::Marker {
                key: "#_write_ack_#".into(),
                values: vec![value.into()],
            }]
        };
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        assert!(
            submit(&ack("disk")).waited,
            "a request that sets it is durable itself"
        );
        while !lock(&e.batcher.queue).entries.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(1)); // the writer takes it
        }
        assert!(submit(&data).waited, "#_write_ack_# disk, queued");
        submit(&ack("memory"));
        assert!(submit(&data).waited, "a disk, then a memory, both queued");
        drop(held);
        e.batcher.barrier();
        assert!(!submit(&data).waited, "written and followed: memory");
    }

    #[test]
    fn a_request_that_sets_write_ack_is_durable_itself() {
        // `set -` of `#_write_ack_#<TAB>disk` and `k<TAB>v`, in a store that says memory: the files
        // say `disk` once it is written, so the request's own write is synced before it is answered
        // (0.2.1 answered at once). One that sets `memory` too, as any `#_write_ack_#` queued is.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let submit = |records: &[Record]| {
            let mut st = lock(&e.state);
            // Not `written`: a write is waited for exactly when it is durable.
            e.submit(&mut st, records, false, false).unwrap().unwrap()
        };
        let data = || Record::Data {
            key: "k".into(),
            values: vec!["v".into()],
        };
        let ack = |value: &str| Record::Marker {
            key: "#_write_ack_#".into(),
            values: vec![value.into()],
        };
        assert!(!submit(&[data()]).waited, "the store says memory");
        e.batcher.barrier();
        assert!(!e.batcher.unsynced().is_empty());
        assert!(submit(&[ack("memory"), data()]).waited, "its own memory");
        e.batcher.barrier();
        assert!(!submit(&[data()]).waited, "written and followed: memory");
        e.batcher.barrier();
        assert!(submit(&[ack("disk"), data()]).waited, "its own disk");
        e.batcher.barrier();
        assert!(e.batcher.unsynced().is_empty(), "synced with its batch");
    }

    #[test]
    fn a_batch_is_written_at_the_member_size_in_force_where_it_starts() {
        use crate::codec::{Item, encode_members, items};
        use crate::name::Codec;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let head = encode_members(Codec::Gzip, b"#_member_size_#\t1048576\n", 1 << 20).unwrap();
        fs::write(&p, &head).unwrap();
        let e = engine(dir.path(), "s.tsvz.gz");
        let submit = |records: &[Record]| {
            let mut st = lock(&e.state);
            e.submit(&mut st, records, false, false).unwrap();
        };
        let row = |k: String| Record::Data {
            key: k,
            values: vec!["v".into()],
        };
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        submit(&[row("blocker".into())]); // the writer takes it, then waits for the lock
        while !lock(&e.batcher.queue).entries.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // One batch: 200 rows, a marker that sets 64 bytes, and a row of 43 bytes, all at the
        // 1 MiB in force where it starts.
        submit(
            &(0..200)
                .map(|i| row(format!("k{i:03}")))
                .collect::<Vec<_>>(),
        );
        submit(&[
            Record::Marker {
                key: "#_member_size_#".into(),
                values: vec!["64".into()],
            },
            row("x".repeat(40)),
        ]);
        drop(held);
        assert_eq!(ask(&e, "len").lines, ["202"]);
        // The next batch takes the size the last one set: a member per 43-byte row.
        submit(&[row("y".repeat(40)), row("z".repeat(40))]);
        assert_eq!(ask(&e, "len").lines, ["204"]);
        let data = fs::read(&p).unwrap();
        let members: Vec<usize> = items(Codec::Gzip, &data[head.len()..])
            .unwrap()
            .iter()
            .map(|item| match item {
                Item::Data(out) => String::from_utf8_lossy(out).lines().count(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(members, [1, 202, 1, 1]);
    }

    #[test]
    fn a_marker_another_writer_appends_between_two_of_ours_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let data = |k: &str| {
            [Record::Data {
                key: k.into(),
                values: vec!["v".into()],
            }]
        };
        let submit = |records: &[Record]| {
            let mut st = lock(&e.state);
            // Not `written`: a write is waited for exactly when it is durable.
            e.submit(&mut st, records, false, false).unwrap().unwrap()
        };
        assert!(!submit(&data("x")).waited);
        e.batcher.barrier();
        assert!(!submit(&data("y")).waited);
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap(); // y waits for the lock
        assert!(!submit(&data("z")).waited);
        (&file).write_all(b"#_write_ack_#\tdisk\n").unwrap(); // before y is written
        drop(held);
        e.batcher.barrier();
        assert_eq!(ask(&e, "len").status, 0); // (a `set` looks at no file, a read comes upon it)
        assert!(
            submit(&data("w")).waited,
            "written after y, but before it on file"
        );
        e.batcher.barrier();
        // After our last append: the part is no longer as we left it.
        (&file).write_all(b"#_write_ack_#\tmemory\n").unwrap();
        assert!(submit(&data("v")).waited, "no request has read it");
        assert_eq!(ask(&e, "keys").lines, ["a", "x", "y", "z", "w", "v"]);
        assert!(!submit(&data("v")).waited, "appended after w");
        e.batcher.barrier();
        // A new part: the directory changes.
        let one = dir.path().join("s.tsvz.1");
        fs::write(&one, "#_write_ack_#\tdisk\n").unwrap();
        assert!(!submit(&data("t")).waited);
        e.batcher.barrier();
        assert_eq!(ask(&e, "len").status, 0);
        assert!(submit(&data("u")).waited, "a part another writer added");
        e.batcher.barrier();
        assert_eq!(
            fs::read_to_string(&one).unwrap(),
            "#_write_ack_#\tdisk\nt\tv\nu\tv\n"
        );
    }

    #[test]
    fn a_marker_another_writer_appends_to_an_earlier_part_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let submit = |k: &str| {
            let mut st = lock(&e.state);
            let data = [Record::Data {
                key: k.into(),
                values: vec!["v".into()],
            }];
            // Not `written`: a write is waited for exactly when it is durable.
            e.submit(&mut st, &data, false, false).unwrap().unwrap()
        };
        for k in ["x", "y", "z"] {
            assert!(!submit(k).waited);
            e.batcher.barrier();
        }
        // An independent writer appends to its own part, which is no longer the last (§17.7): no
        // batch goes there, the next request that reads comes upon it.
        append(&p, b"#_write_ack_#\tdisk\n");
        assert_eq!(ask(&e, "has\tx").status, 0);
        assert!(submit("w").waited, "the store now acknowledges on disk");
    }

    #[test]
    fn its_own_markers_govern_until_it_follows_the_files_past_them() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let submit = |records: &[Record]| {
            let mut st = lock(&e.state);
            // Not `written`: a write is waited for exactly when it is durable.
            e.submit(&mut st, records, false, false).unwrap().unwrap()
        };
        let data = [Record::Data {
            key: "k".into(),
            values: vec!["v".into()],
        }];
        assert!(!submit(&data).waited);
        submit(&[Record::Marker {
            key: "#_write_ack_#".into(),
            values: vec!["disk".into()],
        }]);
        e.batcher.barrier(); // written, but the store has not followed the files since
        assert!(submit(&data).waited);
    }

    #[test]
    fn a_set_reads_the_store_where_no_state_is_at_hand() {
        // The store was missing when it was last read, and has come back as it was (a backup put
        // back): it asked for acknowledgements on disk all along.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let content = "#_write_ack_#\tdisk\na\t1\n";
        fs::write(&p, content).unwrap();
        let e = engine(dir.path(), "s.tsvz");
        fs::remove_file(&p).unwrap();
        assert_eq!(ask(&e, "len").message, NO_STORE);
        fs::write(&p, content).unwrap();
        let row = [Record::from_args("b", &["2".into()])];
        let queued = e.submit(&mut lock(&e.state), &row, false, false);
        assert!(queued.unwrap().unwrap().waited, "the store says disk");
        assert_eq!(ask(&e, "keys").lines, ["a", "b"]);
    }

    #[test]
    fn a_failed_write_is_never_acknowledged_however_many_fail_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        fs::remove_file(&p).unwrap();
        fs::create_dir(&p).unwrap(); // every append fails, even as root
        let submit = |k: String, written: bool| {
            let mut st = lock(&e.state);
            let data = [Record::Data {
                key: k,
                values: vec!["v".into()],
            }];
            e.submit(&mut st, &data, false, written).unwrap().unwrap()
        };
        let first = submit("k0".into(), true);
        e.batcher.barrier();
        for i in 1..=100 {
            submit(format!("k{i}"), i % 2 == 0); // a batch of its own, failing too
            e.batcher.barrier();
        }
        assert!(e.batcher.wait(first.seq).is_err(), "its batch failed");
        let q = lock(&e.batcher.queue);
        assert_eq!(q.outcomes.len(), 50, "kept only for the requests that wait");
    }

    #[test]
    fn every_part_written_since_the_last_sync_is_synced() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "--x-written\tset\tk1\tv").status, 0);
        assert_eq!(e.batcher.unsynced(), std::slice::from_ref(&p));
        // Another writer starts a new part: the next batch goes there, and the part left behind
        // is synced then (a_part_left_behind_is_synced_and_let_go_when_writes_move_on).
        let one = dir.path().join("s.tsvz.1");
        fs::write(&one, "b\t2\n").unwrap();
        assert_eq!(ask(&e, "--x-written\tset\tk2\tv").status, 0);
        assert_eq!(ask(&e, "--x-written\tset\tk3\tv").status, 0);
        assert_eq!(e.batcher.unsynced(), std::slice::from_ref(&one));
        // The part is renamed away (#_rotate_# rename): its data is synced all the same.
        fs::rename(&one, dir.path().join("s.tsvz.1.rotated")).unwrap();
        e.flush().unwrap();
        assert!(e.batcher.unsynced().is_empty());
    }

    #[test]
    fn a_part_left_behind_is_synced_and_let_go_when_writes_move_on() {
        // One open file per part ever written, until stop, would grow without bound and keep
        // deleted parts' space: a part is synced and closed once the next batch goes elsewhere.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        for i in 1..=50 {
            fs::write(dir.path().join(format!("s.tsvz.{i:x}")), "").unwrap(); // another writer's part
            assert_eq!(ask(&e, &format!("--x-written\tset\tk{i}\tv")).status, 0);
            assert_eq!(
                e.batcher.unsynced(),
                [dir.path().join(format!("s.tsvz.{i:x}"))],
                "round {i}"
            );
        }
        assert_eq!(ask(&e, "len").lines, ["51"]);
    }

    #[test]
    fn failed_writes_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "len").lines, ["1"]);
        // A directory where the part was: every append fails, even as root.
        fs::remove_file(&p).unwrap();
        fs::create_dir(&p).unwrap();
        let r = ask(&e, "--x-written\tset\tb\t2");
        assert_eq!(r.status, 1, "{r:?}");
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.contains("writes are failing")),
            "{r:?}"
        );
        assert_eq!(
            ask(&e, "set\tc\t3").status,
            0,
            "acknowledged before it is written"
        );
        let r = ask(&e, "pop\ta");
        assert_eq!((r.status, r.lines.len()), (1, 0), "{r:?}");
        fs::remove_dir(&p).unwrap();
        fs::write(&p, "a\t1\n").unwrap();
        assert_eq!(ask(&e, "--x-written\tset\td\t4").status, 0);
        let r = ask(&e, "len");
        assert!(r.diagnostics.is_empty(), "writes work again: {r:?}");
    }

    #[test]
    fn a_flush_after_an_acknowledged_write_was_lost_fails_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        // A directory where the part was: every append fails, even as root.
        fs::remove_file(&p).unwrap();
        fs::create_dir(&p).unwrap();
        // A write that waits for its outcome is answered with the failure: nothing answered is
        // lost, and a stop's flush succeeds.
        assert_eq!(ask(&e, "--x-written\tset\tb\t2").status, 1);
        assert!(e.flush().is_ok() && e.lost().is_none());
        // One answered before it is made is lost with its batch: every flush says so from then on,
        // also once writes work again (0.2.1's stop answered #0).
        assert_eq!(ask(&e, "set\tc\t3").status, 0);
        let lost = e.flush().unwrap_err().to_string();
        assert!(lost.contains("were lost"), "{lost}");
        fs::remove_dir(&p).unwrap();
        fs::write(&p, "a\t1\n").unwrap();
        assert_eq!(ask(&e, "--x-written\tset\td\t4").status, 0);
        assert!(e.flush().is_err(), "kept for good");
        assert_eq!(e.lost(), Some(lost));
    }

    #[test]
    fn an_incomplete_read_answers_1_with_what_was_read_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        std::os::unix::fs::symlink("s.tsvz.1", dir.path().join("s.tsvz.1")).unwrap();
        let last = dir.path().join("s.tsvz.2");
        fs::write(&last, "b\t2\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let r = ask(&e, "read");
        assert_eq!((r.status, r.lines.clone()), (1, lines(&["a\t1", "b\t2"])));
        assert!(
            r.diagnostics.iter().any(|d| d.contains("s.tsvz.1")),
            "{r:?}"
        );
        assert_eq!(ask(&e, "len").status, 1);
        for change in ["pop\tb", "popitem", "setdefault\tn\tv", "clear"] {
            let r = ask(&e, change);
            assert_eq!((r.status, r.lines.len()), (1, 0), "{change}: {r:?}");
        }
        assert_eq!(fs::read_to_string(&last).unwrap(), "b\t2\n");
        let stopped = dir.path().join("t.tsvz");
        fs::write(&stopped, "#_on_corruption_#\tstop\na\t1\n\0\0c\t3\nd\t4\n").unwrap();
        let e = engine(dir.path(), "t.tsvz");
        let r = ask(&e, "get\ta");
        assert_eq!((r.status, r.lines), (1, lines(&["a\t1"])));
        assert_eq!(ask(&e, "verify").status, 1);
    }

    #[test]
    fn clear_scrub_verify_and_parts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(
            &p,
            "#_checksum_crc32_#\na\tx\n#_checksum_crc32_#\t00000000\n",
        )
        .unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let r = ask(&e, "verify");
        assert_eq!((r.status, r.lines.len()), (4, 1), "{r:?}");
        assert_eq!(ask(&e, "scrub").status, 0);
        assert_eq!(ask(&e, "verify").status, 0);
        assert_eq!(ask(&e, "read").lines, ["a\tx"]);
        assert_eq!(ask(&e, "clear").status, 0);
        assert_eq!(ask(&e, "len").lines, ["0"]);
        fs::write(dir.path().join("s.tsvz.1"), "b\t2\n").unwrap();
        let r = ask(&e, "scrub");
        assert_eq!(
            r.status, 0,
            "the parts before the active one, compacted: {r:?}"
        );
        assert_eq!(ask(&e, "get\tb").lines, ["b\t2"]);
        let r = ask(&e, "parts");
        assert_eq!(r.lines.len(), 2);
        assert!(r.lines[1].ends_with("s.tsvz.1\tactive"), "{r:?}");
        assert_eq!(ask(&e, "scrub").status, 0, "and again");
    }

    #[test]
    fn diagnostics_go_with_the_request_that_raised_them() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        assert!(ask(&e, "len").diagnostics.is_empty());
        append(&p, b"b\t2\ntorn");
        let r = ask(&e, "len");
        assert_eq!(r.lines, ["2"]);
        assert!(
            r.diagnostics.iter().any(|d| d.contains("uncommitted")),
            "{r:?}"
        );
        assert!(ask(&e, "len").diagnostics.is_empty(), "said once");
    }

    #[test]
    fn closing_writes_everything_queued() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let e = engine(dir.path(), "s.tsvz");
        for i in 0..100 {
            assert_eq!(ask(&e, &format!("set\tk{i}\tv")).status, 0);
        }
        e.close();
        assert_eq!(fs::read_to_string(&p).unwrap().lines().count(), 100);
    }

    /// Wait (up to `secs`) until `done`, failing with `what`.
    fn within(secs: u64, what: &str, done: &dyn Fn() -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(secs);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_flush_waits_for_the_scrub_under_way() {
        // `stop` is answered once the scrub is done, as TSVZ.py's: `tsvz stop` counts its 30 s for
        // the handler to go from the answer (0.2.5 answered at once: a stop during a scrub of over
        // 30 s exited 1, and the scrub's own command was cut off after 5 s).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "k\t1\nk\t2\n").unwrap();
        let e = Arc::new(engine(dir.path(), "s.tsvz"));
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap(); // stalls the scrub
        let scrub = {
            let e = e.clone();
            std::thread::spawn(move || ask(&e, "scrub"))
        };
        within(10, "the scrub never waited", &|| {
            crate::lock::waiters_on(&p) == 1
        });
        let stop = {
            let e = e.clone();
            std::thread::spawn(move || e.flush())
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!stop.is_finished(), "answered during the scrub");
        drop(held);
        assert_eq!(scrub.join().unwrap().status, 0);
        stop.join().unwrap().unwrap();
    }

    #[test]
    fn a_set_does_not_wait_for_the_batch_under_way() {
        // It may be in its fsync, or wait for another program that rewrites the part under its lock
        // (as the test does here): each `set` that came meanwhile would wait too, and a client that
        // asks for a sync beside four that do not cost those four all but 2,000 of 59,000 sets a
        // second.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let e = Arc::new(engine(dir.path(), "s.tsvz"));
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        assert_eq!(ask(&e, "set\tb\t2").status, 0);
        append(&p, b"#_write_ack_#\tdisk\n");
        let (answer, answered) = std::sync::mpsc::channel();
        let set = {
            let e = e.clone();
            std::thread::spawn(move || answer.send(ask(&e, "set\tc\t3").status).unwrap())
        };
        let status = answered.recv_timeout(std::time::Duration::from_secs(10));
        drop(held);
        set.join().unwrap();
        assert_eq!(status, Ok(0), "it waited for the lock");
        assert_eq!(ask(&e, "has\tc").status, 0); // comes upon what that program wrote
        let mut st = lock(&e.state);
        let row = [Record::from_args("d", &["4".into()])];
        let queued = e.submit(&mut st, &row, false, false);
        assert!(queued.unwrap().unwrap().waited, "the store says disk");
        drop(st);
        assert_eq!(ask(&e, "keys").lines, ["a", "b", "c", "d"]);
    }

    #[test]
    fn a_pop_waits_for_the_writes_answered_before_it() {
        // `set k v` is answered from memory and still queued as `pop k` comes, which on the files
        // as they are would find no `k` (here the part's lock, held by the test, stalls the writer).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "b\t2\n").unwrap();
        let e = Arc::new(engine(dir.path(), "s.tsvz"));
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        assert_eq!(ask(&e, "set\tk\tv").status, 0);
        let pop = {
            let e = e.clone();
            std::thread::spawn(move || ask(&e, "pop\tk"))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(held);
        assert_eq!(pop.join().unwrap().lines, ["k\tv"]);
        assert_eq!(fs::read_to_string(&p).unwrap(), "b\t2\nk\tv\nk\n");
    }

    #[test]
    fn a_put_back_is_made_after_the_writes_answered_before_it() {
        // It goes through the engine, under its mutex, once the writer has written the queue (here the part's lock,
        // held by the test, stalls it): it reads the write answered before it, the row written since stays, and nothing
        // is appended (0.2.4 made one that a stop caused on the files, once the writer had ended: a read made before the
        // queue's last batch overwrote that write, 13 of 3,000 forced stops at its final review).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "b\t2\n").unwrap();
        let e = Arc::new(engine(dir.path(), "s.tsvz"));
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        // Acknowledged from memory, and queued: the writer has it and waits for the lock.
        assert_eq!(ask(&e, "set\tk\tnew").status, 0);
        within(10, "the writer never waited", &|| {
            crate::lock::waiters_on(&p) == 1
        });
        let putter = {
            let e = e.clone();
            let back = parse("setdefault\tk\told").unwrap();
            std::thread::spawn(move || e.put_back(&back))
        };
        drop(held);
        let back = putter.join().unwrap();
        assert_eq!((back.status, back.lines), (0, lines(&["k\tnew"])));
        assert_eq!(fs::read_to_string(&p).unwrap(), "b\t2\nk\tnew\n");
    }

    #[test]
    fn two_put_backs_of_one_key_during_a_stop_are_made_one_at_a_time() {
        // Two pops of one key whose answers a stop cut off put their rows back: the second reads
        // the first's row, writes nothing, and says it (0.2.4's re-read found both appended, on the
        // files, 55 of 64 forced stops). Here the part's lock is held, so that the first still
        // waits for it when the second comes.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "b\t2\n").unwrap();
        let e = Arc::new(engine(dir.path(), "s.tsvz"));
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let held = crate::lock::lock(&file).unwrap();
        let putters: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|v| {
                let e = e.clone();
                let back = parse(&format!("setdefault\tk\t{v}")).unwrap();
                std::thread::spawn(move || e.put_back(&back))
            })
            .collect();
        within(10, "no put-back came to the lock", &|| {
            crate::lock::waiters_on(&p) == 1
        });
        drop(held);
        let answers: Vec<_> = putters
            .into_iter()
            .map(|t| t.join().unwrap())
            .map(|r| (r.status, r.lines))
            .collect();
        let text = fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches("\nk\t").count(), 1, "{text:?}");
        assert_eq!(
            answers[0], answers[1],
            "both read the row the first put back"
        );
    }

    #[test]
    fn a_put_back_is_synced_before_it_is_answered() {
        // Under `#_write_ack_# memory` too: what
        // is said of it ("it was put back") is said of a row on the disk.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "b\t2\n").unwrap();
        let e = engine(dir.path(), "s.tsvz");
        let r = e.put_back(&parse("setdefault\tk\tv").unwrap());
        assert_eq!((r.status, r.lines), (0, lines(&["k\tv"])));
        assert!(e.batcher.unsynced().is_empty(), "synced with its batch");
    }

    #[test]
    fn delete_names_keys_under_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let both =
            "#_strip_trailing_whites_#\tfalse\nk \tv1\n#_strip_trailing_whites_#\ttrue\nk\tv2\n";
        fs::write(&p, both).unwrap();
        let e = engine(dir.path(), "s.tsvz");
        assert_eq!(ask(&e, "delete\tk ").status, 0);
        assert_eq!(ask(&e, "keys").lines, ["k"]);
        bulk(
            &e,
            "set\t-",
            &[
                "#_strip_trailing_whites_#\tfalse",
                "m \tv3",
                "#_strip_trailing_whites_#\ttrue",
            ],
        );
        assert_eq!(bulk(&e, "delete\t-", &["m "]).status, 0);
        assert_eq!(ask(&e, "read").lines, ["k\tv2"]);
        let stopped = dir.path().join("t.tsvz");
        fs::write(&stopped, "#_on_corruption_#\tstop\nk\t1\n\0\0c\t3\n").unwrap();
        let e = engine(dir.path(), "t.tsvz");
        let r = ask(&e, "--x-written\tdelete\tk ");
        assert_eq!(r.status, 1, "{r:?}");
        assert!(r.message.contains("nothing was written"), "{r:?}");
        assert_eq!(
            fs::read_to_string(&stopped).unwrap(),
            "#_on_corruption_#\tstop\nk\t1\n\0\0c\t3\n"
        );
    }
}
