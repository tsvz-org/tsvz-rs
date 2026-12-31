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

## Upgrading to 0.2.17 from 0.2.16

Upgrade if programs add rows to a compressed store with `gzip -c rows >> store` while `tsvz` commands write to it. The store format, handler protocol and
documented library API are as before. Restart a running `tsvz serve`.

**Worse than in 0.2.16:**

- A `set`, `append`, `delete`, `setdefault`, `pop` or `popitem` in a compressed store can wait: as long as somebody goes on writing blocks into it (it says so
  once after 5 s; killed meanwhile, it has written nothing), and 1 s behind a block that a killed program has just left. In a list of one column a `pop`,
  `popitem` or `delete` does not.

**What a script would notice:**

- **Such a command no longer breaks a block that is just being written:** it waits until the block is whole, or nothing has come for 1 s. Up to 0.2.16 it wrote
  between two pieces of it, and all the block's rows were lost. A `tsvz serve` does not wait for a client of its own, nor does a program that uses the library
  ([what is left](docs/limitations.md)): give your rows to `tsvz append` too (`... | tsvz append STORE -`).
- A killed `scrub`, `pop` or `delete` no longer leaves a long run of empty lines, which made TSVZ.py's next read slow, and fewer of such kills leave a row too
  many or an old one.
- Beside a program that appends in blocks, no read of a `.tsvz` store sees half of a line as a row while a `scrub` cuts the file.
- On a compressed list of many small blocks (one `gzip -c >>` for each job) a `popitem`, `pop` or `delete` takes no more
  processor time than with 0.2.15 again (0.2.16: about 40% more), and on a plain list whose last line has no end (`printf "\nJOB" >>`) a `popitem` 20 to 40% less.
- A command whose warnings nobody reads (`2>&1 | less`) no longer keeps others from writing: it says them once its lock is gone.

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
  141 were taken (0.2.15: 13 as 50 were). `tsvz append` loses none. And several workers on NFSv4.1 can still hang for minutes with CentOS 7 as the client ([the way out](docs/limitations.md)).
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

## Upgrading to 0.2.13 from 0.2.12

Upgrade if you `scrub` stores, copy or snapshot the folder of a served one, or have stores that are closed to some
users of the machine.

Stores, the handler protocol and the library's documented API need nothing. Restart a running `tsvz serve`
after upgrading.

- **A `scrub` of a store of several parts no longer brings deleted keys back.** If you scrubbed one after an old
  part was removed or damaged, look for such keys: that `scrub` could bring them back, with exit 0.
- **A copy of a served store's directory (`cp -r`, a snapshot) is now a store of its own.** Commands on the copy went
  to the original's server: a `clear` of the copy emptied the original. TSVZ.py's up to 5.28 still do: remove the
  copied `STORE.serve`.
- **A read that a `scrub` or `clear` overtakes is made again** (ten reads, then exit 1); it could give old or
  missing rows with exit 0, and one that begins and ends while the file is being written over still can
  ([docs/limitations.md](docs/limitations.md)). Beside a program that appends directly, a read takes up to 40%
  longer.
- **Before a `scrub` rewrites a store part with a wrong `crc32`, `crc32c`, `sha256` or `blake3` checksum (now warned
  of; other kinds are not checked) or bytes that are not UTF-8, it copies it to `PART.damaged-<time>`** (the whole
  part, at every scrub that meets such bytes; nothing removes the copies), and fails where it cannot.
- **A `scrub` no longer deletes old parts once `#_rotate_#` says `keep` or `rename`.**
- **Ctrl-C, SIGTERM and SIGHUP wait until the part being rewritten is whole;** cut there, a store of several parts
  could read without some rows.
- **A row that `>>` appends during a `scrub` is kept,** but for the rare cases in
  [docs/limitations.md](docs/limitations.md).
