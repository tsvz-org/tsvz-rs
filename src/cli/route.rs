//! Forwarding a command line to the store's handler (§20.8).

use std::io::{BufWriter, Write};
use std::time::Instant;

use crate::cli::output::{Printer, stdout_error};
use crate::cli::write;
use crate::cli::{Ctx, NoSigpipe};
use crate::handler::engine::STOPPING;
use crate::handler::protocol::{Response, decode, decode_fields, field, setdefault_line};
use crate::handler::server::STOP_WAIT;
use crate::handler::{Client, pointer};
use crate::ops::{self, Out, protocol_record, record_line};
use crate::{Error, Warning};

/// What a command line forwards. `verify` and `parts` read the files themselves and gain nothing
/// from a handler (TSVZ.py routes them the same way); `serve` and `stop` are not forwarded.
const ROUTED: &[&str] = &[
    "read",
    "get",
    "set",
    "append",
    "delete",
    "clear",
    "scrub",
    "has",
    "len",
    "keys",
    "pop",
    "popitem",
    "setdefault",
];
/// Of those, the ones redone on the files when the handler goes away during the request.
const READ_ONLY: &[&str] = &["read", "get", "has", "len", "keys"];

fn warn(ctx: &Ctx, message: String) {
    (ctx.warn)(&Warning {
        part: ctx.store.clone(),
        offset: None,
        message,
    });
}

/// Run the command line through the handler of a strict store when one can be used (§20.8.1):
/// Some(exit status), or None to work on the files (§20.8.2). When the handler goes away before it
/// answers (it stopped, or was killed), a read is made on the files, and so is a `set`, `append` or
/// `delete` that may be made twice; any other may or may not have been applied, and fails.
pub(crate) fn route(ctx: &mut Ctx) -> Option<Result<i32, Error>> {
    let op = ctx.args.op.clone();
    if ctx.args.direct || !ctx.format.strict || !ROUTED.contains(&op.as_str()) {
        return None;
    }
    let info = match pointer::lookup(&ctx.store) {
        Ok(Some(info)) => info,
        Ok(None) => return None,
        Err(why) => {
            warn(
                ctx,
                format!("ignoring the pointer file: {why}; using the files directly"),
            );
            return None;
        }
    };
    let stream = match pointer::connect(&info, None) {
        Ok(stream) => stream,
        Err(e) => {
            if !e.quiet {
                let at = pointer::path_of(&ctx.store);
                let why = e.message;
                warn(
                    ctx,
                    format!(
                        "the handler in {} does not answer ({why}); using the files directly",
                        at.display()
                    ),
                );
            }
            return None;
        }
    };
    ctx.info(&format!(
        "via the handler at {} (pid {})",
        info.address, info.pid
    ));
    let mut client = Client::over(stream, &ctx.store).ok()?;
    let writes = matches!(op.as_str(), "set" | "append" | "delete");
    // A write is answered once written, so that one that fails exits 1 as on the files.
    let mut line = String::from(if writes { "--x-written\t" } else { "" });
    line.push_str(&op);
    for arg in &ctx.args.args {
        line.push('\t');
        line.push_str(&field(arg, false)); // the arguments are literal (§20.2)
    }
    let records = if writes {
        match write::given(ctx) {
            Ok(records) => records,
            Err(e) => return Some(Err(e)),
        }
    } else {
        Vec::new()
    };
    let bulk = if writes && ctx.args.args == ["-"] {
        let lines = records.iter().map(protocol_record);
        match lines.collect::<Result<Vec<_>, _>>() {
            Ok(lines) => Some(lines),
            Err(e) => return Some(Err(e)),
        }
    } else {
        None
    };
    let sent = {
        let _sigpipe = NoSigpipe::new(); // a handler that closed the connection must not end this process
        client.send(&line, bulk.as_deref())
    };
    match sent {
        Ok(response)
            if matches!(op.as_str(), "pop" | "popitem")
                && response.status == 0
                && !response.lines.is_empty() =>
        {
            Some(deliver(ctx, &mut client, &info, &response))
        }
        Ok(response) => Some(print(ctx, &response)),
        // Gone without an answer. A read applies nothing: it is made on the files at once. So is a
        // write that, made twice, leaves the store as made once, but only once that handler is gone
        // (sooner, a write it has queued could land on top). Not so: a `delete` of a key that a
        // reader would strip, which can name another key the second time (§20.2.7), and records
        // with a marker among them, which binds the rows after it only (§12.4.4).
        Err(Error::HandlerLost(why))
            if READ_ONLY.contains(&op.as_str())
                || writes
                    && !bulk.iter().flatten().any(|line| line.starts_with('#'))
                    && (op != "delete"
                        || !ops::delete_needs_store(&records, ctx.format.delimiter))
                    && pointer::wait_gone(&ctx.store, &info, Instant::now() + STOP_WAIT) =>
        {
            warn(
                ctx,
                format!("lost the handler ({why}); using the files directly"),
            );
            // Synced, as the handler syncs a write of a `#_write_ack_# disk` store before it answers.
            writes.then(|| write::append(ctx, &records, true))
        }
        Err(e) => Some(Err(e)),
    }
}

