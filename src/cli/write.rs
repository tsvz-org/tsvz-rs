//! The writing operations: set, append, delete (with bulk input), pop, popitem, setdefault
//! (§20.2, §20.3), through `ops`.

use std::fs::File;
use std::io::{BufWriter, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::cli::output::Printer;
use crate::cli::{Ctx, NoSigpipe};
use crate::escape::is_marker_key;
use crate::name::Format;
use crate::ops::{self, Out, Plan};
use crate::store::is_list;
use crate::write::{Record, Writer, encode_record};
use crate::{Error, Scope, Store, WarnFn, Warning, codec, inplace, lock, maint, parts};

fn writer(ctx: &Ctx) -> Result<Writer, Error> {
    let (store, op) = (ctx.store.clone(), ctx.args.op.clone());
    let (format, warn) = (ctx.format, ctx.warn.clone());
    let writer = Writer::open(&ctx.store)?
        .warnings(Some(ctx.warn.clone()))
        .delimiter(ctx.args.delimiter);
    Ok(match ctx.rest {
        Some((found, lines)) => {
            let wait = move || rest(&store, &op, format, &warn, lines);
            writer.behind(found, lines, Box::new(wait))
        }
        None => writer,
    })
}

/// How long [`ready`] waits before it looks again. (A `popitem` that rewrites a `.zst` list looks like a block that comes: with 10 ms between the looks two `append`s in a loop
/// beside one `popitem` wrote 212 jobs a second, with 1 ms 600; 0.2.16 691.)
const LOOKS: Duration = Duration::from_millis(1);

/// Before anything of a command that appends, or rewrites the store, is opened, locked or asked of a handler: read what a `set`, `append` or `delete` is given, and wait for a block that
/// another program is just writing to the end of a compressed store (`gzip -c rows >> store`, in pieces), which an append or a rewrite between two of them would break, and all
/// its rows with it. A Ctrl-C or a kill meanwhile leaves everything as it was, and a file that is put in this one's place is the one written to. (A handler never
/// waits: it holds rows that it has taken, and others wait for it.)
///
/// The last member has to be whole, or the file at rest: a killed program left that. At rest is one that nothing has come to for [`inplace::LONGEST`], or, by its time,
/// for twice that, as this can be a second old as it is set. Beside programs that keep writing whole blocks this goes at the third look that finds one, whatever has come since.
/// Where its text ends within a line (bgzip before 1.17, pbzip2 and pzstd end a block anywhere, and the rest of that line comes in the next), the next one is waited for, under the lock too
/// ([`Writer::behind`]), but no more once [`inplace::LONGEST`] has passed since the command began; nor in a job list, whose last line often has no end, and stays so with each `popitem` that
/// writes the list anew. (Beside a bgzip that is fed as fast as it writes, one block in some 50 ends a line, by chance, and one comes each 5 ms: most such waits end well within the second. Without
/// that end a command waited for as long as such a program wrote on.)
/// Nothing is waited for where a server keeps the store, nor in an `.lzma` one. Not waited for where lines are taken out of a file of one column: such a block stays where it is
/// ([`maint::take_out`]).
pub(crate) fn ready(ctx: &mut Ctx) -> Result<(), Error> {
    if ["set", "append", "delete"].contains(&ctx.args.op.as_str()) {
        ctx.records = Some(given(ctx)?);
    }
    let lines = Instant::now() + inplace::LONGEST;
    let found = rest(&ctx.store, &ctx.args.op, ctx.format, &ctx.warn, lines);
    ctx.rest = found.map(|found| (found, lines));
    Ok(())
}

/// The wait of [`ready`] for a command `op` on `store`: how long the compressed part was as it ended, 0 where there is no part yet. None where nothing is waited for: a store
/// that a server keeps, an `.lzma` part, a plain one. The command then looks for no block, also under the lock ([`Writer::behind`]). `lines`: until when the rest of a line is waited for.
fn rest(store: &Path, op: &str, format: Format, warn: &WarnFn, lines: Instant) -> Option<u64> {
    let takes = match op {
        "delete" | "pop" | "popitem" => true,
        "set" | "append" | "setdefault" | "scrub" | "clear" => false,
        _ => return Some(0),
    };
    // Not where a server keeps the store ([`parts::served_off_own_disk`]: NFS, SMB, Lustre): there a command does not wait, as in 0.2.16, and nothing of the store is opened or listed
    // before it is written to, as a look would do over the network, ahead of the lock.
    if parts::unnumbered(store).is_ok_and(|part| part.codec.is_some() || !part.path.is_file())
        && File::open(parts::dir_of(store)).is_ok_and(|dir| parts::served_off_own_disk(&dir))
    {
        return None;
    }
    let rewrites = op == "scrub"; // (it writes the store's own file or an older part, never the newest of several)
    let begun = Instant::now();
    let (mut size, mut since, mut told) = (None, begun, false);
    let mut behind = 0; // the looks in a row that found a whole member with something come behind it
    let mut whole = false; // (at the last look, whether its text ends a line or not)
    loop {
        // (what cannot be looked at here fails as it is written to, which says so. A compressed store's folder is listed for an append, whose newest part can be a
        // numbered one beside the store's own file, as it is for a store without that file: a plain one is not listed, which in a folder of 20,000 files would about
        // double a `set`)
        let named = parts::unnumbered(store).ok();
        let last = named
            .filter(|part| (rewrites || part.codec.is_none()) && part.path.is_file())
            .or_else(|| parts::list(store).ok()?.pop());
        let Some(part) = last else {
            return Some(0); // (no part yet: a first block can begin before the write)
        };
        // Nothing to wait for in a plain part. It can be the store's own file beside a newer compressed part, which is the one written to: that one is not looked at then, as in 0.2.17.
        let (path, Some(codec)) = (part.path, part.codec) else {
            return None;
        };
        // (`lzma -c >>` writes the older format, in which nothing tells, from the end, where a member begins: beside such a program no look finds a whole one)
        if path
            .extension()
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case("lzma"))
        {
            return None;
        }
        let file = File::open(&path).and_then(|file| Ok((file.metadata()?, file)));
        let Ok((now, file)) = file else {
            return None;
        };
        let age = now.modified().ok().and_then(|at| at.elapsed().ok());
        let mut rests = age.is_some_and(|age| age >= 2 * inplace::LONGEST);
        let mut again = false;
        if !rests && size != Some(now.len()) {
            size = Some(now.len());
            let list = || is_list(&file, now.len(), codec, format);
            rests = takes && list() || {
                let end = codec::ends_within_line(codec, &file, now.len());
                crate::write::meanwhile("decoded");
                // (a whole member counts if nothing has come since: another block can have begun while a large one was looked at. Not for ever: where others write whole blocks faster
                // than a look takes, as on a slow mount, no look has nothing behind it, and this waited for as long as they wrote. So it counts all the same at the third such look in
                // a row: a program that writes a block in pieces is seldom found whole three times running)
                whole = !matches!(end, Ok(None));
                let same = file.metadata().is_ok_and(|after| after.len() == now.len());
                behind = if whole && !same { behind + 1 } else { 0 };
                again = behind > 0;
                whole &= same || behind >= 3;
                whole && (!matches!(end, Ok(Some(true))) || list())
            };
            since = Instant::now(); // (from here on: the look at a large member takes longer than the second)
        }
        if rests || since.elapsed() >= inplace::LONGEST || whole && Instant::now() >= lines {
            return Some(now.len());
        }
        if !told && begun.elapsed() >= lock::LONG_WAIT {
            told = true;
            NoSigpipe::for_good(); // (else this would end the write that waits, where standard error's reader has gone)
            let seconds = lock::LONG_WAIT.as_secs();
            let waits = Warning {
                part: path,
                offset: None,
                message: format!(
                    "waiting for the end of a compressed block for {seconds} s now, and still waiting: a program that takes no lock is writing it"
                ),
            };
            let warn = warn.clone();
            // (said as the lock's wait is: the command goes on where nobody reads it, and a `pop`, which holds its warnings back and has taken no row yet, says it now.
            // Under `ulimit -v`, where no thread is had for it, it is said from here, as 0.2.17 did.)
            if crate::codec::limited() {
                warn(&waits);
            } else {
                lock::aside(move || warn(&waits));
            }
        }
        if !again {
            crate::write::meanwhile("waits");
            std::thread::sleep(LOOKS); // (else it is looked at anew at once: beside many who write whole blocks each look would take that long)
        }
    }
}

