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
  microseconds on a local disk, and longer where the write is held up. Since TSVZ.py 5.31 and tsvz-rs 0.2.15 the file says every row at
  each step of a rewrite, so this is left beside older ones, and where a disk has no room for a second copy.) Compatibility needs nothing on Linux:
  tsvz-rs's write lock conflicts with every 5.3 lock (its appends now also wait for Python readers,
  since byte 0 is inside it: slower, not wrong). On macOS tsvz-rs takes `flock` as 5.3 does (since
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
  holds on its pointer file, and the append's (§18.6), which covers bytes every read reads (all of them in tsvz-rs,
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
  killed; from 0.2.18 on two hosts can write there too.
- The way out: let one program write, or keep the store on a local disk, or on NFS. A handler helps only where commands
  reach it (the entry above).
- Why: each step would have to ask the server for the file's size and bytes again. 0.2.7 asks for the file's end under the
  lock, which ended most of it.
- Revisit when: someone shares a store on such a mount.
- Approved: chief's decisions C1181, 2026-12-23, and C1251, 2026-12-24 (the lost `set` and the wait), not the user's words. To undo, the
  user says: "make stores safe on SMB mounts", or "look for the cause of the lost set". Asked for: no. The words on NFS: chief's decisions C1996 and, for what they say from 0.2.18 on, C2029, 2027-01-01; undo as before, or "the words on NFS as decided".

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
  killed, or cut by a Ctrl-C, before it printed the row (from 0.2.16 on a Ctrl-C while a `pop` takes its row out of a file of one column names the row). (2) A row whose answer the handler cannot write, or that the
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

### From a Mac, a write to a full or over-quota NFS share can be answered and never stored
- Kind: deferred
- What the operator sees: `set`, `append` or `delete` exits 0 though the server refused the bytes as the file was closed; a `pop` prints a
  row that stays in the store, or loses one whose output went to a file on such a share. Since 0.2.15 such a file is synced before
  that, which should make the write fail, as on Linux: not run on a Mac.
- The way out: keep the store, and what a `pop` prints, on a local disk, or on a share with room.
- Why: macOS asks the file system for that answer only as the last descriptor of the open file goes. The lock is let go of by then, so
  that the write could not be taken back.
- Revisit when: somebody can run it from a Mac on a full share; this entry ends where the write fails there.
- Noted: 2026-12-25, found by a second reading of 0.2.12; a deferral, not asked.

### A `scrub` or `clear` beside a program whose writes no lock holds back can give up, or lose a row
- Kind: known limitation
- What the operator sees: what a program that takes no lock (`>>`) appends while a `scrub` or `clear` reads
  a store of one part, or while a file is rewritten, stays (not what comes while a `clear` of a loose file reads, below). **On Linux, on a disk of the
  machine's own, one that opens the file for each row, as a shell does for each `>>`, loses next to nothing to the cut either (0.2.16):** the file is cut while
  nothing else has it open, and who opens it waits until it is. (A shell that a busy machine holds up with the file open can still meet the cut in a pause.)
  **What is lost,** of a program that keeps the file open (a logger, `done >> store`), or of any where something else has it open (a reader such as `tail -f`, a running `tsvz serve`,
  a `tsvz` that waits for the lock, as where several workers take jobs from one list), where it is another user's or on a network mount, where a program that embeds the
  library handles SIGURG itself, and on a Mac: a row that comes between the last look at the end of the file and the cut, some 1 to 3 µs on a local disk
  (without room for a copy: between that look and the write of a longer content), or, where a busy machine stops the
  `scrub` just there for some milliseconds, all that came then. The cut waits for a pause: until no row has come for a quarter to a
  half of the longest pause seen so far, or of the shorter of the last two where rows come singly (0.2.16; 4 ms at most), or for 2 to 4 ms where no such pause is known (0.2 to 0.4 ms in a
  plain loose file that is not on a network mount, as a shell writes within that). **Where none comes within
  1 s** (a program without a pause, and even rows from some 10,000 a second on) a plain store is not cut and no row is lost: the
  `scrub` exits 0, and the file stays longer, by about its own length, and once more with each `scrub` that is not cut either. What
  is left are lines that begin with `#_rewriting_#`, which every reader passes over. A compressed store has nothing that every reader
  passes over: it is cut all the same, and a row can be lost. Beside such a program others can wait up to 1 s longer for the lock.
  A plain job list gets longer so too, by about the list and 12 KB with each `popitem first`, `pop` or `delete` that is not cut (on a network share most of them beside a program that
  adds a job every 14 ms; in a model of one 300 jobs took 540 KB after 20 such calls, 0.2.15 15 MB, as it doubled the file), and is as short as its jobs again with the first that is. A `popitem` that is not cut leaves empty lines in the
  place of its job, which go with a `scrub` alone.

  A `pop`, `popitem` or `delete` in a list of one column is cut so too, and leaves what comes meanwhile, whole or not, behind what it writes (0.2.16): a block of `gzip -c >>` that comes
  in several pieces loses its jobs only where one of them comes in the instant of the cut. Beside a shell that adds jobs with `>>`
  or `gzip -c >>` one worker lost none of 30,400. Several workers hold the list open for each other, so that no shell can be kept waiting: beside one that adds a job every 6 ms
  four lost 5 of 76,000 (0.2.15: 7 of 76,000). `tsvz append` loses none. Of a line that a shell writes in two pieces (bash's `printf "\nJOB"`: the line
  end first) the first can go alone, and two jobs then stand on one line, seldom: with four workers 1 pair in 76,000 such jobs (0.2.15: 1 as well; 7 in 60,000 on another
  machine). On a share, a Mac or another user's file, where nothing tells whether a program is within the last line, that line is a job as it
  stands, as in 0.2.15: beside a program that writes each line in two halves, 1 ms apart, one worker lost 195 of 6,720 jobs so (0.2.15: 282 of 5,420), four 2,727 of 17,901
  (2,662 of 17,641). There a `pop`, `popitem` or `delete` also goes on where 0.2.15 gave up (exit 1), as a job had come meanwhile. On NFS
  (v3 and v4.1, CentOS 7, the shell on the same client, `echo JOB >>` and `printf "\nJOB" >>`, one worker and four) 10 of 3,684 jobs were lost, six of them as three joined pairs
  (0.2.15: 12 of 3,701, two pairs, and 6,402 calls refused); in another user's list beside `printf "\nJOB" >>` four workers lost 8 of 13,321 (0.2.15: 2 of 13,276, 54 calls refused). **On NFSv4.1 programs on a client can hang for minutes where several of them write to one store or take from one list,** some until that machine restarts (its lock can stay at the server, and hold up the other hosts), or end with `Bad file descriptor` or `Input/output error`.
  Seen with CentOS 7 (3.10.0-1160) and Rocky 8 (4.18.0-553), in every version, beside a writer on the file server and between two clients: the client's kernel gives a file back that the server had left to it (a delegation), and waits for a lock of its own. The way out: mount it as
  NFSv3 (none hung). Or `sysctl fs.leases-enable=0` on a Linux server, before the share is mounted: it leaves no file to a client then, and none hung in 123 runs of a minute, where 6 of 127 did with leases. But it takes the leases from every program of
  that host: `tsvz` on its own disks then cuts a file as on a share, what a killed program left at the end stays there, and a file server that uses them (Samba) loses its oplocks (chief's decision C2026, 2027-01-01, not the user's words; to undo: "find a cure for the hang"). In the instant of the cut (measured with TSVZ.py on CentOS 7: 0.1 ms for 8 KB, 1 ms for 10 MB)
  a program that opens the store without waiting (GNU `tar`, `gzip -c STORE`, `xz -c STORE`) is told `Resource temporarily unavailable`: run it again.

  A job that a script writes with two commands (`printf 'job ' >> jobs.tsv; date >> jobs.tsv`) can be taken half: a list's only job at any time before its line end, another where nobody has the list open. Of lists that workers
  kept empty one worker lost 25 of 832 such jobs and four 103 of 814, each given as two (0.2.16). The way out: one command for a job (`echo "job $(date)" >> jobs.tsv`), or `tsvz append`
  (chief's decision C1995, 2027-01-01, not the user's words). To undo, the user says: "tsvz waits for each last line as TSVZ.py does".

  The rows of a compressed block that such a program is writing in pieces (`gzip -c rows >> store`) are lost to an append, a `scrub` or a `clear` that comes between two of them:
  from 0.2.17 on only where a `tsvz serve` or a program that uses the library appends, where its program pauses for more than 1 s, on a network mount (NFS, SMB, Lustre), where no command waits, or in a compressed numbered part
  beside a plain file of the store's own name (`s.tsvz.7.gz` beside `s.tsvz`) or in a `.lzma` store (chief's decision C1995, 2027-01-01, not the user's words; to undo: "take the wait out of 0.2.17"), and where the block begins in the instant of the write (an entry of its own, below).
  So is a row that goes on in the next block of bgzip or pbzip2, which a command waits for from 0.2.18 on, 1 s at most (an entry of its own, below).

  0.2.16, on CentOS 7 beside a shell loop that appends without a pause: none of 1,000 `scrub`s lost a row and none left the file longer (0.2.15: 1 of 200, and on a quiet machine others waited 1 s), and beside
  `gzip -c >>` for each row, some 1,400 a second, none of 1,200 (0.2.15: 7 of 1,200).

  Measured on Linux, `scrub`s of a store of 8 KB or 1 MB beside `>>`, on a disk of the machine's own unless said
  (0.2.14 beside as many `scrub`s unless said; "longer": the file was not cut):

  | beside | 0.2.15 lost a row | 0.2.14 lost a row |
  |---|---|---|
  | what scripts and loggers write (bash loops, Python's logging, a test program that writes as they do: 1 to 20 rows at a time, 2 to 100 ms between) | 5 of 7,500 | 23; gave up in 1,635 |
  | single rows at an even pace, 1,000 a second, on one processor | 3 of 1,100 (10 longer) | none; gave up in 376 |
  | the same, 3,333 a second (8 KB) | none of 300 (104 longer) | none; gave up in 110 |
  | single rows at an even pace, 4,000 a second (1 MB), on 2 and 4 processors | 10 of 600 (2 longer) | none; gave up in all 600 |
  | the same, 10,000 a second (8 KB) | 41 of 600 (33 longer) | none; gave up in 598 |
  | a program without a pause, on 2 and 4 processors | 22 of 1,000 (72 longer; on 32 processors 22 of 30) | none; gave up in 999 |
  | `.gz`: in twos, or even, 1,000 to 3,000 a second | none of 1,000 | 3; gave up in 142 |
  | `.gz`: 10,000 a second; without a pause | 11 of 200; 4 of 40 | not measured |
  | NFS, the program on this host, 60 to 1,000 a second, `sync` and `async` | 5 of 1,800 | 34 of 1,000; gave up in 425 |
  | NFS, the program on another host (a second mount), 2 to 20 a second | 3 of 840 | 93; gave up in 40 |
  | the same, 100 a second | gives up in 40 of 40: exit 1, nothing changed | 30 of 40; gave up in 37 |

  **What another host appends to a store on NFS with `>>` can be lost at any time:** an NFS client writes an append where it last saw the end of
  the file, so that two hosts write over each other, whatever runs, and one that has just looked as a `scrub` cuts the file goes on
  behind zero bytes. Beside a script on the server that added 75 jobs a second to a list on NFSv4.1 four workers took 141 jobs and 31 were lost (0.2.15: 50 and 13). A `scrub` asks the server where the file ends before it puts anything behind that, and before the cut. Beside a
  program on another host that appends more than some 30 rows a second it gives up before it writes, exit 1.
  A `clear` does not give up for such a program.
  In a loose file a `clear` is tried again for a row that comes while it reads, on a
  cifs (SMB) mount of a Linux client before 7.0 also for one of `tsvz set`. A `scrub` or `clear` is also tried again for a line that is not
  whole. After three tries they exit 1 (`the store kept changing`) and rewrite nothing. A deletion (a key alone)
  that comes while a `clear` of a loose file writes is kept, and reads as a row there.
- The way out: write with `tsvz set` or `append`, from any host; on such a mount, or with `>>`, stop the writers for the scrub.
- Why: a rewrite in place can hold back only who opens the file (by a lease, which Linux gives while nobody else has it open), and NFS has no append that the server puts at the end.
- Revisit when: somebody's nightly `scrub` fails this way, or loses a row.
- Approved: chief's decision C1252, 2026-12-24, not the user's words. To undo, the user says: "no entry for it".
  Narrowed in what is lost, widened in what counts as a try: chief's decision C1427, 2026-12-25; to undo: "tsvz-rs Q18 again".
  The figures since 0.2.14 and that a `scrub` meets the instant more often: chief's decision C1602, 2026-12-27, not the user's
  words; to undo, the user says: "a scrub gives up as soon as it sees a writer without the lock". Narrowed in 0.2.15: a row that
  comes while the file is rewritten no longer counts as a try, and none of those is lost on macOS either (read, not run). Widened in 0.2.15: beside a program that
  never pauses a row can be lost where 0.2.14 gave up, and the deletion beside a `clear`: chief's decision C1640, 2026-12-27, not the
  user's words; to undo: "a scrub gives up as soon as it sees a writer without the lock". Chief's C1730 (2026-12-28) decided the figures of the cut
  as first built. Widened to even rows, 4,000 to 10,000 a second: chief's decision C1814, 2026-12-29, not the user's words; to undo: "both wait for a cut that
  knows an even stream and cuts right behind a row there". The cut built anew, its other figures, the file left longer and what another host appends: the main
  session's calls of 2026-12-28 and 2026-12-29, not the user's words.
  What 0.2.16 says of job lists, of an open last line, of NFS and of `tar` in the instant of a cut: chief's decision C1918, 2026-12-31, not the user's words; to undo: "0.2.16 gives up on a
  share where a job came meanwhile, as 0.2.15".

### One long pause can make a `scrub` wait 1 s and leave the file longer
- Kind: deferred
- What the operator sees: beside a program that keeps the file open, pauses once and then appends without a break, a `scrub` can hold the lock for up to 1 s and leave the file longer (4 of 40); no row of a plain store is lost by it.
- The way out: `tsvz append`, or `scrub` while that program is still.
- Why: the longest pause seen sets how long the cut waits, and what comes after it may never pause that long again.
- Revisit when: the next version.
- Noted: 2026-12-29.

### A command on a compressed file can lose a block that begins in the instant of its write
- Kind: known limitation
- What the operator sees: a `tsvz` command that appends looks for a block once more under the lock (0.2.18; not on a network mount, nor in an `.lzma` store, where no command waits). One that begins between that look
  and the write, some microseconds, is still cut in two: exit 0, and the rows of that block are gone. A command waits again for a block that has begun since three times at
  most, and then writes as 0.2.17 did: beside blocks that follow one another faster than it is done it can still cut one. Beside blocks of 20 to 600 rows in 2 to 20 pieces, 0 to 30 ms between the blocks, in
  `.tsvz.gz` and `.tsv.zst`, `set`s one after another lost 4,300 of 924,000 rows (0.2.17: 76,000 of 934,000), `popitem`s of one worker or four 10,200 of 1,850,000 (0.2.17: 184,000 of 1,833,000). Several `scrub`s of one
  store at once still lose more (10,455 of 1,132,000; 0.2.17: 46,594). A `clear` loses a block that begins while it reads, as in 0.2.17.
- The way out: `... | tsvz append s.tsvz.gz -`.
- Why: a program that takes no lock can begin at any moment, and a command that waited for each such block never ended beside one that writes without a pause.
- Revisit when: somebody loses a block so.
- Approved: chief's decision C2023, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "a command waits for each block".

### An append that finds the disk full as its rows go in once more can leave some of them
- Kind: known limitation
- What the operator sees: where a block of another program that ends within a line comes right before the write of a `tsvz append`, its first row goes on in that line, and all that it wrote goes in once more, behind an
  empty line (0.2.18). Where the disk is full just then, the command exits 1, though the rows behind its first are in the file.
- The way out: make room, and run the append again: `tsvz` reads rows that stand there twice as one. In a job list a worker may have taken such a job meanwhile, and it then comes again.
- Why: the rows that went in first stand in front of what other programs may have added since, so they cannot be cut off again.
- Revisit when: somebody is hit by it.
- Approved: chief's decision C2028, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "a failed append leaves nothing".

### A command beside bgzip before 1.17 or pbzip2 can cut a row in two
- Kind: known limitation (up to 0.2.17 a deferred entry, "An append between two blocks of bgzip, pbzip2 or pzstd cuts a row in two")
- What the operator sees: these programs end a block anywhere, also within a line, whose rest comes in the next one. A `tsvz` command that writes between the two ends the line there, exit 0: the row keeps a part of
  its value, or is gone, and its rest is a row that nobody wrote. From 0.2.18 on a command waits, on a disk of the host's own, for a block that ends a line, up to 1 s from when it began, and then writes as 0.2.17
  did at once; on a network mount (NFS, SMB, Lustre) no command waits. How much that helps
  hangs on how often a block comes, as one in some 50 ends a line, by chance (bgzip 1.16, rows of some 50 bytes, `set`s one after another): fed 20 MB a second 0 of 51 `set`s cut a row (0.2.17: 92 of 96), 10 MB
  3 of 55 (139 of 146), 1 MB 29 of 37 (187 of 196); pbzip2, whose blocks hold 900 KB, 9 of 12 (101 of 104). A `popitem`, `pop` or `setdefault` from a store that takes longer to read than the second cuts one as often as in 0.2.17. In a list
  of one column nothing is waited for, as in 0.2.17: its last line often has no end. bgzip from 1.17 on ends its blocks with a line; `gzip`, `zstd`, `xz` and pzstd write one block in pieces, which is waited for to its end.
- The way out: `... | tsvz append s.tsvz.gz -` in place of `... | bgzip -c >> s.tsvz.gz`.
- Why: nothing in the file tells when the line will end. Without the bound a command waited for as long as such a program wrote on: a `set` over 30 s, a `popitem` up to 86 s, and workers on a list for each other.
  TSVZ.py 5.38 and 5.39 have no bound there: their `append` waits until a block ends a line, or the program pauses for 1 s.
- Revisit when: somebody loses a row so.
- Approved: chief's decision C2022, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "wait until the line ends".

### A `scrub` beside a program that writes the line end first can drop that program's newest row
- Kind: deferred
- What the operator sees: in a compressed `.tsvz`, `.csvz`, `.nsvz` or `.psvz` store beside a program that writes the line end first (`printf '\nk\tv' | gzip -c >> store`), a `scrub` can leave
  out that program's newest row, exit 0: 2 of 12 in a shell (0.2.17: 6 of 12). Every version does.
- The way out: `... | tsvz append store -`, or end each line in the block that writes it (`printf 'k\tv\n'`).
- Why: in these stores a row is there once its line has ended, and here its end comes with the next block.
- Revisit when: the next version.
- Noted: 2027-01-01.

### On NFS a `scrub` of a store of several parts can leave out a row that another host wrote last into one of them
- Kind: deferred
- What the operator sees: the parts before the newest one are read without the lock, by what the client keeps of them. Where it reads such a part just as another host appends to it, it can have zero bytes for
  that row: the `scrub` warns of `uncommitted bytes`, leaves the row out and exits 0. The old part still holds it, unless `#_rotate_#` says `delete`. Run with a stand-in for such a client alone; every version
  does. A store of one part is compared under the lock (0.2.18).
- The way out: run the `scrub` on the host that writes, or on the file server.
- Why: nothing is locked there, and only a locked file is read past what the client keeps.
- Revisit when: the next version.
- Noted: 2027-01-01.

### On NFS `tsvz serve` can read a store of several parts whole under its lock at a `popitem`
- Kind: deferred
- What the operator sees: a `pop`, `popitem` or `setdefault` that `tsvz serve` answers from a store of several parts on NFS reads all parts again while it holds the lock, so that other writers wait: the
  first one, and often the first after another program, or a `scrub`, wrote to the store (with 100 MB of text 0.8 to 1.1 s, 0.2.17: none; run with a stand-in for NFS). One that finds nothing to do reads them so too, without the lock.
  The handler built with glibc (`cargo install`) then also takes up to a third more memory than 0.2.17's (2,000,000 rows in two parts: 608 MiB for 559; 200,000 behind 50 clients: 71 MiB for 55); the static binary does not.
- The way out: keep such a store in one plain part.
- Why: what the handler followed of another program without the lock is not trusted under it, and the earlier parts cannot be compared, only read again.
- Revisit when: the next version.
- Noted: 2027-01-01.

### On NFS a `get` or a `read` can miss rows that another host added
- Kind: deferred
- What the operator sees: a client that read a page of the file as another host was appending to it can keep zero bytes where those rows are. Then `get` and `has` exit 3 (missing) while the row is in the file, and
  `read`, `keys` and `len` leave such rows out with exit status 0 (`ignored 7 uncommitted bytes after the last newline` can stand on standard error), until the file changes again or a command on that host writes to it.
  While a program on that host has the store open for writing (`exec >> store`) it stays so, also where that program writes nothing. `tsvz serve` does the same, and so does 0.2.17. `popitem`, `pop` and `setdefault` ask the server before they
  say that there is nothing to do (0.2.18). In a store that says `#_on_corruption_#` `stop` a read that meets such zero bytes ends with exit status 1, as in 0.2.17, and so can a `popitem`.
- The way out: let no program keep a store on NFS open for writing (`prog | tsvz append store -`). Or read on the file server.
- Why: a read goes by what the client keeps; only under the lock, and before such an answer, is the file read past its pages.
- Revisit when: the next version.
- Noted: 2027-01-01.

### Beside a program that appends in blocks a read can miss a row, or see one that nobody wrote, while a `scrub` cuts the file
- Kind: known limitation
- What the operator sees: where a block that comes as a `scrub` or `clear` cuts the file ends within a line, the piece that is there of that line reads as a row, or as the deletion of a
  key (`k1`, the beginning of `k12`), until the file is cut, some milliseconds: a `get` just then can exit 3 for a key that is there, and a kill just then leaves it so. Once the `scrub`
  has ended every row is as it was written. 0.2.15 and 0.2.16 do the same, and 0.2.15 could leave such a line for good.
- The way out: write whole lines (`stdbuf -oL`, `tsvz append -`), or stop the writer for the scrub.
- Why: a half line that stands there before the new content is written is hidden until the cut (`##`); one that comes while the file is cut is moved up with a line end behind it. A form that held such a
  piece back until the cut was built and taken out before 0.2.18: it took reads that missed a row from 76 of 32,000 to 10 of 27,000. It also wrote an old job back into a list begun anew with `>` during the cut, and after a
  kill during the cut a row that another program had just added could stay hidden for good.
- Revisit when: somebody is hit by it.
- Approved: chief's decision C2024, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "the cut hides the piece".

### A killed rewrite of a compressed file whose blocks end within a line can leave a piece of a row
- Kind: known limitation
- What the operator sees: pbzip2, pzstd and bgzip before 1.17 (or with `--binary`) end a block anywhere, also within a line. A `scrub` of such a file, or a `delete` or `pop` in one of a single column, that is killed
  while the new content goes over the old one, or before the file is cut, leaves one row too many: a piece of a row, as a row of its own (run with `.gz` alone: in a model of a store of 170 KB at nearly
  every place of a kill from there on). No row is missing, and the next `scrub` keeps the piece. 0.2.16 does the same. A file whose blocks hold whole lines, as `tsvz`, `gzip -c rows >>` and TSVZ.py
  write them, is not concerned.
- The way out: after such a kill delete the piece by hand. Or have `tsvz` write such a file anew first, by a `scrub` that is not killed: from then on its blocks hold whole lines.
- Why: what is left of the old content begins at a block, and there within a line. Only in a `.gz` file could something that ends that line stand in front of it, and there in front of each step of the write;
  in the other three it reads as damage.
- Revisit when: somebody has such a row.
- Approved: chief's decision C2025, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "a kill leaves no piece of a row".

### What a killed program left at the end of a file can stay there
- Kind: known limitation
- What the operator sees: half a line in a store stays through a `scrub`, or a `clear` of a store of one part, reads warn of it, and the row that the next `>>` appends is joined to it: it is lost, and the half
  line's key gets a wrong value. Of a block that is cut short in a compressed list of one column no job is given: `popitem` and `pop` exit 3 for them and `delete` exits 0 and leaves
  them, while reads show them, until another program has appended, or a `scrub`. Both only where something else has the file open, or where that cannot be told (a share, a Mac, another
  user's file).
- The way out: `tsvz set` or `append` for half a line, `scrub` for a block.
- Why: it looks like a write that is under way, and only on a disk of the machine's own can Linux tell that nobody has the file open.
- Revisit when: somebody loses a row so.
- Approved: chief's decision C1919, 2026-12-31, not the user's words. The user did not ask for it. To undo, the user says: "a scrub cuts it off, whoever has the file open".

### A job list that is written with `>` while workers take from it loses jobs
- Kind: known limitation
- What the operator sees: a program that writes a list with `>` (`find ... > jobs.tsv &`) goes on where it was as each `pop`, `popitem` or `delete` rewrites the file: zero bytes stand within
  a line, and that line reads as another job. A job is lost, or one that nobody wrote is given, at many of the pops made while it writes. 0.2.15 and TSVZ.py 5.36 do it too.
- The way out: write the list with `>>`, or under another name and `mv` it there.
- Why: a program without `O_APPEND` writes at a place of its own, which a rewrite of the file does not move.
- Revisit when: somebody loses a job so.
- Approved: chief's decision C1919, 2026-12-31, not the user's words. The user did not ask for it. No undo is known.

### Beside a program that has a list open, a job that `>>` adds can be joined to a last line without its end
- Kind: known limitation
- What the operator sees: on Linux, on a local disk, a `popitem` leaves a last line that has no end to another program that has the list open, a `tail -f` too, and gives the job in front of it. What the next `>>` adds
  is joined to that line, and two jobs become one that nobody wrote: with lists written by `'\n'.join(jobs)` and a worker that puts a failed job back with `echo "$job" >> jobs.tsv`, in all of 96 lists beside a
  `tail -f`, in 1 of 96 without one (0.2.16, whose rule this is; 0.2.15 took that line first).
- The way out: end each line, a list's last one too (`echo "$job" >> jobs.tsv`), or add jobs with `tsvz append`.
- Why: a program that is within its line, and a finished list that somebody only reads, look the same.
- Revisit when: somebody loses a job so.
- Approved: chief's decision C1992, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "a last line is a job at once, as in 0.2.15".

### A `popitem first`, `pop KEY` or `delete` leaves a list's last line without its end
- Kind: known limitation
- What the operator sees: of a list whose last line has no end (`printf 'a\nb\nc' > jobs.tsv`) these take their job and leave that line as it is, also where nobody else has the list open. What the next `>>` adds
  is joined to it (`echo d >> jobs.tsv`: one job `cd`). 0.2.15 and 0.2.16 do the same; TSVZ.py gives the line its end.
- The way out: end each line, or add jobs with `tsvz append`.
- Why: a line without its end can be one that a script is still writing. A form that ended it once the list had been still for 30 ms was built and taken out (2027-01-01): it cut each job in two that a script
  writes with a pause of 0.2 s within (60 of 60; without it none).
- Revisit when: somebody is hit by it.
- Approved: chief's decision C1993, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "the line gets its end".

### Rows that `cp` or `>` writes into a file during its rewrite can be lost
- Kind: known limitation
- What the operator sees: a program that writes into a store or a loose file with `cp` or `>` in the milliseconds in which a `scrub` or `clear`, or a `delete` or `pop` in a file of one
  column, rewrites it can lose rows, exit 0 on both sides: 1 to 3 of 40 copies made over a store beside a `scrub` lost some, as in 0.2.15; and beside one `scrub` after the other a program that writes a
  row with `>` each 0.5 or 1 ms lost some 1,200 to 1,800 or 2,600 to 3,200 of 15,000 rows, as in 0.2.16.
- The way out: write with `>>`, or write another file and `mv` it there.
- Why: such a program writes at a place of its own, which a rewrite does not move. A look for its rows right before the cut lost less than half as many, for 72 more lines of code.
- Revisit when: somebody loses rows so.
- Approved: chief's decision C1994, 2027-01-01, not the user's words. The user did not ask for it. To undo, the user says: "a look for such rows right before the cut".

### A `scrub` of a store of several parts can be refused in a user namespace
- Kind: known limitation
- What the operator sees: in a rootless container, or a service with `PrivateUsers=`, a `scrub` of a store of three parts or more exits 1 and writes nothing where a part's owner or group may have
  no number there (`ls -n` shows 65534) and its group may do other than all others (0640, 0660).
- The way out: scrub outside the namespace, or first take the parts before the newest from their group (`chmod g=o`).
- Why: every user and group without a number there reads as one and the same, so that nothing says who may read the rows that would go into one part.
- Revisit when: somebody needs that `scrub` inside such a namespace.
- Approved: chief's decision C1920, 2026-12-31, not the user's words. The user did not ask for it. To undo, the user says: "in such a namespace the scrub goes on and the new part gets no more rights for its group than for all others, with one line that says so".

### A rewrite that is killed, or cut by a power failure, can in rare shapes leave a row too many or an old one
- Kind: known limitation
- What the operator sees: with room for the new content twice, a kill in a `scrub`, or in a `delete` or `pop` in a file of one column, leaves no
  other row missing, but for a job that another program is just adding: one written in two writes that part within its
  name (`find`, awk or Python through a buffer, a block of `gzip -c >>`) is lost, and its pieces are jobs; seldom, one at the end or the
  start of a 4 KiB page of the file is lost or cut (in a model at 4 of 21,457 places of a kill; 0.2.15 at 74 of 22,027), and in a compressed list
  that such a program writes line end first the job in front of the one being added can be lost with it (0.2.15 too). On NFS such a killed `pop`, `popitem` or `delete` can also cost the last job of a `.bz2`, `.xz` or `.zst` list whose last line has no end,
  and a job that is being added line end first is lost there, or stands in a plain list with zero bytes behind it (0.2.17 too). The job that a killed `pop` was taking is gone where it was out of
  the file and not yet printed: a moment on a local disk, some 1 s on a network mount beside a program that appends (0.2.16: 187 of 200 kills on NFSv3). In rare shapes a kill
  or a power cut can leave a row too many (a `.tsv.gz` job list whose last line has no end: `job1job1`), a
  deleted row again, an older value or a changed cell, and a power cut in a compressed part can lose a row. TSVZ.py since 5.31 does the same.
  And where more than 4 KiB of rows come from a program that takes no lock (`>>`) in the moment before the new content is first written, some 0.1 ms, a key that they
  set reads as before until the rewrite is done, and for good after a kill. A kill on a share can also leave zero bytes in a plain store (3 of 85 kills): reads
  warn of them until the next `scrub`; under `#_on_corruption_# stop` they end there, and a row written then is not shown and that `scrub` drops it: `scrub`
  before writing again. On a share that is mounted `sync` see the next entry too.
- The way out: `scrub` again, and look at the rows that were written around that time. Add jobs with `tsvz append`.
- Why: a kill ends a write between two pages, nobody can tell where a writer goes on, and a disk that loses its power may keep any of the pages that
  were not synced.
- Revisit when: somebody meets it, or loses a job so.
- Approved: chief's decision C1640, 2026-12-27, not the user's words. The user did not ask for it. To undo, the user says: "look for a rewrite that leaves none of these".
  The sentence on more than 4 KiB of rows: chief's decision C1730, 2026-12-28, not the user's words. The sentence on zero bytes on a share: the main session's
  call of 2026-12-28, not the user's words.
  The sentences on a job that another program is adding, and on the job that a killed `pop` was taking: chief's decision C1918, 2026-12-31, not the user's words; to undo as above.
  The sentence on a killed `pop`, `popitem` or `delete` on NFS: chief's decision C2027, 2027-01-01, not the user's words; to undo: "a kill costs no job but the one taken".

### On a share that is mounted `sync` a killed rewrite can leave a line that nobody wrote
- Kind: known limitation
- What the operator sees: a `scrub`, or a `delete` or `pop` in a file of one column, on a network mount with the option `sync` (on NFS `noac` too) is killed within a write.
  A line made of the pieces of two, nearly always with a long run of `#` in it, can then stand in the file, or a long row can be cut short: in a job list a job that
  nobody queued, which the next `pop` can give and a `scrub` keeps. No row is gone. (On a real share mounted `sync`: such a line after 0 of 97 kills within a
  `delete` or `pop`; 0.2.14 4 of 99. On a stand-in share with 1 MiB writes 6 of 24 kills placed within a write left one.)
- The way out: delete that line by hand, or set the row again.
- Why: each write waits for the server there. Page by page, which leaves no such line, a rewrite of 1 MB held the lock 3.9 s; in pieces of what the mount writes
  with one call 0.17 s.
- Revisit when: somebody finds such a line.
- Approved: 2026-12-29, chief's decision C1789 (not the user's words; the user is told). The user did not ask for it. Undo: "page by page on `sync` mounts too, with
  those seconds under the lock".

### After a killed `scrub` a large store can be slow to read for TSVZ.py until the next one
- Kind: deferred
- What the operator sees: a `scrub`, or a `delete` or `pop` in a file of one column, that is killed in the moment before its first copy is there (3 of 180 kills of a `scrub`
  of 40 MB, drawn evenly over its time; 20 of 379 kills within the rewrite of smaller files) leaves up to as many empty lines in the file as the new content has bytes. No row is wrong or missing, but
  TSVZ.py takes some 0.4 to 1.5 µs for each: with 1.28 MB of them a read took 0.60 s for 0.06, and in a large store a `get` took 26 s of processor time in place of some 3. A program that keeps the store
  open with TSVZ.py needs memory for them too, 0.9 GB for 8 MB. `tsvz` took 0.4 s for 0.1, and 0.2.14 could leave such a store with rows missing.
- The way out: `tsvz scrub` once.
- Why: a kill can cut a line of any other kind in its middle, and it would then take the next row of a program that appends with `>>`.
- Revisit when: TSVZ.py passes over a run of empty lines at once, planned for 5.39.
- Noted: 2026-12-28, found by the last reading of 0.2.15.

### A `scrub` that finds a full NFS share only as it writes can leave the file longer
- Kind: deferred
- What the operator sees: the room is tried before a `scrub` writes to the store. Where another program takes the last of it after that, where the quota is that of
  the store's owner and somebody else runs the `scrub` (or one who may not give a file the store's group), or where the store's folder takes no file (some servers
  make none once the quota is used up), a `scrub`, or a `delete` or `pop` in a file of one column, exits 1 and the file can keep up to twice its length and
  some 20 KiB in empty lines and zero bytes. Every row in it is there; the store can read as damaged, as after a killed `scrub`. An `.xz` store reads slowly with
  such zero bytes in it (18 s for 2 MB of them; 0.2.14 after a killed `scrub` too). The next `scrub` with room
  mostly ends it; it can exit 1 once more and leave a `.damaged-` copy; where the folder takes no file it cannot make that copy and stops: somebody who
  may write there runs it then.
