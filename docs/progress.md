# tsvz-rs: progress

Open work lives here and nowhere else (RULES, "Long work: the progress file"). Edit rows in place, in the commit that changes the work.

## Goal
- 2026-11-05, for every cas tool: "we improve the cas scripts iteratively. feel free to add scope / tasks if when doing some work, you noticed some other thing that can be improved with cas scripts." (the user; no goal for this repo alone is written in the repo)
- The specs state the purpose in the design's own words, not the user's: "A fast, standalone implementation of tsvz-spec-v1 in Rust: a `tsvz` binary that does what TSVZ.py's `tsvz` does for spec stores, much faster and without Python, built on a library crate that other Rust programs can embed" (docs/superpowers/specs/2026-10-12-tsvz-rs-core-design.md, Intent, 2026-10-12).

## Open work

### tsvz-rs 0.2.10 (after 0.2.9)
- **An append spins at full CPU while a part is listed but cannot be opened** (a listing that a network mount keeps; shown with a stand-in, no real case known): 1.94 s of CPU in 2 s, 0.008 with a sleep of 10 ms. In 0.2.9 alone: 0.2.8 gave an error at once. State: one line, on feat/0210 (e5a1cc0, 2026-12-24) with two wordings; its tests passed in the review, CI's steps and the Mac are owed. From: 0.2.9's last review, 2026-12-24, not asked.
- **`scrub` and `clear` of a one-part store give up beside a program that keeps writing to it** ("the store kept changing", exit 1): a store of 20 MB with ten rows a second, or one of 200 MB with one a second, was never scrubbed (20 of 20; measured 2026-12-24, beside a `tsvz serve` with a direct writer too), so a nightly `scrub` there always failed. State: built (feat/0210, ec8e3a4, 2026-12-24): once a write overtook the first read, the next is made under the file's lock, and other writers wait until the store is rewritten (at 200 MB up to 2 s, compressed 4 s). In its first and final review; then CI's steps, the Mac. A delete never gave up. Files moved over the store's name faster than it is read stay as they are. From: 0.2.9's last fix, 2026-12-24, not asked.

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
- Decided and answered questions (Q4 to Q14 and the C numbers of 0.1.4 to 0.2.6), and the Calls to confirm of 0.2.2 to 0.2.7, are in docs/progress/questions-decided.md (moved there word for word on 2026-12-23). Q15 (below) is open.
- **Q15. The entry on SMB mounts: new figures, and one loss more (an answered `set` beside a one-column `pop` from another host)?** (Written 2026-12-24 by the main session, from 0.2.9's run on a real mount; chief may decide it, as C1181 was chief's. 0.2.10 does not wait for it.) What the operator sees: the entry "On a Linux client's cifs (SMB) mount, programs that write a store at once can lose a row or be given one twice" would read: "Where several programs write one store there, a row can be written over another's, and two `pop`s can be given the same row: with 0.2.9 from two hosts in a plain store (43 of 91,800), no longer from one host in a compressed store (none of 42,000, where 0.2.7 gave 31). Where one host makes a file shorter (a `scrub`, a `clear`, a `pop` in a file of one column) while another appends, a gap of NUL bytes can stay in the file, which readers skip; a `set` made beside such a `pop` can be lost although it was answered (20 of 79,511; TSVZ.py can lose one too). A `set` or `pop` there can take up to 15 s." The new part is the lost `set` and the wait; 0.2.7 does both as often. Why not fix: as the entry says, each step would have to ask the server for the file's size and bytes again. The way out stays: let one program write, or keep the store on a local disk or on NFS. Revisit when: someone shares a store on such a mount. Did you ask for it: no. Options: **(a) the entry says so (recommended)** / (b) look for the cause of the lost `set` first (not traced; two hosts and a file of one column), in 0.2.11. Your words it touches: none.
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
- **Calls to confirm from 0.2.8 (released 2026-12-24; no answer needed unless you would reverse one):**
  - (1) 0.2.7 had slowed sets through a server beside a program that writes the file directly (24,000 a second to 200 at 100 MB), and its notes did not say so: it was found after that release. 0.2.8 ends it and says it. 0.2.7 was also published before its last CI run had reported; that run was green.
  - (2) A `set` looks at no file any more, as TSVZ.py's. The price: a `#_write_ack_#` that another program writes straight to the file applies only once a request that reads has come upon it.
  - (3) The compare of what was read before uses two checksums (CRC-32 and CRC-32C) in place of BLAKE3: it is there to notice another program's write, not an attacker's; a miss needs both to agree by chance.
  - (4) Only a file, or a link to one, is a part of a store; a FIFO or a directory at the store's own name is an error. Writing to a loose `x.tsv` that is a link to `/dev/stdout` is that error too, where the rows went to a program before.
  - (5) A handler's rows with one empty cell more or less than the files after a failed read (a row of 0.2.8): not an issue, closed; every value is the same and the spec lets a reader do so.
  - (6) Deferred to 0.2.9, with its entry: a file copied over a served store at the moment a write lands can cost that write, as in 0.2.6 and 0.2.7.
  - (7) What 0.2.8 changes for a compressed store on an SMB mount was tried in a stand-in for such a mount (no row given twice), not yet on a real one; the entry says so.
  - (8) Reviews with fewer readers than the rule asks: two outside second opinions were out (their plans' limits).
  - (9) Rule slips, nothing in the repo or on a machine affected: heredocs, short foreground sleeps.
## Closed
- Closed rows, one line each, newest first: docs/progress-closed.md.
