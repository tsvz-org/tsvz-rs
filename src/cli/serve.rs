//! `serve` and `stop` from the command line (§21.13).

use std::sync::Arc;

use crate::cli::{Ctx, NoSigpipe};
use crate::handler::server::{self, Config, InfoFn};
use crate::{Error, WarnFn, Warning};

pub(crate) fn serve(ctx: &mut Ctx) -> Result<i32, Error> {
    // One arena for glibc's malloc, set before any thread starts. A thread per connection could each be given one, which keeps what the thread freed: the copy of a store that
    // it had read. A handler that reads its store again and again (on NFS one of two parts beside a program that appends) took 2 GB in 30 s so, behind 50 clients on a store of
    // 10 MB, and 80 MB with one arena. It reads under one mutex, and its `get`s are answered as fast; but 32 clients that `set` without a pause get a fifth fewer answers (with a
    // glibc before 2.26, two fifths).
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt sets a parameter of the allocator alone.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
    let quiet = ctx.args.quiet;
    let info: InfoFn = Arc::new(move |message: &str| {
        if !quiet {
            diag!("tsvz: {message}");
        }
    });
    let config = Config {
        idle: ctx.args.idle_timeout,
        group: ctx.args.group,
        mode: ctx.args.mode,
        log: Some(ctx.warn.clone()),
        errors: Some(Arc::new(|w: &Warning| {
            diag!("tsvz: {}: {}", w.part.display(), w.message);
        }) as WarnFn),
        info,
        verbose: ctx.args.verbose,
    };
    server::serve_to_exit(&ctx.store, config)?;
    Ok(0)
}

pub(crate) fn stop(ctx: &mut Ctx) -> Result<i32, Error> {
    let _sigpipe = NoSigpipe::new(); // a handler already stopping may have closed the connection
    for text in server::stop(&ctx.store)? {
        if !ctx.args.quiet {
            diag!("tsvz: {text}");
        }
    }
    Ok(0)
}
