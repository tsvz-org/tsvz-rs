# tsvz-rs 0.2.11: its rows as they stood at the release

Moved here word for word from docs/progress.md on 2026-12-24.

### tsvz-rs 0.2.11 (after 0.2.10)
- **Behind a `scrub` of a large `.bz2` or `.xz` store beside a busy writer, others wait for the compression:** its members could be compressed side by side. State: built (feat/0211 e3e8dc9, 2026-12-24); the second mend is in re-review, the workflow's steps and the Mac run on it. Entry: "Behind a `scrub` of a large `.bz2` or `.xz` store ...". From: the review of 0.2.10, 2026-12-24, a deferral, not asked.
- **A `scrub` of a store of several parts can copy a healthy part and call it damaged,** where only an earlier part is. State: built with it. Entry: "A `scrub` of a store of several parts can copy a healthy part and call it damaged". From: the re-review of 0.2.10, 2026-12-24, a deferral, not asked.
- **A message that comes through a server names the store twice** (`tsvz: s.tsvz: s.tsvz: scrub skipped: ...`), and README's "Upgrading to 0.2.10" lacks a line: several scrubs at once no longer leave copies of a store that is whole. State: built with it, two small ones. Where: src/cli/route.rs:240. From: the run on the Mac and the reading of the notes, 2026-12-24, not asked.

