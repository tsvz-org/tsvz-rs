//! New content over a part's old one, in the same file (§18.7, §19.8). A kill can end it anywhere, and a reader that
//! takes no lock can look at any time: each key then reads as it did or as it is to. The order, each step synced:
//!
//! 1. The new content is appended behind the old one ([`First`]): first its place, empty lines, which every reader passes
//!    over (zero bytes in a compressed part), then the content over that, its last page first. A key's last line counts, so
//!    the file says every row twice from then on.
//! 2. The new content goes over the old one, from offset 0 ([`lay`]): first one line that is passed over, from the front
//!    on, which takes each old line before the ones that replace it; then the content over that, its last page first.
//! 3. What programs that take no lock (`>>`) have appended meanwhile is moved up behind it, and the file is cut ([`cut`]).
//!
//! Page by page and not in one go, as a kill ends a write between two pages, and the last page first, as a line that begins
//! in the page before is a piece of one until that page is there: so long it goes on the line that is passed over.
//! TSVZ.py's `_writeText` does the same, and leaves the same behind.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, IoSlice, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hashbrown::HashSet;

use crate::codec;
use crate::loose;
use crate::maint::match_owner;
use crate::name::Codec;
use crate::parts;
use crate::write::{meanwhile, sync};

/// What one write puts into a file whole or not at all: the kernel copies a write a page at a time and looks for a
/// SIGKILL between two, and a disk takes no less at once (4 KiB is the smallest page there is).
const PAGE: usize = 4096;

/// How much of what stands in the place of a text is made at a time: 1 MB. A write takes 1024 pieces at most, 1 GB of these, and whole ones, so that
/// what another program appends between two writes is a line of its own.
const CHUNK: usize = 256 * PAGE;

/// How much longer than the first copy its place is made. A row that lands in the moment between the last look at the file's end and that write, some 0.1 ms, stands in
/// front of the place then, and has to be in the copy too: that begins up to a page further on, and rows of up to a page fill two at the most.
const SLACK: usize = 3 * PAGE;

/// The markers that say how the rows after them are read (§12.4.4); of a loose file the first alone.
const RULES: [&str; 3] = [
    "#_defaults_#",
    "#_strip_trailing_whites_#",
    "#_fill_empty_with_default_#",
];

/// How a part holds its lines.
#[derive(Clone, Copy)]
pub(crate) struct Form {
    pub codec: Option<Codec>,
    pub strict: bool,
    pub delimiter: u8,
}

impl Form {
    /// What stands for nothing in the part: an empty line, or a zero byte between members.
    fn blank(self) -> u8 {
        if self.codec.is_some() { 0 } else { b'\n' }
    }

    /// Where the first copy begins in a file whose old content, and what others have appended to it, ends at `end`: behind where
    /// the new content will end, `stop`, too.
    fn start(self, end: u64, stop: u64) -> u64 {
        match self.codec {
            Some(_) => end,
            // (behind an end of line, as the last line can be without one, and behind what [`Form::tail`] gives)
            None => (end + 1).max(stop + 3).next_multiple_of(PAGE as u64),
        }
    }

    /// What goes behind `text` where more of an old content may stand there: the rest of a line, which is passed over so.
    fn tail(self, text: &[u8]) -> &'static [u8] {
        match (self.codec, text.last()) {
            (Some(_), _) => b"",
            (None, None | Some(b'\n')) => b"#",
            (None, Some(_)) => b"\n#", // (a loose file's last line can have no end)
        }
    }

    fn rules(self) -> &'static [&'static str] {
        &RULES[..if self.strict { RULES.len() } else { 1 }]
    }

    /// The lines of `text` that set one of [`RULES`].
    fn rules_in(self, text: &[u8]) -> impl Iterator<Item = &[u8]> {
        // (a loose file's reader takes no notice of zero bytes before a line)
        let before = move |i: usize| text[..i].iter().rfind(|b| **b != 0);
        let begins = move |i: &usize| before(*i).is_none_or(|b| *b == b'\n');
        let starts = memchr::memmem::find_iter(text, b"#_").filter(begins);
        let lines = starts.map(|at| &text[at..end_of_line(text, at)]);
        lines.filter(move |line| {
            let ends = |b: &u8| [self.delimiter, b'\r', b'\n'].contains(b);
            let key = line.split(ends).next().unwrap_or_default().trim_ascii_end();
            let known = |rule: &&str| key.eq_ignore_ascii_case(rule.as_bytes());
            self.rules().iter().any(known)
        })
    }

    /// Where the first line of a loose file's `text` ends that is read as something, and whether it has one cell: a
    /// reader takes the column count from it. A store has none.
    fn count_line(self, text: &[u8]) -> (usize, bool) {
        let mut at = 0;
        while !self.strict && at < text.len() {
            let end = end_of_line(text, at);
            if let Some(cells) = loose::count(&text[at..end], self.delimiter) {
                return (end, cells == 1);
            }
            at = end;
        }
        (at, false)
    }

    /// The key of `line`, and whether the line deletes it, where a key alone does.
    fn key(self, line: &[u8]) -> (&[u8], bool) {
        let d = self.delimiter;
        let key = memchr::memchr2(d, b'\n', line).map_or(line, |i| &line[..i]);
        let empty = |b: &u8| *b == b'\n' || !self.strict && (*b == d || b.is_ascii_whitespace());
        let deletes = line[key.len()..].iter().all(empty) && !line.starts_with(b"#");
        (key, deletes && !key.is_empty())
    }

    /// `text` without the deletions of keys that have a row further on. They say nothing behind the old content, and
    /// where a power cut takes the page of that row and not theirs, the key would be gone.
    fn without_undone(self, text: &[u8]) -> Cow<'_, [u8]> {
        let lines = || {
            text.split_inclusive(|&b| b == b'\n')
                .map(|line| (self.key(line), line))
        };
        let gone = lines().filter_map(|((key, deletes), _)| deletes.then_some(key));
        let gone: HashSet<&[u8]> = gone.collect();
        if gone.is_empty() {
            return text.into();
        }
        let (mut rows, mut kept) = (HashSet::new(), Vec::new());
        for ((key, deletes), line) in lines().rev() {
            if !deletes && gone.contains(key) {
                rows.insert(key);
            }
            if !(deletes && rows.contains(key)) {
                kept.push(line);
            }
        }
        kept.reverse();
        kept.concat().into()
    }
}

/// Where the line of `text` that `at` is in ends, its newline included.
fn end_of_line(text: &[u8], at: usize) -> usize {
    memchr::memchr(b'\n', &text[at..]).map_or(text.len(), |i| at + i + 1)
}

/// What a content's rows are read under, line after line.
struct Rules {
    form: Form,
    /// The content is a loose file's of one column, where a key alone is a row, as a line of defaults is.
    one: bool,
    /// They change behind its first row.
    change: bool,
    /// The lines that say them: ones that take all of them off, then all that came since. Behind an empty line.
    said: Vec<u8>,
}

impl Rules {
    /// Of the content `text`, as far as its first row.
    fn of(form: Form, text: &[u8]) -> Rules {
        let mut row = 0;
        while row < text.len() && matches!(text[row], b'#' | b'\r' | b'\n') {
            row = end_of_line(text, row);
        }
        let one = form.count_line(text).1;
        let mut rules = Rules {
            form,
            one,
            change: !one && form.rules_in(&text[row..]).next().is_some(),
            said: format!("\n{}\n", form.rules().join("\n")).into(),
        };
        rules.read(&text[..row]);
        rules
    }

    /// The lines `text` come next.
    fn read(&mut self, text: &[u8]) {
        let lines = self.form.rules_in(text);
        lines.for_each(|line| self.said.extend_from_slice(line));
    }
}

/// What a part is to hold.
pub(crate) struct New {
    form: Form,
    /// As the part holds it: the new content, and behind it what others have appended to the old one.
    pub bytes: Vec<u8>,
    /// Of a compressed loose file: its first member, the lines up to the one that sets the column count. It goes over the
    /// old content before the rest and is not in the first copy, where line 1 would be a row to a program that is given
    /// it as the header.
    head: usize,
    /// Of a compressed part: what its first rows are read under, and whether that changes in it or in what others have appended.
    rules: Vec<u8>,
    change: bool,
    /// Of a compressed part, the first copy, where that is not what is behind `head`: without the deletions that
    /// [`Form::without_undone`] leaves out, and with an end to its last line.
    first: Vec<u8>,
}

