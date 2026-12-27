# Limitations

Approved known limitations and deferrals. Reviewers: read this first, and don't raise these again.

### Rust readers take no lock, so they can see a TSVZ 5.3 rewrite part way
- Kind: deferred
- What the operator sees: TSVZ.py 5.3 readers of a `.tsv`-family file take a shared lock while they read (byte 0 of
  an open file description lock on Linux, `flock` `LOCK_SH` on macOS), so a rewrite under the file lock is waited
  out. tsvz-rs readers take none: like TSVZ.py 5.2, they can read another process's
  in-place rewrite part way, and a delete made in that moment can be lost. (Since 0.2.13 a read that a rewrite overtook
  is made again, ten reads in all. What is left is a read that begins once a rewrite has begun to write and ends before it cuts
  the file, or before it is done where the new content is no shorter: nothing that the read looks at changes meanwhile. That is
  microseconds on a local disk, and longer where the write is held up.) Compatibility needs nothing on Linux:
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

### A new loose file whose first write fails stays, empty
- Kind: known limitation
- What the operator sees: `tsvz set new.tsv a 1` on a full disk or past a file-size limit exits 1, and an empty `new.tsv` is there. The next
  `set` writes its row on line 1, which a program that reads the file with a header takes for the header.
- The way out: remove the empty file first.
- Why: TSVZ.py leaves one too (run, 2026-12-27). To remove it can cost another program a row: one that opened the file meanwhile and waits for
  its lock writes into a file that has no name any more, and TSVZ.py's append does not look at that. An empty file that is there gets its
  first row on line 1 from TSVZ.py as well.
- Revisit when: TSVZ.py's append looks, once it has the lock, whether the name still leads to its file; or somebody's row was taken for a
  header.
- Noted: 2026-12-25, found by a second reading of 0.2.12.
- Approved: chief's decision C1601, 2026-12-27, not the user's words. To undo, the user says: "tsvz-rs Q20 again".

### A loose `scrub` does not follow the strict library reads of TSVZ.py 5.4 and older
- Kind: known limitation
- What the operator sees: a program that reads a loose file with such a read (`readTSV`, `readTabularFile`: strict unless told otherwise) can
  lose a key at a `scrub`: with the lines `x<TAB>0`, `b<TAB>1`, `a<TAB>1`, `a<TAB>1<TAB>`, the key `a` is gone for it afterwards. Of
  40,000 random files of up to 7 lines, 1,125 read otherwise for 3.39 and for 5.4 after a scrub; none did for 5.5 or 5.28, nor in a
  read that is not strict.
- The way out: read with TSVZ.py 5.5 or newer.
- Why: such a read leaves out a row that is not as wide as its file; the scrub keeps the rows that the reads of 5.5 and newer take. It would be
  two readers more for each scrub to follow, for versions that get no fixes any more.
- Revisit when: someone reads loose files with TSVZ.py 5.4 or older that tsvz-rs scrubs.
- Noted: 2026-12-25, found by a second reading of 0.2.12.
- Approved: chief's decision C1601, 2026-12-27, not the user's words. To undo, the user says: "tsvz-rs Q21 again".

### Checksum lines of kinds that the specification does not name are not checked
- Kind: known limitation
- What the operator sees: on a store with `md5`, `sha1` or `sha512` checksum lines (or of any kind but `crc32`, `crc32c`, `sha256` and
  `blake3`), `tsvz verify` warns that they are not verified and exits 0, also where one does not match; TSVZ.py checks them and exits 4. A
  `scrub` drops such lines: one of a store of one part first copies it to `PART.damaged-<time>`; one of several parts refuses them where
  they are before the newest part.
- The way out: check such a store with TSVZ.py, before a `scrub` too.
- Why: tsvz-rs checks the four kinds that the specification names. The others are TSVZ.py's own, and neither tool writes such lines.
- Revisit when: somebody uses such lines with tsvz-rs.
- Approved: chief's decision C1601, 2026-12-27, not the user's words. To undo, the user says: "tsvz-rs Q19 again".

### `verify -q` says nothing of checksum lines that it did not check
- Kind: deferred
- What the operator sees: `tsvz verify -q` exits 0 without a word on a store whose `md5`, `sha1` or `sha512` lines it did not check.
- Why: `-q` drops warnings.
- Revisit when: 0.2.15: say it under `-q` too.
- Noted: 2026-12-27, found by the review of 0.2.14; a deferral, not asked.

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

