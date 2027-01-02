//! The operations of §20.2, computed once for the command line on the files and for the
//! handler (§21.7), so that what a handler answers is what the files give (§20.8.1).
//!
//! Reading operations emit into an [`Out`] and return the exit status. `pop`, `popitem` and
//! `setdefault` only decide: they return a [`Plan`], which [`settle`] carries out for both.

use std::borrow::Cow;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::escape::{self, is_marker_key};
use crate::frame::Framer;
use crate::name::Format;
use crate::replay::Cells;
use crate::store::Row;
use crate::write::{
    Appended, Batch, HOLD_STILL, Record, Writer, encode, encode_record, name_key, resolve,
    strippable, tombstones,
};
use crate::{Error, Options, Scope, Store, WarnFn, Warning, parts};

/// Why a read that skipped a part or stopped at damaged data fails (§21.8.5).
pub const INCOMPLETE: &str = "could not read every part of the store";
/// Why a `verify` that met damaged data and no digest that differs fails (§20.2.3; TSVZ.py's words).
pub const DAMAGED: &str = "the store holds damaged data, which reads pass over";

/// Where an operation's output goes: the command line's records or table, or the lines of a
/// handler's response.
pub trait Out {
    /// One row: its key, then its resolved cells (none for `keys`).
    fn row<'a>(&mut self, key: &str, cells: impl Iterator<Item = &'a str>) -> Result<(), Error>;
    /// One line of plain fields (`verify`, `parts`).
    fn fields(&mut self, fields: &[&str]) -> Result<(), Error>;
    /// The number `len` prints.
    fn count(&mut self, n: usize) -> Result<(), Error>;
}

/// The arity and KEY rules of §20.2 for OP and its ARGs (what follows STORE, or the operation
/// of a request, §21.5); the error is the usage message (exit status 2).
pub fn check_args(op: &str, args: &[String]) -> Result<(), String> {
    let n = args.len();
    if matches!(
        op,
        "read" | "clear" | "scrub" | "verify" | "parts" | "len" | "keys" | "serve" | "stop"
    ) && n > 0
    {
        return Err(format!("{op} takes no arguments after STORE"));
    }
    if op == "popitem" && !(n == 0 || (n == 1 && matches!(args[0].as_str(), "first" | "last"))) {
        return Err("popitem takes first or last".into());
    }
    if matches!(op, "has" | "pop") && n > 1 {
        return Err(format!("{op} takes one KEY"));
    }
    if op == "setdefault" && n == 1 {
        return Err("setdefault needs a KEY and a VALUE".into());
    }
    if matches!(
        op,
        "get" | "set" | "append" | "delete" | "has" | "pop" | "setdefault"
    ) {
        if n == 0 {
            return Err(format!("{op} needs a KEY"));
        }
        let keys = if matches!(op, "get" | "delete") {
            args
        } else {
            &args[..1]
        };
        if keys.iter().any(String::is_empty) {
            return Err(format!("{op}: a KEY must not be empty"));
        }
    }
    Ok(())
}

/// A read that skipped a part or stopped at damaged data fails (§4.10, §20.6, §21.8.5).
pub fn status(store: &Store, code: i32) -> i32 {
    if store.incomplete() { 1 } else { code }
}

/// `read`: every live row (§20.2).
pub fn read(store: &Store, out: &mut impl Out) -> Result<i32, Error> {
    for (key, row) in store.iter() {
        out.row(key, row.cells())?;
    }
    Ok(status(store, 0))
}

/// `get KEY ...`: the rows of KEYs, a missing key's defaults row (§14.5); 3 when one is missing.
pub fn get(store: &Store, keys: &[String], out: &mut impl Out) -> Result<i32, Error> {
    let mut missing = false;
    for requested in keys {
        let key = store.lookup_key(requested);
        match store.get(&key) {
            Some(row) => out.row(&key, row.cells())?,
            None => {
                missing = true;
                if let Some(row) = store.missing() {
                    out.row(&key, row.cells())?;
                }
            }
        }
    }
    Ok(status(store, if missing { 3 } else { 0 }))
}

/// `has KEY`: 0 when KEY is live, 3 when not.
pub fn has(store: &Store, key: &str) -> i32 {
    let live = store.get(&store.lookup_key(key)).is_some();
    status(store, if live { 0 } else { 3 })
}

/// `len`: the number of live keys.
pub fn len(store: &Store, out: &mut impl Out) -> Result<i32, Error> {
    out.count(store.len())?;
    Ok(status(store, 0))
}

/// `keys`: the live keys, in order.
pub fn keys(store: &Store, out: &mut impl Out) -> Result<i32, Error> {
    for (key, _) in store.iter() {
        out.row(key, std::iter::empty())?;
    }
    Ok(status(store, 0))
}

/// `verify` of the store at `path`: one line per mismatch (§15.3), the exit status, for status 1 why
/// (§20.2.3), and those of its warnings that say which checksum lines it did not check. The status is 4 where a digest
/// differs, and else 1 where the read met damaged data. `options` say how it is read, but for what a check needs.
///
/// A member that is cut short at the end can be an append under way, which nothing holds back while it is read:
/// damage alone counts where a second look, a moment later, finds the first of it at the same place, and only what that look
/// says is said. (What another append has begun by then stands behind it.)
pub fn verify(
    path: &Path,
    options: &Options,
    out: &mut impl Out,
) -> Result<(i32, &'static str, Vec<Warning>), Error> {
    let said = Arc::new(Mutex::new(Vec::new()));
    let hear = said.clone();
    let hear: WarnFn = Arc::new(move |w: &Warning| {
        hear.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(w.clone());
    });
    let looking = Options {
        scope: Scope::KeysOnly,
        verify: true,
        warnings: options.warnings.as_ref().map(|_| hear),
        ..options.clone()
    };
    let place = |read: &Result<Store, Error>| match read {
        Ok(store) if store.mismatches().is_empty() && !store.incomplete() => {
            store.damage().cloned()
        }
        _ => None,
    };
    let mut read = Store::open(path, looking.clone());
    // Where an append is under way at the second look, which is no damage.
    let mut growing = None;
    if let Some(found) = place(&read) {
        drop(read);
        std::thread::sleep(HOLD_STILL);
        #[cfg(test)]
        tests::act();
        said.lock().unwrap_or_else(|e| e.into_inner()).clear();
        read = Store::open(path, looking);
        growing = place(&read).filter(|now| *now != found);
    }
    if let Some(warn) = &options.warnings {
        let said = std::mem::take(&mut *said.lock().unwrap_or_else(|e| e.into_inner()));
        let of_it = |w: &&Warning| match &growing {
            Some((part, offset)) => w.part == *part && w.offset == Some(*offset),
            None => false,
        };
        said.iter().filter(|w| !of_it(w)).for_each(|w| warn(w));
    }
    let store = read?;
    for m in store.mismatches() {
        let part = m.part.display().to_string();
        out.fields(&[&part, &m.line.to_string(), m.algo, &m.expected, &m.computed])?;
    }
    let (code, why) = if store.incomplete() {
        (1, INCOMPLETE)
    } else if !store.mismatches().is_empty() {
        (4, "")
    } else if store.damaged() && growing.is_none() {
        (1, DAMAGED)
    } else {
        (0, "")
    };
    Ok((code, why, store.unchecked().to_vec()))
}

