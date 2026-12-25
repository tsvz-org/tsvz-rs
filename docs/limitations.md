# Limitations

Approved known limitations and deferrals. Reviewers: read this first, and don't raise these again.

### Rust readers take no lock, so they can see a TSVZ 5.3 rewrite part way
- Kind: deferred
- What the operator sees: TSVZ.py 5.3 readers of a `.tsv`-family file take a shared lock while they read (byte 0 of
  an open file description lock on Linux, `flock` `LOCK_SH` on macOS), so a rewrite under the file lock is waited
  out. tsvz-rs readers take none: like TSVZ.py 5.2, they can read another process's
  in-place rewrite part way, and a delete made in that moment can be lost. Compatibility needs nothing on Linux:
  tsvz-rs's whole-file write lock conflicts with every 5.3 lock (its appends now also wait for Python readers,
  since byte 0 is inside its whole-file lock: slower, not wrong). On macOS tsvz-rs takes `flock` as 5.3 does (since
  0.2.0), which also excludes 5.2's `lockf` (TSVZ's macOS CI job checked it, 2026-11-04), so it holds there too.
- Why: tsvz-rs follows TSVZ.py; the change is a lock-layer change of its own:
  - Readers would take READ: byte 0 shared on Linux, through the gate (byte 2 shared, let go of once byte 0 is held);
    `flock` `LOCK_SH` on macOS, except on a file this thread holds the write lock on (it would wait for itself).
  - `maint.rs` rewrites would take byte 1, the gate (byte 2), then the whole file; appends would move to byte 1, so
    they do not wait for Python readers.
  - Tests: extend `tests/interop.rs` with "a Python READ waits for a Rust rewrite" and "a Rust reader waits for a
    Python rewrite".
- Revisit when: someone shares a file between tsvz-rs and another writer that rewrites it.
- Approved: 2026-11-04, the user chose "Deferred in tsvz-rs (Recommended)".

### Where neither file lock exists, a multi-threaded process can lose its write lock for a moment
- Kind: known limitation
- What the operator sees: tsvz-rs takes TSVZ.py's write lock, an open file description lock on Linux and `flock` on
  macOS. Where the kernel or file system refuses it (Linux before 3.15 without the backport, which is CentOS 7.0 to
  7.4, outside the targets, answering `EINVAL`; or a mount that refuses `flock` on macOS, answering `ENOTSUP`,
  `EOPNOTSUPP` or `EINVAL`; any other error fails the write, as in TSVZ.py), the lock is a classic POSIX lock, as
  TSVZ.py's own fallback (`lockf`) is, and the process loses it when any of its threads closes another descriptor of
  that file. A program that reads a store in one thread while it appends in another can then lose the lock for a
  moment, and a TSVZ.py writer appending at that moment can interleave with it, so a record could be lost. `tsvz serve`
  reads only once its writer is done, and a single command (`tsvz set`, `scrub`) opens no other descriptor of a file it
  holds locked.
- Why: 0.1.x kept every descriptor of a locked file open until the lock was released (`tsvz::lock::Handle`, a
  process-wide table), because macOS took classic locks then. Once macOS takes `flock`, the table would guard only
  the cases above, for 278 code and 240 test lines (the net the removal took out: `src/` above each file's
  `mod tests {` counts as code, the rest of `src/` and `tests/` as tests; the question's estimate had been about 350
  and 225), a CI step and four fixes so far; 0.2.0 removed it.
- Revisit when: an operator shares a store with another writer on a system without either lock.
- Approved: 2026-11-17, the user's pick (relayed by chief): "Switch, accept it (Recommended)".