- The way out: make room, then `scrub`.
- Why: NFS counts a refused write in the file's length, and the write does not say how far it got.
- Revisit when: the next version.
- Noted: 2026-12-28.

### The next append makes a row of a compressed store's last line that has no end
- Kind: known limitation
- What the operator sees: a `.tsvz.gz`, `.bz2`, `.xz` or `.zst` whose last line has no end (a store that was half written when it was compressed, or `printf ... |
  gzip`) reads without that line, and the next `tsvz set` or `append` completes it: it is a row from then on. In a plain `.tsvz` the append takes such a line away.
  TSVZ.py does the same.
- The way out: `scrub` such a file before anything writes to it: that drops the line.
- Why: nobody can tell there whether the line was never finished or only never ended.
- Revisit when: somebody meets it.
- Approved: chief's decision C1754, 2026-12-28, not the user's words. The user did not ask for it. To undo, the user says: "the last piece of a compressed file is
  written anew at an append". The other three (`.bz2`, `.xz`, `.zst`): chief's decision C1768, 2026-12-28, not the user's words; to undo: "the entry names .gz alone".

### After a killed `scrub` a compressed store that stops at damage takes a row that no read shows
- Kind: known limitation
- What the operator sees: a compressed store (`.tsvz.gz`, `.tsvz.zst`, `.tsvz.bz2`, `.tsvz.xz`, or one of the `.csvz`, `.nsvz` and `.psvz` kind) under `#_on_corruption_# stop` can read
  as damaged after a killed `scrub`. A `set` exits 0 then, but no read shows its row, and the next `scrub` drops it; the `.damaged-` copy that this one leaves keeps its bytes,
  but a read of it stops at the same place. 0.2.14 does the same.
