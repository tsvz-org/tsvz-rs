# tsvz-rs 0.2.12: its rows as they stood at the release

Moved here word for word from docs/progress.md on 2026-12-24, the day 0.2.12 was released.

### tsvz-rs 0.2.12 (after 0.2.11)
- **Where there is no memory to read a compressed store (a tight `ulimit -v`), that is an ordinary error:** exit 1, the store untouched, `tsvz serve` goes on. 0.2.11 ends the program for `.xz`; a `.bz2` store, and a `.zst` one with a very large window, is still taken for damaged (0.2.10 did so for all three). State: built and reviewed (feat/0212 5a83137, 2026-12-24): with it any window that `zstd` and `xz` make is read (a healthy `.zst` store with one over 128 MiB counted as damaged too); its mend in re-review, the workflow's steps and the Mac run. Entry: "A `.bz2` or `.zst` store that there is no memory to read is taken for damaged". From: the reviews of 0.2.11, 2026-12-24, a deferral, not asked.
- **An encoder that gets no memory says the wrong thing:** `this tsvz cannot read xz parts`, or the program aborts (exit 134, seen for `.xz` and `.bz2`; the entry names exit 1 alone). State: built with it. Entry: "An `.xz` encoder that gets no memory is reported as `this tsvz cannot read xz parts`". From: the same reviews, a deferral, not asked.
- **At one of 71 limits between 3 and 12 MB of address space 0.2.11 ended with a segmentation fault,** where 0.2.10 did not; at 15 of them no program starts at all. State: looked at with it: the fault is the system's program loader's, and 0.2.10 meets it too, at other limits. From: the second re-review of 0.2.11, 2026-12-24, not asked.
- **One `scrub` says two or three times that a line holds zero bytes.** In 0.2.10 too. State: built with it. From: the run of 0.2.11 on the Mac, 2026-12-24, not asked.

