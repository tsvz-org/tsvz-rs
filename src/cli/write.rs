//! The writing operations: set, append, delete (with bulk input), pop, popitem, setdefault
//! (§20.2, §20.3), through `ops`.

use std::io::{Read, Write};
use std::path::Path;

use crate::cli::Ctx;
use crate::cli::output::{Printer, stdout_error};
use crate::escape::is_marker_key;
use crate::maint;
use crate::ops::{self, Out, Plan};
use crate::write::{Record, Writer};
use crate::{Error, Scope};

fn writer(ctx: &Ctx, member_size: Option<u64>) -> Result<Writer, Error> {
    let mut w = Writer::open(&ctx.store)?
        .warnings(Some(ctx.warn.clone()))
        .delimiter(ctx.args.delimiter);
    if let Some(n) = member_size {
        w = w.member_size(n as usize);
    }
    Ok(w)
}

/// `set` and `append` (§20.2): one record, or the records on standard input for `-`.
pub(crate) fn set(ctx: &mut Ctx) -> Result<i32, Error> {
    let records = given(ctx)?;
    append(ctx, &records, false)
}

/// Append what a `set`, `append` or `delete` writes: its records, or its tombstones; with `sync`,
/// on disk before it returns.
pub(crate) fn append(ctx: &Ctx, records: &[Record], sync: bool) -> Result<i32, Error> {
    writer(ctx, None)?.fsync(sync).append(records)?;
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
    let mut records = given(ctx)?;
    if !ctx.format.strict {
        let keys: Vec<String> = records
            .into_iter()
            .map(|r| match r {
                Record::Data { key, .. }
                | Record::Tombstone { key }
                | Record::Marker { key, .. } => key,
            })
            .collect();
        delete_loose(ctx, &keys)?;
        return Ok(0);
    }
    let d = ctx.format.delimiter;
    if ops::delete_needs_store(&records, d) {
        records = match ctx.open(Scope::KeysOnly, false) {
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

/// Delete `keys` from a loose file (`maint::delete_loose`).
fn delete_loose(ctx: &Ctx, keys: &[String]) -> Result<(), Error> {
    let options = ctx.options(Scope::All, false);
    match maint::delete_loose(&ctx.store, &options, keys)? {
        maint::LooseDelete::Appended(n) => ctx.info(&format!("appended {n} tombstones")),
        maint::LooseDelete::Rewrote => ctx.info("rewrote the file without the lines of those keys"),
        maint::LooseDelete::Nothing => {}
    }
    Ok(())
}

/// The records a `set`, `append` or `delete` is given (§20.2): its arguments, or for `-` standard
/// input, read as records in the store's variant (§20.3.1).
pub(crate) fn given(ctx: &Ctx) -> Result<Vec<Record>, Error> {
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

/// Print one row and flush it, so that a row which cannot be printed is never deleted.
fn print(ctx: &mut Ctx, key: &str, cells: &[String]) -> Result<(), Error> {
    let mut out = Printer::rows(ctx);
    out.row(key, cells.iter().map(String::as_str))?;
    out.finish()?;
    ctx.out.flush().map_err(stdout_error)
}

/// Carry out what `pop`, `popitem` or `setdefault` decided.
fn carry_out(ctx: &mut Ctx, plan: Plan) -> Result<i32, Error> {
    match plan {
        Plan::Exit(code) => Ok(code),
        Plan::Show { key, cells } => {
            print(ctx, &key, &cells)?;
            Ok(0)
        }
        Plan::Take {
            key,
            cells,
            records,
            member_size,
        } => {
            print(ctx, &key, &cells)?;
            if ctx.format.strict {
                writer(ctx, Some(member_size))?.append(&records)?;
            } else {
                delete_loose(ctx, &[key])?;
            }
            Ok(0)
        }
        Plan::Put {
            key,
            cells,
            record,
            member_size,
        } => {
            writer(ctx, Some(member_size))?.append(std::slice::from_ref(&record))?;
            if ctx.format.strict {
                print(ctx, &key, &cells)?;
                return Ok(0);
            }
            // A loose row is what a reader then reads, as `get` reads it: the `#_defaults_#` lines
            // fill its blank cells, a cell loses the whitespace at its end, and a line of blank
            // values is a deletion (no row, 3, as TSVZ.py's `setdefault` answers it).
            let store = ctx.open(Scope::Keys(vec![key.clone()]), false)?;
            let mut out = Printer::rows(ctx);
            let code = ops::get(&store, &[key], &mut out)?;
            out.finish()?;
            ctx.out.flush().map_err(stdout_error)?;
            Ok(code)
        }
    }
}

/// Put back on the files a row that a routed `pop` or `popitem` took and could not print, as
/// `setdefault` does there (`fields`: its key, then its cells): the row the store then holds for
/// that key, or None when the store could not be read whole. Synced, as the handler's put-backs:
/// what is said to be back is on the disk.
pub(crate) fn put_back(
    ctx: &Ctx,
    fields: &[String],
) -> Result<Option<(String, Vec<String>)>, Error> {
    let store = match ctx.open(Scope::Keys(vec![fields[0].clone()]), false) {
        Ok(store) => Some(store),
        Err(Error::Missing(_)) => None,
        Err(e) => return Err(e),
    };
    match ops::setdefault(store.as_ref(), ctx.format, &fields[0], &fields[1..]) {
        Plan::Show { key, cells } => Ok(Some((key, cells))),
        Plan::Put {
            key,
            cells,
            record,
            member_size,
        } => {
            writer(ctx, Some(member_size))?
                .fsync(true)
                .append(std::slice::from_ref(&record))?;
            Ok(Some((key, cells)))
        }
        Plan::Exit(_) | Plan::Take { .. } => Ok(None),
    }
}

/// `pop` (§20.2): print KEY's row and append its tombstone; 3 when it is missing.
pub(crate) fn pop(ctx: &mut Ctx) -> Result<i32, Error> {
    let requested = ctx.args.args[0].clone();
    let store = ctx.open(Scope::Keys(vec![requested.clone()]), false)?;
    carry_out(ctx, ops::pop(&store, &requested))
}

/// `popitem [first|last]` (§20.2).
pub(crate) fn popitem(ctx: &mut Ctx) -> Result<i32, Error> {
    let store = ctx.open(Scope::All, false)?;
    let first = ctx.args.args.first().map(String::as_str) == Some("first");
    carry_out(ctx, ops::popitem(&store, first))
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
    let store = match ctx.open(Scope::Keys(vec![requested.clone()]), false) {
        Ok(store) => Some(store),
        Err(Error::Missing(_)) => None,
        Err(e) => return Err(e),
    };
    let plan = ops::setdefault(store.as_ref(), ctx.format, &requested, &values);
    carry_out(ctx, plan)
}