### On an older Linux client's cifs (SMB) mount, commands do not reach `tsvz serve`, and a read can fail beside an append
- Kind: known limitation
- What the operator sees: on a cifs mount from a Linux client older than 7.0 (measured: 6.1 and RHEL 8's 4.18; not
  7.0, nor a share mounted with `nobrl`, whose locks then exclude only the processes that use that mount), beside a
  running `tsvz serve` every routed command says `ignoring the pointer file: PATH: Permission denied (os error 13);
  using the files directly` and works on the files, `tsvz stop` fails with the same `Permission denied`, and a second
  `tsvz serve` is refused with `cannot take the pointer file: ... Permission denied`. TSVZ.py's commands before 5.21 do
  not go on with the files there: they fail (`[Errno 13] Permission denied`, exit 1). A command or a program that reads
  the files at the moment another process appends to the store can fail: `Permission denied`, the read incomplete (a
  command exits 1), whichever tool appends. And after a `scrub` of a store there, TSVZ.py's commands can exit 1 (`the
  last part kept changing`) until a tsvz-rs handler that has the store open ends.
- The way out: stop the handler with SIGTERM, or let `--x-idle-timeout` do it; run a read that failed again. Where one
  host alone uses the share, through one mount, mount it with `nobrl`: the locks then stay in that mount, and the
  handler is reached.
- Why: such a client turns a lock into one that keeps others from reading the bytes it covers: the `flock` a handler
  holds on its pointer file, and the append's (§18.6), which covers bytes every read reads (the whole file in tsvz-rs,
  byte 1 in TSVZ.py). A handler that locks a byte nobody reads was built for 0.2.6 and taken out: commands reached it,
  and its own reads could then fail beside an append. Measured on Samba 4.17 (2026-11-23).
- Revisit when: someone serves a store on such a mount, or the layout of the store's locks changes, in both tools.
- Approved: chief's decisions C1107 (a read beside an append) and C1115 (commands beside a handler), 2026-12-23, not
  the user's words. To undo, the user says: "move the lock so that a read on a Windows share never fails", or "make tsvz
  serve reachable on a Windows share mounted by an older Linux".

### On a Linux client's cifs (SMB) mount, programs that write a store at once can lose a row or be given one twice
- Kind: known limitation
- What the operator sees: such a client goes on for a second with the size it has of a file, under a lock too (measured
  on RHEL 8's 4.18 and Samba 4.19). Where several programs write one store there, a row can be written over another's, and
  two `pop`s can be given the same row: with 0.2.9 from two hosts in a plain store (43 of 91,800), no longer from one host in
  a compressed store (none of 42,000, where 0.2.7 gave 31). Where one host makes a file shorter (a `scrub`, a `clear`, a `pop`
  in a file of one column) while another appends, a gap of NUL bytes can stay in the file, which readers skip; a `set` made
  beside such a `pop` can be lost although it was answered (20 of 79,511; TSVZ.py can lose one too). A `set` or `pop` there
  can take up to 15 s. A `pop` beside other workers can fail with `Permission denied`: run it again. 0.2.6 gave 1,398 of
  3,000 rows twice. On
  NFS, from one host, no row was given twice, and none was lost but where a command that had waited for a minute was
  killed; two hosts were not tried.
- The way out: let one program write, or keep the store on a local disk or on NFS. A handler helps only where commands
  reach it (the entry above).
- Why: each step would have to ask the server for the file's size and bytes again. 0.2.7 asks for the file's end under the
  lock, which ended most of it.
- Revisit when: someone shares a store on such a mount.
- Approved: chief's decisions C1181, 2026-12-23, and C1251, 2026-12-24 (the lost `set` and the wait), not the user's words. To undo, the
  user says: "make stores safe on SMB mounts", or "look for the cause of the lost set". Asked for: no.

### A file copied over a served store at the moment a write lands can cost that write
- Kind: known limitation
- What the operator sees: `cp new.tsvz s.tsvz`, a copy that writes into the file (not `mv`), while programs write to the store.
  (1) A write made before the copy is done can be gone, though it was answered, as is all that was written before the copy began: of 400
  writes sent one at a time in the middle of a copy of 5 MB 60 were, at 50 MB 10 to 18 of 40 (0.2.8: 367 and 39), in a compressed store 87
  of 100; in a copy that comes slower, 32 KiB every 3 ms, 39 of 50 (0.2.8: 2 of 30, and all 30 copies lost lines).
  (2) A write can cut a line out of a copy that stands still for more than 10 ms part way. A local `cp` hardly ever does (1 of some 2,400
  copies; 0.2.8 damaged most of 5 and 50 MB); one from a network or a slow disk does all the time: at 10 MB a second in blocks of 256 KiB
  each write damaged the copy, as with 0.2.8.
- The way out: copy the new file beside the store, with the store's owner and mode, then `mv` it over the store:
  `cp -p s.tsvz s.tsvz.new && cp new.tsvz s.tsvz.new && mv s.tsvz.new s.tsvz`. Where the store is a link, give these commands the file
  it leads to: a `mv` onto a link replaces the link. With another owner, as after a plain `cp` and `mv` by root, a server that runs as
  its own user can no longer write: a `set` is still answered, and lost. (A `mv` from another file system is itself such a copy.) Or
  stop the programs that write for as long as the copy takes.
- Why: the copy takes no lock. An append waits where the file ends in the middle of a line; it cannot tell a copy that has written nothing
  yet, or whole lines by chance, from a store that is as it should be. The end of a compressed file is not looked at.
- Revisit when: someone loses rows this way.
- Approved: chief's decision C1213, 2026-12-24, not the user's words. To undo, the user says: "wait longer behind a torn end, for the copy that
  stands still".

### A `pop` or `popitem` through a handler can lose its row when a process is killed at the wrong moment
- Kind: known limitation
- What the operator sees: the handler deletes the row, then writes its answer, the row's only copy. (1) The handler
  is killed (SIGKILL, out of memory) after the deletion is written and before the answer is: the command exits 1
  (`lost the handler`), naming no row, and the row is gone. (2) The client is killed after the answer was written and
  before it used it: the row is gone. Where the answer cannot be written, the handler puts the row back with
  `setdefault`; where a row written for its key since stays in its place, or the put-back cannot be written, the row
  taken is printed on `serve`'s standard error. (3) On the files, without a handler, the command is killed, or cut by a
  Ctrl-C, after it deleted the row and before it printed it (from 0.2.7 on it deletes first, so that no two commands are
  given the same row).
- The way out, where one program takes the rows: `get` the row, use it, then `delete` it.
- Why: a program killed just after its `pop` has lost the row too, so a kill can always cost one. A client's
  acknowledgement was measured (2026-12-23, prototypes for TSVZ 5.21): it needs a new exchange in both tools, helps
  new clients only, and gives some rows twice.
- Revisit when: someone runs a job queue on `pop` and loses a row to a kill.
- Approved: chief's decisions C1092 and C1172 (on the files), 2026-12-23, not the user's words. To undo, the user says:
  "a pop through tsvz serve must never lose its row to a kill".

### A `delete` made while a popped row is put back is undone
- Kind: known limitation
- What the operator sees: a `pop` or `popitem` whose answer the handler cannot write, or whose row the command cannot
  print (with a handler or on the files), gets its row put back. A `delete` or `clear` of that key made between the pop
  and the put-back is not kept: the row comes back.
- Why: the put-back is a `setdefault`, which keeps a row written since but cannot tell a key deleted since from the one
  the pop itself deleted.
- Revisit when: someone meets it. The plan until 0.2.5 was the client's acknowledgement (the entry above), which would
  have left no put-back.
- Approved: chief's decisions C1106 and C1172 (on the files), 2026-12-23, not the user's words. To undo, the user says:
  "a delete must hold while a popped row is put back".

### A `scrub` killed while it rewrites a part in place can leave a store whose reads miss rows
- Kind: known limitation
- What the operator sees: after a SIGKILL, an out-of-memory kill or a power cut in the middle of a `scrub`, a part can be
  half rewritten: the new bytes, then the rest of the old ones. In a store of several parts with no free number between
  them (1, 2, 3) a read can then miss rows, says only `ignored N uncommitted bytes`, and exits 0 (5 of 6 kills of a
  store of 250,001 rows: about a tenth of them missing). A store of one part kept every value in 30 kills, though 6 were
  half rewritten; another shape could lose rows. Parts with a free number between them (10, 20, 30) are never rewritten
  in place. A `clear` cut before it was done leaves the rows there. The same whether a handler or the command scrubs.
- The way out: the scrub's whole new content lies beside the part, in `PART.scrub-<time>-<pid>-<n>.<ext>`, a store of its
  own that `tsvz read` shows. Stop the programs that write to the store and put that content in the part's place, with
  the part's owner and mode. The copy is never compressed: for a compressed part compress it first (`zstd < COPY > PART`),
  or the store reads as empty there. A `scrub` of a store of one part on a full disk warns that it writes no such copy.
  And give `tsvz serve` time before a SIGKILL (systemd's `TimeoutStopSec`).
- Why: a rewrite in place is not crash-atomic (§19.8), and a file put in the part's place by a rename would lose what
  other writers append to the old one. TSVZ.py has the same limit.
- Revisit when: somebody's store is cut this way, or the specification gets a mark that says a part is being rewritten.
- Approved: chief's decision C1131, 2026-12-23, not the user's words. To undo, the user says: "a read must fail when a
  scrub was cut".

### A `.bz2` or `.zst` store that there is no memory to read is taken for damaged
- Kind: deferred
- What the operator sees: under a tight `ulimit -v` a healthy `.zst` store with a very large window (128 MB, as `zstd --ultra -22` makes it) counts as
  damaged: `len` says 0, and a `scrub` leaves it without its rows, both with exit 0; the scrub keeps the old bytes in a `.damaged-` copy. A `.bz2` store
  reads as empty at some limits between 3 and 12 MB; no `scrub` of one lost a row. 0.2.10 and before do the same. A store that tsvz wrote itself lost
  nothing at 5 to 24 MB.
- The way out: run it with more memory. After such a `scrub`, the `.damaged-` copy holds the store.
- Why: a decoder without memory and a damaged member came out as one answer. In `.xz` the program ends instead, from 0.2.11 on
  (`no memory for an .xz decoder`, `Aborted`, exit 134; `tsvz serve` too).
- Revisit when: 0.2.12, which is to make it an ordinary read error (exit 1, the store untouched, a server goes on) in all three.
- Noted: 2026-12-24, found by the review of 0.2.11; a deferral, not asked.

### An `.xz` encoder that gets no memory is reported as `this tsvz cannot read xz parts`
- Kind: deferred
- What the operator sees: where the machine has no memory left to give, a `scrub` or a large write of an `.xz` store ends with
  `this tsvz cannot read xz parts`, exit 1, though it can. The store is as it was. 0.2.10 and before do the same.
- The way out: give it more memory, or run it when more is free.
- Why: a member that could not be compressed and a codec that this build does not have come out as the same answer.
- Revisit when: 0.2.12.
- Noted: 2026-12-24, found by the review of 0.2.11 (read, not run); a deferral, not asked.

### A `scrub` or `clear` beside a program whose writes no lock holds back can give up, or lose a row
- Kind: known limitation
- What the operator sees: no lock holds back a program that takes none (`>>`), nor, on a cifs (SMB) mount of a Linux client before 7.0,
  any program while a `scrub` or `clear` reads. Where such a write comes during each of three reads of a one-part store or a loose file,
  both exit 1 (`the store kept changing`) and rewrite nothing. A row that `>>` writes while the file is being rewritten is lost, and
  nothing says so (measured: 1 of 59 rows in one of two runs, scrubs in a loop at 20 MB; 0.2.9 the same).
- The way out: write with `tsvz set` or `append`; on such a mount, or with `>>`, stop the writers for the scrub.
- Why: a rewrite in place cannot see an append that takes no lock.
- Revisit when: somebody's nightly `scrub` fails this way, or loses a row.
- Approved: chief's decision C1252, 2026-12-24, not the user's words. To undo, the user says: "no entry for it".

### A loose scrub does not follow a TSVZ.py reader given a one-column header for a multi-column file
- Kind: known limitation
- What the operator sees: a TSVZ.py program that reads a multi-column loose file through a header of one cell (or
  through a header line 1 does not hold, when the first keyed line after line 1 is a key alone) can, after a scrub,
  lose the keys the command line reads as deleted. Measured on random files: 3,112 of 4,129 such files read
  otherwise given line 1's header, and 10,274 of 13,494 given another; 0.2.3 changed 3,206 and 10,294, and TSVZ.py's
  own scrub changes them too.
- Why: that reader reads every key ever written as a row, so following it would let the scrub remove nothing (a
  399,981-line queue file stayed 399,981 lines). Only the line that sets its column count stays.
- Revisit when: someone reads a loose file that way.
- Approved: chief's decision C250, 2026-11-25 (not the user's words; the user may reverse it: "leave the
  one-column-header reader an open finding").

### A loose scrub does not follow a strict TSVZ.py reader told its own column count or defaults, or a last-line read
- Kind: known limitation
- What the operator sees: a strict TSVZ.py reader given its own column count or its own defaults, or a
  `lastLineOnly` read, can read a scrubbed loose file otherwise. Measured on random files: with its own column count
  12.7% (0.2.3 15.6%, TSVZ.py's own scrub 11.9%), with its own defaults 5.2% (0.2.3 10.3%, TSVZ.py 6.1%), a
  `lastLineOnly` read 20.8% (0.2.3 23.4%, TSVZ.py 25.1%).
- Why: each column count would be a reader of its own for the scrub to follow, and a last-line read is positional,
  so following them leaves little to remove.
- Revisit when: a user of such a reader appears.
- Approved: chief's decision C251, 2026-11-25 (not the user's words; the user may reverse it: "leave the
  strict-reader scrub cases open findings").