/// `parts`: index, the ordinal as written, path, and the flags `active` and the codec name.
pub fn parts(store: &Path, out: &mut impl Out) -> Result<i32, Error> {
    let list = parts::list(store)?;
    if list.is_empty() {
        return Err(Error::Missing(store.to_path_buf()));
    }
    let last = list.len() - 1;
    for (i, part) in list.iter().enumerate() {
        let mut flags = Vec::new();
        if i == last {
            flags.push("active");
        }
        if let Some(codec) = part.codec {
            flags.push(codec.name());
        }
        let path = part.path.display().to_string();
        out.fields(&[
            &i.to_string(),
            part.ordinal.as_deref().unwrap_or(""),
            &path,
            &flags.join(","),
        ])?;
    }
    Ok(0)
}

/// What `pop`, `popitem` or `setdefault` decided ([`settle`] carries it out).
#[derive(Debug)]
pub enum Plan {
    /// Exit with this status; nothing to print or write.
    Exit(i32),
    /// Print the row (key first, then `cells`); nothing to write.
    Show { key: String, cells: Vec<String> },
    /// Append `records`, then print the row (`pop`, `popitem`). None in a loose file of one
    /// column, where no line deletes: its lines are to be taken out.
    Take {
        key: String,
        cells: Vec<String>,
        records: Vec<Record>,
    },
    /// Append `record`, then print the row a reader then returns (`setdefault` of a missing key).
    Put {
        key: String,
        cells: Vec<String>,
        record: Record,
    },
}

impl Plan {
    /// The records to append; none when there is nothing to write.
    pub(crate) fn records(&self) -> &[Record] {
        match self {
            Plan::Exit(_) | Plan::Show { .. } => &[],
            Plan::Take { records, .. } => records,
            Plan::Put { record, .. } => std::slice::from_ref(record),
        }
    }
}

/// Carry out what `plan` decides on `store` (a `pop`, a `popitem`, a `setdefault`) as one step for
/// every program that takes the append lock (§20.2.5): once the part is locked, what was appended
/// since the last look is followed and `plan` asked again, and that is what is written, synced with
/// `sync` or in a store that asks for it (§21.9). The store as it is now only says whether there
/// is something to write: when not, it must be fresh. A store that changed in another way is read
/// again without the lock, and one that did so again meanwhile under it; with a classic lock, which
/// that read would drop, without it until the store held still. That read is by name, so where
/// another file was put in the locked one's place, or a part begun after it, it begins again. What
/// was decided last, and where its records went.
///
/// The deletion of a row taken stands where its sync fails ([`Appended::unsynced`]), as the row is in no file then
/// and its answer is its only copy (§21.9.2); any other record is cut back, and the error returned.
pub(crate) fn settle(
    store: &mut Store,
    writer: &mut Writer,
    sync: bool,
    plan: &dyn Fn(&Store) -> Plan,
) -> Result<(Plan, Option<Appended>), Error> {
    let format = store.format();
    let (mut again, mut asked) = (false, false);
    loop {
        let now = plan(store);
        // (one that others rewrote under every read says nothing for sure: it is read under the lock)
        if now.records().is_empty() && !store.overtaken() {
            // (nor does an NFS client's old page, which lacks what another host added for as long as a program here has the file open for writing)
            let nothing = matches!(now, Plan::Exit(3) | Plan::Show { .. });
            if asked || !nothing || !store.ask_the_server()? {
                return Ok((now, None));
            }
            asked = true;
            continue;
        }
        let (mut settled, mut sync_after) = (None, false);
        let mut appended = writer.append_decided(&mut |lock| {
            #[cfg(test)]
            tests::act();
            settled = None; // (asked again, where the file did not hold still: what it said is void)
            if store.catch_up(Some(lock.file()))?.is_none() {
                // (on NFS a compressed store, or one of several parts, is not compared but read: without the lock it would be doubted here again, and read a third time)
                let whole = store.follow.known.is_none() || store.parts().len() > 1;
                if !(again || whole && crate::lock::on_nfs()) || lock.classic() {
                    return Ok(None);
                }
                store.empty();
                store.reload()?;
                if !store.ends_in(lock.file())? {
                    return Ok(None);
                }
            }
            let now = settled.insert(plan(store));
            if now.records().is_empty() {
                return Ok(None);
            }
            let markers = store.markers();
            let durable = sync || markers.write_ack == "disk";
            sync_after = durable && matches!(now, Plan::Take { .. });
            Ok(Some(Batch {
                payload: encode(now.records(), format)?.into_bytes().into(),
                member_size: markers.member_size,
                fsync: durable && !sync_after,
            }))
        })?;
        if let Some(plan) = settled {
            if let (true, Some(appended)) = (sync_after, &mut appended) {
                match crate::write::sync(&appended.file, std::fs::File::sync_data) {
                    Ok(()) => appended.synced = true,
                    Err(e) => appended.unsynced = Some(Error::io(&appended.part, e)),
                }
            }
            return Ok((plan, appended));
        }
        store.refresh()?;
        (again, asked) = (true, false);
    }
}

/// Tombstones that delete exactly `key` from `store` (§9.6).
fn take(store: &Store, key: &str, cells: Vec<String>) -> Plan {
    let strip = store.format().strict && store.markers().strip;
    Plan::Take {
        key: key.to_string(),
        cells,
        records: match store.one_column() {
            Some(true) => Vec::new(),
            _ => tombstones([key], strip, store.format().delimiter),
        },
    }
}

/// `pop KEY`: KEY's row and its tombstone; 3 when KEY is missing. No change is based on a read
/// that failed (§4.10).
pub fn pop(store: &Store, requested: &str) -> Plan {
    if store.incomplete() {
        return Plan::Exit(1);
    }
    let key = store.lookup_key(requested);
    match store.get(&key) {
        Some(row) => take(store, &key, row.to_vec()),
        None => Plan::Exit(3),
    }
}

