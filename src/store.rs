//! A store: the ordered map of live rows after replaying its parts (§3, §14, §17).

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hashbrown::HashMap;

use crate::codec::{self, Item};
use crate::escape;
use crate::frame::{Framer, Line};
use crate::lock;
use crate::loose;
use crate::name::{self, Codec, Format};
use crate::parts::{self, Stamp};
use crate::replay::{
    Binding, Cells, DEFAULT_MEMBER_SIZE, Damage, EMPTY_CELLS, Markers, Mismatch, Policy, Replay,
    Sink,
};
use crate::{Error, WarnFn, Warning};

/// What a store keeps of each row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// Every row with its cells.
    #[default]
    All,
    /// Keys and their order, no cells (`len`, `keys`, `has`).
    KeysOnly,
    /// Only these keys (as requested, and as a reader resolves them), with cells (`get`).
    Keys(Vec<String>),
}

/// How to open a store.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct Options {
    pub scope: Scope,
    /// Compute digests and record mismatches (§15); off for plain reads.
    pub verify: bool,
    /// The delimiter of a loose file (`-d`): one ASCII character other than a line break, else
    /// the open is refused; ignored for strict variants (§5.1).
    pub delimiter: Option<u8>,
    /// Told each warning. It must not write to the store: a `scrub` or `clear` can call it with the
    /// file locked, and the callback's write would then wait for ever.
    pub warnings: Option<WarnFn>,
    /// Skip a part that cannot be opened or read, or whose codec this build lacks (§16.5),
    /// with a warning, instead of failing: the store then holds what could be read, and
    /// [`Store::incomplete`] is true (§21.8.5). Off by default.
    pub skip_unreadable: bool,
    /// Give a loose file's lines to a rewrite's planner ([`crate::loose`]), and read no row.
    pub(crate) lines: Option<crate::loose::Sink>,
    /// Replay every part, also those before the last snapshot part, where a read otherwise begins
    /// (§19.10.3): a rewrite reads all it compacts. [`Options::verify`] reads every part too
    /// (§19.10.4).
    pub(crate) every_part: bool,
    /// A read for a rewrite: it takes no more of a part than was there as it was opened, and of the last one no more
    /// than this many bytes, and says what it took ([`Took`]), by which the rewrite tells whether another program
    /// wrote to it meanwhile, and how. (A `scrub` from the command line says how far it found the part whole; other rewrites set it themselves. This read does not look: a rewrite's planner is given each line once. And it keeps no file open: the
    /// rewrite cuts the part while nothing else has it open, [`crate::lock::alone`].)
    pub(crate) upto: Option<u64>,
    /// The store is read once: what a [`Store::refresh`] compares ([`Follow::known`]) is not taken
    /// (of 100 MB in 5 to 13 ms, where a `get` takes 60).
    pub(crate) once: bool,
}

/// One part as `parts` lists it (§20.2).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PartInfo {
    pub index: usize,
    pub ordinal: Option<String>,
    pub path: PathBuf,
    pub codec: Option<Codec>,
    pub active: bool,
}

/// A live key's resolved row (§14.2, §14.3), or a missing key's defaults (§14.5), padded to
/// the store's width as TSVZ.py pads it (§3.6): the count of the defaults active at the first
/// data row when there were any, else that row's written cells. Cells past the written ones
/// take the row's defaults, then the empty string; no cell is ever cut.
#[derive(Clone, Copy)]
pub struct Row<'a> {
    cells: &'a Cells,
    defaults: &'a [String],
    fill: bool,
    width: usize,
}

impl<'a> Row<'a> {
    /// A row resolved from `cells` under `defaults` and a fill-empty setting (§14.2, §14.3),
    /// padded to `width` value columns.
    pub(crate) fn new(
        cells: &'a Cells,
        defaults: &'a [String],
        fill: bool,
        width: usize,
    ) -> Row<'a> {
        Row {
            cells,
            defaults,
            fill,
            width,
        }
    }

    pub fn len(&self) -> usize {
        self.cells.len().max(self.defaults.len()).max(self.width)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Value column `j + 1`, resolved.
    pub fn cell(&self, j: usize) -> &'a str {
        if j < self.cells.len() {
            let c = self.cells.get(j);
            if c.is_empty() && self.fill {
                if let Some(d) = self.defaults.get(j) {
                    return d;
                }
            }
            c
        } else {
            self.defaults.get(j).map_or("", |d| d.as_str())
        }
    }

    pub fn cells(self) -> impl Iterator<Item = &'a str> {
        (0..self.len()).map(move |j| self.cell(j))
    }

    pub fn to_vec(&self) -> Vec<String> {
        self.cells().map(str::to_string).collect()
    }

    /// How many cells the row was written with (0 for a missing key, or under `Scope::KeysOnly`).
    pub fn written(&self) -> usize {
        self.cells.len()
    }
}

struct Slot {
    key: Box<str>,
    cells: Cells,
    binding: Arc<Binding>,
}

fn row_of(slot: &Slot, width: usize) -> Row<'_> {
    Row::new(
        &slot.cells,
        &slot.binding.defaults,
        slot.binding.fill_empty,
        width,
    )
}

/// Live rows in first-appearance order (§3.4): slots plus an index; freed slots are compacted.
#[derive(Default)]
struct Table {
    slots: Vec<Option<Slot>>,
    index: HashMap<Box<str>, usize>,
    live: usize,
    /// Every slot before this one is free: a queue taken from its front steps over none of them.
    first: usize,
    cells: bool,
    wanted: Option<HashSet<String>>,
}

impl Table {
    /// A table for `scope`, of a strict or a loose store; under `Scope::Keys` it keeps each requested
    /// key and the key it names: for a strict store the key a reader resolves it to (§20.2.7), for a
    /// loose one the key a reader names it by ([`crate::loose::lookup`]).
    fn new(scope: &Scope, format: Format) -> Table {
        let wanted = match scope {
            Scope::Keys(keys) => Some(
                keys.iter()
                    .flat_map(|k| {
                        let resolved = if format.strict {
                            crate::write::resolve(k, format.delimiter).into_owned()
                        } else {
                            crate::loose::lookup(k, format.delimiter).into_owned()
                        };
                        [k.clone(), resolved]
                    })
                    .collect(),
            ),
            _ => None,
        };
        Table {
            cells: !matches!(scope, Scope::KeysOnly),
            wanted,
            ..Table::default()
        }
    }

    fn compact(&mut self) {
        if self.slots.len() < 1024 || self.slots.len() - self.live <= self.live {
            return;
        }
        self.slots.retain(Option::is_some);
        self.first = 0;
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some(slot) = slot {
                if let Some(at) = self.index.get_mut(&*slot.key) {
                    *at = i;
                }
            }
        }
    }
}

impl Sink for Table {
    fn wants_cells(&self, key: &str) -> bool {
        self.cells && self.wanted.as_ref().is_none_or(|w| w.contains(key))
    }

    fn put(&mut self, key: &str, cells: Cells, binding: &Arc<Binding>) {
        if let Some(w) = &self.wanted {
            if !w.contains(key) {
                return;
            }
        }
        match self.index.get(key) {
            Some(&i) => {
                if let Some(slot) = self.slots[i].as_mut() {
                    slot.cells = cells;
                    slot.binding = binding.clone();
                }
            }
            None => {
                self.index.insert(key.into(), self.slots.len());
                self.slots.push(Some(Slot {
                    key: key.into(),
                    cells,
                    binding: binding.clone(),
                }));
                self.live += 1;
            }
        }
    }

    fn delete(&mut self, key: &str) {
        if let Some(i) = self.index.remove(key) {
            self.slots[i] = None;
            self.live -= 1;
            while self.slots.last().is_some_and(Option::is_none) {
                self.slots.pop(); // a queue taken from its end steps over none
            }
            while self.slots.get(self.first).is_some_and(Option::is_none) {
                self.first += 1;
            }
            self.first = self.first.min(self.slots.len());
            self.compact();
        }
    }
}

/// Tells the bytes read of a part from others of the same length: both CRCs of §15. Their
/// polynomials have no factor in common, so the two together are one check of 64 bits: it sees every
/// change of up to 64 bits in a row, and misses about one in 2^64 of the others. Unlike a digest it can
/// be met on purpose, which gains nothing for one who can write the file. It takes 9 ms for 100 MB on
/// an Apple M4 and 18 on x86-64, the read included, where BLAKE3 (in Rust alone) takes 81 and 27,
/// and SHA-256 39 and 46, three times that on an x86-64 without the instructions for it (measured
/// 2026-12-23).
#[derive(Clone, Debug, Default)]
pub(crate) struct Known {
    crc32: crc32fast::Hasher,
    crc32c: u32,
}

impl Known {
    fn update(&mut self, data: &[u8]) {
        // (a piece at a time through both, so that the second finds it in the processor's first cache)
        for piece in data.chunks(1 << 14) {
            self.crc32.update(piece);
            self.crc32c = crc32c::crc32c_append(self.crc32c, piece);
        }
    }

    /// Of the first `len` bytes of `file`; None where it is shorter.
    fn of(file: &File, len: u64) -> std::io::Result<Option<Known>> {
        let mut known = Known::default();
        let mut buf = vec![0u8; len.min(1 << 20) as usize];
        let mut at = 0;
        while at < len {
            let want = buf.len().min((len - at) as usize);
            match file.read_at(&mut buf[..want], at) {
                Ok(0) => return Ok(None),
                Ok(n) => {
                    known.update(&buf[..n]);
                    at += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Some(known))
    }

    fn value(&self) -> (u32, u32) {
        (self.crc32.clone().finalize(), self.crc32c)
    }
}

/// The bytes that a read for a rewrite took of the last part ([`Options::upto`]).
#[derive(Clone, Debug)]
pub(crate) struct Took {
    /// The part as it was opened, its size as far as it was to be read.
    pub stamp: Stamp,
    known: Known,
    codec: Option<Codec>,
    /// They end within a line, or within a member of a compressed part.
    pub(crate) open: bool,
}

impl Took {
    /// What other programs have appended to the part since, uncompressed, where `now` is all that it holds and `stamp`
    /// its own: whole lines, that can stand behind the part's new content as they stand behind its old one. None
    /// where it is to be read again: it does not begin with the bytes that were read; it, or what was read, ends
    /// within a line or a member; or it was written to and is no longer, as where a program that takes no lock copies
    /// another file over it; or a rewrite was killed there, before it went over what was read: its first copy ([`crate::inplace`]) stands behind that then, and says the
    /// same rows again. `keep`: it all stays behind the new content as it is, in a compressed part also a member that is not all there yet, or that ends within a line.
    pub(crate) fn appended<'b>(
        &self,
        stamp: &Stamp,
        now: &'b [u8],
        keep: bool,
    ) -> std::io::Result<Option<Cow<'b, [u8]>>> {
        let size = usize::try_from(self.stamp.size).unwrap_or(usize::MAX);
        let Some((read, rest)) = now.split_at_checked(size) else {
            return Ok(None);
        };
        let mut known = Known::default();
        known.update(read);
        if known.value() != self.known.value() || rest.is_empty() && *stamp != self.stamp {
            return Ok(None);
        }
        if rest.is_empty() {
            return Ok(Some(rest.into()));
        }
        // (behind a part that held nothing, the header that another program began it with would be a comment)
        let (mut text, mut whole) = (Cow::Borrowed(rest), !self.open && size > 0);
        let mut cut = false;
        if let Some(codec) = self.codec {
            let mut lines = Vec::new();
            codec::read_items(codec, rest, &mut |item| {
                match item {
                    Item::Data(out) if !cut => lines.extend_from_slice(&out),
                    // (not the zero bytes of a place for a copy)
                    Item::CutShort { offset, out } if keep && !cut && rest[offset] != 0 => {
                        cut = true;
                        lines.extend_from_slice(&out);
                    }
                    Item::Break if cut => {}
                    _ => whole = false,
                }
                whole
            })?;
            text = lines.into();
        }
        let goes_on = cut || self.codec.is_some() && !text.is_empty();
        whole &= text.ends_with(b"\n") || keep && goes_on;
        // (a page of empty lines stands behind such a copy, or, but for a row that came in between, before one of TSVZ.py's; in a compressed part of
        // zero bytes, behind ours alone)
        let blank = if self.codec.is_some() { 0 } else { b'\n' };
        whole &= memchr::memmem::find(rest, &[blank; 4096]).is_none();
        Ok(whole.then_some(text))
    }
}

/// What `refresh` (Task 16) needs to follow the files.
#[derive(Clone, Debug, Default)]
pub(crate) struct Follow {
    /// The directory as it was just before the parts were last listed, where its timestamp is
    /// kept and was old enough to show a change ([`parts::DirTrust`]), and part 0 was no symbolic
    /// link in that listing ([`parts::Listing`]); else None, and the next check lists.
    pub dir: Option<parts::DirStamp>,
    pub stamps: Vec<Option<Stamp>>,
    /// Offset just after the last committed line of the last part (plain parts only).
    pub offset: u64,
    pub line: u64,
    /// The bytes read after `offset`.
    pub tail: Vec<u8>,
    /// `tail` is a loose file's last line without its end, and gave a row whose key no line in front of it has.
    pub lone: bool,
    /// What tells all that was read of the last part, `tail` too (plain parts only): nothing less
    /// tells an append from a rewrite in place that was appended to since. None where it was not
    /// taken ([`Options::once`]).
    pub known: Option<Known>,
    /// The last part's stamp while only its reader's own appends came since the last look: then
    /// nothing is compared. The handler sets it before each look, which takes it.
    pub own: Option<Stamp>,
    /// The last look came so soon after another program's write ([`Stamp::recent`]) that a later
    /// one of the same size can have the same stamp, or it left its compare to the next: that one
    /// compares, whatever the stamp says.
    pub racy: bool,
    /// All that was read was read, or compared since, past the pages that an NFS client keeps ([`lock::on_nfs`]), but for its reader's own appends.
    pub past: bool,
}

/// What an attempt to read a store says, held while the attempt may still be thrown away: one that
/// begins at a snapshot part says nothing until the read confirms the part, and is dropped with
/// what it said when it does not (the store is then read again from an earlier part, and the
/// damage the attempt met is met and said once).
struct Hold {
    real: Option<WarnFn>,
    /// None: said as they come.
    held: Mutex<Option<Vec<Warning>>>,
}

impl Hold {
    fn new(real: Option<WarnFn>) -> Arc<Hold> {
        Arc::new(Hold {
            real,
            held: Mutex::new(None),
        })
    }

    /// Where the attempt says its warnings; None where nothing hears them.
    fn sink(self: &Arc<Hold>) -> Option<WarnFn> {
        self.real.as_ref()?;
        let hold = self.clone();
        Some(Arc::new(move |w: &Warning| {
            let mut held = hold.held.lock().unwrap_or_else(|e| e.into_inner());
            match held.as_mut() {
                Some(list) => list.push(w.clone()),
                None => {
                    drop(held);
                    hold.real.iter().for_each(|real| real(w));
                }
            }
        }))
    }

    /// Hold what is said from now on.
    fn begin(&self) {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    }

    /// The attempt is kept: say what was held, and the rest as it comes.
    fn release(&self) {
        let list = self.held.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(real) = &self.real {
            list.iter().flatten().for_each(|w| real(w));
        }
    }
}

/// How many times a store is read where another program rewrites a part under the read, or takes one away.
/// Each time costs a read only where that was so again. So many that a `len` beside programs that rewrite a
/// small file all the time (`popitem` in a file of one column) gives up in none of a million, where one read
/// in ten of theirs meets a rewrite and three gave up in one of a thousand (reckoned, not measured).
pub(crate) const READS: usize = 10;

/// How much of what was appended is held, and replayed, at a time: a handler that was only written to
/// has gigabytes to take in at its first read. Little beside those, and so much that nearly every
/// look takes one piece, which is replayed only once what was read before it is compared.
const PIECE: u64 = 1 << 26;

#[cfg(test)]
thread_local! {
    /// The piece this thread's looks take ([`PIECE`]), and the most a look held: for tests.
    static PIECES: std::cell::Cell<u64> = const { std::cell::Cell::new(PIECE) };
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many more reads this thread takes as torn: for tests.
    pub(crate) static TORN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times this thread compared what was read of a part ([`begins_with`]): for tests.
    pub(crate) static COMPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times this thread read a store from its first part on: for tests.
    pub(crate) static LOADED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// What another program does once a compressed part is read for a rewrite and before it is decoded: for tests.
    pub(crate) static PACKED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    /// What another program does once a read has taken its look at a part and before it reads that: for tests.
    static STAMPED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

/// What `Store::refresh` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refreshed {
    /// Nothing changed.
    Unchanged,
    /// Records appended to the last part were replayed.
    Followed,
    /// Something else changed: the store was read again.
    Reloaded,
}

pub(crate) fn unsupported(part: &parts::Part) -> Error {
    Error::UnsupportedCodec {
        path: part.path.clone(),
        codec: part.codec.map_or("", Codec::name),
    }
}

/// The page a part's first lines are looked at from. A gzip or xz member gives its first lines
/// from its first 4 KiB (a zstd member from its first 56 KiB, a bzip2 one from a whole block, 184
/// KiB of input in a probe of 0.8 MB of text), and a first line that is no comment settles a
/// part, so 4 KiB settles nearly every plain, gzip or xz part, and a larger page only decodes
/// more of each.
const SNAPSHOT_HINT: usize = 1 << 12;

/// What the first committed lines of a part say (§19.10.1), fed one at a time.
struct SnapshotLines {
    delimiter: u8,
    seen: usize,
    verdict: Option<bool>,
}

impl SnapshotLines {
    fn new(delimiter: u8) -> SnapshotLines {
        SnapshotLines {
            delimiter,
            seen: 0,
            verdict: None,
        }
    }

    /// Judge one more line; false once the verdict is in.
    fn line(&mut self, l: &Line<'_>) -> bool {
        if self.verdict.is_some() {
            return false;
        }
        let d = self.delimiter;
        self.seen += 1;
        if d != 0 && l.text().contains(&0) {
            // Zero-filled bytes (a torn write, a file system that wrote the size before the data)
            // in a first line are damage: its comment is no comment, whatever else it holds.
            self.damage();
            return false;
        }
        let text = String::from_utf8_lossy(l.text());
        let (key, rest) = match memchr::memchr(d, text.as_bytes()) {
            Some(i) => (&text[..i], Some(&text[i + 1..])),
            None => (&text[..], None),
        };
        if key.eq_ignore_ascii_case("#_snapshot_#") {
            self.verdict = Some(rest.is_none_or(|r| r.split(d as char).all(str::is_empty)));
        } else if self.seen == 2 || !key.starts_with('#') || escape::is_marker_key(key) {
            self.verdict = Some(false); // a first line that is not a comment, or a second line
        }
        self.verdict.is_none()
    }

    /// Damage met before the verdict: the part's first lines cannot be read whole, so it is no
    /// snapshot part (§19.10.3).
    fn damage(&mut self) {
        self.verdict.get_or_insert(false);
    }
}

