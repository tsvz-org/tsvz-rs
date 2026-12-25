# tsvz-rs: progress

Open work lives here and nowhere else (RULES, "Long work: the progress file"). Edit rows in place, in the commit that changes the work.

## Goal
- 2026-11-05, for every cas tool: "we improve the cas scripts iteratively. feel free to add scope / tasks if when doing some work, you noticed some other thing that can be improved with cas scripts." (the user; no goal for this repo alone is written in the repo)
- The specs state the purpose in the design's own words, not the user's: "A fast, standalone implementation of tsvz-spec-v1 in Rust: a `tsvz` binary that does what TSVZ.py's `tsvz` does for spec stores, much faster and without Python, built on a library crate that other Rust programs can embed" (docs/superpowers/specs/2026-10-12-tsvz-rs-core-design.md, Intent, 2026-10-12).

## Open work

### tsvz-rs 0.2.13 (after 0.2.12)
- **An append that makes a loose compressed file and finds no memory to compress leaves the file empty.** State: not started. Entry: "An append that makes a loose compressed file and finds no memory to compress leaves it empty". From: the build of 0.2.12, 2026-12-24, a deferral, not asked.
- **On a 32-bit system a `.zst` store with a window over 128 MiB still counts as damaged,** where up to 1 GiB could be read; and a damaged member can reserve its window twice (up to 4 GiB of addresses). State: a change of seven lines is written, not built or tested (the main session's kept notes). Entry: "On a 32-bit system a `.zst` store with a window over 128 MiB is still taken for damaged". From: the re-review of 0.2.12, 2026-12-24, deferrals, not asked.
- **A `scrub` or `clear` that a write overtook reads the store again under its lock,** so that others wait through a whole read (0.2.10; at 100 MB up to 4 s in `.xz`). TSVZ 5.28 goes another way: no lock through a read; what others appended meanwhile is carried over behind the new content, and they wait for the write alone. State: not started; begun once TSVZ 5.28 is out and has shown the way. From: TSVZ 5.28's design, 2026-12-24, not asked.
- **What a new reading of docs/limitations.md brings** (2026-12-24): a row that `>>` writes just before a `scrub` cuts the file is lost without a word: a look at the size before the cut ends that (written, not run); four entries can be told as two. State: read; built with the rest of 0.2.13. From: chief's order of 2026-12-24.

### Standing rows
- **Deferred work** is in `docs/limitations.md` (entries of kind "deferred"); each names when it is revisited: the two of 0.2.13 above, and readers take no lock (TSVZ 5.3's read lock and gate), revisited when someone shares a file between tsvz-rs and another writer that rewrites it. The others there are known limitations, each with its approval.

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
- Decided and answered questions (Q4 to Q14 and the C numbers of 0.1.4 to 0.2.6), and the Calls to confirm of 0.2.2 to 0.2.8, are in docs/progress/questions-decided.md (moved there word for word on 2026-12-23). Q15 and Q16 of 0.2.9 and 0.2.10 were decided on 2026-12-24 too (C1251, C1252). Q17 of 0.2.12 is open; chief may decide it.
- **Q17. A `.zst` part whose header is damaged so that it asks for 128 MiB to 2 GiB ends a read where the system refuses that much memory: a known limitation?** (Written 2026-12-24 by the main session, from the re-review of 0.2.12; chief may decide it. Nothing waits on it.) What the operator sees: only under `ulimit -v`, strict overcommit, or on a machine whose memory and swap together are smaller than what the damaged header asks for: a read stops there with `out of memory` and exit 1, and does not print the rest of that part; `scrub` exits 1 until it runs on a larger machine. The store is untouched. 0.2.11 read on past such a part. Why not fix: what the header asks for cannot be told from what a healthy store needs, and 0.2.11, which refused both, emptied healthy stores at a `scrub`. TSVZ.py 5.27 takes it for no memory too. Revisit when: somebody meets it. Did you ask for it: no. Options: **(a) a known limitation (recommended)** / (b) no entry: the next review finds it again. Your words it touches: none.
- **Calls to confirm from 0.2.12 (released 2026-12-24; no answer needed unless you would reverse one):**
  - (1) A `.zst` store with a window up to 2 GiB (`zstd --long=28` to `31`) and an `.xz` one with a dictionary up to 1.5 GiB are read. In every version before they counted as damaged and a `scrub` emptied them, with exit 0 and the rows in a `.damaged-` copy; if you ever compressed a large store with `--long`, look for such a copy. The notes say how to read it. The price: a damaged header can ask for 2 GiB, which are reserved, not used.
  - (2) Where there is no memory to read or write a compressed store (a tight `ulimit -v`), a command says `out of memory` and exits 1, with the store untouched; a read prints what it has first. 0.2.10 read on past such a member with exit 0, and `clear` cleared the store there; now both stop with exit 1.
  - (3) `.bz2` is written through `libbz2-rs-sys` directly, with one `unsafe` call (a new direct dependency; it was in the build already), because the `bzip2` crate ends the program where it gets no memory. The build came out larger than planned; the reviewers looked at what could go and kept it.
  - (4) A deferral for 0.2.13, with its entry: an append that makes a loose compressed file and finds no memory to compress leaves the file empty.
  - (5) Proposed by the build, not written as an entry: where there is no memory for the rows themselves the program still ends, with the store as it was; README says so.
  - (6) Not done: a report to `bzip2` that its encoder should return an error there. It would be posted in your name, so it needs your word.
  - (7) Reviews with fewer readers than the rule asks: one outside second opinion was out (its plan's limit).
  - (8) Agents' rule slips, nothing in the repo or on a machine affected: foreground waits, an empty heredoc.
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
