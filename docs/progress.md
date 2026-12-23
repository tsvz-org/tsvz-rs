# tsvz-rs: progress

Open work lives here and nowhere else (RULES, "Long work: the progress file"). Edit rows in place, in the commit that changes the work.

## Goal
- 2026-11-05, for every cas tool: "we improve the cas scripts iteratively. feel free to add scope / tasks if when doing some work, you noticed some other thing that can be improved with cas scripts." (the user; no goal for this repo alone is written in the repo)
- The specs state the purpose in the design's own words, not the user's: "A fast, standalone implementation of tsvz-spec-v1 in Rust: a `tsvz` binary that does what TSVZ.py's `tsvz` does for spec stores, much faster and without Python, built on a library crate that other Rust programs can embed" (docs/superpowers/specs/2026-10-12-tsvz-rs-core-design.md, Intent, 2026-10-12).

## Open work

### tsvz-rs 0.2.7 (with TSVZ 5.22)
- **A handler, or a client without one, can show an old row of a plain store for good:** another program sets an early row (more than 4,096 bytes before the file's end) to a value of the same length, writes the file whole and then appends a row, all between two looks (20 of 20 forced rounds). State: building on feat/027 (2026-12-23), from TSVZ 5.22's plan and its prototype. Where: the reader compares only the last 4,096 bytes it read; a digest of all it read takes their place (BLAKE3, already a dependency); its own appends need none. From: TSVZ 5.22's plan, 2026-12-23, a deferral, not asked.
- **`pop`, `popitem` and `setdefault` on the files are not one step:** two workers without a handler, or one beside it, can be given the same row. State: building on feat/027 (2026-12-23), from TSVZ 5.22's plan and its prototype: the operation decides again under the append lock and writes there (0 of about 100,000 rows twice, both tools mixed). A `pop` on the files then deletes before it prints, and puts the row back if printing fails, as TSVZ does. From: TSVZ 5.22's plan, 2026-12-23, a deferral, not asked.
- **"no such store" for a store in a directory one may not enter**, in the command and the handler. State: building on feat/027 (2026-12-23); TSVZ 5.22 says `Permission denied` there. From: TSVZ 5.22's plan, 2026-12-23, a deferral, not asked.
- **The tests leave folders in the temporary directory:** one `/tmp/rude*` and some nineteen `tsvz-*` socket folders for each run of tests/handler.rs. State: building on feat/027 (2026-12-23). Where: `rude_handler` makes its folder in a thread that never drops it; `Served::drop` kills the servers, which then cannot remove theirs. From: 0.2.6's run on the Mac, 2026-12-23, a deferral, not asked.

### Standing rows
- **Deferred work** is in `docs/limitations.md` (entries of kind "deferred"); each names when it is revisited: readers take no lock (TSVZ 5.3's read lock and gate), revisited when someone shares a file between tsvz-rs and another writer that rewrites it. The others there are known limitations, each with its approval.

## Standing decisions
The user's rulings on how the cas repos are worked, one line each; a line changes only on the user's word. The cas monorepo's CLAUDE.md holds the same list, with how to reach the test machines.
- Deferrals (2026-11-05): "please do not ask me about features you think should defer to next version anymore. instead, note them down and after getting the current version done, start the next version right away. only ask me to approve things that are going into limitations that we do not have plans to fix it any time soon."
- The release gate (2026-11-09): "releasing a new version gate is only if it does not make an existing issue worse. even if the fix does not completely resolve the problem, if it makes the result more tolerable, we shall not gate it for release because there are still issues."
- Review before upload (2026-10-18): "commit and push is fine but when packaging, please follow the rule that need a code review before uvpack / upload to pypi".
- A test that passed only on a rerun (2026-11-06, "Green with a warning (Recommended)"): CI stays green with a warning, and "Before any upload, every such test still needs a written cause either way."
- Release pushes (2026-11-10, "Release OK covers it (Recommended)"): an OK for a release covers its push of main, the version tag and the GitHub release.
- CentOS 7 (2026-11-04): "for centos 7, which is already EOL, we only target all the last packages released for it. this also includes EPEL which is also in archive right now."
- EL8 (2026-11-05): "yes rocky 8 it is. let's also only test on them when you think test on real kernel is needed."
- macOS (2026-11-11): tests run on the user's own always-on Mac, as a standard user made for them, never with sudo.

## Questions waiting for the user
- Decided and answered questions (Q4 to Q13 and the C numbers of 0.1.4 to 0.2.6), and the Calls to confirm of 0.2.2 to 0.2.5, are in docs/progress/questions-decided.md (moved there word for word on 2026-12-23). None is open.
- **Calls to confirm from 0.2.6 (2026-12-23; no answer needed unless you would reverse one):** (1) `tsvz stop` waits as long as a `scrub` under way takes, and beside a handler that hangs until a Ctrl-C (0.2.5 gave up after 30 s); a script sets its own limit with `timeout`, which ends the wait and not the stop; commands that come in between wait for the scrub too, where 0.2.5 let a read go to the files at once; (2) a `set`, `append` or `delete` that lost its handler is made on the files, synced whatever the store's `#_write_ack_#` says, and can replace a value another program set in between; one whose handler hangs up but goes on running fails after 30 s, not at once; (3) where acknowledged writes were lost, `tsvz stop` exits 1 for a tsvz-rs handler, and 0 with a warning at most for a TSVZ.py one; where it exits 1 for another reason, the handler's warnings are not shown; (4) `Client::stop` waits for a scrub too, so a caller's `timeout` can end first (`HandlerLost`), said in README; `handler::server::stop`, hidden from the docs, returns the handler's warnings now; (5) the entry on SMB mounts also names a `scrub` there, after which commands of TSVZ.py can exit 1 until the handler ends: the main session read C1115 as covering it, as its text does for TSVZ; (6) a lesson for the shared list was proposed and is not added: a server that removes its record only on a clean stop tells a killed one from a stopped one, so read the record before reporting success; (7) reviews with fewer readers than the rule asks: two outside second opinions were out (their plans' limits); after the last review only the README's words changed, applied by the main session in the reviewer's words; (8) rule slips, nothing in the repo or on a machine affected: heredocs and short foreground sleeps, one removal of an agent's own folder, and a copy onto `/dev/stdout` on the test Mac by the main session, which failed (checked: unchanged).

## Closed
- Closed rows, one line each, newest first: docs/progress-closed.md.