/// `set` and `append` (§20.2): one record, or the records on standard input for `-`.
pub(crate) fn set(ctx: &mut Ctx) -> Result<i32, Error> {
    let records = given(ctx)?;
    append(ctx, &records, false)
}

/// Append what a `set`, `append` or `delete` writes: its records, or its tombstones; with `sync`,
/// on disk before it returns.
pub(crate) fn append(ctx: &Ctx, records: &[Record], sync: bool) -> Result<i32, Error> {
    writer(ctx)?.fsync(sync).append(records)?;
    let what = if ctx.args.op == "delete" {
        "tombstones"
    } else {
        "records"
    };
    ctx.info(&format!("appended {} {what}", records.len()));
    Ok(0)
}

/// `delete` (§20.2): one tombstone per key (a marker key is reset), or the keys on standard input.
/// A key that a reader would strip names a key of the store (§20.2.7), so the store is read
/// first; when it cannot be read whole, nothing is written and the exit status is 1.
pub(crate) fn delete(ctx: &mut Ctx) -> Result<i32, Error> {
    NoSigpipe::for_good(); // (as `pop`: a warning can come once a key is out of the file, and must not end this process then)
    let mut records = given(ctx)?;
    if !ctx.format.strict {
        // The names a reader names ([`crate::loose::name`]), less the keys no row can have (its doc
        // says which). Nothing is written for one, as for a key that is not there; a key alone in
        // a file of one column would be a row.
        let keys: Vec<String> = records
            .into_iter()
            .filter_map(|r| match r {
                Record::Data { key, .. }
                | Record::Tombstone { key }
                | Record::Marker { key, .. } => crate::loose::name(&key, ctx.format.delimiter),
            })
            .collect();
        let options = ctx.options(Scope::All);
        match maint::delete_loose(writer(ctx)?, &ctx.store, &options, &keys)? {
            maint::LooseDelete::Appended(n) => ctx.info(&format!("appended {n} tombstones")),
            maint::LooseDelete::Rewrote => {
                ctx.info("rewrote the file without the lines of those keys")
            }
            maint::LooseDelete::Nothing => {}
        }
        return Ok(0);
    }
    let d = ctx.format.delimiter;
    if ops::delete_needs_store(&records, d) {
        records = match ctx.open(Scope::KeysOnly) {
            Ok(store) if store.incomplete() => {
                diag!(
                    "tsvz: {}: could not read every part of the store; nothing was written",
                    ctx.store.display()
                );
                return Ok(1);
            }
            Ok(store) => {
                let strip = store.markers().strip;
                ops::delete_records(&records, d, strip, |k| store.get(k).is_some())
            }
            // A store delete creates starts with stripping on (§10.3).
            Err(Error::Missing(_)) => ops::delete_records(&records, d, true, |_| false),
            Err(e) => return Err(e),
        };
    }
    append(ctx, &records, false)
}

/// The records a `set`, `append` or `delete` is given (§20.2): its arguments, or for `-` standard
/// input, read as records in the store's variant (§20.3.1), once: [`ready`] has read it.
pub(crate) fn given(ctx: &mut Ctx) -> Result<Vec<Record>, Error> {
    if let Some(records) = ctx.records.take() {
        return Ok(records);
    }
    let delete = ctx.args.op == "delete";
    let args = &ctx.args.args;
    if *args != ["-"] {
        return Ok(if delete {
            args.iter().map(|k| Record::from_args(k, &[])).collect()
        } else {
            vec![Record::from_args(&args[0], &args[1..])]
        });
    }
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .read_to_end(&mut input)
        .map_err(|e| Error::io(Path::new("standard input"), e))?;
    let source = Path::new("standard input");
    Ok(ops::parse_records(
        &input,
        ctx.format,
        delete,
        source,
        Some(&ctx.warn),
    ))
}