/// `popitem [first|last]`: the first or last live row and its tombstone; 3 when the store is empty.
pub fn popitem(store: &Store, first: bool) -> Plan {
    if store.incomplete() {
        return Plan::Exit(1);
    }
    let pick = if first { store.first() } else { store.last() };
    match pick {
        Some((key, row)) => take(store, key, row.to_vec()),
        None => Plan::Exit(3),
    }
}

/// `setdefault KEY VALUE ...`: KEY's row when it is live; otherwise the record to append and the
/// row a reader then returns, padded to the store's width, or, in a store with no data row yet,
/// to the width this row sets.
pub fn setdefault(store: &Store, requested: &str, values: &[String]) -> Plan {
    if store.incomplete() {
        return Plan::Exit(1);
    }
    let markers = store.markers();
    let strip = store.format().strict && markers.strip;
    // As a reader strips the cell it reads (§7.7): as written, where the delimiter is `<sep>` and stays.
    let read = |s| match strip {
        true => resolve(s, store.format().delimiter),
        false => Cow::Borrowed(s),
    };
    let key = store.lookup_key(requested).into_owned();
    if let Some(row) = store.get(&key) {
        let cells = row.to_vec();
        return Plan::Show { key, cells };
    }
    if !requested.is_empty() && read(requested).is_empty() {
        return Plan::Exit(3); // (a key of blanks alone, where they are stripped: no read shows its row)
    }
    let written = Cells::from_values(values.iter().map(|v| read(v)));
    let width = store.width();
    let cells = Row::new(&written, &markers.defaults, markers.fill_empty, width).to_vec();
    Plan::Put {
        key,
        cells,
        record: Record::Data {
            key: requested.to_string(),
            values: values.to_vec(),
        },
    }
}

/// Whether naming the keys of a `delete` needs the store (§20.2.7): a data key that a reader
/// would strip names a key that depends on what is live.
pub fn delete_needs_store(records: &[Record], delimiter: u8) -> bool {
    records
        .iter()
        .any(|r| matches!(r, Record::Tombstone { key } if strippable(key, delimiter)))
}

/// The batch `delete` appends for `records` (tombstones and marker resets, §20.2, §20.3). Every
/// key names a key of the store as it was before the batch (§20.2.7): one whose final stripping
/// was `strip` and whose live keys `live` tells. A tombstone a reader would strip is written
/// with stripping off around it (§9.6); a reset of `#_strip_trailing_whites_#` in the batch
/// turns stripping back on (§10.3, §12.1).
pub fn delete_records(
    records: &[Record],
    delimiter: u8,
    strip: bool,
    live: impl Fn(&str) -> bool,
) -> Vec<Record> {
    let set_strip = |value: &str| Record::Marker {
        key: "#_strip_trailing_whites_#".into(),
        values: vec![value.into()],
    };
    let mut batch = Vec::with_capacity(records.len() + 2);
    let mut stripping = strip;
    let mut guarded = false;
    for record in records {
        let Record::Tombstone { key } = record else {
            if let Record::Marker { key, values } = record {
                if values.is_empty() && key.eq_ignore_ascii_case("#_strip_trailing_whites_#") {
                    stripping = true;
                    guarded = false;
                }
            }
            batch.push(record.clone());
            continue;
        };
        let key = name_key(key, delimiter, strip, &live).into_owned();
        if stripping && !guarded && strippable(&key, delimiter) {
            batch.push(set_strip("false"));
            guarded = true;
        }
        batch.push(Record::Tombstone { key });
    }
    if guarded {
        batch.push(set_strip("true"));
    }
    batch
}

/// Records read from bulk input in `format` (§20.3.1, §21.7.2): a line is a record; a marker
/// key is a marker line; a comment, an empty line or an empty key is skipped; a key alone is a
/// tombstone. A loose line is read as a reader reads it ([`crate::loose::parse`]). With
/// `keys_only` (`delete -`) only the first field counts. `warn` hears, naming `source`, where an
/// unterminated last line is ignored, a line with an empty key is skipped, and bytes that are not
/// UTF-8 are replaced, as a read of a store replaces them.
pub fn parse_records(
    input: &[u8],
    format: Format,
    keys_only: bool,
    source: &Path,
    warn: Option<&WarnFn>,
) -> Vec<Record> {
    let d = format.delimiter;
    let decode = |f: &str| escape::decode(f, d).into_owned();
    let mut records = Vec::new();
    let say = |message: String| {
        if let Some(w) = warn {
            w(&Warning {
                part: source.to_path_buf(),
                offset: None,
                message,
            });
        }
    };
    let mut framer = Framer::new();
    framer.push(input, &mut |line| {
        let (n, text) = (line.number, String::from_utf8_lossy(line.text()));
        if matches!(text, Cow::Owned(_)) {
            say(format!(
                "line {n} is not valid UTF-8; replaced the bad bytes with U+FFFD"
            ));
        }
        let no_key = || say(format!("skipped line {n}, which has an empty key"));
        if !format.strict {
            // A comment, an empty line and an empty key are nothing, as to a reader.
            let Some(cells) = crate::loose::parse(&text, d, true) else {
                let bare = text.trim_start_matches('\0');
                if !(bare.is_empty() || bare.starts_with('#')) {
                    no_key();
                }
                return true;
            };
            let mut cells = cells.into_iter().map(Cow::into_owned);
            let key = cells.next().unwrap_or_default();
            let values: Vec<String> = if keys_only {
                Vec::new()
            } else {
                cells.collect()
            };
            records.push(if values.is_empty() {
                Record::Tombstone { key }
            } else {
                Record::Data { key, values }
            });
            return true;
        }
        if text.is_empty() {
            return true;
        }
        let mut fields = text.split(d as char);
        let first = fields.next().unwrap_or("");
        let marker = is_marker_key(first);
        if first.starts_with('#') && !marker {
            return true; // a comment
        }
        if marker {
            let values = if keys_only {
                Vec::new()
            } else {
                fields.map(&decode).collect()
            };
            records.push(Record::Marker {
                key: first.to_string(),
                values,
            });
            return true;
        }
        let key = decode(first);
        if key.is_empty() {
            no_key();
            return true; // a reader ignores an empty key (§8.4)
        }
        let values: Vec<String> = if keys_only {
            Vec::new()
        } else {
            fields.map(&decode).collect()
        };
        records.push(if values.is_empty() {
            Record::Tombstone { key }
        } else {
            Record::Data { key, values }
        });
        true
    });
    if !framer.tail().is_empty() {
        say("ignored the unterminated last line".into());
    }
    records
}