- **An append to a compressed store no longer joins a last line that lacks its newline** (TSVZ.py still does).
- **A write past a file-size limit fails** (exit 1, store as before), where it ended the command half way.
- New warnings: a part 0 that is left out (`gzip s.tsvz` in a store of several parts), two parts of one number,
  and, in `-` input, bytes that are not UTF-8 and empty keys.
- Also: a one-part store is scrubbed where you may not write its directory (with no recovery copy; not where it
  needs a `.damaged-` one); a `rename` rotation needs no hard links, and stops, with a warning, at a taken name; a
  file system that cannot sync takes writes; `tsvz serve` uses one descriptor a client; `setdefault` prints a
  final tab as `get` does; `Client::delete(&["-"])` returns; a rotation, or a dead link before a snapshot part,
  no longer fails a read; a loose `scrub` keeps every line of two keys that read alike because they are not UTF-8
  (two cases are left: [docs/limitations.md](docs/limitations.md));
  32-bit builds read `.zst` windows up to 1 GiB.

## Upgrading to 0.2.12 from 0.2.11

Stores, the handler protocol and the library's documented API need nothing. Restart a running `tsvz serve`
after upgrading.

- **Where there is no memory to read or write a compressed store (a tight `ulimit -v`), a command fails with `out of
  memory`, exit 1, and leaves the store as it is;** `tsvz serve` answers so and goes on, and the library's `Store::open`
  returns that error. `read`, `get`, `keys` and `len` first print what they could read: exit 1 says that it is not the
  whole store. 0.2.11 ended the program (`Aborted`, exit 134) or took a healthy `.bz2` or `.zst` store for damaged:
  `len` counted too few rows, and a `scrub` could leave a `.zst` one without them, with exit 0. Where there is no memory
  for the rows themselves, or for the codec of a `.gz` store, the program still ends, and the store reads as before.
  A `.zst` part whose header is damaged can ask for as much as 2 GiB: on a machine that has less, a read stops there
  ([docs/limitations.md](docs/limitations.md)).
- **A `.zst` store with a window over 128 MiB (`zstd --long=28` and up, of a large file or a pipe) is read, as by TSVZ.py
  from 5.21 on,** and an `.xz` one with a dictionary of 1 GiB or more. They counted as damaged, however much memory
  there was: `len` said 0, and a `scrub` left them without their rows, with exit 0. (On a 32-bit system such a `.zst`
  store still counts as damaged.)
- **After a `scrub` that took a healthy store for damaged, the copy beside it, `<part>.damaged-<time>`, holds the rows.**
  It is not read under that name: copy it to one with the store's own ending and read that with 0.2.12
  (`cp s.tsvz.zst.damaged-<time> old.tsvz.zst`, then `tsvz read old.tsvz.zst`). Do not move it over a store that was
  written to since: the newer rows are only in the store. In a store of several parts, an old part with no such copy
  still holds its rows itself (`rename` puts `.rotated` in its name): copy and read it the same way.
- One `scrub` of a store of several parts says once, not two or three times, that a line of it is damaged.

## Upgrading to 0.2.11 from 0.2.10

Stores, the handler protocol and the library's documented API need nothing. Restart a running `tsvz serve`
after upgrading.

- **Behind a `scrub` of a large compressed store beside a busy writer, other programs wait less:** the store is
  compressed on several cores, not on one: one for each 8 MB of text at most, fewer where a row or
  `#_member_size_#` is over 1 MB. For 100 MB of text on 32 cores and a fast disk they wait about 4 s in `.bz2` and
  in `.xz` (0.2.10 in the same runs: 7 and 19 s) and 1 s in `.gz` (2 s); on 4 cores 5 s in `.bz2` and 6 s in `.xz`;
  on one core, and under `ulimit -v`, as long as before. A large `set -` or `append -` is compressed so too; for
  100 MB into `.xz` it takes about a quarter more memory (520 MB; 0.2.10: 410 MB).
- A `scrub` of a store of one part takes less memory: 370 MB for 100 MB of text (0.2.10: 490 MB); with rows of several
  MB about as much as before, on macOS up to a fifth more. One of several parts takes about as much as before (in
  `.xz` up to 6% more).