/// Print one row and flush it.
fn print(ctx: &mut Ctx, key: &str, cells: &[String]) -> Result<i32, Error> {
    let mut out = Printer::rows(ctx);
    out.row(key, cells.iter().map(String::as_str))?;
    out.finish()?;
    ctx.flush().map(|()| 0)
}

/// Print with `print` a row that is deleted already: a closed pipe fails it, and does not end this
/// process, which has the row's only copy ([`NoSigpipe::for_good`]). What standard output did not
/// take is dropped, not written again at the end.
pub(crate) fn print_taken(
    ctx: &mut Ctx,
    print: impl FnOnce(&mut Ctx) -> Result<i32, Error>,
) -> Result<i32, Error> {
    let printed = print(ctx).and_then(|status| ctx.flush().map(|()| status));
    if printed.is_err() {
        let unwritten = std::mem::replace(&mut ctx.out, BufWriter::new(std::io::stdout().lock()));
        let _ = unwritten.into_parts();
        ctx.rest = None; // (it is put back at once: behind a long block it was in no file until that ended)
    }
    printed
}

/// Say what became of `row`, taken and not printed: `now` is what its key reads since it was put
/// back, or why it could not be. (Rows are said as a handler's answer holds them.)
pub(crate) fn say_put_back(ctx: &Ctx, row: &str, now: Result<String, String>) {
    let store = ctx.store.display();
    match now {
        Ok(now) if now == *row => {
            diag!("tsvz: {store}: the row taken could not be printed; it was put back");
        }
        Ok(now) => diag!(
            "tsvz: {store}: the row taken could not be printed; it was not put back as it was: its key reads {now} (written since, or changed as the store now reads it); the row taken was: {row}"
        ),
        Err(why) => {
            diag!("tsvz: {store}: the row taken could not be printed nor put back ({why}): {row}")
        }
    }
}

/// Carry out what `plan` decides on the files as one step for every program that takes the store's
/// lock ([`ops::settle`]): what was decided, and the store it was decided on.
fn settle(
    ctx: &Ctx,
    scope: Scope,
    sync: bool,
    plan: &dyn Fn(&Store) -> Plan,
) -> Result<(Plan, Store), Error> {
    let mut followed = ctx.options(scope);
    followed.once = false;
    // (on NFS a compressed store, or one of several parts, is read again under the lock: what the first read said of it is not said twice)
    followed.warnings = crate::error::once(followed.warnings);
    let mut store = Store::open(&ctx.store, followed)?;
    let mut writer = writer(ctx)?;
    // What a row of a one-column file needs to go: no line deletes it.
    let to_take_out = |plan: &Plan| match plan {
        Plan::Take { key, records, .. } if records.is_empty() => vec![key.clone()],
        _ => Vec::new(),
    };
    loop {
        let (mut done, appended) = ops::settle(&mut store, &mut writer, sync, plan)?;
        if let Some(e) = appended.and_then(|a| a.unsynced) {
            // (the row, which is printed all the same: a script that took the `pop` for failed would drop it)
            diag!("tsvz: fsync failed: {e}");
        }
        if to_take_out(&done).is_empty() {
            return Ok((done, store));
        }
        let options = ctx.options(Scope::All);
        let mut touched = false;
        store.let_go(); // (the list's last line is asked for by whether anything has the file open, which this store would)
        // Asked again as far as the rewrite goes, which takes the row out: a later one stays, and is not to be given.
        let mut keys = |end| {
            store.refresh_upto(end)?;
            done = plan(&store);
            Ok(to_take_out(&done))
        };
        // Nothing else says which row that is. (Only an error of the write itself leaves it open whether the row is in the file.)
        let not_given = |key: &str, now| {
            let row = ops::response_row(key, &[]);
            format!("{row} was not given, {now} the file")
        };
        let ends = |key: &str| {
            let row = not_given(key, "but can be out of");
            diag!("tsvz: {}: interrupted ({row})", ctx.store.display());
        };
        let taken = maint::take_out(&ctx.store, &options, &mut touched, &mut keys, &ends);
        let taken = taken.map_err(|e| match (e, to_take_out(&done).first()) {
            (Error::Io { path, source }, Some(key)) => {
                let now = if touched {
                    "but can be out of"
                } else {
                    "and is in"
                };
                let why = format!("{source} ({})", not_given(key, now));
                Error::io(&path, std::io::Error::new(source.kind(), why))
            }
            (e, _) => e,
        })?;
        // (as far as the file is whole, there can be no row to take)
        if taken == Some(maint::LooseDelete::Rewrote) || matches!(done, Plan::Exit(_)) {
            return Ok((done, store));
        }
        store.reload()?; // another program was first
    }
}

/// Print what a `pop`, `popitem` or `setdefault` decided, once it is carried out ([`settle`]). A row
/// taken that cannot be printed is put back.
fn answer(ctx: &mut Ctx, done: Plan) -> Result<i32, Error> {
    match done {
        Plan::Exit(code) => Ok(code),
        Plan::Show { key, cells } | Plan::Put { key, cells, .. } => print(ctx, &key, &cells),
        Plan::Take { key, cells, .. } => {
            let printed = print_taken(ctx, |ctx| print(ctx, &key, &cells));
            if printed.is_err() {
                let row = ops::response_row(&key, &cells);
                let fields: Vec<String> = std::iter::once(key).chain(cells).collect();
                say_put_back(ctx, &row, put_back(ctx, &fields));
            }
            printed
        }
    }
}

