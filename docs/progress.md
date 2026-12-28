# tsvz-rs: progress

Open work lives here and nowhere else (RULES, "Long work: the progress file"). Edit rows in place, in the commit that changes the work.

## Goal
- 2026-11-05, for every cas tool: "we improve the cas scripts iteratively. feel free to add scope / tasks if when doing some work, you noticed some other thing that can be improved with cas scripts." (the user; no goal for this repo alone is written in the repo)
- The specs state the purpose in the design's own words, not the user's: "A fast, standalone implementation of tsvz-spec-v1 in Rust: a `tsvz` binary that does what TSVZ.py's `tsvz` does for spec stores, much faster and without Python, built on a library crate that other Rust programs can embed" (docs/superpowers/specs/2026-10-12-tsvz-rs-core-design.md, Intent, 2026-10-12).

## Open work

### tsvz-rs 0.2.14 (released 2026-12-27; what is left of it)
- **The Mac: done** 2026-12-27: `cargo test` 614 passed, none failed (the comparisons with TSVZ.py 5.32 among them), 62 uses by hand as they should. main's CI for its push (run 52123843981) is green in all seven jobs, macOS among them (two builds got no machine at first, "not acquired by Runner", and passed on the second attempt), and the release run made its four binaries. From: the release rule for a change that touches macOS.
- **Comparisons with TSVZ.py on 5,000 random stores in each of five modes** (`difftest.py --seeds 0:5000`): some 3,580 in all were run without one that differs. State: a run of the rest was cut by its time limit on 2026-12-27 before it wrote anything down; it is run on 0.2.15 instead, whose code takes this one's place, in small ranges that are each written down. From: the build of 0.2.14, not asked.