- Where there is no memory to read an `.xz` store (a tight `ulimit -v`), a command, or `tsvz serve`, ends with `no memory
  for an .xz decoder` and writes nothing; 0.2.10 took the store for damaged and read it without its rows.
- The first `scrub` of an `.xz` store that 0.2.10 has scrubbed writes it anew, though nothing has changed.
- **A `scrub` of a store of several parts keeps a copy (`<part>.damaged-<time>`) only of a part that is damaged.**
  Where only an earlier part was, it copied the healthy one that it compacts into and called that damaged, at every
  scrub where the parts stay (`#_rotate_#` is `keep`, the default).
- What `tsvz serve` answers to a request that failed no longer begins with the store's path: a command names the
  store once (`tsvz: s.tsvz: scrub skipped: ...`), and a program that uses the library's `Client` names it in its
  own message.

## Upgrading to 0.2.10 from 0.2.9

Stores and the handler protocol need nothing. A library's `warnings` callback must not write to the store:
a `scrub` or `clear` can now call it with the file locked. Restart a running `tsvz serve` after upgrading.

- **`scrub` and `clear` get through beside a program that keeps writing to the file**, on the files and
  through this tool's `tsvz serve` (TSVZ.py 5.26's can still give up). 0.2.9 gave up (`the store kept
  changing`, exit 1) where a row came during each of three reads. Now, once a write overtook the first read,
  the file is read again under its lock. **Other programs' writes, and TSVZ.py's reads, then wait until it
  is rewritten:** on a fast disk up to 2 s for 200 MB of text (`.gz` 4 s), and for 100 MB up to 10 s in
  `.bz2` and 30 s in `.xz`; behind a `clear` up to 3 s. Beside a program that takes no lock (`>>`), or on an
  SMB mount of a Linux client before 7.0, both can still give up; and a row that `>>` writes while the file
  is being rewritten is lost, as before.
- Several scrubs of one store at once no longer leave `.damaged-<time>` copies of a store that is whole.
- A write no longer keeps a CPU busy while a network mount goes on listing a part that is gone: it waits
  10 ms before it looks again.

## Upgrading to 0.2.9 from 0.2.8

Stores and the handler protocol need nothing, nor does the library's documented API. Restart a running
`tsvz serve` after upgrading.

- **A short row written to a loose file gets empty cells up to the count of the file's first row** (a
  header, a `#_defaults_#` line; comment lines do not count), as from TSVZ.py 5.24: in a file of three
  columns `tsvz set F.tsv x NEW` writes `x<TAB>NEW<TAB>`, as do `append`, `setdefault` and a Rust `Writer`.
  0.2.8 wrote `x<TAB>NEW`, which TSVZ.py's strict readers (`readTabularFile()` by default, a `TSVZedLite`,
  `--x-strict`) leave out, giving the key's old row. Short rows already in a file stay: set them again. An
  append to a loose `.zst` file takes 0.08 ms longer, to a loose `.bz2` one 2 ms.
- **A write hardly ever cuts lines out of a local `cp new.tsvz s.tsvz` under way** over a store that is not
  compressed (in 1 of some 2,400 copies), and no longer fails beside it (`failed to fill whole buffer`): it
  waits until the file ends where a line does, or has not changed for 10 ms. A copy that comes slower, as
  over a network, can still lose lines, and
  a write made before a copy is done can still be answered and then gone. So copy the new file beside the
  store, give it the store's owner and mode, then `mv` it into place (the commands:
  [docs/limitations.md](docs/limitations.md)). If you have copied over a store that programs were writing
  to, compare it with its source.
- **Beside a program that appends to the store directly and without a pause**, in blocks that end within a
  line, a write waits too, and a server's reads and its stop with it: 0.2 s in the median for lines of 50
  bytes, about 2 s for lines of 1,000. Where that program pauses for longer than 10 ms, a write breaks the
  line it is at, as before.