/// Print the row a `pop` or `popitem` took. The handler deleted it before answering (on the
/// files the row is printed first): when it cannot be printed (a closed pipe, a full disk), it
/// is put back with `setdefault`, which keeps a row written for its key since, and the command
/// fails. When the handler does not put it back because it went away or is stopping, the
/// `setdefault` is made on the files once its pointer file no longer names it (`handler`), which it
/// removes after it has written its queue, or its process has ended (a handler that died holds the
/// file's lock no longer): sooner, a write it acknowledged to another client
/// could land after the put-back reads the files and be overwritten by it. A handler that
/// answers otherwise than that it is stopping is still serving the store, and the files are left
/// alone. Where the row cannot be put back, it is printed on standard error.
fn deliver(
    ctx: &mut Ctx,
    client: &mut Client,
    handler: &pointer::Info,
    response: &Response,
) -> Result<i32, Error> {
    let printed = {
        let _sigpipe = NoSigpipe::new();
        let printed = print(ctx, response)
            .and_then(|status| ctx.out.flush().map_err(stdout_error).map(|()| status));
        if printed.is_err() {
            // What stdout did not take is dropped, not written again at the end.
            let unwritten =
                std::mem::replace(&mut ctx.out, BufWriter::new(std::io::stdout().lock()));
            let _ = unwritten.into_parts();
        }
        printed
    };
    let Err(e) = printed else {
        return printed;
    };
    let fields = decode_fields(&response.lines[0]);
    let line = setdefault_line(&fields);
    // As `read --format records` prints it: given to `set STORE -`, it is the same row again.
    let row = &response.lines[0];
    let store = ctx.store.display().to_string();
    let put_back = {
        let _sigpipe = NoSigpipe::new();
        client.send(&line, None)
    };
    if let Ok(r) = &put_back {
        say(ctx, r);
    }
    // The row its key now reads, as a response line; or why it could not be put back.
    let now: Result<Option<String>, String> = match put_back {
        Ok(r) if r.status == 0 => Ok(r.lines.first().cloned()),
        not_back => {
            // The handler is gone or stopping when its connection broke or it says so.
            let (why, stopping) = match not_back {
                Ok(r) => {
                    let stopping = r.message == STOPPING;
                    (r.message, stopping)
                }
                Err(lost) => (lost.to_string(), true),
            };
            let files = if !stopping {
                Err("the handler is still serving the store, so the files were left alone".into())
            } else if !pointer::wait_gone(&ctx.store, handler, Instant::now() + STOP_WAIT) {
                Err(format!(
                    "the handler has not finished stopping within {} s, so the files were left alone",
                    STOP_WAIT.as_secs()
                ))
            } else {
                write::put_back(ctx, &fields).map_err(|e| format!("on the files: {e}"))
            };
            match files {
                Ok(Some((key, cells))) => {
                    let mut now = String::new();
                    record_line(
                        &mut now,
                        &key,
                        cells.iter().map(String::as_str),
                        b'\t',
                        true,
                    );
                    now.pop();
                    Ok(Some(now))
                }
                Ok(None) => Err(format!(
                    "{why}; on the files: could not read every part of the store"
                )),
                Err(files) => Err(format!("{why}; {files}")),
            }
        }
    };
    match now {
        Ok(Some(now)) if now == *row => {
            diag!("tsvz: {store}: the row taken could not be printed; it was put back");
        }
        Ok(now) => diag!(
            "tsvz: {store}: the row taken could not be printed; it was not put back as it was: its key reads {} (written since, or changed as the store now reads it); the row taken was: {row}",
            now.unwrap_or_default()
        ),
        Err(why) => {
            diag!("tsvz: {store}: the row taken could not be printed nor put back ({why}): {row}")
        }
    }
    Err(e)
}

/// Say what the handler said while it answered (its warnings), unless `-q`.
fn say(ctx: &Ctx, response: &Response) {
    if !ctx.args.quiet {
        for text in &response.diagnostics {
            diag!("tsvz: {text}");
        }
    }
}

/// Print a response as the operation prints on the files (§20.8.1).
fn print(ctx: &mut Ctx, response: &Response) -> Result<i32, Error> {
    say(ctx, response);
    match ctx.args.op.as_str() {
        "read" | "get" | "pop" | "popitem" | "setdefault" => {
            let mut out = Printer::rows(ctx);
            for line in &response.lines {
                let fields = decode_fields(line);
                out.row(&fields[0], fields[1..].iter().map(String::as_str))?;
            }
            out.finish()?;
        }
        "keys" => {
            let mut out = Printer::rows(ctx);
            for line in &response.lines {
                out.row(&decode(line), std::iter::empty())?;
            }
            out.finish()?;
        }
        "len" => {
            for line in &response.lines {
                writeln!(ctx.out, "{line}").map_err(stdout_error)?;
            }
        }
        _ => {}
    }
    if matches!(response.status, 1 | 2) && !response.message.is_empty() {
        diag!("tsvz: {}: {}", ctx.store.display(), response.message);
    }
    Ok(response.status)
}