### tsvz-rs 0.2.15 (built 2026-12-27, feat/0215: the rows below; its review found that a write that fails, and a store of several parts without room, were handled worse than in 0.2.14: mended, with a main reviewer and fourteen readers; its second reading found a rewrite that never ended under the lock, in a rare case; a look from the top found that the file can grow by a copy for each row that lands meanwhile, and a smaller form that ends both: built (feat/0215 f70cfbe, 2026-12-27), its final review is in (2026-12-28, a main reviewer and nine readers of the whole branch): not as it stood; the reviewer's mend is on the branch (4bfed32: the first copy gets its place in one step, a part of the form is gone; `clear` no longer gives up beside a steady `>>`), tested by the reviewer; next a reading of that mend by a fresh reviewer and two readers; then the runs on real disks, CentOS 7 and the Mac, and the new figures of what a scrub beside `>>` can lose; with it the user's answer to Q28 (2026-12-27, "Refuse only where unsafe (Recommended)"): without room a rewrite is refused by type, on btrfs, ZFS, network mounts and a Mac, and written over elsewhere)
- **A rewrite that a kill cannot leave half done, as TSVZ.py has it since 5.31,** and with it a `scrub` that moves up the rows that `>>` appends meanwhile and so gets through beside a program that appends without a pause (two deferred entries; C1131's was a known limitation until C1603). State: built on feat/0215, reviewed, its last mend to be read. From: TSVZ 5.31's design and the reviews of 0.2.14, 2026-12-27, not asked.
- **The other deferred entries of docs/limitations.md for 0.2.15,** each with its plan there: `verify -q` says which checksum lines it did not check; a `clear` of a store of several parts deletes no key that was written since it read the store; from a Mac, a write to a full NFS share that is refused only at the close; a `scrub` in a user namespace that is refused says why. State: built on feat/0215, reviewed. From: the reviews of 0.2.14, 2026-12-27, not asked.
- **What TSVZ 5.33 changes in the specification or in what both tools share.** State: 5.33 is out (2026-12-27) and changes nothing in the specification; what tsvz-rs should have as well: the error of a `pop` from a file of one column that fails names the row, and `verify` in two looks at most. From: the rule that the two answer alike.
- **Small ones that 0.2.14 left out:** `tsvz set STORE ' ' v` writes a row that no read shows; a `#` line in bulk input; a Mac whose host name changes under a running server; code of the gzip reader that may go. State: not started, each to be looked up first. From: the readers of 0.2.13 and the build of 0.2.14, 2026-12-27, not asked.

### tsvz-rs 0.2.16 (after 0.2.15)
- **A `scrub` beside a program that appends in blocks drops half a line** (a deferred entry of docs/limitations.md that comes with 0.2.15; 0.2.14 and TSVZ.py the same): keep the half line behind the new content. State: not started. From: the review of 0.2.15, 2026-12-27, not asked.
- **What could go in the rewrite in place** (some 530 lines net in 0.2.15): line 1 as a member of its own, and the step that leaves undone deletions out of the first copy, which guards a power cut alone. State: not started; to be weighed. From: the same review.

### Standing rows
- **Deferred work** is in `docs/limitations.md` (entries of kind "deferred"); each names when it is revisited: six for 0.2.15 (its section above), and readers take no lock (TSVZ 5.3's read lock and gate), revisited when someone shares a file between tsvz-rs and another writer that rewrites it. The others there are known limitations, each with its approval.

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
- Decided and answered questions (Q4 to Q14 and the C numbers of 0.1.4 to 0.2.6), and the Calls to confirm of 0.2.2 to 0.2.12, are in docs/progress/questions-decided.md (moved there word for word on 2026-12-23). Q15 and Q16 of 0.2.9 and 0.2.10 were decided on 2026-12-24 too (C1251, C1252). Q17 of 0.2.12 was decided on 2026-12-25 (C1304). Q18 of 0.2.13 was decided on 2026-12-25 (C1427), and its entry on paths that are not UTF-8 (C1361). Q19 to Q23 of 0.2.14 were decided on 2026-12-27 (C1601 to C1603). Q24 to Q27 of 0.2.15 too (C1640). Q28 of 0.2.15 is answered (the user, 2026-12-27: "Refuse only where unsafe (Recommended)"). None is open.
- **Calls to confirm from 0.2.14 (released 2026-12-27; no answer needed unless you would reverse one):**
  - (1) `tsvz verify` exits 1 where a store holds damaged data, as you picked ("Exit 1 on damage (Recommended)"). A script that takes only 4 for bad must test for any code but 0.
  - (2) A nightly `scrub` of a store of several parts can exit 1 where it exited 0: where the parts have different access control lists or groups, or hold `md5`, `sha1` or `sha512` lines. It then writes nothing, and says which two parts differ. A part that 0.2.13 wrote can lack the others' list or group; README has the two commands.
  - (3) A compressed copy left beside numbered parts (`s.tsvz.gz` beside `s.tsvz.1`, with no `s.tsvz`) is read as the first part now, so old rows can come back: move it away before you upgrade.
  - (4) A `scrub` reads without holding others back, and gets through beside `>>`. So it meets the instant in which a row that `>>` writes is lost more often than 0.2.13, which often gave up first (29 rows in 14,357 scrubs beside up to 11,700 rows a second).
  - (5) `tsvz serve` stops once its store's folder was renamed, finishes what it has begun on a signal however long that takes, and has its socket in `/tmp`.
  - (6) Where the parts have an access control list, a `scrub` by a user outside their group rewrites the last of them in place: its older values go, also under `#_rotate_#` `keep`. 0.2.13 wrote a new part there that only that user could read.
  - (7) Decided by chief, not by you (C1601 to C1603), each with its entry and its undo in docs/limitations.md: checksum lines of other kinds are not checked, a new loose file whose first write fails stays empty, the strict reads of TSVZ.py 5.4 and older; the figures of what `>>` can lose; and that a killed `scrub` can leave a store whose reads miss rows is to end with 0.2.15.
  - (8) Security: who may read what a `scrub` writes goes by the parts' access control lists too, and a `.damaged-` copy is its owner's alone. Nobody asked for it by name.
  - (9) The security review was stopped twice by a filter of the review tool and was finished by the main session from the measurements of both reviewers. Reviews with fewer readers than the rule asks: three outside second opinions were out (their plans' limits).
  - (10) Agents' rule slips, nothing in the repo or on a machine affected: heredocs (some by the main session, into its own notes), `$(` inside double quotes, foreground waits, one build in a container that began during a hold on such runs.
- **Calls to confirm from 0.2.13 (released 2026-12-26; no answer needed unless you would reverse one):**
  - (1) If you ever scrubbed a store of several parts after an old part was removed or damaged, look for keys that should be gone: every version before could bring deleted ones back, with exit 0. The notes say so first.
  - (2) A copy of a served store's folder is a store of its own now. Up to 0.2.12 its commands went to the original's server, a `clear` too. While a served store's folder is moved, commands on the moved one still go to that server: 0.2.14 is to end it (a deferred entry).
  - (3) A `scrub` copies the whole part before it rewrites one with a wrong checksum or with bytes that are not UTF-8, and fails where it cannot make that copy. Nothing removes the copies: a nightly `scrub` of such a store leaves one each time. The copy of a part with an access control list is its owner's alone.
  - (4) A read that a `scrub` or `clear` overtakes is made again, ten times in all (three before), then exits 1. It could give old or missing rows with exit 0.
  - (5) After a `scrub` of several parts, group and others can read the rows only where they could read every part that these came from. This and the copies that are closed are security mends that nobody asked for by name.
  - (6) Decided by chief, not by you: a store whose path is not UTF-8 cannot be used (C1361; to undo: "tsvz-rs must open a store whatever bytes its path has"), three entries on other tools beside a `scrub` (C1427; to undo: "tsvz-rs Q18 again"), and a damaged `.zst` header that asks for a large window (C1304). The condition of C1427 was measured: a `scrub` beside `>>` gives up as often as in 0.2.12, within chance; 0.2.12 lost 25 rows there, 0.2.13 none.
  - (7) Small changes that a script can meet: `clear` of a loose file that is not there reports "rewritten" with `-v`; `tsvz serve` raises its limit of open files to the hard one.
  - (8) Nine entries of docs/limitations.md are deferrals for 0.2.14.
  - (9) Reviews with fewer readers than the rule asks: one outside second opinion was out (its plan's limit).
  - (10) Agents' rule slips, nothing in the repo or on a machine affected: foreground waits, `$(` inside double quotes, heredocs, containers outside the queue.
## Closed
- Closed rows, one line each, newest first: docs/progress-closed.md.
