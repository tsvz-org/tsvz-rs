# tsvz-rs

A fast implementation of [tsvz-spec-v1](https://tsvz.org) in Rust: the `tsvz` command-line
tool, and the `tsvz` library crate it is built on. TSVZ stores are append-only key-value logs
in plain TSV, CSV, NSV or PSV text; see the specification and the Python reference
implementation, [TSVZ](https://github.com/tsvz-org/TSVZ).

## Install

```bash
cargo install --locked tsvz
```

(Rust 1.85 or newer; without `--locked` it can need a newer one), or download a binary for Linux (x86_64, aarch64; static) or macOS (arm64, x86_64) from the
GitHub releases. TSVZ.py also installs a `tsvz` command; both speak the same specification, so
whichever comes first on your `PATH` works the same on spec stores.

## Use

```bash
tsvz set people.tsvz alice Alice 30
tsvz get people.tsvz alice
tsvz read people.tsvz | tsvz set copy.tsvz -
tsvz verify people.tsvz
tsvz --help
```

Every operation of §20 is supported. Stores may be compressed (gzip, bzip2, xz, zstd) and split
into parts; all four digests (crc32, crc32c, sha256, blake3) are verified. `scrub` compacts a
one-part store in place. In a multi-part store it writes the parts before the active one as a
new snapshot part, linked in whole (it compacts them in place with no ordinal free, where that part
cannot be linked in, or where they have an access control list and it cannot be given their group), then
applies the store's `#_rotate_#`; writers keep appending throughout. A read begins at the last
snapshot part (§19.10.3) and does not open the parts before it; `verify` reads every part.
`scrub` and `clear` refuse parts that declare a spec version newer than tsvz implements (§6.3). A
store's path must be valid UTF-8 ([docs/limitations.md](docs/limitations.md)).

Loose files (`.tsv .csv .nsv .psv`, §20.2.4) are read as TSVZ.py's command line reads them
(`_processLine`): keys and cells without the whitespace at their end and decoded (`<sep>`, `<LF>`),
`#_defaults_#` lines that fill the empty cells after them, the last line read also without its
newline, and no row for a missing key. (One that is compressed and damaged is read by the rules for a
store, which give more of it than TSVZ.py's for a loose file:
[docs/silent-choices.md](docs/silent-choices.md).) A key you name is the cell a reader reads from it as written:
in a tab file `$'a\n'` and `$'a\t'` name only the row whose cell holds them, `a<LF>` and `a<sep>`, so
with only `a` in the file they name no row (TSVZ.py's `get` reaches `a`:
[docs/silent-choices.md](docs/silent-choices.md)); a blank at its end goes. Writes encode cells as
TSVZ.py's do, and refuse a line that would not read back as its cells (a key such as `#tag`,
a cell holding `</sep/>`), saying why; a `delete` of a key no row can have writes nothing and is
no failure. A row that holds a value and has fewer cells than the file's first row gets empty ones to as
many, as from TSVZ.py 5.24. An append ends an unterminated last line first, in a compressed file too
(TSVZ.py's joins the compressed one's). A rewrite writes each line it keeps as the file has it, but for
three things: the key a one-column `delete` puts where the line that set the column count went, and the empty line 1 and blank `#_defaults_#` line a `clear`
may write before the defaults it keeps. `scrub` keeps the lines a read of the whole file depends on, for both
command lines and for TSVZ.py's library reads that take their column count and defaults from the file, strict
(as TSVZ.py 5.5 or newer reads: [docs/limitations.md](docs/limitations.md)) or not, given no header or one, but
one that counts one column where the command line counts more (a key's last line may take the place of its first
where each of them reads the key from those two lines), and `clear` the `#_defaults_#` lines in force
([docs/silent-choices.md](docs/silent-choices.md)).

## Handler

`tsvz serve STORE` runs a write handler (§21) in the foreground: one process keeps the store
loaded and appends every write, so that many producers share one appender. While it runs, every
`tsvz` command on that store goes through it and prints what it would print on the files;
`--x-direct` works on the files instead. `tsvz stop STORE` (or Ctrl-C, SIGTERM, SIGHUP) makes
every acknowledged write durable and stops it. `tsvz stop` waits for what is under way (a `scrub`
too), and exits 1 where the handler left its pointer file (the store's folder was renamed, it was
killed, or a Ctrl-C ended a TSVZ.py handler's wait), is still there 30 s after it answered, or lost a
write it had acknowledged (a TSVZ.py handler at most warns of that) or could not sync one.

```bash
tsvz serve people.tsvz &              # --x-idle-timeout 600 stops it after 10 idle minutes
tsvz set people.tsvz bob Bob 41       # through the handler
tsvz -v get people.tsvz bob           # -v names the handler it used
tsvz stop people.tsvz
```

The handler and TSVZ.py's (`tsvz serve`, `TSVZClient`) speak the same protocol: either tool's
commands go through either tool's handler. It serves strict stores (`.tsvz .csvz .nsvz .psvz`).
Its socket is private to its user; `--x-group G` lets a group connect, `--x-mode M` sets the
socket's mode. Rust programs talk to a handler with `tsvz::handler::Client`.

When the handler goes away before it answers (it is stopped, or killed), a command that reads works
on the files. So does a `set`, `append` or `delete`, once the handler is gone (waited for 30 s at
most). Where it is still there then, and for a `pop`, `popitem`, `setdefault`, `clear` or `scrub`
(also a `delete` of a key that ends in whitespace, and records on standard input with a marker line
among them), the command exits 1: it may or may not have been applied.

`pop`, `popitem` and `setdefault` are one step, on the files, through a handler, and beside each
other, also with TSVZ.py's `tsvz`, `TSVZClient` and `tsvz serve` from 5.22 on: no two `pop`s or
`popitem`s are given the same row, and no two `setdefault`s both set a key. Not covered: a `TSVZed`'s
or `TSVZedLite`'s own `pop`, `popitem` and `setdefault`, older versions, a file system that does
not pass locks on to other hosts, and an SMB mount of a Linux client, where a row can still be given
twice and an append be lost. On the files every command reads the whole store: run many workers
on a big one through `tsvz serve`. A loose file of one column is rewritten for each row taken: keep a
queue in two.

Add jobs to a list that workers take from with `tsvz append` (`... | tsvz append jobs.tsv -`): it
takes the lock, and none is lost. A shell's `>>` can lose one as a `pop` cuts the list. With `>>`, end
each job with its line end, a list's last one too (`echo "$job" >> jobs.tsv`): a last line that has no end
yet can be taken for a job as soon as its program pauses, or be joined to the next job that is added.
`find`, `grep -rl` and `awk` write in blocks that end within a line, so beside `find ... >> jobs.tsv`
workers can be given pieces of jobs; `find ... | tsvz append jobs.tsv -` gives none (the jobs are there
once `find` has ended). Never write such a list with `>`: each `pop` meanwhile can break a job.

The row is deleted before it is printed. One that cannot be printed (a closed pipe, a full disk) is
put back, or, where it cannot be, printed on standard error, and the command exits 1. It can be lost
when the command, or the handler, is killed at the wrong moment. Where one program takes the rows and
must not lose one: `get` it, use it, then `delete` it ([docs/limitations.md](docs/limitations.md)).

After another program's append to a store that is not compressed, the next `get`, `pop` or other
request that reads has the handler compare all it has read of it (100 MB in 20 ms, on an Apple silicon
Mac in 10) before it goes on; a `set`, `append` or `delete` asks for none, and the handler's own
writes bring none. Let programs that append often to a big served store go through the handler.

On a cifs (SMB) mount from a Linux client before 7.0, commands cannot reach `tsvz serve`: they warn
and use the files, and `tsvz stop` fails (SIGTERM or `--x-idle-timeout` stops it). A command that
reads the files can fail while another process appends: run it again
([docs/limitations.md](docs/limitations.md)).

## Library

```rust,no_run
use tsvz::{Options, Record, Store, Writer};

let mut w = Writer::open("people.tsvz")?;
w.append(&[Record::from_args("alice", &["Alice".into(), "30".into()])])?;
let store = Store::open("people.tsvz", Options::default())?;
for (key, row) in store.iter() {
    println!("{key}: {:?}", row.to_vec());
}
# Ok::<(), tsvz::Error>(())
```

Appends take the same kind of file lock as TSVZ.py (an open-file-description lock on Linux,
`flock` on macOS), and the two exclude each other. Where the system refuses it (Linux before
3.15, or a file system without it), it is a classic POSIX lock, which a program that reads in one
thread while it appends in another loses for a moment when it closes another descriptor of the file:
a record it or a TSVZ.py writer appends then could be lost
([docs/limitations.md](docs/limitations.md)). A program that may run under a file-size limit
(`ulimit -f`) should ignore SIGXFSZ, as the command does: a write past the limit then fails and is cut
back, where the signal ends the program half way.

Build without the command line and C libraries with
`default-features = false, features = ["bzip2"]` (gzip and all digests are always in).

## Conformance and compatibility

tsvz-rs passes the reader, writer, cli and handler classes of the TSVZ conformance suite with
every codec, every digest, multi-part scrub and the snapshot skip claimed, and is checked
against TSVZ.py on random stores, with and without its handler. Rust and Python writers can
share a store: their file locks exclude each other. Where the specification leaves a choice open,
tsvz-rs does what TSVZ.py does, except where [docs/silent-choices.md](docs/silent-choices.md), which
lists those choices, says it departs. Benchmarks against TSVZ.py are in [bench/RESULTS.md](bench/RESULTS.md).

## Upgrading to 0.2.18 from 0.2.17

Upgrade if programs on more than one host write to one store on an NFS share, or take rows or jobs from it: each host that writes needs 0.2.18 (TSVZ.py: 5.39). Upgrade too if programs append to a store
with `>>` while `tsvz` commands write to it or a `scrub` runs. The store format, handler protocol and documented library API are as before. Restart a running `tsvz serve`.

**Worse than in 0.2.17:**

- On NFS a `pop`, `popitem` or `setdefault` reads the store from the server once more, under the lock: with 100 MB it holds that for 0.1 to 0.3 s (0.2.17: 0.02), with 1 MB as long as before. A compressed
  store, or one of several parts, is read whole under the lock: a `popitem` from a `.tsvz.gz` with 100 MB of text holds it 1.3 s and takes 2.5 s (0.2.17: 0.03 s and 1.2 s), from one whose 10,000 rows were
  each appended by itself 0.12 s and 0.21 s (0.01 and 0.13 s), from two parts 1.2 s and 2.8 s (0.01 and 1.6 s; over NFS from CentOS 7 and Rocky 8): keep a store that several hosts take from in one plain
  file. `tsvz serve` holds the lock so at each `popitem` from a compressed store, and from one of several parts it can at its first, and after a `scrub`, a `clear` or another program's write (0.2.17: not at
  all); it can then take up to a third more memory.
- On NFS a `pop`, `popitem` or `setdefault` that finds nothing to do (exit status 3, or a `setdefault` whose key is there) has the file from the server too, without the lock (0.2.17: from what the client had
  kept). A worker that polls an empty list whose file has 100 MB fetches them each time: `scrub` it now and then. `tsvz serve` does so only the first time, after a `scrub` or a `clear` and after another
  program wrote to the store; from a compressed one after its own writes too. While it does, its other clients wait: beside a program that appends, such an answer from two parts of 10 MB takes 0.1 to 0.2 s in
  the median with 50 clients (0.2.17: 0.1 ms), and a `get` from a `.tsvz.gz` with 12 MB of text 0.8 s (0.2.17: 0.5 s). Where 50 clients
  ask a `.tsvz.gz` with 10 MB of text again and again for a job or a key that is not there, while another host appends, each waits 7 to 16 s (0.2.17: 1 ms, by what the client had kept): keep such a store in one
  plain file.
- In a compressed store of two or more columns on a disk of the host's own a command waits for up to 1 s where the last block ends within a line, for the block that ends it: beside bgzip before 1.17 and pbzip2, where 0.2.17 cut
  that line in two, and also where a script writes its blocks without a line end or with it in front, where 0.2.17 cut none (`printf "\nk\tv" | gzip -c >> store`; beside such a loop without a pause four
  workers' `popitem`s took 7 rows a second, 0.2.17: 90). End each block with its line end (`printf "k\tv\n" | gzip -c >> store`), and no command waits so. Nor does one in a list of one column.
- In such a store on a disk of the host's own a command that finds another block begun as it is about to write goes back to wait for it, three times at the most: a `popitem` from 500,000 rows beside blocks in pieces without a
  pause took 2 to 4 s (0.2.17: 1 s), and four workers took two thirds as many rows a second.
- `tsvz serve` built with glibc (`cargo install`; not the static binaries of the GitHub release) answers fewer `set`s where many clients send them without a pause: 32 clients got 180,000 to 300,000 answers a
  second in all (0.2.17: 385,000 to 425,000).

**Better:**

- **On NFS programs on several hosts can write to one store, the file server among them.** Under its lock a command now reads the file from the server, not from what the client keeps of it. With 0.2.17 a
  job that `tsvz append` had added could be lost beside a `popitem` on another host (23 of 97,157), and two hosts could be given one row (6 of 39,956) or both win a `setdefault` (2 of 5,867); now none of
  that in 912,000 rows beside a writer on the file server, nor in 226,000 between two clients (CentOS 7 and Rocky 8, NFSv3 and v4.1). What a shell's `>>` appends there can be lost as before. And programs on NFSv4.1 can still hang for minutes, as in every
  version: mount the share as NFSv3 (`vers=3`; [more](docs/limitations.md#a-scrub-or-clear-beside-a-program-whose-writes-no-lock-holds-back-can-give-up-or-lose-a-row)).
- **On NFS `popitem`, `pop` and `setdefault` ask the server once more before they say that there is nothing to do.** With 0.2.17, on a host where another program kept the store open for writing (`exec >> store`, also where it
  wrote nothing), `popitem` gave one of 121 jobs that another host added in a minute, and said for the rest that the list was empty (exit status 3); now it gives them all (CentOS 7). A `get` or
  a `read` [can still miss such rows](docs/limitations.md#on-nfs-a-get-or-a-read-can-miss-rows-that-another-host-added).
- **A write of `tsvz` beside a program that writes in blocks (`prog >> store &`) no longer loses its own row.** 0.2.17 lost 150 of 1,600,000 where a block that ends within a line came right before
  it: the row went on in that line. Now it is written once more behind an empty line (none lost of 2,200,000): such a row stands in the file twice, which `tsvz` reads as one, and `awk` and `wc -l`
  count as two. The program's own line is still broken.
- **On a disk of the host's own a compressed block that begins while a command is at work is waited for too:** `set`s beside blocks written in pieces lost 4,300 of 924,000 of their rows (0.2.17: 76,000 of 934,000), `popitem`s 10,200 of
  1,850,000 (184,000 of 1,833,000). One `scrub` beside them is no longer refused (`the store kept changing`), but for blocks that begin with the line end, and leaves no `.damaged-` copy of a block that is
  only half written. `tsvz serve` and the library do not wait, and on a network mount (NFS, SMB, Lustre) no command does: there the rows of a block that is being written
  are still lost. `tsvz append store.tsvz.gz - < rows` in place of `gzip -c rows >> store.tsvz.gz` loses none (on SMB with one writer).
- **Beside bgzip before 1.17 and pbzip2 far fewer rows are cut in two** (not on a network mount; [docs/limitations.md](docs/limitations.md#a-command-beside-bgzip-before-117-or-pbzip2-can-cut-a-row-in-two)).
  `... | tsvz append store -` in place of `... | bgzip -c >> store` cuts none.
- **`tsvz serve` built with glibc no longer keeps a copy of its store for each client**, where it reads it again, as at each change of a compressed one: with 10 MB of text in a `.tsvz.gz`, behind 50 clients and
  beside a program that appends, it takes 130 MB (0.2.17: 1.4 GB and more).
- A write that fails on a full disk cuts off its own bytes alone, and a command that has waited for a block no longer stands at its message where standard error is full and nobody reads it (but under
  `ulimit -v`).

## Upgrading to 0.2.17 from 0.2.16

Upgrade if programs on more than one host write to one store on an NFS share, the file server itself among them, and do so on each host that writes: what goes wrong is done by the client that has an
older version. Upgrade too if programs add rows to a compressed store on a disk of the host's own with
`gzip -c rows >> store` while `tsvz` commands write to it. Job lists work as in 0.2.16, but
where the system gives no leases (`fs.leases-enable=0`): there a last line without its end is a job at once, also behind another. The store format, handler protocol
and documented library API are as before. Restart a running `tsvz serve`.

**Worse than in 0.2.16:**

- A `set`, `append`, `delete`, `setdefault`, `pop`, `popitem`, `scrub` or `clear` in a compressed store can wait: as long as somebody goes on writing a block into
  it in pieces (it says so once after 5 s; killed meanwhile, it has written nothing), and 1 s behind a block that a killed program has just left. Beside programs that
  write one whole block after another it goes on at the third look in a row that finds one. In a list of one column a `pop`, `popitem` or `delete` does not
  wait. A command within 2 s of a large block also reads that block (4.6 s for 250 MB of text in `.bz2`).
  A `set`, `append`, `delete`, `setdefault`, `pop` or `popitem` in a compressed store now lists its folder: 1 to 2 ms more for each in a folder of 20,000 files,
  some 10 ms in one of 100,000. One program alone that makes one `set` or `append` after another there is up to about a tenth slower.
  None of this on a network mount of a Linux host (NFS, SMB, Lustre), nor, but for the listing, in a `.lzma` store: there a command does not wait, as in 0.2.16. On NFS each write asks the server one to three short questions more.
- A `tsvz serve` that runs as a container's own `nobody` (user 65534), where the container has numbers for only some users, serves that user alone: others read and
  write the files themselves, with a message.

**Better:**

- **A `set` or `append` on one host no longer puts zero bytes over the rows that another host has just written to the same store on an NFS share.** Up to 0.2.16 a row that `tsvz set` or `append` had written under the lock, and told as written, could
  be gone a moment later: Linux's NFS client sends whole pages while the whole file is locked, with zero bytes for what it has not seen. With four loops of `set` on the file server beside four on a client
  40 of 283,860 rows went so from a `.tsvz.gz`, and 65 of 215,242 from a plain store. On NFS the lock leaves out the last byte that a file can have now, which ends that (none of 266,877 in a `.tsvz.gz`); it goes
  on excluding every lock of older versions and of TSVZ.py. `tsvz verify` tells such a place in a plain `.tsvz`, `.bz2` or `.zst` store (exit 1); in a `.gz`, `.xz` or `.tsv` one often only a checksum does (exit 4).
  Rarely a row could still be lost there, until 0.2.18.
- **A block that is being written as one of these commands begins is no longer broken,** on a disk of the host's own: the command waits until the block is whole, or
  nothing has come for 1 s. Up to 0.2.16 it wrote between two pieces of it, and the block's rows were lost. On a network mount a command does not wait, as in 0.2.16:
  a block that another program is writing there is still broken. A block that begins while the command is at work still can be, and a `pop`, `popitem` or
  `scrub` is at work as long as it reads the store: beside a program that wrote a block into a `.tsvz.gz` each 0 to 30 ms, `set`s one after another lost 12,000 of 227,000 rows (0.2.16: 142,000 of
  245,000), `popitem`s 12,000 of 207,000 (17,600 of 206,000; with four workers as many as before). A `tsvz` command waits also where a `tsvz serve` has the store; a program that uses the library does not
  ([what is left](docs/limitations.md)): give your rows to `tsvz append` too (`... | tsvz append STORE -`).
- On a compressed list of many small blocks (one `gzip -c >>` for each job) a `popitem`, `pop` or `delete` takes no more processor time than with 0.2.15 again
  (0.2.16: about 40% more); and from a plain list whose last line has no end (`printf "\nJOB" >>`), while another program holds it open, a `popitem` takes 20 to
  40% less than with 0.2.16.
- A command whose warnings nobody reads (`2>&1 | less`) no longer keeps others from writing: it says them once its lock is gone, a `pop` or `popitem` once its row
  is printed.

## Upgrading to 0.2.16 from 0.2.15

Upgrade if scripts take jobs from a list of one column (`tsvz popitem`, `pop`, `delete`) while others append to it with `>>` or `gzip -c >>`, or `scrub` stores
that programs append to with `>>`. The store format, handler protocol and documented library API are as before. Restart a running `tsvz serve`. Install with
`cargo install --locked tsvz` (without `--locked` it fails on Rust 1.85 to 1.87).

**Worse than in 0.2.15:**

- Half a line that a killed program left stays through a `scrub`, or a `clear` of a store of one part, where something else has the store open, or that cannot
  be told (a share, a Mac, another user's file). Reads warn of it. The next `>>` row joins it: that row is lost and the half line's key gets a wrong value.
  `tsvz set` or `append` still cuts it off.
- A `popitem`, `pop` or `delete` in a list, and a `scrub` or `clear`, take longer while something else has the file open (`tail -f`, a logger, another worker):
  under 1 ms on a plain list, some milliseconds on a compressed one or a store. So several workers on one list take fewer jobs a second: with four, up to a
  quarter fewer on a plain list, about a third as many on a compressed one. On a compressed list of many small blocks (one `gzip -c >>` for each job) a
  `popitem`, `pop` or `delete` takes about half as long again, also when nothing else has it open.
- On a compressed list that something else holds open one worker can lose more of the jobs that `gzip -c >>` adds at an even pace: 13 of 10,000, 0.2.15 none;
  `tsvz append` loses none.
- After `printf "\nJOB" | gzip -c >>`, which leaves the last line open, each `popitem`, `pop` or `delete` waits 10 ms where something else has the list open: all
  workers together then take under 100 jobs a second, and a list that fills faster grows. Write the line end last (`echo JOB | gzip -c >>`; the first one
  behind a line that is still open joins it), or use `tsvz append`.
- A block that a killed writer left at the end of a compressed list, held open elsewhere or where that cannot be told: reads show its jobs, `popitem` and `pop`
  exit 3 for them and `delete` exits 0 leaving them, until another program appends or a `scrub` runs.
- A `pop` or `popitem` that is killed on an NFS share while others append loses the job that it was taking far more often: it is out of the list for some 1 s there
  before it is printed. 187 of 200 kills on NFSv3, 64 of 200 on NFSv4.1 (0.2.15, which mostly gave up before it took one: 20 and 15). No other job goes.
- In the instant of a cut, a program that opens the store without waiting (`tar`, `gzip -c STORE`, `xz -c STORE`) is told `Resource temporarily unavailable`:
  run it again.
- In a user namespace (a rootless container, `PrivateUsers=`), a `scrub` of a store of three parts or more can exit 1, writing nothing
  ([when, and the way out](docs/limitations.md)).

**What a script would notice:**

- A `popitem`, `pop` or `delete` in a list ends beside a program that goes on appending (0.2.15 gave up after three tries, exit 1). On an NFS share, where that was
  most calls, about as many jobs are lost without a word as before, in the instant of the cut: 10 of 3,684 (0.2.15: 12 of 3,701); from a script on another host far more, 31 as
  141 were taken (0.2.15: 13 as 50 were). `tsvz append` loses none. And programs on NFSv4.1 can still hang for minutes, seen with CentOS 7 and Rocky 8 as the client ([the way out](docs/limitations.md)).
- A `popitem` leaves a last line with no end yet to the program that has the list open, and gives the job in front of it. A job being written can still lose its
  front: with nothing in front of it, where its beginning is the name of a job being taken, with two `>>`, in a compressed list with a pause over 10 ms, and,
  as in 0.2.15, with a pause of a millisecond on a share, a Mac or another user's file. A compressed list that a program goes on writing within a line for 1 s
  is refused, exit 1.
- `popitem first`, `pop KEY` and `delete` in a list on a share beside a program that appends no longer double the file each time, as they could (0.2.15: 15 MB after 20 of
  them in a model of a share, from 300 jobs). It still grows with each (1 MB after 20 on NFSv3), and the next one with nobody appending takes all of that out, also what 0.2.15 left.
- A killed `pop` in a list costs no other job than the one it takes ([rare shapes](docs/limitations.md) aside).
- Beside a `gzip -c >>` that is writing a block, they keep it and take from in front of it (else exit 3); a `delete` of a job inside it
  exits 0 and leaves it: run it again once the writer is done. 0.2.15 lost the block's jobs.
- A shell's `>>` now waits while a rewrite cuts the file, where nothing else has the store open (Linux, local disk, your file);
  [else a row can still be lost](docs/limitations.md), but not by `tsvz append`.
- Never write a list that workers take from with `>`: each `pop` can break a job ([limitations](docs/limitations.md)).
- A `scrub`, or a `clear` of a store of one part, keeps an appending program's half line while it has the file open; a kill or failed write midway can still
  cost that line, or leave a piece of it as a row. Stop the program first for every other write to the store, a `clear` of a loose file or of several parts,
  and a `scrub` or `clear` of a [compressed store](docs/limitations.md): they still break the line or lose the block.
- A `pop` or `popitem` in a list that fails, or that a Ctrl-C, SIGTERM or SIGHUP ends, names its job and says whether that can be out of the file.
- A `scrub`, `pop` or `delete` refused for want of room changes nothing and says how much it takes.
- A write that waits 5 s for a lock says so once (not with `-q` or under `ulimit -v`) and goes on waiting; on NFS without a lock service a failed write says
  what ends that.

## Upgrading to 0.2.15 from 0.2.14

Upgrade if you `scrub` stores where a job can be killed or the power can fail, or `clear` a store of several parts that programs
write to. The store format, the handler protocol and the library's documented API are
as before. Restart a running `tsvz serve` after upgrading.

- **Before you delete a `PART.scrub-<time>-...` copy that an older version left** (`find DIR -name '*.scrub-*'`): it may hold the
  only copy of rows that a killed `scrub` lost. Compare `tsvz read` of it and of the store: where the store lacks a row of
  the copy, or reads an older value, and nobody wrote or deleted it since that `scrub`, set the copy's. None is written any more, nor the
  warnings about them.
- **A script that reads the file itself, without `tsvz`,** can meet empty lines, lines that begin with `#` and each row twice while a
  `scrub` or `clear`, or a `delete` or `pop` in a file of one column, runs, or after a killed one: a job list read so can run a job twice.
- **A `scrub`, or a `delete` or `pop` in a file of one column, that is killed no longer leaves other rows missing,** with room
  for the new content twice. The new content goes behind the old one first, then over it, then the file is cut. After a kill the file is longer until its next
  `scrub`, holds rows twice, and can list its keys in another order; a compressed part then reads as damaged (a warning, `verify`
  exits 1, under `#_on_corruption_# stop` reads too) with every row in it, and the next `scrub` keeps a `.damaged-` copy: `scrub` it before you write to it again. TSVZ.py up to 5.30 stops at such a place in a
  compressed `.tsv`-family file: read that with 5.31 or newer. In rare shapes a kill or a power cut can still leave a row too many
  or a deleted one back, an older value or a changed cell, a power cut in a compressed part also a missing row
  ([docs/limitations.md](docs/limitations.md)). A killed `pop` can still lose the row that it took, and a killed `clear` can leave rows. On a share that is mounted `sync`
  (or `noac`) a kill can also leave a line that nobody wrote.
- **It needs room for the new content a second time** (up to twice that where rows are 2 KiB or longer). Without it (a full disk,
  a quota, `ulimit -f`) a store of one part is written over at once, without a warning, and a kill can then leave it half written, with a line in
  it pieced together from two. One of several parts is left as it was, exit 1, as is one whose content gets longer where the disk has not the blocks
  that it adds and one more; and so, on a full disk or over a quota, is any store on btrfs, ZFS, bcachefs, a network mount (NFS, SMB, Lustre, GPFS, sshfs and others)
  or a Mac (on NFS already with less than one write block, often 1 MiB, free) ([docs/limitations.md](docs/limitations.md)). On btrfs and ZFS it needs that
  room twice, for the copy and for the content once more, and so does a `delete` or a `pop` in a file of one column, a job list, on a network mount of Linux: without
  it the command exits 1 and the job stays in the list (the last job of a plain list goes without it). On all of these the room is tried first, with a file beside the store
  (`.tsvz-room-<number>`) that goes again before the store changes. A kill can leave it, with rows in it: the next rewrite of the same file removes it, or
  you do; once another file has been moved into the store's place (`mv`), remove it by hand (the number in its name is that of the file that was there).
  A write that fails before the cut is undone; on a share whose server writes each block anew (btrfs, ZFS), and nearly full, a `scrub` or a `clear` can
  still fail half way, and leave a line that nobody wrote; on a mount with `sync` so can a `pop` or a `delete` from a job list, some of which did with room
  for 4 times the list. There, make room, or run `tsvz` on the server itself.
- **A `scrub` gets through beside a program that appends whole lines with `>>`,** however fast, to a store of some MB too, where 0.2.14 mostly gave up.
  What comes in the instant of the cut is lost, with exit 0 and no message: beside scripts and loggers that is rare, as before (5 of 7,500 `scrub`s). Beside
  thousands of rows a second, where 0.2.14 gave up and lost none, it is not: 41 of 600 beside 10,000 a second ([docs/limitations.md](docs/limitations.md)).
  Beside a program that never pauses, and now and then beside a steady 1,000 rows a second or more, the `scrub` finds no moment for the cut within 1 s, while
  others wait for it: a plain store then loses no row but stays longer, by about its own length and once more with each such `scrub`; a compressed one is cut
  all the same, and can lose a row. On Linux, on NFS a `scrub` beside a program on another host that appends more than some 30 rows a second exits 1 and
  changes nothing (0.2.14 exited 1 too, but often lost rows).
- **On NFS, `>>` from another host than the one that scrubs is still not safe.** A `scrub` on Linux keeps nearly every such row now, where 0.2.14 lost rows in
  93 of 840 `scrub`s beside 2 to 20 rows a second (now 3); but NFS has no append of its own, and two hosts that use `>>` write over each other, whatever runs. In
  jobs on many nodes write with `tsvz append`, whose lock all of them see, or `scrub` when none of them runs.
- **A `clear` of a store of several parts keeps a row that `tsvz` or TSVZ.py writes after it has read the newest part,** a new value of an old
  key too: 0.2.14 deleted that one.
- A `scrub` takes up to a sixth longer (100 MB: 2.0 s for 1.9; a `.tsv` 1.8 for 1.6), and no more memory where rows are short. Other writers
  wait longer for it (0.80 s for 0.53; a `.tsv` 0.41 s for 0.12). Where the room is tried first, the new content is
  written once more, on btrfs and ZFS twice, as for a job list on a share (100 MB on a local disk of a busy machine: 0.1 to 1 s more, by how busy the disk
  is; on a share, what the network takes for it). A `pop` from a file of one column
  syncs two or three times, not once, and once more where the room is tried: keep a queue in two columns. Reading a compressed store of many one-row appends takes about a tenth longer, until it is scrubbed.
- For scripts: `verify -q` names the checksum lines that it does not check (`md5`, `sha1`, `sha512`) on stderr, so cron mails it;
  the exit code stays 0. `setdefault STORE ' ' v` on a `.tsvz`, `.csvz`, `.nsvz` or `.psvz` store that strips blanks (the default) exits 3 and writes nothing: it
  printed a row that no read shows. Bulk input to a `.tsv` takes `#_defaults_# ` as the line of defaults, which changes how rows
  read, and `#_defaults_#x` as a row: both were left out without a word. A `pop` from a job list whose rewrite fails names the row
  where it can be out of the list. In a rootless container a `scrub` of several parts can exit 1 over an access control list, and
  says what to do. On a Mac, a write to NFS waits for the server's disk (not run).

## Upgrading to 0.2.14 from 0.2.13

Upgrade if you `scrub` or `clear` stores that programs write to, run `verify` in a script, or keep `tsvz serve`
running. The store format, the handler protocol and the library's documented API are as before.

**Before you upgrade:**

- Move away a compressed copy (`s.tsvz.gz`) kept beside numbered parts (`s.tsvz.1`) where there is no `s.tsvz`: it is
  read as the first part now, and rows that no later part replaces come back. One that the user cannot read makes most
  commands exit 1.
- A `scrub` of a store of several parts now exits 1 and writes nothing where a part before the newest holds `md5`, `sha1`
  or `sha512` checksum lines. So it does where one of the parts before the newest has an access control list (`setfacl`,
  Linux) and those parts do not all have the same list and group: give them one of each, or no list. A part that 0.2.13's
  `scrub` wrote may lack the others' list and, where it ran as a user outside their group, their group. As root:
  `chgrp --reference=GOOD THAT_PART`, then `getfacl GOOD | setfacl --set-file=- THAT_PART`.
- A job that collects `.damaged-` copies must run as their owner, or as root: their mode is 0600 now.

**After:** restart a running `tsvz serve` with `tsvz stop`, not a signal: on a signal 0.2.13 cuts off a `scrub` of more
than 5 s.

**Exit codes and output that a script may notice:**

- **`tsvz verify` exits 1 where the store holds damaged data** (zero bytes in a line of a `.tsvz`, `.csvz` or `.psvz`
  store; a compressed member that is cut short or fails its check, in a loose file too). It exited 0, with a warning. A
  checksum that does not match is still 4: test for any code but 0. A slow `gzip >>` under way looks like damage:
  verify again. (`Client::verify` returns an error on damage.)
- **A `pop` or `popitem` whose deletion could not be synced** (`--sync`, or `#_write_ack_#` `disk`) prints its row and
  exits 0, with the error, `-q` or not: the row is out of the store. It exited 1. `tsvz stop` and `serve` exit 1 then.
- With `-q`, a command that could not read the whole store says so (it exits 1, as before).
- On Linux, a write that a full or over-quota NFS share refuses only as the file is closed fails. It exited 0, as it
  still does on macOS.
- A write whose rows go to a part that is numbered like a backup (`cp s.tsvz s.tsvz.1`, `.20261224`) warns, at each
  command: such a copy is a part of the store and takes every later row. Name copies `s.tsvz.bak`. A store numbered 1,
  2, 3 on purpose is warned too (`-q` drops it).

**`scrub` and `clear`:**

- **They hold other programs back while they rewrite, no longer while they first read** (a store that keeps changing
  under them is held for a later read), and keep what those append meanwhile. So a row that comes during a `clear` of a
  store of one part is there after it (of several parts, only a row of a new key is; a loose file is still cleared of
  it), and a `scrub` gets through beside `>>`. A row that `>>` writes in the very instant of the cut can still be lost,
  and a `scrub` now gets to that instant more often; `>>` without a pause can still stop a `scrub`
  ([docs/limitations.md](docs/limitations.md)). A served store answers nothing else until its `scrub` or `clear` is
  done, as before.
- Checksum lines of a kind that tsvz-rs does not know (`md5`, `sha1`, `sha512`, which TSVZ.py checks) are named:
  `verify` warns that they are not verified and still exits 0 (`-q` drops the warning: check such a store with TSVZ.py).
  A `scrub` of one part first copies it to `PART.damaged-<time>`, at every scrub that meets them (nothing removes the
  copies), and fails where it cannot.
- Where the parts before the newest have an access control list, a `scrub` by a user outside their group rewrites the
  last of them in place, where 0.2.13 wrote a new part: that part's older values go, whatever `#_rotate_#` says.

**`tsvz serve`:**

- **It stops at the next request once the store's folder was renamed or `STORE.serve` is gone.** It went on with whatever
  was at the old name: a `clear` of the renamed store emptied what had taken its old name. The server does not make the
  request that finds it so: a `get` or `set` then works on the files, a `pop` or `clear` exits 1.
- **SIGTERM or Ctrl-C cuts off no request that the server has taken up:** it makes and answers each first, however long
  that takes, and a second signal does not hurry it. A request still on its way is not made: a `get` or `set` then works
  on the files, a `pop` exits 1. Give it time before a SIGKILL (systemd's `TimeoutStopSec`), which can leave a `scrub`
  half done. SIGTERM or Ctrl-C while `serve` still reads its store ends it at once.
- **Its socket is in the temporary directory** (`$TMPDIR`, else `/tmp`), not under `$XDG_RUNTIME_DIR`, which goes as its
  user's last session ends: no command reached the server any more.
- A client that sends to it without a pause can be served up to about a fifth slower: the server looks for `STORE.serve`
  before each request.

**Also:** `gzip s.tsvz` in a store of several parts no longer takes its rows out of every read: the first part is read
under its new name, and a `scrub` under `#_rotate_# delete` renames it instead of deleting it.

Upgrading from 0.2.12 or older: [docs/upgrading.md](docs/upgrading.md) has the notes of each version up to 0.2.13.

## License

GPL-3.0-or-later.
