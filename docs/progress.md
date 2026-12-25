# tsvz-rs: progress

Open work lives here and nowhere else (RULES, "Long work: the progress file"). Edit rows in place, in the commit that changes the work.

## Goal
- 2026-11-05, for every cas tool: "we improve the cas scripts iteratively. feel free to add scope / tasks if when doing some work, you noticed some other thing that can be improved with cas scripts." (the user; no goal for this repo alone is written in the repo)
- The specs state the purpose in the design's own words, not the user's: "A fast, standalone implementation of tsvz-spec-v1 in Rust: a `tsvz` binary that does what TSVZ.py's `tsvz` does for spec stores, much faster and without Python, built on a library crate that other Rust programs can embed" (docs/superpowers/specs/2026-10-12-tsvz-rs-core-design.md, Intent, 2026-10-12).

## Open work

### tsvz-rs 0.2.12 (after 0.2.11)
- **Where there is no memory to read a compressed store (a tight `ulimit -v`), that is an ordinary error:** exit 1, the store untouched, `tsvz serve` goes on. 0.2.11 ends the program for `.xz`; a `.bz2` store, and a `.zst` one with a very large window, is still taken for damaged (0.2.10 did so for all three). State: built and reviewed (feat/0212 5a83137, 2026-12-24): with it any window that `zstd` and `xz` make is read (a healthy `.zst` store with one over 128 MiB counted as damaged too); its mend in re-review, the workflow's steps and the Mac run. Entry: "A `.bz2` or `.zst` store that there is no memory to read is taken for damaged". From: the reviews of 0.2.11, 2026-12-24, a deferral, not asked.
- **An encoder that gets no memory says the wrong thing:** `this tsvz cannot read xz parts`, or the program aborts (exit 134, seen for `.xz` and `.bz2`; the entry names exit 1 alone). State: built with it. Entry: "An `.xz` encoder that gets no memory is reported as `this tsvz cannot read xz parts`". From: the same reviews, a deferral, not asked.
- **At one of 71 limits between 3 and 12 MB of address space 0.2.11 ended with a segmentation fault,** where 0.2.10 did not; at 15 of them no program starts at all. State: looked at with it: the fault is the system's program loader's, and 0.2.10 meets it too, at other limits. From: the second re-review of 0.2.11, 2026-12-24, not asked.
- **One `scrub` says two or three times that a line holds zero bytes.** In 0.2.10 too. State: built with it. From: the run of 0.2.11 on the Mac, 2026-12-24, not asked.