impl New {
    /// `content`, whole lines but for a loose file's last one; in a compressed part in members of `size` bytes.
    pub(crate) fn of(content: Vec<u8>, form: Form, size: usize) -> io::Result<New> {
        let mut new = New {
            form,
            bytes: content,
            head: 0,
            rules: Vec::new(),
            change: false,
            first: Vec::new(),
        };
        if let Some(codec) = form.codec {
            let content = std::mem::take(&mut new.bytes);
            let mut head = form.count_line(&content).0;
            new.bytes = codec::encode_members(codec, &content[..head], usize::MAX)?;
            if new.bytes.len() > PAGE {
                (head, new.bytes) = (0, Vec::new()); // (a kill could cut it in two)
            }
            new.head = new.bytes.len();
            let rest = codec::encode_members(codec, &content[head..], size)?;
            new.bytes.extend(rest);
            let rules = Rules::of(form, &content);
            let mut first = match rules.one {
                true => content[head..].into(),
                false => form.without_undone(&content[head..]),
            };
            if first.last().is_some_and(|b| *b != b'\n') {
                first.to_mut().push(b'\n'); // (a line without an end is none where zero bytes stand behind it)
            }
            if let Cow::Owned(first) = first {
                new.first = codec::encode_members(codec, &first, size)?;
            }
            if !rules.one {
                new.rules = rules.said;
                new.change = form.rules_in(&content).next().is_some();
            }
        }
        Ok(new)
    }

    /// `came` too, which others have appended to the old content: members, or lines; `text`: those lines.
    pub(crate) fn add(&mut self, came: &[u8], text: &[u8]) {
        self.change |= !self.rules.is_empty() && self.form.rules_in(text).next().is_some();
        self.bytes.extend_from_slice(came);
        if !self.first.is_empty() {
            self.first.extend_from_slice(came);
        }
    }
}

/// The first copy. It reads right behind the old content, and behind what is left of it.
struct First {
    form: Form,
    bytes: Vec<u8>,
    /// Of a compressed part: how long the member is that begins it, which is there from the start: it ends the old content's
    /// last line, and says the rules anew.
    lead: usize,
    rules: Rules,
}

impl First {
    /// Of `new` but for its first `at` bytes, for a file that ends at `end`, within a line where `open`.
    fn of(new: &New, at: usize, end: u64, open: bool) -> io::Result<First> {
        let form = new.form;
        let mut first = First {
            form,
            bytes: Vec::new(),
            lead: 0,
            rules: Rules::of(
                form,
                if form.codec.is_none() {
                    &new.bytes
                } else {
                    b""
                },
            ),
        };
        let Some(codec) = form.codec else {
            first.rules.read(&new.bytes[..at]);
            first.add(&new.bytes[at..]);
            return Ok(first);
        };
        if open || new.change {
            let lines = if new.change { &new.rules[..] } else { b"\n" };
            first.bytes = codec::encode_member(codec, lines)?;
            first.lead = first.bytes.len();
        }
        first.bytes.extend_from_slice(match new.first.is_empty() {
            true => &new.bytes[new.head..],
            false => &new.first,
        });
        // (as often as the last one stands behind where the new content will end)
        let (short, once) = (
            new.bytes.len().saturating_sub(end as usize),
            first.bytes.len(),
        );
        for _ in 0..short.div_ceil(once.max(1)) {
            first.bytes.extend_from_within(..once);
        }
        Ok(first)
    }

    /// `text` too, which comes next: members, or lines. Each page holds whole lines then, with empty ones behind them, so that no
    /// piece of a line counts whichever pages a power cut leaves; and where the rules change on the way, it says them first.
    fn add(&mut self, text: &[u8]) {
        if self.form.codec.is_some() {
            return self.bytes.extend_from_slice(text);
        }
        let text = match self.rules.one {
            true => text.into(),
            false => self.form.without_undone(text),
        };
        // (at once, and not twice as much again and again: a page is left empty from the end of its last line on)
        self.bytes.reserve(text.len() + text.len() / 16);
        let mut at = 0;
        while at < text.len() {
            let from = self.bytes.len();
            if self.rules.change {
                self.bytes.extend_from_slice(&self.rules.said);
            }
            // (no less room for the lines than the rules take)
            let says = self.bytes.len() - from;
            let room = PAGE * (1 + 2 * says / PAGE) - says;
            let most = text.len().min(at + room);
            let end = memchr::memrchr(b'\n', &text[at..most])
                .map_or_else(|| end_of_line(&text, at), |i| at + i + 1);
            self.bytes.extend_from_slice(&text[at..end]);
            if !text[..end].ends_with(b"\n") {
                self.bytes.push(b'\n');
            }
            let whole = (self.bytes.len() - from).next_multiple_of(PAGE);
            self.bytes.resize(from + whole, b'\n');
            if self.rules.change {
                self.rules.read(&text[at..end]);
            }
            at = end;
        }
    }

    /// Append to `file`, which ends at `now.end`, the place that the copy comes into, for a new content that ends at `stop`: empty lines, or zero
    /// bytes, which every reader passes over, and behind which any row that is appended is one of its own, wherever a kill ends the write. What another
    /// program appends just before that is put into `came` ([`append`]).
    fn place(&self, file: &File, now: &mut Ends, stop: u64, came: &mut Vec<u8>) -> io::Result<()> {
        let before = (self.form.start(now.end, stop) - now.end) as usize;
        let len = before + self.bytes.len() + SLACK;
        let (lead, blank) = (
            &self.bytes[..self.lead],
            vec![self.form.blank(); CHUNK.min(len)],
        );
        let mut place = vec![IoSlice::new(lead)];
        let rest = len - lead.len();
        let pieces = (0..rest).step_by(CHUNK);
        place.extend(pieces.map(|at| IoSlice::new(&blank[..CHUNK.min(rest - at)])));
        append(file, now, &mut place, came)
    }
}

/// Have `file`, which the caller holds locked and which holds `old`, hold `new`, and behind it what a program that takes no
/// lock (`>>`) appends meanwhile: only a row that comes between the last look at the file's end and the cut is lost ([`cut`]).
///
/// `beside`: another program has appended since the file was read ([`cut`]).
///
/// `path`: where the caller has opened it, for a file beside it ([`trial`]).
///
/// Whatever fails, the old content is put back, and the error has changed nothing ([`Ends::back`]). `touched` is set where that fails too, or
/// where the new content is there and only the cut fails: a row that it does not hold can be out of the file then.
///
/// Where there is no room for the content twice it goes over the old one at once, and a kill can leave the part half written;
/// but not where `alone` is false, as the rows of a part of several would hide those before it then, nor where the file system writes
/// each block anew (not [`parts::overwrites`]): on a full btrfs that stops half way, and the old content does not go back either. Those
/// are errors, and so is a new content that needs a page more than the file has, which frees no room.
pub(crate) fn over(
    file: &File,
    path: &Path,
    old: Vec<u8>,
    mut new: New,
    alone: bool,
    beside: bool,
    touched: &mut bool,
) -> io::Result<()> {
    // What a killed trial left beside the store takes room: it goes first. (The caller's lock keeps another's trial away.)
    if let Some(left) = trial_name(file, path) {
        let _ = std::fs::remove_file(left);
    }
    let form = new.form;
    // The lines at the front that are there already stay.
    let same = old.iter().zip(&new.bytes).take_while(|(a, b)| a == b);
    let same = same.count();
    let at = match form.codec {
        _ if same == new.bytes.len() => same,
        Some(_) => 0,
        None => memchr::memrchr(b'\n', &old[..same]).map_or(0, |i| i + 1),
    };
    let page = new.bytes.len() <= old.len() && at / PAGE == old.len().saturating_sub(1) / PAGE;
    let mut now = Ends {
        at: at as u64,
        stays: old.len() as u64,
        end: old.len() as u64,
        old: None,
    };
    let mut cuts = Ok(true);
    if at < new.bytes.len() {
        // (what changes is in one page: it goes in whole; zero bytes behind a member are damage but to gzip)
        let whole = page && matches!(form.codec, None | Some(Codec::Gzip));
        cuts = match whole {
            true => at_once(file, &mut new, &mut now),
            false => twice(file, path, old, &mut new, same, &mut now),
        };
        if let Err(e) = &cuts {
            *touched = !now.back(file, form);
            // (past a limit on the file's size the disk can have room)
            let limited = e.raw_os_error() == Some(libc::EFBIG);
            let fits = || {
                parts::overwrites(file)
                    || limited && room(file, path, 0, &[&new.bytes], &[]).is_ok()
            };
            // (what stands there has the rows that came since the read, as the new content has; its last page has room to its end)
            let longer = new.bytes.len() as u64 > now.stays.next_multiple_of(PAGE as u64);
            if !whole && alone && !longer && !*touched && no_room(e) && fits() {
                cuts = at_once(file, &mut new, &mut now);
                *touched = cuts.is_err() && !now.back(file, form);
            }
        }
        if let (Err(e), true) = (&cuts, *touched) {
            let why =
                format!("{e}; putting the old content back failed too: the part can be damaged");
            cuts = Err(io::Error::new(e.kind(), why));
        }
    }
    if cuts? {
        *touched = true;
        meanwhile("written");
        cut(file, form, new.bytes.len() as u64, now.end, beside)?;
        synced(file)?;
    }
    Ok(())
}

/// What a rewrite knows of the file.
struct Ends {
    /// The new content goes over the old one from here on.
    at: u64,
    /// Where the old content ends, and what others have appended before the first copy, which the new content has too by then.
    stays: u64,
    /// Where all ends that is known of.
    end: u64,
    /// What stood between the first two, once the new content begins to go over that.
    old: Option<Vec<u8>>,
}