- **A `set` or `append` goes on for as long as other programs move files into the store's place** (`mv new
  s.tsvz`); it gave up after three tries (`the active part kept changing`).
- `tsvz scrub` of a missing store through a handler says `no such store` without the path before it, as
  the other requests do (§21.10.4 of the specification since TSVZ 5.24).

## Upgrading to 0.2.8 from 0.2.7

Stores and the handler protocol need nothing, nor does the library's documented API. Restart a running
`tsvz serve` after upgrading.

- **A `#_write_ack_#` that another program writes straight to the file applies only once a request that
  reads (`get`, `read`, `pop` and the like) has come upon it**, as in TSVZ.py; 0.2.7's next `set` obeyed it.
  Beside clients that only write, a `disk` written that way is not obeyed until something reads. Set it
  through the server (`tsvz set STORE '#_write_ack_#' disk`): that applies at once, as before.
- **Beside a program that writes the file directly, sets through `tsvz serve` are fast again.** 0.2.7 had
  slowed them, which its notes do not say: with a row appended directly to a 100 MB store every 10 ms, one
  client made 24,000 sets a second with 0.2.6 and 200 with 0.2.7. With 0.2.8 it makes over 100,000: a
  `set`, `append` or `delete` looks at no file. The next request that reads takes in everything written
  since the last one, so after many sets it takes longer, and the other requests wait for it. It holds
  64 MB of that at a time; 0.2.7 held all of it.
- **Gets and pops beside such a program wait less.** The compare that its writes cost them takes 20 ms for
  100 MB (30 with 0.2.7), and on an Apple silicon Mac 10 (80): with 62 MB there and a row appended every
  10 ms, one client got 128 gets a second, where 0.2.7 gave it 19.
- **A compressed store on an SMB mount of a Linux client**, where a file's size can go back for a moment
  while the file is read: the rows after that are read at the next look. 0.2.7 took them for read, and a
  `pop` could then be given a row that another had taken. What else can happen on such a mount is in
  [docs/limitations.md](docs/limitations.md).
- **A directory whose name looks like a part's no longer stops a store.** With a directory `s.tsvz.d`
  beside `s.tsvz` (`d` is a hexadecimal number) every write failed and a `read` exited 1. With a FIFO of
  such a name a read hung, and a `set` wrote its row into it, said it was done, and the row was gone. Only a
  file, or a link to one, is a part now, as [§17.2](https://tsvz.org/spec#s17.2) says since TSVZ 5.23. A
  numbered part that is a link leading nowhere is still a part that cannot be read, as its rows may be on
  a disk that is not mounted. So too at the store's own name: a directory `s.tsvz` beside `s.tsvz.1` no
  longer makes every command fail, and a FIFO `s.tsvz` with no numbered part, into which a `set` wrote a
  row that was then gone, is an error now (`not a regular file`) and is not opened, also where a program
  reads from it (a loose `x.tsv` that is a link to `/dev/stdout`, say).

## Upgrading to 0.2.7 from 0.2.6

Stores and the handler protocol need nothing, nor does the library's documented API.

**Slower than 0.2.6, on a big store that is not compressed: a served one that another program appends to
directly, and one that workers take rows from without a server.** After another program's write the
handler now compares all it has read of the store before it goes on, about 30 ms for 100 MB (on an Apple silicon Mac 52 ms for 62 MB); 0.2.6
did not, and could answer with a row's old value for good. (Sets were slowed too, which this did not
say: 0.2.8 ends that, and compares faster, above.) With a row appended directly to a 100 MB
store every 10 ms, a client that pauses 2 ms after each answer got 20 to
30 gets or pops a second (0.2.6: over 400), and an append could wait 80 ms (3 ms); with a row a second,
nearly as many as before. Four `tsvz popitem` workers with 20 ms of work a row took 20 to 28 rows a
second through that server beside a row every 50 ms (160 to 180). Without a server they took 4 to 6,
nearly as before, as each command reads the whole store, but an append could wait 0.16 s behind them
(7 ms), and a `pop`, `popitem` or new `setdefault` takes 20 to 75 ms longer. At 3 MB there is little
difference. (Measured on 32 busy cores, the store on a memory disk.) **The way round:** let the programs
that append, and the workers, go through `tsvz serve`, which compares nothing after its own writes. The
`tsvz` command and `TSVZClient` go through it by themselves; a Rust `Writer`, a `TSVZed`,
`appendTabularFile()`, `>>` and `--x-direct` do not.