### A `pop` or `popitem` can lose its row to a kill, and a row that is put back can undo a `delete`
- Kind: known limitation
- What the operator sees: the row is deleted first and answered or printed then, so that no two commands are given the same
  row. (1) A handler that is killed (SIGKILL, out of memory) between the two has lost it: the command exits 1 (`lost the
  handler`), naming no row. So has a client that is killed before it used the answer, and on the files a command that is
  killed, or cut by a Ctrl-C, before it printed the row. (2) A row whose answer the handler cannot write, or that the
  command cannot print, is put back with `setdefault`. A row written for its key since stays in its place, and the row
  taken is then printed on standard error (`serve`'s, where a handler could not write its answer), as it is where the
  put-back cannot be written; but a `delete` or `clear` of
  that key made in between is undone: the row comes back.
- The way out, where one program takes the rows: `get` the row, use it, then `delete` it.
- Why: a program killed just after its `pop` has lost the row too, so a kill can always cost one. A client's
  acknowledgement was measured (2026-12-23, prototypes for TSVZ 5.21): it needs a new exchange in both tools, helps
  new clients only, and gives some rows twice. And the put-back cannot tell a key deleted since from the one that the pop
  itself deleted.
- Revisit when: someone runs a job queue on `pop` and loses a row to a kill, or misses such a `delete`.
- Approved: chief's decisions C1092, C1106 and C1172 (on the files), 2026-12-23, not the user's words. To undo, the user
  says: "a pop through tsvz serve must never lose its row to a kill", or "a delete must hold while a popped row is put
  back".

### A `scrub` killed while it rewrites a part in place can leave a store whose reads miss rows
- Kind: deferred
- What the operator sees: after a SIGKILL, an out-of-memory kill or a power cut in the middle of a `scrub`, a part can be
  half rewritten: the new bytes, then the rest of the old ones. In a store of several parts that is compacted in place a
  read can then miss rows, says only `ignored N uncommitted bytes`, and exits 0 (5 of 6 kills of a store of 250,001 rows:
  about a tenth of them missing). Such a store is compacted in place where no number is free between its parts (1, 2, 3),
  and, with free numbers (10, 20, 30), where no new part can be had: on a file system without hard links, and in a `scrub`
  by a user outside the group of the parts before the newest, where those have an access control list. A store of one part
  kept every value in 30 kills, though 6 were half rewritten; another shape could lose rows. A `clear` cut before it was
  done leaves the rows there. The same whether a handler or the command scrubs.
- The way out: the scrub's whole new content lies beside the part, in `PART.scrub-<time>-<pid>-<n>.<ext>`, a store of its
  own that `tsvz read` shows. Take it only where rows are missing: a `scrub` that was cut before it came to the part, by a
  Ctrl-C too, leaves the part whole and that copy beside it, and rows written since the scrub began to read are not in it.
  Stop the programs that write to the store and put that content in the part's place, with
  the part's owner and mode. The copy is never compressed: for a compressed part compress it first (`zstd < COPY > PART`),
  or the store reads as empty there. A `scrub` of a store of one part on a full disk, or in a directory that takes no file from
  its user, warns that it writes no such copy (one that has to keep a `.damaged-` copy fails there instead).
  And give `tsvz serve` time before a SIGKILL (systemd's `TimeoutStopSec`).
- Why: a rewrite in place is not crash-atomic (§19.8), and a file put in the part's place by a rename would lose what
  other writers append to the old one. TSVZ.py had the same limit up to 5.30; since 5.31 it writes the new
  content behind the old one first (§19.8), which tsvz-rs does not do yet.
- Revisit when: 0.2.15: take that way of rewriting over from TSVZ.py.
- Was a known limitation: chief's decision C1131, 2026-12-23, not the user's words (to undo it then: "a read must fail
  when a scrub was cut"), widened by a directory that takes no file, and the way out with its warning, by chief's decision
  C1427, 2026-12-25 (to undo then: "tsvz-rs Q18 again"), until C1603, 2026-12-27, chief's decision, not the user's words;
  to undo: "tsvz-rs Q23 again".

### A `clear` of a store of several parts deletes a new value of an old key that comes while it reads
- Kind: deferred
- What the operator sees: a store of several parts holds `k`; a `tsvz set STORE k new` answers 0 while a `clear` of the store reads it,
  and after the `clear` `k` is gone. A row of a key that the store did not hold stays. 0.2.13 does the same. A `clear` of a store of
  one part that is not a loose file keeps the new value (since 0.2.14).
- The way out: set the value again after the `clear`, or let no program write while it runs.
- Why: such a `clear` appends a deletion for each key that it read, behind whatever was appended meanwhile.
- Revisit when: 0.2.15: delete no key that was written since the `clear` read the store.
- Noted: 2026-12-27, found by the review of 0.2.14; a deferral, not asked.

### A `scrub` beside a program that appends with `>>` without a pause gives up
- Kind: deferred
- What the operator sees: exit 1, `the store kept changing`, and nothing is rewritten, as long as a program appends to the store with
  `>>` without a pause (0.2.14: 146 of 152 tries; TSVZ.py 5.32: none).
- The way out: stop that program for the `scrub`, or have it write with `tsvz set` or `append`, which wait for the rewrite.
- Why: a row that comes while the new content is written has the old content put back and the store read again. TSVZ.py moves such rows up
  behind the new content and then cuts.
- Revisit when: 0.2.15: move the late rows up and then cut, as TSVZ.py does, together with the crash-safe rewrite (the entry "A `scrub`
  killed while it rewrites a part in place", C1131).
- Noted: 2026-12-27, found by the review of 0.2.14; a deferral, not asked.

### From a Mac, a write to a full or over-quota NFS share can be answered and never stored
- Kind: deferred
- What the operator sees: `set`, `append` or `delete` exits 0 though the server refused the bytes as the file was closed; a `pop` prints a
  row that stays in the store, or loses one whose output went to a file on such a share. (On Linux such a write fails since 0.2.14.)
- The way out: keep the store, and what a `pop` prints, on a local disk, or on a share with room.
- Why: macOS asks the file system for that answer only as the last descriptor of the open file goes. The lock is let go of by then, so
  that the write could not be taken back. (Not run on a Mac.)
- Revisit when: 0.2.15: try an fsync before the lock goes (not run).
- Noted: 2026-12-25, found by a second reading of 0.2.12; a deferral, not asked.

### In a user namespace, a `scrub` of several parts can fail with `Invalid argument`
- Kind: deferred
- What the operator sees: in a rootless container, say: the parts before the newest have one access control list that names a user or
  group with no number in the namespace; a `scrub` that writes a new part exits 1, `Invalid argument (os error 22)`, and writes nothing. 0.2.13, which
  did not look at lists, went through. (Run with `unshare -U -r` in a container, 2026-12-27.)
- The way out: `scrub` outside the namespace, or take the lists away (`setfacl -b`).
- Why: such an entry reads back without a number, and a list with it cannot be set on the part that is written.
- Revisit when: 0.2.15: refuse such a `scrub` in words that say this, one that compacts in place too.
- Noted: 2026-12-27, run for the review of 0.2.14; a deferral, not asked.

### A `scrub` or `clear` beside a program whose writes no lock holds back can give up, or lose a row
- Kind: known limitation
- What the operator sees: nothing holds back a program that takes no lock (`>>`). What it appends while a `scrub` or `clear` reads
  a store of one part stays (since 0.2.14; not for a `clear` of a loose file, below). What it appends while the file is rewritten
  stays, and counts as a try: where that happens three times, both exit 1 (`the store kept changing`) and rewrite nothing.
  A row that comes in the instant between the last look at the file's size and the cut is lost. That is 2 µs, as before 0.2.14
  (TSVZ.py 5.32: 3 µs): 29 rows in 14,357 scrubs beside 100 to 11,700 rows a second; beside 100 a second, reckoned from that
  instant, one row in some 5,000 scrubs that have something to cut. A `scrub` now gets to that instant more often than
  0.2.13's, which often gave up first. On macOS one that comes while a rewrite makes the file longer can be lost too. In a
  loose file a `clear`, and a `delete` where it has one column, count every row that comes while they read as a try, on a
  cifs (SMB) mount of a Linux client before 7.0 those of `tsvz set` too.
- The way out: write with `tsvz set` or `append`; on such a mount, or with `>>`, stop the writers for the scrub.
- Why: a rewrite in place cannot hold back an append that takes no lock.
- Revisit when: somebody's nightly `scrub` fails this way, or loses a row.
- Approved: chief's decision C1252, 2026-12-24, not the user's words. To undo, the user says: "no entry for it".
  Narrowed in what is lost, widened in what counts as a try: chief's decision C1427, 2026-12-25; to undo: "tsvz-rs Q18 again".
  The figures since 0.2.14 and that a `scrub` meets the instant more often: chief's decision C1602, 2026-12-27, not the user's
  words; to undo, the user says: "a scrub gives up as soon as it sees a writer without the lock".

### A `.zst` part whose damaged header asks for a large window ends a read where there is not that much memory
- Kind: known limitation
- What the operator sees: only under `ulimit -v`, strict overcommit, or on a machine whose memory and swap together are smaller
  than what the damaged header asks for (128 MiB to 2 GiB; on a 32-bit system to 1 GiB): a read stops there with `out of memory`
  and exit 1, and does not print the rest of that part; `scrub` exits 1 until it runs on a larger machine. The store is untouched.
  0.2.11 read on past such a part.
- Why: what the header asks for cannot be told from what a healthy store needs, and 0.2.11, which refused both, emptied healthy
  stores at a `scrub`. TSVZ.py 5.27 takes it for no memory too.
- Revisit when: somebody meets it.
- Approved: chief's decision C1304, 2026-12-25, not the user's words; the user is told. To undo, the user says: "read on past a part that
  asks for more memory than there is".

### A TSVZ.py reader given arguments of its own can read a scrubbed loose file otherwise
- Kind: known limitation
- What the operator sees: a TSVZ.py program that reads a loose file in one of these ways can, after a `scrub`, read other rows
  than before it. Measured on random files; TSVZ.py's own scrub changes such files too:
  - A header of one cell for a file of several columns, or one that line 1 does not hold where the first keyed line after
    line 1 is a key alone, loses the keys that the command line reads as deleted: 3,112 of 4,129 such files read otherwise
    given line 1's header, 10,274 of 13,494 given another.
  - A strict reader with its own column count reads 12.7% of the files otherwise (TSVZ.py's scrub: 11.9%), one with its own
    defaults 5.2% (6.1%), and a `lastLineOnly` read 20.8% (25.1%).
  - One that reads a file in its own encoding (`encoding='cp1252'`) can get a key's old value, a deleted key back, or lose a key: where
    two keys differ only in a no-break space at the end (`bob`, `bob<0xA0>`; in latin-1 also 0x85), and in a `.psv` file in cp932, GBK or
    Big5, some of whose characters hold the byte of `|`. Scrub such a file from Python: `TSVZ.scrubTabularFile('f.csv', encoding='cp1252')`;
    TSVZ.py's command has no option for it.
- Why: the first reads every key ever written as a row, so following it would let the scrub remove nothing (a 399,981-line
  queue file stayed 399,981 lines); only the line that sets its column count stays. Each column count would be a reader of
  its own to follow, and a last-line read goes by position.
- Revisit when: someone reads a loose file that way.
- Approved: chief's decisions C250 and C251, 2026-11-25 (not the user's words; the user may reverse them: "leave the
  one-column-header reader an open finding", "leave the strict-reader scrub cases open findings"). The one with an encoding of its own:
  chief's decision C1427, 2026-12-25; to undo: "tsvz-rs Q18 again".

### tsvz-rs cannot use a store whose path is not UTF-8
- Kind: known limitation
- What the operator sees: where the name of a file or folder in the path of a store, as it is given, is not UTF-8, every `tsvz` command
  exits 2 (`an argument is not valid UTF-8`) and writes nothing, and the library returns `Error::BadPath`. TSVZ.py opens such a store.
- The way out: use TSVZ.py, or rename. Where only the name of a folder is not UTF-8, run `tsvz` from inside it, with a path that does
  not name it.
- Why: paths are text throughout.
- Revisit when: someone has such a path.
- Approved: chief's decision C1361, 2026-12-25, not the user's words. To undo, the user says: "tsvz-rs must open a store whatever
  bytes its path has".