### Standing rows
- **Deferred work** is in `docs/limitations.md` (entries of kind "deferred"); each names when it is revisited: the two of 0.2.12 above, and readers take no lock (TSVZ 5.3's read lock and gate), revisited when someone shares a file between tsvz-rs and another writer that rewrites it. The others there are known limitations, each with its approval.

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
- Decided and answered questions (Q4 to Q14 and the C numbers of 0.1.4 to 0.2.6), and the Calls to confirm of 0.2.2 to 0.2.8, are in docs/progress/questions-decided.md (moved there word for word on 2026-12-23). Q15 and Q16 of 0.2.9 and 0.2.10 were decided on 2026-12-24 too (C1251, C1252). None is open.
- **Calls to confirm from 0.2.11 (released 2026-12-24; no answer needed unless you would reverse one):**
  - (1) A compressed store is compressed on several cores: one for each 8 MB of text at most, fewer where a row or `#_member_size_#` is over 1 MB. The bound is there for memory: one encoder on every core took more than twice what 0.2.10 took, and would have ended a nightly `scrub` in a small container. Under `ulimit -v` it stays at one core.
  - (2) Where there is no memory to read an `.xz` store (a tight `ulimit -v`), the program ends, `tsvz serve` too, and the store stays as it was. In 0.2.10 such a store counted as damaged; the first builds of 0.2.11 could have emptied it with exit 0, and the review found that before the release. 0.2.12 is to make it an ordinary error, in `.bz2` and `.zst` as well, where an old form of the fault is left (two entries, deferrals).
  - (3) The first `scrub` of an `.xz` store that 0.2.10 has scrubbed writes it anew, and the other way round: two versions that take turns at scrubbing one store rewrite it each time.
  - (4) For programs that use the library: the message in `Client`'s error no longer begins with the store's path.
  - (5) Reviews with fewer readers than the rule asks: two outside second opinions were out (their plans' limits).
  - (6) Agents' rule slips, nothing in the repo or on a machine affected: foreground waits, and a check on the Mac without its lock.
- **Calls to confirm from 0.2.10 (released 2026-12-24; no answer needed unless you would reverse one):**
  - (1) A `scrub` or `clear` that used to give up beside a busy writer now holds the others back instead: once a write overtook its first read, the next read and the rewrite are made under the file's lock. At 200 MB of text others wait up to 2 s (`.gz` 4 s), at 100 MB up to 10 s in `.bz2` and 30 s in `.xz`; TSVZ.py's reads wait too. A `scrub` that nobody overtakes holds others back no longer than before.
  - (2) Accepted by chief, not by you: a `scrub` or `clear` beside a program that writes without the lock (`>>`) can still give up, and a row that `>>` writes while the file is being rewritten is lost without a word, in every version so far (C1252; to undo: "no entry for it"); the entry on SMB mounts has the figures of a real mount and one loss more, an answered `set` beside a `pop` in a file of one column from another machine (C1251; to undo: "look for the cause of the lost set").
  - (3) For programs that use the library: a `warnings` callback must not write to the store. A `scrub` or `clear` can call it with the file locked now, and that write would wait for ever. README and the notes say it.
  - (4) Left out, as it would reverse a pick of yours ("Both (Recommended)", 2026-11-17): a rewrite that makes the one copy of a damaged part itself takes some 67 lines out, but a `scrub` that is tried again then keeps one copy and not one for each try. If you want the smaller code, say so.
  - (5) The first build could rewrite a damaged file and keep a copy of another one; the review found it before the release. Several scrubs at once no longer leave copies of a store that is whole.
  - (6) Deferred to 0.2.11, two of them with their entries: a `.bz2` or `.xz` store compressed on several cores, so that others wait less; a `scrub` of a store of several parts can copy a healthy part and call it damaged; two small ones.
  - (7) Reviews with fewer readers than the rule asks: two outside second opinions were out (their plans' limits).
  - (8) Agents' rule slips, nothing in the repo or on a machine affected: foreground waits, and a wrong image name for which Docker asked its public registry (nothing was pulled).
- **Calls to confirm from 0.2.9 (released 2026-12-24; no answer needed unless you would reverse one):**
  - (1) A write that meets a file ending within a line lets go of the lock and looks again after 10 ms, until the end is the same twice. It ends a real loss (a write in the middle of a local `cp` cut lines out of the copy: most copies of 5 MB in forced tries with 0.2.8), at a price: beside a program that appends to the store directly and without a pause, in blocks that end within a line, a write, a server's reads and its stop wait, up to seconds. The main session's call, after five readers and a review; a smaller rule was looked for and not found.
  - (2) Accepted by chief, not by you: what a `cp` over a store in use can still lose (C1213; to undo: "wait longer behind a torn end, for the copy that stands still").
  - (3) An append no longer gives up after three tries while other programs move files into the store's place: there is no count any more.
  - (4) A condition that would have saved more writes beside a `cp` (an empty file waits too) was measured and left out: it changes no guarantee, and slows programs that clear and set by 10 ms a round.
  - (5) A row shorter than a loose file's first row is padded, as from TSVZ.py 5.24, also in a library caller's own encoded rows (`append_payload`). An append to a loose `.bz2` takes 2 ms longer.
  - (6) The advice to `mv` a new file into a store's place, in the entry since 0.2.8, was unsafe as root: the store then has root's owner, and a server that runs as another user answers sets that it cannot write. The entry gives the commands now, with the owner and mode kept.
  - (7) The release was held once more for a fault of its own, found on the Mac just before the upload: with no count of turns, an append to a name whose `stat` never describes the file it opens (on macOS a link to `/dev/stdout`, opened for reading and writing) went round without end; it is an error after 10 ms now, in other words than in 0.2.8 (`the file that this name opens is not the one that its stat describes`), with nothing written.
  - (8) 0.2.8's change for compressed stores was run on a real SMB mount on 2026-12-24: no row twice from one host (none of 42,000, where 0.2.7 gave 31).
  - (9) Reviews with fewer readers than the rule asks: two outside second opinions were out (their plans' limits).
  - (10) Rule slips. The main session named `/dev/stdout` as the target of a pointless `cp` (checked at once: no device node changed), and an agent did the same once. Others, nothing in the repo or on a machine affected: heredocs, short foreground sleeps, `$(` inside double quotes, a container outside the queue.
## Closed
- Closed rows, one line each, newest first: docs/progress-closed.md.