/// The lines at the start of a part, read from `reader` a page at a time, the first of `first` bytes
/// and each twice as long as the one before, and given to `on_line` as they come, until it returns
/// false, the part ends or a data error stops it; a compressed one's decoded member after member (a
/// line can span members; gzip's zero padding between them is skipped). What a page decodes before an
/// error is dropped with it. The output is used before its member's check, so what it says is only a
/// first look. The framer, for a last line that no newline ends, and whether a whole read of the part
/// gives these lines too. It need not where a member does not decode, or does not end before the next
/// one begins: the bytes of such a one, cut short, stop there (§16.6), and what a decoder makes of those
/// after them is no line of the part. An error where a read fails, or a decoder gets no memory.
fn first_lines(
    codec: Option<Codec>,
    reader: &mut impl Read,
    first: usize,
    on_line: &mut dyn FnMut(&Line<'_>) -> bool,
) -> std::io::Result<(Framer, bool)> {
    // (one is made where a member begins)
    let mut decoder = codec::Decoder::Unsupported;
    let mut between = true;
    // The bytes read of the member, where in them another begins, and how many the decoder took.
    let (mut member, mut next_one, mut taken) = (Vec::new(), None, 0);
    let mut sure = true;
    let mut framer = Framer::new();
    let (mut page, mut out) = (Vec::new(), Vec::new());
    let mut next = first;
    loop {
        page.resize(next, 0);
        let n = match reader.read(&mut page) {
            Ok(0) => return Ok((framer, sure && between)),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        next = (2 * next).min(1 << 16); // (no longer than what a decoder gives at a time)
        let mut input = &page[..n];
        let Some(codec) = codec else {
            if !framer.push(input, on_line) {
                return Ok((framer, true));
            }
            continue;
        };
        if !between {
            next_one = next_one.or(codec::next_start(&mut member, input, codec)?);
        }
        // The last step filled its room: the decoder may have output still to give.
        let mut pending = false;
        while !input.is_empty() || pending {
            if between {
                if codec == Codec::Gzip {
                    let zeros = input.iter().take_while(|&&b| b == 0).count();
                    input = &input[zeros..];
                    if input.is_empty() {
                        break;
                    }
                }
                decoder = codec::Decoder::new(codec)?;
                between = false;
                member.clear();
                taken = 0;
                next_one = codec::next_start(&mut member, input, codec)?;
            }
            out.clear();
            // No more output at a time than a member of the default size, however well a page
            // compresses.
            let room = DEFAULT_MEMBER_SIZE as usize;
            let Some((used, ended)) = decoder.feed_upto(input, &mut out, room)? else {
                return Ok((framer, false));
            };
            taken += used;
            sure &= next_one.is_none_or(|at| ended && taken <= at);
            if !framer.push(&out, on_line) {
                return Ok((framer, sure));
            }
            pending = !ended && out.len() >= room;
            if ended {
                between = true;
                // as `codec::read_items` steps past a member
                input = &input[used.max(1).min(input.len())..];
            } else if pending {
                input = &input[used..]; // on with the rest of the page, or what it still gives
            } else if used < input.len() {
                return Ok((framer, false)); // the decoder takes no more
            } else {
                break;
            }
        }
    }
}

/// The first page that a loose file's first keyed line is looked for in: 256 bytes hold a header and a
/// row, and of a compressed file they are 1 to 2 KB of text. Every append decodes them, so more would be
/// paid for each time (with a first page of 4 KiB, one to a `.xz` took 0.6 ms, and 0.17 without the
/// look).
const COUNT_HINT: usize = 1 << 8;

/// How many cells the first keyed line has, its key's included, of the loose file `file`, open to be
/// read: what a reader counts its columns by. None where its first `size` bytes hold no keyed line.
/// It reads them no further than that line, a compressed file's as they decode ([`first_lines`]): an
/// append and a delete ask this under their lock, and do not wait until a member of 100 MB has passed
/// its check. Only a file whose first members are damaged is read as a whole read reads it, up to
/// that line. It opens nothing, so a classic lock stays (docs/limitations.md). `ended`: a newline is about to be
/// appended, so that a last line without one is read with it from then on, and the NULs at its end are its own.
pub(crate) fn first_count(
    mut file: &File,
    size: u64,
    codec: Option<Codec>,
    d: u8,
    ended: bool,
) -> std::io::Result<Option<usize>> {
    // (a byte-order mark, which the framer takes off, is part of line 1 to a reader of a loose file)
    let count = |raw: &[u8], mark: bool| match mark {
        true => loose::count(&["\u{feff}".as_bytes(), raw].concat(), d),
        false => loose::count(raw, d),
    };
    if size == 0 {
        return Ok(None); // (nor has a terminal, `s.tsv -> /dev/tty`, a start to seek to)
    }
    let mut cells = None;
    file.seek(SeekFrom::Start(0))?;
    let (mut framer, sure) = first_lines(codec, &mut file.take(size), COUNT_HINT, &mut |l| {
        cells = count(l.raw, l.bom);
        cells.is_none()
    })?;
    if let (Some(codec), false) = (codec, sure) {
        (framer, cells) = (Framer::new(), None);
        let mut on_line = |l: &Line<'_>| {
            cells = count(l.raw, l.bom);
            cells.is_none()
        };
        codec::read_items(codec, file, &mut |item| match item {
            // (no marker counts in a loose file, so what a corrupt member gave is used, §4.10)
            Item::Data(out) | Item::CutShort { out, .. } | Item::Corrupt { out, .. } => {
                framer.push(&out, &mut on_line)
            }
            Item::Break => {
                framer.brk();
                true
            }
        })?;
    }
    let last = [framer.tail(), if ended { b"\n" } else { b"" }].concat();
    Ok(cells.or_else(|| count(&last, framer.tail_after_bom())))
}

/// Whether the compressed part `file` is a job list: a loose file of one column, or with no line yet, as far as its first `size` bytes say.
pub(crate) fn is_list(file: &File, size: u64, codec: Codec, format: Format) -> bool {
    let cells = || first_count(file, size, Some(codec), format.delimiter, false);
    !format.strict && matches!(cells(), Ok(None | Some(1)))
}

/// Whether the first lines of `part` look like a snapshot part's (§19.10.1): its first committed
/// line, or its second after a comment, is `#_snapshot_#` without a value. Only the start of the
/// part is read, a page at a time, until those lines say yes or no (a compressed one's before its
/// member's check, and as far as the first block of a bzip2 one: up to 900 kB of text). A look
/// only chooses where a read begins: the read of that part confirms it (`Store::marked`), and says
/// what keeps this one from reading it.
fn looks_marked(part: &parts::Part, format: Format) -> bool {
    let Ok(file) = lock::open(&part.path) else {
        return false;
    };
    if part.codec.is_none() {
        // A first line that is not a comment settles it before it is read whole. (A snapshot part's
        // marker follows at most one comment, a long one read on.)
        let mut start = [0u8; 4];
        let n = file.read_at(&mut start, 0).unwrap_or(0);
        let start = &start[..n];
        let start = start.strip_prefix(b"\xef\xbb\xbf").unwrap_or(start);
        if start.first().is_some_and(|&b| b != b'#') {
            return false;
        }
    }
    let mut lines = SnapshotLines::new(format.delimiter);
    let _ = first_lines(part.codec, &mut &file, SNAPSHOT_HINT, &mut |l| {
        lines.line(l)
    });
    lines.verdict == Some(true)
}

/// Where a read of `list` begins (§19.10.3): the last part before `below` whose first lines look
/// like a snapshot part's (part 0 is read from the start anyway), else 0.
fn snapshot_start(list: &[parts::Part], below: usize, format: Format) -> usize {
    (1..below.min(list.len()))
        .rev()
        .find(|&i| looks_marked(&list[i], format))
        .unwrap_or(0)
}

/// Where the lines of a part being read go: the replay, and the judge of its first lines.
struct Feed<'a> {
    replay: &'a mut Replay,
    table: &'a mut Table,
    judge: Option<&'a mut SnapshotLines>,
}

impl Feed<'_> {
    fn line(&mut self, l: &Line<'_>) -> bool {
        if let Some(j) = self.judge.as_deref_mut() {
            j.line(l);
        }
        self.replay.line(l, self.table)
    }

    /// Damage met in the part: before the verdict, it is no snapshot part.
    fn damage(&mut self) {
        if let Some(j) = self.judge.as_deref_mut() {
            j.damage();
        }
    }
}

/// Whether `e` says that a part that was listed is gone since: another program renamed or removed it. (A
/// link that leads nowhere is still there.)
fn gone(e: &Error) -> bool {
    matches!(e, Error::Io { path, source } if source.kind() == std::io::ErrorKind::NotFound
        && std::fs::symlink_metadata(path).is_err())
}

/// Whether `file` begins with the `len` bytes that `known` was taken of.
fn begins_with(file: &File, len: u64, known: &Known) -> std::io::Result<bool> {
    #[cfg(test)]
    COMPARED.with(|n| n.set(n.get() + 1));
    Ok(Known::of(file, len)?.is_some_and(|now| now.value() == known.value()))
}

/// A store read from its files. It keeps its last part open, to follow what is appended to it
/// ([`Store::refresh`]): one descriptor, and that file's space if it is deleted meanwhile, until
/// the store is dropped or reads another last part.
pub struct Store {
    path: PathBuf,
    format: Format,
    options: Options,
    table: Table,
    replay: Replay,
    parts: Vec<PartInfo>,
    unreadable: Vec<PathBuf>,
    /// Read only the first this many parts (a prefix to snapshot, §19.2).
    limit: Option<usize>,
    pub(crate) follow: Follow,
    /// What a read for a rewrite took of the last part.
    took: Option<Took>,
    /// A part kept changing while the store was read (an in-place rewrite, §19.8: an earlier one in any way, the
    /// last by more than appends), so the
    /// read may be torn; or a part could not be read for a reason that may pass ([`Store::skip`]).
    /// The next look reads the store again.
    torn: bool,
    /// This read is made since the one before it was overtaken: it looks closer ([`Store::read_part`]).
    again: bool,
    /// A part that was listed was gone when it was to be read: the store is read again.
    vanished: bool,
    /// Another program changed the last part under the read, and not by an append alone: a rewrite in place
    /// (a scrub, a clear), after which the read went on in the new bytes. The store is read again.
    overtaken: bool,
    /// The last part (plain), kept open to follow what is appended to it: no other file takes its
    /// inode meanwhile.
    last: Option<File>,
    /// Whether its directory's timestamp shows every change of its names.
    pub(crate) dirs: parts::DirTrust,
    /// The first part read: the last snapshot part, or 0 (§19.10.3).
    start: usize,
    /// The first part read began with `#_snapshot_#` (§19.10.1), by the lines the read decoded.
    marked: bool,
}

impl Store {
    /// Read the store at `path` (the unnumbered file's path, §20.1.3).
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Store, Error> {
        Store::open_limited(path.as_ref(), options, None, parts::DirTrust::default())
    }

    /// Read only the first `count` parts of the store at `path`: the immutable prefix a
    /// snapshot subsumes (§19.2). Its last part is reported as the active one.
    pub(crate) fn open_prefix(
        path: impl AsRef<Path>,
        options: Options,
        count: usize,
    ) -> Result<Store, Error> {
        Store::open_limited(
            path.as_ref(),
            options,
            Some(count),
            parts::DirTrust::default(),
        )
    }

    /// This read continued with the plain file `path` as one more part: what a reader would see
    /// were it the next part. For a check that is then thrown away; the store is not refreshed.
    pub(crate) fn read_after(mut self, path: &Path) -> Result<Store, Error> {
        let codec = path.to_str().and_then(|p| name::split_codec(p).1);
        let part = parts::Part {
            path: path.to_path_buf(),
            ordinal: None,
            codec,
        };
        self.replay.begin_part(path, false);
        self.read_part(&part, true, None)?;
        Ok(self)
    }

    /// What a reader would see of the store at `path` if `content` were all that it holds: for a check, as
    /// [`Store::read_after`].
    pub(crate) fn holding(path: &Path, content: &[u8]) -> Result<Store, Error> {
        let format = name::format_of(path).ok_or_else(|| Error::BadPath(path.into()))?;
        let options = Options {
            scope: Scope::All,
            ..Options::default()
        };
        Ok(Store::unread(path, format, options).with_part(content, true))
    }

    /// This read continued with a part that holds `content`; `first`: it is the store's first.
    pub(crate) fn with_part(mut self, content: &[u8], first: bool) -> Store {
        let (replay, table) = (&mut self.replay, &mut self.table);
        replay.begin_part(&self.path, first);
        Framer::new().push(content, &mut |l| replay.line(l, table));
        self
    }

    /// What `lines` alone say, which another program has appended since this read: under the settings that it ended with.
    pub(crate) fn since(&self, lines: &[u8]) -> Store {
        let mut since = Store::unread(&self.path, self.format, Options::default());
        since.replay.markers = self.replay.markers.clone();
        since.with_part(lines, false)
    }

    /// This read continued with `lines` as if they were appended to the last part: what a reader then
    /// reads, whatever is written there since. The store is not refreshed after it.
    #[cfg(feature = "cli")]
    pub(crate) fn with_lines(mut self, lines: &[u8]) -> Store {
        let (replay, table) = (&mut self.replay, &mut self.table);
        Framer::resume(self.follow.offset, self.follow.line)
            .push(lines, &mut |l| replay.line(l, table));
        self
    }

    /// Readers take no lock, and an earlier part may be rewritten in place while it is read (a
    /// scrub, §19.8), or a listed one be renamed or removed before it is opened (a rotation, §19.5): a
    /// read that finds one changed so reads the store again, the last one too, where more than an append
    /// came to it meanwhile, up to
    /// [`READS`] times, then is taken as torn ([`Store::incomplete`]).
    /// What was learnt of the directory (`dirs`) is kept from one read to the next.
    fn open_limited(
        path: &Path,
        options: Options,
        limit: Option<usize>,
        dirs: parts::DirTrust,
    ) -> Result<Store, Error> {
        #[cfg(test)]
        LOADED.set(LOADED.get() + 1);
        // What one read said, the next does not say again.
        let said = options.warnings.clone();
        let options = Options {
            warnings: crate::error::once(said.clone()),
            ..options
        };
        let (mut dirs, mut again) = (dirs, false);
        for left in (0..READS).rev() {
            let mut store = match Store::open_once(path, options.clone(), limit, dirs, again) {
                Err(e) if left > 0 && gone(&e) => continue,
                store => store?,
            };
            let kept = store.parts_kept();
            if kept || left == 0 {
                store.torn |= !kept;
                if let (false, Some(w)) = (kept, &options.warnings) {
                    w(&Warning {
                        part: store.path.clone(),
                        offset: None,
                        message: format!(
                            "its parts kept changing, not by appends alone, while they were read ({READS} reads); the read may be torn"
                        ),
                    });
                }
                store.replay.set_warn(said.clone());
                store.options.warnings = said;
                return Ok(store);
            }
            (dirs, again) = (store.dirs, again || store.overtaken);
        }
        unreachable!("the last read is returned")
    }

    /// Whether every part but the last is as it was when it was opened, and none was gone by then.
    fn parts_kept(&self) -> bool {
        #[cfg(test)]
        if TORN.with(|t| t.replace(t.get().saturating_sub(1))) > 0 {
            return false;
        }
        let earlier = self.parts.len().saturating_sub(1);
        !self.vanished && !self.overtaken && (0..earlier).all(|i| self.look(i).1)
    }

    /// Part `i` as it is now, None where it cannot be looked at (a link that leads nowhere, a directory
    /// that may not be entered), and whether it is as it was at the last look: one that could not be
    /// looked at then either is, but not one whose name is gone.
    fn look(&self, i: usize) -> (Option<Stamp>, bool) {
        let path = &self.parts[i].path;
        let then = self.follow.stamps.get(i).copied().flatten();
        match std::fs::metadata(path) {
            Ok(meta) => {
                let now = Some(Stamp::of(&meta));
                (now, now == then)
            }
            Err(e) => {
                let gone = e.kind() == std::io::ErrorKind::NotFound
                    && std::fs::symlink_metadata(path).is_err();
                (None, then.is_none() && !gone)
            }
        }
    }

    /// Read the store once: from the last part whose first lines look like a snapshot part's
    /// (§19.10.3), unless every part is to be read; when the read of that part does not confirm
    /// it (damage before its marker, or a member that fails its check), from the last one before
    /// it that looks so, down to part 0.
    fn open_once(
        path: &Path,
        options: Options,
        limit: Option<usize>,
        mut dirs: parts::DirTrust,
        again: bool,
    ) -> Result<Store, Error> {
        let path = path.to_path_buf();
        let mut format = name::format_of(&path).ok_or_else(|| Error::BadPath(path.clone()))?;
        if let (false, Some(d)) = (format.strict, options.delimiter) {
            if !name::usable_delimiter(d) {
                return Err(Error::Refused(format!(
                    "{}: the delimiter {d:#04x} is not one ASCII character other than a line break",
                    path.display()
                )));
            }
            format.delimiter = d;
        }
        let mut below = usize::MAX;
        loop {
            let hold = Hold::new(options.warnings.clone());
            let attempt = Options {
                warnings: hold.sink(),
                ..options.clone()
            };
            let mut store = Store::unread(&path, format, attempt);
            (store.limit, store.dirs, store.again) = (limit, dirs, again);
            let loaded = store.load(below, &hold);
            if loaded.is_err() || store.start == 0 || store.marked {
                hold.release();
                loaded?;
                store.options.warnings = options.warnings.clone();
                store.replay.set_warn(options.warnings.clone());
                return Ok(store);
            }
            below = store.start;
            dirs = store.dirs;
        }
    }

    /// The store at `path` of which nothing is read yet.
    fn unread(path: &Path, format: Format, options: Options) -> Store {
        let mut replay = Replay::new(format, options.verify, options.warnings.clone());
        if !format.strict {
            replay.lines = options.lines.clone();
        }
        // A loose rewrite works on the lines it keeps and reads no row: no key is wanted.
        let no_rows = Scope::Keys(Vec::new());
        let scope = if options.lines.is_some() && !format.strict {
            &no_rows
        } else {
            &options.scope
        };
        Store {
            replay,
            table: Table::new(scope, format),
            path: path.to_path_buf(),
            format,
            options,
            parts: Vec::new(),
            unreadable: Vec::new(),
            limit: None,
            follow: Follow::default(),
            took: None,
            torn: false,
            vanished: false,
            overtaken: false,
            again: false,
            last: None,
            dirs: parts::DirTrust::default(),
            start: 0,
            marked: false,
        }
    }

    /// Read the parts, from the last one before `below` that looks like a snapshot part; `hold`
    /// holds what the read says while it begins at one, until the part is confirmed.
    fn load(&mut self, below: usize, hold: &Hold) -> Result<(), Error> {
        // Sampled before the listing, so that a name made meanwhile shows as a change.
        let dir = self.dirs.stamp(&self.path);
        let parts::Listing {
            parts: mut list,
            linked,
            notes,
        } = parts::listing(&self.path)?;
        if let Some(n) = self.limit {
            list.truncate(n);
        }
        if list.is_empty() {
            return Err(Error::Missing(self.path.clone()));
        }
        if let Some(w) = &self.options.warnings {
            for message in notes {
                w(&Warning {
                    part: self.path.clone(),
                    offset: None,
                    message,
                });
            }
        }
        let skips = self.format.strict && !self.options.verify && !self.options.every_part;
        self.start = if skips {
            snapshot_start(&list, below, self.format)
        } else {
            0
        };
        let start = self.start;
        if start > 0 {
            hold.begin();
        }
        if !self.options.skip_unreadable {
            if let Some(part) = list[start..]
                .iter()
                .find(|p| p.codec.is_some_and(|c| !c.supported()))
            {
                return Err(unsupported(part));
            }
        }
        self.follow = Follow {
            dir: dir.filter(|_| !linked),
            ..Follow::default()
        };
        // The parts before it are not read, but they are stamped: a change to one of them is a
        // change to the store (§19.10.3), which `refresh` reads again.
        for part in &list[..start] {
            let meta = std::fs::metadata(&part.path).ok();
            self.follow.stamps.push(meta.map(|m| Stamp::of(&m)));
        }
        let last = list.len() - 1;
        let mut judge = SnapshotLines::new(self.format.delimiter);
        for (i, part) in list.iter().enumerate().skip(start) {
            self.replay.begin_part(&part.path, i == start);
            let judging = (i == start).then_some(&mut judge);
            if let Err(e) = self.read_part(part, i == last, judging) {
                if !self.options.skip_unreadable {
                    return Err(e);
                }
                self.skip(i, part, &e);
            }
            if i == start && judge.verdict == Some(true) {
                hold.release(); // the start is confirmed: what it said is said, the rest as it comes
            }
            if self.replay.stopped.is_some() {
                break; // a stop policy ends the read of the whole store (§4.10)
            }
        }
        self.marked = judge.verdict == Some(true);
        // Parts a stop left unread are stamped too, so that `refresh` sees whether they change.
        for part in &list[self.follow.stamps.len()..] {
            let meta = std::fs::metadata(&part.path).ok();
            self.follow.stamps.push(meta.map(|m| Stamp::of(&m)));
        }
        self.parts = list
            .into_iter()
            .enumerate()
            .map(|(i, p)| PartInfo {
                index: i,
                ordinal: p.ordinal,
                path: p.path,
                codec: p.codec,
                active: i == last,
            })
            .collect();
        Ok(())
    }