**Stop the programs that take rows with `pop` or `popitem`, or claim keys with `setdefault`; upgrade
(TSVZ.py too, to 5.22); restart a running `tsvz serve`; then start them again.** An older one left
running can take a row that another was given.

- **`tsvz serve` no longer keeps a row's old value** after another program changed the row in place,
  in a store that is not compressed, and appended to it between two requests, or set the file's time
  back (`cp -p`, `rsync -t`): it went on with that value until it was started again. So did a program
  that follows a store with `Store::refresh`. After another program's write both now compare all they
  have read, and once more at the next look where that write was less than 10 ms old. The handler
  compares nothing after its own writes; `Store::refresh` does after any, the program's own `Writer`'s
  too, and `Store::open` takes about 20 ms longer for 100 MB.
- **`pop`, `popitem` and `setdefault` are one step on the files too**, also beside a handler and beside
  TSVZ.py's `tsvz`, `TSVZClient` and `tsvz serve` from 5.22 on: no two `pop`s or `popitem`s are given
  the same row, and no two `setdefault`s both set a key. With 0.2.6, two workers on the files and two
  through a handler were given 569 of 7,500 rows twice. Not covered: a `TSVZed`'s or `TSVZedLite`'s own
  `pop`, `popitem` and `setdefault` (take rows with a `TSVZClient`), older versions, a file system
  that does not pass locks on to other hosts, and an SMB mount of a Linux client (measured on RHEL 8's
  4.18): there rows are given twice far less often than with 0.2.6, not never, an append can be lost, and
  a `pop` beside other workers can fail with `Permission denied` more often than before; run it again. Through a
  handler, every other request, a `set` too, waits while a pop is written, also while that pop waits for
  another program's lock.
- **A `pop` or `popitem` on the files deletes its row, then prints it**, as through a handler; 0.2.6
  printed it first. A row that cannot be printed (a closed pipe, a full disk) goes back to the end of
  the store; where it cannot (its key was written since, or that write fails too), it is printed on
  standard error; the command exits 1. One whose command is killed, or cut by a Ctrl-C, between the two
  is lost. A compressed store that another
  program keeps appending to is read up to three times, the last time while appends wait (0.6 s for
  100 MB of text). In a store that says `#_write_ack_# disk`, `pop`, `popitem` and `setdefault` are
  synced on the files too.
- **`Permission denied`, not `no such store`**, for a store in a directory that you may not enter, from
  the command and from a handler whose store's directory was closed; the exit status is 1 as before. A
  part 0 that cannot be looked at beside other parts (a link into such a directory) now makes a read
  incomplete (exit 1); 0.2.6 left it out without a word.
- In a loose file, `setdefault` prints the row it wrote also where another program has set or taken it
  since. In one of one column, `delete`, `pop` and `popitem` are no longer refused beside a program that
  keeps appending (`the file kept changing`): its appends, and TSVZ.py's reads of the file, wait while
  it is read and rewritten.
- **`tsvz serve` tries a part again that it could not read for a moment** (no free descriptor, a failed
  read); it answered `could not read every part of the store` until that part changed. While it cannot,
  each `get` or other read reads the store again.
- A `.gz` store that `gzip` made of a large file, and that many appends came after, is read many times
  faster: 100 MB of text and 2,000 appends in 0.4 s (15.7 s before).

## Upgrading to 0.2.6 from 0.2.5

Stores and the handler protocol need nothing, nor does the library's documented API, but for a
`Client::stop` whose `timeout` ends during a `scrub`: it now fails with `HandlerLost`, and the
handler stops all the same.

