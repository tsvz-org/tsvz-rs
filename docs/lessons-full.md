# Lessons: full entries

Why this project's APIs, formats and agreed behaviours had to change. `lessons.md` has one line per
entry: read that first, and look entries up here by date and name rather than reading this whole. New
entries go last, in the same commit as the change:

```markdown
## YYYY-MM-DD <short name>
- Changed: ...
- Why we had to change: ...
- Original design was wrong because: ...
- Lesson: ...
```

## 2026-11-15 Loose files are read and rewritten by TSVZ.py's rules where the two can agree
- Changed: tsvz-rs takes a loose file's column count from its first keyed line, and reads a key
  alone, or with only blank cells, as a deletion but a row in a one-column file, as TSVZ.py does.
  Its `scrub` of a loose file keeps each line it keeps as the file has it (`#_defaults_#` lines
  included) instead of writing its rows anew; `clear` keeps the `#_defaults_#` lines in force
  (none in a file of one column); a delete decides from the file's column count alone, as TSVZ.py
  does, and in a one-column file rewrites the file without the key's lines. Line 1's byte-order
  mark is part of its key.
- Why we had to change: tsvz-rs's `scrub` and `clear` of a TSVZ.py-managed `.tsv` dropped its
  `#_defaults_#` lines and a one-column file's keys, and tsvz-rs listed keys TSVZed had deleted
  (TSVZ.py writes a deletion as a bare key with its `delete`, and as `key<TAB>` with `set key ''`).
  Fixing both was asked for in 0.1.4 (2026-11-14).
- Original design was wrong because: it read "their data semantics are implementation-defined"
  (§20.2.4) as room for a simpler rule of its own, on files that another program writes and reads
  by its rules. Each tool's rewrite then changed what the other read: tsvz-rs's scrub lost TSVZ.py's
  defaults and one-column keys, and TSVZ.py's scrub reordered or revived keys for tsvz-rs. The first
  fix then added a rule TSVZ.py does not have, to write a delete only for a key that is live: it read
  the whole file, and misjudged every key the two readers read differently (a trailing space, a
  byte-order mark, a reset of `#_defaults_#`).
- Lesson: when you read and rewrite files another program owns, read them by its rules wherever
  you can, and let a rewrite keep lines as they are, changing one only where every reader reads the
  result alike; decide a write from the same input its rules decide from, since a state they do not
  have (whether a key is live) is one your reading can get wrong; test that with the other program
  as the oracle.

## 2026-11-17 macOS takes flock; the lock-handle table goes
- Changed: on macOS the write lock is `flock`, as TSVZ.py 5.3 and later take it (it was a classic POSIX
  lock); `tsvz::lock::Handle`, the process-wide table that kept every descriptor of a locked file open
  until its lock was released, goes, and with it the README's advice to open a store's files through it
  (0.2.0: a breaking change of the library). Where neither an open file description lock nor `flock`
  exists, the classic fallback can be lost by a multi-threaded process, a known limitation the user
  accepted.