- The way out: `scrub` before anything writes to the store again.
- Why: under `stop` a read ends at the damage, and what is appended comes behind that. A `set` looks at the end of the store alone, which is whole: the damage and the
  `#_on_corruption_#` line stand before it, and to find them it would have to read the whole store, each time. TSVZ.py does the same.
- Revisit when: somebody loses a row so.
- Noted: 2026-12-28.
- Approved: chief's decision C1921, 2026-12-31, not the user's words (deferred before; as TSVZ's since C1516). To undo, the user says: "a set reads the whole store under on_corruption stop before it appends".

### A rewrite on a share whose server writes each block anew can fail after its copy is there
- Kind: known limitation
- What the operator sees: on a network mount whose server writes each block anew (btrfs, ZFS), and nearly full, a `scrub` or a `clear` can exit 1 with
  `the part can be damaged`: the file is longer by up to twice its length and some 20 KiB, and it can hold a line that nobody wrote: pieces of two lines,
  on a share that is mounted `sync` with a long run of `#` between them; else it looks like any other line, so in a job list a later `pop` can give a job
  that nobody queued. Every other row is in it. On NFS with the server on btrfs, room 1.3, 1.8 and 2.5 times, of 120 `scrub`s 16 left such a line, and
  none lost a row (0.2.14: rows lost or changed by 69 of 120).
  A `delete` or a `pop` in a file of one column, a job list, asks there for room for the content twice, as on btrfs and ZFS: without it the command
  exits 1 (`No space left on device` or `Disk quota exceeded`) and changes nothing, unless all that changes lies in the file's last block of 4 KiB (its last 1 to 4,096 bytes), which goes over
  the old content without asking. With that room it can still fail half way on a mount with `sync`: the job can be out of the file (the message names
  it), and a line that nobody wrote can stand in it, with a long run of `#`. On NFS with the server on btrfs, a list of 1 MB, `pop`s that went through,
  were refused and failed so: none, 35 and 25 of 60 with room for 2.5 times the list; 7, 20 and 13 of 40 with 3 times; 34, 2 and 4 of 40 with 4 times
  (0.2.14 with 2.5 times: all through). On other mounts none failed so, at 1.3 to 4 times.
  bcachefs and a Mac, its network mounts too, are asked for the room once: bcachefs and those mounts were not run; on APFS with room for 1.2 to 3 times the
  store nothing was damaged.
- The way out: make room (on a mount with `sync` 4 times the list was not always enough), take the last job (`tsvz popitem`, which in a plain list of different names needs none), or run `tsvz` on the server itself, where btrfs is asked for
  the room twice and no `pop` failed half way (1.3 to 2.5 times). After a failure put back the job that the message names (`tsvz append`), delete a line
  that nobody wrote by hand before the next `pop`, then `scrub`: a `scrub` keeps the line.
- Why: a client cannot tell which servers write so, and to ask for room twice would refuse what goes through on the others. A made-up line in a job list
  is worse than a refusal: it is a job that a later `pop` hands out and a program runs.
- Revisit when: somebody loses a job so.
- Approved: the user, 2026-12-28: "Once on a share": "One text's room is enough on a share, as in 5.34; the damage on a btrfs or ZFS server (a job taken out
  though the command failed, made-up lines) is written down as a known limitation." Not the option that was recommended. That a `delete` or a `pop` of a
  job list asks for room twice: the user, 2026-12-29: "Job lists ask twice (Recommended)": "Only a file of one column (a job list) asks for the room twice: a `pop` or `delete` without that room
  exits 1, says so and changes nothing, also on an ext4 or XFS server with room between once and about twice the list. Every store, `scrub` and `clear` stays as picked." What is said of bcachefs and a Mac: the main session's call, not the user's words.