impl Ends {
    /// Keep the old content, just before it goes. (As the file has it: until then it is there, and takes no memory beside the copy.)
    fn keep(&mut self, file: &File) -> io::Result<()> {
        let old = bytes_at(file, self.at, (self.stays - self.at) as usize)?;
        if (old.len() as u64) < self.stays - self.at {
            return Err(io::Error::other("another program cut the file"));
        }
        self.old = Some(old);
        Ok(())
    }

    /// After an error: put the old content back, and cut off again what this process has appended. False where that fails too; a copy that
    /// is there stays then.
    fn back(&mut self, file: &File, form: Form) -> bool {
        let there = self.old.take().is_none_or(|old| {
            // (it can fail where the old bytes still are: a full disk takes nothing over blocks that a copy shares)
            let _ = write_at(file, &old, self.at);
            let now = bytes_at(file, self.at, old.len());
            now.is_ok_and(|now| now == old) && synced(file).is_ok()
        });
        let end = std::mem::replace(&mut self.end, self.stays);
        there && (end == self.stays || cut(file, form, self.stays, end, false).is_ok())
    }
}

/// [`over`] by way of the first copy, and all but the cut; false where nothing is to be cut. `same`: how far the old content is the new
/// one.
fn twice(
    file: &File,
    path: &Path,
    old: Vec<u8>,
    new: &mut New,
    same: usize,
    now: &mut Ends,
) -> io::Result<bool> {
    let (form, at) = (new.form, now.at as usize);
    let open = match form.codec {
        Some(codec) => codec::ends_within_line(codec, &old[..], now.end)?,
        None => !old.is_empty() && !old.ends_with(b"\n"),
    };
    let line = memchr::memrchr(b'\n', &old).map_or(0, |i| i + 1) as u64; // (where the last one begins)
    drop(old);
    let mut first = First::of(new, at, now.end, open)?;
    // All that `First::place` is to put behind the old content, and the end of its last line, before a byte of the file changes: the copy, in front
    // of it what the new content is longer, and what stays empty.
    let before = (form.start(now.end + 1, new.bytes.len() as u64) - now.end) as usize;
    let longer = new.bytes.get(now.end as usize..).unwrap_or_default();
    let longer = &longer[..longer.len().min(before)];
    let blank = vec![form.blank(); before - longer.len() + SLACK];
    room(
        file,
        path,
        now.end,
        &[&first.bytes, longer, &blank],
        &new.bytes[now.at as usize..],
    )?;
    meanwhile("tried");
    if open && form.codec.is_none() {
        // The last line has no end. It gets one, and that is synced, before the copy is there: where a power cut takes this page
        // and not one of the copy's, zero bytes would stand on that line.
        if form.strict {
            // (in a store it was never committed: it goes)
            write_at(file, &vec![b'\n'; (now.end - line) as usize], line)?;
        } else {
            let mut came = Vec::new();
            let put = append(file, now, &mut [IoSlice::new(b"\n")], &mut came);
            new.bytes.extend_from_slice(&came);
            put?;
            now.stays = now.end;
            if !came.is_empty() {
                first = First::of(new, at, now.end, open)?; // (they can go on with that line)
            }
        }
        synced(file)?;
    }
    // Rows that have come by now are in the copy too. (Of a line whose end is still to come no piece goes into it: that could be a key that is there.)
    let mut came = behind(file, now.end)?;
    now.end += came.len() as u64;
    now.stays = now.end;
    new.bytes.extend_from_slice(&came);
    let whole = |came: &[u8]| match form.codec {
        Some(_) => came.len(),
        None => memchr::memrchr(b'\n', came).map_or(0, |i| i + 1),
    };
    let mut late = came.split_off(whole(&came));
    first.add(&came);
    meanwhile("looked");
    let (copied, mut came) = (first.bytes.len(), Vec::new());
    let put = first.place(file, now, new.bytes.len() as u64, &mut came);
    new.bytes.extend_from_slice(&came);
    put?;
    let stop = new.bytes.len() as u64;
    let start = form.start(now.stays, stop);
    if !came.is_empty() {
        // Those that came just before the place are in the copy too, where that has the room. (Else their keys can read as before until the new content
        // is there.)
        late.append(&mut came);
        first.add(&late[..whole(&late)]);
        if start + first.bytes.len() as u64 > now.end {
            first.bytes.truncate(copied);
        }
    }
    let copy = first.bytes;
    debug_assert!(start + copy.len() as u64 <= now.end);
    let mark = now.stays.max(stop + form.tail(&new.bytes).len() as u64);
    let mut there = vec![form.blank(); start.saturating_sub(mark) as usize];
    for (n, page) in copy.chunks(PAGE).enumerate() {
        if form.codec.is_none() && !page.ends_with(b"\n") {
            // (a row goes on into the next page, which is written first: what is there of it then goes on a comment's line)
            write_at(file, b"#", start + ((n + 1) * PAGE - 1) as u64)?;
        }
    }
    fill(file, start, &copy)?;
    synced(file)?;
    meanwhile("copied");
    // (of the copy one page is enough to know it by, and the check of each other: the old content takes its place in the memory)
    let more = copy.get(mark.saturating_sub(start) as usize..);
    there.extend(more.unwrap_or_default().iter().take(PAGE));
    let pages: Vec<(usize, u32)> = copy
        .chunks(PAGE)
        .map(|page| (page.len(), crc32fast::hash(page)))
        .collect();
    drop(copy);
    now.keep(file)?;
    if new.head > 0 && stop > PAGE as u64 {
        if same < new.head {
            write_at(file, &new.bytes[..new.head], 0)?;
            synced(file)?; // (first: a row can be in it)
        }
        lay(file, form, &new.bytes, new.head)?;
    } else {
        lay(file, form, &new.bytes, at)?;
    }
    synced(file)?;
    // A program that writes at places of its own (`cp` over the file) goes on where it was, at the old end. Where it has done so
    // meanwhile nothing is cut, and the copy goes, from its end on, as far as it is still there: its rows are older than
    // those that this program writes.
    if bytes_at(file, mark, there.len())? == there {
        return Ok(true);
    }
    for (n, (len, sum)) in pages.into_iter().enumerate().rev() {
        let at = start + (n * PAGE) as u64;
        if at < mark || crc32fast::hash(&bytes_at(file, at, len)?) != sum {
            break;
        }
        write_at(file, &vec![form.blank(); len], at)?;
    }
    synced(file)?;
    Ok(false)
}

/// Write `text` from `at` on over what `file` holds there: what hides it first, then the text over that. The line that sets a
/// loose file's column count is there from the first page on.
fn lay(file: &File, form: Form, text: &[u8], at: usize) -> io::Result<()> {
    let tail = form.tail(text);
    let end = text.len() + tail.len();
    if at / PAGE == (end - 1) / PAGE {
        return write_at(file, &[&text[at..], tail].concat(), at as u64); // (one page goes in whole)
    }
    let head = match form.codec {
        None => form.count_line(text).0,
        Some(_) => 0,
    };
    let shown = match head > at && (head - 1) / PAGE == at / PAGE {
        true => &text[at..head],
        false => b"",
    };
    // (it begins with a marker that none knows, §12.3: a comment could be taken for the header)
    let (mut hides, fills) = match form.codec {
        None => ([shown, b"#_rewriting_#", &[form.delimiter]].concat(), b'#'),
        Some(_) => (Vec::new(), 0),
    };
    hides.resize(CHUNK.min(end - at), fills);
    for from in (at..end).step_by(CHUNK) {
        write_at(file, &hides[..CHUNK.min(end - from)], from as u64)?;
        hides.fill(fills);
    }
    write_at(file, tail, text.len() as u64)?;
    fill(file, at as u64, &text[at..])
}

/// [`over`] without a copy, and without the cut: in one write from the front on, so that a kill leaves no piece of a row behind the old end, with blanks
/// in the place of what the old content is longer (as far as a limit on the file's size lets this process write: others can have made
/// it longer). Where it is longer, what has come since is looked for last and goes behind it: only a row that comes between that look and the write is
/// lost.
fn at_once(file: &File, new: &mut New, now: &mut Ends) -> io::Result<bool> {
    let (at, limit) = (
        now.at as usize,
        usize::try_from(limit()).unwrap_or(usize::MAX),
    );
    now.keep(file)?;
    let mut text = new.bytes[at..].to_vec();
    meanwhile("kept");
    if new.bytes.len() as u64 > now.end {
        // (its end goes over what has come there since: that is behind it then)
        let came = behind(file, now.end)?;
        text.extend_from_slice(&came);
        new.bytes.extend_from_slice(&came);
        if let Some(old) = &mut now.old {
            old.extend_from_slice(&came);
        }
        now.end += came.len() as u64;
        now.stays = now.end;
    }
    let (stop, until) = (new.bytes.len(), now.end as usize);
    if stop > limit {
        now.old = None; // (nothing is written)
        return Err(io::Error::from_raw_os_error(libc::EFBIG));
    }
    now.end = now.end.max(stop as u64);
    text.resize(until.min(limit).max(stop) - at, new.form.blank());
    write_at(file, &text, now.at)?;
    synced(file)?;
    Ok(true)
}