const PROTOCOL: Format = Format {
    delimiter: b'\t',
    strict: true,
};

/// A record as a line of the handler protocol, without its `\n` (§21.4): a marker key as
/// written, a data key with `<#>` for a leading `#`, values §13-encoded with TAB. Refused as
/// `encode_record` refuses it (a marker record whose key is not a marker key).
pub fn protocol_record(record: &Record) -> Result<String, Error> {
    let mut line = String::new();
    encode_record(record, PROTOCOL, &mut line)?;
    line.pop();
    Ok(line)
}

/// Append one row as a record line to `buf`: the key (`<#>` for a leading `#`), then its cells,
/// joined by `delimiter` and ended by `\n`. Strict variants are §13-encoded; a loose file's are
/// encoded as TSVZ.py's command line prints them (`_sanitize`, §20.4.4).
pub fn record_line<'a>(
    buf: &mut String,
    key: &str,
    cells: impl Iterator<Item = &'a str>,
    delimiter: u8,
    strict: bool,
) {
    if strict {
        escape::encode_into(buf, key, delimiter, true);
    } else {
        buf.push_str(&crate::loose::sanitize(key, delimiter));
    }
    for cell in cells {
        buf.push(delimiter as char);
        if strict {
            escape::encode_into(buf, cell, delimiter, false);
        } else {
            buf.push_str(&crate::loose::sanitize(cell, delimiter));
        }
    }
    buf.push('\n');
}

/// A row as a line of a handler's response, without its `\n` (§21.6.1).
pub(crate) fn response_row(key: &str, cells: &[String]) -> String {
    let mut line = String::new();
    let cells = cells.iter().map(String::as_str);
    record_line(&mut line, key, cells, PROTOCOL.delimiter, PROTOCOL.strict);
    line.pop();
    line
}