- Why we had to change: the table cost 278 code and 240 test lines (the net the removal took out, with
  `src/` above each file's `mod tests {` counted as code and the rest of `src/` and `tests/` as tests; the
  question had estimated about 350 and 225), a CI step, delayed closes and four fixes, and asked every
  program embedding the library to route its opens through it; it guarded the classic lock on macOS,
  where `flock` does the job, and on Linux before 3.15, where it was left to the known limitation (the
  user's pick 2026-11-17, "Switch, accept it").
- Original design was wrong because: it took the lock kind macOS has in common with Linux's old kernels
  (a classic POSIX lock, owned by the process) and then had the whole process cooperate to keep it, where
  a lock owned by the open file needs no cooperation; TSVZ.py moved to one (`flock`) in 5.3.
- Lesson: between processes, take a lock that belongs to the open file (an open file description lock,
  `flock`), as the program you share the file with does; a lock that any close in the process releases
  cannot be kept by bookkeeping in a library, since every open of the file in the process would have to
  go through it.

## 2026-11-17 One member size per batch
- Changed: a compressed batch is written at one member size, also when it sets `#_member_size_#`: a
  handler's batch at the size in force where it starts, `Writer::append` at the writer's size. A handler
  applies the size a batch sets from its next batch; a `Writer` keeps the size it was built with, and
  `set`, `append` and `delete` on the files write at 1 MiB, as before (TSVZ.py writes a `delete` of a key it
  strips at the size in force: only the members' layout differs). 0.1.x split a batch into runs at each
  such marker, so the records after it took its size at once.
- Why we had to change: the runs cost code in the writer and in the handler's batcher, and a test for each
  split, for a case only a store being set up meets (a client that sets the member size and writes in
  the same batch); §16.7 is a SHOULD, and TSVZ.py writes a batch at one size (the user's pick
  2026-11-17, "Both (Recommended)").
- Original design was wrong because: it honoured a SHOULD at a finer grain than the reference
  implementation, run by run at each marker, where the batch is the unit a writer already has.
- Lesson: honour a SHOULD at the grain the other implementation does, and the unit your writer already
  has; a finer grain is state kept for a case that no reader can tell apart.

## 2026-11-17 A stop closes the socket
- Changed: a handler that stops closes the connections it will not serve (those still waiting to be
  accepted, accepted once it is stopping, or whose request comes after the stop) as TSVZ.py's does,
  instead of answering them "the handler is stopping"; the refusal and its five limits (128 clients, 1 s,
  200 ms, 16 reads, 64 KiB) go. A routed read that meets a stop now runs on the files and succeeds
  (before, it exited 1); a write exits 1 saying it may or may not have been applied. A request the
  handler had received before the stop is served and answered, for up to 5 s (on Linux this includes one
  still unread on the connection, which macOS drops). The command line holds SIGPIPE off around its
  writes to a handler's socket, since std passes `MSG_NOSIGNAL` to a Unix socket's writes only on Linux
  and only from Rust 1.90 (a write to a closed socket ends a Mac's process with Rust 1.100 too); the
  crate builds from 1.85.
- Why we had to change: the command line redoes a read on the files when the connection is lost during the
  request (and runs every command there when none can be made), but not when the handler answers that it
  is stopping, so the refusal made routed reads fail during a stop; the refusal cost five limits and the code
  and tests that held them (the user's pick 2026-11-17, "Close the socket (Recommended)").
- Original design was wrong because: it gave a case clients already handle (a handler that goes away)
  an answer of its own, which the read's fallback never learnt; and an answer has to be written before
  the request is read, which needed the limits.
- Lesson: when a server stops, end the connections it will not serve the way clients already handle a
  server that goes away, not with a new answer: a new answer works only on the client paths taught it,
  and the one left untaught fails.

## 2026-11-17 maint::snapshot is crate-private
- Changed: `tsvz::maint::snapshot` is no longer public, and its branch for loose files goes with the
  doc promise about it (0.2.0, with the other breaking changes of the library).
- Why we had to change: nothing outside the crate called it, and inside it is called only on strict
  stores, so its loose-file branch was code and a documented promise for a case no caller reached
  (chief's decision of 2026-11-15 kept it public in 0.1.4, "revisited at 0.2").
- Original design was wrong because: it made a helper of `scrub` public with the rest of the module,
  so it had to answer for every store a caller might pass, not only the ones `scrub` passes.
- Lesson: make a function public only when a caller outside needs it; a public helper must answer for
  inputs its own callers never give it, and that answer is code and a promise to keep.

## 2026-11-23 A loose file is read by TSVZ.py's line rule whole
- Changed: tsvz-rs reads a loose file as TSVZ.py's `_processLine` does: keys and cells without the
  whitespace at their end and decoded (`<sep>`, `<LF>`), `#_defaults_#` lines that fill the empty
  cells after them, a key of only whitespace skipped, a row wider than the column count cut of its
  empty end cells, the unterminated last line read; a requested key is taken without its end
  whitespace, a missing key has no row, records print cells encoded as TSVZ.py prints them, and
  writes encode cells so (a delimiter or newline is no longer refused). A rewrite plans from the same
  parse, so its guard for lines "the two may read differently" went.
- Why we had to change: 0.1.4 took TSVZ.py's column count and deletions but kept its own cell and key
  rule, and the reviews of 0.1.4 and 0.2.0 found difference after difference between the two: six
  ways a read differed, three edges where tsvz-rs named a key otherwise in its read, its rewrite and
  its follow state, a delete beside a clear, and every rewrite of a file with a trailing space, a `<`
  or a CR left uncompacted by a cautious guard.
- Original design was wrong because: it ported the part of the other program's rule each finding
  touched, so two half-rules met at every edge, and each edge needed state of its own (an odd-line
  kind, a stand-in key spelling, a blank-key special case in delete) that the next review found wrong
  in another case.
- Lesson: when you read files another program owns and its rule is a single function, port that
  function whole, with the other program as the test oracle, rather than the part a bug touched: the
  edges between two rules are where the findings keep coming from.

## 2026-11-23 A read begins at the last snapshot part, and a look only chooses where
- Changed: a read of a multi-part store begins at its last snapshot part (§19.10.3); `verify` and a
  rewrite's read replay every part. The part to begin at is chosen by a first look at each part's
  first lines, newest first, and confirmed by the read of that part, from the lines it decodes.
- Why we had to change: reading every part cost about 11 times as much on 20 parts of history, and
  0.1.4's attempt, a look inside the read, decoded each part's start twice and left bzip2 out, so the
  answer depended on the codec.
- Original design was wrong because: the look decided where the read began, and the read trusted it;
  making that look exact meant a second decoder held to the read's rules.
- Lesson: when a cheap look guides an expensive read, let the look only choose and have the read
  confirm from what it decodes anyway, falling back when it does not: the look then needs no rules of
  its own, and cannot make the result depend on how it looked.

## 2026-11-23 A stopping handler keeps its listener until its queue is written
- Changed: a handler that stops goes on accepting connections, and closes each unread, until every
  queued write is written; it then removes its pointer file, and only then closes its listener. A
  `pop` or `popitem` still in flight when the stop's 5 s end is no longer cut off: the stop writes
  its tombstone, as before, and its answer is given 5 s more to be written; the other connections
  are cut off then, and a connection cut off begins no other request. Before, the listener closed
  first and every connection was cut off at 5 s.
- Why we had to change: a command that found the listener closed ran on the files, where a `pop` read
  a row as live that a `pop` in the handler had taken and whose tombstone was still queued, so two
  clients got one row; and a pop cut off at 5 s lost its row, whose tombstone the stop went on to
  write (deferrals of the 0.2.0 final review, built in 0.2.1).
- Original design was wrong because: it closed the handler's front door before the work it still
  held was written, so the clients' fallback ran against files that did not yet show that work; and
  it cut connections off by time alone, though the stop makes their requests' writes anyway, so for
  a pop the cut lost the only copy of the row.
- Lesson: a server that stops keeps telling new clients it is gone (closing them unread) until the
  work they could race with is written, and announces it is gone only then; it never cuts off an
  answer that is the only copy of what its own write removed, since the stop makes that write anyway.

## 2026-11-23 A stop exits by whether the handler is gone
- Changed: `tsvz stop` (and `handler::server::stop`) exits 0 once the handler's pointer file no longer
  names it, also when another stop, a signal or the idle timeout stopped it first: a connection the
  handler closes unread means it is stopping, and the stop waits for it as the first stop does. It
  exits 1 when the handler is still there 30 s after the request, the wait for its answer included.
  Before, a stop that lost the race exited 1 with "does not answer" or "went away", and every stop
  waited at most 10 s for the handler to go and then exited 0 whether it had or not; the wait for the
  answer had no limit.
- Why we had to change: two stops that overlap both mean "stop it", and the handler stops; one of them
  failed (48 of 150 overlapping pairs on 0.2.0, under 24 clients). And a stop that exits 0 is read as
  "it is gone", which the 10 s wait did not check (0.2.0 re-review deferrals, built in 0.2.1).
- Original design was wrong because: it reported which request had reached the handler, not the
  outcome the operator asked for, and it ended its wait with success when its time ran out (TSVZ.py's
  `_cliStop` does the same).
- Lesson: a command that asks for an outcome waits for that outcome, whoever brought it about, and
  reports a wait that runs out as not reached, never as success.

## 2026-11-23 A writer checks that what it writes reads back
- Changed: a loose `set` (and every loose write through `Writer`) refuses a cell whose encoding still holds the
  delimiter (`-d e` and `set k hello`: `<sep>` has an `e`, so the line read back as `h<s` and `p>llo`), and a key that
  could never be read back: one that begins with `#` (a comment), begins with a NUL (a reader drops it) or is only
  whitespace (no key). A key alone is refused too, since in a file of one column (or with no keyed line yet) it is a
  row; `delete` drops the names no row can have, so a delete of one writes nothing and is no failure. Before, 0.2.1's
  build wrote all of them with exit 0.
- Why we had to change: 0.2.0 refused any delimiter in a cell, which made a cell holding a delimiter unwritable;
  0.2.1 encoded it as TSVZ.py does (`<sep>`) and so dropped the refusal, but the encoding itself holds the letters
  `s e p L F < > /`, which a delimiter can be, and the keys a reader skips were written as before (0.2.0 wrote
  them too; the whitespace key was a 0.2.1 regression, since 0.2.0 read such a key). Found by the second opinions of the
  0.2.1 final review (R07a-1, R08-1 to R08-3), built in the fix round.
- Original design was wrong because: the encoder was tested on the cells it was meant to carry, not on the
  inputs the refusal it replaced had covered, and nothing asked the reader's own rule whether the line it was about to
  write gave the key and cells back. The first fix round then exempted a key alone ("a tombstone deletes
  nothing"), true of the file it had in mind (more than one column) and false of a file of one column, which the
  re-review found; the exemption was a second encoding of the same promise, tried on one file shape.
- Lesson: when a port replaces a refusal with an encoding, run the reader's own rule over the output for every input the
  refusal covered; an encoding is a promise only as wide as the cases it was tried on.

## 2026-11-23 One rule names a loose key: the reader's
- Changed: every key a loose command names (`get`, `has`, `pop`, `setdefault`, `delete`, bulk input, a keyed
  read) is named by `loose::name`: the cell the reader reads from the key as it is written (encoded, trimmed of the
  whitespace at its end, decoded). `$'a\n'` names the line `a<LF>`, a blank at a key's end still goes, and a key no
  row can have (`#x`, `</sep/>`, `-d e` and `hello`) names none. A loose write reads its own line back with
  `loose::parse` and refuses it when the cells are not the record less that trim; that replaced three hand-written
  lists (`unwritable`, `delimiter_in_encoding`, `unreadable_key`). Bulk input of a loose format is read with
  `loose::parse`, setdefault's marker check names its key first, and the header drops the NULs a reader drops.
- Why we had to change: 0.2.1's fix rounds named a key by trimming its decoded form, where the reader trims the
  encoded cell before decoding. On a file holding rows `a` and `a<LF>`, `delete $'a\n'` deleted `a`, and `get`,
  `has` and `pop` acted on `a` (0.2.0 refused or exited 3); `popitem` took the same row forever. The step back of
  the second fix round's re-review found every finding of all rounds (R07a-1, R16-1, R08-1 to 3, A, B, R07a-3,
  R10-3, F4, F5) in a copy of the reader's line rule outside the reader.
- Original design was wrong because: each command that named a key wrote its own short form of the reader's rule
  (a trim, a list of refusals, a comment test), each right on the cases it was tried on, and each drifted from the
  reader on the ones it was not: a line break is whitespace once decoded but not as written.
- Lesson: when several places must agree with a reader about what a name or a line means, give them the reader's
  own function (encode, read back, compare) instead of a description of it; a copy of a rule is a second rule.

## 2026-11-23 An optimistic check guards the property, not the stamp
- Changed: a loose `delete` at more than one column appends its key alone to the file it read, or to that file with
  more appended since by another writer: the writer checks the file's inode, that it is no shorter, and its last
  4 KiB, instead of the part's stamp (inode, size, mtime). Before, any change refused the delete (three tries, then
  `delete skipped`), and a `pop` had already printed its row.
- Why we had to change: the stamp was added so that a `clear` between the read and the append cannot turn the key
  alone into a one-column row; it also refused every other writer's append, which changes size and mtime, though the
  decision (the file's column count, set by its first keyed line) is the same after an append. 0.2.0 appended
  whatever happened; the check made a busy file harder to delete from than that.
- Original design was wrong because: the check was written for the case that found the bug (a clear) as an equality on
  everything the file has, not on the property the decision rested on.
- Lesson: when a write is made only while the file is as it was read, check what the decision depended on (here: the same
  file, no shorter, its end as it was), not a stamp of everything; a stamp refuses every change, the harmless ones
  too, and so fails under the load it was meant to tolerate.

## 2026-11-25 A handler is gone when no process holds its pointer file
- Changed: `tsvz stop`, and a routed `pop` that puts its row back on the files, take a handler for gone once its
  pointer file no longer names it by pid and address, or once no process holds the file's `flock` (the system lets
  go of it when the handler's process ends); a stop finds no handler to stop in a pointer file no process holds. A
  stop whose connection is closed unread asks once more, 100 ms later, before it waits for the handler to go.
- Why we had to change: 0.2.1 told a gone handler by the pointer file's name and pid alone. A handler killed after
  it answered a stop, or a pop, left its file, which still named it: the stop waited 30 s and failed (0.2.0 exited 0
  after 10 s), and the pop's command waited 30 s and printed its row on standard error instead of putting it back;
  another handler with the same pid (reused) was taken for the one asked; and a handler that closed one connection
  for want of a descriptor or a thread was taken for one stopping (0.2.1's final review).
- Original design was wrong because: it judged a process by a record the process wrote, which outlives a process
  that is killed, and whose pid the system gives to the next one; the handler already held a lock that the system
  releases at exactly the moment that matters.
- Lesson: to tell whether the process behind a file is still there, ask the kernel lock it holds on that file,
  released when the process ends, not the name, pid or address it wrote; a record outlives the writer that is
  killed before it removes it.

## 2026-11-25 A stop reports a lost write it had acknowledged
- Changed: the handler keeps the first failure that lost a write it answered before it made it (a failed batch of
  such writes, a failed sync of them); every later `stop` it answers gets 1 with it (`tsvz stop` waits for the handler
  to go, then exits 1; a stop that finds it already stopping is closed unread, and exits by whether it goes), and
  `serve` ends with status 1, also for a write lost while it stops. 0.2.1's stop flushed the queue and answered `#0`
  if that flush worked, and `serve` exited 0.
- Why we had to change: a stop that answers `#0` says every acknowledged write is durable (§21.9.3); a write lost in
  a batch that failed earlier is not, and a later batch that works does not bring it back (0.2.1's final review).
- Original design was wrong because: the stop judged by its own last step, the flush, and the failure state it read
  (`failing`) was cleared by the next batch that worked.
- Lesson: a command whose success promises that earlier work is safe keeps the first failure that broke the promise
  until it is asked, as state of its own; a later success clears an error banner, not a loss.

## 2026-11-25 An append to a compressed loose file begins with a newline
- Changed: each member tsvz-rs appends to a compressed loose file that holds something begins with `\n`, an empty
  line both tools read as nothing, so a last line without a newline is ended instead of joined (TSVZ.py's append joins
  it). A plain loose file is ended as before, by looking at its last byte.
- Why we had to change: `b<TAB>1` without a final newline, then `delete b`, read `b<TAB>1b`: the record was lost and
  the row changed (0.2.1's loose differential test).
- Original design was wrong because: it took the end of what it appended to for a line end, which it can check in a
  plain file and cannot in a compressed one without decoding the whole file.
- Lesson: when an append cannot see the end of what it appends to, begin it with a separator the reader ignores
  rather than trust that end.

## 2026-11-25 setdefault prints the row a reader reads back
- Changed: `setdefault` of a missing key in a loose file prints the row `get` reads after the append, and exits 3 with
  no row where the line it wrote is a deletion, as TSVZ.py's does; 0.2.1 printed the cells given, padded with blanks.
- Why we had to change: a value's trailing blank, the cells a `#_defaults_#` line fills, and a value list of blanks
  (a deletion at more than one column) printed a row no reader reads (0.2.1's short round).
- Original design was wrong because: the print was computed by a second copy of the reading (the strict store's
  padding), which the loose reader's rule had outgrown.
- Lesson: to show what a write made, read it back through the reader every other command uses; a computed copy is a
  second rule.

## 2026-11-25 A loose scrub keeps the last line TSVZ.py's strict reader takes
- Changed: a loose `scrub` keeps the last line of each key that TSVZ.py's strict reader takes (it skips a line
  that holds a value but is narrower than the column count), and moves a key's last line into its first line's
  place only where that reader takes the last line, or none of the key's lines, where no `#_defaults_#` line holds
  a value (that case stays in docs/limitations.md: such a line makes the reader take a narrower line, which the
  plan does not follow; the order in which that reader meets the keys can still change, also there).
- Why we had to change: `#h`, `x 0 0`, `K 1 2`, `K 9` read `K` as `[K, 1, 2]` to that reader and had no `K` after a
  scrub; on 3,000 random files 0.2.1 changed that reader's reading of 78. TSVZ.py's scrub promises that every
  reader given the scrub's header, defaults and column count reads the file as before.
- Original design was wrong because: the scrub's plan named the readers it kept (the command line's, and one given
  line 1 for its header) and left out a reader of the same files that skips lines.
- Lesson: list every reader that reads the files you rewrite, strict and lenient, and test the rewrite against each
  on random files; a reader left off the list is the one whose reading changes.

## 2026-11-25 A handler gives back a popped row whose answer it cannot write
- Changed: when the handler cannot write the answer of a `pop` or `popitem` (the client hung up or gave up), it puts
  the row back with `setdefault`, which keeps a row written since (and prints the row taken then, as an error that
  `-q` shows); one that is stopping puts nothing back and prints the row. 0.2.1 lost the row.
- Why we had to change: the handler deletes the row before it answers, so the answer is the row's only copy (0.2.1's
  final review).
- Original design was wrong because: it treated a failed answer as the client's problem, though the write it answered
  for had already removed the data the answer carried.
- Lesson: when an answer is the only copy of what its request removed, undo the removal when the answer cannot be
  delivered; only an acknowledgement closes the window after delivery.

## 2026-11-25 A loose clear writes the empty line 1 TSVZ.py's does
- Changed: `clear` of a loose file writes an empty line 1 where line 1 was no comment (a row, a defaults line, or
  nothing), as TSVZ.py's `clear` does. A comment line 1 stays (TSVZ.py's `clear` replaces it too; both tools read the
  two files alike). 0.2.1 kept the `#_defaults_#` lines from line 1 on, so a defaults line, or nothing, was line 1.
- Why we had to change: a TSVZ.py program that reads a loose file with a header takes line 1 for it: after a 0.2.1
  `clear` that was a defaults line, or the first row written later (0.2.1's final review).
- Original design was wrong because: the clear was planned from what the command lines read, which agree, and the
  bytes of line 1 were left to follow from that; to a program that reads by position, line 1 is part of what the
  file says.
- Lesson: when another program reads the files you write by position (line 1 as a header), write that position as
  it does, even where every reader you test reads the result alike.

## 2026-11-25 A request's own `#_write_ack_#` is durable itself
- Changed: a handler answers a request that sets `#_write_ack_#` (either value, `set -` with such a line among its
  records) once its own writes are synced. 0.2.1 decided from the markers in force when the request arrived, so a
  `disk` set by the request, followed by `k<TAB>v`, was answered at once and `k` not synced, though the files said
  `disk` once it was written.
- Why we had to change: a client that asked for `disk` was told its write was done, and could lose it (0.2.1's final
  review).
- Original design was wrong because: durability was a fact about the state before the request, and a request can
  change that state before its own writes are made.
- Lesson: when a request can change the rule that applies to the writes around it, take the stricter reading where
  the spec is silent (§21.9.2 is silent; TSVZ.py decides from the markers it last read, and tsvz-rs departs from it
  here): a sync costs time, a write lost after its answer costs the promise.

## 2026-11-25 A request the handler cannot parse is warned of failing writes too
- Changed: while a handler's writes are failing, an answer with status 2 (a request it cannot parse: an unknown option
  or operation, the wrong arguments, `setdefault` of a marker key) carries the `#!` warning that writes acknowledged
  before they were written may be lost, as every other answer but `stop`'s does, and as TSVZ.py's do. 0.2.3 gave
  those none.
- Why we had to change: a client that sends a request the handler refuses is told nothing of the writes it lost,
  where TSVZ.py's handler tells it (0.2.2's last re-read).
- Original design was wrong because: the warning was added where a parsed request is answered (`Engine::handle`),
  and a request that fails to parse is answered before that, in the connection's loop.
- Lesson: a word that every answer must carry is added where every answer is made, not where most of them are: an
  answer made on a path of its own (a refusal before the work) is the one that goes without it.

## 2026-11-25 A stopping handler puts a popped row back on the files
- Changed: when a pop's answer cannot be written once a stop has closed the engine (a client that does not read it
  is cut off after the stop's second window; one that hung up), the handler puts the row back with `setdefault` on
  the files, as any other writer, synced, and `serve` ends after it. 0.2.2 and 0.2.3 printed the row on `serve`'s
  standard error and left it deleted.
- Why we had to change: the answer the stop cut off was the row's only copy (0.2.2's final review, the third window
  of the pop's lost row).
- Original design was wrong because: the put-back went through the engine alone, and the stop closes the engine
  before it waits for the pops' answers, so the put-backs the stop itself causes had no writer left.
- Found wrong at the final review: the first build made the put-back as soon as the engine was marked closed,
  before its writer had written the queue (a read of the files before the queue's last batch and an append after it
  overwrote a write the handler had acknowledged: 13 of 3,000 forced stops), and removed the pointer file before the
  put-backs were made (a `tsvz stop` that returned, or a new `serve`, found them not yet written). `Engine::close` now
  returns only once the writer has ended, for every caller, and the stop ends after the last connection's thread.
  And at its re-read: two put-backs of one key, made at once after the stop's writer had ended, both read the key
  gone and both appended (55 of 64 forced stops); they are made one at a time.
- Lesson: when a shutdown can cause the failure that a repair handles, leave the repair a way to write after the
  shutdown's own writer has ended (a flag that says closed is not that: wait for the end), as any other writer of the
  files would, and end the shutdown after the repair, not before; and make the repairs one at a time, each reading
  what the one before it wrote.
- Reversed in part: 0.2.5 sends the repair through the writer, which ends after it ("A stop's put-back goes through
  the engine's queue", below); ending the shutdown after the repairs, one at a time, still holds.

## 2026-11-25 A serve that takes over from a killed handler removes the socket it left
- Changed: a `serve` that takes over a pointer file no process holds (its handler was killed) removes the socket the
  file names, and then the directory made for it if empty, when the pointer file and the socket are this user's, on
  this host, named `s` in a `tsvz-` directory, and nobody listens on it (a connection to it is refused). 0.2.3 left
  both for good, under `$XDG_RUNTIME_DIR` or the temporary directory.
- Why we had to change: each handler that was killed left a directory behind (0.2.2's build).
- Original design was wrong because: the clean-up was in the handler's own stop, and a killed process runs none; the
  one that learns the handler is gone is the next one to take over its pointer file.
- Lesson: leave the clean-up of what a killed process made to whoever next finds it dead by the kernel's word (its
  lock let go of), and remove only what that process's own layout makes and the system shows unused (a refused
  connection), since the record that names it can be a file someone else put there.

## 2026-11-25 A loose file tsvz-rs creates begins with the empty line 1 TSVZ.py writes
- Changed: `set`, `append`, `setdefault` and `delete` on a missing loose file create it with an empty line 1 (a
  newline; compressed, inside the first member), as TSVZ.py creates one; 0.2.3 wrote the first row as line 1, and
  `delete` left the file empty. A file that exists and holds no byte gets none, as in TSVZ.py.
- Why we had to change: a TSVZ.py program that reads the file with a header took its first row for the header
  (0.2.2's final review, F6).
- Original design was wrong because: 0.2.2 wrote TSVZ.py's line 1 where a `clear` makes it, and left the other place
  that makes line 1, the writer's first append to a file it creates, as it was.
- Lesson: when you copy how another program writes a position (line 1), copy it at every path that makes that
  position: a rewrite and the first write to a new file both do.

## 2026-11-25 A stop shuts a connection's write side on its own
- Changed: when a stop cuts a connection off, it shuts its read side and then its write side, each on its own.
  0.2.3 shut both at once, which on macOS failed (ENOTCONN) once the stop had shut the read side at its start, and
  left the write side open: an answer waiting for a client that did not read it (a large `read`, a `pop` of a large
  row) kept waiting, and `serve` waited for that connection's thread for good, after it had removed its pointer
  file. Linux shuts both either way.
- Why we had to change: found by this version's test of a pop whose answer a stop cuts off, which hung on macOS;
  measured there: `shutdown(SHUT_RD)`, then `shutdown(SHUT_RDWR)` from another thread fails with ENOTCONN and the
  blocked write stays blocked; `SHUT_WR` instead ends it with EPIPE.
- Original design was wrong because: it took "shut both" to mean the same on every system, and every test of the cut
  on macOS had a client that read or closed.
- Lesson: to cut off a socket whose read side you have already shut, shut its write side on its own: macOS refuses a
  shutdown of both then (ENOTCONN) and leaves the write side open, so a write blocked on a peer that does not read
  stays blocked.

## 2026-11-25 A loose scrub runs each reader's own rule
- Changed: a loose `scrub` plans by five readers (both command lines; TSVZ.py's strict library read; the lenient
  and strict ones given the header line 1 holds, and a lenient one given another), each running TSVZ.py's
  `_processLine` decisions with its own column count and `#_defaults_#` state. A line stays where one of them needs
  it, in its place; a key's last line takes its first line's place only where every reader that reads a row of the
  key reads its first and last row from those two lines. This replaces 0.2.3's per-line flags: a width test for
  the strict reader, and line 1 and the first keyed line after it pinned for header readers.
- Why we had to change: the flags were found wrong five times (0.2.1's rounds, 0.2.2's #12 and F5, the order of the
  keys in 0.2.2's re-read, and header readers in this version's design check). On 100,000 random files 0.2.3
  changed the strict reader's reading of 1,536 and a header reader's of up to 9,645 of 85,274; the reader table
  changed none of 200,000, and a file whose keys are each written twice still halves.
- Original design was wrong because: each flag stood for a reader by one property of a line (its width, its
  place), while the reader decides from its own state (its column count, the defaults in force), so each flag was
  right on the files it was tried on and wrong on the next shape.
- Lesson: when a rewrite must keep several readers' readings, run each reader's own decision over the lines, its
  state included, and keep a line where any of them needs it; a flag that stands for a reader is a second rule,
  and the step back after repeated findings asks what the flags approximate.

## 2026-11-25 A stop's put-back goes through the engine's queue
- Changed: at its cut, a stop has the engine refuse requests, as 0.2.4's close did, but the engine's writer goes on
  until every connection's thread has ended, and a pop's put-back whose answer the stop cuts off goes through the
  engine, under its mutex and in its queue, as while it serves; the engine is closed, its last writes synced, after
  the put-backs. 0.2.4 closed the engine at the cut and made the put-back on the files, as any other writer, once the
  writer had ended, one at a time under the writer thread's mutex. What an operator sees does not change.
- Why we had to change: both of 0.2.4's findings in the stop were in that path (a put-back read before the queue's
  last batch overwrote a write the handler had acknowledged, 13 of 3,000 forced stops; two put-backs of one key both
  appended, 55 of 64), each an ordering the engine's mutex and queue make already; its re-read's step back chose to
  remove the path rather than patch it a third time.
- Original design was wrong because: it took the engine's close for one step, so the repairs the stop itself causes
  came after the writer had ended and needed a write path of their own. Refusing requests and ending the writer are
  two steps, and only the first has to come before the repairs.
- Lesson: when a shutdown can cause the failure that a repair handles, make closing the door to new work and ending
  the writer two steps, the repairs between them, and send the repairs through the writer's own queue: a second
  write path beside the writer has every interleaving its queue already orders, and the fixes to it were orderings
  the queue made already.

## 2026-12-23 A write whose handler went away is made on the files
- Changed: a `set`, `append` or `delete` of the command line whose handler went away before it answered waits until that
  handler is gone (its pointer file no longer names it, or no process holds the file's lock), 30 s at most, and is then
  made on the files and synced, as TSVZ.py 5.21 makes it. A `pop`, `popitem`, `setdefault`, `clear`, `scrub`, a `delete`
  of a key that ends in whitespace, and records with a marker among them still exit 1, "may or may not have been applied".
- Why we had to change: a stop of `tsvz serve` failed the writes that met it: 12 of 72 `set` commands of 0.2.5 at the
  stops of a TSVZ.py 5.21 handler (its review, 2026-12-23), each of which its caller could only make again by hand.
- Original design was wrong because: 0.2.0 took every write for one that must not be made twice, so it gave the
  caller a question ("may or may not have been applied") that the command could answer itself for a write that sets
  a key to a value. The first plan to mend it went further than the goal: it made the write again through whatever
  handler it found, three times at most. The files are always there and a new handler follows them; the second
  handler and the count were parts to get wrong.
- Lesson: sort the requests by whether made twice they leave what made once does: make those again yourself when the
  answer is lost, on the one route that is always there, and only once the server that had them is gone, since what it
  still has queued would land on top; say of the others that they may have been done. Check the sorting against every
  rule by which a request names what it changes (a name read against the present state is another one the second time)
  or changes how the records around it are read.

## 2026-12-23 `tsvz stop` fails for a handler that left its pointer file
- Changed: `tsvz stop` exits 1, "the handler stopped, but left its pointer file, as one that is killed does", where the
  handler is gone and its pointer file still names it: it was killed, or (TSVZ.py 5.21's) a Ctrl-C ended its wait. It
  waits for the answer without a limit, and 30 s for the handler to be gone from then on; and `tsvz serve` answers
  `stop` once the request its engine is on is done, a `scrub` too. TSVZ.py 5.21 does the same (spec §21.13.2). 0.2.5
  exited 0 for the killed one, counted its 30 s from the request, and its handler answered during the scrub.
- Why we had to change: `tsvz stop S && cp S bak` took a scrub that a kill had cut in half for a clean stop; and a stop
  during a scrub of over 30 s exited 1 though the handler went on to stop.
- Original design was wrong because: it took "gone" for "stopped", though the end of a process says nothing of whether
  it finished; and it timed two waits as one, the work under way, which only the work knows the length of, and the
  handler's end after it.
- Lesson: a server that removes its record only on a clean stop tells the two ends apart: read the record before
  reporting success. Wait for the answer that ends the work under way without a limit of your own, and start the limit
  on what follows it once it has come.

## 2026-12-23 A store that cannot be looked at is not a missing one
- Changed: a store in a directory that may not be entered is an error with the system's words (`Permission denied`, exit 1;
  a handler answers 1), where the command and the handler said "no such store", as TSVZ.py 5.22 does. Part 0 that cannot be
  looked at beside other parts is a part that cannot be read, where it was left out without a word.
- Why we had to change: "no such store" sends its reader to look for a file that is there, and a program may make a new one.
- Original design was wrong because: it asked "is it a file?", whose "no" is also the answer of a look that failed.
- Lesson: ask the system for the thing and read its error: only "not found" says that nothing is there.

## 2026-12-23 A follower compares all it has read
- Changed: a handler, and `Store::refresh`, that find another program's write in a part that is not compressed compare
  every byte read of it (a BLAKE3 digest) before they read on, as TSVZ.py 5.22 does and spec §18.6 now says. After its own
  appends the handler compares nothing; `Store::refresh` cannot know the program's own and compares. A look within 10 ms of
  another program's write is made again at the next one, whatever the part's stamp says.
- Why we had to change: another program changed an early row in place to a value of the same length, and appended a row.
  The last 4,096 bytes read were as before and the file longer, so the handler went on with the old value for good: in 20 of
  20 forced rounds, once the row lay more than 4,096 bytes before the end.
- Original design was wrong because: it took "longer, and its last bytes are there" for "appended to". Nothing that another
  program leaves on a file short of all its bytes says that the rest is as it was; what this process does itself, under the
  lock, it does know. A stamp that is the same proves less than it seems to as well: before Linux 6.13 all writes of one
  clock tick, up to 10 ms, get one time.
- What it costs: about 0.3 ms a MB after each write of another program, and once more at the next look where that write was
  so young. The first form of that second rule asked for a compare after each of the handler's own writes too, as those are
  always young, and took 14,600 pops a second down to 1,100: what makes a stamp doubtful is another program's write, not
  a late one. And the build took the handler's own batch for another program's while it was being written, before it was
  noted: sets on a 100 MB store fell to a tenth, which the figures on 3 MB did not show. The first mend waited for that
  batch, and so for its fsync: one client that asks for a sync left four that do not 2,000 of 59,000 sets a second, which
  the figures on a memory disk did not show. The batch says itself, once it is written, whether another writer came before.
- What a stamp holds: the change time too. With the modification time alone, a rewrite that set it back (`cp -p`,
  `rsync -t`) was not seen at all, nor after an own append. And the stamp after an own append is the handler's only where the
  file grew by just that append, as in TSVZ.py: a `cp` over it takes no lock, and one that came during a sync was taken for it.
- Lesson: a reader that goes on from what it read compares all of that, or knows from its own writes under the lock that
  nobody else wrote; and a time says that nothing changed only once it is older than the clock's tick.

## 2026-12-23 A pop is one step on the files too
- Changed: `pop`, `popitem` and `setdefault`, on the files and in a handler, take the part's append lock, follow what was
  appended since the last look, decide again, and write, all under it, as TSVZ.py 5.22's do; in a loose file of one column
  the rows are read, chosen and taken out under the rewrite's lock. A `pop` on the files deletes its row before it prints it, and
  puts back one that it cannot print, where 0.2.6 printed first. Through a handler, another client's request waits while a pop
  is written. In a store that says `#_write_ack_# disk` the three are synced on the files too.
- Why we had to change: workers that go on after a handler stops work on the files, and stay there when a handler starts
  again. Of 7,500 rows, two on the files and two through a handler of 0.2.6 were given 569 twice; four `tsvz popitem` loops
  222 of 1,200.
- Original design was wrong because: it read, decided, and only then took the lock it wrote under, so what it decided was
  of a file that others had changed since. Printing first kept the row from a kill, at the price of a row that two programs
  hold.
- What the lock does not answer by itself: a store read again by its name under the lock can be another file by then
  (`mv` over it, a part begun), so the file that was read must be the one that is locked. A `setdefault` that reads its row back
  from the file can find it taken: the answer is what the line it wrote reads as. On an older Linux client's SMB share the
  lock keeps the locking process's other descriptors out too: under it, read through the locked file. And between the
  deletion and the print the process has the row's only copy: a warning of its own into a closed pipe ended it there (SIGPIPE). An SMB
  client also goes on for a second with the size and time it has of a file, under the lock too: it is asked for the file's end
  first (read in Linux's source, and run on a stand-in).
- Lesson: decide under the lock you write under: look again there and decide again, where the file stands still, rather
  than try until nothing moved; check that what you looked at is what you locked; and answer from what you decided, not
  from a second look after the lock is gone.

## 2026-12-23 Only a file is a part
- Changed: a name with a part's form (`s.tsvz.d`) is a part only where a regular file is there, or a symbolic link to one, as the
  specification's §17.2 says since TSVZ 5.23. A look that fails leaves it a part, which cannot be read.
- Why we had to change: a directory `s.tsvz.d` beside `s.tsvz` was the store's last part: every write failed there and a read
  exited 1. A FIFO of such a name hung a read, and a `set` wrote its row into it and exited 0: the row was in
  no file.
- Original design was wrong because: any hexadecimal number is an ordinal, and so are names that people give (`d`, `bad`,
  `2026`); the name alone was taken for proof that a part is there.
- A link that leads nowhere stays a part: left out, a store with a part on a disk that is not mounted would read as whole,
  without that part's rows, and without a word.
- What it costs: nothing for most file systems, whose listing says what each name is; one look for a link.
- At the store's own name too: a directory `s.tsvz` beside `s.tsvz.1` failed every operation, and a `set` into a
  FIFO `s.tsvz` with no numbered part exited 0 with its row in no file. There the path was taken for the store's before
  anyone asked what stands at it. One function says it now, for every operation, before the path is opened.
- Lesson: a name is not enough to take a thing for a store's: look at what it is, and let a look that fails keep it.

## 2026-12-23 A `set` looks at no file
- Changed: a handler answers a `set`, `append` or `delete` from the state it holds. A `#_write_ack_#` or `#_member_size_#` that
  another program writes straight to the file applies once a request that reads has come upon it, as in TSVZ.py; before, the next
  `set` obeyed it. One set through the handler applies at once, as before.
- Why we had to change: each `set` asked the system for every part's stamp, and since 0.2.7 a write of another program found so had
  all that was read of the store compared: with a row appended directly to a 100 MB store every 10 ms, one client made 200
  sets a second, where 0.2.6 made 24,000. And the first findings of two of 0.2.7's three review rounds were in that look: the
  handler's own batch under way taken for another program's, then `set`s that waited for another client's sync.
- Original design was wrong because: a `set` needs nothing of the files but two advisory markers (§12.4.3), and to have them
  exact it made the look that a read makes. Each guard that made the look cheaper (one look for the requests that waited
  together, the stamp of its own appends, a batch under way that is not judged) was a state more to get wrong.
- What stays: the handler follows the files past a `#_write_ack_#` that it queued itself, as its batch may have failed, and where
  it holds no state (the store was missing at the last read), as an empty state would relax a store that says `disk`.
- Lesson: a request that needs nothing of a shared thing asks nothing of it: to have an advisory value exact at every request is
  paid by every request, and each guard that makes the look cheaper is a state that can be wrong.

## 2026-12-24 Every request words a missing store alike
- Changed: a handler's `scrub` of a store without a part answers `no such store`, as its other requests do and as the
  specification's §21.10.4 says since TSVZ 5.24. It answered `<path>: no such store`, and so did a `pop` whose store went away
  while it was made.
- Why we had to change: a client tells a missing store from one that could not be read by these words, and nothing else.
- Original design was wrong because: each request that expected a missing store turned the error into the words by itself. The two
  that passed another part's error on did not.
- Lesson: an answer that programs go by is worded in the one place that makes every answer, not by each request that expects to
  give it.

## 2026-12-24 An append looks twice at an end that is no line's end
- Changed: where a part that is not compressed does not end with a newline, or ends before the size it was said to have, an
  append lets go of it, looks again after 10 ms, and takes the end as it is only where it is still the same: then it cuts it (in a
  store), ends it (in a loose file), or, where the size still promises more than can be read, refuses the write. And it looks the
  active part up again for as long as other programs put files in its place, where it gave up after three times.
- Why we had to change: `cp new.tsvz s.tsvz` over a served store. A batch whose file the copy cut between two looks was refused, in
  200 of 200 forced rounds. Worse, and not known before: a batch that came in the middle of the copy took the copy's last bytes for
  what a killed writer had left, and cut them off, and the copy went on behind the gap. Beside one client that set without a pause, 82
  of 200 copies of 100 KB and 193 of 200 of 5 MB lacked rows afterwards. None did in the same runs with the change, and 1 of some 2,400
  in all, a copy of 50 MB that stood still for longer than the 10 ms.
- Original design was wrong because: one look at a file cannot tell what a dead writer left from what a live one is writing. And
  nothing said why three times.
- What does not do: to look again at once. The batch then lands in the middle of the copy that made the second look necessary, and the
  copy goes on over it: 161 of 200 forced writes to a store of 5 MB were answered and gone, where each had been refused before.
- What ends the turns without a count: past the second look, another turn follows only a change that another program made since the
  last one. A program that goes on ending the file within a line holds an append for as long as it does, as one that kept the lock
  would. What stays as it is does not change, so it has to be known for an answer: a link that leads nowhere, the same end twice
  (an SMB mount can go on with an old size for as long as the file is open), and a name that leads elsewhere than to the file it
  opens while neither file changes for 10 ms (on macOS `stat` of a link to `/dev/stdout` and `fstat` of what it opens give two
  devices; the first build lacked this one and went round there without end). The files' inode numbers would not tell it: a program
  can put the same two files at a name in turn, and a number is used again. Their change times do,
  where the files are moved or linked there.
- Lesson: before you cut off or give up on what looks left behind, look twice with some time between; a second try at once lands in the
  middle of what made it necessary. A loop that only others can prolong needs no count, but every state that lasts needs an answer.

## 2026-12-24 A loose row is as wide as its file says
- Changed: a row that holds a value and has fewer cells than a loose file's first keyed line is written with empty cells to that
  line's count, by every append (`set`, `append`, `setdefault`, a row put back, `Writer::append` and `append_payload`), as TSVZ.py 5.24's
  writers write it. The append looks at the file's first lines under the lock it writes under, through the locked file.
- Why we had to change: `tsvz set F.tsv x NEW` in a file of three columns wrote two cells, and TSVZ.py's strict readers left the line
  out and gave the old row of `x`.
- Original design was wrong because: tsvz-rs's reader pads what it reads, so none of its own reads showed the short line, and the
  test against TSVZ.py's reads asked its command line, which pads as well.
- What it costs: under 1 µs an append (plain, `.gz`, `.xz`), and the first block of a `.zst` (0.08 ms) or a `.bz2` (2 ms). The first page
  is 256 bytes: with 4 KiB, a `.xz` took 0.4 ms more, for text that nobody asked for. A batch for a compressed loose file is
  compressed under the lock now, as TSVZ.py does it, and others wait for that; the guess before the lock whether the batch needs a
  newline first is gone for it.
- Lesson: that your own reader reads back what you wrote proves nothing about a file that others read: read it back with the
  strictest reader that any of its other owners has.

## 2026-12-24 A scrub or a clear that a write overtook reads again under the lock
- Changed: where another program writes to a one-part store or a loose file while a `scrub` or a `clear` reads it, the next read is made
  under the file's write lock, kept until the rewrite is done, as a `delete` in a file of one column already did. That program's next
  writes wait meanwhile, and TSVZ.py's reads of the file.
- Why we had to change: up to three reads were made without the lock, and the file was rewritten only when nobody had written during
  one. A `scrub` of a `.tsvz` of 20 MB beside 10 rows a second gave up in 20 of 20 runs (`the store kept changing`), one of 200 MB beside
  a row a second in 5 of 5, a `clear` of 200 MB beside 10 rows a second in 12 of 12; so did a server's, beside a program that writes to
  the files itself. None of the same runs gives up now, and none lost a row.
- Original design was wrong because: a read made again in the same way meets the same program at the same rate. A count of tries helps
  only against what happens once, and nothing said why it was three.
- What it costs: a write that comes then waits for the read too, for a scrub's recovery copy, and in a compressed store for the
  compression, not for the rewrite alone: at 200 MB of text up to 1.9 s behind a `scrub` (`.gz` 3.7) and 0.6 s behind a `clear`
  (`.gz` 0.8). At 100 MB of text it was 7 s behind a `scrub` in `.bz2` and 15 s in `.xz`, 3 s and 2 s behind a `clear` (at 20 MB 1.4 s and
  4.6 s, 0.4 s and 0.3 s). A server's clients have always waited as long, for the whole scrub. The first read still holds nobody back.
- What it does not end: a program that takes no lock, files moved over the name faster than one is read, a system with only a classic
  lock (it goes with the first close of a read), an SMB mount that keeps reads out under a lock.
- What to watch: whatever takes the lock itself waits for good once its caller holds it. Two steps would have, the copy of a damaged part
  and a clear's deletions when a part had been added meanwhile; each has a test that hangs then. And the read goes by the file's name,
  the copy and the rewrite by the locked file: a damaged file moved to the name once the lock was taken was read, the locked one copied in its
  place, and the next try took that copy for its own and rewrote the damaged file. Now a part is copied only while it is as it was read,
  as it is rewritten only then; that also ends the copies of a part that was not damaged but in the middle of another scrub's rewrite.
- Lesson: when an optimistic try is overtaken, make the next one under the lock, not the same try again: what overtook it once comes at
  a rate.

## 2026-12-24 A copy is kept only of a part that is damaged
- Changed: a `scrub` that compacts the older parts of a store into the last of them in place keeps a copy (`<part>.damaged-<time>`), and
  says so, only where that last part is damaged. Where only an earlier one is, it makes none: that part is not rewritten, and is
  renamed at most.
- Why we had to change: it copied the part it rewrote whenever any part it had read was damaged: a healthy one, called damaged in a
  warning, and once more at every scrub where the parts stay (`#_rotate_#` is `keep`, the default).
- Original design was wrong because: the read said only that there was damage, which names a file as long as a store is one file.
- Lesson: a fact about one of several files is kept with the file's name; a yes or no about all of them is read as one about whichever
  file is at hand.

## 2026-12-24 The handler's messages leave the store's name to the client
- Changed: the message of a request that failed no longer begins with the store's path.
- Why we had to change: the command line names the store before every message, so a refusal through a handler named it twice
  (`tsvz: s.tsvz: s.tsvz: scrub skipped: ...`), the second time as `serve` was given it. TSVZ.py's handler answers a refusal without it.
- Original design was wrong because: the handler sent the library's error as it is, which names the file for a program that has only
  the error.
- Lesson: in an answer, leave out what the one who asked said in the question.

## 2026-12-24 A codec that gets no memory is a failed read or write, not a damaged member
- Changed: where the decoder of a compressed part gets no memory, the read of that part fails (`out of memory`): a command that reads
  gives the rows it has and exits 1, a `scrub`, a `clear` and an append to a loose file write nothing, and a server goes on. Where an
  encoder gets none, the write fails so, with nothing written. `Store::open` returns `Error::Io` of kind `OutOfMemory`.
  And a decoder takes the largest window that the tools make (`.zst` 2 GiB, `.xz` 1.5), not 128 MiB and 1 GiB at most:
  such a store counted as damaged too, however much memory there was.
- Why we had to change: a healthy store read as damaged, with exit 0. Under `ulimit -v`, `len` of a `.bz2` store said 0, and a `scrub`
  left a `.zst` store with a window of 128 MiB without its rows, the old bytes in a `.damaged-` copy. The same in `.xz` was hidden up to
  0.2.10, whose encoder needed more memory than the decoder, so that the scrub ended before it wrote; 0.2.11, with a smaller encoder,
  would have emptied such stores, and was made to end the program instead, `tsvz serve` too. An encoder without memory was reported as
  a codec that this build cannot read, and in `.bz2` ended the program.
- Original design was wrong because: a decoder's every error was read as "the data is not valid", the only one that the damaged-member
  rules (§16.6) speak of, and an encoder's as "no such codec". The libraries tell them apart; the wrappers dropped it.
- What it costs: a read under too little memory leaves out the rest of that part and exits 1, where 0.2.10 read on past that member with
  exit 0, and a `clear` fails there, where 0.2.10 made the store empty and dropped the markers it could not read. A damaged header that
  asks for 2 GiB has them reserved, not used, while it is read; where the system refuses them, that is such a read.
- Lesson: "I could not look" is an answer of its own. Where a call can fail for want of memory, give that another type of answer than
  "the data is bad" at the place where the library is called: a caller that acts on "bad" destroys what a later try would have read.

## 2026-12-25 A scrub reads a store as readers do
- Changed: a `scrub` of a store of several parts writes the rows that readers have, who begin at the last snapshot part. Where the parts
  before that one say otherwise, what it writes undoes them for a reader that replays every part. With a free number for the new
  part, it looks at them only where it writes something.
- Why we had to change: it replayed every part and wrote what it found. Under `#_rotate_# keep`, the default, the parts that a snapshot
  part holds stay beside it for years; one of them was removed to free space, or rotted, and a key whose deletion was in it was back in
  the next snapshot part, for good, with exit 0. A test pinned it.
- Original design was wrong because: §19.10 had given readers a shorter way to the same rows, and the scrub kept the long one, as the more
  thorough. The two ways agree only for as long as nobody touches the parts that the shorter one never opens.
- What it costs: a scrub that writes, with a snapshot part among those it holds, reads as often as before; one that writes nothing, with
  a free number for the new part, less.
- Lesson: what rewrites a store reads it as its readers do. Where they may leave a part out, what that part says is no longer a fact of
  the store, and a tool that reads it all the same makes it one again.

## 2026-12-25 A pointer file counts only while its handler holds it
- Changed: a command and the library's `Client` use the handler that a pointer file names only where a process holds the lock on that file
  (§21.2.3); else the command warns and works on the files. A `serve` that finds the file locked by such a look, whose lock is a shared one, looks
  again for 1 s; a handler holds it alone.
- Why we had to change: `cp -r` of a served store's directory copies the pointer file. It passed every check (its owner, its mode, its host,
  a socket that answers), so that `tsvz clear` of the copy emptied the original, and a `get` gave the original's rows.
- Original design was wrong because: each check asked whether the file could be trusted, and none whether it was still the one that its
  handler wrote. The lock that tells it was there, and `tsvz stop` asked for it.
- Lesson: a record that names a running thing is copied with the folder it lies in. Check that the thing holds this very record (a lock on
  it), not only that the record is well formed and the thing is there.

## 2026-12-25 A read looks whether its last part was rewritten under it
- Changed: a read of a store looks at the last part once more when it is done. Where another program wrote to it, what was read is
  compared with what is there, and a read whose bytes no longer stand (a `scrub` or a `clear` rewrote them in place) is made
  again, ten reads in all; then it is incomplete (exit 1). What the compare takes
  (a tenth of a read) is made ready only where the part was written to lately (in the last second, a larger one in the last second
  for each 100 MB, since its read takes longer); under an older one the first write costs a read more.
- Why we had to change: such a read went on in the new bytes. A `get` beside a `scrub` of a store of over 1 MB gave an old value, or a key
  that was deleted, or missed one, with exit 0. Every part but the last was looked at so, and TSVZ.py looks at the last too.
- Original design was wrong because: the last part is the one that changes all the time, by appends, which a read may overlook. That a
  rewrite changes it too was seen for the handler, which compares, and not for a command, which reads once.
- Lesson: "it changes all the time" is no reason not to look: say which of the changes matter, and tell those from the others.

## 2026-12-25 An append to a compressed store ends an open last line
- Changed: what is appended to a compressed part of a store begins with an empty line where the text of its last member ends without a
  newline. That member is decoded for it, under the lock.
- Why we had to change: the text of a part that was compressed by hand can end within a line. The first record appended was read as more of
  that line: `k` got the cells `va` and `1`, and the `a` that was set was nowhere, with exit 0.
- Original design was wrong because: an uncompressed store's end is looked at, a loose file's newline was a mend for loose files, and
  nobody asked what stands for either in a compressed store.
- What was tried first: the empty line before every batch, as a loose file gets it since 0.2.2. A checksum segment written row by row
  then held lines that its digest does not count, and `verify` called the store damaged. Loose files have no checksums.
- What it costs: the decoding of the last member at each append, which is a small one, but for the first append after a file was
  compressed by hand.
- Lesson: a mend made for one kind of file is asked of every other kind that the same step writes, and not copied where the other kind
  counts what it adds.

## 2026-12-25 A scrub removes old parts only as far as the newest marker says
- Changed: `#_rotate_#` is applied to the parts that a snapshot replaces as they say it, but no further than the active part says.
- Why we had to change: the operator turned `delete` off (`set STORE '#_rotate_#' keep`, which goes to the active part), and the next
  scrub deleted the old parts all the same, their history with them, without a word: it went by the marker of the parts it compacts.
- Original design was wrong because: the marker is a row's state in the replay, right for what a row reads as, and it was taken for the
  operator's present wish too. For a step that destroys something, the newest word counts, wherever it stands.
- Lesson: before a step that can't be undone, ask for the setting as it is now, not as it was where the data was written.

## 2026-12-25 A scrub keeps a copy of a part whose bytes or checksum it cannot write back
- Changed: a store's part with a checksum that does not match, or with bytes that are not UTF-8, is copied to `.damaged-` before it is
  rewritten, as a damaged one is, and is renamed where `#_rotate_#` says `delete`. A checksum that does not match is a warning.
- Why we had to change: the scrub dropped the checksum lines unread, the only sign that a store was damaged. And it wrote U+FFFD for the
  bytes it could not read: two keys that differ in nothing else were one from then on.
- Original design was wrong because: "damaged" was what the reader had a rule for (zero bytes, a member cut short), not what the rewrite
  loses.
- Lesson: whether a rewrite needs a backup is asked of what it writes: does it hold all that was there.

## 2026-12-25 A loose scrub keeps every line of keys that read alike
- Changed: a loose `scrub` keeps every line of a name that holds U+FFFD, in its place, where the lines of that name differ in the key's
  bytes, as TSVZ.py 5.29 does. Lines with the same bytes are one key's, and are compacted as any other's.
- Why we had to change: bytes that are not UTF-8 read as U+FFFD, so two keys that differ in those alone (a CSV file in cp1252) read as
  one, whose last line took the place of the first: for a reader with the file's own encoding a row was gone, for good.
- Original design was wrong because: the scrub dropped what no reader given the file as UTF-8 needs, and a reading that had to replace
  bytes does not know which lines are one key's.
- Lesson: where a read replaces what it cannot decode, tell the names apart by their bytes before a rewrite drops a line of one.

## 2026-12-27 `verify` exits 1 where its read met damage
- Changed: `tsvz verify`, and a handler's `verify`, answer 1 where no digest differs and the read met damaged data (§20.2.3): zero bytes in
  a line of a store, a compressed member cut short or corrupt, in a loose file too. It counts once a second look, 10 ms later, ends at the
  same place, since half of an append under way reads alike. One line says why, and `-q` leaves it. The library's `Client::verify` returns
  an error there.
- Why we had to change: `tsvz -q verify s.tsvz.gz || alert` never alerted: exit 0, and a warning that `-q` drops. (The user, 2026-12-25:
  "Exit 1 on damage (Recommended)".)
- Original design was wrong because: it answered whether a digest differs, where its caller asks whether the store is sound.
- Lesson: the exit code of a check stands for everything that the check saw: no script hears what only a warning says.

## 2026-12-27 A server looks for its pointer file before each request
- Changed: before it begins a request, a handler looks whether the path of its pointer file still names the file it holds (§21.2.3). Where
  it does not, it answers nothing, says so on `serve`'s standard error, and stops; the command finds the handler gone. A starting handler
  tries again for a moment where only looks hold the pointer file that it has just made, too.
- Why we had to change: `mv data data.old` and a new `data`: the pointer file had moved along and named the handler, which goes by the
  store's path. A `clear` of `data.old/s.tsvz` emptied `data/s.tsvz`, with exit 0.
- Original design was wrong because: the lock on the pointer file says that the handler lives, and was taken to say that it serves the store
  beside which the file lies.
- Not taken: the store held open by its folder's descriptor, which would follow the rename: every step that goes by a path (the listing, the
  recovery copy, the link of a new part) would need a second form.
- Lesson: who holds a thing by a name asks before each use whether the name still leads to it: a folder is renamed under a running program,
  and what it opens by path from then on is somebody else's.

## 2026-12-27 The socket goes to the temporary directory
- Changed: `tsvz serve` makes its socket's folder in the temporary directory, or in `/tmp` where the path would be too long for a socket or
  none can be made there. Before, a private socket went to `$XDG_RUNTIME_DIR`.
- Why we had to change: that folder is removed as its user's last session ends. A server that went on after the logout was reached by no
  command, `tsvz stop` failed, and a new `serve` said that the store is served.
- Original design was wrong because: the folder was chosen for being private, which the socket's own folder (0700) is as well.
- Lesson: what has to live as long as a process does not go into a folder that lives as long as a login.

## 2026-12-27 A row whose deletion cannot be synced is answered
- Changed: a `pop` or `popitem` that is to sync (`--sync`, or `#_write_ack_#` `disk`) does so once its deletion is written and the lock let go
  of. Where that fails the deletion stands and the row is answered, status 0, with the error (§21.9.2), and `tsvz stop` and `serve` exit 1.
  Before, the deletion was cut back and the request failed. A server says such an error among its diagnostics as TSVZ.py does, `TSVZ error:
  PATH: fsync failed: ...`, which both commands show under `-q` too.
- Why we had to change: on a disk that fails a sync the cut can fail as well. The row was then deleted for every reader, and the error did
  not name it.
- Original design was wrong because: it treated the row taken as a write like any other, where "failed" means "try again".
- Lesson: where an answer is the only copy of a thing, hand it over and say the failure beside it.

## 2026-12-27 A first part that was compressed beside numbered parts is part 0
- Changed: where the store's own name is gone and numbered parts are there, one unnumbered file under another codec's suffix, or none, is part 0
  (§20.1.3), for reads, writes and a `scrub`. It was left out, with a warning. Under `#_rotate_# delete` a `scrub` renames it, as it can be a
  copy that somebody keeps (`gzip -k`), and it does not say whose store it is.
- Why we had to change: `gzip s.tsvz`, once a store's rows go to numbered parts, took every row in it out of every read. TSVZ 5.31 reads it, and
  the specification says so.
- Original design was wrong because: "only the named file is part 0" keeps two copies of one part apart; where there is one, it hid it.
- Lesson: look for a file under the name that a common tool gives it too (`gzip FILE`), before its rows are said to be nowhere.

## 2026-12-27 A scrub keeps the line that took the defaults off
- Changed: where the last `#_defaults_#` line of a store holds no value, a `scrub` and a `clear` write one without a value. They wrote none.
- Why we had to change: a `TSVZed` with `defaults=` writes them into a file that has no line for them. After a scrub by tsvz-rs the
  defaults that a program had taken off were back, and filled the cells of the rows set since. TSVZ.py keeps the line since 5.29.
- Original design was wrong because: the state "no defaults" was written as nothing, like the state of a file that says nothing of them; to
  another program the two differ.
- Lesson: that something was taken off is a statement like the one that set it: a compaction keeps the last of either.

## 2026-12-27 A checksum that is not checked is named
- Changed: a `verify` that meets a checksum marker of an algorithm that tsvz-rs does not know (`md5`, `sha1`, `sha512`, which TSVZ.py
  checks) warns that it is not verified, once for each. A `scrub` of one part keeps a copy of the part then, and one of several parts refuses, as for
  the kinds it knows. The status of `verify` stays 0, as in TSVZ.py for an algorithm that its Python lacks (§15.3 has such a line inert).
- Why we had to change: `verify` of a store with a wrong `md5` said nothing and exited 0, and a scrub dropped the lines, the only sign of the
  damage; one of several parts compacted the lines away between two of them, and TSVZ.py's `verify` then called the healthy store damaged.
- Original design was wrong because: the line was taken for a marker that means nothing to anybody, when it only means nothing here.
- Lesson: what your program does not know can be known to another that shares the file: name it, and keep what it says or a copy of it.

## 2026-12-27 A write asks what its close would answer
- Changed: after a write that is not synced, and after the last of standard output, a copy of the descriptor is closed (not under a classic
  lock, which that would let go of). An error of it counts as the write's: a write to a part is cut back and fails, and output that was not
  taken fails the command (a `pop` puts its row back). macOS tells nothing at such a close.
- Why we had to change: NFS can hold back until the close that a share is full or over its quota. `set` exited 0, and the row was in no file; a
  `pop` printed to such a file lost its row.
- Original design was wrong because: a file closes itself in Rust, and an error of that goes nowhere.
- What it costs: nothing to speak of on a local disk (two system calls); on a network one what the close would cost right after.
- One more thing to know: by the kernel's source (not run on a share), Linux's NFS client answers every close of a file with the same error until a
  sync takes it. As first built, one that a server away for a moment had left would have failed every later append to that file from that host.
  So a sync takes it, and a write that is refused is made once more.
- Lesson: ask for the last answer that a write can get while you can still undo the write.

## 2026-12-27 A stop waits for what was taken and takes nothing more
- Changed: once it is to stop, a handler begins no request any more, and makes and answers each one that it has begun, however long that takes
  (§21.9.3), as TSVZ.py's does. A client that does not read its answer is cut off after 5 s. After a second it says what it waits for.
- Why we had to change: SIGTERM during a `tsvz scrub` of more than 5 s: the command exited 1 (`may or may not have been applied`), though the
  handler finished it, and so did the writes that waited behind it, most of them never made.
- Original design was wrong because: a time limit stood where the question is whether the work is begun. The answer to a `pop` had to be saved
  from that limit, by a second window, a mark on each connection and an engine that took put-backs alone: about 60 lines for the limit.
- Lesson: when a server stops, draw the line at what it has begun, not at a time: what is begun is done and answered, and what comes later is
  ended before it is begun; each case between the two costs a state of its own.

## 2026-12-27 A start that can be stopped has nothing to clean up yet
- Changed: `tsvz serve` reads its store before it takes the pointer file and blocks the signals, and asks first whether another handler has it.
- Why we had to change: the signals were blocked before the store was read, and looked at after it: Ctrl-C did nothing for as long as that took.
- Original design was wrong because: the pointer file came first, so an end in the middle had something to remove, and had to be held back.
- Lesson: do the long part of a start before the first thing that a stop would have to undo.

## 2026-12-27 A scrub of parts whose access lists differ changes nothing
- Changed: a part that a `scrub` writes from several parts has their access control list where all have the same one, and one group; where any has
  one and they do not, the scrub is refused. Where they do and only a new part could not have that group (a scrub by a user outside it), their
  rows go into the last of them, in place. Where a part is of another group, the others of the new part get no more than that group had. The
  copy of a damaged part is its owner's alone, whatever the part's mode, as TSVZ.py's since 5.31.
- Why we had to change: a scrub went by modes, owners and groups, which do not say who may read a file that has a list.
- Original design was wrong because: it took mode, owner and group for all that says who may read a file.
- Not taken: a list worked out from lists that differ (the least that each user and group may do in every part): the groups of each user named there
  would have to be known, and a mistake in it shows to nobody. Nor, as first built, a part left to its owner alone, with a warning: a scrub by
  another user of the group shut the owner and everybody else out of the store, with exit 0.
- Lesson: who may read a thing made of several is said by what they have in common; where that cannot be told, change nothing and say so: what
  stands serves those who read it, and a guess shuts somebody out or lets somebody in.

## 2026-12-27 A scrub keeps what others append while it reads
- Changed: a `scrub` of a store of one part, and a `clear` of a `.tsvz` one, take no lock for a read any more, but for the last of three.
  Under the lock for the rewrite they look whether the file still begins with the bytes that were read (both CRCs), and what comes after
  those goes behind the new content, byte for byte. As TSVZ.py since 5.28. A `clear` of a loose file reads again under the lock, as before.
- Why we had to change: since 0.2.10 a scrub that a write had overtaken read again with every other writer held back: up to 3.4 s at 160 MB of
  text, and 3.2 s in a `.gz` (now 1.7 s and 0.08 s, on the same busy host). And a program that takes no lock (`>>`) at 100 rows a second made a
  third of the scrubs of a 1.5 MB store give up, and all of a 3 MB one.
- Original design was wrong because: it took every write for one that makes the read worthless. An append takes back nothing of what was read, and
  a compacted part leaves a reader in the state the old one left it in anyway, since rows are appended after every scrub. A test compares the two
  byte for byte: rows that come during a scrub, and the same rows after one.
- What went: the locked second read of a scrub, and the look at the clock for a write that came a moment ago (the bytes say it).
- What is not kept: a line or a compressed member that is not whole; what comes to a file that held nothing (its first line is a header there); and
  anything where the file is as long as it was but was written to, as where a program that takes no lock is copying another file over it. The part is
  read again then. A loose `clear` takes away the lines that say how many columns the file has, so a deletion that is kept would be a row.
- What to watch: since a scrub now gets to its rewrite beside `>>`, it comes oftener to the instant between the last look at the file's length and
  the cut, in which such a row is lost: 29 rows in 14,357 scrubs beside 100 to 11,700 rows a second (beside 100 a second, reckoned from that
  instant, one row in some 5,000 scrubs that have something to cut). The copy of the new content that is there for a rewrite that fails has to
  hold the kept rows too.
- Looked at and left out: a checksum line among the kept ones, whose segment can begin in what was compacted: the first one that is read is not
  verified (§15.3).
- Lesson: before you shut others out for a step, ask what their change takes back of the work done. What only adds is taken over in the short step
  that is locked anyway. (For a `scrub`, and a `clear` of a `.tsvz`, the lock of 2026-12-24 is held for the third and last read alone, no
  longer for the second.)

## 2026-12-27 A rewrite says every row wherever a kill ends it
- Changed: a rewrite in place (a `scrub`, a `clear`, a `delete` or `pop` in a file of one column) puts the new content behind the old one and
  syncs it, then over the old one and syncs it, moves up what programs that take no lock (`>>`) have appended meanwhile, and cuts the file, as
  TSVZ.py does since 5.31 (`src/inplace.rs`). Gone are the copy of the new content beside the part (`PART.scrub-<time>-...`), the space reserved
  before the write, and the try that a row cost which came while the file was written. A write that fails still has the old bytes put back.
- Why we had to change: a SIGKILL, a power cut or an out-of-memory kill in the middle of the write left the new bytes and then the rest of the
  old ones: after 5 of 6 kills of a `scrub` of a store of several parts with 250,001 rows about a tenth of them were missing, at exit 0. And beside
  `>>` without a pause a scrub gave up (146 of 152 tries): a row that came while the file was written had the old bytes put back.
- Original design was wrong because: it looked at a reader beside the rewrite and at a write that fails, where the program is there to mend what
  it did. After a kill nobody is: the copy beside the part held every row, and no reader looks there.
- What was run: every write, cut and sync of a rewrite is recorded, and what the file holds between any two of them and at each end of a page in
  one is read, by tsvz-rs, 0.2.14 and TSVZ.py 5.30 and 5.32; so is what a disk can hold that has all pages since the last sync but one, or one alone.
- What is left, in both tools: a file that is longer until its next rewrite, with its keys perhaps in another order; and rare shapes in which a cut
  rewrite shows a row too many or a cell of another row's rules (keys that end in blanks where the strip setting changed on the way, a compressed
  part whose members split a line). Where there is no room for the content twice, the old way.
- One more thing to know: the space that was reserved before stood for two failures that remain where the content goes over the old one at once. A
  limit on the file's size (`ulimit -f`) can be below what other programs have made of the file, and a copy (`cp` on XFS) can share its blocks,
  which then need room as they are written. As first built, a scrub stopped half way there, and rows were gone. So it asks for both before
  the first byte. When a guard goes, list each failure that it stood for, and run the program against each.
- Lesson: change a file so that it is right at every step, to readers that know nothing of the change. What needs a mend needs somebody who
  comes to make it.

## 2026-12-27 A clear of several parts deletes only what it read
- Changed: a `clear` of a store of several parts writes its deletions once it holds the lock and has looked at what other programs have
  appended since its read, and deletes no key that they have written since. Where a part was written anew meanwhile it reads the store again, three
  times in all, then exits 1.
- Why we had to change: `tsvz set STORE k new` answered 0 while the `clear` read the store, and `k` was gone after it, where a new key
  stayed. In a store of one part the new value stays (0.2.14).
- Original design was wrong because: a deletion names a key, not the row that was read: behind a newer row of the key it takes that one.
- What it costs: the lock is held while the active part is read once more and compared, as a `scrub` of it does. TSVZ.py (5.32) deletes the new value.
- Lesson: before you write what a read decided, look under the lock at what came since; a deletion by name takes whatever has that name by then.

## 2026-12-27 A quiet check still says what it did not check
- Changed: `tsvz verify -q` names the checksum lines whose algorithm it does not know (`md5`, `sha1`, `sha512`), in the words of the warning that
  it gives without `-q`. The exit status stays 0.
- Why we had to change: a script that ran `verify -q` got 0 and no word for a store of which nothing had been checked.
- Original design was wrong because: `-q` drops warnings, and this was one. It is no detail of a check that was made, it says that none was.
- Lesson: what a check left undone is part of its answer, however little the caller wants to hear.

## 2026-12-27 Bulk input takes what a reader reads
- Changed: `set -`, `append -` and `delete -` on a `.tsv`-family file take each line that a reader reads as something: `#_defaults_# ` (a blank at its
  end) as the line of defaults and `#_defaults_#x` as a row, as TSVZ.py 5.32 does. Other lines that begin with `#` are comments, as before.
- Why we had to change: `tsvz read f.tsv | tsvz set g.tsv -` left such a row out without a word.
- Original design was wrong because: it copied what TSVZ.py 5.18 did with these lines, which was a slip there and is mended since. The rule beside it
  (a line is what a reader makes of it) was right for them too.
- Lesson: take over the reason of a behaviour, not one version's behaviour: ask what the other program meant, and write that rule once.

## 2026-12-27 A failed pop names its row
- Changed: where the rewrite that a `pop` or `popitem` makes of a file of one column fails, the error ends with `(job1 was not given, but can
  be out of the file)`, in the words of TSVZ.py 5.33, once the new content has begun to go over the old one. The exit status stays 1.
- Why we had to change: after an I/O error the row can be in neither place, and nothing said which one a `popitem` had taken.
- Original design was wrong because: the error said what the disk did, not what it can have cost.
- Lesson: an error names what is at stake, and only where it is: ask at which step a thing can be lost.

## 2026-12-27 `verify` looks twice, and no more
- Changed: damage counts where a second look finds the first of it at the same place, as in TSVZ.py 5.33. Up to 0.2.14 it looked until two
  looks agreed on the last of it.
- Why we had to change: beside a program that appends all the time an append is under way at every look, each at another place.
- Original design was wrong because: it compared the end of the file, the one place that changes there. What is damaged stands before it.
- Lesson: compare two looks at what cannot have moved, and the second one settles it.

## 2026-12-30 A `pop` from a job list reads as far as the list was whole as it looked
- Changed: a `pop`, `popitem` or `delete` in a file of one column fixes, once it has the lock, how far the list goes: to the end of its last whole member where it is compressed, else to the end of its
  last line (one without an end counts where nobody else has the file open, no line stands in front of it, or its key is taken anyway; and always where no lease tells that). The job is chosen, and the file planned and written, by that. What comes behind it stays there, whole or not.
- Why we had to change: `gzip -c >> jobs.tsv.gz` writes a larger block in pieces, and a `popitem` that came between two of them took the piece out as damage: its jobs were gone (2,089 of 153,600 in 20 s). And each row that `>>`
  appended while a `popitem` read had it begin again, three times at the most, then exit 1: beside a loop without a pause 94 of 95 were refused.
- Original design was wrong because: it asked whether the file had changed since the read, and took any change for one that spoils it. A row that is only added spoils nothing; and what stands half written at the end is no damage while its
  writer is there.
- What it costs: what a killed writer left at the end of a compressed list stays until a member stands behind it, or a `scrub`, where something else has the file open or that cannot be told (a share, a Mac, another
  user's file). Where nobody has it open its writer is gone, and it is damage as before: left there too, `popitem` answered 3 for ever while `keys` showed jobs of it. A text that ends within a line is waited for where something else has the file open, 1 s at most, unless what comes begins with a line end, which ends that line.
  (TSVZ.py 5.36 leaves a half block in every case, and its reads leave those jobs out too.)
- Lesson: a file that others go on adding to has no end of its own: set one at the first look, before what is still being written, and let every later step go by it.

## 2026-12-30 Who opens a file waits until it is cut
- Changed: on Linux, on a disk of the host's own, a rewrite cuts the file under a lease (fcntl(2), F_SETLEASE), as TSVZ.py 5.36 does: it is given only while nothing else has the file open, and who opens it waits until it is given
  back. Where it is refused, the cut waits as beside a program of which no pause is known (2 to 4 ms; 0.2 to 0.4 ms in a plain loose file, which shells alone append to), and asks again at each look; not for another user's file (but by root), of which no lease is had. Beside a program that keeps the file open it goes by the shorter of the last two pauses where rows come singly.
- Why we had to change: the cut looked for a moment in which the program happened not to write. Beside `gzip -c >>` for each row 7 of 1,200 scrubs lost one on CentOS 7.
- Original design was wrong because: it never asked whether the program can be kept from writing. And as first built here, a refusal was passed over and the file cut at once, just as the shell that had it open was
  about to write: beside a shell that appends with `>>` one worker with `popitem` lost 70 jobs of 62,400 (0.2.15: 60), beside `gzip -c >>` 10 of 38,400 (29); with 2 to 4 ms none. A wait of 0.1 ms was enough beside `>>`, but
  not beside `gzip -c >>` (13 of 38,400), which has the file open while it starts. It cost every `pop` beside a reader those 2 to 4 ms, and several workers on one list lost more with it where a job came every 6 ms or so (29 of 55,022, 0.2.15 1 of 55,969): a plain list's cut waits 0.2 to 0.4 ms.
- Lesson: before a moment is hidden from programs that you cannot ask, see whether the system can close it to them; and where it answers that somebody is in there just now, that is the worst moment of all: wait, as long as the slowest
  program that has just opened the file can take to write (measure it: a `gzip` that begins needs more than a shell), and ask again.

## 2026-12-30 A wait for a lock says that it waits
- Changed: `tsvz` says once on standard error that it has waited 5 s for a lock, and goes on waiting. A lock that is refused with ENOLCK (an NFSv3 mount without its lock service) fails the write as before, and the message says what ends that:
  start the service, or mount with `nolock` where one host alone writes.
- Why we had to change: where a server's lock service cannot be reached a write hung without a word and without an end; where the service was down the message was `No locks available`, which says neither what nor where.
- Original design was wrong because: a wait was taken for one behind another writer, which ends.
- What it costs: a thread beside each lock that is not had at once (on a share beside each), as a kernel that waits for a server runs no signal's handler. None where the address space is limited (`ulimit -v`): there nothing is said.
- Lesson: an error names what ends it, and a wait that can have no end says so while it lasts.

## 2026-12-30 A scrub keeps the line that a program is within
- Changed: where a plain part of a store ends within a line as a `scrub` or a `clear` reads it, that half line goes behind the new content, where its
  writer goes on with it, unless nobody else has the file open: then its writer is gone, and the half is dropped as before. It was dropped always, and
  its other half became a line that nobody wrote. While the part is rewritten the half stands nowhere, or
  begins with `##`, as every reader would take it for a row where a line end follows. In a loose file, where such a line is a row, it stayed already;
  now it also decides nothing: `k1`, the beginning of `k12`, deleted `k1`.
- Why we had to change: beside a program that writes 1,000 bytes every 5 ms, 1,158 scrubs in 60 runs left 511 lines that nobody wrote; now none in 2,129.
- Original design was wrong because: it took each line without an end for one that a killed program left. Most programs write in blocks where their
  output is no terminal, and end nearly every write within a line.
- What it costs: what a killed program did leave stays as well where that cannot be told (a share, a Mac, another user's file, a store that something else has open),
  until an append of `tsvz` or TSVZ.py cuts it off.
- Lesson: what may still be going on is not yours to clear away: put it back where its writer goes on with it, and out of sight until it can be nothing else than what it is.

## 2026-12-30 What is not in the copy gives way to itself
- Changed: the last line of a job list that has no end is out of the first copy; the new content goes over the old one with the page in which it ends written first, whole, so that the line is in the file at every moment. And
  a `popitem` no longer waits 10 ms for such a line: it is left to its program where a lease tells that something else has the list open, and is a job at once where none tells.
- Why we had to change: in the copy, an unfinished line that did not fit took the whole lines before it out of it; and the wait made four workers beside `printf '\njob'` take a third of the jobs, on a Mac one worker too.
- Original design was wrong because: it copied what can still grow, and no copy can follow that.
- Lesson: what a copy cannot hold must give way to itself: write the page it lies in first and whole.

## 2026-12-31 The plainer way to write the first copy of a rewrite went back before it was released
- Changed: nothing that was released. While 0.2.17 was built a rewrite in place wrote its first copy with one append, from the front on, in place of empty lines first and the copy over them. It
  is written as in 0.2.16 again.
- Why we had to change it back: the first form had some 770 lines of code for 970. Read again, it lacked what the old one did: line 1 of a compressed table in a member of its own (else a killed `scrub` brought deleted keys back
  for good), the rules said in front of the copy (else a kill lost `#_defaults_#`), the older rows that a strict reader reads, a line end behind a row of more than a page, what comes just before the copy, the look
  for a program that writes at places of its own. Each came back as a mend, one by one, until it had 1,046 lines and was better after a kill in one kind of file alone.
- Original design was wrong because: it was measured against the old one before those mends, and by a model that did not look for what nobody had written down: a test let rows of more than a page off, none read
  as a strict reader reads, and the test of the look had gone with the look.
- Lesson: before you build a rewrite that is to be plainer, write down each thing that the old one does and give it a test that fails without it, then compare the two like for like: the lines with all of those
  things in, and builds of one toolchain (a published binary lost half as many rows as the same code built here).

## 2026-12-31 Who appends waits for a block that is being written, before anything else
- Changed: a command that appends to a compressed store, and a `scrub` or `clear` of it, waits, before it opens or locks the file or asks a server, until the last block there is whole or nothing has come for 1 s. A server does not wait.
- Why we had to change: `gzip -c rows >> store` writes a large block in pieces, and an append between two of them broke it: all of its rows were gone, exit 0.
- Original design was wrong because: it took what stands at the end of the file for finished. For a line that has no end it already looked twice; a block has a beginning and an end as a line has.
- Why there and not under the lock: TSVZ.py's first form waited where the rows were already taken, and a kill or a file put in this one's place meanwhile lost them. A wait that holds nothing needs no guard.
- Lesson: wait before you hold, open or promise anything; who already holds others' work does not wait.

## 2026-12-31 A list's last line without its end is taken as in 0.2.16 again
- Changed: nothing that was released. While 0.2.17 was built such a line was left, and then a list's only job alone waited for, until the list had been still for 30 ms. Both went out again.
- Why we had to change it back: both were made for a script that writes a job with two commands, which was taken half, and each broke another. The first joined the line to a job that a worker put back with `echo "$job" >>`:
  in 32 of 96 lists written by `'\n'.join(jobs)`, with 0.2.16 in 1. The second lost jobs beside `printf '\njob' >>` with four workers: 26 of 14,505, with 0.2.16 none of 14,808.
- Original design was wrong because: it was not. A program between two writes and a finished list leave the same bytes, and want opposite answers.
- Lesson: before the first change of a rule that has to guess what another program means, run every script that works today by every rule, the released version first, with one worker and with several. What is worse in one of them is not built: the
  scripts get a way to say what they mean instead (`tsvz append`).

## 2026-12-31 A wait is asked for once more right before the write
- Changed: an append of a command to a compressed store looks once more under the lock, as the last thing before it writes, whether another program has begun a block since the wait, and waits again, without the lock, where one has.
  A `scrub` reads no further than the store was whole as that wait ended.
- Why we had to change: a `popitem` reads the whole store between the wait and its write, a `set` starts up: one row in 9 and one in 16 were lost beside a program that wrote blocks without a long pause. And the `scrub` took the half
  block for damage: it was refused, or left a copy.
- Original design was wrong because: it waited in the right place, before anything is held, and took the answer for good. What a program without the lock does is known for the moment of the look alone.
- Lesson: a look at what others can change is good for that moment: wait where nothing is held, and ask again, in one cheap look, as the last thing before the step that cannot be undone. And what was found whole needs no second look: work
  on that, and leave what came since where it is.

## 2027-01-01 On NFS the write lock leaves out the last byte that a file can have
- Changed: on NFS the lock on a file that is written covers every byte but the last one that a file can have (`l_len` is the largest `off_t`, not 0). It meets every lock of older versions and of TSVZ.py as before.
- Why we had to change: with two hosts on one NFS share rows that were told as written were gone under zero bytes, 40 of 283,860. Linux's NFS client takes a write lock on the whole file for a promise that its pages are
  right, and sends them whole, also where it has not seen what another host has appended.
- Original design was wrong because: it took the widest lock for the safest. What a lock covers also tells a network file system what it may do with what it keeps.
- Lesson: the range of a lock also tells a network file system what it may do with what it keeps, and each file system reads it in its own way (AFS keeps any lock but one on the whole file on its own host): change it only where it was run, and run two hosts beside each other before a store on a share is called safe.

## 2027-01-01 On NFS a lock does not make what the client keeps right
- Changed: on NFS the locked file is read with `O_DIRECT` set for as long as the lock is held (`Guard::past`), and so is a part that is opened by its name meanwhile (`lock::open`); writes go by the client's pages as before (`lock::by_pages`). What a `pop`, `popitem` or `setdefault` had read before the lock is compared once under it (`Follow::past`). A look at the file's end asks the
  server so, and the lock is taken once, not again at each look.
- Why we had to change: with the last byte left out of the lock (0.2.17) jobs still went beside a `popitem` on another host (10 of 7,185 on NFSv3), and two hosts were given the same row. Shown by traces of the client's kernel (CentOS 7): the answer to another program's `open` or `stat`, from before another host's append, comes behind the lock and counts; a page read by such a size has zero bytes
  for the rest and stays while anybody has the file open for writing; and while the server has left the file to the client (a delegation, NFSv4) it grants a lock by itself and drops no page for it.
- Original design was wrong because: it took a lock, and then a look at the end behind it, for a promise that what is read next is the file as it is. Two forms of this cure were built on that (one look past the cache; the lock taken twice), and lost 2 of 10,373 jobs on NFSv4.1.
- Lesson: NFS promises nothing for what a client kept from before. Read what decides from the server; and run such a cure beside a writer on the file server for some 10,000 rows of each kind of command, with other programs reading, on each version of the protocol, before it is believed.

## 2027-01-01 A command that goes back to a wait does so a set number of times
- Changed: before 0.2.18 was released, a command was given three go-backs to its wait for a block, and then writes; a block that came whole while the batch was compressed stays in front of it. And the wait
  for the rest of a line, which bgzip and pbzip2 write in the next block, got one bound in all: 1 s from when the command began.
- Why we had to change: beside a program that writes blocks without a pause a `popitem`, which reads the store anew after each wait, did not end, nor did a large `append -` into a compressed file;
  0.2.17 wrote at once.
  The wait for a line's end had none either: beside blocks that seldom end a line a `set` waited over 30 s and a `popitem` up to 86 s, and cut a row all the same; and in a list whose last line has no end
  each `popitem` of a worker looked like the next block, so that a `set` waited for as long as they worked, with no other program there.
- Original design was wrong because: it took a second look for free. It is not where what one turn does takes longer than the pause that the look needs: then every look finds the next block. And it took an end that
  may never come (a line's) for one that will (a block's).
- Lesson: before a step is made to go back and wait, say how often, and what it does after the last time. A wait for what may never come gets one bound in all, counted from the command's beginning, not from the last change.