Restart a running `tsvz serve` after upgrading, while no `scrub` or `clear` runs: until then
`tsvz stop` does not wait for one (it exits 1 after 30 s). A script that needs a limit on the wait
runs `timeout SECONDS tsvz stop STORE`; the handler still stops once the `scrub` is done. Give a
service manager time before its SIGKILL (systemd's `TimeoutStopSec` is 90 s unless set): as before,
one in the middle of a `scrub` or `clear` can leave the store half rewritten, and a read can then
miss rows and still exit 0. A cut `scrub` leaves its whole new content beside the part, in
`PART.scrub-....tsvz`.

- **A `set`, `append` or `delete` whose handler is stopped or killed before it answers is made on
  the files**, and synced, once that handler is gone; 0.2.5 exited 1. It can replace a value that
  another program set in between. A `pop`, `popitem`, `setdefault`, `clear`, `scrub`, a `delete` of
  a key that ends in whitespace, and `-` input with a marker line still exit 1, as does a write
  whose handler is still there after 30 s: it may or may not have been applied.
- **`tsvz stop` waits for a `scrub` or `clear` under way** in a handler of 0.2.6 or of TSVZ.py 5.21
  (0.2.5 exited 1 after 30 s, and its handler cut off the `tsvz scrub` command after 5 s). Beside a
  handler that hangs it waits until a Ctrl-C.
- **`tsvz stop` exits 1 where the handler did not stop cleanly**: it was killed, or a Ctrl-C ended a
  TSVZ.py handler's wait; 0.2.5 exited 0. It also prints what a TSVZ.py handler warns of, such as
  writes that fail (and exits 0 then).
- **`tsvz serve` can be started again at once after a kill or a crash of its host on network
  mounts**, for the user who ran it: on NFSv4 it failed with "Bad file descriptor" until the pointer
  file was deleted, on an SMB mount the first try said "already served".
- A popped row that could not be printed, and whose key then reads another row, is no longer said to
  have been put back; one that goes back on the files is synced before the command says so.
- **Not coming, though 0.2.5 listed them as deferred**; both are known limitations now
  ([docs/limitations.md](docs/limitations.md)):
  - commands that reach `tsvz serve` on a cifs (SMB) mount from a Linux client before 7.0. They warn
    and use the files, as before. A lock that made the handler reachable was built and taken out,
    because the handler's own reads could then fail beside an append;
  - an acknowledgement for `pop` and `popitem`: it turned some lost rows into rows given twice. A
    kill at the wrong moment can still lose the row. Where one program takes the rows: `get` it, use
    it, then `delete` it.

## Upgrading to 0.2.5 from 0.2.4

Nothing to do: stores, the library's documented API and what a stop does are as in 0.2.4.

## Upgrading to 0.2.4 from 0.2.3

Stores need nothing; the library's documented API does not change.

- Loose files: one that `set`, `append`, `setdefault` or `delete` creates begins with an empty
  line 1, as TSVZ.py's do (0.2.3 wrote the first row there, which a TSVZ.py program that reads a
  header took for one). `scrub` keeps what TSVZ.py's strict library read, and its reads given a
  header (but one that counts one column where the command line counts more), read: their rows
  and the order of their keys (0.2.3 could change the strict read's rows under a `#_defaults_#`
  line that holds a value, the order of its keys, and what a read given a header read); a key
  that they read from other lines than the command line does keeps those lines, so a scrubbed
  file can be a few lines longer than 0.2.3 left it.
- Through a handler: a `pop` whose answer a stop cuts off (one too large for the socket's
  buffer, which its client did not read) gets its row put back on the files before `tsvz stop`
  returns and `serve` ends; on macOS that cut now happens (0.2.3's stop waited for good for a
  client that did not read its answer); while writes fail, a request the handler cannot parse is
  warned of it too; a `serve` that takes over from a handler that was killed removes the socket
  directory it left.