/// Append a `verify` or `parts` line to `buf`: fields joined by TAB, each §13-encoded, ended by
/// `\n`. With `first_is_key` a leading `#` of the first field is written `<#>`, as a handler's
/// output lines need (§21.6.2).
pub fn fields_line(buf: &mut String, fields: &[&str], first_is_key: bool) {
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            buf.push('\t');
        }
        escape::encode_into(buf, f, b'\t', first_is_key && i == 0);
    }
    buf.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::{Arc, Mutex};

    use crate::Options;

    /// Output as protocol-style lines, for checking what an operation emits.
    #[derive(Default)]
    struct Lines(Vec<String>);

    impl Out for Lines {
        fn row<'a>(
            &mut self,
            key: &str,
            cells: impl Iterator<Item = &'a str>,
        ) -> Result<(), Error> {
            let mut line = String::new();
            record_line(&mut line, key, cells, b'\t', true);
            line.pop();
            self.0.push(line);
            Ok(())
        }
        fn fields(&mut self, fields: &[&str]) -> Result<(), Error> {
            let mut line = String::new();
            fields_line(&mut line, fields, true);
            line.pop();
            self.0.push(line);
            Ok(())
        }
        fn count(&mut self, n: usize) -> Result<(), Error> {
            self.0.push(n.to_string());
            Ok(())
        }
    }

    fn open(content: &str) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, content).unwrap();
        let options = Options {
            skip_unreadable: true,
            ..Options::default()
        };
        let s = Store::open(&p, options).unwrap();
        (dir, s)
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn arguments_follow_section_20_2() {
        let ok = |op: &str, args: &[&str]| check_args(op, &strings(args));
        assert!(ok("read", &[]).is_ok() && ok("stop", &[]).is_ok());
        assert!(ok("get", &["a", "b"]).is_ok() && ok("set", &["-"]).is_ok());
        assert!(ok("popitem", &["first"]).is_ok() && ok("popitem", &[]).is_ok());
        for (op, args, want) in [
            ("len", &["x"][..], "takes no arguments"),
            ("serve", &["x"], "takes no arguments"),
            ("popitem", &["middle"], "first or last"),
            ("has", &["a", "b"], "one KEY"),
            ("pop", &["a", "b"], "one KEY"),
            ("setdefault", &["k"], "a KEY and a VALUE"),
            ("get", &[], "needs a KEY"),
            ("delete", &["a", ""], "must not be empty"),
            ("set", &["", "v"], "must not be empty"),
        ] {
            let err = ok(op, args).unwrap_err();
            assert!(err.contains(want), "{op} {args:?}: {err}");
        }
        // Only the KEY of set and setdefault must be non-empty; their values may be empty.
        assert!(ok("set", &["k", ""]).is_ok() && ok("setdefault", &["k", ""]).is_ok());
    }

    #[test]
    fn reads_emit_rows_and_fail_when_incomplete() {
        let (_d, s) = open("#_defaults_#\td1\td2\n<#>h\tv\na\tx\n");
        let mut out = Lines::default();
        assert_eq!(read(&s, &mut out).unwrap(), 0);
        assert_eq!(out.0, ["<#>h\tv\td2", "a\tx\td2"]);
        let mut out = Lines::default();
        assert_eq!(get(&s, &strings(&["a  ", "zz"]), &mut out).unwrap(), 3);
        assert_eq!(out.0, ["a\tx\td2", "zz\td1\td2"]);
        assert_eq!((has(&s, "a"), has(&s, "zz")), (0, 3));
        let mut out = Lines::default();
        assert_eq!(len(&s, &mut out).unwrap(), 0);
        assert_eq!(keys(&s, &mut out).unwrap(), 0);
        assert_eq!(out.0, ["2", "<#>h", "a"]);
        let (_d, stopped) = open("#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n");
        let mut out = Lines::default();
        assert_eq!(read(&stopped, &mut out).unwrap(), 1);
        assert_eq!(out.0, ["a\t1"]);
        assert_eq!(has(&stopped, "a"), 1);
    }

    #[test]
    fn verify_and_parts_emit_fields() {
        let (d, s) = open("#_checksum_crc32_#\na\tx\n#_checksum_crc32_#\t00000000\n");
        drop(s);
        let p = d.path().join("s.tsvz");
        let mut out = Lines::default();
        let done = verify(&p, &Options::default(), &mut out);
        let (code, why, unchecked) = done.unwrap();
        assert_eq!((code, why, unchecked.len()), (4, "", 0));
        assert_eq!(out.0.len(), 1);
        assert!(
            out.0[0].ends_with("\t3\tcrc32\t00000000\taa3c6e15"),
            "{:?}",
            out.0
        );
        let mut out = Lines::default();
        assert_eq!(parts(&p, &mut out).unwrap(), 0);
        assert_eq!(out.0, [format!("0\t\t{}\tactive", p.display())]);
        assert!(matches!(
            parts(&d.path().join("none.tsvz"), &mut out),
            Err(Error::Missing(_))
        ));
    }

    #[test]
    fn pop_and_popitem_plan_a_printed_row_then_tombstones() {
        let (_d, s) = open("a\t1\nb \t2\nc\t3\n");
        match pop(&s, "a  ") {
            Plan::Take {
                key,
                cells,
                records,
            } => {
                assert_eq!((key.as_str(), cells), ("a", strings(&["1"])));
                assert_eq!(records, [Record::Tombstone { key: "a".into() }]);
            }
            _ => panic!("pop a"),
        }
        assert!(matches!(pop(&s, "zz"), Plan::Exit(3)));
        match popitem(&s, true) {
            Plan::Take { key, .. } => assert_eq!(key, "a"),
            _ => panic!("popitem first"),
        }
        match popitem(&s, false) {
            Plan::Take { key, .. } => assert_eq!(key, "c"),
            _ => panic!("popitem last"),
        }
        let (_d, empty) = open("");
        assert!(matches!(popitem(&empty, false), Plan::Exit(3)));
        let (_d, stopped) = open("#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n");
        assert!(matches!(pop(&stopped, "a"), Plan::Exit(1)));
        assert!(matches!(popitem(&stopped, false), Plan::Exit(1)));
    }

    thread_local! {
        /// What programs that take no lock do once a `settle` in this thread has taken it: one act
        /// for each time it does.
        static ACTS: RefCell<VecDeque<Box<dyn FnOnce()>>> = Default::default();
    }

    pub(super) fn act() {
        let next = ACTS.with(|acts| acts.borrow_mut().pop_front());
        if let Some(act) = next {
            act();
        }
    }

    fn meanwhile(acts: Vec<Box<dyn FnOnce()>>) {
        ACTS.with(|a| *a.borrow_mut() = acts.into());
    }

    /// `text` as the file `name` holds it.
    fn stored(name: &str, text: &str) -> Vec<u8> {
        match crate::name::split_codec(name).1 {
            Some(codec) => crate::codec::encode_member(codec, text.as_bytes()).unwrap(),
            None => text.into(),
        }
    }

    /// What `verify` of the file `p` comes to: its status and why, its lines, and how many warnings it gave.
    fn verified(p: &Path) -> (i32, &'static str, usize, usize) {
        let warned = Arc::new(Mutex::new(0));
        let count = warned.clone();
        let options = Options {
            warnings: Some(Arc::new(move |_: &Warning| *count.lock().unwrap() += 1)),
            skip_unreadable: true,
            ..Options::default()
        };
        let mut out = Lines::default();
        let (code, why, _) = verify(p, &options, &mut out).unwrap();
        let warned = *warned.lock().unwrap();
        (code, why, out.0.len(), warned)
    }

    #[test]
    fn verify_fails_where_the_read_met_damage() {
        // (0.2.13 exited 0 but for a stop)
        let dir = tempfile::tempdir().unwrap();
        let check = |name: &str, bytes: &[u8]| {
            let p = dir.path().join(name);
            fs::write(&p, bytes).unwrap();
            verified(&p)
        };
        let zeros = "a\t1\n\0\0\nb\t2\n";
        for policy in ["recover", "skip"] {
            let text = format!("#_on_corruption_#\t{policy}\n{zeros}");
            assert_eq!(check("s.tsvz", text.as_bytes()), (1, DAMAGED, 0, 1));
        }
        let stops = format!("#_on_corruption_#\tstop\n{zeros}");
        assert_eq!(check("s.tsvz", stops.as_bytes()), (1, INCOMPLETE, 0, 1));
        // A digest that differs says more.
        let text = format!("#_checksum_crc32_#\n{zeros}#_checksum_crc32_#\t00000000\n");
        assert_eq!(check("s.tsvz", text.as_bytes()), (4, "", 1, 1));
        // No damage: a line not committed yet, bytes that are not UTF-8.
        assert_eq!(check("s.tsvz", b"a\t\xff\nb\t2\nc"), (0, "", 0, 2));
        // A loose file is not looked at for zeros, a compressed one for its members.
        assert_eq!(check("s.tsv", zeros.as_bytes()), (0, "", 0, 0));
        for ext in ["gz", "bz2", "xz", "zst"] {
            for name in [format!("{ext}.tsvz.{ext}"), format!("{ext}.tsv.{ext}")] {
                if crate::name::split_codec(&name)
                    .1
                    .is_some_and(|c| !c.supported())
                {
                    continue; // (a build without the C libraries)
                }
                let whole = stored(&name, "a\t1\n");
                assert_eq!(check(&name, &whole), (0, "", 0, 0), "{name}");
                let cut = [&whole[..], &whole[..whole.len() - 1]].concat();
                assert_eq!(check(&name, &cut), (1, DAMAGED, 0, 1), "{name}");
                let mut bad = [&whole[..], &whole[..]].concat();
                bad[whole.len() / 2] ^= 0xff;
                let (code, why, ..) = check(&name, &bad);
                assert_eq!((code, why), (1, DAMAGED), "{name}");
            }
        }
    }

    #[test]
    fn verify_does_not_take_an_append_under_way_for_damage() {
        // Nothing holds an append back while a reader reads, so half a member can be there.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let member = stored("s.tsvz.gz", "a\t1\n");
        let append = |bytes: &[u8]| -> Box<dyn FnOnce()> {
            use std::io::Write;
            let (p, bytes) = (p.clone(), bytes.to_vec());
            Box::new(move || {
                let file = fs::OpenOptions::new().append(true).open(p);
                file.unwrap().write_all(&bytes).unwrap();
            })
        };
        let (half, rest) = member.split_at(member.len() / 2);
        let begun = || fs::write(&p, [&member[..], half].concat()).unwrap();
        // It is whole at the second look; or another has begun by then. There is no third, however busy the store is.
        begun();
        meanwhile(vec![append(rest)]);
        assert_eq!(verified(&p), (0, "", 0, 0));
        begun();
        let another = || append(&[rest, half].concat());
        meanwhile(vec![another(), append(b"never looked at")]);
        assert_eq!(verified(&p), (0, "", 0, 0));
        ACTS.with(|acts| assert_eq!(acts.take().len(), 1));
        // One that stays cut short is said, once.
        begun();
        assert_eq!(verified(&p), (1, DAMAGED, 0, 1));
        // Damage before it is found again when that append is done, and when another has begun by then, which is said too.
        for (now, warned) in [(append(rest), 1), (another(), 2)] {
            begun();
            let mut bytes = fs::read(&p).unwrap();
            bytes[member.len() - 1] ^= 0xff;
            fs::write(&p, &bytes).unwrap();
            meanwhile(vec![now]);
            assert_eq!(verified(&p), (1, DAMAGED, 0, warned));
        }
    }

    fn popped(done: (Plan, Option<Appended>)) -> (String, Appended) {
        match done {
            (Plan::Take { key, .. }, Some(appended)) => (key, appended),
            other => panic!("{:?}", other.0),
        }
    }

    fn keys_of(p: &Path) -> Vec<String> {
        let s = Store::open(p, Options::default()).unwrap();
        s.iter().map(|(k, _)| k.to_string()).collect()
    }

    #[test]
    fn a_pop_takes_what_is_there_once_it_has_the_lock() {
        // The store as it was read still has `c`, which another program took since.
        for name in ["s.tsvz", "s.tsv", "s.tsvz.gz", "s.tsv.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, stored(name, "a\t1\nb\t2\nc\t3\n")).unwrap();
            let mut s = Store::open(&p, Options::default()).unwrap();
            let mut other = Writer::open(&p).unwrap();
            other.append(&tombstones(["c"], false, b'\t')).unwrap();
            let mut writer = Writer::open(&p).unwrap();
            let compared = crate::store::COMPARED.with(|n| n.get());
            let done = settle(&mut s, &mut writer, false, &|s| popitem(s, false)).unwrap();
            assert_eq!(popped(done).0, "b", "{name}");
            if !name.ends_with("gz") {
                let now = crate::store::COMPARED.with(|n| n.get());
                assert_eq!(now - compared, 1, "{name}: compared once");
            }
            assert_eq!(keys_of(&p), ["a"], "{name}");
            // Nothing is written for a key that has gone, or was set, since.
            other.append(&tombstones(["a"], false, b'\t')).unwrap();
            let before = fs::read(&p).unwrap();
            let (plan, none) = settle(&mut s, &mut writer, false, &|s| pop(s, "a")).unwrap();
            assert!(matches!(plan, Plan::Exit(3)) && none.is_none(), "{name}");
            assert_eq!(fs::read(&p).unwrap(), before, "{name}");
            let row = Record::from_args("d", &strings(&["theirs"]));
            other.append(&[row]).unwrap();
            let after = fs::read(&p).unwrap();
            let set = |s: &Store| setdefault(s, "d", &strings(&["ours"]));
            match settle(&mut s, &mut writer, false, &set).unwrap() {
                (Plan::Show { cells, .. }, None) => assert_eq!(cells, ["theirs"], "{name}"),
                (plan, _) => panic!("{name}: {plan:?}"),
            }
            assert_eq!(fs::read(&p).unwrap(), after, "{name}");
        }
    }

    #[test]
    fn a_pop_whose_file_is_rewritten_under_its_lock_takes_a_row_that_is_there() {
        // By programs that take no lock, one time after the other, each file as long as the one
        // before and written within one tick of a coarse clock.
        for name in ["s.tsvz", "s.tsv", "s.tsvz.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, stored(name, "x0\t1\n")).unwrap();
            let mut s = Store::open(&p, Options::default()).unwrap();
            let acts = (1..=5).map(|i| {
                let (p, text) = (p.clone(), stored(name, &format!("x{i}\t1\n")));
                let compressed = name.ends_with("gz");
                Box::new(move || {
                    fs::write(&p, text).unwrap();
                    if compressed {
                        // (what was read of it is not compared: only its stamp tells)
                        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(i);
                        let f = fs::File::open(&p).unwrap();
                        f.set_times(fs::FileTimes::new().set_modified(at)).unwrap();
                    }
                }) as Box<dyn FnOnce()>
            });
            meanwhile(acts.collect());
            let mut writer = Writer::open(&p).unwrap();
            let done = settle(&mut s, &mut writer, false, &|s| popitem(s, false)).unwrap();
            // The second time it reads the store again under the lock: beside a program that goes on
            // so it would not end else.
            assert_eq!(popped(done).0, "x2", "{name}");
            assert!(keys_of(&p).is_empty(), "{name}: its deletion is there");
        }
    }

    #[test]
    fn a_pop_whose_file_is_replaced_as_it_waits_deletes_from_the_file_that_is_there() {
        // `mv q.new q.tsv` over the file it has locked, at each of its tries: what it reads by name
        // under the lock is then another file, and the deletion must not go into the old one.
        for name in ["s.tsvz", "s.tsv", "s.tsvz.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, stored(name, "x0\t1\n")).unwrap();
            let mut s = Store::open(&p, Options::default()).unwrap();
            let olds: Vec<_> = (0..3).map(|i| dir.path().join(format!("old{i}"))).collect();
            let acts = olds.iter().enumerate().map(|(i, old)| {
                let (p, old, new) = (p.clone(), old.clone(), dir.path().join("new"));
                let text = stored(name, &format!("x{}\t1\n", i + 1));
                Box::new(move || {
                    fs::write(&new, text).unwrap();
                    fs::hard_link(&p, old).unwrap();
                    fs::rename(new, p).unwrap();
                }) as Box<dyn FnOnce()>
            });
            meanwhile(acts.collect());
            let mut writer = Writer::open(&p).unwrap();
            let done = settle(&mut s, &mut writer, false, &|s| popitem(s, false)).unwrap();
            assert_eq!(popped(done).0, "x3", "{name}");
            assert!(keys_of(&p).is_empty(), "{name}: deleted where it was read");
            for (i, old) in olds.iter().enumerate() {
                let was = stored(name, &format!("x{i}\t1\n"));
                assert_eq!(fs::read(old).unwrap(), was, "{name}: old file {i}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn on_nfs_a_pop_reads_a_store_that_is_not_compared_once_more_and_under_the_lock() {
        // It let go of the lock, read all of it by the client's pages, which are doubted under the lock too, and read it a third time then.
        use crate::store::LOADED;
        for (names, more) in [
            (&["s.tsvz"][..], 0),
            (&["s.tsvz.gz"], 1),
            (&["s.tsvz", "s.tsvz.1"], 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            for (i, name) in names.iter().enumerate() {
                let text = stored(name, &format!("a{i}\t1\nb{i}\t2\n"));
                fs::write(dir.path().join(name), text).unwrap();
            }
            let mut s = Store::open(dir.path().join(names[0]), Options::default()).unwrap();
            let mut writer = Writer::open(dir.path().join(names[0])).unwrap();
            meanwhile((0..3).map(|_| Box::new(|| ()) as _).collect());
            crate::parts::ON_NFS.with(|on| on.set(true));
            let before = LOADED.get();
            let done = settle(&mut s, &mut writer, false, &|s| popitem(s, false)).unwrap();
            let read = LOADED.get() - before;
            crate::parts::ON_NFS.with(|on| on.set(false));
            let locked = 3 - ACTS.with(|acts| acts.take().len());
            let last = format!("b{}", names.len() - 1);
            assert_eq!((popped(done).0, read, locked), (last, more, 1), "{names:?}");
        }
    }

    #[test]
    fn a_pop_whose_file_a_copy_cuts_as_it_writes_takes_a_row_of_the_copy() {
        // `cp new.tsvz s.tsvz` between two looks of the append, after the pop decided: it decides again,
        // and never answers with a row that it has not deleted.
        for name in ["s.tsvz", "s.tsv"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            fs::write(&p, "a\t1\nb\t2\n").unwrap();
            let mut s = Store::open(&p, Options::default()).unwrap();
            let (q, mut cut) = (p.clone(), false);
            crate::write::another_program(move |at| match at {
                "sized" if !cut => {
                    cut = true;
                    fs::write(&q, "").unwrap();
                }
                "waited" => fs::write(&q, "x\t1\ny\t2\n").unwrap(),
                _ => {}
            });
            let mut writer = Writer::open(&p).unwrap();
            let done = settle(&mut s, &mut writer, false, &|s| popitem(s, false)).unwrap();
            assert_eq!(popped(done).0, "y", "{name}");
            assert_eq!(fs::read_to_string(&p).unwrap(), "x\t1\ny\t2\ny\n", "{name}");
        }
    }

    #[test]
    fn a_pop_makes_no_store_where_its_own_was_removed_as_it_looked() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let mut s = Store::open(&p, Options::default()).unwrap();
        let mut writer = Writer::open(&p).unwrap();
        let removes = |s: &Store| {
            let _ = fs::remove_file(&p);
            popitem(s, false)
        };
        let done = settle(&mut s, &mut writer, false, &removes);
        assert!(matches!(done, Err(Error::Missing(_))));
        assert!(!p.exists());
    }

    #[test]
    fn a_pop_deletes_in_the_part_begun_as_it_waited() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n").unwrap();
        let mut s = Store::open(&p, Options::default()).unwrap();
        let (one, two) = (p.with_extension("tsvz.1"), p.with_extension("tsvz.2"));
        let (first, second) = (one.clone(), two.clone());
        meanwhile(vec![
            Box::new(move || fs::write(first, "b\t1\n").unwrap()),
            Box::new(move || fs::write(second, "c\t1\n").unwrap()),
        ]);
        let mut writer = Writer::open(&p).unwrap();
        let done = settle(&mut s, &mut writer, false, &|s| popitem(s, false)).unwrap();
        let (key, appended) = popped(done);
        assert_eq!((key.as_str(), &appended.part), ("c", &two));
        assert_eq!(fs::read_to_string(&two).unwrap(), "c\t1\nc\n");
        assert_eq!(fs::read_to_string(&one).unwrap(), "b\t1\n");
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\t1\n");
    }

    #[test]
    fn a_classic_lock_is_held_from_a_pop_s_look_to_its_write() {
        // Where a close of the part would drop it, the look opens none, and a store that must be
        // read again is, without the lock, until it held still.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\nb\t1\n").unwrap();
        let mut s = Store::open(&p, Options::default()).unwrap();
        let _classic = crate::lock::Classic::here();
        let locked = std::rc::Rc::new(std::cell::Cell::new(0));
        let rewrites = (0..4).map(|i| {
            let (p, locked) = (p.clone(), locked.clone());
            Box::new(move || {
                locked.set(locked.get() + 1);
                match i {
                    3 => fs::OpenOptions::new()
                        .append(true)
                        .open(&p)
                        .map(std::mem::forget) // (a close here would be this process's)
                        .unwrap(),
                    _ => fs::write(&p, format!("a\t1\nb{i}\t1\n")).unwrap(),
                }
            }) as Box<dyn FnOnce()>
        });
        meanwhile(rewrites.collect());
        let mut writer = Writer::open(&p).unwrap();
        let plan = |s: &Store| {
            if locked.get() == 4 {
                assert!(crate::lock::locked_elsewhere(&p), "held to the write");
            }
            popitem(s, false)
        };
        let done = settle(&mut s, &mut writer, false, &plan).unwrap();
        assert_eq!((popped(done).0.as_str(), locked.get()), ("b2", 4));
        assert_eq!(keys_of(&p), ["a"]);
    }

    #[test]
    fn a_pop_is_synced_where_the_store_asks_for_it_as_it_is_then() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\nb\t2\nc\t3\n").unwrap();
        let mut s = Store::open(&p, Options::default()).unwrap();
        let mut writer = Writer::open(&p).unwrap();
        let mut synced = |sync: bool| {
            let done = settle(&mut s, &mut writer, sync, &|s| popitem(s, false)).unwrap();
            popped(done).1.synced
        };
        assert_eq!((synced(false), synced(true)), (false, true));
        let disk = Record::from_args("#_write_ack_#", &strings(&["disk"]));
        Writer::open(&p).unwrap().append(&[disk]).unwrap();
        assert!(synced(false), "a marker another program appended");
    }

    #[test]
    fn no_line_deletes_a_row_of_a_loose_file_of_one_column() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        fs::write(&p, "a\nb\n").unwrap();
        let mut s = Store::open(&p, Options::default()).unwrap();
        let mut writer = Writer::open(&p).unwrap();
        let (done, none) = settle(&mut s, &mut writer, false, &|s| popitem(s, true)).unwrap();
        assert!(none.is_none());
        assert!(
            matches!(done, Plan::Take { key, records, .. } if key == "a" && records.is_empty())
        );
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\nb\n");
    }

    #[test]
    fn setdefault_shows_a_live_row_or_plans_the_padded_new_one() {
        let (_d, s) = open("a\t1\t2\t3\n");
        match setdefault(&s, "a ", &strings(&["9"])) {
            Plan::Show { key, cells } => {
                assert_eq!((key.as_str(), cells), ("a", strings(&["1", "2", "3"])))
            }
            _ => panic!("live"),
        }
        match setdefault(&s, "n ", &strings(&["v "])) {
            Plan::Put { key, cells, record } => {
                assert_eq!((key.as_str(), cells), ("n", strings(&["v", "", ""])));
                assert_eq!(
                    record,
                    Record::Data {
                        key: "n ".into(),
                        values: strings(&["v "])
                    }
                );
            }
            _ => panic!("missing"),
        }
        // A key that is stripped to nothing: no read shows its row, so none is printed, and none written.
        assert!(matches!(
            setdefault(&s, " ", &strings(&["v"])),
            Plan::Exit(3)
        ));
        let (_d, kept) = open("#_strip_trailing_whites_#\tfalse\n");
        let done = setdefault(&kept, " ", &strings(&["v"]));
        assert!(matches!(done, Plan::Put { key, .. } if key == " "));
        let (_d, empty) = open("");
        // (a tab is written `<sep>`, and a reader strips what is written: it stays, and what is before it)
        for (value, read) in [("v", "v"), ("v\t", "v\t"), ("v \t ", "v \t"), ("#x ", "#x")] {
            match setdefault(&empty, "k", &strings(&[value])) {
                Plan::Put { cells, .. } => assert_eq!(cells, strings(&[read]), "{value:?}"),
                _ => panic!("an empty store"),
            }
        }
        let (_d, stopped) = open("#_on_corruption_#\tstop\na\t1\n\0\0c\t3\n");
        assert!(matches!(
            setdefault(&stopped, "n", &strings(&["v"])),
            Plan::Exit(1)
        ));
    }

    fn tomb(k: &str) -> Record {
        Record::Tombstone { key: k.into() }
    }

    fn strip(value: Option<&str>) -> Record {
        Record::Marker {
            key: "#_strip_trailing_whites_#".into(),
            values: value.map(|v| vec![v.to_string()]).unwrap_or_default(),
        }
    }

    #[test]
    fn delete_names_its_keys_against_the_store_before_it() {
        let live = |k: &str| k == "k " || k == "k";
        let d = b'\t';
        assert!(!delete_needs_store(&[tomb("k"), strip(None)], d));
        assert!(delete_needs_store(&[tomb("k ")], d));
        // Both k<space> and k live, stripping on: each KEY names its own key, guarded (§9.6).
        assert_eq!(
            delete_records(&[tomb("k "), tomb("k "), tomb("k")], d, true, live),
            [
                strip(Some("false")),
                tomb("k "),
                tomb("k "),
                tomb("k"),
                strip(Some("true"))
            ]
        );
        // A key that is not live names what a reader resolves it to: no guard is needed.
        assert_eq!(delete_records(&[tomb("x ")], d, true, live), [tomb("x")]);
        // Stripping off before the batch: KEYs name themselves; a reset inside the batch turns
        // stripping back on, so a later tombstone that needs it is guarded.
        assert_eq!(
            delete_records(&[tomb("k "), strip(None), tomb("k ")], d, false, live),
            [
                tomb("k "),
                strip(None),
                strip(Some("false")),
                tomb("k "),
                strip(Some("true"))
            ]
        );
    }

    #[test]
    fn records_parse_in_the_variant_given() {
        let warned = Arc::new(Mutex::new(Vec::new()));
        let w = warned.clone();
        let warn: WarnFn = Arc::new(move |x: &Warning| w.lock().unwrap().push(x.clone()));
        let csvz = Format {
            delimiter: b',',
            strict: true,
        };
        let input = b"a,x<sep>y\n#comment\n#_defaults_#,d\n<#>h,v\n,skipped\nb\n\ncaf\xe9,1\ntorn";
        let got = parse_records(input, csvz, false, Path::new("standard input"), Some(&warn));
        assert_eq!(
            got,
            [
                Record::Data {
                    key: "a".into(),
                    values: strings(&["x,y"])
                },
                Record::Marker {
                    key: "#_defaults_#".into(),
                    values: strings(&["d"])
                },
                Record::Data {
                    key: "#h".into(),
                    values: strings(&["v"])
                },
                Record::Tombstone { key: "b".into() },
                Record::Data {
                    key: "caf\u{fffd}".into(),
                    values: strings(&["1"])
                },
            ]
        );
        let warned = warned.lock().unwrap();
        let said: Vec<&str> = warned.iter().map(|w| w.message.as_str()).collect();
        assert_eq!(
            said,
            [
                "skipped line 5, which has an empty key",
                "line 8 is not valid UTF-8; replaced the bad bytes with U+FFFD",
                "ignored the unterminated last line"
            ]
        );
        let keys = parse_records(b"a,x\n#_defaults_#,d\n", csvz, true, Path::new("-"), None);
        assert_eq!(
            keys,
            [
                Record::Tombstone { key: "a".into() },
                Record::Marker {
                    key: "#_defaults_#".into(),
                    values: vec![]
                },
            ]
        );
    }

    #[test]
    fn loose_bulk_input_takes_the_lines_that_a_reader_reads() {
        // `#_defaults_# ` is a line of defaults to a reader and `#_defaults_#x` a row; 0.2.14 left both out without a word.
        let tsv = Format {
            delimiter: b'\t',
            strict: false,
        };
        let warned = Arc::new(Mutex::new(Vec::new()));
        let w = warned.clone();
        let warn: WarnFn = Arc::new(move |x: &Warning| w.lock().unwrap().push(x.message.clone()));
        let input = b"#_defaults_# \tP\n#_defaults_#x\t1\n#c\t1\n#_rotate_#\t1\n\n \t1\na\tx\n";
        let row = |key: &str, value: &str| Record::Data {
            key: key.into(),
            values: strings(&[value]),
        };
        assert_eq!(
            parse_records(input, tsv, false, Path::new("-"), Some(&warn)),
            [
                row("#_defaults_#", "P"),
                row("#_defaults_#x", "1"),
                row("a", "x")
            ]
        );
        assert_eq!(
            *warned.lock().unwrap(),
            ["skipped line 6, which has an empty key"]
        );
    }

    #[test]
    fn protocol_records_use_tsvz_encoding() {
        let data = Record::Data {
            key: "#k".into(),
            values: strings(&["a\tb", "c\nd", ""]),
        };
        assert_eq!(protocol_record(&data).unwrap(), "<#>k\ta<sep>b\tc<LF>d\t");
        let marker = Record::Marker {
            key: "#_defaults_#".into(),
            values: strings(&["x,y"]),
        };
        assert_eq!(protocol_record(&marker).unwrap(), "#_defaults_#\tx,y");
        assert_eq!(
            protocol_record(&Record::Tombstone { key: "k".into() }).unwrap(),
            "k"
        );
    }
}