/// A gap between the rows of a program that appends (`>>`) that says it can be rewritten beside ([`streams`]): beside programs that append row
/// after row, 2 of 1,000 pauses that had lasted so long ended in the next 5 µs, 8 of those that had lasted 0.2 ms, and 23 to 450 of those of 30 µs:
/// that long such a program waits for our own writes. The cut, which takes what comes between the last look at the length and itself, some 4 µs,
/// waits half of it behind a row: what it meets has paused for a whole one once, and a wait as long would end as the next row of a program that
/// writes one every 0.5 ms (2,000 a second) comes. (Beside such a program, 600 scrubs of 1 MB lost 82 rows with a whole one, 1 with half of it.)
const PAUSE: Duration = Duration::from_micros(500);

/// How long the cut waits for one, as other writers wait for it. (On a busy host the programs above made one every 5 ms or so.)
const LONGEST: Duration = Duration::from_millis(100);

/// How long the cut waits for a row to be seen, where some have come since the file was read. (Of a program that appends less often than that one row in 2,500 comes in
/// the last 4 µs.)
const UNSEEN: Duration = Duration::from_millis(10);

/// Whether a program appends row after row to `file` without a [`PAUSE`]: the cut, which waits half of one, would have to take some. Sixteen rows are
/// looked at: at 1,000 a second nearly each has it. Ten looks have to fit in, too: where each asks a server (a network mount without its cache), what
/// comes in one is lost, and 16 times 10 of 0.6 ms are the 100 ms that others wait. (To be asked before the file is read: such a program waits for
/// that, too.)
pub(crate) fn streams(file: &File) -> io::Result<bool> {
    let mut size = file.metadata()?.len();
    for _ in 0..16 {
        let since = Instant::now();
        for looks in 0.. {
            let still = looks >= 10 && since.elapsed() > PAUSE; // (before the look: a stall of this process is no pause)
            meanwhile("waits");
            let now = file.metadata()?.len();
            if now != size {
                size = now;
                break;
            }
            if still {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Cut `file` to its first `stop` bytes, once what has come behind `from` is moved up behind them and nothing more has come for half a [`PAUSE`]
/// (why half: there); or [`LONGEST`] after what came during the writes before is moved up, whatever comes. `beside` a program that appends the wait
/// is one behind a row that was seen to come, as the next one is the furthest away then; where none is seen, it waits [`UNSEEN`]. (Of scrubs beside
/// 1,000 rows a second on a busy disk 1 in 60 lost a row without that; with it 1 in 110, and 7 of 2,608 where the last write is made again as well
/// when it is held up.)
fn cut(file: &File, form: Form, mut stop: u64, mut from: u64, beside: bool) -> io::Result<()> {
    // (no longer where another program has cut it)
    if stop >= from.min(file.metadata()?.len()) {
        return Ok(());
    }
    let start = Instant::now();
    let (mut begun, mut last) = (None::<Instant>, start);
    loop {
        let beside = beside || begun.is_some();
        // (a row that came since the file was read can also be of a program that waits for the lock: none is seen then)
        let pause = if beside && begun.is_none() {
            UNSEEN
        } else {
            PAUSE / 2
        };
        let mut still = last.elapsed() > pause;
        let long = begun.unwrap_or(start).elapsed() > LONGEST;
        if still || long {
            // (a byte as it is: an append at work, which a busy disk can hold up for milliseconds, ends before this one and is seen. The cut would
            // wait for it, and take its row. Where this one is held up itself the next append waits for it, and would come just now)
            let since = Instant::now();
            meanwhile("settles");
            let _ = bytes_at(file, 0, 1).and_then(|byte| write_at(file, &byte, 0));
            if beside && since.elapsed() > PAUSE / 10 {
                (still, last) = (false, Instant::now());
            }
        }
        meanwhile("cuts");
        let mut came = behind(file, from)?;
        let n = came.len();
        if n > 0 {
            // (at most as far as what came goes: past that it would be read as more that came, again and again; and line ends where it
            // ends the file, as `#` would hide the row that is appended after a kill)
            let (tail, left) = (form.tail(&came), (from - stop) as usize);
            match tail.len() < left {
                true => came.extend_from_slice(tail),
                false => came.resize(n + left, b'\n'),
            }
            write_at(file, &came, stop)?;
            (stop, from) = (stop + n as u64, from + n as u64);
            last = Instant::now();
            begun.get_or_insert(last);
        }
        if long || still && n == 0 {
            return set_len(file, stop);
        }
    }
}

/// Write `text` at `at`, its last page first.
fn fill(file: &File, at: u64, text: &[u8]) -> io::Result<()> {
    let mut end = at + text.len() as u64;
    while end > at {
        let from = ((end - 1) / PAGE as u64 * PAGE as u64).max(at);
        write_at(file, &text[(from - at) as usize..(end - at) as usize], from)?;
        end = from;
    }
    Ok(())
}

/// Append `data` to `file`, which was found to end at `now.end`, behind whatever has come there since, which is put into `came` and `stays`:
/// in front of all of `data`, moved up there in the end where it came between two writes of that. `now.end` is where all ends then, also
/// after an error.
fn append(
    file: &File,
    now: &mut Ends,
    mut data: &mut [IoSlice<'_>],
    came: &mut Vec<u8>,
) -> io::Result<()> {
    let set = |append: i32| {
        // SAFETY: fcntl reads and sets the flags of the open file that `file` keeps.
        match unsafe {
            let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL) & !libc::O_APPEND;
            libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | append)
        } {
            0.. => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    let front = now.stays;
    set(libc::O_APPEND)?;
    let done = (|| {
        IoSlice::advance_slices(&mut data, 0); // (empty ones go)
        while !data.is_empty() {
            let n = match (&*file).write_vectored(data) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                n => n?,
            };
            let ends = (&*file).stream_position()?;
            let at = ends.checked_sub(n as u64).filter(|at| *at >= now.end);
            let at = at.ok_or_else(|| io::Error::other("another program cut the file"))?;
            #[cfg(test)]
            tests::made(tests::Made::Wrote(at, bytes_at(file, at, n)?));
            if at > now.end {
                came.extend(bytes_at(file, now.end, (at - now.end) as usize)?);
                if now.stays == now.end {
                    now.stays = at;
                }
            }
            now.end = ends;
            IoSlice::advance_slices(&mut data, n);
        }
        Ok(())
    })();
    let done = set(0).and(done);
    let stays = front + came.len() as u64;
    if now.stays < stays {
        write_at(file, came, front)?;
        now.stays = stays;
    }
    done
}

/// What `file` holds from `at` on.
fn behind(file: &File, at: u64) -> io::Result<Vec<u8>> {
    let more = file.metadata()?.len().saturating_sub(at);
    bytes_at(file, at, more as usize)
}

/// The `len` bytes of `file` at `at`, or as many as there are.
fn bytes_at(file: &File, at: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len];
    let mut n = 0;
    while n < len {
        match file.read_at(&mut bytes[n..], at + n as u64) {
            Ok(0) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            more => n += more?,
        }
    }
    bytes.truncate(n);
    Ok(bytes)
}

fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<()> {
    #[cfg(test)]
    tests::made(tests::Made::Wrote(at, bytes.to_vec()));
    file.write_all_at(bytes, at)
}

fn set_len(file: &File, len: u64) -> io::Result<()> {
    #[cfg(test)]
    tests::made(tests::Made::Cut(len));
    file.set_len(len)
}

fn synced(file: &File) -> io::Result<()> {
    #[cfg(test)]
    tests::made(tests::Made::Synced);
    sync(file, File::sync_all)
}

/// An error where there is no room for `data` behind `end` in `file`, which is at `path`: a write finds that out only once it has taken all
/// there is. What other programs write there just then fails, and one past a limit on the file's size can end this one. The file system's own
/// figure says it; where that has room and a write that fails may not be undone (not [`parts::overwrites`]), a [`trial`] too, for what no figure
/// shows. (The figure first: a trial that has to fail takes the last room there is from the others.) There a write over what the file holds
/// takes new room too: `again`, what goes over it, is asked for as well.
fn room(file: &File, path: &Path, end: u64, data: &[&[u8]], again: &[u8]) -> io::Result<()> {
    let len: u64 = data.iter().map(|d| d.len() as u64).sum();
    if end + len > limit() {
        return Err(io::Error::from_raw_os_error(libc::EFBIG));
    }
    let anew = !parts::overwrites(file);
    let again = if anew { again } else { &[] };
    // SAFETY: an all-zero statvfs is valid, and fstatvfs only writes to it.
    let mut fs: libc::statvfs = unsafe { std::mem::zeroed() };
    let asked = unsafe { libc::fstatvfs(file.as_raw_fd(), &mut fs) };
    // (root has the blocks too that ext4 keeps back for it: its nightly scrub is what makes room again)
    let blocks = match unsafe { libc::geteuid() } {
        0 => fs.f_bfree,
        _ => fs.f_bavail,
    };
    #[allow(clippy::unnecessary_cast)] // (narrower on some systems)
    let free = surely_free(blocks as u64, fs.f_frsize as u64);
    // (some network and FUSE file systems count nothing)
    if asked == 0 && fs.f_blocks > 0 && free < len + again.len() as u64 {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    }
    if !anew {
        return Ok(());
    }
    // (the trial's file is no longer than this process may make one: the store needs none so long)
    let most = usize::try_from(limit() - len).unwrap_or(usize::MAX);
    let again = &again[..again.len().min(most)];
    // (None: no more is known than the figure says)
    trial(file, path, &[data, &[again]].concat()).unwrap_or(Ok(()))
}

/// The name of the file that a [`trial`] for `file`, which is at `path`, is made in: the store's own, by its number, beside it (where a link
/// leads, the file grows; and no part has such a name). A kill can leave it, and [`over`] takes it away, so that a store has one at most.
fn trial_name(file: &File, path: &Path) -> Option<PathBuf> {
    let beside = path.canonicalize().ok()?;
    Some(beside.with_file_name(format!(".tsvz-room-{}", file.metadata().ok()?.ino())))
}

/// Whether `data` has room, tried in a file beside `file`, which goes again: the figure of a network share knows no user's quota, and counts
/// what the server's disk keeps back for root; and NFS has a refused write in the file's length, which does not say how far it got. None where
/// that cannot be told: no file can be made there (as with a used-up quota on the number of files, or a union below its `minfreespace`, where the
/// rewrite has room); or that file would not be this store's: on another file system (a file that is mounted alone), or of another owner or group,
/// who would pay for it (another user's store, or root that the server takes for nobody).
fn trial(file: &File, path: &Path, data: &[&[u8]]) -> Option<io::Result<()>> {
    let beside = trial_name(file, path)?;
    let mut new = File::options();
    let new = new.write(true).create_new(true).mode(0o600); // (which follows no link)
    let mut new = new.open(&beside).ok()?;
    let tried = (|| {
        let there = file.metadata()?;
        match_owner(&new, &there); // (whose quota it counts for; only root may give a file away)
        let here = new.metadata()?;
        if (here.dev(), here.uid(), here.gid()) != (there.dev(), there.uid(), there.gid()) {
            return Err(io::ErrorKind::Unsupported.into()); // (which says nothing of the room)
        }
        data.iter().try_for_each(|d| new.write_all(d))?;
        sync(&new, File::sync_all)
    })();
    // Nothing is removed while it is open: on NFS that is a rename, and a kill can leave the name that it gets for good. Cut first: the room is
    // back as that is answered, and an empty file is left where the folder lets nothing be removed.
    let _ = new.set_len(0);
    drop(new);
    let _ = std::fs::remove_file(&beside);
    match tried {
        Err(e) if !no_room(&e) => None,
        tried => Some(tried),
    }
}

/// What `blocks` free blocks of `size` bytes are sure to hold. One can be only begun: an NFS client counts in blocks of its write size and
/// rounds up (549,888 free bytes read as 2 blocks of 524,288).
fn surely_free(blocks: u64, size: u64) -> u64 {
    blocks.saturating_sub(1) * size
}

/// How long a file this process may make (`ulimit -f`).
fn limit() -> u64 {
    // SAFETY: an all-zero rlimit is valid, and getrlimit only writes to it.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    let asked = unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) };
    #[allow(clippy::unnecessary_cast)] // (narrower on some systems)
    let limit = limit.rlim_cur as u64;
    if asked == 0 { limit } else { u64::MAX }
}

/// Whether `e` says that there is no room for a second copy.
fn no_room(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EFBIG | libc::ENOSPC | libc::EDQUOT)
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::maint::{clear, scrub};
    use crate::{Options, Store};
    use std::collections::BTreeMap;
    use std::path::Path;

    /// A write, a cut or a sync that this module made of a file.
    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum Made {
        Wrote(u64, Vec<u8>),
        Cut(u64),
        Synced,
    }

    thread_local! {
        static MADE: std::cell::RefCell<Option<Vec<Made>>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn made(one: Made) {
        MADE.with(|m| {
            m.borrow_mut().iter_mut().for_each(|all| {
                assert!(all.len() < 100_000, "a rewrite without end");
                all.push(one.clone());
            })
        });
    }

    /// All that this module does to files in this thread while `act` runs.
    fn recorded(act: impl FnOnce()) -> Vec<Made> {
        MADE.with(|m| *m.borrow_mut() = Some(Vec::new()));
        act();
        MADE.with(|m| m.borrow_mut().take()).unwrap()
    }

    /// The bytes `state` after the first `n` bytes of a write, or after a cut.
    fn after(state: &[u8], one: &Made, n: usize) -> Vec<u8> {
        let mut state = state.to_vec();
        match one {
            Made::Wrote(at, bytes) => {
                let (at, end) = (*at as usize, *at as usize + n);
                state.resize(state.len().max(end), 0);
                state[at..end].copy_from_slice(&bytes[..n]);
            }
            Made::Cut(size) => state.truncate(*size as usize),
            Made::Synced => {}
        }
        state
    }

    /// What the file that held `state` holds wherever a kill ends the writes `made` of it: between two of them, and in one at
    /// each end of a page.
    fn kills(state: &[u8], made: &[Made], see: &mut dyn FnMut(Vec<u8>)) {
        let mut state = state.to_vec();
        for one in made {
            let (at, len) = match one {
                Made::Wrote(at, bytes) => (*at as usize, bytes.len()),
                _ => (0, 0),
            };
            for n in (PAGE - at % PAGE..len).step_by(PAGE) {
                see(after(&state, one, n));
            }
            state = after(&state, one, len);
            see(state.clone());
        }
    }

    /// What the disk can hold where the power goes before a sync: of the pages that were written since the sync before, all but
    /// one have reached it, or one alone, the file as long as it was made; or the cut alone. With whether it is so before the second sync: from
    /// then on the old content goes.
    fn power_cuts(state: &[u8], made: &[Made], see: &mut dyn FnMut(bool, Vec<u8>)) {
        let (mut synced, mut state, mut syncs) = (state.to_vec(), state.to_vec(), 0);
        for one in made {
            match one {
                Made::Synced => {
                    let size = synced.len().max(state.len());
                    let (mut old, mut new) = (synced.clone(), state.clone());
                    old.resize(size, 0);
                    new.resize(size, 0);
                    for at in (0..size).step_by(PAGE) {
                        let page = at..size.min(at + PAGE);
                        if old[page.clone()] == new[page.clone()] {
                            continue;
                        }
                        let (mut without, mut alone) = (new.clone(), old.clone());
                        without[page.clone()].copy_from_slice(&old[page.clone()]);
                        alone[page.clone()].copy_from_slice(&new[page]);
                        for mut one in [without, alone] {
                            one.truncate(state.len());
                            see(syncs == 0, one);
                        }
                    }
                    (synced, syncs) = (state.clone(), syncs + 1);
                }
                Made::Cut(_) => {
                    see(syncs == 0, after(&synced, one, 0));
                    state = after(&state, one, 0);
                }
                Made::Wrote(_, bytes) => state = after(&state, one, bytes.len()),
            }
        }
    }

    type Rows = BTreeMap<String, Vec<String>>;

    /// What a reader of the store at `p`, whose part `part` holds `bytes`, reads.
    fn read(p: &Path, part: &Path, bytes: &[u8]) -> Rows {
        std::fs::write(part, bytes).unwrap();
        let store = Store::open(p, Options::default()).unwrap();
        let cells = |row: crate::Row<'_>| {
            let mut cells = row.to_vec();
            while cells.last().is_some_and(String::is_empty) {
                cells.pop();
            }
            cells
        };
        store.iter().map(|(k, r)| (k.into(), cells(r))).collect()
    }

    /// Numbers that are the same at each run.
    struct Dice(u64);

    impl Dice {
        fn next(&mut self, below: usize) -> usize {
            self.0 = self.0.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (self.0 >> 33) as usize % below
        }
    }

    /// A store as programs leave it: `rows` rows set again, longer each time, up to `sets` times in all, some deleted and set
    /// again. With `gone` for a key's deletion, and `late` in the middle.
    fn set_again(rows: usize, sets: usize, gone: &str, late: &str) -> String {
        let (mut dice, mut text) = (Dice(531), String::new());
        for n in 0..sets {
            if n == sets / 2 {
                text.push_str(late);
            }
            let key = if n < rows { n } else { dice.next(rows) };
            if n >= rows && dice.next(7) == 0 {
                text.push_str(&format!("key{key}{gone}\n"));
                continue;
            }
            text.push_str(&format!("key{key}\tv{n},"));
            for _ in 0..dice.next(3 + n * 5 / sets) {
                text.push_str(&format!("{},", dice.next(1 << 30)));
            }
            text.push_str(["\t\n", "\tw\n"][dice.next(2)]);
        }
        text
    }

    /// `text` as a part named `name` holds it, in one member or one for each line.
    fn held(name: &str, text: &str, apart: bool) -> Vec<u8> {
        let codec = crate::name::split_codec(name).1;
        let size = if apart { 1 } else { usize::MAX };
        codec.map_or(text.into(), |codec| {
            codec::encode_members(codec, text.as_bytes(), size).unwrap()
        })
    }

    /// Every codec's name of `name`, and `name`.
    fn names(name: &str) -> Vec<String> {
        let codecs = ["", ".gz", ".bz2", ".xz", ".zst"].map(|codec| format!("{name}{codec}"));
        let known = |n: &String| {
            crate::name::split_codec(n)
                .1
                .is_none_or(|codec| codec.supported())
        };
        codecs.into_iter().filter(known).collect()
    }

    /// Rewrite the part `part` of the store `p`, which holds `begun`, with `act`, and read what is there wherever that is cut.
    fn cut_everywhere(p: &Path, part: &Path, begun: &[u8], act: impl FnOnce(), what: &str) {
        let before = read(p, part, begun);
        let made = recorded(act);
        assert!(!made.is_empty(), "{what}");
        let new = std::fs::read(part).unwrap();
        let done = read(p, part, &new);
        // A key reads as it did or as it is to; one that did not, or is not to, may be missing.
        let wrong = |got: &Rows, more: bool| {
            let keys = before.keys().chain(done.keys()).chain(got.keys());
            let wrong = keys.filter(|key| {
                let (now, was, is) = (got.get(*key), before.get(*key), done.get(*key));
                now != was && now != is && !(more && (was, is) == (None, None))
            });
            let wrong = wrong.map(|key| (key.clone(), got.get(key).cloned(), before.get(key)));
            wrong.map(|w| format!("{w:?}")).next()
        };
        let plain = crate::name::split_codec(part.to_str().unwrap()).1.is_none();
        let (mut n, mut last) = (0, begun.to_vec());
        kills(begun, &made, &mut |state| {
            let found = wrong(&read(p, part, &state), false);
            assert_eq!(found, None, "{what}: kill {n}");
            // (what `>>` appends next is a line of its own, but where a row is longer than a page)
            let end = state.last().is_none_or(|b| *b == b'\n');
            let any = !plain || what.contains("long rows") || state == new;
            assert!(end || any, "{what}: kill {n}");
            (n, last) = (n + 1, state);
        });
        assert!(last == new, "{what}: each write was seen");
        if what.contains("long rows") {
            return; // (a page can hold a piece of one)
        }
        n = 0;
        power_cuts(begun, &made, &mut |first, state| {
            // (as the old content goes, a page that is not there yet can bring back a row that was deleted since, or make one of
            // the pieces of two lines; and so can one of a member, at any time)
            let mut got = read(p, part, &state);
            if !plain || what.starts_with("s.tsv:") {
                // (a value can be of a member, or be an older one that a loose file keeps a line of)
                let there = before.iter().filter(|(key, _)| got.contains_key(*key));
                let there: Rows = there.map(|(k, r)| (k.clone(), r.clone())).collect();
                got.extend(there);
            }
            let found = wrong(&got, !first || !plain);
            assert_eq!(found, None, "{what}: power cut {n}, first {first}");
            n += 1;
        });
    }

    #[test]
    fn a_rewrite_that_is_cut_says_every_row() {
        // At each end of a page, and between any two writes: as it was, or as it is to be.
        let plain = set_again(60, 350, "", "");
        let late = set_again(60, 350, "", "#_defaults_#\tD\tQ\n");
        let kept = set_again(60, 350, " ", "#_strip_trailing_whites_#\tfalse\n");
        let kept = kept.replace("w\n", "w \n");
        let filled = "#_defaults_#\tD\tQ\n#_fill_empty_with_default_#\ttrue\n";
        let filled = set_again(60, 350, "", filled) + "x\t\tz\n#_fill_empty_with_default_#\n";
        let long = set_again(9, 60, "", "").replace(',', &"77,".repeat(900));
        for name in names("s.tsvz") {
            for (what, text) in [
                ("rows", plain.clone()),
                ("a header", format!("#id\tv\tw\n{plain}")),
                ("scrubbed before", format!("#_version_#\t1\n{plain}")),
                ("defaults set later", late.clone()),
                ("blanks kept", kept.clone()),
                ("empty cells filled", filled.clone()),
                ("an open last line", plain.clone() + open(&name)),
                ("long rows", long.clone()),
                ("growing", "a\t1\n".into()),
                // (where the new content ends the old one is in the middle of a row)
                (
                    "one page",
                    "a\t1\n".repeat(7) + "c\ta long value\tw\na\t3\nb\t4\n",
                ),
            ] {
                for apart in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let p = dir.path().join(&name);
                    let begun = held(&name, &text, apart);
                    let act = || drop(scrub(&p, &Options::default()).unwrap());
                    cut_everywhere(&p, &p, &begun, act, &format!("{name}: {what}"));
                    if name == "s.tsvz" {
                        break;
                    }
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(&name);
            let begun = held(&name, &format!("#_defaults_#\tD\n{late}"), false);
            let act = || drop(clear(&p, &Options::default()).unwrap());
            // (rows are left where it is cut, each as it was)
            cut_everywhere(&p, &p, &begun, act, &format!("{name}: a clear"));
        }
    }

    /// A last line without an end, for a part named `name`. (In a compressed one the end that it gets makes a row of it, and a kill can cut
    /// that off, as it does an append: so there it says what the line before it does.)
    fn open(name: &str) -> &'static str {
        match crate::name::split_codec(name).1 {
            None => "key5\tnew",
            Some(_) => "key5\tnew\nkey5\tnew",
        }
    }

    #[test]
    fn a_part_that_others_precede_says_every_row_where_its_rewrite_is_cut() {
        // Rows of the parts before it that it deletes are not to come back either.
        for name in names("s.tsvz") {
            let (stem, codec) = name.split_at("s.tsvz".len());
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            let text = set_again(60, 200, "", "#_defaults_#\tD\tQ\n");
            std::fs::write(&p, &text).unwrap();
            let last = dir.path().join(format!("{stem}.2"));
            std::fs::write(last, "z\t1\n").unwrap();
            let part = dir.path().join(format!("{stem}.1{codec}"));
            // (more than a page of it compressed: a power cut can take its deletions and not the rows behind them)
            let begun = held(&name, &set_again(400, 2500, "", "#_defaults_#\n"), false);
            let act = || drop(scrub(&p, &Options::default()).unwrap());
            cut_everywhere(&p, &part, &begun, act, &name);
        }
    }

    #[test]
    fn a_rule_that_is_set_between_the_read_and_the_lock_changes_no_row_before_it() {
        let rows: String = (0..900).map(|i| format!("k{i}\t{}\n", i * 7)).collect();
        let old = rows.replace('\t', "\tv") + &rows;
        for name in names("s.tsvz") {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(&name);
            let rule = "#_defaults_#\tx\ty\n";
            let set = held(&name, rule, false);
            let begun = [held(&name, &old, false), set.clone()].concat();
            let act = || {
                let mut new = strict(&name, &format!("#_version_#\t1\n{rows}"));
                new.add(&set, rule.as_bytes());
                over(&opened(&p), &p, begun.clone(), new, true, false, &mut false).unwrap();
            };
            cut_everywhere(&p, &p, &begun, act, &name);
        }
    }

    #[test]
    fn a_piece_of_a_line_whose_rest_is_still_to_come_does_not_go_into_the_copy() {
        // `k1` is a key that is there, and alone on a line its deletion: a kill would have left it so.
        let rows: String = (0..900).map(|i| format!("k{i}\t{}\n", i * 7)).collect();
        let old = rows.replace('\t', "\tv") + &rows;
        // (and where it ends a page, as programs write that write in blocks, the copy does not go on behind it)
        for blank in [0, PAGE - (old.len() + 2) % PAGE] {
            let old = old.clone() + &"\n".repeat(blank);
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, old.clone() + "k1").unwrap();
            let (file, other) = (p.clone(), dir.path().join("then.tsvz"));
            let then = other.clone();
            crate::write::another_program(move |at| {
                if at == "copied" {
                    std::fs::copy(&file, &then).unwrap();
                }
            });
            let new = strict("s.tsvz", &rows);
            over(&opened(&p), &p, old.into(), new, true, false, &mut false).unwrap();
            for p in [p, other] {
                let read = read(&p, &p, &std::fs::read(&p).unwrap());
                assert_eq!(read.len(), 900, "{p:?}");
                assert_eq!(read["k1"], ["7"], "{p:?}");
            }
        }
    }

    /// `text` as a rewrite gives it to the store's part `name`.
    fn strict(name: &str, text: &str) -> New {
        let form = Form {
            codec: crate::name::split_codec(name).1,
            strict: true,
            delimiter: b'\t',
        };
        New::of(text.into(), form, usize::MAX).unwrap()
    }

    fn opened(p: &Path) -> File {
        let mut file = File::options();
        file.read(true).write(true).open(p).unwrap()
    }

    #[test]
    fn a_free_block_that_is_only_begun_is_no_room() {
        // (measured on NFS 4.2, wsize 524,288: what the server had free, and the blocks that the client counted)
        for (free, blocks) in [(4096, 1), (528_384, 2), (549_888, 2), (1_048_576, 2)] {
            assert!(surely_free(blocks, 524_288) <= free, "{free}");
        }
        assert_eq!((surely_free(0, 4096), surely_free(3, 4096)), (0, 8192));
    }

    #[test]
    fn a_trial_on_another_file_system_than_the_file_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, "").unwrap();
        let of = |file: &File| trial(file, &p, &[b"a\t1\n"]).map(|tried| tried.is_ok());
        assert_eq!(of(&opened(&p)), Some(true));
        // (as where the file alone is mounted into a container)
        assert_eq!(of(&File::open("/dev/null").unwrap()), None);
        // (/dev/null is root's, which alone tells an ordinary user's store from it: this one is the runner's own)
        #[cfg(target_os = "linux")]
        assert_eq!(of(&File::open("/proc/self/status").unwrap()), None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn what_ends_the_open_last_line_before_the_rewrite_does_is_in_the_copy_with_it() {
        let rows = |v: &str| {
            (0..900)
                .map(|i| format!("k{i}\t{v}{i}\n"))
                .collect::<String>()
        };
        let begun = rows("old") + &rows("new") + "last\t1";
        let dir = tempfile::tempdir().unwrap();
        let (p, killed) = (dir.path().join("s.tsv"), dir.path().join("k.tsv"));
        std::fs::write(&p, &begun).unwrap();
        let other = p.clone();
        crate::write::another_program(move |at| {
            if at == "tried" {
                appends(&other, b"2\nw\t1\n");
            }
        });
        let made = recorded(|| drop(scrub(&p, &Options::default()).unwrap()));
        crate::write::another_program(|_| ());
        let done = std::fs::read_to_string(&p).unwrap();
        assert!(done.ends_with("\nlast\t12\nw\t1\n"), "{done}");
        kills(begun.as_bytes(), &made, &mut |state| {
            let came = state.len() > begun.len() + 1;
            let read = read(&killed, &killed, &state);
            assert!(!came || read["last"] == ["12"], "{:?}", read["last"]);
        });
    }

    #[test]
    fn a_row_appended_before_a_longer_content_goes_over_the_old_one_at_once_stays() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, "a\t1\nb\t3\n").unwrap();
        let mut new = strict("s.tsvz", "a\t2\nc\t4\n");
        let mut now = Ends {
            at: 0,
            stays: 4,
            end: 4,
            old: None,
        };
        // (one row came since the read, and one comes once the old content is kept: the write is still to come)
        let other = p.clone();
        crate::write::another_program(move |at| {
            if at == "kept" {
                appends(&other, b"d\t5\n");
            }
        });
        at_once(&opened(&p), &mut new, &mut now).unwrap();
        crate::write::another_program(|_| ());
        assert_eq!(std::fs::read(&p).unwrap(), b"a\t2\nc\t4\nb\t3\nd\t5\n");
    }

    #[test]
    fn what_comes_before_a_cut_by_a_byte_or_two_stays_and_can_go_on() {
        // What hides the rest of the old content behind it went past the end of the file, and was read as more that had come: a rewrite without
        // end, or a row with that in its middle. And after a kill it hid the next row.
        for less in 1..4 {
            for came in ["b\t", "b\t2\n"] {
                let what = format!("{less} {came:?}");
                let dir = tempfile::tempdir().unwrap();
                let (p, killed) = (dir.path().join("s.tsvz"), dir.path().join("k.tsvz"));
                let new = "a\t1\n";
                let old = new.to_string() + &"\n".repeat(less);
                std::fs::write(&p, &old).unwrap();
                let append = |p: &Path, bytes: &str| {
                    let mut file = File::options().append(true).open(p).unwrap();
                    file.write_all(bytes.as_bytes()).unwrap();
                };
                let other = p.clone();
                crate::write::another_program(move |at| {
                    if at == "written" {
                        append(&other, came);
                    }
                });
                let begun = old.clone() + came;
                let new = strict("s.tsvz", new);
                let made = recorded(|| {
                    over(&opened(&p), &p, old.into(), new, true, false, &mut false).unwrap();
                });
                let whole = came.ends_with('\n');
                kills(begun.as_bytes(), &made, &mut |state| {
                    let read = read(&killed, &killed, &[&state[..], b"next\t1\n"].concat());
                    assert!(!whole || read.len() == 3, "{what}: {read:?}");
                });
                append(&p, if whole { "" } else { "2\n" });
                assert_eq!(std::fs::read(&p).unwrap(), b"a\t1\nb\t2\n", "{what}");
            }
        }
    }

    /// Append `row` to `p` as a program does that takes no lock, and record it.
    fn appends(p: &Path, row: &[u8]) {
        let mut file = File::options().append(true).open(p).unwrap();
        made(Made::Wrote(file.metadata().unwrap().len(), row.to_vec()));
        file.write_all(row).unwrap();
    }

    #[test]
    fn rows_that_come_beside_the_first_copy_count_from_then_on_and_the_file_grows_by_one_copy() {
        // Some come just before its place, which moves on for them by any number of bytes: they are in the copy too. A key that they set would have its old value again where
        // that is behind them, and one that they delete would be back, until the end, and for good after a kill. Others come while it is written: they stay behind it. (Each
        // time that a row came the copy got a whole new place once: a file of 34 MB grew to 429.)
        let rows: String = (0..900).map(|i| format!("k{i}\t{}\n", i * 7)).collect();
        let old = rows.replace('\t', "\tv") + &rows;
        for (name, grows) in names("s.tsvz")
            .iter()
            .flat_map(|name| [(name, false), (name, true)])
        {
            // (the new content of one of several parts can be longer than the old one)
            let kept = if grows { 300 } else { 900 };
            let begun = match grows {
                true => held(name, &rows[..rows.find("k300\t").unwrap()], false),
                false => held(name, &old, false),
            };
            // (with the last one the first of them ends where a page does, behind which the copy begins then)
            let page = PAGE + (PAGE - (begun.len() + "k1\t\nk2\n".len() + 1) % PAGE) % PAGE;
            for len in [1, 60, 2100, 4076, 4087, 5000, 9000, page] {
                let what = format!("{name} {grows} {len}");
                let dir = tempfile::tempdir().unwrap();
                let (p, killed) = (dir.path().join(name), dir.path().join(format!("k{name}")));
                std::fs::write(&p, &begun).unwrap();
                let long = "v".repeat(len);
                let late = [
                    ("looked", format!("k1\t{long}\nk2\n")),
                    ("copied", "k3\tw\nk4\n".into()),
                ];
                let late = late.map(|(step, text)| (step, held(name, &text, false)));
                let (file, comes) = (p.clone(), late.clone());
                crate::write::another_program(move |at| {
                    let now = comes.iter().filter(|(step, _)| *step == at);
                    now.for_each(|(_, row)| appends(&file, row));
                });
                let new = strict(name, &rows);
                let left = new.bytes.clone();
                let made = recorded(|| {
                    let done = over(
                        &opened(&p),
                        &p,
                        begun.clone(),
                        new,
                        !grows,
                        false,
                        &mut false,
                    );
                    assert!(done.is_ok(), "{what}: {done:?}");
                });
                crate::write::another_program(|_| ());
                let whole = [&left[..], &late[0].1, &late[1].1].concat();
                assert!(std::fs::read(&p).unwrap() == whole, "{what}");
                let longest = made.iter().map(|one| match one {
                    Made::Wrote(at, bytes) => *at as usize + bytes.len(),
                    _ => 0,
                });
                let longest = longest.max().unwrap();
                // (the copy has pages of its own for the first of them)
                let most = begun.len() + left.len() + 2 * whole[left.len()..].len() + 6 * PAGE;
                assert!(longest < most, "{what}: {longest} of {most}");
                let mut there = [false; 2];
                kills(&begun, &made, &mut |state| {
                    // (what is appended next is a line of its own, but behind a piece of a row of theirs)
                    let piece = made.iter().any(|one| match one {
                        Made::Wrote(at, row) if late.iter().any(|(_, came)| came == row) => {
                            (*at as usize + 1..*at as usize + row.len()).contains(&state.len())
                        }
                        _ => false,
                    });
                    assert!(
                        piece || name != "s.tsvz" || state.ends_with(b"\n"),
                        "{what}"
                    );
                    let read = read(&killed, &killed, &state);
                    let value = |i: usize| read.get(&format!("k{i}")).map(|row| &row[0][..]);
                    let same = |i| value(i) == Some(&(i * 7).to_string());
                    assert!((0..kept).all(|i| (1..5).contains(&i) || same(i)), "{what}");
                    for (n, new) in [&long[..], "w"].into_iter().enumerate() {
                        let [set, gone] = [1, 2].map(|i| i + 2 * n);
                        let came = [value(set) == Some(new), value(gone).is_none()];
                        // (more than a page of them has no room in the copy)
                        let stays = there[n] && !(n == 0 && late[0].1.len() > PAGE);
                        let was = [same(set), same(gone)];
                        assert!((0..2).all(|i| came[i] || !stays && was[i]), "{what}: {set}");
                        there[n] |= came == [true; 2];
                    }
                });
                assert!(there == [true; 2], "{what}");
            }
        }
    }

    #[test]
    fn the_first_copy_of_a_killed_rewrite_is_no_row_of_another_program() {
        type Op = fn(&Path, &Options) -> Result<crate::maint::Outcome, crate::Error>;
        // A `clear` that had read before the kill took it for rows that had come since: it said 0, and every row was there. A `scrub` kept them twice.
        for name in names("s.tsvz").into_iter().chain(names("s.tsv")) {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(&name);
            let begun = held(&name, &set_again(300, 900, "\t", ""), false);
            let alone = |op: Op| {
                std::fs::write(&p, &begun).unwrap();
                let made = recorded(|| drop(op(&p, &Options::default()).unwrap()));
                (made, std::fs::read(&p).unwrap())
            };
            let (made, scrubbed) = alone(scrub);
            let mut killed = Vec::new();
            kills(&begun, &made, &mut |state| {
                if state.len() > begun.len() && state.starts_with(&begun) {
                    killed.push(state);
                }
            });
            killed.dedup();
            assert!(killed.len() > 3, "{name}");
            for (op, done) in [(scrub as Op, scrubbed), (clear, alone(clear).1)] {
                for (n, state) in killed.iter().enumerate() {
                    std::fs::write(&p, &begun).unwrap();
                    // (behind the read, before the lock)
                    let (file, state) = (p.clone(), state.clone());
                    let kill = move || std::fs::write(&file, &state).unwrap();
                    let acts: [Box<dyn FnOnce()>; 2] = [Box::new(|| ()), Box::new(kill)];
                    crate::maint::BETWEEN.with(|b| *b.borrow_mut() = acts.into());
                    op(&p, &Options::default()).unwrap();
                    // (less than a page of empty lines is nobody's row either)
                    let left = std::fs::read(&p).unwrap();
                    let blank = left.strip_prefix(&done[..]).map(<[u8]>::trim_ascii);
                    assert_eq!(
                        blank,
                        Some(&b""[..]),
                        "{name}: kill {n} of {}",
                        killed.len()
                    );
                }
            }
        }
    }

    /// Cut a file beside a program that appends `row` at each `step` of it for whose number `comes` is true. All of those stay; how many they are.
    fn cut_beside(
        step: &'static str,
        row: &str,
        beside: bool,
        mut comes: impl FnMut(usize) -> bool + 'static,
    ) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, "a\t1\n".to_string() + &"\n".repeat(96)).unwrap();
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let (file, line, came, mut look) = (p.clone(), row.to_string(), count.clone(), 0);
        crate::write::another_program(move |at| {
            look += usize::from(at == step);
            if at == step && comes(look) {
                appends(&file, line.as_bytes());
                came.set(came.get() + 1);
            }
        });
        cut(&opened(&p), strict("s.tsvz", "").form, 4, 100, beside).unwrap();
        crate::write::another_program(|_| ());
        let left = std::fs::read_to_string(&p).unwrap();
        assert!(left == "a\t1\n".to_string() + &row.repeat(count.get()));
        count.get()
    }

    /// Whether `act` says so once at least: where a time counts, a busy machine can stop this process for longer than that.
    fn once_in_ten(mut act: impl FnMut() -> bool) -> bool {
        (0..10).any(|_| act())
    }

    #[test]
    fn a_cut_waits_for_a_pause_of_the_program_that_appends() {
        // A row at each second look: it was cut at the first look that found none, and the next row came in that instant.
        assert!(once_in_ten(|| {
            cut_beside("cuts", "w\t1\n", false, |look| look % 2 == 1 && look < 40) == 20
        }));
        // What came during the writes before can take long to move up, and that is not the time that the cut waits.
        assert!(once_in_ten(|| {
            let slow = |look| {
                if look == 1 {
                    std::thread::sleep(LONGEST * 3 / 2);
                }
                look < 4
            };
            cut_beside("cuts", "w\t1\n", false, slow) == 3
        }));
        // One that is at work as the pause ends is in the file once it has been waited for.
        assert!(once_in_ten(|| {
            cut_beside("settles", "w\t1\n", false, |wait| wait < 4) == 3
        }));
        // One that has appended since the file was read is known by a row, and the pause is one behind that.
        assert!(once_in_ten(|| {
            let (mut first, mut comes) = (None, true);
            let row = move |_| {
                let first = *first.get_or_insert_with(Instant::now);
                first.elapsed() > PAUSE * 4 && std::mem::take(&mut comes)
            };
            cut_beside("cuts", "w\t1\n", true, row) == 1
        }));
        // Rows that come a whole pause apart, as 2,000 a second do, are cut behind one of them: half a pause on, where a whole one would meet the next.
        assert!(once_in_ten(|| {
            let mut came = None::<Instant>;
            let every = move |_| {
                let due = came.is_none_or(|came| came.elapsed() >= PAUSE);
                if due {
                    came = Some(Instant::now());
                }
                due
            };
            cut_beside("cuts", "w\t1\n", false, every) == 1
        }));
        // Or it was one that waits for the lock now, and none comes.
        assert!(once_in_ten(|| {
            let start = Instant::now();
            cut_beside("cuts", "w\t1\n", true, |_| false) == 0 && start.elapsed() < LONGEST
        }));
        // Where the wait for one at work is held up itself, the next waits for that: it is made again.
        assert!(once_in_ten(|| {
            let waits = std::rc::Rc::new(std::cell::Cell::new(0));
            let count = waits.clone();
            let held_up = move |wait| {
                count.set(wait);
                std::thread::sleep(if (2..4).contains(&wait) {
                    PAUSE
                } else {
                    Duration::ZERO
                });
                wait == 1
            };
            cut_beside("settles", "w\t1\n", false, held_up) == 1 && waits.get() >= 4
        }));
    }

    #[test]
    fn a_cut_beside_a_program_that_never_pauses_ends() {
        // Else it would hold the lock, and a Ctrl-C back, for as long as that program runs. (A row of more than a page too.)
        for (row, most) in [
            ("w\t1\n", 200_000),
            (&format!("w\t{}\n", "v".repeat(5000)), 60_000),
        ] {
            let rows = cut_beside("cuts", row, false, move |look| look <= most);
            assert!(rows > 3 && rows < most, "{rows}");
        }
    }

    #[test]
    fn a_program_that_appends_without_a_pause_is_known_by_sixteen_rows() {
        let beside = |mut comes: Box<dyn FnMut(usize) -> bool>| {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, "").unwrap();
            let (file, mut look) = (p.clone(), 0);
            crate::write::another_program(move |at| {
                look += usize::from(at == "waits");
                if at == "waits" && comes(look) {
                    appends(&file, b"w\t1\n");
                }
            });
            streams(&opened(&p)).unwrap()
        };
        assert!(beside(Box::new(|look| look <= 16)));
        assert!(!beside(Box::new(|look| look <= 15)));
        assert!(once_in_ten(|| beside(Box::new(|look| look % 20 == 0))));
        // Where each look asks a server a pause is ten looks long, however long they take.
        let slow = |look| {
            std::thread::sleep(PAUSE);
            look % 10 == 0
        };
        assert!(beside(Box::new(slow)));
    }

    #[test]
    fn a_loose_file_says_every_row_where_its_rewrite_is_cut() {
        let plain = set_again(60, 350, "", "");
        let late = set_again(60, 350, "\t", "#_defaults_#\tD\tQ\n");
        let gone: String = (0..300).map(|i| format!("gone{i}\n")).collect();
        let narrow = format!("#_defaults_#\tX\tY\n{late}#_defaults_#\tZ\nl\t\t\n");
        for name in names("s.tsv") {
            for (what, text) in [
                ("rows", plain.clone()),
                ("a header", format!("id\tv\tw\n{plain}")),
                ("an empty line 1", format!("\n{plain}")),
                ("then deletions", format!("\nkey0\tv\n{gone}{plain}")),
                (
                    "line 1 deleted",
                    format!("key1\tv\n{plain}key1\nkey1\tv\t\n"),
                ),
                ("defaults set later", late.clone()),
                ("defaults first", format!("#_defaults_#\t\tQ\n{late}")),
                ("narrower defaults", format!("id\tv\tw\n{narrow}")),
                ("an open last line", plain.clone() + open(&name)),
                ("one page", "a\t1\nb\t2\na\t3\nb\t4\nc\t5\nc\nb\t\n".into()),
            ] {
                for apart in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let p = dir.path().join(&name);
                    let begun = held(&name, &text, apart);
                    let act = || drop(scrub(&p, &Options::default()).unwrap());
                    let what = format!("{name}: {what}, {apart}");
                    cut_everywhere(&p, &p, &begun, act, &what);
                    if name == "s.tsv" {
                        break;
                    }
                }
            }
            #[cfg(feature = "cli")]
            for (key, what) in [("job3", "a job"), ("job0", "the first job")] {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(&name);
                let jobs: String = (0..1500).map(|i| format!("job{i}\n")).collect();
                let begun = held(&name, &format!("{jobs}job1\tmore\n"), false);
                let mut keys = || Ok(vec![key.to_string()]);
                let act = || {
                    let done =
                        crate::maint::take_out(&p, &Options::default(), &mut false, &mut keys);
                    assert!(done.is_ok(), "{done:?}");
                };
                cut_everywhere(&p, &p, &begun, act, &format!("{name}: {what}"));
            }
        }
    }
}