## Upgrading to 0.2.3 from 0.2.2

Nothing changes in behaviour, stores or the library's API. 0.2.2 did not build for the musl targets
(its release has no Linux binaries, and `cargo install tsvz` fails on Alpine); 0.2.3 builds for them.

## Upgrading to 0.2.2 from 0.2.1

Stores need nothing; the library's documented API does not change.

- Loose files: an append to a compressed one that holds something begins with a newline, so its
  last line is never joined (TSVZ.py's append joins it); `setdefault` of a missing key prints the
  row `get` then reads (none, exit 3, where the line it wrote is a deletion); `clear` writes an
  empty line 1 where line 1 was no comment, as TSVZ.py's does (TSVZ.py's also replaces a comment
  line 1, which tsvz-rs keeps); `scrub` keeps the rows TSVZ.py's strict reader reads too (not always
  their order), where no `#_defaults_#` line holds a value (0.2.4 keeps their order, and their rows under
  such a line); `scrub` and `clear` take a file named `app.tsv.1` as one file. Reads that
  want few rows (`get`, `len`, `keys`) take less CPU, and a row holds only its own cells.
- Through a handler: `tsvz stop` of a handler killed after it answered, or that closed one connection
  for want of a thread, ends at once (it waited 30 s); a stop that finds an acknowledged write lost answers 1
  (`tsvz stop` waits for the handler to go, then exits 1), and `serve` ends with status 1; a
  request that sets `#_write_ack_#` is answered once its own writes are synced; a `pop` whose
  client went away before its answer gets its row put back, while the handler serves.

## Upgrading to 0.2.1 from 0.2.0

Stores need nothing; the library's documented API does not change.

- A read of a multi-part strict store begins at its last snapshot part (§19.10.3) and does not
  open the parts before it, as TSVZ.py's does: a part there that is damaged under
  `#_on_corruption_# stop` no longer stops the read. `verify`, `scrub` and `clear` still read
  every part.