    /// Replay one part; `last` marks the store's last part, whose end the follow state records.
    /// `judge` gets the part's first lines, and the damage met before its verdict.
    fn read_part(
        &mut self,
        part: &parts::Part,
        last: bool,
        judge: Option<&mut SnapshotLines>,
    ) -> Result<(), Error> {
        let file = lock::open(&part.path).map_err(|e| Error::io(&part.path, e))?;
        let meta = file.metadata().map_err(|e| Error::io(&part.path, e))?;
        if meta.is_dir() {
            return Err(Error::io(
                &part.path,
                std::io::Error::from(std::io::ErrorKind::IsADirectory),
            ));
        }
        let stamp = Stamp::of(&meta);
        let racy = stamp.recent();
        self.follow.stamps.push(Some(stamp));
        #[cfg(test)]
        if let Some(act) = STAMPED.take() {
            act();
        }
        if part.codec.is_some_and(|c| !c.supported()) {
            return Err(unsupported(part));
        }
        let mut feed = Feed {
            replay: &mut self.replay,
            table: &mut self.table,
            judge,
        };
        let mut framer = Framer::new();
        let mut got = 0; // where the part ended as it was read
        // Whether another program rewrites the last part under this read, which then goes on in new bytes, its
        // stamp says, but not whether it was an append. That takes a compare of all that was read, which has
        // to be made ready as it is read, for a tenth of a read more: so only where the part was written to
        // lately, as a program that goes on writing leaves it, and by a read that follows one overtaken. (A
        // compressed part is not read from one end to the other: its bytes are taken before it.)
        let limit = self.options.upto.map(|upto| upto.min(stamp.size));
        let (looks, takes) = (last && limit.is_none(), last && limit.is_some());
        let closer = looks && (self.again || stamp.lately());
        let mut known = (last && (!self.options.once || closer || takes)).then(Known::default);
        let before = match part.codec {
            Some(_) if closer => {
                Known::of(&file, stamp.size).map_err(|e| Error::io(&part.path, e))?
            }
            _ => None,
        };
        let upto = limit.unwrap_or(u64::MAX);
        // The bytes of a compressed part that is read for a rewrite: the ones that are decoded are the ones that the
        // rewrite compares, whatever comes to the file meanwhile.
        let mut packed = Vec::new();
        // Whether what was read ends within a line, or within a member.
        let mut open = false;
        match part.codec {
            Some(codec) => {
                let each = &mut |item: Item<'_>| match item {
                    Item::Data(out) => {
                        open = false;
                        framer.push(&out, &mut |l| feed.line(l))
                    }
                    Item::CutShort { offset, out } => {
                        open = true;
                        feed.damage();
                        feed.replay.cut_short(offset);
                        framer.push(&out, &mut |l| feed.line(l))
                    }
                    Item::Corrupt { offset, out } => {
                        open = true;
                        feed.damage();
                        match feed.replay.corrupt(offset, out.len()) {
                            Policy::Recover => framer.push(&out, &mut |l| feed.line(l)),
                            Policy::Skip => true,
                            Policy::Stop => false,
                        }
                    }
                    Item::Break => {
                        feed.damage();
                        framer.brk();
                        true
                    }
                };
                let read = if takes {
                    let whole = (&file).take(upto).read_to_end(&mut packed);
                    whole.and_then(|_| {
                        known.iter_mut().for_each(|known| known.update(&packed));
                        #[cfg(test)]
                        if let Some(act) = PACKED.take() {
                            act();
                        }
                        codec::read_items(codec, &packed[..], each)
                    })
                } else {
                    codec::read_items(codec, &file, each)
                };
                got = read.map_err(|e| Error::io(&part.path, e))?;
            }
            None => {
                let mut buf = vec![0u8; 1 << 20];
                let mut bytes = (&file).take(upto);
                let mut going = true;
                loop {
                    let n = match bytes.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(Error::io(&part.path, e)),
                    };
                    got += n as u64;
                    if let Some(known) = &mut known {
                        known.update(&buf[..n]);
                    }
                    open = buf[n - 1] != b'\n';
                    going = going && framer.push(&buf[..n], &mut |l| feed.line(l));
                    if !going && !takes {
                        break; // (else on to the end: what a stop left unread goes too)
                    }
                }
            }
        }
        if looks {
            let io = |e: std::io::Error| Error::io(&part.path, e);
            let was = match part.codec {
                Some(_) => before.as_ref().map(|known| (stamp.size, known)),
                None => known.as_ref().map(|known| (got, known)),
            };
            self.overtaken = Stamp::of(&file.metadata().map_err(io)?) != stamp
                && match was {
                    Some((len, known)) => !begins_with(&file, len, known).map_err(io)?,
                    None => true,
                };
        }
        if takes {
            let codec = part.codec;
            let size = upto; // (no more than the part had)
            let all = codec.map_or(got, |_| packed.len() as u64) == size;
            let read = known.clone().filter(|_| all);
            let open = open || codec.is_some() && !framer.tail().is_empty();
            self.took = read.map(|known| Took {
                stamp: Stamp { size, ..stamp },
                known,
                codec,
                open,
            });
        }
        if self.replay.stopped.is_some() {
            return Ok(());
        }
        if last {
            // As far as it was read, as in [`Store::follow_append`].
            let size = stamp.size.min(got);
            *self.follow.stamps.last_mut().expect("pushed above") = Some(Stamp { size, ..stamp });
        }
        if self.format.strict {
            self.replay.tail(framer.tail().len());
        } else if !framer.tail().is_empty() || framer.tail_after_bom() {
            // TSVZ.py reads a loose file's unterminated last line as a line (a file of only a
            // byte-order mark holds one: the mark).
            let at = (framer.number() + 1, framer.committed());
            let bom = framer.tail_after_bom();
            let rows = self.table.slots.len();
            self.replay
                .loose_tail(framer.tail(), bom, at, &mut self.table);
            self.follow.lone = last && part.codec.is_none() && self.table.slots.len() > rows;
        }
        if last && part.codec.is_none() {
            self.follow.offset = framer.committed();
            self.follow.line = framer.number();
            self.follow.tail = framer.tail().to_vec();
            let known = known.filter(|_| !self.options.once);
            self.follow.racy = racy && known.is_some();
            self.follow.known = known;
            self.last = (!takes).then_some(file);
        }
        self.follow.past = lock::on_nfs();
        Ok(())
    }

    /// Record part `i` as skipped: it could not be read (§21.8.5). The replay goes on with the
    /// next part from the state it had reached.
    fn skip(&mut self, i: usize, part: &parts::Part, e: &Error) {
        self.unreadable.push(part.path.clone());
        if self.follow.stamps.len() == i {
            let meta = std::fs::metadata(&part.path).ok();
            self.follow.stamps.push(meta.map(|m| Stamp::of(&m)));
        }
        if gone(e) {
            self.vanished = true;
            return;
        }
        let reason = match e {
            Error::Io { source, .. } => {
                use std::io::ErrorKind::{IsADirectory, NotFound, PermissionDenied};
                if self.follow.stamps[i].is_some()
                    && !matches!(source.kind(), IsADirectory | NotFound | PermissionDenied)
                {
                    // It may pass (no free descriptor, a failed read), which the file does not
                    // show: the next look reads the store again. (Of a part that cannot be looked at
                    // the next look shows it.)
                    self.torn = true;
                }
                source.to_string()
            }
            other => other.to_string(),
        };
        if let Some(w) = &self.options.warnings {
            w(&Warning {
                part: part.path.clone(),
                offset: None,
                message: format!(
                    "skipped this part, which cannot be read ({reason}); the read is incomplete"
                ),
            });
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn options(&self) -> &Options {
        &self.options
    }

    pub fn len(&self) -> usize {
        self.table.live
    }

    pub fn is_empty(&self) -> bool {
        self.table.live == 0
    }

    pub fn markers(&self) -> &Markers {
        &self.replay.markers
    }

    /// The key a requested KEY names (§20.2.7): while the final stripping is on, a key a reader
    /// would strip names the live key equal to it, else what a reader resolves it to (§7.7).
    /// In a loose file, the key a reader names it by ([`crate::loose::name`]: a line break or a
    /// delimiter at its end stays, a blank goes), or, for a key no row can have, the key itself.
    pub fn lookup_key<'k>(&self, requested: &'k str) -> Cow<'k, str> {
        if !self.format.strict {
            return crate::loose::lookup(requested, self.format.delimiter);
        }
        let strip = self.format.strict && self.replay.markers.strip;
        crate::write::name_key(requested, self.format.delimiter, strip, |k| {
            self.table.index.contains_key(k)
        })
    }

    pub fn get(&self, key: &str) -> Option<Row<'_>> {
        let i = *self.table.index.get(key)?;
        let width = self.width();
        self.table.slots[i].as_ref().map(|s| row_of(s, width))
    }

    /// What a read of a missing key returns (§14.5): the current defaults, or None (not-found).
    /// A loose file returns none, as TSVZ.py's command line does.
    pub fn missing(&self) -> Option<Row<'_>> {
        if !self.format.strict || !self.replay.markers.return_missing {
            return None;
        }
        Some(Row::new(
            &EMPTY_CELLS,
            &self.replay.markers.defaults,
            false,
            self.width(),
        ))
    }

    /// The width rows are padded to, in value columns: see [`Row`]. 0 before any data row.
    pub fn width(&self) -> usize {
        self.replay.width.unwrap_or(0)
    }

    /// Live keys and rows in first-appearance order (§3.4).
    pub fn iter(&self) -> impl Iterator<Item = (&str, Row<'_>)> {
        let width = self.width();
        self.table.slots[self.table.first..]
            .iter()
            .flatten()
            .map(move |s| (&*s.key, row_of(s, width)))
    }

    pub fn first(&self) -> Option<(&str, Row<'_>)> {
        self.iter().next()
    }

    pub fn last(&self) -> Option<(&str, Row<'_>)> {
        let width = self.width();
        self.table
            .slots
            .iter()
            .rev()
            .flatten()
            .next()
            .map(|s| (&*s.key, row_of(s, width)))
    }

    pub fn stopped(&self) -> Option<&Damage> {
        self.replay.stopped.as_ref()
    }

    /// Whether the first part this read replayed begins with `#_snapshot_#` (§19.10.1), as its
    /// lines came out of the read: its first committed line, or its second after a comment, with
    /// no damage met before it.
    pub(crate) fn marked(&self) -> bool {
        self.marked
    }

    /// Whether this read began at a snapshot part and left out the parts before it (§19.10.3).
    pub(crate) fn skipped_parts(&self) -> bool {
        self.start > 0
    }

    /// Whether another program rewrote the last part under every one of the reads that were made.
    pub(crate) fn overtaken(&self) -> bool {
        self.overtaken
    }

    /// Whether the last `#_defaults_#` line of a strict store took the defaults off.
    pub(crate) fn defaults_reset(&self) -> bool {
        self.replay.defaults_reset
    }

    /// The highest spec version a `#_version_#` line of the read declared (1 when none did).
    pub(crate) fn newest_version(&self) -> u64 {
        self.replay.newest
    }

    /// Whether the store still has the parts it read, by name: known without listing them while
    /// the directory is as the last check found it and old enough for its timestamp to show a
    /// change; else they are listed, and the directory's timestamp recorded when they are,
    /// unless part 0 was a symbolic link in that listing.
    fn same_parts(&mut self) -> Result<bool, Error> {
        // Where the directory's timestamp is kept (parts::DirTrust), the same device, inode and
        // timestamp, not too recent when last listed, mean the same names; elsewhere (a union
        // file system shows one branch's; network ones lag) it is listed.
        let now = self.dirs.stamp(&self.path);
        if now.is_some() && now == self.follow.dir {
            return Ok(true);
        }
        let parts::Listing {
            parts: mut listed,
            linked,
            ..
        } = parts::listing(&self.path)?;
        if let Some(n) = self.limit {
            listed.truncate(n);
        }
        if listed
            .iter()
            .map(|p| &p.path)
            .ne(self.parts.iter().map(|p| &p.path))
        {
            return Ok(false);
        }
        self.follow.dir = now.filter(|_| !linked);
        Ok(true)
    }

    /// Whether the read met a checksum marker (§15).
    pub(crate) fn has_checksums(&self) -> bool {
        self.replay.checksums
    }

    /// The parts skipped because they could not be read (with [`Options::skip_unreadable`]).
    pub fn unreadable(&self) -> &[PathBuf] {
        &self.unreadable
    }

    /// Whether the read missed something: a part was skipped, a `stop` policy ended it (§4.10), or other
    /// programs rewrote the store under every one of ten reads. Such a read has failed, and nothing should be
    /// changed on its strength.
    pub fn incomplete(&self) -> bool {
        self.replay.stopped.is_some() || !self.unreadable.is_empty() || self.torn
    }

    pub fn damaged(&self) -> bool {
        self.damage().is_some()
    }

    /// Where the read met damaged data first: the part and the offset.
    pub(crate) fn damage(&self) -> Option<&(PathBuf, u64)> {
        self.replay.damaged.as_ref()
    }

    /// The last part that a rewrite keeps a copy of ([`Replay::lossy`]).
    pub(crate) fn lossy(&self) -> Option<&Path> {
        self.replay.lossy.as_deref()
    }

    pub fn mismatches(&self) -> &[Mismatch] {
        &self.replay.mismatches
    }

    /// The warnings of checksum lines that the read did not check, one for each algorithm that this crate does not know.
    pub(crate) fn unchecked(&self) -> &[Warning] {
        &self.replay.unchecked
    }

    pub fn header(&self) -> Option<&str> {
        self.replay.header.as_deref()
    }

    /// Whether a loose file's column count is one; None before its first keyed line.
    pub(crate) fn one_column(&self) -> Option<bool> {
        self.replay.one_column
    }

    pub fn parts(&self) -> &[PartInfo] {
        &self.parts
    }

    /// Catch up with the files (TSVZ.py's `sync`): replay what was appended
    /// to the last part since the last read; read the whole store again when anything else
    /// changed — the part list, an earlier part, a compressed last part, a stopped read, or an
    /// in-place rewrite (the last part no longer begins with the bytes read of it, which are all
    /// compared: about 0.2 s a GB).
    pub fn refresh(&mut self) -> Result<Refreshed, Error> {
        match self.catch_up(None)? {
            Some(done) => Ok(done),
            None => self.reload(),
        }
    }

    /// Where the store is on NFS: look at it once more as its server has it, not its client ([`lock::Past`]). Returns whether it is there.
    pub(crate) fn ask_the_server(&mut self) -> Result<bool, Error> {
        let last = self.parts.last().and_then(|p| lock::Past::on(&p.path));
        let Some((_past, file)) = last else {
            return Ok(false);
        };
        if self.catch_up(Some(&file))?.is_none() {
            self.empty();
            self.reload()?;
        }
        Ok(true)
    }

    /// [`Store::refresh`], but None where the store would have to be read again. It opens and closes
    /// no part, so a classic lock that its caller holds on one stays (docs/limitations.md). `locked`:
    /// the last part as its caller holds it locked, to read it through: a share mounted by an older
    /// Linux client lets nothing else read it then, this process's other descriptors neither.
    pub(crate) fn catch_up(&mut self, locked: Option<&File>) -> Result<Option<Refreshed>, Error> {
        let own = self.follow.own.take();
        // (what was read by the pages of an NFS client can be wrong behind a right stamp: [`lock::Guard::past`])
        let doubt = lock::on_nfs() && !self.follow.past;
        self.follow.racy |= doubt;
        if self.torn || doubt && self.parts.len() > 1 || !self.same_parts()? {
            return Ok(None);
        }
        for i in 0..self.parts.len() {
            let (now, same) = self.look(i);
            let last = i + 1 == self.parts.len();
            if let (true, Some(stamp)) = (last && (!same || self.follow.racy), now) {
                // (an append of its own moved the stamp: one that stands still is another program's)
                let mut own = !same && own == Some(stamp);
                let mut done = Refreshed::Unchanged;
                // A piece at a time ([`PIECE`]), each a look that read less than the size says.
                while let Some(step) = self.follow_append(stamp, own, locked)? {
                    if step == Refreshed::Unchanged {
                        return Ok(Some(done));
                    }
                    done = step;
                    if self.last_look().is_some_and(|at| at.size >= stamp.size) {
                        return Ok(Some(done));
                    }
                    // Nobody wrote since, while the stamp stands (one too young does not tell).
                    own = !self.follow.racy;
                }
                return Ok(None);
            }
            if !same {
                return Ok(None);
            }
        }
        Ok(Some(Refreshed::Unchanged))
    }

    /// Close the last part where it is kept open to follow it. (A lease of a file is had only while nobody has it open, this process too:
    /// [`crate::lock::alone`].)
    #[cfg(feature = "cli")]
    pub(crate) fn let_go(&mut self) {
        self.last = None;
    }

    /// [`Store::refresh`], but the store then holds what the last part's first `end` bytes say, no more. It keeps no file open: the next look reads all
    /// again.
    #[cfg(feature = "cli")]
    pub(crate) fn refresh_upto(&mut self, end: u64) -> Result<(), Error> {
        // (what was read behind `end` no refresh gives back)
        if self.last_look().is_some_and(|at| at.size <= end) {
            // (one that was let go of is opened again: what was read of it is compared then, not read and replayed anew)
            if self.last.is_none() {
                self.last = self.parts.last().and_then(|p| lock::open(&p.path).ok());
            }
            self.refresh()?;
        }
        // (a last line without its end that is left out now: its row goes, where the file still begins with what was read, and nothing is read again)
        let (offset, read) = (self.follow.offset, end + self.follow.tail.len() as u64);
        let known = match self.follow.lone && offset == end {
            true => self.follow.known.take(),
            false => None,
        };
        if let (Some(known), Some(part)) = (known, self.parts.last()) {
            let io = |e| Error::io(&part.path, e);
            if begins_with(&lock::open(&part.path).map_err(io)?, read, &known).map_err(io)? {
                let row = self.table.slots.last().and_then(Option::as_ref);
                let key = row.map(|slot| slot.key.clone());
                key.iter().for_each(|key| self.table.delete(key));
                let look = self.follow.stamps.last_mut().and_then(Option::as_mut);
                look.into_iter().for_each(|at| at.size = end);
                self.last = None;
                return Ok(());
            }
        }
        // (a read goes on to the end of a part that grows meanwhile, but its look says the size from before that: it is asked for once more)
        let now = self.parts.last().map(|p| std::fs::metadata(&p.path));
        let grown = !matches!(now, Some(Ok(now)) if now.len() == end);
        if grown || self.last_look().is_none_or(|at| at.size != end) {
            let options = Options {
                upto: Some(end),
                warnings: None, // (said by the read before)
                ..self.options.clone()
            };
            let read = Store::open_limited(&self.path, options, self.limit, self.dirs)?;
            let options = self.options.clone();
            *self = Store { options, ..read };
        }
        self.last = None;
        Ok(())
    }

    /// Let go of the rows before a [`Store::reload`] whose error ends the work on them: until then there is room for them once, not twice. What is left reads as torn.
    pub(crate) fn empty(&mut self) {
        self.table = Table::default();
        self.torn = true;
    }

    pub(crate) fn reload(&mut self) -> Result<Refreshed, Error> {
        *self = Store::open_limited(&self.path, self.options.clone(), self.limit, self.dirs)?;
        Ok(Refreshed::Reloaded)
    }

    /// What a read for a rewrite took of the last part; None where the read did not come to it, or it was cut meanwhile.
    pub(crate) fn took(&self) -> Option<&Took> {
        self.took.as_ref()
    }

    /// The last part's stamp at the last look: its bytes up to then at least were read.
    pub(crate) fn last_look(&self) -> Option<Stamp> {
        self.follow.stamps.last().copied().flatten()
    }

    /// Whether [`Store::refresh`] would take longer to read what the last part has more than to
    /// compare what was read of it (it does from about a tenth of that on: 100 MB are read in 0.13
    /// to 0.9 s, by the rows' length, and compared in 0.02 s), or would read the store again: not
    /// work for the time a lock is held. A compressed store on NFS that was last read under its
    /// lock is not: it is read there again in any case, and what a refresh before that read would
    /// take is thrown away.
    pub(crate) fn far_behind(&self) -> bool {
        let read = self.follow.offset + self.follow.tail.len() as u64;
        let last = self.parts.last().map(|p| std::fs::metadata(&p.path));
        let Some(Ok(meta)) = last else {
            return true;
        };
        match &self.follow.known {
            None => !self.follow.past,
            Some(_) => meta.len().saturating_sub(read) > read / 10,
        }
    }

    /// Whether `file` is the last part as it was last read: another can have been put in its place
    /// since `file` was opened, or a part begun after it.
    pub(crate) fn ends_in(&self, file: &File) -> Result<bool, Error> {
        let meta = file.metadata().map_err(|e| Error::io(&self.path, e))?;
        Ok(self.last_look().is_some_and(|at| at.ino == meta.ino()))
    }

    /// Replay what was appended to the last part, whose stamp is now `stamp`, or the first [`PIECE`] of
    /// it; None when it changed some other way. `own`: only the reader's own appends came since the
    /// last look. `locked`: see [`Store::catch_up`].
    fn follow_append(
        &mut self,
        stamp: Stamp,
        own: bool,
        locked: Option<&File>,
    ) -> Result<Option<Refreshed>, Error> {
        let racy = stamp.recent();
        let last = self.parts.len() - 1;
        let old = self.follow.stamps.get(last).copied().flatten();
        let file = locked.or(self.last.as_ref());
        let (Some(old), Some(mut known), Some(file)) = (old, self.follow.known.clone(), file)
        else {
            return Ok(None);
        };
        let (offset, held) = (self.follow.offset, self.follow.tail.len());
        let read = offset + held as u64;
        if self.replay.stopped.is_some()
            || stamp.ino != old.ino
            || stamp.size < read
            // The read ended on a byte-order mark alone, which the framer took off: an appended
            // line is the part's line 1 (its header, its key, its column count), which a follow
            // that resumes after the mark does not make it.
            || (offset > 0 && self.follow.line == 0)
        {
            return Ok(None);
        }
        let path = self.parts[last].path.clone();
        let io = |e: std::io::Error| Error::io(&path, e);
        #[cfg(not(test))]
        let piece = held as u64 + PIECE;
        #[cfg(test)]
        let piece = held as u64 + PIECES.with(|p| p.get());
        let there = stamp.size.saturating_sub(offset).min(piece);
        let mut data = Vec::with_capacity(there as usize + 1);
        let mut reader: &File = file;
        reader.seek(SeekFrom::Start(offset)).map_err(io)?;
        let mut first = Read::take(reader, piece);
        first.read_to_end(&mut data).map_err(io)?;
        if data.len() as u64 == piece {
            match memchr::memrchr(b'\n', &data) {
                Some(i) => data.truncate(i + 1), // whole lines: the next piece begins with the rest
                None => _ = reader.read_to_end(&mut data).map_err(io)?, // (a line longer than that)
            }
        }
        #[cfg(test)]
        HELD.with(|h| h.set(h.get().max(data.len())));
        // Now, not before the rest was read, so that a rewrite during that read shows too. An
        // append by this process cuts an unfinished line, so one is always compared.
        let own = own && held == 0 && Stamp::of(&file.metadata().map_err(io)?) == stamp;
        // As far as it was read: where a read gave less than the size says, the next look goes on.
        let size = offset + data.len() as u64;
        // Of a look's pieces the first and the last ask for a compare, of all that was read before
        // them. One between them leaves it to the next, or to the next look (`racy`): it would cost
        // minutes for 10 GB while another program goes on writing.
        let goes_on = (old.mtime, old.ctime) == (stamp.mtime, stamp.ctime);
        let between = goes_on && read < size && size < stamp.size;
        let compare = !own || self.follow.racy;
        if compare && !between && !begins_with(file, read, &known).map_err(io)? {
            return Ok(None); // rewritten in place (§19.8)
        }
        let Some(new) = data.get(held..) else {
            return Ok(None); // cut short as it was read
        };
        let ended = data.is_empty() || data.ends_with(b"\n");
        if !self.format.strict && !new.is_empty() && (held > 0 || !ended) {
            // A loose file's unterminated last line is read as a line (TSVZ.py's): read again
            // where one was, or is, and something has come.
            return Ok(None);
        }
        self.follow.stamps[last] = Some(Stamp { size, ..stamp });
        self.follow.racy = if between { compare } else { racy && !own };
        // (a handler's own rows are right on the pages of its client: what was read past them before stays so)
        self.follow.past = match lock::on_nfs() {
            true => self.follow.past || compare && !between,
            false => self.follow.past && own,
        };
        if new.is_empty() {
            return Ok(Some(Refreshed::Unchanged));
        }
        known.update(new);
        let mut framer = Framer::resume(offset, self.follow.line);
        let (replay, table) = (&mut self.replay, &mut self.table);
        replay.begin_part(&path, last == self.start && offset == 0);
        framer.push(&data, &mut |l| replay.line(l, table));
        if self.replay.stopped.is_none()
            && !framer.tail().is_empty()
            && framer.tail() != self.follow.tail.as_slice()
        {
            self.replay.tail(framer.tail().len());
        }
        self.follow.known = Some(known);
        self.follow.offset = framer.committed();
        self.follow.line = framer.number();
        self.follow.tail = framer.tail().to_vec();
        Ok(Some(Refreshed::Followed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::Writer;
    use std::fs;
    use std::io::Write;

    fn write(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, data).unwrap();
        p
    }

    fn rows(store: &Store) -> Vec<Vec<String>> {
        store
            .iter()
            .map(|(k, r)| std::iter::once(k.to_string()).chain(r.to_vec()).collect())
            .collect()
    }

    fn v(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn a_directory_that_does_not_keep_its_timestamp_is_listed_at_every_check() {
        // A union file system (mergerfs) may create a file on a branch whose directory's
        // timestamp is not the one shown: an unchanged timestamp proves nothing there.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let _ahead = parts::RunAhead::by(60);
        let mut store = Store::open(&p, Options::default()).unwrap();
        store.dirs = parts::DirTrust::not_kept(); // as on mergerfs, NFS, SMB, …
        let before = parts::listings();
        store.refresh().unwrap();
        assert_eq!(parts::listings() - before, 1);
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        store.refresh().unwrap();
        assert_eq!(store.len(), 2, "the new part was read");
    }

    #[test]
    fn a_part_0_that_is_a_symbolic_link_is_listed_at_every_check() {
        // It is listed by its target, which may appear elsewhere, the directory unchanged.
        let root = tempfile::tempdir().unwrap();
        let (d, o) = (root.path().join("d"), root.path().join("o"));
        fs::create_dir(&d).unwrap();
        fs::create_dir(&o).unwrap();
        if !parts::fine_times(&d.join("other.tsvz")) {
            return;
        }
        let p = d.join("s.tsvz");
        std::os::unix::fs::symlink(o.join("real.tsvz"), &p).unwrap();
        write(&d, "s.tsvz.1", b"b\t2\n");
        let _ahead = parts::RunAhead::by(60);
        let mut store = Store::open(&p, Options::default()).unwrap();
        assert_eq!(store.len(), 1);
        // A check that lists the same names keeps no stamp either.
        assert_eq!(store.refresh().unwrap(), Refreshed::Unchanged);
        write(&o, "real.tsvz", b"a\t1\n");
        store.refresh().unwrap();
        assert_eq!(store.len(), 2, "part 0 was read");
    }

    #[test]
    fn a_part_0_that_became_a_symbolic_link_is_listed_at_every_check() {
        // After a stamp was trusted: the listing, not the file system, says part 0 is a link.
        let root = tempfile::tempdir().unwrap();
        let (d, o) = (root.path().join("d"), root.path().join("o"));
        fs::create_dir(&d).unwrap();
        fs::create_dir(&o).unwrap();
        let p = write(&d, "s.tsvz", b"a\t1\n");
        write(&d, "s.tsvz.1", b"b\t2\n");
        if !parts::fine_times(&p) {
            return;
        }
        let _ahead = parts::RunAhead::by(60);
        let mut store = Store::open(&p, Options::default()).unwrap();
        assert_eq!(store.refresh().unwrap(), Refreshed::Unchanged);
        fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(o.join("real.tsvz"), &p).unwrap();
        let _later = parts::RunAhead::by(60);
        store.refresh().unwrap();
        assert_eq!(store.len(), 1);
        write(&o, "real.tsvz", b"a\t9\n");
        store.refresh().unwrap();
        assert_eq!(store.len(), 2, "part 0 was read");
    }

    #[test]
    fn a_part_0_that_is_no_longer_a_link_lets_the_directory_be_trusted_again() {
        let root = tempfile::tempdir().unwrap();
        let (d, o) = (root.path().join("d"), root.path().join("o"));
        fs::create_dir(&d).unwrap();
        fs::create_dir(&o).unwrap();
        let p = d.join("s.tsvz");
        std::os::unix::fs::symlink(write(&o, "real.tsvz", b"a\t1\n"), &p).unwrap();
        write(&d, "s.tsvz.1", b"b\t2\n");
        if !parts::fine_times(&d.join("other.tsvz")) {
            return;
        }
        let _ahead = parts::RunAhead::by(60);
        let mut store = Store::open(&p, Options::default()).unwrap();
        fs::remove_file(&p).unwrap();
        write(&d, "s.tsvz", b"a\t1\n");
        let _later = parts::RunAhead::by(60);
        store.refresh().unwrap();
        let before = parts::listings();
        assert_eq!(store.refresh().unwrap(), Refreshed::Unchanged);
        assert_eq!(parts::listings(), before, "trusted again");
    }

    #[test]
    fn a_read_done_again_keeps_what_the_store_learnt_of_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        TORN.with(|t| t.set(2));
        let before = parts::asked();
        Store::open(&p, Options::default()).unwrap();
        assert_eq!(parts::asked() - before, 1, "asked by the first read only");
    }

    #[test]
    fn a_kept_directory_timestamp_spares_the_listing_until_a_name_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        assert!(!parts::keeps_dir_times(Path::new("/nowhere/at/all/s.tsvz")));
        if !parts::fine_times(&p) {
            return;
        }
        // A directory last changed long ago: its timestamp is trusted as it is.
        let _ahead = parts::RunAhead::by(60);
        let mut store = Store::open(&p, Options::default()).unwrap();
        let before = parts::listings();
        assert_eq!(store.refresh().unwrap(), Refreshed::Unchanged);
        assert_eq!(
            parts::listings(),
            before,
            "nothing changed: the directory is not listed"
        );
        // A new name moves the timestamp: the directory is listed, the new part read.
        parts::after_a_tick(dir.path());
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        store.refresh().unwrap();
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn a_new_part_is_seen_though_the_directory_modification_time_was_set_back() {
        // rsync -a, tar x, cp -p, touch -r set a directory's modification time back to what it
        // was; its change time, which every name change sets, no program can.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        if !parts::fine_times(&p) {
            return;
        }
        let _ahead = parts::RunAhead::by(60);
        let mut store = Store::open(&p, Options::default()).unwrap();
        let listed = fs::metadata(dir.path()).unwrap().modified().unwrap();
        parts::after_a_tick(dir.path());
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        fs::File::open(dir.path())
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(listed))
            .unwrap();
        store.refresh().unwrap();
        assert_eq!(store.len(), 2, "the new part was read");
    }

    #[test]
    fn a_reload_keeps_what_the_store_learnt_of_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let mut store = Store::open(&p, Options::default()).unwrap();
        store.dirs = parts::DirTrust::not_kept();
        let before = parts::asked();
        store.reload().unwrap();
        assert_eq!(parts::asked(), before, "not asked again");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn on_nfs_what_was_read_without_the_lock_is_compared_under_it_once() {
        // A page that the client had read by an older size has zero bytes for rows, behind a right stamp. (Each comparison reads the store from the server while others wait.)
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\nb\t2\n");
        std::thread::sleep(std::time::Duration::from_millis(20)); // (written just now it is compared once anyway: `Stamp::recent`)
        let mut store = Store::open(&p, Options::default()).unwrap();
        let file = fs::OpenOptions::new().read(true).append(true).open(&p);
        let file = file.unwrap();
        // (how often it is compared, and whether it is to be read again)
        let looks = |store: &mut Store, file: &File, on_nfs: bool| {
            parts::ON_NFS.with(|on| on.set(on_nfs));
            let guard = lock::lock(file).unwrap();
            parts::ON_NFS.with(|on| on.set(false));
            let before = COMPARED.with(|n| n.get());
            let done = store.catch_up(Some(guard.file())).unwrap();
            if done.is_none() {
                store.reload().unwrap();
            }
            (COMPARED.with(|n| n.get()) - before, done.is_none())
        };
        let all = [false, true, true].map(|on_nfs| looks(&mut store, &file, on_nfs));
        assert_eq!(all, [(0, false), (1, false), (0, false)]);
        (&file).write_all(b"c\t3\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(store.refresh().unwrap(), Refreshed::Followed); // (by the pages)
        let all = [true, true].map(|on_nfs| looks(&mut store, &file, on_nfs));
        assert_eq!(all, [(1, false), (0, false)]);
        // Of several parts all are read again, once.
        let p = write(dir.path(), "s.tsvz.7", b"d\t4\n");
        let last = fs::OpenOptions::new().read(true).append(true).open(p);
        let last = last.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.refresh().unwrap();
        let all = [true, true].map(|on_nfs| looks(&mut store, &last, on_nfs).1);
        assert_eq!((all, store.len()), ([true, false], 4));
    }

    #[test]
    fn following_appends_keeps_a_classic_lock() {
        // A handler follows the files while its writer holds the lock. Where the lock is a
        // classic POSIX one, closing any descriptor of the file in the process releases it, so
        // a follow must open and close none.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let mut store = Store::open(&p, Options::default()).unwrap();
        let file = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let guard = crate::lock::lock_classic(&file, 0).unwrap();
        for i in 0..3 {
            (&file).write_all(format!("k{i}\tv\n").as_bytes()).unwrap();
            assert_eq!(store.refresh().unwrap(), Refreshed::Followed);
            assert!(
                crate::lock::locked_elsewhere(&p),
                "follow {i} released the classic lock"
            );
        }
        drop(guard);
        assert_eq!(store.len(), 4);
    }

    #[test]
    fn a_loose_delimiter_must_be_one_ascii_character_other_than_a_line_break() {
        // A byte past ASCII cuts characters in two (a panic); a line break splits rows.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.tsv");
        fs::write(&p, "a\u{a7}1\n\u{e7}\n").unwrap();
        for d in [0xA7, 0x80, b'\n', b'\r'] {
            let options = Options {
                delimiter: Some(d),
                ..Options::default()
            };
            let e = Store::open(&p, options).err().expect("refused");
            assert!(e.to_string().contains("delimiter"), "{d:#x}: {e}");
        }
    }

    #[test]
    fn a_part_rewritten_while_the_store_is_read_is_read_again() {
        // A multi-part scrub rewrites an earlier part in place, and readers take no lock: a
        // read that saw it change reads the store again rather than answer from torn bytes.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        fs::write(&p, "a\t1\n#_version_#\tx\nb\t2\n").unwrap();
        fs::write(dir.path().join("s.tsvz.1"), "z\t9\n").unwrap();
        let fired = Arc::new(AtomicUsize::new(0));
        let mut options = Options::default();
        let (part, count) = (p.clone(), fired.clone());
        options.warnings = Some(Arc::new(move |_: &Warning| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::write(&part, "c\t3\n").unwrap(); // the compaction lands mid-read
            }
        }));
        let s = Store::open(&p, options).unwrap();
        let keys: Vec<&str> = s.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["c", "z"]);
        assert!(!s.incomplete());
    }

    #[test]
    fn the_first_row_is_found_without_a_step_over_the_rows_that_were_taken() {
        // `popitem first` through a handler stepped over the slot of each row taken before it: 1 ms a row, half a
        // million rows into the queue.
        let format = name::format_of(Path::new("s.tsvz")).unwrap();
        let mut table = Table::new(&Scope::All, format);
        let binding = Replay::new(format, false, None).binding();
        let mut there: Vec<u32> = Vec::new();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rows = 0;
        for _ in 0..20_000 {
            (x, rows) = ((x ^ (x << 13)).rotate_left(7).wrapping_mul(5), rows + 1);
            // Rows come, the first go, and now and then any other does; at times all of them.
            match x % 8 {
                0..=3 => {
                    table.put(&rows.to_string(), Cells::default(), &binding);
                    there.push(rows);
                }
                4..=6 if !there.is_empty() => table.delete(&there.remove(0).to_string()),
                7 if !there.is_empty() => {
                    let at = (x >> 8) as usize % there.len();
                    table.delete(&there.remove(at).to_string());
                }
                _ => {}
            }
            if x % 4000 == 9 {
                there.drain(..).for_each(|k| table.delete(&k.to_string()));
            }
            let first = table.slots.get(table.first).map(|slot| match slot {
                Some(slot) => slot.key.parse().unwrap(),
                None => panic!("a free slot"),
            });
            assert_eq!(first, there.first().copied());
            assert!(table.slots[..table.first].iter().all(Option::is_none));
            assert_eq!(table.live, there.len());
        }
        assert!(rows > 1000 && !there.is_empty());
    }

    #[test]
    fn order_last_wins_and_rewrite_after_delete_moves_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\nb\t2\na\nc\t3\na\t4\nb\t5\n");
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(
            rows(&s),
            vec![v(&["b", "5"]), v(&["c", "3"]), v(&["a", "4"])]
        );
        assert_eq!(s.len(), 3);
        assert_eq!(s.first().unwrap().0, "b");
        assert_eq!(s.last().unwrap().0, "a");
    }

    #[test]
    fn defaults_resolve_per_binding_and_missing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"#_defaults_#\tguest\t0\nalice\tAlice\t30\nbob\tBob\ncarol\t\t25\n#_defaults_#\tnew\nbob\tBob\n");
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(s.get("carol").unwrap().to_vec(), v(&["", "25"]));
        assert_eq!(s.get("bob").unwrap().to_vec(), v(&["Bob", ""]));
        assert_eq!(s.missing().unwrap().to_vec(), v(&["new", ""]));
        assert!(s.get("dave").is_none());
        let q = write(dir.path(), "q.tsvz", b"#_fill_empty_with_default_#\ttrue\n#_defaults_#\td1\td2\na\t\tq\n#_return_defaults_when_missing_#\tfalse\n");
        let s = Store::open(&q, Options::default()).unwrap();
        assert_eq!(s.get("a").unwrap().to_vec(), v(&["d1", "q"]));
        assert!(s.missing().is_none());
    }

    #[test]
    fn a_loose_read_decodes_the_cells_of_the_rows_it_wants_only() {
        // 0.2.1 decoded every line's cells, and padded them, before it asked whether the read
        // wanted that key: `get` of one key in a 120 MB file took twice 0.2.0's time.
        use crate::loose::DECODED;
        let dir = tempfile::tempdir().unwrap();
        let text: String = (0..1000).map(|i| format!("k{i}\t{i}\tx\n")).collect();
        let p = write(
            dir.path(),
            "s.tsv",
            format!("#_defaults_#\tP\tQ\n{text}").as_bytes(),
        );
        DECODED.with(|n| n.set(0));
        let one = Options {
            scope: Scope::Keys(vec!["k5".into()]),
            ..Options::default()
        };
        let s = Store::open(&p, one).unwrap();
        assert_eq!(s.get("k5").unwrap().to_vec(), ["5", "x"]);
        // the key named (`loose::lookup` reads it as a line), the `#_defaults_#` line, whose cells
        // every later row may take, and the row wanted
        assert_eq!(DECODED.with(|n| n.get()), 3);
        DECODED.with(|n| n.set(0));
        let keys = Options {
            scope: Scope::KeysOnly,
            ..Options::default()
        };
        assert_eq!(Store::open(&p, keys).unwrap().len(), 1000);
        assert_eq!(DECODED.with(|n| n.get()), 1);
    }

    #[test]
    fn a_loose_row_keeps_its_own_cells_padded_only_where_a_default_fills_one() {
        // A wide first keyed line made every row hold that many cells (8 bytes a cell): a row is
        // padded as it is read, as 0.2.0 did, and holds its own cells.
        let dir = tempfile::tempdir().unwrap();
        let wide = format!("k{}\nb\t1\n", "\tv".repeat(9));
        let p = write(dir.path(), "w.tsv", wide.as_bytes());
        let s = Store::open(&p, Options::default()).unwrap();
        let b = s.get("b").unwrap();
        assert_eq!((b.written(), b.len()), (1, 9));
        assert_eq!(b.to_vec(), [&["1"][..], &[""; 8]].concat());
        // A default fills a cell padded for it, and only as far as the defaults go.
        let p = write(
            dir.path(),
            "d.tsv",
            b"#_defaults_#\t\tP\nk\t1\t2\t3\t4\nb\tx\n",
        );
        let s = Store::open(&p, Options::default()).unwrap();
        let b = s.get("b").unwrap();
        assert_eq!(
            (b.written(), b.to_vec()),
            (2, vec!["x".to_string(), "P".to_string()])
        );
    }

    #[test]
    fn rows_pad_to_the_width_of_the_first_data_row() {
        let dir = tempfile::tempdir().unwrap();
        // The first data row sets the width even when a tombstone later removes it.
        let p = write(
            dir.path(),
            "s.tsvz",
            b"z\n#_defaults_#\na\t1\t2\t3\na\nb\tx\nc\tp\tq\tr\ts\n",
        );
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(s.get("b").unwrap().to_vec(), v(&["x", "", ""]));
        assert_eq!(s.get("b").unwrap().written(), 1);
        assert_eq!(s.get("c").unwrap().to_vec(), v(&["p", "q", "r", "s"]));
        assert_eq!(s.missing().unwrap().to_vec(), v(&["", "", ""]));
        // With defaults active at the first data row, their count is the width.
        let q = write(
            dir.path(),
            "q.tsvz",
            b"#_defaults_#\td1\nk\tv\tw\tz\n#_defaults_#\nm\tq\n",
        );
        let s = Store::open(&q, Options::default()).unwrap();
        assert_eq!(s.get("m").unwrap().to_vec(), v(&["q"]));
        assert_eq!(s.missing().unwrap().to_vec(), v(&[""]));
        // An empty defaults field still counts, and padding takes the defaults bound to the row.
        let e = write(
            dir.path(),
            "e.tsvz",
            b"#_defaults_#\t\t\nk\tv\n#_defaults_#\tn1\nm\tq\n",
        );
        let s = Store::open(&e, Options::default()).unwrap();
        assert_eq!(s.get("k").unwrap().to_vec(), v(&["v", ""]));
        assert_eq!(s.get("m").unwrap().to_vec(), v(&["q", ""]));
        assert_eq!(s.missing().unwrap().to_vec(), v(&["n1", ""]));
        // No data row: no width, so a missing key is its defaults alone.
        let n = write(dir.path(), "n.tsvz", b"#_defaults_#\td\n");
        let s = Store::open(&n, Options::default()).unwrap();
        assert_eq!(s.missing().unwrap().to_vec(), v(&["d"]));
    }

    #[test]
    fn multipart_markers_span_parts_and_lookup_key_strips() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "s.tsvz", b"#_defaults_#\td\nk\tfrom-0\n");
        write(dir.path(), "s.tsvz.10", b"k\tfrom-10\n");
        write(dir.path(), "s.tsvz.f", b"k\tfrom-f\nz\n");
        let s = Store::open(dir.path().join("s.tsvz"), Options::default()).unwrap();
        assert_eq!(rows(&s), vec![v(&["k", "from-10"])]);
        assert_eq!(
            s.parts()
                .iter()
                .map(|p| (p.index, p.active))
                .collect::<Vec<_>>(),
            vec![(0, false), (1, false), (2, true)]
        );
        assert_eq!(s.lookup_key("k  "), "k");
        assert_eq!(
            s.lookup_key("k \t"),
            "k \t",
            "a tab written <sep> is not stripped (§20.2.7)"
        );
    }

    /// Whether part 1 of the store `path` is a snapshot part (§19.10.1), as a scrub asks: read
    /// alone, it begins with the marker.
    fn part_1_is_snapshot_part(path: &Path) -> bool {
        let list = parts::list(path).unwrap();
        Store::open(&list[1].path, Options::default()).is_ok_and(|s| s.marked())
    }

    /// Whether the first lines of part 1 of the store `path` look like a snapshot part's.
    fn part_1_looks_marked(path: &Path) -> bool {
        let list = parts::list(path).unwrap();
        looks_marked(&list[1], name::format_of(path).unwrap())
    }

    #[test]
    fn a_read_begins_at_the_last_snapshot_part_and_verify_reads_every_part() {
        // §19.10.3, conformance case 19.10.3-a-reader-starts-at-the-last-snapshot-part. These
        // parts break §19.10.2a on purpose (part 2 restates neither a nor b), so that the skip
        // shows. Its header is the snapshot part's (§19.10.2b).
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "s.tsvz", b"#old\na\t1\n");
        write(dir.path(), "s.tsvz.1", b"#_snapshot_#\nb\t2\n");
        write(dir.path(), "s.tsvz.2", b"#h\n#_snapshot_#\nc\t3\n");
        write(dir.path(), "s.tsvz.3", b"d\t4\n");
        let p = dir.path().join("s.tsvz");
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(keys(&s), ["c", "d"]);
        assert_eq!((s.parts().len(), s.header()), (4, Some("#h")));
        // verify replays every part (§19.10.4), and so does a rewrite (a scrub's read).
        let all = |o: Options| keys(&Store::open(&p, o).unwrap());
        let verifying = Options {
            verify: true,
            ..Options::default()
        };
        assert_eq!(all(verifying), ["a", "b", "c", "d"]);
        let every = Options {
            every_part: true,
            ..Options::default()
        };
        assert_eq!(all(every), ["a", "b", "c", "d"]);
    }

    #[test]
    fn the_parts_before_a_snapshot_part_are_not_read() {
        // Part 1 cannot be read (a link to itself, or one that leads nowhere, which was taken for a part
        // that changed under the read): the read never opens it, nor do the looks after it read the
        // store again for it.
        for to in ["s.tsvz.1", "gone"] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), "s.tsvz", b"x\t0\n");
            std::os::unix::fs::symlink(to, dir.path().join("s.tsvz.1")).unwrap();
            write(dir.path(), "s.tsvz.2", b"#_snapshot_#\nb\t2\n");
            let mut s = Store::open(dir.path().join("s.tsvz"), Options::default()).unwrap();
            assert_eq!(keys(&s), ["b"]);
            assert!(!s.incomplete(), "{to}");
            for _ in 0..2 {
                assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged, "{to}");
            }
        }
    }

    #[test]
    fn a_last_part_rewritten_under_the_read_is_read_again() {
        // A scrub or a clear rewrites the file in place while a read is within it. The read went on in the
        // new bytes: an old value, a key that was deleted, and not one that was new, and nothing said so.
        // (Line 1 warns as it is read, a page before the rest: the other program comes in then.)
        let noise = noise("", 50_000); // over 1 MiB, what a read takes at a time
        let old = format!("k\told\ngone\t1\n{noise}k\tnew\ngone\nadded\t1\n");
        let short = String::from("k\tnew\nadded\t1\n");
        let long = format!("k\tnew\nadded\t1\n{noise}{noise}");
        let same = {
            let start = format!("{short}{noise}#");
            let pad = " ".repeat(old.len() - start.len() - 1);
            format!("{start}{pad}\n")
        };
        for codec in [None, Some(Codec::Gzip)] {
            let bytes = |text: &str| match codec {
                None => [&b"a\t\xff\n"[..], text.as_bytes()].concat(),
                Some(codec) => [&b"a\t\xff\n"[..], text.as_bytes()]
                    .map(|t| codec::encode_members(codec, t, 1 << 20).unwrap())
                    .concat(),
            };
            for (what, new) in [("short", &short), ("same", &same), ("long", &long)] {
                // (written to lately, or, by this clock, long ago)
                for (once, ahead) in [(true, 0), (true, 10), (false, 0), (false, 10)] {
                    let _clock = parts::RunAhead::by(ahead);
                    let dir = tempfile::tempdir().unwrap();
                    let name = codec.map_or("s.tsvz", |_| "s.tsvz.gz");
                    let p = write(dir.path(), name, &bytes(&old));
                    // (half a second ago: a coarse clock can give the rewrite the time of this write)
                    let then = std::time::SystemTime::now() - std::time::Duration::from_millis(500);
                    fs::File::open(&p).unwrap().set_modified(then).unwrap();
                    let (at, new) = (p.clone(), bytes(new));
                    let options = Options {
                        once,
                        warnings: Some(Arc::new(move |_| {
                            let mut part = fs::OpenOptions::new().write(true).open(&at).unwrap();
                            part.write_all(&new).unwrap();
                            part.set_len(new.len() as u64).unwrap();
                        })),
                        ..Options::default()
                    };
                    let s = Store::open(&p, options).unwrap();
                    let now = Store::open(&p, Options::default()).unwrap();
                    assert!(rows(&s) == rows(&now), "{what}, {codec:?}, once: {once}");
                    assert!(s.get("gone").is_none() && s.get("added").is_some());
                    assert!(!s.incomplete());
                }
            }
        }
    }

    #[test]
    fn an_append_under_the_read_is_no_rewrite() {
        // What was read stands: the store is not said to be torn, however often one comes.
        for name in ["s.tsvz", "s.tsvz.gz", "s.tsv"] {
            let more = |text: &str| match name.ends_with("gz") {
                true => codec::encode_member(Codec::Gzip, text.as_bytes()).unwrap(),
                false => text.into(),
            };
            let dir = tempfile::tempdir().unwrap();
            let p = write(dir.path(), name, &more(&noise("", 20_000)));
            // (written to lately, or, by this clock, long ago)
            for (once, ahead) in [(true, 0), (true, 10), (false, 0), (false, 10)] {
                let _clock = parts::RunAhead::by(ahead);
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let appending = {
                    let (p, stop, row) = (p.clone(), stop.clone(), more("z\t1\n"));
                    std::thread::spawn(move || {
                        // (A bounded number: a test build reads a `.gz` of one member a row more slowly than the rows
                        // come, and a read of a file that grows without end does not end.)
                        for _ in 0..1000 {
                            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                            append(&p, &row);
                            std::thread::sleep(std::time::Duration::from_micros(300));
                        }
                    })
                };
                let options = Options {
                    once,
                    ..Options::default()
                };
                for _ in 0..3 {
                    let s = Store::open(&p, options.clone()).unwrap();
                    assert!(!s.incomplete(), "{name}, once: {once}");
                    assert!(s.len() >= 20_000, "{name}, once: {once}: {}", s.len());
                }
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                appending.join().unwrap();
            }
        }
    }

    #[test]
    fn a_pop_from_a_store_that_was_rewritten_under_every_read_is_decided_under_the_lock() {
        // Workers that take rows from a file of one column rewrite it each time. A pop whose reads they
        // overtook must not say that it found nothing.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        (s.torn, s.overtaken) = (true, true);
        let mut w = Writer::open(&p).unwrap();
        let last = |s: &Store| crate::ops::popitem(s, false);
        assert!(matches!(last(&s), crate::ops::Plan::Exit(1)));
        let (plan, _) = crate::ops::settle(&mut s, &mut w, false, &last).unwrap();
        assert!(matches!(plan, crate::ops::Plan::Take { key, .. } if key == "a"));
        assert_eq!(fs::read(&p).unwrap(), b"a\t1\na\n");
    }

    #[test]
    fn a_part_that_a_rotation_takes_away_once_it_was_listed_has_the_store_read_again() {
        // Another program's scrub renames or removes a part between the listing and the read of it: a
        // library's read failed (`No such file or directory`), and the command's said that it was
        // incomplete on the way. (The read of part 0 warns, and that program comes in then.)
        for (gone, left) in [("s.tsvz.1", &["a", "c"][..]), ("s.tsvz.2", &["a", "b"])] {
            for skip_unreadable in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let p = write(dir.path(), "s.tsvz", b"a\t\xff\n");
                write(dir.path(), "s.tsvz.1", b"b\t2\n");
                write(dir.path(), "s.tsvz.2", b"c\t3\n");
                let gone = dir.path().join(gone);
                let said = Arc::new(std::sync::Mutex::new(Vec::new()));
                let log = said.clone();
                let options = Options {
                    skip_unreadable,
                    warnings: Some(Arc::new(move |w: &crate::Warning| {
                        log.lock().unwrap().push(w.message.clone());
                        let _ = fs::rename(&gone, gone.with_extension("x"));
                    })),
                    ..Options::default()
                };
                let s = Store::open(&p, options).unwrap();
                assert_eq!(keys(&s), left);
                assert!(!s.incomplete());
                let said = said.lock().unwrap();
                assert!(!said.iter().any(|m| m.contains("incomplete")), "{said:?}");
            }
        }
    }

    #[test]
    fn a_part_that_cannot_be_looked_at_is_read_again_only_once_that_changes() {
        // It is no change that it cannot, where it could not at the last look: a server read the whole
        // store again at every request that reads.
        for (to, at) in [("s.tsvz.2", 2), ("gone", 2), ("gone", 1), ("s.tsvz.1", 1)] {
            let dir = tempfile::tempdir().unwrap();
            let p = write(dir.path(), "s.tsvz", b"a\t1\n");
            write(dir.path(), "s.tsvz.1", b"b\t2\n");
            write(dir.path(), "s.tsvz.2", b"c\t3\n");
            let hole = dir.path().join(format!("s.tsvz.{at}"));
            fs::remove_file(&hole).unwrap();
            std::os::unix::fs::symlink(to, &hole).unwrap();
            let warned = warned_none();
            let mut s = Store::open(&p, skipping(&warned)).unwrap();
            assert!(s.incomplete(), "{to}");
            assert_eq!(keys(&s).len(), 2, "{to}");
            for _ in 0..2 {
                assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged, "{to} at {at}");
            }
            assert_eq!(warned.lock().unwrap().len(), 1, "{to} at {at}: one read");
            if to == "gone" {
                write(dir.path(), "gone", b"d\t4\n");
                assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
                assert!(!s.incomplete() && keys(&s).contains(&"d".to_string()));
            }
        }
    }

    #[test]
    fn damage_before_the_snapshot_part_is_not_met() {
        // §4.10 governs damaged data a reader meets; one that begins at the snapshot part
        // (§19.10.3) meets none before it, as TSVZ.py's read does: under stop it reads the store.
        for (codec, part0) in [
            (None, b"#_on_corruption_#\tstop\na\t1\n\0\0b\t2\n".to_vec()),
            (Some(Codec::Gzip), {
                let mut bad = crate::codec::encode_member(Codec::Gzip, b"b\t2\n").unwrap();
                let n = bad.len();
                bad[n - 8] ^= 1;
                let head = b"#_on_corruption_#\tstop\na\t1\n";
                [crate::codec::encode_member(Codec::Gzip, head).unwrap(), bad].concat()
            }),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let name = |n: &str| match codec {
                Some(c) => format!("{n}.{}", c.name()),
                None => n.to_string(),
            };
            write(dir.path(), &name("s.tsvz"), &part0);
            write(dir.path(), &name("s.tsvz.1"), &{
                let snap = b"#_snapshot_#\n#_on_corruption_#\tstop\na\t1\n";
                match codec {
                    Some(c) => crate::codec::encode_member(c, snap).unwrap(),
                    None => snap.to_vec(),
                }
            });
            let p = dir.path().join(name("s.tsvz"));
            let s = Store::open(&p, Options::default()).unwrap();
            assert_eq!(keys(&s), ["a"], "{codec:?}");
            assert!(!s.incomplete() && !s.damaged(), "{codec:?}");
            let verifying = Options {
                verify: true,
                ..Options::default()
            };
            assert!(Store::open(&p, verifying).unwrap().stopped().is_some());
        }
    }

    #[test]
    fn a_part_that_only_looks_marked_is_read_after_the_parts_before_it() {
        // The marker is in a member that fails its check at its end, past the look's first page:
        // the look, from output before the check, takes it for a snapshot part; the read of it
        // says no, and the store is read from the last part before it that is one, or from part
        // 0.
        let gz = |t: &[u8]| crate::codec::encode_member(Codec::Gzip, t).unwrap();
        let mut bad = gz(noise("#_snapshot_#\nc\t3\n", 2000).as_bytes());
        let n = bad.len();
        bad[n - 8] ^= 1;
        for (earlier, from) in [(&b"b\t2\n"[..], 0), (b"#_snapshot_#\nb\t2\n", 1)] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), "s.tsvz.gz", &gz(b"a\t1\n"));
            write(dir.path(), "s.tsvz.1.gz", &gz(earlier));
            write(dir.path(), "s.tsvz.2.gz", &bad);
            write(dir.path(), "s.tsvz.3.gz", &gz(b"d\t4\n"));
            let p = dir.path().join("s.tsvz.gz");
            let list = parts::list(&p).unwrap();
            assert!(looks_marked(&list[2], name::format_of(&p).unwrap()));
            let (said, options) = hearing();
            let s = Store::open(&p, options).unwrap();
            let every = Options {
                every_part: true,
                ..Options::default()
            };
            let all = keys(&Store::open(&p, every).unwrap());
            assert_eq!(keys(&s), all[from..], "{earlier:?}");
            assert!(s.damaged(), "{earlier:?}: the damaged part was read");
            // The attempt that began at the part said nothing: the read says its damage once.
            let said = said.lock().unwrap();
            let used = said.iter().filter(|m| m.contains("not verified")).count();
            assert_eq!(used, 1, "{earlier:?}: {said:?}");
        }
    }

    /// Options whose warnings are collected, as text.
    fn hearing() -> (Arc<Mutex<Vec<String>>>, Options) {
        let said = Arc::new(Mutex::new(Vec::new()));
        let sink = said.clone();
        let options = Options {
            warnings: Some(Arc::new(move |w: &Warning| {
                sink.lock().unwrap().push(w.message.clone())
            })),
            ..Options::default()
        };
        (said, options)
    }

    #[test]
    fn a_read_that_falls_back_from_a_part_that_only_looks_marked_says_what_the_policy_says() {
        // Under stop in part 0 the damaged member stops the read: the attempt from the part before
        // it, with the policy it began with (recover), used the member's bytes and said so, which
        // never happened; the read that says the stop is the one said.
        let gz = |t: &[u8]| crate::codec::encode_member(Codec::Gzip, t).unwrap();
        let mut bad = gz(noise("#_snapshot_#\nc\t3\n", 2000).as_bytes());
        let n = bad.len();
        bad[n - 8] ^= 1;
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "s.tsvz.gz",
            &gz(b"#_on_corruption_#\tstop\na\t1\n"),
        );
        write(dir.path(), "s.tsvz.1.gz", &gz(b"b\t2\n"));
        write(dir.path(), "s.tsvz.2.gz", &bad);
        let p = dir.path().join("s.tsvz.gz");
        let (said, options) = hearing();
        let s = Store::open(&p, options).unwrap();
        assert_eq!(keys(&s), ["a", "b"]);
        assert!(s.stopped().is_some());
        let said = said.lock().unwrap();
        assert!(!said.iter().any(|m| m.contains("not verified")), "{said:?}");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("reading stopped there"), "{said:?}");
    }

    #[test]
    fn a_read_from_a_confirmed_snapshot_part_says_its_warnings_before_it_reads_on() {
        // The snapshot part is confirmed by its first lines; the damage it meets after them is
        // said at once, not kept until every later part is read (memory, and the order of what is
        // said and done). The sink appends to the last part when it first hears: said before the
        // last part is read, the read sees the row.
        let gz = |t: &[u8]| crate::codec::encode_member(Codec::Gzip, t).unwrap();
        let mut part1 = gz(b"#_snapshot_#\nb\t2\n");
        let mut bad = gz(b"x\t9\n");
        let n = bad.len();
        bad[n - 8] ^= 1; // the member's checksum
        part1.extend(bad);
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "s.tsvz.gz", &gz(b"a\t1\n"));
        write(dir.path(), "s.tsvz.1.gz", &part1);
        let last = write(dir.path(), "s.tsvz.2.gz", &gz(b"c\t3\n"));
        let heard = Arc::new(Mutex::new(0));
        let (count, to) = (heard.clone(), last.clone());
        let options = Options {
            warnings: Some(Arc::new(move |_: &Warning| {
                let mut count = count.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    append(&to, &gz(b"d\t4\n"));
                }
            })),
            ..Options::default()
        };
        let s = Store::open(dir.path().join("s.tsvz.gz"), options).unwrap();
        assert_eq!(*heard.lock().unwrap(), 1);
        assert!(keys(&s).contains(&"d".to_string()), "{:?}", keys(&s));
        assert!(
            !keys(&s).contains(&"a".to_string()),
            "begun at the snapshot part"
        );
    }

    #[test]
    fn a_read_from_a_snapshot_part_follows_appends_and_reads_again_when_a_part_before_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        write(dir.path(), "s.tsvz.1", b"#h\n#_snapshot_#\nb\t2\n");
        let last = write(dir.path(), "s.tsvz.2", b"c\t3\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(keys(&s), ["b", "c"]);
        append(&last, b"d\t4\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
        assert_eq!(
            (keys(&s), s.header()),
            (vec!["b".to_string(), "c".into(), "d".into()], Some("#h"))
        );
        // A part before the snapshot part changed (against §17.7): a change to the store.
        append(&p, b"z\t9\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), ["b", "c", "d"]);
        // The snapshot part loses its marker: every part is read again.
        fs::write(dir.path().join("s.tsvz.1"), "#h\nb\t2\n").unwrap();
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), ["a", "z", "b", "c", "d"]);
    }

    #[test]
    fn what_is_not_a_snapshot_part() {
        // The verdict a scrub reads a part by (§19.10.1): its first committed line, or its second
        // after a comment, is `#_snapshot_#` with no value. The look and the read agree on it.
        let dir = tempfile::tempdir().unwrap();
        for (name, part1, yes) in [
            ("later", &b"b\t2\n#_snapshot_#\n"[..], false),
            (
                "after-a-marker",
                b"#_version_#\t1\n#_snapshot_#\nb\t2\n",
                false,
            ),
            ("with-a-value", b"#_snapshot_#\tx\nb\t2\n", false),
            ("third-line", b"#c\n#d\n#_snapshot_#\nb\t2\n", false),
            ("uncommitted", b"#_snapshot_#", false),
            ("zero-fill", b"\0\0#_snapshot_#\nb\t2\n", false),
            // Zeros in a comment before the marker are damage, which no snapshot part has.
            ("zero-in-comment", b"#h\0\0\n#_snapshot_#\nb\t2\n", false),
            ("zero-in-marker", b"#_snapshot_#\0\nb\t2\n", false),
            ("first", b"#_snapshot_#\nb\t2\n", true),
            ("after-a-comment", b"#h\n#_snapshot_#\nb\t2\n", true),
            // The key in any case, an empty value as none, after a byte order mark, with CRLF.
            ("case", b"\xef\xbb\xbf#_SNAPSHOT_#\t\r\nb\t2\n", true),
        ] {
            write(dir.path(), &format!("{name}.tsvz"), b"a\t1\n");
            write(dir.path(), &format!("{name}.tsvz.1"), part1);
            let p = dir.path().join(format!("{name}.tsvz"));
            assert_eq!(part_1_is_snapshot_part(&p), yes, "{name}");
            assert_eq!(part_1_looks_marked(&p), yes, "{name}");
            let every = Options {
                every_part: true,
                ..Options::default()
            };
            let all = keys(&Store::open(&p, every).unwrap());
            let read = keys(&Store::open(&p, Options::default()).unwrap());
            assert_eq!(
                read,
                if yes { vec!["b".to_string()] } else { all },
                "{name}"
            );
        }
    }

    #[test]
    fn a_part_that_only_looks_marked_for_the_zeros_in_its_comment_does_not_hide_a_stop() {
        // Part 0 stops the read at the damage that follows (§4.10); part 1 is no snapshot part
        // for it, so the read begins at part 0 as the read of every part does, and stops there.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "s.tsvz", b"#_on_corruption_#\tstop\na\t1\n");
        write(
            dir.path(),
            "s.tsvz.1",
            b"#h\0\0\n#_snapshot_#\na\t1\nb\t2\n",
        );
        let p = dir.path().join("s.tsvz");
        let s = Store::open(&p, Options::default()).unwrap();
        let every = Options {
            every_part: true,
            ..Options::default()
        };
        let all = Store::open(&p, every).unwrap();
        assert_eq!(keys(&s), ["a"]);
        assert_eq!(keys(&s), keys(&all));
        assert!(s.incomplete() && all.incomplete());
    }

    #[test]
    fn a_gzip_snapshot_part_that_begins_with_zero_padding_is_found() {
        // `read_items` skips zeros before a gzip member, the first one too: the look does.
        let gz = |t: &[u8]| crate::codec::encode_member(Codec::Gzip, t).unwrap();
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "s.tsvz.gz",
            &gz(b"#_on_corruption_#\tstop\na\t1\n"),
        );
        let mut part = vec![0u8; 5];
        part.extend(gz(b"#h\n#_snapshot_#\nb\t2\n"));
        write(dir.path(), "s.tsvz.1.gz", &part);
        let p = dir.path().join("s.tsvz.gz");
        let list = parts::list(&p).unwrap();
        assert!(looks_marked(&list[1], name::format_of(&p).unwrap()));
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(keys(&s), ["b"]);
        assert!(!s.incomplete());
    }

    #[test]
    fn a_compressed_snapshot_part_counts_only_when_its_start_reads_whole() {
        use crate::codec::encode_member;
        use crate::name::Codec::Gzip;
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "s.tsvz", b"a\t1\n");
        let part = encode_member(Gzip, b"#_snapshot_#\nb\t2\n").unwrap();
        write(dir.path(), "s.tsvz.1.gz", &part);
        assert!(part_1_is_snapshot_part(&dir.path().join("s.tsvz")));
        // A corrupt member: its output is read (recover), but it is damage before the marker.
        let mut bad = part.clone();
        let n = bad.len();
        bad[n - 8] ^= 1;
        write(dir.path(), "d.tsvz", b"a\t1\n");
        write(dir.path(), "d.tsvz.1.gz", &bad);
        assert!(!part_1_is_snapshot_part(&dir.path().join("d.tsvz")));
        // Its one large member fails its check at the end: the marker is in a corrupt member, so
        // it is no snapshot part, though its start alone showed the marker.
        let part = encode_member(Gzip, noise("#_snapshot_#\n", 20000).as_bytes()).unwrap();
        assert!(part.len() > SNAPSHOT_HINT);
        let mut bad = part.clone();
        let n = bad.len();
        bad[n - 8] ^= 1;
        write(dir.path(), "big.tsvz", b"a\t1\n");
        write(dir.path(), "big.tsvz.1.gz", &part);
        assert!(part_1_is_snapshot_part(&dir.path().join("big.tsvz")));
        write(dir.path(), "big.tsvz.1.gz", &bad);
        assert!(part_1_looks_marked(&dir.path().join("big.tsvz")));
        assert!(!part_1_is_snapshot_part(&dir.path().join("big.tsvz")));
    }

    #[test]
    fn a_member_with_a_codec_magic_in_its_first_bytes_is_one_member() {
        // §16.6 rule 2 ends a damaged member's bytes at the next magic, but a magic inside a
        // member that passes its check is its own bytes: in a stored block the data, in
        // compressed data any three bytes. A look that split a member there once said no (3 of
        // 3,000 random 65 KB gzip parts).
        let mut content = b"#_snapshot_#\nm\t\x1f\x8b\x08\n".to_vec();
        content.extend(noise("", 600).bytes());
        let mut member = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        member.write_all(&content).unwrap(); // stored blocks keep the row's bytes as they are
        let part = member.finish().unwrap();
        let at = memchr::memmem::find(&part[1..], Codec::Gzip.magic()).unwrap() + 1;
        assert!(at + 3 < SNAPSHOT_HINT && part.len() > 3 * SNAPSHOT_HINT);
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "s.tsvz", b"a\t1\n");
        write(dir.path(), "s.tsvz.1.gz", &part);
        let p = dir.path().join("s.tsvz");
        assert!(part_1_looks_marked(&p) && part_1_is_snapshot_part(&p));
        assert_eq!(Store::open(&p, Options::default()).unwrap().len(), 601);
    }

    /// Rows of pseudo-random hex, which compress little: `n` of them after `head`.
    fn noise(head: &str, n: usize) -> String {
        let mut out = String::from(head);
        let mut x: u64 = 1;
        for i in 0..n {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            out.push_str(&format!("k{i}\t{x:016x}\n"));
        }
        out
    }

    /// A reader that counts the bytes it hands out.
    struct Counting<'a> {
        rest: &'a [u8],
        read: usize,
    }

    impl Read for Counting<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.rest.len());
            buf[..n].copy_from_slice(&self.rest[..n]);
            self.rest = &self.rest[n..];
            self.read += n;
            Ok(n)
        }
    }

    #[test]
    fn a_look_reads_no_more_of_a_part_than_its_first_lines_take() {
        use crate::codec::encode_member;
        for codec in [Codec::Gzip, Codec::Bzip2, Codec::Xz, Codec::Zstd] {
            if !codec.supported() {
                continue;
            }
            let says = |content: &str| {
                let member = encode_member(codec, content.as_bytes()).unwrap();
                let mut reader = Counting {
                    rest: &member,
                    read: 0,
                };
                let mut lines = SnapshotLines::new(b'\t');
                let mut on_line = |l: &Line<'_>| lines.line(l);
                first_lines(Some(codec), &mut reader, SNAPSHOT_HINT, &mut on_line).unwrap();
                (lines.verdict, reader.read, member.len())
            };
            // A first line that is not a comment, or a second that is not the marker, and the
            // marker: what the decoder has given by then settles it (bzip2 gives nothing before
            // a whole block).
            for (head, verdict) in [
                ("", false),
                ("#h\n", false),
                ("#_snapshot_#\n", true),
                ("#h\n#_snapshot_#\n", true),
            ] {
                let (got, read, whole) = says(&noise(head, 100_000));
                assert_eq!(got, Some(verdict), "{codec:?} {head:?}");
                assert!(
                    read * 2 < whole,
                    "{codec:?} {head:?}: {read} of {whole} bytes"
                );
            }
        }
    }

    #[test]
    fn a_loose_files_width_behind_a_damaged_member_is_what_a_whole_read_finds() {
        // An append that was killed leaves its member cut short, and others follow. The look at the first
        // lines gave the cut member's decoder the next one's bytes, and took what came out, or the cut
        // row, for the file's first keyed line: a short row was then padded to another count than the
        // file's, and a strict reader left it out.
        let line = |start: &str, l: &str| format!("{start}{l}\tb\tc\n");
        let lines =
            |start: &str, n| -> String { noise("", n).lines().map(|l| line(start, l)).collect() };
        let dir = tempfile::tempdir().unwrap();
        for codec in [Codec::Gzip, Codec::Bzip2, Codec::Xz, Codec::Zstd] {
            if !codec.supported() {
                continue;
            }
            let gz = |t: &str| codec::encode_member(codec, t.as_bytes()).unwrap();
            let p = dir.path().join(format!("s.tsv.{}", codec.name()));
            let rows = gz(&lines("", 200));
            for first in [
                lines("#", 600),
                line("", &noise("", 200).replace('\n', " ")),
            ] {
                let first = gz(&first);
                // (a deflate stream's garbage was a keyed line at some 5 of the 63 places of the cut)
                let points = if codec == Codec::Gzip { 64 } else { 9 };
                for i in 1..points {
                    let at = first.len() * i / points;
                    let mut bad = first.clone();
                    bad[at] ^= 0xff;
                    for (what, start) in [("cut", &first[..at]), ("corrupt", &bad[..])] {
                        fs::write(&p, [start, &rows].concat()).unwrap();
                        let whole = Store::open(&p, Options::default()).unwrap();
                        let file = File::open(&p).unwrap();
                        let size = file.metadata().unwrap().len();
                        let got = first_count(&file, size, Some(codec), b'\t', false).unwrap();
                        assert_eq!(got, Some(whole.width() + 1), "{codec:?}, {what} at {at}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_compressed_snapshot_part_is_found_however_far_its_first_lines_lie() {
        // bzip2 gives nothing before a whole block (up to 900 kB of text), and a long header
        // comment compresses past any fixed first read: the look reads on until its first lines
        // come out, and the read confirms them, so that a read begins there whatever the codec.
        use crate::name::Codec;
        let long_header = format!("#{}\n", noise("", 15000).replace(['\t', '\n'], " "));
        for (what, content) in [
            ("rows", noise("#h\n#_snapshot_#\n", 20000)),
            (
                "long header",
                noise(&format!("{long_header}#_snapshot_#\n"), 10),
            ),
        ] {
            for codec in [Codec::Gzip, Codec::Bzip2, Codec::Xz, Codec::Zstd] {
                if !codec.supported() {
                    continue;
                }
                let dir = tempfile::tempdir().unwrap();
                write(dir.path(), "s.tsvz", b"#h\na\t1\n");
                let part =
                    crate::codec::encode_members(codec, content.as_bytes(), 1 << 20).unwrap();
                assert!(part.len() > SNAPSHOT_HINT, "{what} {codec:?}");
                write(dir.path(), &format!("s.tsvz.1.{}", codec.name()), &part);
                let path = dir.path().join("s.tsvz");
                assert!(part_1_looks_marked(&path), "{what} {codec:?}");
                assert!(part_1_is_snapshot_part(&path), "{what} {codec:?}");
                let s = Store::open(&path, Options::default()).unwrap();
                assert!(s.get("a").is_none(), "{what} {codec:?}: begun at part 1");
            }
        }
    }

    #[test]
    fn a_loose_files_unterminated_last_line_is_read_and_a_follow_reads_it_again_once_ended() {
        // TSVZ.py reads it as a line; a follow that appends to it reads the file again, so the
        // line is read whole (`b<TAB>23`), and a byte-order mark stays part of line 1's key.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsv", b"\xef\xbb\xbfa\t1");
        let mut s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(keys(&s), ["\u{feff}a"]);
        append(&p, b"\nb\t2");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(s.get("b").unwrap().to_vec(), ["2"]);
        append(&p, b"3\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(s.get("b").unwrap().to_vec(), ["23"]);
        append(&p, b"c\t4\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
        assert_eq!(keys(&s), ["\u{feff}a", "b", "c"]);
        // A file of only a byte-order mark holds one line, the mark, a key alone.
        let m = write(dir.path(), "m.tsv", b"\xef\xbb\xbf");
        assert_eq!(
            keys(&Store::open(&m, Options::default()).unwrap()),
            ["\u{feff}"]
        );
    }

    #[test]
    fn an_append_to_a_file_of_only_a_byte_order_mark_is_read_again_not_followed() {
        // The appended line is line 1, joined with the mark: a loose file's key `\u{feff}k` (not a
        // row `\u{feff}` and a key `k` of one column), a strict store's header comment.
        let dir = tempfile::tempdir().unwrap();
        let m = write(dir.path(), "m.tsv", b"\xef\xbb\xbf");
        let mut s = Store::open(&m, Options::default()).unwrap();
        append(&m, b"k\t1\nj\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        let fresh = Store::open(&m, Options::default()).unwrap();
        assert_eq!(keys(&s), keys(&fresh));
        assert_eq!(keys(&s), ["\u{feff}k"]);
        let z = write(dir.path(), "m.tsvz", b"\xef\xbb\xbf");
        let mut s = Store::open(&z, Options::default()).unwrap();
        append(&z, b"#name\tage\nk\t1\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), ["k"]);
        assert_eq!(s.header(), Some("#name\tage"));
        append(&z, b"j\t2\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
        assert_eq!(keys(&s), ["k", "j"]);
    }

    #[test]
    fn a_loose_files_header_is_line_1_without_the_nuls_at_its_start() {
        // As a reader reads the line (`_processLine`), and as 0.2.0 gave the header.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "h.tsv", b"\0\0#name\tage\na\t1\n");
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(
            (s.header(), keys(&s)),
            (Some("#name\tage"), vec!["a".to_string()])
        );
    }

    #[test]
    fn a_loose_files_last_member_cut_short_leaves_its_unfinished_line_unread() {
        // A line a cut member ends in is no line (TSVZ.py reads the whole lines of such a member):
        // the unterminated last line of a plain loose file is read, this one is not.
        let dir = tempfile::tempdir().unwrap();
        let gz = |data: &[u8]| crate::codec::encode_member(crate::name::Codec::Gzip, data).unwrap();
        let mut part = gz(b"a\t1\n");
        let mut cut = gz(b"b\t2\ncc\t3");
        cut.truncate(cut.len() - 8); // the check bytes
        part.extend(&cut);
        let p = write(dir.path(), "s.tsv.gz", &part);
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(keys(&s), ["a", "b"]);
        assert!(s.damaged());
    }

    #[test]
    fn compressed_parts_and_the_corruption_policy() {
        let dir = tempfile::tempdir().unwrap();
        let mut bad =
            crate::codec::encode_member(crate::name::Codec::Gzip, b"b\t2\nc\t3\n").unwrap();
        let n = bad.len();
        bad[n - 8] ^= 1; // CRC mismatch: a corrupt member whose output is still decoded
        for (policy, want) in [
            ("recover", vec!["a", "b", "c", "d"]),
            ("skip", vec!["a", "d"]),
            ("stop", vec!["a"]),
        ] {
            let mut part = crate::codec::encode_member(
                crate::name::Codec::Gzip,
                format!("#_on_corruption_#\t{policy}\na\t1\n").as_bytes(),
            )
            .unwrap();
            part.extend(&bad);
            part.extend(crate::codec::encode_member(crate::name::Codec::Gzip, b"d\t4\n").unwrap());
            let p = write(dir.path(), &format!("{policy}.tsvz.gz"), &part);
            let s = Store::open(&p, Options::default()).unwrap();
            assert_eq!(
                s.iter().map(|(k, _)| k).collect::<Vec<_>>(),
                want,
                "{policy}"
            );
            assert_eq!(s.stopped().is_some(), policy == "stop");
            assert!(s.damaged());
        }
    }

    #[test]
    fn scopes() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\tx\ty\nb\tz\nc\tw\n");
        let keys = Store::open(
            &p,
            Options {
                scope: Scope::KeysOnly,
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(
            keys.iter()
                .map(|(k, r)| (k, r.written()))
                .collect::<Vec<_>>(),
            vec![("a", 0), ("b", 0), ("c", 0)]
        );
        let some = Store::open(
            &p,
            Options {
                scope: Scope::Keys(vec!["b  ".into(), "zz".into()]),
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(some.len(), 1);
        assert_eq!(
            some.get(&some.lookup_key("b  ")).unwrap().to_vec(),
            v(&["z", ""])
        );
    }

    #[test]
    fn verify_reports_mismatches_with_their_part() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "s.tsvz", b"#_checksum_crc32_#\na\tx\n");
        write(
            dir.path(),
            "s.tsvz.1",
            b"b\ty\n#_checksum_crc32_#\t00000000\n",
        );
        let s = Store::open(
            dir.path().join("s.tsvz"),
            Options {
                verify: true,
                ..Options::default()
            },
        )
        .unwrap();
        let m = &s.mismatches()[0];
        assert_eq!(
            (m.part.clone(), m.line, m.computed.as_str()),
            (dir.path().join("s.tsvz.1"), 2, "c1ec8234")
        );
    }

    #[test]
    fn header_comment() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"#key\tval\na\tx\n");
        assert_eq!(
            Store::open(&p, Options::default()).unwrap().header(),
            Some("#key\tval")
        );
    }

    /// A loose header loses the NULs a reader drops: at its start, and at the end of an
    /// unterminated line 1 (a torn write), not those of a terminated one.
    #[test]
    fn a_loose_header_loses_the_nuls_a_reader_drops() {
        let dir = tempfile::tempdir().unwrap();
        for (name, data, header) in [
            ("cut.tsv", &b"\0#h\0\0"[..], "#h"),
            ("ended.tsv", b"\0#h\0\n", "#h\0"),
        ] {
            let p = write(dir.path(), name, data);
            let s = Store::open(&p, Options::default()).unwrap();
            assert_eq!(s.header(), Some(header), "{name}");
        }
    }

    #[test]
    fn degenerate_parts_are_empty_stores() {
        let dir = tempfile::tempdir().unwrap();
        for (name, data) in [
            ("gz.tsvz.gz", &b""[..]),
            ("bom.tsvz", b"\xef\xbb\xbf"),
            ("crlf.tsvz", b"\r\n"),
            ("zeros.tsvz", b"\0\0\0\0"),
            ("zeroline.tsvz", b"\0\0\n"),
            ("tail.tsvz", b"no newline"),
            ("empty.tsvz", b""),
        ] {
            let p = write(dir.path(), name, data);
            let s = Store::open(&p, Options::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(s.len(), 0, "{name}");
            assert!(s.stopped().is_none(), "{name}");
        }
    }

    #[test]
    fn missing_and_bad_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            Store::open(dir.path().join("none.tsvz"), Options::default()),
            Err(Error::Missing(_))
        ));
        assert!(matches!(
            Store::open(dir.path().join("x.txt"), Options::default()),
            Err(Error::BadPath(_))
        ));
    }

    #[test]
    fn loose_delimiter_override() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsv", b"a;x\n");
        let s = Store::open(
            &p,
            Options {
                delimiter: Some(b';'),
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(rows(&s), vec![v(&["a", "x"])]);
        let strict = write(dir.path(), "s.tsvz", b"a;x\tb\n");
        let s = Store::open(
            &strict,
            Options {
                delimiter: Some(b';'),
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(rows(&s), vec![v(&["a;x", "b"])]);
    }

    fn append(p: &Path, data: &[u8]) {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(p)
            .unwrap()
            .write_all(data)
            .unwrap();
    }

    fn keys(s: &Store) -> Vec<String> {
        s.iter().map(|(k, _)| k.to_string()).collect()
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_refresh_up_to_an_end_holds_no_row_that_comes_as_it_reads() {
        // The read went on to the end of a list that grew meanwhile, though its look said the size from before: a `popitem` gave the beginning of a job
        // that a program was just writing, with whole jobs in front of it.
        use crate::codec::encode_member;
        for codec in [None, Some(Codec::Gzip)] {
            let held = |text: &str| match codec {
                None => text.as_bytes().to_vec(),
                Some(codec) => encode_member(codec, text.as_bytes()).unwrap(),
            };
            let dir = tempfile::tempdir().unwrap();
            let name = codec.map_or("jobs.tsv", |_| "jobs.tsv.gz");
            let p = write(dir.path(), name, &held("job1\njob2\n"));
            let mut s = Store::open(&p, Options::default()).unwrap();
            s.let_go();
            parts::after_a_tick(&p); // (else a clock of 1 ms, as CentOS 7 has, can give both the same time, and nothing is read)
            write(dir.path(), name, &held("job1\njob3\n")); // (as by another worker: all is read anew)
            let end = fs::metadata(&p).unwrap().len();
            let (file, late) = (p.clone(), held("job4\njo"));
            STAMPED.set(Some(Box::new(move || {
                let mut file = File::options().append(true).open(&file).unwrap();
                file.write_all(&late).unwrap();
            })));
            s.refresh_upto(end).unwrap();
            assert!(fs::metadata(&p).unwrap().len() > end);
            assert_eq!(rows(&s), [v(&["job1"]), v(&["job3"])], "{name}");
        }
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_refresh_up_to_an_end_in_front_of_what_was_read_reads_the_list_no_more_than_once() {
        // It read all of it first, and then again as far as it was to go: a `popitem` from a long list whose last line has no end took half as long again.
        // Not at all where that line gave a row of its own, and the file is as it was; else once.
        fn counts(reads: std::rc::Rc<std::cell::Cell<usize>>) {
            STAMPED.set(Some(Box::new(move || {
                reads.set(reads.get() + 1);
                counts(reads);
            })));
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv");
        for (begun, now, end, times, left) in [
            ("job1\njo", "job1\njo", 5, 0, &["job1"][..]),
            ("job1\njo", "job1\njo", 7, 0, &["job1", "jo"]),
            ("job1\njo", "job1\njob2\njo", 5, 0, &["job1"]), // (its program went on)
            ("job1\njo", "job1\njob2\njo", 10, 1, &["job1", "job2"]),
            ("job1\njob1", "job1\njob1", 5, 1, &["job1"]), // (that line's row is there without it)
            ("job1\njo", "job3\njo", 5, 1, &["job3"]),     // (another program wrote it anew)
            ("jo", "jo", 0, 0, &[]),
        ] {
            fs::write(&p, begun).unwrap();
            let mut s = Store::open(&p, Options::default()).unwrap();
            let reads = std::rc::Rc::new(std::cell::Cell::new(0));
            s.let_go();
            fs::write(&p, now).unwrap();
            counts(reads.clone());
            s.refresh_upto(end).unwrap();
            STAMPED.set(None);
            let left: Vec<Vec<String>> = left.iter().map(|key| v(&[key])).collect();
            assert_eq!((reads.get(), rows(&s)), (times, left), "{begun:?} {now:?}");
            // What it is asked for next is as the file has it.
            s.refresh_upto(now.len() as u64).unwrap();
            let all = Store::open(&p, Options::default()).unwrap();
            assert_eq!(rows(&s), rows(&all), "{begun:?} {now:?}");
        }
    }

    #[test]
    fn refresh_follows_appends_and_notices_nothing_new() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
        append(&p, b"b\t2\nc\t");
        assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
        assert_eq!(keys(&s), vec!["a", "b"]);
        append(&p, b"3\na\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
        assert_eq!(keys(&s), vec!["b", "c"]);
        assert_eq!(s.get("c").unwrap().to_vec(), vec!["3".to_string()]);
    }

    /// `p` with the bytes at `at` changed to `bytes`, in place.
    fn change(p: &Path, at: u64, bytes: &[u8]) {
        let f = fs::OpenOptions::new().write(true).open(p).unwrap();
        f.write_all_at(bytes, at).unwrap();
    }

    #[test]
    fn a_row_changed_in_place_before_an_append_is_read_again() {
        // The last 4,096 bytes read are as they were, all that 0.2.6 compared: it kept the old row
        // for good.
        let dir = tempfile::tempdir().unwrap();
        for name in ["s.tsvz", "s.tsv"] {
            let rows: String = (0..2000).map(|i| format!("k{i:04}\told\n")).collect();
            let p = write(dir.path(), name, rows.as_bytes());
            let mut s = Store::open(&p, Options::default()).unwrap();
            append(&p, b"other\t1\n");
            assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
            change(&p, 6, b"new");
            append(&p, b"other\t2\n");
            assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded, "{name}");
            assert_eq!(s.get("k0000").unwrap().to_vec(), ["new"], "{name}");
        }
    }

    #[test]
    fn what_is_known_of_a_part_is_both_crcs_of_it() {
        let known = |pieces: &[&[u8]]| {
            let mut known = Known::default();
            pieces.iter().for_each(|piece| known.update(piece));
            known.value()
        };
        assert_eq!(known(&[b"123456789"]), (0xcbf4_3926, 0xe306_9283));
        let long = b"k\tvalue\n".repeat(5000); // (more than `update` takes at a time)
        let parts = [&long[..7], &long[7..20_000], &long[20_000..]];
        assert_eq!(known(&parts), known(&[&long]));
        // Two values of one CRC-32: the other CRC tells them apart.
        let (old, new) = (&b"plumless"[..], &b"buckeroo"[..]);
        assert_eq!(crc32fast::hash(old), crc32fast::hash(new));
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", &[b"a\t", old, b"\n"].concat());
        let mut s = Store::open(&p, Options::default()).unwrap();
        change(&p, 2, new);
        append(&p, b"b\t1\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(s.get("a").unwrap().to_vec(), ["buckeroo"]);
    }

    #[test]
    fn a_rewrite_that_leaves_the_file_s_stamp_is_seen() {
        // Before Linux 6.13 the writes of up to 10 ms share one time: a stamp taken that soon after
        // a write does not say that no other followed it, nor does an own append that found it so.
        // `looks`: at the file as it was opened, at an append followed (in two pieces), and again at
        // that one.
        PIECES.with(|p| p.set(4));
        for (looks, own) in (0..3).flat_map(|n| [(n, false), (n, true)]) {
            let dir = tempfile::tempdir().unwrap();
            let p = write(dir.path(), "s.tsvz", b"a\t1\nb\t1\n");
            let mut clock = parts::Stopped::after(&p, 1_000_000);
            let mut s = Store::open(&p, Options::default()).unwrap();
            for look in 0..looks {
                if look == 0 {
                    append(&p, b"c\t1\nd\t1\n");
                    drop(clock);
                    clock = parts::Stopped::after(&p, 1_000_000);
                }
                s.follow.own = s.last_look(); // as a handler notes each look
                let did = [Refreshed::Followed, Refreshed::Unchanged][look];
                assert_eq!(s.refresh().unwrap(), did);
            }
            change(&p, 2, b"2");
            let stamp = Stamp::of(&fs::metadata(&p).unwrap());
            *s.follow.stamps.last_mut().unwrap() = Some(stamp); // the time the last look found
            s.follow.own = Some(stamp);
            if own {
                let mut w = Writer::open(&p).unwrap();
                let a = w.append_at(b"own\t1\n", 1 << 20).unwrap();
                assert_eq!(a.before, stamp);
                s.follow.own = Some(a.after);
            }
            assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded, "{looks} {own}");
            assert_eq!(s.get("a").unwrap().to_vec(), ["2"]);
            // Once a look came later than that, the stamp is enough.
            drop(clock);
            let _later = parts::Stopped::after(&p, 1_100_000_000); // (whole seconds, too)
            assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
            let compared = COMPARED.with(|n| n.get());
            assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
            assert_eq!(COMPARED.with(|n| n.get()), compared);
        }
        PIECES.with(|p| p.set(PIECE));
    }

    #[test]
    fn a_rewrite_whose_time_was_set_back_is_seen() {
        // `cp -p` and `rsync -t` leave the file its size and its modification time: only the change
        // time tells, also an own append that comes after it.
        for own in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let p = write(dir.path(), "s.tsvz", b"a\t1\nb\t1\n");
            let _late = parts::RunAhead::by(5); // no look comes right after a write
            let mut s = Store::open(&p, Options::default()).unwrap();
            let look = s.last_look().unwrap();
            // (a file system that keeps whole seconds)
            std::thread::sleep(std::time::Duration::from_millis(1100));
            let written = fs::metadata(&p).unwrap().modified().unwrap();
            change(&p, 2, b"2");
            fs::File::open(&p).unwrap().set_modified(written).unwrap();
            if own {
                let mut w = Writer::open(&p).unwrap();
                let a = w.append_at(b"own\t1\n", 1 << 20).unwrap();
                s.follow.own = (a.before == look).then_some(a.after); // as a handler notes it
            }
            assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded, "{own}");
            assert_eq!(s.get("a").unwrap().to_vec(), ["2"]);
        }
    }

    #[test]
    fn a_rewrite_between_the_look_and_the_read_of_the_rest_is_not_taken_for_an_own_append() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\nb\t1\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        append(&p, b"own\t1\n");
        let looked = Stamp::of(&fs::metadata(&p).unwrap());
        change(&p, 2, b"2");
        append(&p, b"other\t1\n");
        s.follow.racy = false; // as after a look that came late enough
        assert_eq!(s.follow_append(looked, true, None).unwrap(), None);
    }

    #[test]
    fn a_look_that_read_less_than_the_size_goes_on_at_the_next() {
        // A network file system can show the new size and time, and still give the old bytes.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        let mut stamp = Stamp::of(&fs::metadata(&p).unwrap());
        stamp.size += 4;
        let did = s.follow_append(stamp, false, None).unwrap();
        assert_eq!(did, Some(Refreshed::Unchanged));
        assert_ne!(s.last_look().unwrap(), stamp);
        // Nor does the first read take it (here of a file of sysfs, which says 4,096 bytes).
        let link = dir.path().join("sys.tsvz");
        std::os::unix::fs::symlink("/sys/kernel/uevent_seqnum", &link).unwrap();
        if let Ok(held) = fs::read(&link) {
            let s = Store::open(&link, Options::default()).unwrap();
            assert_eq!(s.last_look().unwrap().size, held.len() as u64);
        }
    }

    #[test]
    fn a_compressed_part_whose_end_went_back_while_it_was_read_is_read_again() {
        // As on an SMB mount of a Linux client now and then: the first page read holds the last
        // member, the read that decodes that member gives nothing, and nothing in the file's size
        // and times tells afterwards.
        let gz = |t: &[u8]| crate::codec::encode_member(Codec::Gzip, t).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let first = gz(b"a\t\xff\nb\t1\n"); // (warned of once this member is decoded)
        let whole = [first.clone(), gz(b"b\n")].concat();
        let p = write(dir.path(), "s.tsvz.gz", &whole);
        let (at, old) = (p.clone(), first.len() as u64);
        let options = Options {
            warnings: Some(Arc::new(move |_| {
                let part = fs::OpenOptions::new().write(true).open(&at).unwrap();
                part.set_len(old).unwrap();
            })),
            ..Options::default()
        };
        let mut s = Store::open(&p, options).unwrap();
        s.options.warnings = None;
        assert!(s.get("b").is_some(), "its deletion was not read");
        fs::write(&p, &whole).unwrap();
        let now = Stamp::of(&fs::metadata(&p).unwrap());
        let size = s.last_look().unwrap().size;
        s.follow.stamps[0] = Some(Stamp { size, ..now });
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert!(s.get("b").is_none());
    }

    #[test]
    fn a_locked_part_is_compared_and_followed_through_the_locked_file() {
        // An SMB share of an older Linux client lets no other descriptor read it then, this
        // process's own neither: here the store's cannot be read.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        append(&p, b"b\t2\n");
        s.last = Some(fs::OpenOptions::new().append(true).open(&p).unwrap());
        let mut w = Writer::open(&p).unwrap();
        let last = |s: &Store| crate::ops::popitem(s, false);
        crate::ops::settle(&mut s, &mut w, false, &last).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"a\t1\nb\t2\nb\n");
    }

    #[test]
    fn a_part_that_could_not_be_read_is_tried_again_at_the_next_look() {
        // One moment without a free descriptor, or a failed read: nothing of the file shows that it
        // can be read again (0.2.6 answered `could not read every part` until its next write).
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        let _late = parts::RunAhead::by(5);
        for (errno, then) in [
            (libc::EMFILE, Refreshed::Reloaded),
            (libc::EIO, Refreshed::Reloaded),
            // (one that ends with a change of the file, its mode's too, is waited for)
            (libc::EACCES, Refreshed::Unchanged),
        ] {
            let mut s = Store::open(&p, Options::default()).unwrap();
            let e = Error::io(&p, std::io::Error::from_raw_os_error(errno));
            let part = parts::unnumbered(&p).unwrap();
            s.skip(0, &part, &e);
            assert!(s.incomplete());
            // No change of the file: a read of the store is not made three times for it, nor does a
            // handler's `set` read the store (each took a second for a part that stayed unreadable).
            assert!(s.parts_kept(), "{errno}");
            assert_eq!(s.refresh().unwrap(), then, "{errno}");
            assert_eq!(s.incomplete(), then == Refreshed::Unchanged, "{errno}");
        }
    }

    #[test]
    fn a_read_that_stayed_torn_is_made_again_at_the_next_look() {
        // Even where the files are then as that read found them (a part moved away and back).
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        TORN.with(|t| t.set(READS));
        let mut s = Store::open(&p, Options::default()).unwrap();
        assert!(s.incomplete());
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert!(!s.incomplete());
        assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
    }

    #[test]
    fn a_store_that_let_go_of_its_rows_is_read_again_though_nothing_changed() {
        // As where a `settle` lets go of them and its reload then fails: `tsvz serve` keeps the store, and would answer "empty" from it.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        s.empty();
        assert!(s.incomplete() && s.is_empty());
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert!(!s.incomplete());
        assert_eq!(keys(&s), ["a", "b"]);
    }

    #[test]
    fn a_store_read_once_keeps_no_digest_and_is_read_again_at_any_change() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let once = Options {
            once: true,
            ..Options::default()
        };
        let mut s = Store::open(&p, once).unwrap();
        assert!(s.follow.known.is_none() && s.far_behind());
        append(&p, b"b\t2\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), ["a", "b"]);
    }

    #[test]
    fn a_store_is_far_behind_once_a_tenth_as_much_has_come() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", &b"k\tvvvvvvv\n".repeat(100));
        let mut s = Store::open(&p, Options::default()).unwrap();
        assert!(!s.far_behind());
        append(&p, &b"k\tvvvvvvv\n".repeat(10));
        assert!(!s.far_behind());
        append(&p, b"n");
        assert!(s.far_behind());
        s.refresh().unwrap();
        assert!(!s.far_behind());
        fs::remove_file(&p).unwrap();
        assert!(s.far_behind(), "gone");
    }

    #[test]
    fn a_followed_store_reads_as_one_read_afresh() {
        // Whatever is done to the files between two looks: appends, whole lines or not, rows changed
        // in place, rewrites, cuts, a file put in another's place, new parts; and in every other
        // round the reader's own appends among them, as a handler notes them.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let mut unmoved = 0;
        for round in 0..300 {
            let dir = tempfile::tempdir().unwrap();
            let name = ["s.tsvz", "s.csvz", "s.tsv"][round % 3];
            let d = if name == "s.csvz" { ',' } else { '\t' };
            let p = write(dir.path(), name, b"");
            let (mut part, mut parts_made) = (p.clone(), 0);
            let line = |below: &mut dyn FnMut(usize) -> usize| match below(8) {
                0 => format!("k{}\n", below(9)),
                1 => format!("#_defaults_#{d}P{}\n", below(3)),
                2 => "\n".to_string(),
                _ => format!("k{}{d}v{}{d}\n", below(9), below(9)),
            };
            let owns = round % 2 == 1;
            // (no look comes right after a write, which would ask for one more compare)
            let _late = owns.then(|| parts::RunAhead::by(5));
            let mut s = Store::open(&p, Options::default()).unwrap();
            for step in 0..25 {
                let mut own = s.last_look();
                for act in 0..1 + below(2) {
                    let text: String = (0..1 + below(4)).map(|_| line(&mut below)).collect();
                    if owns && below(3) > 0 {
                        let mut w = Writer::open(&p).unwrap();
                        let a = w.append_at(text.as_bytes(), 1 << 20).unwrap();
                        own = own.filter(|at| *at == a.before).map(|_| a.after);
                        continue;
                    }
                    let size = fs::metadata(&part).unwrap().len();
                    match below(10) {
                        0 if size > 0 => change(&part, below(size as usize) as u64, b"7"),
                        1 => fs::write(&part, &text).unwrap(),
                        2 => {
                            let kept = below(size as usize + 1) as u64;
                            let f = fs::OpenOptions::new().write(true).open(&part).unwrap();
                            f.set_len(kept).unwrap();
                        }
                        3 => {
                            let new = dir.path().join("new");
                            fs::write(&new, &text).unwrap();
                            fs::rename(&new, &part).unwrap();
                        }
                        4 if name != "s.tsv" && parts_made < 3 => {
                            parts_made += 1;
                            part = dir.path().join(format!("{name}.{parts_made}"));
                            parts::after_a_tick(dir.path()); // (else the directory's time can stay, and the part is not seen)
                            fs::write(&part, &text).unwrap();
                        }
                        5 => append(&part, &text.as_bytes()[..text.len() / 2]),
                        _ => append(&part, text.as_bytes()),
                    }
                    if owns {
                        // A coarse clock can give this write the time of an own one just before it,
                        // which is trusted then: each gets a time of its own.
                        let at = std::time::Duration::from_secs(100 * step + act as u64);
                        let f = fs::File::open(&part).unwrap();
                        let times = fs::FileTimes::new();
                        f.set_times(times.set_modified(std::time::UNIX_EPOCH + at))
                            .unwrap();
                    }
                }
                s.follow.own = own.filter(|_| owns);
                PIECES.with(|p| p.set([7, 20, PIECE][(round + step as usize) % 3]));
                let compared = COMPARED.with(|n| n.get());
                let did = s.refresh().unwrap();
                let compared = COMPARED.with(|n| n.get()) > compared;
                unmoved += usize::from(did == Refreshed::Followed && !compared);
                let fresh = Store::open(&p, Options::default()).unwrap();
                let at = format!("{name}, round {round}, step {step}: {did:?}");
                assert_eq!(rows(&s), rows(&fresh), "{at}");
                let known = |s: &Store| {
                    let known = s.follow.known.as_ref().map(Known::value);
                    (known, s.follow.offset, s.follow.line, s.follow.tail.clone())
                };
                assert_eq!(known(&s), known(&fresh), "{at}");
            }
        }
        PIECES.with(|p| p.set(PIECE));
        assert!(unmoved > 500, "own appends followed uncompared: {unmoved}");
    }

    #[test]
    fn what_came_since_the_last_look_is_held_a_piece_at_a_time() {
        // All of it was held at once: a handler that was only written to took a gigabyte of memory
        // for a gigabyte of rows at its first read, though they were of fifty keys.
        let dir = tempfile::tempdir().unwrap();
        for own in [false, true] {
            let p = write(dir.path(), "s.tsvz", b"a\t1\n");
            let _late = parts::RunAhead::by(5); // (no look comes right after a write)
            let mut s = Store::open(&p, Options::default()).unwrap();
            let rows_: String = (0..1000).map(|i| format!("k{}\t{i}\n", i % 50)).collect();
            append(&p, &[rows_.as_bytes(), b"a\ntorn"].concat());
            s.follow.own = own.then(|| Stamp::of(&fs::metadata(&p).unwrap()));
            PIECES.with(|p| p.set(100));
            HELD.with(|h| h.set(0));
            let compared = COMPARED.with(|n| n.get());
            let did = s.refresh().unwrap();
            PIECES.with(|p| p.set(PIECE));
            assert_eq!(did, Refreshed::Followed);
            let held = HELD.with(|h| h.get());
            assert!((1..=100).contains(&held), "{own}: {held}");
            // Nobody wrote meanwhile: what was read before is compared once, not at each piece.
            let compared = COMPARED.with(|n| n.get()) - compared;
            assert_eq!(compared, usize::from(!own));
            let fresh = Store::open(&p, Options::default()).unwrap();
            assert_eq!(rows(&s), rows(&fresh));
            assert_eq!((s.len(), &s.follow.tail[..]), (50, &b"torn"[..]));
            assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
        }
    }

    #[test]
    fn a_write_between_two_pieces_is_seen_at_the_last_by_one_more_compare() {
        for rewrite in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let p = write(dir.path(), "s.tsvz", b"a\t1\n");
            let _late = parts::RunAhead::by(5); // (no look comes right after a write)
            let (at, calls) = (p.clone(), std::sync::atomic::AtomicU64::new(0));
            let options = Options {
                // (called as the second piece is replayed)
                warnings: Some(Arc::new(move |_| {
                    if !rewrite {
                        return append(&at, b"z\t1\n");
                    }
                    change(&at, 2, b"2");
                    // (a time of its own at each call: a coarse clock can give it that of the write before)
                    let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(n);
                    let f = fs::File::open(&at).unwrap();
                    f.set_modified(time).unwrap();
                })),
                ..Options::default()
            };
            let mut s = Store::open(&p, options).unwrap();
            // (nor has the look before the time of the rows, which a coarse clock can give both)
            s.follow.stamps[0].as_mut().unwrap().mtime -= 1;
            append(&p, &[&b"k\t1\n".repeat(30)[..], b"k\t\xff\n"].concat());
            append(&p, &b"k\t2\n".repeat(200));
            PIECES.with(|p| p.set(100));
            let compared = COMPARED.with(|n| n.get());
            let did = s.refresh().unwrap();
            let compared = COMPARED.with(|n| n.get()) - compared;
            PIECES.with(|p| p.set(PIECE));
            assert_eq!(compared, 2 + usize::from(rewrite), "{rewrite}"); // (the read that follows looks for itself)
            let then = [Refreshed::Followed, Refreshed::Reloaded][usize::from(rewrite)];
            assert_eq!(did, then);
            s.refresh().unwrap();
            let fresh = Store::open(&p, Options::default()).unwrap();
            assert_eq!(rows(&s), rows(&fresh), "{rewrite}");
        }
    }

    #[test]
    fn a_compare_left_to_a_later_piece_is_made() {
        // Where a coarse clock gave a rewrite, and the rows after it, the time of the last look.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let _late = parts::RunAhead::by(5); // (no look comes right after a write)
        let mut s = Store::open(&p, Options::default()).unwrap();
        change(&p, 2, b"2");
        append(&p, &b"k\t1\n".repeat(3));
        let now = Stamp::of(&fs::metadata(&p).unwrap());
        s.follow.stamps[0] = Some(Stamp { size: 4, ..now });
        PIECES.with(|p| p.set(4));
        let did = s.refresh().unwrap();
        PIECES.with(|p| p.set(PIECE));
        assert_eq!(did, Refreshed::Reloaded);
        assert_eq!(s.get("a").unwrap().to_vec(), ["2"]);
    }

    #[test]
    fn an_in_place_rewrite_then_appends_past_the_old_size_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\nb\t2\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        crate::maint::clear(&p, &Options::default()).unwrap();
        append(&p, b"x\t9\ny\t8\nz\t7\n");
        assert!(fs::metadata(&p).unwrap().len() > 8);
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), vec!["x", "y", "z"]);
    }

    #[test]
    fn new_and_removed_parts_reload() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        write(dir.path(), "s.tsvz.1", b"b\t2\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), vec!["a", "b"]);
        fs::remove_file(dir.path().join("s.tsvz.1")).unwrap();
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), vec!["a"]);
    }

    #[test]
    fn compressed_and_stopped_stores_reload() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("s.tsvz.gz");
        fs::write(
            &gz,
            crate::codec::encode_member(crate::name::Codec::Gzip, b"a\t1\n").unwrap(),
        )
        .unwrap();
        let mut s = Store::open(&gz, Options::default()).unwrap();
        append(
            &gz,
            &crate::codec::encode_member(crate::name::Codec::Gzip, b"b\t2\n").unwrap(),
        );
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), vec!["a", "b"]);
        let p = write(
            dir.path(),
            "t.tsvz",
            b"#_on_corruption_#\tstop\na\t1\n\0\0\n",
        );
        let mut t = Store::open(&p, Options::default()).unwrap();
        append(&p, b"b\t2\n");
        assert_eq!(t.refresh().unwrap(), Refreshed::Reloaded);
        assert!(t.stopped().is_some());
    }

    #[test]
    fn a_header_written_after_opening_an_empty_store_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"");
        let mut s = Store::open(&p, Options::default()).unwrap();
        append(&p, b"#hdr\nk\tv\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
        assert_eq!(s.header(), Some("#hdr"));
    }

    fn skipping(warned: &Arc<std::sync::Mutex<Vec<crate::Warning>>>) -> Options {
        let w = warned.clone();
        Options {
            skip_unreadable: true,
            warnings: Some(Arc::new(move |x: &crate::Warning| {
                w.lock().unwrap().push(x.clone())
            })),
            ..Options::default()
        }
    }

    #[test]
    fn an_unreadable_part_is_skipped_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"#_defaults_#\td1\td2\na\t1\n");
        let hole = dir.path().join("s.tsvz.1");
        std::os::unix::fs::symlink("s.tsvz.1", &hole).unwrap();
        write(dir.path(), "s.tsvz.2", b"b\t2\n");
        assert!(matches!(
            Store::open(&p, Options::default()),
            Err(Error::Io { .. })
        ));
        let warned = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = Store::open(&p, skipping(&warned)).unwrap();
        // The replay goes on past the skipped part with the markers it had reached.
        assert_eq!(rows(&s), vec![v(&["a", "1", "d2"]), v(&["b", "2", "d2"])]);
        assert_eq!(s.unreadable(), std::slice::from_ref(&hole));
        assert!(s.incomplete() && s.stopped().is_none());
        let warned = warned.lock().unwrap();
        assert_eq!(warned.len(), 1);
        assert_eq!(warned[0].part, hole);
        assert!(warned[0].message.contains("skipped"), "{:?}", warned[0]);
        let whole = write(dir.path(), "t.tsvz", b"a\t1\n");
        assert!(
            !Store::open(whole, skipping(&warned_none()))
                .unwrap()
                .incomplete()
        );
    }

    /// A part at `path` that can be looked at and not read; false as root, who reads every file.
    fn shut(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads the process's user id.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads every file");
            return false;
        }
        fs::write(path, "").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        true
    }

    fn warned_none() -> Arc<std::sync::Mutex<Vec<crate::Warning>>> {
        Arc::new(std::sync::Mutex::new(Vec::new()))
    }

    #[test]
    fn a_store_with_a_skipped_part_follows_appends_and_reloads_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let hole = dir.path().join("s.tsvz.1");
        if !shut(&hole) {
            return;
        }
        let last = write(dir.path(), "s.tsvz.2", b"b\t2\n");
        let mut s = Store::open(&p, skipping(&warned_none())).unwrap();
        assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
        append(&last, b"c\t3\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Followed);
        assert_eq!(keys(&s), vec!["a", "b", "c"]);
        assert!(s.incomplete());
        fs::remove_file(&hole).unwrap();
        fs::write(&hole, "x\t9\n").unwrap();
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), vec!["a", "x", "b", "c"]);
        assert!(s.unreadable().is_empty() && !s.incomplete());
    }

    #[test]
    fn a_read_that_stopped_before_the_last_part_refreshes_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            dir.path(),
            "s.tsvz",
            b"#_on_corruption_#\tstop\na\t1\n\0x\t1\n",
        );
        let last = write(dir.path(), "s.tsvz.1", b"b\t2\n");
        let mut s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(keys(&s), vec!["a"]);
        assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
        append(&last, b"c\t3\n");
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), vec!["a"]);
        assert!(s.stopped().is_some());
    }

    #[test]
    fn a_requested_key_names_a_key_of_the_store() {
        // §20.2.7: k<space> was written while stripping was off; stripping is on at the end.
        let dir = tempfile::tempdir().unwrap();
        let both = b"#_strip_trailing_whites_#\tfalse\nk \tv1\n#_strip_trailing_whites_#\ttrue\nk\tv2\nt<sep>\tw\n";
        let p = write(dir.path(), "s.tsvz", both);
        for scope in [
            Scope::All,
            Scope::KeysOnly,
            Scope::Keys(vec!["k ".into(), "t\t ".into()]),
        ] {
            let s = Store::open(
                &p,
                Options {
                    scope: scope.clone(),
                    ..Options::default()
                },
            )
            .unwrap();
            assert_eq!(s.lookup_key("k "), "k ", "{scope:?}");
            assert_eq!(s.lookup_key("k"), "k");
            assert_eq!(s.lookup_key("t\t "), "t\t", "{scope:?}");
            assert!(s.get(&s.lookup_key("t\t ")).is_some(), "{scope:?}");
        }
        let s = Store::open(&p, Options::default()).unwrap();
        assert_eq!(
            s.lookup_key("k  "),
            "k",
            "no key k<space><space>: what a reader resolves"
        );
        let off = write(
            dir.path(),
            "o.tsvz",
            b"#_strip_trailing_whites_#\tfalse\nk\tv\n",
        );
        let s = Store::open(&off, Options::default()).unwrap();
        assert_eq!(
            s.lookup_key("k "),
            "k ",
            "stripping is off: a key names itself"
        );
    }

    #[test]
    fn a_skipped_last_part_reloads_on_any_change() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"a\t1\n");
        let hole = dir.path().join("s.tsvz.1");
        if !shut(&hole) {
            return;
        }
        let mut s = Store::open(&p, skipping(&warned_none())).unwrap();
        assert_eq!(s.refresh().unwrap(), Refreshed::Unchanged);
        fs::remove_file(&hole).unwrap();
        fs::write(&hole, "b\t2\n").unwrap();
        assert_eq!(s.refresh().unwrap(), Refreshed::Reloaded);
        assert_eq!(keys(&s), vec!["a", "b"]);
        assert!(!s.incomplete());
    }

    #[test]
    fn a_prefix_of_the_parts_reads_alone() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz", b"#_defaults_#\td\na\t1\n");
        write(dir.path(), "s.tsvz.1", b"b\t2\n#_checksum_crc32_#\n");
        write(dir.path(), "s.tsvz.2", b"a\n");
        let mut two = Store::open_prefix(&p, Options::default(), 2).unwrap();
        assert_eq!(keys(&two), vec!["a", "b"]);
        assert_eq!(two.parts().len(), 2);
        assert!(
            two.parts()[1].active,
            "the last part read is the prefix's last"
        );
        assert!(two.has_checksums());
        two.reload().unwrap();
        assert_eq!(keys(&two), vec!["a", "b"], "a reload keeps the limit");
        assert_ne!(
            two.refresh().unwrap(),
            Refreshed::Reloaded,
            "the parts after it are not its"
        );
        let one = Store::open_prefix(&p, Options::default(), 1).unwrap();
        assert_eq!(keys(&one), vec!["a"]);
        assert!(!one.has_checksums());
        let all = Store::open(&p, Options::default()).unwrap();
        assert_eq!(keys(&all), vec!["b"]);
    }

    #[test]
    fn a_part_0_that_is_left_out_and_parts_of_one_ordinal_are_said() {
        // A copy of part 0 under another suffix, in a store of parts, was left out without a word.
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "s.tsvz.1", b"c\t3\n").with_file_name("s.tsvz");
        write(dir.path(), "s.tsvz.gz", b"");
        write(dir.path(), "s.tsvz.01", b"d\t4\n");
        let said = |p: &Path| {
            let warned = warned_none();
            let s = Store::open(p, skipping(&warned)).unwrap();
            let warned = warned.lock().unwrap();
            assert!(warned.iter().all(|w| w.part == p));
            (
                keys(&s).len(),
                warned.iter().map(|w| w.message.clone()).collect::<Vec<_>>(),
            )
        };
        let tie = "parts s.tsvz.01 and s.tsvz.1 share an ordinal; ordered by name";
        let left_out =
            |f: &str, own: &str| format!("ignored {f} beside {own}: only the named file is part 0");
        // (Alone beside the numbered parts it is part 0: `parts::listing`.)
        assert_eq!(said(&p), (2, vec![tie.to_string()]));
        write(dir.path(), "s.tsvz", b"a\t1\n");
        assert_eq!(
            said(&p),
            (3, vec![left_out("s.tsvz.gz", "s.tsvz"), tie.to_string()])
        );
        // The other way round too, and once a new store is begun beside such a file.
        let gz = p.with_file_name("s.tsvz.gz");
        assert_eq!(
            said(&gz),
            (2, vec![left_out("s.tsvz", "s.tsvz.gz"), tie.to_string()])
        );
        write(dir.path(), "t.tsvz.gz", b"");
        let warned = warned_none();
        let mut w = Writer::open(dir.path().join("t.tsvz"))
            .unwrap()
            .warnings(skipping(&warned).warnings);
        for _ in 0..2 {
            w.append(&[crate::Record::from_args("a", &["1".into()])])
                .unwrap();
        }
        let warned = warned.lock().unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert_eq!(warned[0].message, left_out("t.tsvz.gz", "t.tsvz"));
    }
}