/// Put back on the files a row that a `pop` or `popitem` took and could not print, as `setdefault`
/// does there (`fields`: its key, then its cells): the row its key then reads, as a handler's answer
/// holds it, or why it could not be put back. Synced, as the handler's put-backs: what is said to
/// be back is on the disk.
pub(crate) fn put_back(ctx: &Ctx, fields: &[String]) -> Result<String, String> {
    match set_missing(ctx, &fields[0], &fields[1..], true) {
        Ok(Plan::Show { key, cells } | Plan::Put { key, cells, .. }) => {
            Ok(ops::response_row(&key, &cells))
        }
        Ok(Plan::Exit(_) | Plan::Take { .. }) => {
            Err("could not read every part of the store".into())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// `pop` (§20.2): delete KEY's row, then print it; 3 when it is missing.
pub(crate) fn pop(ctx: &mut Ctx) -> Result<i32, Error> {
    NoSigpipe::for_good();
    let _quiet = lock::Quiet::new(); // (what it warns of comes behind the row, which is out of the file by then: where nobody reads that it can stand still)
    let requested = ctx.args.args[0].clone();
    let scope = Scope::Keys(vec![requested.clone()]);
    // (the store is let go of once the row is printed: until then a kill loses it)
    let (done, _store) = settle(ctx, scope, false, &|store| ops::pop(store, &requested))?;
    answer(ctx, done)
}

/// `popitem [first|last]` (§20.2).
pub(crate) fn popitem(ctx: &mut Ctx) -> Result<i32, Error> {
    NoSigpipe::for_good();
    let _quiet = lock::Quiet::new(); // (as in [`pop`])
    let first = ctx.args.args.first().map(String::as_str) == Some("first");
    let (done, _store) = settle(ctx, Scope::All, false, &|store| ops::popitem(store, first))?;
    answer(ctx, done)
}

/// `setdefault KEY VALUE ...` (§20.2): KEY's row when it is live; otherwise append the record
/// and print the row a reader then returns.
pub(crate) fn setdefault(ctx: &mut Ctx) -> Result<i32, Error> {
    let requested = ctx.args.args[0].clone();
    let values = ctx.args.args[1..].to_vec();
    // A loose key is checked as a reader names it (`#_defaults_# ` is `#_defaults_#`).
    let named = if ctx.format.strict {
        std::borrow::Cow::Borrowed(requested.as_str())
    } else {
        crate::loose::lookup(&requested, ctx.format.delimiter)
    };
    if is_marker_key(&named) {
        diag!("tsvz: setdefault: {requested} is a marker key (§21.7.3)");
        return Ok(2);
    }
    let done = set_missing(ctx, &requested, &values, false)?;
    answer(ctx, done)
}

/// `setdefault` of `key` on the files, in a store it creates when there is none.
fn set_missing(ctx: &Ctx, key: &str, values: &[String], sync: bool) -> Result<Plan, Error> {
    let scope = Scope::Keys(vec![key.to_string()]);
    let plan = |store: &Store| ops::setdefault(store, key, values);
    let (done, store) = match settle(ctx, scope.clone(), sync, &plan) {
        Err(Error::Missing(_)) => {
            // Refused before it is created, where the record cannot be written.
            let record = Record::Data {
                key: key.into(),
                values: values.to_vec(),
            };
            encode_record(&record, ctx.format, &mut String::new())?;
            writer(ctx)?.append(&[])?;
            settle(ctx, scope, sync, &plan)?
        }
        done => done?,
    };
    let Plan::Put { key, record, .. } = &done else {
        return Ok(done);
    };
    if ctx.format.strict {
        return Ok(done);
    }
    // A loose row is what a reader then reads, as `get` reads it: the `#_defaults_#` lines fill its
    // blank cells, a cell loses the whitespace at its end, and a line of blank values is a deletion
    // (no row, 3, as TSVZ.py's `setdefault` answers it). Read from the line, not from the file,
    // where another program may have taken the row since.
    let mut line = String::new();
    encode_record(record, ctx.format, &mut line)?;
    Ok(match store.with_lines(line.as_bytes()).get(key) {
        Some(row) => Plan::Show {
            key: key.clone(),
            cells: row.to_vec(),
        },
        None => Plan::Exit(3),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::{self, Parsed};
    use crate::name::Codec;
    use std::cell::Cell;
    use std::rc::Rc;

    /// A command line as `tsvz` reads it, for a test of its parts.
    /// (A `Ctx` holds standard output, which another test's can have for seconds: a file that a wait is to find fresh is written once this is made.)
    fn command(argv: &[&str]) -> Ctx {
        let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
        let Ok(Parsed::Run(args)) = args::parse(&argv) else {
            panic!("{argv:?}")
        };
        Ctx::new(args).unwrap()
    }

    #[test]
    fn the_wait_lists_the_folder_only_for_a_compressed_store() {
        // It takes a third longer in a folder of many files, for each command.
        let dir = tempfile::tempdir().unwrap();
        let block = codec::encode_member(Codec::Gzip, b"a\t1\n").unwrap();
        for (store, part, listed) in [
            ("s.tsvz", "s.tsvz", 0),
            ("t.tsvz.gz", "t.tsvz.1.gz", 1),
            ("u.tsvz.gz", "u.tsvz.gz", 1),
        ] {
            std::fs::write(dir.path().join(part), &block).unwrap();
            let store = dir.path().join(store);
            let mut ctx = command(&["set", store.to_str().unwrap(), "b", "2"]);
            let before = parts::listings();
            ready(&mut ctx).unwrap();
            assert_eq!(parts::listings() - before, listed, "{part}");
        }
    }

    #[test]
    fn an_append_waits_for_a_block_in_a_numbered_part_and_a_scrub_for_one_in_the_own_file() {
        // The own file was looked at for an append too, which went into the middle of the block in the newest part.
        let block = codec::encode_member(Codec::Gzip, b"a\t1\n").unwrap();
        let half = &block[..block.len() / 2];
        for (op, own, part) in [
            (&["set", "b", "2"][..], &block[..], half),
            (&["scrub"], half, &block[..]),
            (&["clear"], &block[..], half),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz.gz");
            let mut argv = vec![op[0], p.to_str().unwrap()];
            argv.extend(&op[1..]);
            let mut ctx = command(&argv);
            std::fs::write(&p, own).unwrap();
            std::fs::write(dir.path().join("s.tsvz.1.gz"), part).unwrap();
            let begun = Instant::now();
            ready(&mut ctx).unwrap();
            assert!(begun.elapsed() >= inplace::LONGEST, "{argv:?}");
        }
    }

    #[test]
    fn an_append_waits_for_a_block_however_long_the_look_at_it_takes() {
        // A look at a large block takes seconds, in which its program goes on: that is no pause of it. And a block that begins during such a look is one to wait for too.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        let (whole, next) = (block("a\t1\n"), block(&"k\tv\n".repeat(9)));
        let pieces = |from: &[u8]| -> Vec<Vec<u8>> {
            from.chunks(from.len().div_ceil(3))
                .map(<[u8]>::to_vec)
                .collect()
        };
        // (what is there at the first look; what comes during each look from then on; how long the first one takes)
        for (n, (there, mut comes, slow)) in [
            (
                [&whole[..], &pieces(&next)[0]].concat(),
                pieces(&next)[1..].to_vec(),
                std::time::Duration::from_millis(1100),
            ),
            (whole.clone(), pieces(&next), std::time::Duration::ZERO),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz.gz");
            let mut ctx = command(&["set", p.to_str().unwrap(), "b", "2"]);
            std::fs::write(&p, &there).unwrap();
            let (file, mut slow) = (p.clone(), slow);
            crate::write::another_program(move |at| {
                if at == "decoded" && !comes.is_empty() {
                    std::thread::sleep(std::mem::take(&mut slow));
                    let mut file = File::options().append(true).open(&file).unwrap();
                    std::io::Write::write_all(&mut file, &comes.remove(0)).unwrap();
                }
            });
            ready(&mut ctx).unwrap();
            crate::write::another_program(|_| ());
            assert_eq!(
                std::fs::read(&p).unwrap(),
                [&whole[..], &next].concat(),
                "{n}"
            );
        }
    }

    #[test]
    fn an_append_beside_many_that_write_whole_blocks_goes_at_the_third_look() {
        // It waited for a look with nothing behind it, which never came where others wrote faster than a look took: one `set` stood for as long as they did. (And no look
        // costs a wait: eight commands at once took twice as long.)
        let block = codec::encode_member(Codec::Gzip, b"a\t1\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let mut ctx = command(&["set", p.to_str().unwrap(), "b", "2"]);
        std::fs::write(&p, &block).unwrap();
        let (file, looks) = (p.clone(), Rc::new(Cell::new(0)));
        let seen = looks.clone();
        crate::write::another_program(move |at| {
            assert_eq!(at, "decoded", "no wait between these looks");
            seen.set(seen.get() + 1);
            assert!(seen.get() <= 3, "a fourth look");
            let mut file = File::options().append(true).open(&file).unwrap();
            std::io::Write::write_all(&mut file, &block).unwrap();
        });
        ready(&mut ctx).unwrap();
        crate::write::another_program(|_| ());
        assert_eq!(looks.get(), 3);
    }

    #[test]
    fn a_look_that_finds_no_whole_block_starts_the_count_of_looks_anew() {
        // Only looks in a row count: a program that writes a block in pieces is to be waited for also where it wrote whole ones before.
        let block = codec::encode_member(Codec::Gzip, b"a\t1\n").unwrap();
        let (half, rest) = block.split_at(block.len() / 2);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let mut ctx = command(&["set", p.to_str().unwrap(), "b", "2"]);
        std::fs::write(&p, &block).unwrap();
        let (file, looks) = (p.clone(), Rc::new(Cell::new(0)));
        let (seen, block, half, rest) =
            (looks.clone(), block.clone(), half.to_vec(), rest.to_vec());
        crate::write::another_program(move |at| {
            // Two looks with a whole block behind them, the second the half of one; the third finds that half, and its rest comes at the wait.
            let comes = match at {
                "waits" => &rest,
                _ => {
                    seen.set(seen.get() + 1);
                    assert!(seen.get() <= 6, "a seventh look");
                    match seen.get() {
                        2 => &half,
                        3 => return,
                        _ => &block,
                    }
                }
            };
            let mut file = File::options().append(true).open(&file).unwrap();
            std::io::Write::write_all(&mut file, comes).unwrap();
        });
        ready(&mut ctx).unwrap();
        crate::write::another_program(|_| ());
        assert_eq!(looks.get(), 6);
    }

    #[test]
    fn nothing_of_a_store_is_looked_at_before_it_is_written_to_where_a_server_keeps_it() {
        // (see `ready`. In the third case the store has no file of its own name: its one part was waited for all the same)
        let block = codec::encode_member(Codec::Gzip, b"a\t1\n").unwrap();
        for (op, store, part) in [
            (&["set", "b", "2"][..], "s.tsvz.gz", "s.tsvz.gz"),
            (&["scrub"], "s.tsvz.gz", "s.tsvz.gz"),
            (&["set", "b", "2"], "s.tsvz", "s.tsvz.7.gz"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(store);
            let mut argv = vec![op[0], p.to_str().unwrap()];
            argv.extend(&op[1..]);
            let mut ctx = command(&argv);
            std::fs::write(dir.path().join(part), &block[..block.len() / 2]).unwrap(); // (a look would wait a second for its rest)
            let listed = parts::listings();
            parts::ON_NFS.with(|on| on.set(true));
            crate::write::another_program(|at| panic!("{at}"));
            ready(&mut ctx).unwrap();
            crate::write::another_program(|_| ());
            parts::ON_NFS.with(|on| on.set(false));
            assert_eq!(parts::listings(), listed, "{argv:?}");
        }
    }

    #[test]
    fn nothing_is_waited_for_in_an_lzma_store() {
        // (a `set` beside an `lzma -c >>` each 100 ms never ended; 0.2.16's took milliseconds)
        let dir = tempfile::tempdir().unwrap();
        for name in ["s.tsvz.lzma", "t.tsv.LZMA"] {
            let p = dir.path().join(name);
            let mut ctx = command(&["set", p.to_str().unwrap(), "b", "2"]);
            std::fs::write(&p, b"]\0\0\x80\0").unwrap(); // (how the older format begins)
            crate::write::another_program(|at| panic!("{at}"));
            ready(&mut ctx).unwrap();
            crate::write::another_program(|_| ());
        }
    }

    #[test]
    fn a_block_that_begins_while_a_command_is_at_work_stays_whole() {
        // A `popitem` reads the store first, and a `scrub` all of it: a program begins a block meanwhile, of which the look before that says nothing.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        let whole = block("a\t1\nb\t2\n");
        let next = block(&(0..9).map(|i| format!("k{i}\tv\n")).collect::<String>());
        for (args, begins, goes_on, rows) in [
            (&["set", "x", "1"][..], "opened", "waited", 12),
            (&["set", "x", "1"], "encoded", "waited", 12),
            (&["setdefault", "x", "1"], "opened", "waited", 12),
            (&["delete", "a"], "opened", "waited", 10),
            (&["pop", "a"], "opened", "waited", 10),
            (&["popitem", "first"], "encoded", "waited", 10),
            (&["scrub"], "", "written", 11),
            (&["scrub"], "kept", "written", 11),
        ] {
            for name in ["s.tsvz.gz", "s.tsv.gz"] {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(name);
                let all = [&args[..1], &[p.to_str().unwrap()], &args[1..]].concat();
                let mut ctx = command(&all);
                std::fs::write(&p, [&whole[..], &block("a\t0\na\t1\n")].concat()).unwrap();
                ready(&mut ctx).unwrap();
                let add = {
                    let p = p.clone();
                    move |piece: &[u8]| {
                        let mut file = File::options().append(true).open(&p).unwrap();
                        std::io::Write::write_all(&mut file, piece).unwrap();
                    }
                };
                let mut pieces = vec![next[9..].to_vec(), next[..9].to_vec()];
                if begins.is_empty() {
                    add(&pieces.pop().unwrap());
                }
                crate::write::another_program(move |at| {
                    if at == begins && pieces.len() == 2 || at == goes_on && pieces.len() == 1 {
                        add(&pieces.pop().unwrap());
                    }
                });
                assert_eq!(ctx.on_files().unwrap(), 0, "{all:?}");
                crate::write::another_program(|_| ());
                let store = Store::open(&p, crate::Options::default()).unwrap();
                let damaged = store.incomplete() || store.lossy().is_some();
                assert_eq!((store.len(), damaged), (rows, false), "{all:?} {begins}");
                assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1); // (no copy of damage)
            }
        }
    }
    #[test]
    fn a_command_waits_for_the_rest_of_a_line_that_comes_in_the_next_block() {
        // (bgzip, pbzip2 and pzstd cut their text into blocks at a count of bytes) An append between the two made a row of the line's beginning and another of its rest.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        for (args, name, blocks, now) in [
            (
                &["set", "x", "1"][..],
                "s.tsvz.gz",
                &["a\t1\nb\t", "22\nc", "\t3\n"][..],
                "a\t1\nb\t22\nc\t3\nx\t1\n",
            ),
            (
                &["scrub"],
                "s.tsv.gz",
                &["a\t1\nb\t", "22\nc", "\t3\n"],
                "a\t1\nb\t22\nc\t3\n",
            ),
            // (not in a job list, whose last line often has no end)
            (&["set", "x"], "jobs.tsv.gz", &["a\nb", "\nc"], "a\nb\nx\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let all = [&args[..1], &[p.to_str().unwrap()], &args[1..]].concat();
            let mut ctx = command(&all);
            std::fs::write(&p, block(blocks[0])).unwrap();
            let next: Vec<Vec<u8>> = blocks[1..].iter().map(|b| block(b)).collect();
            let (file, mut comes) = (p.clone(), next.into_iter());
            crate::write::another_program(move |at| {
                if at == "waits" {
                    if let Some(next) = comes.next() {
                        let mut file = File::options().append(true).open(&file).unwrap();
                        std::io::Write::write_all(&mut file, &next).unwrap();
                    }
                }
            });
            ready(&mut ctx).unwrap();
            assert_eq!(ctx.on_files().unwrap(), 0, "{all:?}");
            crate::write::another_program(|_| ());
            let mut text = Vec::new();
            for item in codec::items(Codec::Gzip, &std::fs::read(&p).unwrap()).unwrap() {
                let codec::Item::Data(data) = item else {
                    panic!("{all:?}: damaged")
                };
                text.extend_from_slice(&data);
            }
            assert_eq!(String::from_utf8(text).unwrap(), now, "{all:?}");
        }
    }

    #[test]
    fn the_rest_of_a_line_is_waited_for_a_second_at_most() {
        // Beside a program that writes on, and whose blocks end within a line, a command waited until one happened to end one: for as long as that program went on.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        for op in [&["set", "x", "1"][..], &["popitem"], &["scrub"], &["clear"]] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz.gz");
            let mut ctx = command(&[&op[..1], &[p.to_str().unwrap()], &op[1..]].concat());
            std::fs::write(&p, block("a\t1\nb")).unwrap();
            let (file, more, begun) = (p.clone(), block("b"), Instant::now());
            // (also as the command is about to write)
            crate::write::another_program(move |at| {
                let comes = ["waits", "encoded"].contains(&at);
                if comes && begun.elapsed() < 20 * inplace::LONGEST {
                    std::thread::sleep(Duration::from_millis(50));
                    adds(&file, &more);
                }
            });
            ready(&mut ctx).unwrap();
            if ["set", "popitem"].contains(&op[0]) {
                assert_eq!(ctx.on_files().unwrap(), 0, "{op:?}");
            }
            crate::write::another_program(|_| ());
            let took = begun.elapsed();
            assert!(
                took >= inplace::LONGEST && took < 10 * inplace::LONGEST,
                "{op:?}: {took:?}"
            );
        }
    }

    /// Add `bytes` to the file at `path`, as a program that takes no lock does.
    fn adds(path: &Path, bytes: &[u8]) {
        let mut file = File::options().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut file, bytes).unwrap();
    }

    /// Run the command `args` (its store `p` behind the operation) beside a program that does `comes` at each step that it is told of: how often the command went back for a block.
    /// (`-` stands for a standard input that gave the row `x 1`.) The second for the rest of a line has passed by then, or lasts for a minute, with `early`.
    fn beside(
        args: &[&str],
        p: &Path,
        early: bool,
        mut comes: impl FnMut(&str) + 'static,
    ) -> usize {
        let all = [&args[..1], &[p.to_str().unwrap()], &args[1..]].concat();
        let mut ctx = command(&all);
        if args.ends_with(&["-"]) {
            ctx.records = Some(vec![Record::from_args("x", &["1".into()])]);
        }
        ready(&mut ctx).unwrap();
        let lines = Instant::now() + 60 * u32::from(early) * inplace::LONGEST;
        ctx.rest = ctx.rest.map(|(rest, _)| (rest, lines));
        let waited = Rc::new(Cell::new(0));
        let seen = waited.clone();
        crate::write::another_program(move |at| {
            seen.set(seen.get() + usize::from(at == "waited"));
            assert!(seen.get() < 10, "it goes back for ever");
            comes(at);
        });
        assert_eq!(ctx.on_files().unwrap(), 0, "{all:?}");
        crate::write::another_program(|_| ());
        waited.get()
    }

    #[test]
    fn a_command_beside_a_plain_file_of_the_store_s_own_name_waits_for_nothing() {
        // A numbered compressed part beside it is the one written to, and the wait looks at the plain file, where there is nothing to wait for: the write went round for ever.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        // (cut short, as a killed `gzip -c >>` leaves it)
        let part = [&block("b\t2\n")[..], &block("c\t3\n")[..9]].concat();
        for args in [
            &["set", "x", "1"][..],
            &["setdefault", "x", "1"],
            &["popitem", "first"],
            &["delete", "a"],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, "a\t1\n").unwrap();
            std::fs::write(dir.path().join("s.tsvz.7.gz"), &part).unwrap();
            assert_eq!(beside(args, &p, true, |_| ()), 0, "{args:?}");
        }
    }

    #[test]
    fn a_command_goes_back_for_a_block_three_times_at_most() {
        // Beside a program whose next block had begun each time the command came it went back for ever: a `popitem` read the store anew each time, and met the next one.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        for args in [
            &["popitem", "first"][..],
            &["pop", "a"],
            &["setdefault", "x", "1"],
            &["delete", "a"],
            &["append", "-"],
            &["set", "x", "1"],
        ] {
            for name in ["s.tsvz.gz", "s.tsv.gz"] {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(name);
                std::fs::write(&p, block("a\t1\n")).unwrap();
                let came = Rc::new(Cell::new(0));
                let (file, count, mut half) = (p.clone(), came.clone(), false);
                // Half a block has come as each turn opens the part, and its rest comes as the command waits for it.
                let waited = beside(args, &p, true, move |at| match at {
                    "opened" if !half && count.get() < 5 => {
                        half = true;
                        count.set(count.get() + 1);
                        adds(&file, &block(&format!("k{}\tv\n", count.get()))[..9]);
                    }
                    "waits" if half => {
                        half = false;
                        adds(&file, &block(&format!("k{}\tv\n", count.get()))[9..]);
                    }
                    _ => {}
                });
                assert_eq!(waited, 3, "{args:?} {name}");
                // (the three that it waited for are whole)
                let mut text = Vec::new();
                for item in codec::items(Codec::Gzip, &std::fs::read(&p).unwrap()).unwrap() {
                    if let codec::Item::Data(data) = item {
                        text.extend_from_slice(&data);
                    }
                }
                let text = String::from_utf8(text).unwrap();
                assert!(
                    came.get() >= 4 && (1..=3).all(|n| text.contains(&format!("k{n}\tv\n"))),
                    "{args:?} {name}: {text:?}"
                );
            }
        }
    }

    #[test]
    fn a_whole_block_that_comes_while_a_batch_is_compressed_stays_in_front_of_it() {
        // A large batch into a loose compressed file was compressed anew, under the lock, for each small block that came meanwhile: beside a program that added one every few
        // milliseconds it never ended.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        for (name, comes, early, turns) in [
            ("s.tsv.gz", "k\tv\n", true, 0),
            ("s.tsvz.gz", "k\tv\n", true, 0),
            // (a block that ends within a line, as bgzip cuts them: the rest of that line comes as the command waits for it)
            ("s.tsv.gz", "k\tv\nm\t", true, 1),
            ("s.tsvz.gz", "k\tv\nm\t", true, 1),
            // (after its first second it waits for no such rest: a loose file's batch begins with a line end, a strict store's is made anew with one)
            ("s.tsv.gz", "\nk\tv", false, 0),
            ("s.tsvz.gz", "\nk\tv", false, 1),
            // (not in a job list: `printf "\njob" | gzip -c >>` writes the line end first)
            ("jobs.tsv.gz", "k\nm", true, 0),
            ("jobs.tsv.gz", "\nk", true, 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            let list = name.starts_with("jobs");
            std::fs::write(&p, block(if list { "a\n" } else { "a\t1\n" })).unwrap();
            let (file, mut came, mut rest) = (p.clone(), false, comes.ends_with('\t'));
            let set = &["set", "x", "1"][..if list { 2 } else { 3 }];
            let waited = beside(set, &p, early, move |at| match at {
                "encoded" if !came => {
                    came = true;
                    adds(&file, &block(comes));
                }
                "waits" if came && rest => {
                    rest = false;
                    adds(&file, &block("7\n"));
                }
                _ => {}
            });
            assert_eq!(waited, turns, "{name} {comes:?}");
            let store = Store::open(&p, crate::Options::default()).unwrap();
            let damaged = store.incomplete() || store.lossy().is_some();
            let rows = if comes.contains('m') { 4 } else { 3 };
            assert_eq!((store.len(), damaged), (rows, false), "{name} {comes:?}");
        }
    }

    #[test]
    fn a_block_that_begins_during_the_last_look_before_the_write_stays_whole() {
        // That look takes as long as the block that came before is large.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        let (whole, next) = (block("k\tv\n"), block("m\tw\nn\tw\n"));
        for name in ["s.tsvz.gz", "s.tsv.gz"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(name);
            std::fs::write(&p, block("a\t1\n")).unwrap();
            let steps = [
                ("encoded", whole.clone()),
                ("decoded", next[..9].to_vec()),
                ("waited", next[9..].to_vec()),
            ];
            let (file, mut steps) = (p.clone(), steps.into_iter().peekable());
            let waited = beside(&["set", "x", "1"], &p, true, move |at| {
                if let Some((_, bytes)) = steps.next_if(|(step, _)| *step == at) {
                    adds(&file, &bytes);
                }
            });
            assert_eq!(waited, 1, "{name}");
            let store = Store::open(&p, crate::Options::default()).unwrap();
            let damaged = store.incomplete() || store.lossy().is_some();
            assert_eq!((store.len(), damaged), (5, false), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn on_nfs_a_pop_says_a_damaged_end_once() {
        // It reads a compressed store, or one of several parts, again under the lock, and said its warning again.
        for names in [&["s.tsvz.gz"][..], &["s.tsvz", "s.tsvz.1"]] {
            let dir = tempfile::tempdir().unwrap();
            // (the last part ends in zero bytes)
            let text = b"a\t1\nb\t2\n\0\0\0\0";
            match names.len() {
                1 => {
                    let member = codec::encode_member(Codec::Gzip, text).unwrap();
                    std::fs::write(dir.path().join(names[0]), member).unwrap();
                }
                _ => {
                    std::fs::write(dir.path().join(names[0]), "z\t0\n").unwrap();
                    std::fs::write(dir.path().join(names[1]), text).unwrap();
                }
            }
            let store = dir.path().join(names[0]);
            let mut ctx = command(&["popitem", store.to_str().unwrap()]);
            let (say, said) = std::sync::mpsc::channel();
            ctx.warn = std::sync::Arc::new(move |w: &Warning| say.send(w.message.clone()).unwrap());
            ready(&mut ctx).unwrap();
            parts::ON_NFS.with(|on| on.set(true));
            assert_eq!(ctx.on_files().unwrap(), 0, "{names:?}");
            parts::ON_NFS.with(|on| on.set(false));
            let said: Vec<String> = said.try_iter().collect();
            let of_the_end = said.iter().filter(|m| m.starts_with("ignored")).count();
            assert_eq!(of_the_end, 1, "{names:?}: {said:?}");
        }
    }

    #[test]
    fn a_pop_that_goes_back_to_its_wait_says_so_while_it_waits() {
        // It holds what it warns of until its row is printed, and said "still waiting" once the wait was over, 17 s later.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz.gz");
        let mut ctx = command(&["pop", p.to_str().unwrap(), "a"]);
        std::fs::write(&p, block("a\t1\n")).unwrap();
        let (say, said) = std::sync::mpsc::channel();
        ctx.warn = std::sync::Arc::new(move |w: &Warning| {
            let (say, message) = (say.clone(), w.message.clone());
            lock::say(move || say.send(message).unwrap()); // (as the command's own `warn`)
        });
        ready(&mut ctx).unwrap();
        // Half a block comes right before the write, and grows a byte at a time as the command waits, until it has said that it does (or too long).
        let rows: String = (0..300).map(|i| format!("k{i}\t{}\n", i * 7919)).collect();
        let (file, half) = (p.clone(), block(&rows));
        let (mut at, mut last, mut began) = (9, Instant::now(), None::<Instant>);
        let heard = Rc::new(Cell::new(false));
        let hears = heard.clone();
        crate::write::another_program(move |step| match (step, began) {
            ("encoded", None) => {
                adds(&file, &half[..at]);
                began = Some(Instant::now());
            }
            ("waits", Some(began)) if at < half.len() => {
                hears.set(hears.get() || said.try_recv().is_ok());
                if hears.get() || began.elapsed() > 3 * lock::LONG_WAIT {
                    adds(&file, &half[at..]);
                    at = half.len();
                } else if last.elapsed() >= inplace::LONGEST / 10 {
                    adds(&file, &half[at..at + 1]);
                    (at, last) = (at + 1, Instant::now());
                }
            }
            _ => {}
        });
        assert_eq!(ctx.on_files().unwrap(), 0);
        crate::write::another_program(|_| ());
        assert!(heard.get(), "it was said once the wait was over");
    }

    #[test]
    fn a_row_that_could_not_be_printed_is_put_back_without_a_wait() {
        // It went behind the block that the command's own wait waits for, and was in no file until that ended.
        let mut ctx = command(&["pop", "s.tsvz.gz", "a"]);
        ctx.rest = Some((5, Instant::now()));
        assert!(print_taken(&mut ctx, |_| Err(Error::Refused("closed".into()))).is_err());
        assert_eq!(ctx.rest, None);
    }

    #[test]
    fn a_scrub_and_a_clear_wait_for_a_block_that_is_being_written() {
        // One between two pieces of a block lost the rest of the block's rows.
        let block = |rows: &str| codec::encode_member(Codec::Gzip, rows.as_bytes()).unwrap();
        let (whole, next) = (block("a\t1\n"), block(&"k\tv\n".repeat(9)));
        for op in ["scrub", "clear"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz.gz");
            let mut ctx = command(&[op, p.to_str().unwrap()]);
            std::fs::write(&p, [&whole[..], &next[..9]].concat()).unwrap();
            let (file, mut rest) = (p.clone(), Some(next[9..].to_vec()));
            crate::write::another_program(move |at| {
                if at == "decoded" {
                    if let Some(rest) = rest.take() {
                        let mut file = File::options().append(true).open(&file).unwrap();
                        std::io::Write::write_all(&mut file, &rest).unwrap();
                    }
                }
            });
            ready(&mut ctx).unwrap();
            crate::write::another_program(|_| ());
            assert_eq!(
                std::fs::read(&p).unwrap(),
                [&whole[..], &next].concat(),
                "{op}"
            );
        }
    }
}
