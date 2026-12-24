# tsvz-rs 0.2.10: its rows as they stood at the release

Moved here word for word from docs/progress.md on 2026-12-24.

### tsvz-rs 0.2.10 (after 0.2.9)
- **An append spins at full CPU while a part is listed but cannot be opened** (a listing that a network mount keeps; shown with a stand-in, no real case known): 1.94 s of CPU in 2 s, 0.008 with a sleep of 10 ms. In 0.2.9 alone: 0.2.8 gave an error at once. State: one line, on feat/0210 (e5a1cc0, 2026-12-24) with two wordings; its tests passed in the review, CI's steps and the Mac are owed. From: 0.2.9's last review, 2026-12-24, not asked.
- **`scrub` and `clear` of a one-part store give up beside a program that keeps writing to it** ("the store kept changing", exit 1): a store of 20 MB with ten rows a second, or one of 200 MB with one a second, was never scrubbed (20 of 20; measured 2026-12-24, beside a `tsvz serve` with a direct writer too), so a nightly `scrub` there always failed. State: built (feat/0210, 6809fa3, 2026-12-24): once a write overtook the first read, the next is made under the file's lock, and other writers wait until the store is rewritten (at 200 MB up to 2 s, in `.gz` 4 s, in `.bz2` and `.xz` far longer: a deferral to 0.2.11, "Behind a `scrub` of a large ..."). Its first and final review is in and its mend taken: a damaged part is copied only while it is as it was read. In its re-review, the Mac runs; then CI's steps, chief's OK for the push. A delete never gave up. Files moved over the store's name faster than it is read stay as they are. From: 0.2.9's last fix, 2026-12-24, not asked.