### Without room for the new content twice, a kill can leave a store of one part half written
- Kind: known limitation
- What the operator sees: on a full disk, over a quota or under `ulimit -f`, a `scrub`, a `clear`, or a `delete` or `pop` in a file of one column writes
  over the old content at once, but for the file systems of the entry "On btrfs, ZFS, a Mac ..." below, and under `ulimit -f` on those too
  (a longer content is refused, exit 1, where the disk has not the blocks that it adds and one more);
  killed there, or cut by a power failure, it leaves the file half written: rows are missing or old, and a line can be pieced together from two (a key, a
  value or a job that nobody wrote; 0.2.14 the same). A write that fails before the cut is undone;
  TSVZ.py 5.31 to 5.33 do not undo it. Under `ulimit -f` 0.2.14 still kept a copy beside the store.
- The way out: make room first; the disk needs the size of the store once more.
- Why: a disk that cannot hold both has a moment with neither, and to refuse would take away the `scrub` that makes room.
- Revisit when: somebody loses rows so.
- Approved: chief's decision C1640, 2026-12-27, not the user's words. The user did not ask for it. To undo, the user says: "refuse a rewrite without room for both".
  That a longer content is refused where the disk has not its added blocks: the main session's call of 2026-12-28, not the user's words. That a line can be
  made of the pieces of two: chief's decision C1768, 2026-12-28, not the user's words; to undo: "the entry's old words".

