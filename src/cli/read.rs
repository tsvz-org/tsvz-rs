//! The reading operations: read, get, has, len, keys, verify, parts (§20.2), through `ops`.

use crate::cli::Ctx;
use crate::cli::output::Printer;
use crate::{Error, Scope, ops};

pub(crate) fn read(ctx: &mut Ctx) -> Result<i32, Error> {
    let store = ctx.open(Scope::All)?;
    let mut out = Printer::rows(ctx);
    let code = ops::read(&store, &mut out)?;
    out.finish()?;
    ctx.info(&format!(
        "{} live keys in {} parts",
        store.len(),
        store.parts().len()
    ));
    Ok(code)
}

pub(crate) fn get(ctx: &mut Ctx) -> Result<i32, Error> {
    let keys = ctx.args.args.clone();
    let store = ctx.open(Scope::Keys(keys.clone()))?;
    let mut out = Printer::rows(ctx);
    let code = ops::get(&store, &keys, &mut out)?;
    out.finish()?;
    Ok(code)
}

pub(crate) fn has(ctx: &mut Ctx) -> Result<i32, Error> {
    let key = ctx.args.args[0].clone();
    let store = ctx.open(Scope::Keys(vec![key.clone()]))?;
    Ok(ops::has(&store, &key))
}

pub(crate) fn len(ctx: &mut Ctx) -> Result<i32, Error> {
    let store = ctx.open(Scope::KeysOnly)?;
    ops::len(&store, &mut Printer::count(ctx))
}

pub(crate) fn keys(ctx: &mut Ctx) -> Result<i32, Error> {
    let store = ctx.open(Scope::KeysOnly)?;
    let mut out = Printer::rows(ctx);
    let code = ops::keys(&store, &mut out)?;
    out.finish()?;
    Ok(code)
}

pub(crate) fn verify(ctx: &mut Ctx) -> Result<i32, Error> {
    let (store, options) = (ctx.store.clone(), ctx.options(Scope::KeysOnly));
    let mut out = Printer::fields(ctx, &["path", "line", "algorithm", "expected", "computed"]);
    let (code, why, unchecked) = ops::verify(&store, &options, &mut out)?;
    out.finish()?;
    if ctx.args.quiet {
        // (else a warning said it; what a check left out is no detail to a script that reads the exit status)
        for w in unchecked {
            diag!("tsvz: {}: {}", w.part.display(), w.message);
        }
    }
    if !why.is_empty() {
        diag!("tsvz: {}: {why}", store.display()); // (an error: `-q` leaves it)
    }
    Ok(code)
}

pub(crate) fn parts(ctx: &mut Ctx) -> Result<i32, Error> {
    let store = ctx.store.clone();
    let mut out = Printer::fields(ctx, &["index", "ordinal", "path", "flags"]);
    let code = ops::parts(&store, &mut out)?;
    out.finish()?;
    Ok(code)
}
