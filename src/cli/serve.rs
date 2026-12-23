//! `serve` and `stop` from the command line (§21.13).

use std::sync::Arc;

use crate::cli::{Ctx, NoSigpipe};
use crate::handler::server::{self, Config, InfoFn};
use crate::{Error, WarnFn, Warning};

pub(crate) fn serve(ctx: &mut Ctx) -> Result<i32, Error> {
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
