# tsvz-rs: progress

Open work lives here and nowhere else (RULES, "Long work: the progress file"). Edit rows in place, in the commit that changes the work.

## Goal
- 2026-11-05, for every cas tool: "we improve the cas scripts iteratively. feel free to add scope / tasks if when doing some work, you noticed some other thing that can be improved with cas scripts." (the user; no goal for this repo alone is written in the repo)
- The specs state the purpose in the design's own words, not the user's: "A fast, standalone implementation of tsvz-spec-v1 in Rust: a `tsvz` binary that does what TSVZ.py's `tsvz` does for spec stores, much faster and without Python, built on a library crate that other Rust programs can embed" (docs/superpowers/specs/2026-10-12-tsvz-rs-core-design.md, Intent, 2026-10-12).

## Open work

### tsvz-rs 0.2.9 (after 0.2.8)
- **0.2.8 on a real SMB mount.** State: owed; tried in a stand-in for such a mount alone (no row given twice). If rows of a compressed store still come twice there, a change that was built and left out is next (the main session's kept notes). From: 0.2.8's reviews, 2026-12-23, not asked.
- **A file copied over a served store at the moment a write lands can cost that write,** and an append gives up after three tries where files are renamed over the store all the time. In 0.2.6 to 0.2.8. State: built on feat/029 (3bd47a6, 2026-12-24), reviewed, the edits taken (8a361d7), their re-review runs; the build found it worse than written: a write in the middle of the copy cuts lines out of the copy (321 of 400 at 5 MB with 0.2.8, none now), at the price of a wait beside a program that appends half lines without a pause. Where: `cut_torn_tail` and `append_batch` in src/write.rs: on an early end, look at the size again; nothing says why three tries. Entry: "A file copied over a served store at the moment a write lands can cost that write". From: 0.2.8's final review, 2026-12-23, a deferral, not asked.
- **Rows shorter than a loose file's others are written as they are:** `tsvz set F.tsv x NEW` in a file of three columns; strict readers leave the row out and give the key's old one. TSVZ.py pads them from 5.24 on, in every writer, to what the file's first lines say. State: built on feat/029 (3bd47a6, 2026-12-24), reviewed, the edits taken (8a361d7), their re-review runs. From: TSVZ 5.24's build, 2026-12-23, not asked.
- **A handler's `scrub` of a missing store answers `<path>: no such store`,** where the other requests say `no such store` alone, as the spec's 21.10.4 words it from TSVZ 5.24 on (a SHOULD: the conformance check warns). State: built on feat/029 (3bd47a6, 2026-12-24), reviewed, the edits taken (8a361d7), their re-review runs. From: TSVZ 5.24's final review, 2026-12-24, not asked.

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
- Decided and answered questions (Q4 to Q14 and the C numbers of 0.1.4 to 0.2.6), and the Calls to confirm of 0.2.2 to 0.2.7, are in docs/progress/questions-decided.md (moved there word for word on 2026-12-23). None is open.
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