### A `pop` from a file of one column whose rewrite fails can have taken its row
- Kind: known limitation
- What the operator sees: exit 1, and the error names the row (`job1 was not given, but can be out of the file`), where the old content could not be put
  back, or the last step (the cut, its sync) failed. Any other error leaves the row in the file, and says so (0.2.16). TSVZ.py since 5.33 names it too.
- The way out: look for the row; put it back by hand. Keep a queue in two columns: there a `pop` appends one line.
- Why: the row is out of the file before the disk has said that it is.
- Revisit when: somebody loses a job so.
- Approved: chief's decision C1640, 2026-12-27, not the user's words. The user did not ask for it. To undo, the user says: "a line that deletes in a file of one column".

### On btrfs, ZFS, a Mac and network file systems nothing is rewritten without room for the new content twice
- Kind: known limitation
- What the operator sees: on btrfs, ZFS and bcachefs, on a network mount (NFS, SMB, Lustre, GPFS, BeeGFS, Ceph, AFS, OrangeFS, WekaFS, PanFS, 9p, virtiofs, sshfs,
  GlusterFS) and on a Mac, a `scrub`, a `clear`, or a `delete` or `pop` in a file of one column exits 1 on a full disk or over a quota (`No space left on device` or
  `Disk quota exceeded`) and changes nothing, unless all that changes lies in the file's last block of 4 KiB (0.2.14 refused a `scrub` there, not the others); on btrfs
  and ZFS also with room for one copy of the new content and not for two, and on a network mount so a `delete` or `pop` in a file of one column
  (the user, 2026-12-29: "Job lists ask twice (Recommended)"). Two copies' room on btrfs and ZFS is not part of the pick: the main session's call
  of 2026-12-28, not the user's words; to undo: "once on btrfs and ZFS too". On NFS the last block, of the mount's write size (often 1 MiB), does not count: a small store is refused
  with less than that free. That sentence is not part of the pick: chief's decision C1768, 2026-12-28, not the user's words; to undo: "the trial with a file decides
  on NFS". The room is tried with a file beside the store, which goes again. On mergerfs the file system counts that it keeps the file on, and in
  a container's own layer (overlay, or rootless podman's fuse-overlayfs) on btrfs it is refused as well. In one
  that lies on ZFS or bcachefs it is written over, and rows can then be lost; 0.2.14 refused a `scrub` there.
- The way out: make room first.
- Why: such a file system writes each block anew, so that writing over the old content needs room too, and so does putting it back: on a nearly full
  btrfs TSVZ.py 5.33 lost 3,493 to 10,000 of 20,000 rows. An overlay does not tell on which file system it lies; one on btrfs shows by its
  count of inodes, which is 0.
- Revisit when: somebody has to scrub such a store to get room.
- Approved: the user, 2026-12-27: "Refuse only where unsafe (Recommended)".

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