- Loose files are read as TSVZ.py reads them: a key or cell loses the whitespace at its end
  (`a ` and `a` are one key), `<sep>` and `<LF>` in a cell are the delimiter and a newline,
  `#_defaults_#` lines fill the empty cells after them, a line whose key is only whitespace is
  no row, the last line is read even without its newline, and `get` of a missing key prints
  nothing (it still exits 3). `set` writes a delimiter or newline in a cell as `<sep>` or `<LF>`
  (0.2.0 refused it), refuses a line that would not read back as its cells (a key such as
  `#tag`, a cell holding `</sep/>`), and ends an unterminated last line of a plain file with a newline
  before it appends (0.2.0 cut that line). A key typed with a trailing
  line break, or in a tab file a trailing tab, names only the row whose cell holds it: `$'b\t'` no
  longer reaches row `b` in a tab file (0.2.0's `delete` removed `b` in a file of one column;
  TSVZ.py's `get` reaches it). `set -` and `delete -` take the `#_defaults_#` line as `set` and
  `delete` of it do (0.2.0 wrote nothing for either).
- A `delete` in a compressed loose file, and a loose `scrub` or one-column `delete`, use far
  less memory.
- Through a handler: `tsvz stop` exits 0 when another stop or a signal stopped the handler first
  (it exited 1, "does not answer" or "went away"), and exits 1 when the handler is still there
  30 s after the request (it waited 10 s and exited 0 either way). A stopping handler no longer
  cuts off a `pop` or `popitem` that waits for its write, even past the stop's 5 s; until it has
  written its queued writes, a command that reaches it finds it gone (a write exits 1, a read uses
  the files) instead of working on the files beside it. A routed `pop` whose row cannot be
  printed is put back on the files when the handler cannot put it back, once the handler has
  stopped (a handler that still serves the store leaves the files alone: the row is printed on
  standard error). While a `#_write_ack_#`
  the handler queued is not yet written, every write through it is answered once written and
  synced. A read that falls back from a lost handler no longer warns that it "may or may not have
  been applied", and a command that meets a handler just as it stops no longer warns of a hard
  link.
- A `scrub` or `clear` whose part another scrub renames away while it waits for the part's lock
  reads the store again, instead of rewriting the renamed file.

## Upgrading to 0.2.0 from 0.1.4

The library changes, so a `0.1` requirement does not take 0.2.0: `tsvz::lock::Handle` is gone
(open a store's files with `std::fs::File`), and `tsvz::maint::snapshot` is no longer public
(`scrub` writes snapshots). Of the `#[doc(hidden)]` internals, `lock::lock` takes the file alone
and `Writer::append_runs_at` is now `append_at`.

- On macOS appends take `flock`, as TSVZ.py 5.3 and later do, instead of a classic POSIX lock;
  the two exclude each other on a Mac's local file system, so 0.1.4 and 0.2.0 can write one
  store there while you upgrade (across a network mount this was not tried).
- A routed command that reaches a handler as it stops no longer gets `the handler is stopping`.
  A request the handler had received before the stop is served and answered, for up to 5 s (on
  Linux this includes one it had not yet read; macOS drops that one). For any other the handler
  closes the connection: `read`, `get`, `has`, `len` and `keys` run on the files and succeed
  (before, they exited 1), and any other routed command exits 1 saying the request may or may
  not have been applied. A command that comes once the handler has closed its socket works on
  the files, with a warning, as before.
- A compressed batch that sets `#_member_size_#` is written at the member size in force where
  it started. A handler applies the new size from its next batch, and so do `pop`, `popitem`
  and `setdefault` on the files; `set`, `append` and `delete` on the files write at 1 MiB, as
  before (TSVZ.py writes a `delete` of a key it strips at the size in force; only the members'
  layout differs). Reads are unchanged.
- A scrub tried again because a writer appended meanwhile keeps every `.damaged-` copy it made.

## Upgrading to 0.1.4 from 0.1.3

In strict stores (`.tsvz .csvz .nsvz .psvz`) a read replays every part, as before; a multi-part
`scrub` writes snapshot parts that carry a `#_snapshot_#` line (the first, or the second after a
header comment; it also makes one marked copy of a part a 0.1.3 scrub wrote), and a writer now
refuses `#_snapshot_#` (§19.10.2; 0.1.3 accepted it and wrote it as a record). Upgrade every host
that scrubs the same multi-part store: a 0.1.3 scrub after a 0.1.4 one writes a new snapshot
part each time, or compacts in place when no ordinal is free (0.1.3 does not expect the marker
line), and the next 0.1.4 scrub marks it: with a marked copy while an ordinal is free, otherwise in
place, with the §19.8 warning.

In loose files:

- A key alone is a row when the file's first keyed line has one column; `delete`, `pop` and
  `popitem` there rewrite the file without the key's lines. With more columns they append a key
  alone for each key asked, as before, and also without the whitespace at its end when it has
  some (TSVZ.py strips it when it reads a key; tsvz-rs does not).
- A row whose cells are all blank is a deletion, as in TSVZ.py, but in a file of one column,
  where it is a row: in any other file `tsvz set f.tsv k ''` deletes `k`, and a file holding
  `k<TAB>` reads without `k`.
- Line 1's byte-order mark is part of its key, as TSVZ.py reads it (`keys` lists it, where 0.1.3
  dropped it); the NULs at the start of a line are dropped; a key that only begins with
  `#_defaults_#` is a key.
- `scrub` keeps each line it keeps as the file has it, `#_defaults_#` lines included, and an
  unterminated last line (0.1.3's `scrub` dropped it); `clear` keeps the `#_defaults_#` lines in
  force, so that rows written later read to TSVZ.py with the defaults they had (a file of one
  column keeps none: rows written there later read without them).

The library's documented API does not change (of the `#[doc(hidden)]` internals, `codec::member`
and `codec::Member` are gone, and `frame::Line` has one field more, `bom`).

## License

GPL-3.0-or-later.
