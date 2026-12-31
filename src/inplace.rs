//! New content over a part's old one, in the same file (§18.7, §19.8). A kill can end it anywhere, and a reader that
//! takes no lock can look at any time: each key then reads as it did or as it is to. The order, each step synced:
//!
//! 1. The new content is appended behind the old one ([`copy`]), in one write from the front on: each page of it holds whole lines, as a kill ends a write
//!    between two pages. A key's last line counts, so the file says every row twice from then on.
//! 2. The new content goes over the old one, from offset 0 ([`lay`]): first one line that is passed over, from the front
//!    on, which takes each old line before the ones that replace it; then the content over that, its last page first.
//! 3. What programs that take no lock (`>>`) have appended meanwhile is moved up behind it, and the file is cut ([`cut`]); where they never pause for
//!    that, what is left of a plain file goes under lines that are passed over, and stays until the next rewrite. A compressed one is cut all the same.
//!
//! A power cut can leave any of the pages that were not synced: in rare shapes an old value, a deleted row or a line of two pieces (docs/limitations.md).

use std::fs::File;
use std::io::{self, IoSlice, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hashbrown::HashSet;

use crate::codec;
use crate::lock;
use crate::loose;
use crate::maint::match_owner;
use crate::name::Codec;
use crate::parts;
use crate::write::{meanwhile, sync};

/// What one write puts into a file whole or not at all: the kernel copies a write a page at a time and looks for a
/// SIGKILL between two, and a disk takes no less at once (4 KiB is the smallest page there is).
const PAGE: usize = 4096;

/// How much of what stands in the place of a text is made at a time: 1 MB.
const CHUNK: usize = 256 * PAGE;

/// How much of the first copy one write takes, up to the end of a page and so of a line: 1 GB. (A Mac refuses one of 2 GB, and Linux ends it there, within a line.)
#[cfg(not(test))]
const MOST: usize = 1 << 30;
#[cfg(test)]
const MOST: usize = 9 * PAGE;

/// How much every reader passes over at least in front of the first copy on a share, for what another host can have appended just before it is made ([`append`]).
/// Else it is a page, by which others know the copy of a killed rewrite ([`crate::store::Took::appended`]).
const SPARE: usize = 4 * PAGE;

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

    /// What goes behind `text` where more of an old content may stand there: the rest of a line, which is passed over so.
    fn tail(self, text: &[u8]) -> &'static [u8] {
        match (self.codec, text.last()) {
            (Some(_), _) => b"",
            (None, None | Some(b'\n')) => b"#",
            (None, Some(_)) => b"\n#", // (a loose file's last line can have no end)
        }
    }

    /// How much of `text`, up to where a plain part ends, is lines with their end; all of a compressed one.
    fn lines(self, text: &[u8]) -> usize {
        match self.codec {
            None => memchr::memrchr(b'\n', text).map_or(0, |i| i + 1),
            Some(_) => text.len(),
        }
    }

    /// Whether a last line whose end is still to come is no row yet (§4.3).
    fn waits(self) -> bool {
        self.strict && self.codec.is_none()
    }

    /// How much of `text`, up to where a part ends, is rows: all but such a line.
    pub(crate) fn whole(self, text: &[u8]) -> usize {
        if self.waits() {
            self.lines(text)
        } else {
            text.len()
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

    /// What goes in front of `text` from `at` on where that stands behind another content, so that its rows read as they do in `text`: the end of a line,
    /// what takes off that one's rules, and the rules that `text` sets before `at`. (In a file of one column a key alone is a row, as a line of defaults is.)
    fn says(self, text: &[u8], at: usize) -> Vec<u8> {
        let mut says = b"\n".to_vec();
        let one = self.count_line(text).1;
        // (in a compressed store always: another program can set a rule before the copy is made, and it stands in front of it too then)
        if !one && (self.codec.is_some() && self.strict || self.rules_in(text).next().is_some()) {
            says.extend_from_slice(self.rules().join("\n").as_bytes());
            says.push(b'\n');
            self.rules_in(&text[..at])
                .for_each(|line| says.extend_from_slice(line));
        }
        says
    }

    /// The key of `line`, where it has one: it is no comment, and the key is not empty.
    fn key(self, line: &[u8]) -> Option<&[u8]> {
        let end = memchr::memchr2(self.delimiter, b'\n', line).unwrap_or(line.len());
        (end > 0 && line[0] != b'#').then(|| &line[..end])
    }

    /// Where each line of `lines` begins that a later one of its key follows.
    fn superseded(self, lines: &[u8]) -> Vec<usize> {
        let (mut older, mut seen, mut at) = (Vec::new(), HashSet::new(), lines.len());
        for line in lines.split_inclusive(|&b| b == b'\n').rev() {
            at -= line.len();
            if self.key(line).is_some_and(|key| !seen.insert(key)) {
                older.push(at);
            }
        }
        older.reverse();
        older
    }
}

/// `lines` but for those that begin at `starts`.
fn without(lines: &[u8], starts: &[usize]) -> Vec<u8> {
    let (mut kept, mut at, mut starts) = (Vec::new(), 0, starts.iter().peekable());
    for line in lines.split_inclusive(|&b| b == b'\n') {
        if starts.next_if_eq(&&at).is_none() {
            kept.extend_from_slice(line);
        }
        at += line.len();
    }
    kept
}

/// Where the line of `text` that `at` is in ends, its newline included.
fn end_of_line(text: &[u8], at: usize) -> usize {
    memchr::memchr(b'\n', &text[at..]).map_or(text.len(), |i| at + i + 1)
}

/// What a part is to hold.
pub(crate) struct New {
    pub form: Form,
    /// As the part holds it: the new content, and behind it what others have appended to the old one, also a line whose end is still to come.
    pub bytes: Vec<u8>,
    /// A `pop` or `delete` takes lines out of a file of one column, a job list: on a share it asks for room twice ([`room`]), and what stands behind
    /// the end that it was read to ([`crate::maint::list_end`]) stays there, whole or not.
    pub list: bool,
    /// Of a compressed part: the same for its first copy.
    first: Vec<u8>,
    /// Of a compressed loose file of several columns: how long the member of line 1 is. It goes over the old content first and is in no copy, where a program
    /// that is given it as the header (TSVZ.py) takes it for a row, for good after a kill.
    head: usize,
    /// Of a compressed part: whether the first copy has to be written from its end on ([`twice`]), as it has a line that a later one of its key can follow:
    /// a kill then leaves no older one without the newer (which would count, as a plain copy says by comments: [`First`]).
    backwards: bool,
}

/// A first copy ([`New::copy`]).
struct First {
    bytes: Vec<u8>,
    /// Where what it says begins, behind what every reader passes over.
    blank: usize,
    /// Where it has a `#` until it is whole, and what goes there then.
    marks: Vec<(usize, Vec<u8>)>,
    /// Whether one of its lines is longer than a page, which a kill can cut short ([`twice`]).
    long: bool,
    /// Of a compressed part: how long the member is that stands in front of all that.
    lead: usize,
}

impl First {
    /// Put `text`, whole lines but for a last one, behind it: each page of it holds whole lines. A line that is longer than a page begins with a `#` there until the
    /// copy is whole, and so does each of `older`, which a later one of its key follows: a kill can end the copy between the two, and the older one would count then
    /// (the key's deletion, which stands there for the order; its older row, as line 1 of a loose file stays). `restore`: whether such a one is to be what it was
    /// then, as a strict reader of a loose file needs it.
    fn put(&mut self, text: &[u8], older: &[usize], restore: bool) {
        let (mut at, mut older) = (0, older.iter().copied().peekable());
        while at < text.len() {
            let room = PAGE - (self.bytes.len() - self.blank) % PAGE;
            let end = match memchr::memrchr(b'\n', &text[at..text.len().min(at + room)]) {
                Some(i) => at + i + 1,
                None if room < PAGE => at,
                None => end_of_line(text, at),
            };
            let from = self.bytes.len();
            self.bytes.extend_from_slice(&text[at..end]);
            if end - at > PAGE {
                self.long = true;
                while older.next_if(|&line| line < end).is_some() {}
                self.mark(from, true);
            } else {
                while let Some(line) = older.next_if(|&line| line < end) {
                    self.mark(from + line - at, restore);
                }
            }
            if end > at && self.bytes.last() != Some(&b'\n') {
                self.bytes.push(b'\n');
            }
            let whole = (self.bytes.len() - self.blank).next_multiple_of(PAGE);
            self.bytes.resize(self.blank + whole, b'\n');
            at = end;
        }
    }

    /// Make a comment of the line that begins at `at`: two `#`, as one can make a line that sets a rule of it, or one where it is a byte long.
    fn mark(&mut self, at: usize, restore: bool) {
        let short = self.bytes.get(at + 1).is_none_or(|b| *b == b'\n');
        let was = &mut self.bytes[at..at + if short { 1 } else { 2 }];
        if restore {
            self.marks.push((at, was.to_vec()));
        }
        was.fill(b'#');
    }
}

impl New {
    /// `content`, whole lines but for a loose file's last one; in a compressed part in members of `size` bytes.
    pub(crate) fn of(content: Vec<u8>, form: Form, size: usize) -> io::Result<New> {
        let (mut bytes, mut first, mut head, mut backwards) = (content, Vec::new(), 0, false);
        if let Some(codec) = form.codec {
            let (mut line, one) = form.count_line(&bytes);
            let mut held = codec::encode_members(codec, &bytes[..line], usize::MAX)?;
            if one || held.len() > PAGE || !bytes[..line].ends_with(b"\n") {
                (line, held) = (0, Vec::new()); // (a line 1 that a kill could cut in two, or that says nothing of the columns)
            }
            head = held.len();
            let rest = codec::encode_members(codec, &bytes[line..], size)?;
            // (with the rules that stand in front of the first row: a kill can end the copy within its first member, and what is appended then reads under them)
            let mut row = form.count_line(&bytes).0;
            while bytes.get(row).is_some_and(|b| b"#\r\n".contains(b)) {
                row = end_of_line(&bytes, row);
            }
            first = codec::encode_member(codec, &form.says(&bytes, row))?;
            let older = match form.count_line(&bytes).1 {
                true => Vec::new(),
                false => form.superseded(&bytes[line..]),
            };
            // (a store's copy does without those lines; a loose file's has them, as a strict reader needs them, and is written from its end on)
            if form.strict && !older.is_empty() {
                let kept = without(&bytes[line..], &older);
                first.extend(codec::encode_members(codec, &kept, size)?);
            } else {
                first.extend_from_slice(&rest);
                backwards = !older.is_empty();
            }
            held.extend(rest);
            bytes = held;
        }
        Ok(New {
            form,
            bytes,
            list: false,
            first,
            head,
            backwards,
        })
    }

    /// `came` too, which others have appended to the old content.
    pub(crate) fn add(&mut self, came: &[u8]) {
        self.bytes.extend_from_slice(came);
        if self.form.codec.is_some() {
            self.first.extend_from_slice(came);
            self.backwards |= !came.is_empty();
        }
    }

    /// The first copy of all but the first `at` bytes, for a file that ends at `end`. First what every reader passes over ([`New::blank`]). A plain one goes on
    /// so behind the last line of a page that the next line has no room in ([`First::put`]). A last line without its end is in it where nothing `came`: else that
    /// one can go on, and gives way to itself ([`lay`]).
    fn copy(&self, at: usize, end: u64, spare: usize, came: bool) -> io::Result<First> {
        #[cfg(test)]
        tests::COPIES.with(|n| n.set(n.get() + 1));
        let form = self.form;
        let blank = self.blank(end, spare);
        let mut copy = First {
            bytes: vec![form.blank(); blank],
            blank,
            marks: Vec::new(),
            long: false,
            lead: 0,
        };
        if let Some(codec) = form.codec {
            // (the old content's last line gets its end first: without one it is none where zero bytes stand behind it)
            let member = codec::encode_member(codec, b"\n")?;
            copy.lead = member.len();
            copy.bytes.splice(..0, member);
            copy.blank = copy.bytes.len();
            copy.bytes.extend_from_slice(&self.first);
            return Ok(copy);
        }
        let whole = if came {
            form.lines(&self.bytes)
        } else {
            form.whole(&self.bytes)
        };
        let lines = &self.bytes[at..whole];
        copy.bytes
            .extend_from_slice(&form.says(&self.bytes[..whole], at));
        copy.bytes.reserve(lines.len() + lines.len() / 16);
        let older = match form.count_line(&self.bytes[..whole]).1 {
            true => Vec::new(), // (in a file of one column each line is a row)
            false => form.superseded(lines),
        };
        copy.put(lines, &older, !form.strict);
        Ok(copy)
    }

    /// How much every reader passes over in front of the first copy, for a file that ends at `end`: as far as the new content goes past that, to the end of a
    /// page, and `spare`.
    fn blank(&self, end: u64, spare: usize) -> usize {
        let start = end.max(self.bytes.len() as u64 + 2); // (2: [`Form::tail`])
        (start.next_multiple_of(PAGE as u64) - end) as usize + spare
    }

    /// Put into `copy`, made of what the first `made` bytes hold, what came behind them, for a file that ends at `end` by now: made anew, as long as that takes
    /// (0.3 s for a million rows), the rows that come meanwhile would read as old, and after a kill for good. False where it has to be: a compressed one (which
    /// is only put together), a loose file's last line without its end that what came goes on, or a rule among that.
    fn grow(&self, copy: &mut First, made: usize, end: u64, spare: usize) -> bool {
        let form = self.form;
        let from = form.whole(&self.bytes[..made]);
        if form.codec.is_some() || from != form.lines(&self.bytes[..made]) {
            return false;
        }
        let came = &self.bytes[from..form.lines(&self.bytes)];
        if form.rules_in(came).next().is_some() {
            return false;
        }
        let blank = self.blank(end, spare);
        copy.bytes
            .splice(..copy.blank, std::iter::repeat_n(form.blank(), blank));
        for mark in &mut copy.marks {
            mark.0 = mark.0 - copy.blank + blank;
        }
        copy.blank = blank;
        let mut older = Vec::new();
        if !form.count_line(&self.bytes).1 {
            // (what it has of a key that has come again is a comment until it is whole)
            let lines = came.split_inclusive(|&b| b == b'\n');
            let keys: HashSet<&[u8]> = lines.filter_map(|line| form.key(line)).collect();
            let mut at = blank;
            for line in copy.bytes[blank..].split_inclusive(|&b| b == b'\n') {
                if form.key(line).is_some_and(|key| keys.contains(key)) {
                    older.push(at);
                }
                at += line.len();
            }
            older.into_iter().for_each(|at| copy.mark(at, !form.strict));
            older = form.superseded(came);
        }
        copy.put(came, &older, !form.strict);
        true
    }
}

/// Have `file`, which the caller holds locked and which holds `old`, hold `new`, and behind it what a program that takes no
/// lock (`>>`) appends meanwhile: only a row that comes between the last look at the file's end and the cut is lost ([`cut`]).
///
/// `beside`: who appends to it, as far as it is known ([`cut`]).
///
/// `path`: where the caller has opened it, for a file beside it ([`trial`]).
///
/// Whatever fails, the old content is put back, and the error has changed nothing ([`Ends::back`]). `touched` is set where that fails too, or
/// where the new content is there and only the cut fails: a row that it does not hold can be out of the file then.
///
/// Where there is no room for the content twice it goes over the old one at once, and a kill can leave the part half written;
/// but not where `alone` is false, as the rows of a part of several would hide those before it then, nor where the file system writes
/// each block anew (not [`parts::overwrites`]): on a full btrfs that stops half way, and the old content does not go back either. Those
/// are errors. So is a longer content that needs pages the file has not, where the disk has no room for these ([`at_once`]).
pub(crate) fn over(
    file: &File,
    path: &Path,
    old: Vec<u8>,
    mut new: New,
    alone: bool,
    beside: Beside,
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
        None => form.lines(&old[..same]),
    };
    let page = new.bytes.len() <= old.len() && at / PAGE == old.len().saturating_sub(1) / PAGE;
    let mut now = Ends {
        at: at as u64,
        stays: old.len() as u64,
        end: old.len() as u64,
        old: None,
        half: None,
    };
    let known = new.bytes.len();
    let mut look = None;
    if at < new.bytes.len() {
        // (what changes is in one page: it goes in whole; zero bytes behind a member are damage but to gzip)
        let whole = page && matches!(form.codec, None | Some(Codec::Gzip));
        let mut done = match whole {
            true => at_once(file, &mut new, &mut now).map(|()| None),
            false => twice(file, path, old, &mut new, &mut now, beside),
        };
        if let Err(e) = &done {
            *touched = !now.back(file, form);
            // (past a limit on the file's size the disk can have room)
            let limited = e.kind() == io::ErrorKind::FileTooLarge;
            let fits = || {
                parts::overwrites(file)
                    || limited && room(file, path, 0, &[&new.bytes], &[]).is_ok()
            };
            // (what stands there has the rows that came since the read, as the new content has)
            if !whole && alone && !*touched && no_room(e) && fits() {
                done = at_once(file, &mut new, &mut now).map(|()| None);
                *touched = done.is_err() && !now.back(file, form);
            }
        }
        if let (Err(e), true) = (&done, *touched) {
            let why =
                format!("{e}; putting the old content back failed too: the part can be damaged");
            done = Err(io::Error::new(e.kind(), why));
        }
        look = done?;
    }
    *touched = true;
    meanwhile("written");
    let beside = beside.or(new.bytes.len() > known);
    let open = new.bytes.split_off(form.lines(&new.bytes));
    let stop = new.bytes.len() as u64;
    cut(file, form, stop, open, now.end, beside, look.as_ref())?;
    synced(file)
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
    /// The line without its end that was blanked for the first copy, and where.
    half: Option<(u64, Vec<u8>)>,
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
        let whole = there
            && (end == self.stays
                || cut(
                    file,
                    form,
                    self.stays,
                    Vec::new(),
                    end,
                    Beside::Nobody,
                    None,
                )
                .is_ok());
        // (a line that another program is within goes where it was, for that to go on with it)
        let half = self.half.take();
        whole && half.is_none_or(|(at, line)| write_at(file, &line, at).is_ok())
    }
}

/// [`over`] by way of the first copy, and all but the cut. (A row that comes in the instant between the last look at the file's end and the write of the copy stays, but
/// is not in that: until the new content is there its key reads as before, and after a kill.)
fn twice(
    file: &File,
    path: &Path,
    old: Vec<u8>,
    new: &mut New,
    now: &mut Ends,
    beside: Beside,
) -> io::Result<Option<Look>> {
    let (form, at) = (new.form, now.at as usize);
    // (where the file's last line begins, if that is no row yet)
    let mut line = form.whole(&old);
    drop(old);
    let served = parts::served(file); // (asked for here: it takes longer than all that is between the last look and the copy)
    let spare = if served { SPARE } else { PAGE };
    let mut copy = new.copy(at, now.end, spare, false)?;
    // What goes over the old content can take new room too: a job list on a share asks for that as well.
    let twice = parts::asks_twice(file) || new.list && served;
    let again = if twice { &new.bytes[at..] } else { &[] };
    room(
        file,
        path,
        now.end,
        &[&copy.bytes, &[form.blank(); PAGE]],
        again,
    )?;
    meanwhile("tried");
    // Rows that have come by now are in the copy too.
    let mut came = behind(file, now.end)?;
    if !came.is_empty() {
        if let Some(n) = form.whole(&came).checked_sub(1) {
            line = now.end as usize + n + 1;
        }
        now.end += came.len() as u64;
        now.stays = now.end;
        let made = new.bytes.len();
        new.add(&came);
        if !new.grow(&mut copy, made, now.end, spare) {
            copy = new.copy(at, now.end, spare, true)?;
        }
    }
    meanwhile("looked");
    if line < now.end as usize {
        // (it would be a row with the end that the copy gives it)
        let half = bytes_at(file, line as u64, now.end as usize - line)?;
        now.half = Some((line as u64, half));
        write_at(file, &vec![b'\n'; now.end as usize - line], line as u64)?;
    }
    meanwhile("places");
    came.clear();
    // (a kill can end that write within a line of more than a page, and a row that a program appends next would be joined to it; and a compressed copy that
    // has to be written from its end on needs its place: blanks go there first)
    let back = new.backwards;
    let place = (copy.long || back).then(|| {
        let mut place = copy.bytes[..copy.blank].to_vec();
        place.resize(copy.bytes.len(), form.blank());
        place
    });
    let written = place.as_deref().unwrap_or(&copy.bytes);
    let put = append(file, now, form, written, &mut came, served, beside);
    new.add(&came);
    let pieces = put?;
    if place.is_some() {
        // (from where the copy begins to say something on: rows of another host can stand in front of that)
        write_pieces(file, &pieces, &copy.bytes, copy.blank, back)?;
    }
    // (the marks go back from the end on, so that no line of a key is read without the ones behind it; in one write, as each is a wait for the server
    // on a `sync` mount)
    if let Some(marked) = copy.marks.iter().map(|mark| mark.0).min() {
        for (at, was) in &copy.marks {
            copy.bytes[*at..*at + was.len()].copy_from_slice(was);
        }
        write_pieces(file, &pieces, &copy.bytes, marked, true)?;
    }
    let front = pieces.first().map_or(now.end, |piece| piece.1);
    // (on a share, rows of another host can stand where the copy would begin: what is this process's begins behind them)
    let ours = if now.stays > front {
        now.stays + copy.lead as u64
    } else {
        front
    };
    let look = Look::of(front, ours, &copy.bytes);
    drop(copy);
    let open = new.bytes.len() - form.whole(&new.bytes);
    if !came.is_empty() && open > 0 {
        // (the beginning of a line that came just before the copy has an end by that: it is no row either)
        write_at(file, &vec![b'#'; open], now.stays - open as u64)?;
    }
    synced(file)?;
    meanwhile("copied");
    now.keep(file)?;
    let (text, open) = new.bytes.split_at(form.whole(&new.bytes));
    // (a compressed table's line 1 first: without it what is left of the old content can read as a list, and each deleted key as a row)
    let head = if text.len() > PAGE { new.head } else { 0 };
    if head > 0 {
        write_at(file, &text[..head], 0)?;
        synced(file)?;
    }
    lay(file, form, text, open.len(), at.max(head))?;
    synced(file)?;
    Ok(Some(look))
}

/// What the first copy is known by, to tell whether a program that writes at places of its own (`>`, or `cp` over the file) has written into it: such a one goes
/// on where it was, at the old end, or past what earlier rewrites have taken off the file, and so anywhere in the copy. Where the copy begins, from where on it is
/// as this process wrote it, and the length and the sum of each of its pages.
struct Look {
    front: u64,
    ours: u64,
    pages: Vec<(usize, u32)>,
    /// How many of them the next look reads: all at first, then one.
    reads: std::cell::Cell<usize>,
}

impl Look {
    fn of(front: u64, ours: u64, copy: &[u8]) -> Look {
        let pages = copy
            .chunks(PAGE)
            .map(|page| (page.len(), crc32fast::hash(page)));
        Look {
            front,
            ours,
            pages: pages.collect(),
            reads: std::cell::Cell::new(usize::MAX),
        }
    }

    /// Whether all of the copy that begins at `past` or behind it is as it was written. (What is in front of that the new content and the cut have written over.)
    /// Asked again it reads the first page of that alone, which a program that goes on from the old end writes into first. No more, as the cut waits for a
    /// pause right after: beside a program that appends a row each millisecond, a look at all of a copy of 13 MB each time left the file never cut.
    fn stands(&self, file: &File, past: u64) -> io::Result<bool> {
        meanwhile("looks");
        let mut left = self.reads.replace(1);
        let mut at = self.front;
        for &(len, sum) in &self.pages {
            if at >= past.max(self.ours) && left > 0 {
                if crc32fast::hash(&bytes_at(file, at, len)?) != sum {
                    return Ok(false);
                }
                left -= 1;
            }
            at += len as u64;
        }
        Ok(true)
    }

    /// Where it does not stand nothing is cut, and the copy goes, from its end on, as far as it is still there: its rows are older than those that this program
    /// writes.
    fn goes(&self, file: &File, past: u64, blank: u8) -> io::Result<()> {
        let mut at = self.front + self.pages.iter().map(|page| page.0 as u64).sum::<u64>();
        for &(len, sum) in self.pages.iter().rev() {
            at -= len as u64;
            if at < past.max(self.ours) || crc32fast::hash(&bytes_at(file, at, len)?) != sum {
                break;
            }
            write_at(file, &vec![blank; len], at)?;
        }
        synced(file)
    }
}

/// Write `text` from `at` on over what `file` holds there: what hides it first, up to the page in which the text ends, then that page, then the text in front
/// of it. That page takes the place of the old one at once: so the last line of what others have appended, which has no end yet and is in no copy, is there at
/// any time (it is a whole job where a program writes the line end in front, `printf "\njob" >> list`), but for one at the end or the start of a page, which a
/// kill can lose. The line that sets a loose file's column count is there from the first page on. `open`: how long the line behind `text` is that is no row yet
/// ([`cut`]): its place is hidden too, as a power cut can take what goes there last, and not the cut behind it.
fn lay(file: &File, form: Form, text: &[u8], open: usize, at: usize) -> io::Result<()> {
    let tail = [form.tail(text), &vec![b'#'; open]].concat();
    let end = text.len() + tail.len();
    if at / PAGE == (end - 1) / PAGE {
        return write_at(file, &[&text[at..], &tail].concat(), at as u64); // (one page goes in whole)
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
    let last = (text.len().saturating_sub(1) / PAGE * PAGE).max(at); // (no text: a `clear` beside a line that is still to end)
    // (all, where `tail` goes on into the next page)
    let hidden = if end <= last / PAGE * PAGE + PAGE {
        last
    } else {
        end
    };
    hides.resize(CHUNK.min(hidden - at), fills);
    for from in (at..hidden).step_by(CHUNK) {
        write_at(file, &hides[..CHUNK.min(hidden - from)], from as u64)?;
        hides.fill(fills);
    }
    fill(file, last as u64, &[&text[last..], &tail].concat())?;
    fill(file, at as u64, &text[at..last])
}

/// [`over`] without a copy, and without the cut: in one write from the front on, so that a kill leaves no piece of a row behind the old end, with blanks
/// in the place of what the old content is longer (as far as a limit on the file's size lets this process write: others can have made
/// it longer). Where it is longer, what has come since is looked for last and goes behind it: only a row that comes between that look and the write is
/// lost. Where it needs pages that the file has not, and the figure has no room for them, nothing is written.
fn at_once(file: &File, new: &mut New, now: &mut Ends) -> io::Result<()> {
    let (at, limit) = (
        now.at as usize,
        usize::try_from(limit()).unwrap_or(usize::MAX),
    );
    // (a write that stops in front of such a page leaves the content cut off until the old one is put back)
    let pages = now.stays.next_multiple_of(PAGE as u64);
    let added = (new.bytes.len() as u64).saturating_sub(pages);
    if added > 0 {
        figure(file, added)?; // (a server is asked else for nothing)
    }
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
    text.truncate(new.form.whole(&new.bytes) - at); // (the rest: [`over`])
    text.resize(until.min(limit).max(stop) - at, new.form.blank());
    write_on(file, &text, now.at, &mut now.end)?;
    synced(file)?;
    Ok(())
}

/// The shortest wait that the cut takes for a part of a pause ([`cut`]), and how many looks at the end of the file ([`lock::end`]) have to find nothing in
/// it. The last look and the cut take some 1 to 3 µs on a local disk: a row comes in them once in 30 times at the most, and seldom in a pause at all.
const SHORT: (Duration, u32) = (Duration::from_micros(100), 10);

/// The same where no pause is known of which a part is that long: 2 to 4 of these ([`drawn`]). (So a row comes in the cut once in 500 times at the most. By
/// the looks where each asks a server: the cut is about as long as one of them.)
const LONG: (Duration, u32) = (Duration::from_millis(1), 500);

/// How long the cut looks for one of these: others wait for it. (Beside five rows a second on an NFS mount it took 0.5 s at the most; a program that never
/// pauses can take all of it.)
pub(crate) const LONGEST: Duration = Duration::from_secs(1);

/// How long a program that appends to a file on a network mount has to be still once for a rewrite to begin. What is moved up is
/// synced by the server before the last look, 5 to 10 ms on the disk of a virtual machine, and up to half of the pause has gone by then ([`cut`]).
const STILL: Duration = Duration::from_millis(30);

/// Who appends to a file besides, without the lock, as far as that is known.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Beside {
    Nobody,
    /// Another program.
    Some,
    /// One on this host, to a file on a network mount: this host sees its rows as they come, and holds them up while it cuts the file.
    Here,
}

impl Beside {
    /// As known, or somebody where rows have come.
    pub(crate) fn or(self, came: bool) -> Beside {
        match self {
            Beside::Nobody if came => Beside::Some,
            known => known,
        }
    }
}

/// Who appends to `file` ([`Beside`]). None where a program on another host does, sixteen rows of which are looked at, and is never still for as long as
/// [`STILL`]: a rewrite beside it could not be cut, and would only make the file longer, each time. (Of a local disk nothing is asked: a moment is
/// enough there, and each program has one, as the disk or other programs hold it up.) To be asked before the file is read and written: such a program
/// waits for that, too, and what is seen without the server is of this host then (but on SMB, where that
/// look asks the server too, and another host's program is taken for one of this host).
pub(crate) fn who_appends(mut file: &File) -> io::Result<Option<Beside>> {
    if !parts::served(file) {
        return Ok(Some(Beside::Nobody));
    }
    let nfs = parts::on_nfs(file);
    let (mut size, mut last, mut rows) = (lock::end(file, nfs)?, Instant::now(), 0);
    let mut asks = last;
    while rows < 16 {
        meanwhile("waits");
        if file.seek(SeekFrom::End(0))? != size {
            return Ok(Some(Beside::Here));
        }
        // (not asked for as long again as the server took to answer: what comes meanwhile could be of this host too)
        let begun = Instant::now();
        if begun < asks {
            continue;
        }
        let still = last.elapsed() >= STILL; // (before the look: a stall of this process is no pause)
        meanwhile("asks");
        let now = lock::end(file, nfs)?;
        asks = Instant::now() + begun.elapsed();
        if now != size {
            (size, last, rows) = (now, Instant::now(), rows + 1);
        } else if still {
            return Ok(Some(Beside::Nobody));
        }
    }
    Ok(None)
}

/// Wait for an append at work, which a busy disk can hold up for milliseconds: a byte of `file` is written as it is, which that ends before. (A write of
/// nothing would not do: XFS returns from it before it takes its lock. The byte is only read where a server keeps the file (`there`): a read waits for
/// the append too in an NFS client from Linux 4.8 on, and a write can take milliseconds there, and goes over what another host has appended to the same
/// page. ZFS locks the bytes that a write changes, not the file: in a file of more than one record this write does not wait for an append there (by the
/// source of OpenZFS, not run).)
fn settle(file: &File, there: bool) {
    meanwhile("settles");
    let byte = bytes_at(file, 0, 1);
    if !there {
        let _ = byte.and_then(|byte| write_at(file, &byte, 0));
    }
}

/// Whether `file`, which was read as `len` bytes that end within a line or a member, goes on there once an append that is at work has ended: its size shows
/// page by page, and what is there of its row would be taken for a line that nobody finished. Of a list ([`New::list`]), which was still at that end,
/// a member that follows is the next one, and so is a line behind the end of that one.
pub(crate) fn goes_on(file: &File, len: usize, new: &New) -> io::Result<bool> {
    settle(file, parts::served(file));
    let grows = lock::end(file, parts::on_nfs(file))? > len as u64;
    let next = |b: &[u8]| new.form.codec.is_some() || b == b"\n";
    Ok(grows && !(new.list && next(&bytes_at(file, len as u64, 1)?)))
}

/// What the cut divides the longest pause of a program by, 2 to 4: behind half of it the next row is still as far away as the last, and the rows of one burst
/// come closer on each other than a quarter. By the clock, as a wait of a fixed length ends with the pause of each program that pauses as long, right as its
/// next row comes: beside two rows every 2 ms 70 of 500 scrubs that waited for 2 ms lost one.
fn drawn() -> f64 {
    #[cfg(test)]
    if let Some(drawn) = tests::DRAWN.with(|drawn| drawn.get()) {
        return drawn;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    2.0 + f64::from(now.unwrap_or_default().subsec_micros() % 1000) / 500.0
}

/// `file` for this process alone, Some(None) where something else has it open, or None where that cannot be told ([`lock::ask`]): on a disk that is not this
/// host's own ([`parts::local`]) nothing is asked.
#[cfg(feature = "cli")]
pub(crate) fn alone_or_not(file: &File) -> Option<Option<lock::Alone<'_>>> {
    parts::local(file).then(|| lock::ask(file)).flatten()
}

/// Cut `file` to its first `stop` bytes, and behind them what programs that take no lock have appended behind `from`. What comes between the last look
/// at the end and the cut is lost. Where a program opens the file for each row, as a shell does for each `>>`, nothing does: the file is cut while nobody
/// else has it open, and who opens it then waits ([`lock::alone`], asked for at each look; not on a share). To be refused that is news of a program that is about to
/// write: to cut at once then lost as many rows as without it, and so did a wait of 0.1 ms beside `gzip -c >>`, which has the file open as it starts. (Of another user's
/// file no lease is ever had, and the refusal says nothing: it is cut at once.) Beside one that keeps it open (a logger, `done >> f`; or a shell held up right then) the cut comes in a
/// pause of that program: once it has been still for a quarter to a half ([`drawn`]) of the shorter of its last two pauses where that is a [`SHORT`] one or
/// more, else of the longest seen, or for long where none is known ([`LONG`]). (The shorter of two: of any two pauses in a row one is between the rows of a
/// burst, where rows come in bursts. Where they come singly a part of the longest was over just as each next row was due once one pause had been twice as
/// long as the others. Not the last pause alone: `echo a >> f; echo b >> f` are some 40 µs apart, and right behind the first of them was the worst moment:
/// 41 of 300 scrubs lost a row.) Where there is none of that within [`LONGEST`] a
/// plain file is not cut and no row is lost: what is left goes under what every reader passes over, until the next rewrite. A compressed one has nothing
/// that all readers pass over, so it is cut right behind what comes, and a row can be lost.
///
/// `open`: the content's last line behind `stop` where it has no end yet, or empty. Such a line is held here and, where it is no row yet ([`Form::waits`]), not
/// in the file: only its place is passed over there, until the file is cut behind it, where its program goes on. (In a loose file it is a row: it stands there.)
fn cut(
    mut file: &File,
    form: Form,
    mut stop: u64,
    mut open: Vec<u8>,
    from: u64,
    beside: Beside,
    look: Option<&Look>,
) -> io::Result<()> {
    let (there, nfs) = (parts::served(file), parts::on_nfs(file));
    // (no longer where another program has cut it)
    let ends = stop + open.len() as u64;
    if ends >= from.min(lock::end(file, nfs)?) {
        return match form.waits() && !open.is_empty() {
            true => write_at(file, &open, stop),
            false => Ok(()),
        };
    }
    let (left, start, part) = ((from - ends) as usize, Instant::now(), drawn());
    // (as far as this process has written in front of the first copy: the tail behind the new content, and what the cut moves up)
    let mut written = ends + 2;
    let long = LONG.0.mul_f64(part);
    // When the last row was moved up, which one on this host waits for where a server has to sync it; when the last look that found none was; the longest
    // time between those two; how many looks have found none since that row; how many bytes came in all.
    let (mut last, mut quiet, mut pause) = (start, start, Duration::ZERO);
    let (mut looks, mut came) = (0, 0);
    // The last pause, and the shorter of the last two. (On a share it was not measured.)
    let (mut gap, mut near) = (Duration::ZERO, Duration::ZERO);
    let mut local = parts::local(file);
    let mut alone = None;
    loop {
        // (before the look: a stall of this process is no pause)
        let now = Instant::now();
        // (past `LONGEST` a compressed one is cut at the next look, or right behind what that finds: waited for as ever, so as not to cut a member
        // that is at work in two. One that begins between that wait and the look can be cut in two all the same: a read says that it is cut short, and its
        // row is lost)
        let late = form.codec.is_some() && start.elapsed() > LONGEST;
        if local && alone.is_none() {
            let asked = lock::ask(file);
            local = asked.is_some();
            alone = asked.flatten();
        }
        let (still, least) = match pause.div_f64(part) {
            _ if alone.is_some() => (Duration::ZERO, 0),
            // (else something has it open: a shell, most often, that is about to write its row, or a `gzip` that begins. It can be another `tsvz` that waits for the
            // lock, or a reader, which appends nothing: the long wait is lost on those. A wait of 0.1 ms lost as many jobs beside `gzip -c >>` as none, 13 and 10 of
            // 38,400, where this one lost none)
            _ if beside == Beside::Nobody && came == 0 && !local => (Duration::ZERO, 0),
            _ if near >= SHORT.0 && !there => (near.div_f64(part).min(long), SHORT.1),
            // (and never longer than where none is known: others wait for the lock)
            some if some >= SHORT.0 => (some.min(long), SHORT.1),
            // (of a plain loose file that no server keeps: a shell that has it open writes within that; a `gzip` that begins needs longer. Of another user's list one
            // worker lost 9 of 15,019 jobs beside `printf '\njob'` with the longer wait, none of 16,401 with this one)
            _ if !there && form.codec.is_none() && !form.strict => (SHORT.0.mul_f64(part), SHORT.1),
            _ => (long, LONG.1),
        };
        // (and no longer than others may wait, where a look asks a slow server)
        let ends = late || now - last >= still && (looks >= least || now - last >= LONGEST);
        if ends {
            settle(file, there); // (an append at work is seen then: the cut would wait for it, and take its row)
            // (a program that writes at places of its own can have written into the copy: looked at before the end is looked at for the cut, so that what is
            // appended while the copy is read is seen there)
            if let Some(look) = look {
                if !look.stands(file, written)? {
                    return look.goes(file, written, form.blank());
                }
            }
        }
        meanwhile("cuts");
        // (a program on this host is seen without the server, for which its rows would have to be synced at each look)
        let end = match beside {
            Beside::Here => file.seek(SeekFrom::End(0))?,
            _ => lock::end(file, nfs)?,
        };
        let known = from + came;
        if end < known {
            return Ok(()); // (another program has begun it anew: a cut would make it longer, with zero bytes)
        }
        let more = bytes_at(file, known, end.saturating_sub(known) as usize)?;
        // (and before the first row is moved over the copy: what comes behind its end can be such a program's too)
        if !more.is_empty() && came == 0 {
            if let Some(look) = look {
                if !look.stands(file, written)? {
                    return look.goes(file, written, form.blank());
                }
            }
        }
        if more.is_empty() {
            if ends {
                meanwhile("sure");
                // (On a disk of this host looked at once more: the wait above lets the next append go, and on a busy machine that program can have
                // this one's processor just now, for some milliseconds.)
                if there || file.seek(SeekFrom::End(0))? == known {
                    return done(file, form, stop, &open);
                }
            }
            (looks, quiet) = (looks + 1, now);
            continue;
        }
        came += more.len() as u64;
        open.extend_from_slice(&more);
        let whole = form.lines(&open);
        let mut text = open[..form.whole(&open)].to_vec();
        // (at most as far as what came goes: past that it would be read as more that came, again and again; and line ends where it
        // ends the file, as `#` would hide the row that is appended after a kill. Of a gzip file that went in at once so little is left that what came can
        // go over its own front: the rest of it would be damage, which takes a last line without an end with it. Zero bytes are passed over there)
        let (tail, most) = (form.tail(&text), open.len() + left);
        match text.len() + tail.len() < most {
            _ if form.codec == Some(Codec::Gzip) && left <= PAGE => text.resize(most, 0),
            true => text.extend_from_slice(tail),
            false => text.resize(most, b'\n'),
        }
        written = written.max(stop + text.len() as u64);
        write_at(file, &text, stop)?;
        open.drain(..whole);
        stop += whole as u64;
        if late {
            return done(file, form, stop, &open);
        }
        if form.codec.is_none() && start.elapsed() > LONGEST {
            return pass_over(file, form, stop, left, &open);
        }
        let this = quiet.saturating_duration_since(last);
        (near, gap, pause) = (gap.min(this), this, pause.max(this));
        (last, looks) = (Instant::now(), 0);
    }
}

/// Cut `file` behind `stop` and the line `open` there. Where that is no row yet a comment stands in its place until the file is cut: with what is behind it it
/// would be one.
fn done(file: &File, form: Form, stop: u64, open: &[u8]) -> io::Result<()> {
    let marks = if form.waits() { open.len().min(2) } else { 0 };
    if marks > 0 {
        write_at(file, &[&b"##"[..marks], &open[marks..]].concat(), stop)?;
    }
    set_len(file, stop + open.len() as u64)?;
    if marks > 0 {
        write_at(file, &open[..marks], stop)?;
    }
    Ok(())
}

/// Put what every reader passes over in the place of the `left` bytes of a plain `file` that are to go, behind what stands in front of `line`: in front of the
/// line `open`, whose end is still to come, which goes to the file's end, where it goes on.
fn pass_over(file: &File, form: Form, line: u64, left: usize, open: &[u8]) -> io::Result<()> {
    // It goes to its new place first, and stays where it was until the filler goes over that: a loose file's last line without an end is a row. A line
    // of `left` bytes or more cannot stand in both places at once, and a kill can leave neither whole.
    fill(file, line + left as u64 - 1, &[b"\n", open].concat())?;
    let mut text = vec![b'\n'; left];
    // (lines of a page, as a reader holds one whole, from the first on: what follows goes on the last one that is there)
    let marker = [b"#_rewriting_#", &[form.delimiter][..]].concat();
    let long = |line: &&mut [u8]| line.len() > marker.len();
    for line in text.chunks_mut(PAGE).filter(long) {
        let end = line.len() - 1;
        line[..end].fill(b'#');
        line[..marker.len()].copy_from_slice(&marker);
    }
    write_at(file, &text, line)
}

/// How much of a text [`fill`] writes with one call: a page, and on a share that is mounted `sync` what the mount writes with one (a [`CHUNK`] at most).
/// There each call waits for the server, and page by page a rewrite of 1 MB held the lock 3 to 7 s. Not elsewhere, where the client hands the pages on
/// by itself: a kill within one call of several pages can leave a line made of two, in a job list a job that nobody queued.
#[cfg(target_os = "linux")]
fn piece(file: &File) -> usize {
    let size = match parts::served(file) {
        true => statvfs(file)
            .filter(|fs| fs.f_flag & libc::ST_SYNCHRONOUS != 0)
            .map_or(0, |fs| fs.f_frsize as usize),
        false => 0,
    };
    (size / PAGE * PAGE).clamp(PAGE, CHUNK)
}

/// No share is told elsewhere ([`parts::served`]).
#[cfg(not(target_os = "linux"))]
fn piece(_file: &File) -> usize {
    PAGE
}

/// Write `text` at `at`, its last [`piece`] first. A kill ends a write between two pages: within a piece of several, as a share that is mounted `sync`
/// is written, it can leave the front of it, and so a row of more than a page cut short in the first copy, or over the old content a line made of the
/// pieces of two.
fn fill(file: &File, at: u64, text: &[u8]) -> io::Result<()> {
    let piece = piece(file) as u64;
    let mut end = at + text.len() as u64;
    while end > at {
        let from = ((end - 1) / piece * piece).max(at);
        write_at(file, &text[(from - at) as usize..(end - at) as usize], from)?;
        end = from;
    }
    Ok(())
}

/// Append the first copy to `file`, which was found to end at `now.end`, behind whatever has come there since, which is put into `came` and `stays`.
/// `now.end` is where all ends then, also after an error. `served`: a server keeps the file; `beside`: who appends ([`who_appends`]).
/// Where each piece of `copy` went: from which of its bytes on, and at which place of the file (for [`write_pieces`]).
fn append(
    file: &File,
    now: &mut Ends,
    form: Form,
    copy: &[u8],
    came: &mut Vec<u8>,
    served: bool,
    beside: Beside,
) -> io::Result<Vec<(usize, u64)>> {
    // (a program on this host that was still as [`who_appends`] looked shows by where the file ends)
    if served && beside != Beside::Here && (&*file).seek(SeekFrom::End(0))? <= now.end {
        // An append of an NFS client goes where it last saw the end, over what another host has put there since. So the server makes the file as long first, in one
        // request: what others append from then on comes behind that. What came in front of it, since the last look, stays as far as it can be told from the zero bytes
        // behind it, [`SPARE`] at the most: the copy begins with more than that to pass over, a compressed one behind a member of a line end.
        let front = now.end;
        set_len(file, front + copy.len() as u64)?;
        now.end = front + copy.len() as u64;
        // (an NFS client that has read up to the old end goes by its own page of it until it takes a lock)
        lock::end(file, parts::on_nfs(file))?;
        *came = bytes_at(file, front, SPARE)?;
        let mut n = came.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        let mut lead = 0;
        if let Some(codec) = form.codec {
            lead = memchr::memmem::find(copy, &[0; PAGE]).unwrap_or(0);
            // (a member can end with zero bytes of its own: a gzip one has up to three of its length there)
            let whole = |n: &usize| {
                let items = codec::items(codec, &came[..*n]);
                items.is_ok_and(|all| all.iter().all(|one| matches!(one, codec::Item::Data(_))))
            };
            n = (n..=came.len().min(n + 3)).find(whole).unwrap_or(n);
        }
        came.truncate(n);
        now.stays += n as u64;
        write_at(file, &copy[..lead], now.stays)?;
        write_at(file, &copy[lead + n..], now.stays + lead as u64)?;
        return Ok(vec![(0, front)]);
    }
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
    if served {
        lock::end(file, parts::on_nfs(file))?;
    }
    set(libc::O_APPEND)?;
    let (mut rest, mut pieces) = (copy, Vec::new());
    let done = (|| {
        while !rest.is_empty() {
            let most = rest.len().min(MOST - now.end as usize % PAGE);
            // (the one `writev` of a rewrite, by which tests tell it from what goes into the trial's file)
            let n = match (&*file).write_vectored(&[IoSlice::new(&rest[..most])]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                n => n?,
            };
            let ends = (&*file).stream_position()?;
            let at = ends.checked_sub(n as u64).filter(|at| *at >= now.end);
            let at = at.ok_or_else(|| io::Error::other("another program cut the file"))?;
            #[cfg(test)]
            tests::made(tests::Made::Wrote(at, rest[..n].to_vec()));
            came.extend(bytes_at(file, now.end, (at - now.end) as usize)?);
            if rest.len() == copy.len() {
                now.stays = at;
            }
            pieces.push((copy.len() - rest.len(), at));
            now.end = ends;
            rest = &rest[n..];
        }
        Ok(())
    })();
    set(0).and(done)?;
    Ok(pieces)
}

/// Write `copy` from its byte `from` on over where [`append`] put it; `back`: its last piece first ([`fill`]).
fn write_pieces(
    file: &File,
    pieces: &[(usize, u64)],
    copy: &[u8],
    from: usize,
    back: bool,
) -> io::Result<()> {
    let mut order: Vec<usize> = (0..pieces.len()).collect();
    if back {
        order.reverse();
    }
    for n in order {
        let (begins, at) = pieces[n];
        let ends = pieces.get(n + 1).map_or(copy.len(), |next| next.0);
        let first = begins.max(from);
        if first < ends {
            let (text, at) = (&copy[first..ends], at + (first - begins) as u64);
            match back {
                true => fill(file, at, text)?,
                false => write_at(file, text, at)?,
            }
        }
    }
    Ok(())
}

/// What `file` holds from `at` on, what other hosts have appended too ([`lock::end`]).
fn behind(file: &File, at: u64) -> io::Result<Vec<u8>> {
    let more = lock::end(file, parts::on_nfs(file))?.saturating_sub(at);
    bytes_at(file, at, more as usize)
}

/// The `len` bytes of `file` at `at`, or as many as there are.
pub(crate) fn bytes_at(file: &File, at: u64, len: usize) -> io::Result<Vec<u8>> {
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

/// [`write_at`], which moves `end` to as far as it gets, whatever stops it: what others append comes right behind that, and [`Ends::back`] has to
/// keep it.
fn write_on(file: &File, bytes: &[u8], at: u64, end: &mut u64) -> io::Result<()> {
    #[cfg(test)]
    tests::made(tests::Made::Wrote(at, bytes.to_vec()));
    let mut done = 0;
    while done < bytes.len() {
        match file.write_at(&bytes[done..], at + done as u64) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        *end = (*end).max(at + done as u64);
    }
    Ok(())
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
/// shows. (The figure first: a trial that has to fail takes the last room there is from the others.) `again`: what goes over the old content, where
/// that takes new room too. The error says how much is asked for, as `df` can show enough for the content once.
fn room(file: &File, path: &Path, end: u64, data: &[&[u8]], again: &[u8]) -> io::Result<()> {
    let len: u64 = data.iter().map(|d| d.len() as u64).sum();
    if end + len > limit() {
        return Err(io::Error::from_raw_os_error(libc::EFBIG));
    }
    let full = |e: io::Error| {
        // (a block more than that has to be free: [`surely_free`])
        #[allow(clippy::unnecessary_cast)] // (narrower on some systems)
        let block = statvfs(file).map_or(0, |fs| fs.f_frsize as u64);
        let most = (len + again.len() as u64 + block).div_ceil(1000);
        let why = format!("{e}: nothing was changed; it takes {most} kB of free room");
        io::Error::new(e.kind(), why)
    };
    figure(file, len + again.len() as u64).map_err(full)?;
    if parts::overwrites(file) {
        return Ok(());
    }
    // (the trial's file is no longer than this process may make one: the store needs none so long)
    let most = usize::try_from(limit() - len).unwrap_or(usize::MAX);
    let again = &again[..again.len().min(most)];
    // (None: no more is known than the figure says)
    trial(file, path, &[data, &[again]].concat())
        .unwrap_or(Ok(()))
        .map_err(full)
}

/// What the file system of `file` says of itself (`fstatvfs`), where it answers.
fn statvfs(file: &File) -> Option<libc::statvfs> {
    // SAFETY: an all-zero statvfs is valid, and fstatvfs only writes to it.
    let mut fs: libc::statvfs = unsafe { std::mem::zeroed() };
    let asked = unsafe { libc::fstatvfs(file.as_raw_fd(), &mut fs) };
    (asked == 0).then_some(fs)
}

/// An error where the file system's own figure has no room for `len` bytes more.
fn figure(file: &File, len: u64) -> io::Result<()> {
    // (some network and FUSE file systems count nothing)
    let Some(fs) = statvfs(file).filter(|fs| fs.f_blocks > 0) else {
        return Ok(());
    };
    // (root has the blocks too that ext4 keeps back for it: its nightly scrub is what makes room again)
    let blocks = match unsafe { libc::geteuid() } {
        0 => fs.f_bfree,
        _ => fs.f_bavail,
    };
    #[allow(clippy::unnecessary_cast)] // (narrower on some systems)
    let free = surely_free(blocks as u64, fs.f_frsize as u64);
    if free < len {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    }
    Ok(())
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
        match_owner(&new, file); // (whose quota it counts for; only root may give a file away)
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
    use io::ErrorKind::{FileTooLarge, QuotaExceeded, StorageFull};
    matches!(e.kind(), FileTooLarge | StorageFull | QuotaExceeded)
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
        /// What [`drawn`] gives in this thread.
        pub(super) static DRAWN: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
        /// How often this thread made a first copy.
        pub(super) static COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
            Made::Cut(size) => state.resize(*size as usize, 0), // (on a share it can make the file longer)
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
            // (what `>>` appends next is a line of its own, or stands behind zero bytes on a share, which every reader passes over in front of a row)
            let end = state.last().is_none_or(|b| [b'\n', 0].contains(b));
            // (as it began, its last line can be open: the byte that waits for an append at work changes nothing; and so it is once it is cut)
            let cut = state.len() == new.len() && !new.ends_with(b"\n");
            let any = cut || !plain || state == new || state == begun;
            assert!(end || any, "{what}: kill {n}");
            (n, last) = (n + 1, state);
        });
        assert!(last == new, "{what}: each write was seen");
        if what.contains("no power cut") {
            return; // (a page can hold a piece of a long one, or what takes a rule off for all the others)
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
                ("long rows, no power cut", long.clone()),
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
    fn a_killed_scrub_of_a_table_brings_no_deleted_key_back_nor_a_second_header() {
        // The deletions stand behind where the new content ends. In a compressed table the first of them was line 1 while the new content went over the old one: a key alone, so that the
        // file read as one of a single column, where each deleted key is a row. And line 1 was in the first copy, a row to who is given it as the header.
        let rows = set_again(900, 900, "", "");
        let gone: String = (100..140).map(|i| format!("key{i}\n")).collect();
        for name in ["t.tsv", "s.tsvz"].into_iter().flat_map(names) {
            let dir = tempfile::tempdir().unwrap();
            let (p, r) = (dir.path().join(&name), dir.path().join(format!("r{name}")));
            let mut begun = held(&name, &("id\ta\tb\n".to_string() + &rows), false);
            begun.extend(held(&name, &gone, true));
            std::fs::write(&p, &begun).unwrap();
            let made = recorded(|| drop(scrub(&p, &Options::default()).unwrap()));
            assert!(made.len() > 5, "{name}: not in one page");
            let mut n = 0;
            kills(&begun, &made, &mut |state| {
                let got = read(&r, &r, &state);
                assert!(!got.contains_key("key100"), "{name}: kill {n}");
                if let Some(codec) = crate::name::split_codec(&name)
                    .1
                    .filter(|_| name.starts_with('t'))
                {
                    let text = codec::items(codec, &state).unwrap();
                    let text: Vec<u8> = text
                        .iter()
                        .filter_map(|item| match item {
                            codec::Item::Data(data) => Some(&data[..]),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .concat();
                    let headers = text
                        .split_inclusive(|&b| b == b'\n')
                        .filter(|line| *line == b"id\ta\tb\n")
                        .count();
                    assert_eq!(headers, 1, "{name}: kill {n}");
                }
                n += 1;
            });
        }
    }

    #[test]
    fn a_killed_scrub_of_a_compressed_store_keeps_the_rules() {
        // The member in front of the first copy takes all rules off and sets them again: a kill that ends the copy there left a store without its defaults.
        let rows = set_again(900, 900, "", "");
        let first = "#_defaults_#\td1\td2\n#_fill_empty_with_default_#\ttrue\n";
        for name in names("s.tsvz").into_iter().filter(|n| *n != "s.tsvz") {
            let dir = tempfile::tempdir().unwrap();
            let (p, r) = (dir.path().join(&name), dir.path().join(format!("r{name}")));
            let mut begun = held(&name, &(first.to_string() + &rows), false);
            begun.extend(held(&name, "key1\nkey2\n", true));
            std::fs::write(&p, &begun).unwrap();
            let made = recorded(|| drop(scrub(&p, &Options::default()).unwrap()));
            let (late, mut n) = (held(&name, "late\t\tz\n", false), 0);
            kills(&begun, &made, &mut |state| {
                let got = read(&r, &r, &[&state[..], &late].concat());
                // (a member that a kill cut short can take the row behind it along)
                let late = got.get("late").map(|row| row[0].as_str());
                assert!(
                    late.is_none_or(|late| late == "d1"),
                    "{name}: kill {n}: {late:?}"
                );
                n += 1;
            });
        }
    }

    /// What a strict reader (TSVZ.py's library read) reads of a loose table of `cells` columns: a row of fewer is nothing to it, a key alone is a deletion.
    fn strict_reads(
        codec: Option<crate::name::Codec>,
        bytes: &[u8],
        cells: usize,
    ) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let text = match codec {
            None => bytes.to_vec(),
            Some(codec) => codec::items(codec, bytes)
                .unwrap()
                .into_iter()
                .filter_map(|item| match item {
                    codec::Item::Data(data) => Some(data.into_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .concat(),
        };
        let mut rows = BTreeMap::new();
        for line in text.split(|&b| b == b'\n') {
            let line = &line[line.iter().take_while(|&&b| b == 0).count()..];
            let count = line.split(|&b| b == b'\t').count();
            let key = line.split(|&b| b == b'\t').next().unwrap_or_default();
            if key.is_empty() || line.starts_with(b"#") {
                continue;
            } else if count == 1 {
                rows.remove(key);
            } else if count == cells {
                rows.insert(key.to_vec(), line.to_vec());
            }
        }
        rows
    }

    #[test]
    fn a_killed_scrub_of_a_table_keeps_the_rows_a_strict_reader_reads() {
        // A narrower row is no row to a strict reader, so the wider one before it stays; and the first copy has it too, as a comment until it is whole (a plain one),
        // or written from its end on (a compressed one), as a kill that ends it between the two would else make the older one count.
        let mut text = "id\ta\tb\n".to_string();
        text += &(0..600)
            .map(|i| format!("job{i}\tqueued\t{i}\n"))
            .collect::<String>();
        text += &(0..600)
            .step_by(3)
            .map(|i| format!("job{i}\tdone\n"))
            .collect::<String>();
        text += &(1..600)
            .step_by(9)
            .map(|i| format!("job{i}\n"))
            .collect::<String>();
        for name in names("t.tsv") {
            let codec = crate::name::split_codec(&name).1;
            let dir = tempfile::tempdir().unwrap();
            let (p, r) = (dir.path().join(&name), dir.path().join(format!("r{name}")));
            let begun = held(&name, &text, false);
            std::fs::write(&p, &begun).unwrap();
            let (rows, strict) = (read(&p, &p, &begun), strict_reads(codec, &begun, 3));
            let made = recorded(|| drop(scrub(&p, &Options::default()).unwrap()));
            assert!(made.len() > 4, "{name}");
            let mut n = 0;
            kills(&begun, &made, &mut |state| {
                assert!(read(&r, &r, &state) == rows, "{name}: kill {n}");
                let got = strict_reads(codec, &state, 3);
                assert!(
                    got == strict,
                    "{name}: kill {n}: {} rows of {}",
                    got.len(),
                    strict.len()
                );
                n += 1;
            });
        }
    }

    #[test]
    fn what_comes_during_the_last_look_is_added_to_the_copy_that_is_there() {
        // Rows that are new, set again, deleted or longer than a page, to keys that the copy has: every kill state reads as with them. (A copy made anew for them took
        // 0.3 s for a million rows, and what came meanwhile read as old, after a kill for good.)
        let rows: String = (0..900).map(|i| format!("k{i}\tv{i}\n")).collect();
        let text = rows.clone() + &rows.replace("\tv", "\tw");
        let came = format!(
            "new\t1\nk3\tagain\nk5\nk7\t{}\nk3\tlast\n",
            "x".repeat(2 * PAGE)
        );
        for (name, made_anew) in [("s.tsvz", 1), ("s.tsv", 1)] {
            let dir = tempfile::tempdir().unwrap();
            let (p, r) = (dir.path().join(name), dir.path().join(format!("r{name}")));
            std::fs::write(&p, &text).unwrap();
            let (file, with) = (p.clone(), came.clone());
            let mut once = true;
            crate::write::another_program(move |at| {
                if at == "tried" && std::mem::take(&mut once) {
                    appends(&file, with.as_bytes());
                }
            });
            let begun = [text.as_bytes(), came.as_bytes()].concat();
            let expected = read(&r, &r, &begun);
            COPIES.with(|n| n.set(0));
            let made = recorded(|| drop(scrub(&p, &Options::default()).unwrap()));
            crate::write::another_program(|_| ());
            assert_eq!(COPIES.with(|n| n.get()), made_anew, "{name}");
            let mut n = 0;
            kills(&begun, &made, &mut |state| {
                assert!(read(&r, &r, &state) == expected, "{name}: kill {n}");
                n += 1;
            });
        }
    }

    #[test]
    fn a_look_asked_again_reads_one_page_of_the_copy() {
        // (a look at all of a large copy each time takes longer than the pauses of a program that appends: the cut was never made beside one)
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let copy = vec![b'a'; 3 * PAGE];
        std::fs::write(&p, &copy).unwrap();
        let file = File::options().read(true).write(true).open(&p).unwrap();
        let look = Look::of(0, 0, &copy);
        assert!(look.stands(&file, 0).unwrap());
        write_at(&file, b"b", 2 * PAGE as u64).unwrap();
        assert!(look.stands(&file, 0).unwrap());
        write_at(&file, b"b", 0).unwrap();
        assert!(!look.stands(&file, 0).unwrap());
    }

    #[test]
    fn a_row_appended_as_the_first_copy_is_looked_at_stays() {
        // The copy is read whole before the cut: what `>>` appends meanwhile is not cut off.
        // (a share, where the cut asks for the end once and no more)
        parts::ON_NFS.with(|on| on.set(true));
        let rows: String = (0..3000).map(|i| format!("k{i}\tv{i}\n")).collect();
        let text = rows.clone() + &rows.replace("\tv", "\tw");
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, &text).unwrap();
        let (file, mut once) = (p.clone(), true);
        crate::write::another_program(move |at| {
            if at == "looks" && std::mem::take(&mut once) {
                appends(&file, b"zz\t1\n");
            }
        });
        scrub(&p, &Options::default()).unwrap();
        crate::write::another_program(|_| ());
        assert!(std::fs::read_to_string(&p).unwrap().ends_with("zz\t1\n"));
        parts::ON_NFS.with(|on| on.set(false));
    }

    #[test]
    fn a_clear_beside_the_beginning_of_a_line_of_more_than_a_page_keeps_that() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let half = format!("b\t{}", "x".repeat(5000));
        std::fs::write(&p, format!("a\t1\n{half}")).unwrap();
        let _writer = File::options().append(true).open(&p).unwrap();
        clear(&p, &Options::default()).unwrap();
        assert!(std::fs::read_to_string(&p).unwrap() == half);
    }

    #[test]
    fn a_power_cut_at_the_cut_in_front_of_a_long_open_line_brings_back_no_old_row() {
        // What stands in the place of that line has to be on the disk before the file is cut behind it: else rows of the old content end the file.
        let text = set_again(60, 350, "", "") + "key5\t" + &"new,".repeat(500);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let act = || drop(scrub(&p, &Options::default()).unwrap());
        cut_everywhere(&p, &p, text.as_bytes(), act, "s.tsvz: a long open line");
    }

    #[test]
    fn the_beginning_of_a_line_is_no_row_while_the_file_is_cut_and_goes_first() {
        // The place of the first copy, which comes right behind it, gives it an end: `k77` cut short was a row until the cut, and for good after a kill.
        let old = set_again(60, 350, "", "");
        for (begun, came) in [
            ("", "k77\tnew val"),
            ("k", "77\tnew val"),
            ("k77\tn", "ew val"),
        ] {
            for step in ["tried", "looked", "places"] {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join("s.tsvz");
                std::fs::write(&p, old.clone() + begun).unwrap();
                let (file, mut comes) = (p.clone(), true);
                crate::write::another_program(move |at| {
                    if at == step && std::mem::take(&mut comes) {
                        appends(&file, came.as_bytes());
                    }
                    if ["written", "cuts", "sure"].contains(&at) {
                        let store = Store::open(&file, Options::default()).unwrap();
                        assert!(store.iter().all(|(key, _)| key.starts_with("key")), "{at}");
                    }
                });
                scrub(&p, &Options::default()).unwrap();
                crate::write::another_program(|_| ());
                appends(&p, b"ue\n");
                let text = std::fs::read_to_string(&p).unwrap();
                assert!(text.ends_with("\nk77\tnew value\n"), "{begun:?} {step}");
            }
        }
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_killed_pop_keeps_the_job_whose_line_end_is_still_to_come() {
        // A program that writes the line end first (`printf '\njob' >> list`) leaves its newest job without one. That job was not in the first copy, and a kill
        // while the new content went over the old one lost it; in a compressed list it was there, but without an end, and zero bytes behind it.
        let jobs: Vec<String> = (0..2000).map(|i| format!("j{i}")).collect();
        for name in names("jobs.tsv") {
            let plain = name == "jobs.tsv";
            let steps = [
                ("sized", 1, &jobs[..]), // (of a plain list alone)
                // (of a compressed one alone: the pages of a plain copy end within lines where a job comes in just these instants, and a kill would have to come in them too)
                ("looked", 1, &jobs),
                ("places", 1, &jobs),
                ("cuts", 2, &jobs),
                ("cuts", 2, &jobs[..300]),
            ];
            for (step, comes, jobs) in steps {
                if step != "cuts" && plain != (step == "sized") {
                    continue;
                }
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(&name);
                // (the last two of them came so too, each in a member of its own: 26 bytes are left of the small .gz list then, and one that comes has 27)
                let (old, two) = jobs.split_at(jobs.len() - 2);
                let mut begun = held(&name, &old.join("\n"), false);
                for job in two {
                    begun.extend(held(&name, &format!("\n{job}"), false));
                }
                std::fs::write(&p, &begun).unwrap();
                let late = (1..=comes).map(|i| held(&name, &format!("\nlater{i}"), false));
                let late: Vec<Vec<u8>> = late.collect();
                let (file, mut come) = (p.clone(), late.clone().into_iter());
                crate::write::another_program(move |at| {
                    if at == step {
                        come.next().into_iter().for_each(|row| appends(&file, &row));
                    }
                });
                let made = recorded(|| {
                    let mut keys = |_| Ok(vec!["j0".to_string()]);
                    let none = &mut false;
                    let done =
                        crate::maint::take_out(&p, &Options::default(), none, &mut keys, &|_| ());
                    done.unwrap();
                });
                crate::write::another_program(|_| ());
                // (from where the last of them came; the cut writes it once more, further up)
                let last = |one: &Made| matches!(one, Made::Wrote(_, b) if late.last() == Some(b));
                let from = made.iter().position(last).unwrap() + 1;
                let mut state = begun;
                for one in &made[..from] {
                    if let Made::Wrote(_, bytes) = one {
                        state = after(&state, one, bytes.len());
                    }
                }
                let late = (1..=comes).map(|i| format!("later{i}"));
                let all = jobs[1..].iter().cloned().chain(late);
                let all: std::collections::BTreeSet<String> = all.collect();
                let (r, mut n) = (dir.path().join(format!("r{name}")), 0);
                kills(&state, &made[from..], &mut |state| {
                    let mut got: std::collections::BTreeSet<String> =
                        read(&r, &r, &state).into_keys().collect();
                    got.remove("j0");
                    // (a kill can leave one job too many in a compressed list: `later1j1`)
                    assert!(
                        got == all || !plain && all.is_subset(&got),
                        "{name}: {step}: kill {n}"
                    );
                    n += 1;
                });
            }
        }
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_killed_pop_keeps_the_last_job_of_a_list_whose_last_line_has_no_end() {
        // It stood in the first copy as an empty line alone, and what was left of the old list behind it took it along.
        let gone = format!("j0{}", "x".repeat(500));
        for name in names("jobs.tsv") {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(&name);
            let begun = held(&name, &format!("{gone}\nj1"), false);
            std::fs::write(&p, &begun).unwrap();
            let made = recorded(|| {
                let mut keys = |_| Ok(vec![gone.clone()]);
                crate::maint::take_out(&p, &Options::default(), &mut false, &mut keys, &|_| ())
                    .unwrap();
            });
            let (r, mut n) = (dir.path().join(format!("r{name}")), 0);
            kills(&begun, &made, &mut |state| {
                assert!(read(&r, &r, &state).contains_key("j1"), "{name}: kill {n}");
                n += 1;
            });
        }
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_killed_pop_keeps_a_job_that_is_written_in_two_writes_as_one() {
        // One before the `pop` looks behind what it read, one between that look and the place of the copy: no piece of it is a job of its own there.
        let jobs: Vec<String> = (0..2000).map(|i| format!("j{i}")).collect();
        let begun = jobs.join("\n") + "\n";
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv");
        std::fs::write(&p, &begun).unwrap();
        let file = p.clone();
        crate::write::another_program(move |at| match at {
            "tried" => appends(&file, b"la"),
            "looked" => appends(&file, b"te\n"),
            _ => {}
        });
        let made = recorded(|| {
            let mut keys = |_| Ok(vec!["j0".to_string()]);
            crate::maint::take_out(&p, &Options::default(), &mut false, &mut keys, &|_| ())
                .unwrap();
        });
        crate::write::another_program(|_| ());
        let rest = |one: &Made| matches!(one, Made::Wrote(_, b) if b == b"te\n");
        let from = made.iter().position(rest).unwrap() + 1;
        let state = begun + "late\n";
        let all = jobs[1..].iter().cloned().chain(["late".to_string()]);
        let all: std::collections::BTreeSet<String> = all.collect();
        let (r, mut n) = (dir.path().join("r.tsv"), 0);
        kills(state.as_bytes(), &made[from..], &mut |state| {
            let mut got: std::collections::BTreeSet<String> =
                read(&r, &r, &state).into_keys().collect();
            got.remove("j0");
            assert!(got == all, "kill {n}");
            n += 1;
        });
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_killed_pop_keeps_the_whole_jobs_where_the_unfinished_one_has_no_room() {
        // Both come between the look behind what was read and the place of the copy. The last has no end yet, and is too long for the place: the one before it is in the copy all the same.
        let jobs: Vec<String> = (0..2000).map(|i| format!("j{i}")).collect();
        let begun = jobs.join("\n") + "\n";
        let (a, b) = ("a".repeat(5000), "b".repeat(9000));
        let both = format!("{a}\n{b}");
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jobs.tsv");
        std::fs::write(&p, &begun).unwrap();
        let (file, two) = (p.clone(), both.clone());
        crate::write::another_program(move |at| {
            if at == "tried" {
                appends(&file, two.as_bytes());
            }
        });
        let made = recorded(|| {
            let mut keys = |_| Ok(vec!["j0".to_string()]);
            crate::maint::take_out(&p, &Options::default(), &mut false, &mut keys, &|_| ())
                .unwrap();
        });
        crate::write::another_program(|_| ());
        let theirs = |one: &Made| matches!(one, Made::Wrote(_, w) if w.len() == both.len());
        let from = made.iter().position(theirs).unwrap() + 1;
        let state = begun + &both;
        let (r, mut n) = (dir.path().join("r.tsv"), 0);
        kills(state.as_bytes(), &made[from..], &mut |state| {
            assert!(read(&r, &r, &state).contains_key(&a), "kill {n}");
            n += 1;
        });
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_killed_pop_cuts_no_job_of_more_than_a_page_short() {
        // The copy is written from the front on, and a last line without its end is a job in a list. Nor does the job that `echo JOB >>` brings then go on such a one.
        let job = |i: usize| format!("j{i}") + &"x".repeat([5, 5000, 9000, 40, 4095, 4096][i]);
        for on_nfs in [false, true] {
            parts::ON_NFS.with(|on| on.set(on_nfs));
            let dir = tempfile::tempdir().unwrap();
            let (p, r) = (dir.path().join("jobs.tsv"), dir.path().join("r.tsv"));
            let jobs: Vec<String> = (0..6).map(job).collect();
            let begun = jobs.join("\n") + "\n";
            std::fs::write(&p, &begun).unwrap();
            let made = recorded(|| {
                let mut keys = |_| Ok(vec![job(0)]);
                crate::maint::take_out(&p, &Options::default(), &mut false, &mut keys, &|_| ())
                    .unwrap();
            });
            let mut n = 0;
            kills(begun.as_bytes(), &made, &mut |state| {
                let mut got = read(&r, &r, &[&state[..], b"next\n"].concat());
                assert!(got.remove("next").is_some(), "kill {n}");
                assert!(
                    jobs[1..].iter().all(|job| got.contains_key(job)),
                    "kill {n}"
                );
                assert!(got.keys().all(|job| jobs.contains(job)), "kill {n}");
                n += 1;
            });
            parts::ON_NFS.with(|on| on.set(false));
        }
    }

    #[test]
    fn a_row_that_goes_on_into_the_next_write_on_a_share_is_no_line_of_its_own_before_that() {
        // There the copy is written from its last piece on: what is there then of a row that begins in front of that would be a row nobody wrote.
        let long = set_again(9, 60, "", "").replace(',', &"77,".repeat(900));
        parts::ON_NFS.with(|on| on.set(true));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsvz");
        let begun = held("s.tsvz", &long, false);
        let act = || drop(scrub(&p, &Options::default()).unwrap());
        cut_everywhere(&p, &p, &begun, act, "s.tsvz: long rows, no power cut");
        parts::ON_NFS.with(|on| on.set(false));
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
                new.add(&set);
                over(
                    &opened(&p),
                    &p,
                    begun.clone(),
                    new,
                    true,
                    Beside::Nobody,
                    &mut false,
                )
                .unwrap();
            };
            cut_everywhere(&p, &p, &begun, act, &format!("{name}: no power cut"));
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
            over(
                &opened(&p),
                &p,
                old.into(),
                new,
                true,
                Beside::Nobody,
                &mut false,
            )
            .unwrap();
            for p in [p, other] {
                let read = read(&p, &p, &std::fs::read(&p).unwrap());
                assert_eq!(read.len(), 900, "{p:?}");
                assert_eq!(read["k1"], ["7"], "{p:?}");
            }
        }
    }

    #[test]
    #[cfg(feature = "cli")]
    fn a_row_appended_behind_a_killed_scrub_is_not_joined_to_a_long_line() {
        // A kill can end the first copy within a line of more than a page, and what `>>` appends next would be the end of that line.
        let dir = tempfile::tempdir().unwrap();
        let (p, r) = (dir.path().join("s.tsvz"), dir.path().join("r.tsvz"));
        let long = "x".repeat(3 * PAGE);
        let begun = format!("a\t0\nbig\t{long}\na\t1\n");
        std::fs::write(&p, &begun).unwrap();
        let made = recorded(|| drop(scrub(&p, &Options::default()).unwrap()));
        kills(begun.as_bytes(), &made, &mut |state| {
            let rows = read(&r, &r, &[&state[..], b"zz\tlate\n"].concat());
            assert_eq!(rows.get("zz").map(|row| &row[0][..]), Some("late"));
            assert_eq!(rows.get("big").map(|row| &row[0][..]), Some(&long[..]));
        });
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
            half: None,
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
                    over(
                        &opened(&p),
                        &p,
                        old.into(),
                        new,
                        true,
                        Beside::Nobody,
                        &mut false,
                    )
                    .unwrap();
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
        // On a network mount the place is made from its last page on, as an append of another host is not seen there.
        for (name, grows, served) in names("s.tsvz").iter().flat_map(|name| {
            let ways = [(false, false), (true, false), (false, true), (true, true)];
            ways.map(|(grows, served)| (name, grows, served))
        }) {
            parts::ON_NFS.with(|on| on.set(served));
            // (the new content of one of several parts can be longer than the old one)
            let kept = if grows { 300 } else { 900 };
            let begun = match grows {
                true => held(name, &rows[..rows.find("k300\t").unwrap()], false),
                false => held(name, &old, false),
            };
            // (with the last one the first of them ends where a page does, behind which the copy begins then)
            let page = PAGE + (PAGE - (begun.len() + "k1\t\nk2\n".len() + 1) % PAGE) % PAGE;
            let lens = [1, 60, 2100, 4076, 4087, 5000, 9000, page];
            for len in lens.into_iter().skip(if served { 5 } else { 0 }) {
                let what = format!("{name} {grows} {served} {len}");
                let dir = tempfile::tempdir().unwrap();
                let (p, killed) = (dir.path().join(name), dir.path().join(format!("k{name}")));
                std::fs::write(&p, &begun).unwrap();
                let long = "v".repeat(len);
                let late = [
                    ("tried", format!("k1\t{long}\nk2\n")),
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
                        Beside::Nobody,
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
                let most =
                    begun.len() + left.len() + 2 * whole[left.len()..].len() + 4 * PAGE + SPARE;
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
                        piece || name != "s.tsvz" || len > PAGE || state.ends_with(b"\n"),
                        "{what}"
                    );
                    let read = read(&killed, &killed, &state);
                    let value = |i: usize| read.get(&format!("k{i}")).map(|row| &row[0][..]);
                    let same = |i| value(i) == Some(&(i * 7).to_string());
                    assert!((0..kept).all(|i| (1..5).contains(&i) || same(i)), "{what}");
                    for (n, new) in [&long[..], "w"].into_iter().enumerate() {
                        let [set, gone] = [1, 2].map(|i| i + 2 * n);
                        let came = [value(set) == Some(new), value(gone).is_none()];
                        // (in a compressed one the rows before them in the copy are there first)
                        let stays = there[n] && (n > 0 || name == "s.tsvz");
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
            assert!(killed.len() > 1, "{name}");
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
                    // (nor do the rows of a loose file keep their order where a piece of the copy is there)
                    let same = name != "s.tsvz"; // (in a compressed store an empty line and zero bytes can stay behind them)
                    let rows = |bytes: &[u8]| read(&p, &p, bytes);
                    if same {
                        assert_eq!(rows(&left), rows(&done), "{name}: kill {n}");
                        continue;
                    }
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

    /// Cut a file beside a program that appends `row` at each `step` of it for whose number `comes` is true: how many do, all of which stay, and
    /// whether it was cut. (Else what is left is under one line, behind their whole lines and in front of one whose end is still to come.)
    fn cut_beside(
        step: &'static str,
        row: &str,
        beside: Beside,
        mut comes: impl FnMut(usize) -> bool + 'static,
    ) -> (usize, bool) {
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
        cut(
            &opened(&p),
            strict("s.tsvz", "").form,
            4,
            Vec::new(),
            100,
            beside,
            None,
        )
        .unwrap();
        crate::write::another_program(|_| ());
        let left = std::fs::read_to_string(&p).unwrap();
        let rows = row.repeat(count.get());
        let passed = "#_rewriting_#\t".to_string() + &"#".repeat(81) + "\n";
        let cut = left == "a\t1\n".to_string() + &rows;
        let (whole, open) = rows.split_at(rows.rfind('\n').map_or(0, |i| i + 1));
        assert!(
            cut || left == format!("a\t1\n{whole}{passed}{open}"),
            "{left:?}"
        );
        (count.get(), cut)
    }

    /// Whether `act` says so once at least: where a time counts, a busy machine can stop this process for longer than that.
    fn once_in_ten(mut act: impl FnMut() -> bool) -> bool {
        (0..10).any(|_| act())
    }

    /// Says when a row is due of a program that appends one every `gap`, `most` in all, from the second time on that it is asked.
    fn every(gap: Duration, most: usize) -> impl FnMut(usize) -> bool {
        let (mut last, mut rows) = (None::<Instant>, 0);
        move |_| {
            let last = last.get_or_insert_with(Instant::now);
            let due = rows < most && last.elapsed() >= gap;
            if due {
                (*last, rows) = (Instant::now(), rows + 1);
            }
            due
        }
    }

    #[test]
    fn a_cut_comes_in_the_middle_of_a_pause_of_the_program_that_appends() {
        // (whatever number is drawn)
        for drawn in [2.0, 3.0, 4.0] {
            DRAWN.with(|d| d.set(Some(drawn)));
            // A row at each second look: none of them is far from the next, and it is cut once they end.
            assert!(once_in_ten(|| {
                cut_beside("cuts", "w\t1\n", Beside::Nobody, |look| {
                    look % 2 == 1 && look < 40
                }) == (20, true)
            }));
            // Rows that come one every so often: behind the first, as that came as long after nothing, and not anywhere before the next. (The rows go by
            // looks, not by a clock, which a slow machine outruns: ten looks are more than half of the fifteen in front of the first row.)
            assert!(once_in_ten(|| {
                let looked = std::rc::Rc::new(std::cell::Cell::new(0));
                let at = looked.clone();
                let slow = move |look| {
                    at.set(look);
                    std::thread::sleep(Duration::from_micros(200));
                    look % 100 == 15 && look < 900
                };
                // (ten looks behind the row at the least, though a part of its pause is over before)
                cut_beside("cuts", "w\t1\n", Beside::Some, slow) == (1, true)
                    && looked.get() > 15 + SHORT.1 as usize
            }));
            // A pause of 400 ms is not waited for in part, 100 ms at the least: never longer than where none is known, 4 ms at the most. (On a busy machine
            // these take as long as it keeps this process from its processor, 20 ms and more for each time: a limit of 10 ms failed in ten tries of ten.)
            assert!(once_in_ten(|| {
                let held = std::rc::Rc::new(std::cell::Cell::new(Duration::MAX));
                let (since, mut last) = (held.clone(), None::<Instant>);
                let comes = move |look| {
                    since.set(last.map_or(Duration::MAX, |last| last.elapsed()));
                    if look == 2 {
                        std::thread::sleep(Duration::from_millis(400));
                    }
                    let row = look == 1 || look == 4; // (a look between them finds the pause)
                    if row {
                        last = Some(Instant::now());
                    }
                    row
                };
                cut_beside("cuts", "w\t1\n", Beside::Some, comes) == (2, true)
                    && held.get() < LONG.0 * 80
            }));
            // Two at a time, as two `echo >>` of a script: not between the two, though the first came after a pause.
            assert!(once_in_ten(|| {
                let twos = |look| {
                    if look <= 15 {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    look == 15 || look == 95
                };
                cut_beside("cuts", "w\t1\n", Beside::Some, twos) == (2, true)
            }));
            // One that is at work as the pause ends is in the file once it has been waited for.
            assert!(once_in_ten(|| {
                cut_beside("settles", "w\t1\n", Beside::Nobody, |wait| wait < 4) == (3, true)
            }));
            // One that has appended since the file was read, and does so no more, or waits for the lock: none is seen, and it is cut all the same.
            assert!(once_in_ten(|| {
                let start = Instant::now();
                let done = cut_beside("cuts", "w\t1\n", Beside::Some, |_| false);
                let took = start.elapsed();
                done == (0, true) && took > LONG.0.mul_f64(drawn) && took < LONGEST
            }));
            // A stall of this process beside a program that goes on is no pause of that one.
            assert!(once_in_ten(|| {
                let (mut stalled, mut comes) = (None::<Instant>, true);
                let stalls = move |look| {
                    if look == 10 {
                        std::thread::sleep(LONG.0 * 2);
                        stalled = Some(Instant::now());
                    }
                    let later = |at: Instant| at.elapsed() > LONG.0 * 3 / 2;
                    look <= 10 || stalled.is_some_and(later) && std::mem::take(&mut comes)
                };
                cut_beside("cuts", "w\t1\n", Beside::Nobody, stalls) == (11, true)
            }));
        }
        DRAWN.with(|d| d.set(None));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_loose_files_cut_waits_a_tenth_as_long_as_a_stores() {
        // (A shell that appends to a plain list has it open for microseconds. So too where no lease is had, as of another user's file.)
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.tsv");
        let took = |leases: bool, strict: bool| {
            std::fs::write(&p, "a\n".to_string() + &"\n".repeat(96)).unwrap();
            let (_open, file) = (File::open(&p).unwrap(), opened(&p));
            parts::LEASES.with(|l| l.set(leases));
            let form = Form {
                codec: None,
                strict,
                delimiter: b'\t',
            };
            let start = Instant::now();
            cut(&file, form, 2, Vec::new(), 98, Beside::Some, None).unwrap();
            start.elapsed()
        };
        DRAWN.with(|d| d.set(Some(4.0)));
        parts::LEASES.with(|leases| leases.set(true));
        if parts::local(&tempfile::tempfile().unwrap()) {
            assert!(once_in_ten(|| took(true, false) < LONG.0 * 2));
            assert!(once_in_ten(|| took(false, false) < LONG.0 * 2));
            assert!(took(true, true) >= LONG.0 * 2);
        }
        parts::LEASES.with(|leases| leases.set(false));
        DRAWN.with(|d| d.set(None));
    }

    #[test]
    fn beside_single_rows_the_cut_goes_by_their_usual_pause_and_not_by_the_longest() {
        // One pause of 1.6 ms before many of 0.4 ms: a quarter to a half of it was over just as each next row was due. (On a busy machine few tries are fast enough.)
        for drawn in [2.0, 3.0, 4.0] {
            DRAWN.with(|d| d.set(Some(drawn)));
            assert!((0..100).any(|_| {
                let (mut last, mut rows) = (None::<Instant>, 0);
                let comes = move |_| {
                    let last = last.get_or_insert_with(Instant::now);
                    let gap = Duration::from_micros(if rows == 0 { 1600 } else { 400 });
                    let due = rows < 50 && last.elapsed() >= gap;
                    if due {
                        (*last, rows) = (Instant::now(), rows + 1);
                    }
                    due
                };
                cut_beside("cuts", "w\t1\n", Beside::Some, comes) == (2, true)
            }));
        }
        DRAWN.with(|d| d.set(None));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_refused_lease_is_waited_out_but_for_another_users_file() {
        // Something has the file open: a `gzip` that begins, say, which takes longer than 0.1 ms to write. Of another user's file no lease is ever had, and the
        // refusal says nothing: it is cut at once. (That part takes root, which alone can be another user for a while.)
        let looks = |other: bool| {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, "a\t1\n".to_string() + &"\n".repeat(96)).unwrap();
            let (_open, file) = (File::open(&p).unwrap(), opened(&p));
            let cuts = move || {
                parts::LEASES.with(|leases| leases.set(true));
                if other {
                    // SAFETY: the system call changes the user of this thread alone, which ends here (the C library's `seteuid` changes that of every thread).
                    let done =
                        unsafe { libc::syscall(libc::SYS_setresuid, -1i64, 65534i64, -1i64) };
                    assert_eq!(done, 0);
                }
                let looks = std::rc::Rc::new(std::cell::Cell::new(0));
                let count = looks.clone();
                crate::write::another_program(move |at| {
                    count.set(count.get() + usize::from(at == "cuts"))
                });
                cut(
                    &file,
                    strict("s.tsvz", "").form,
                    4,
                    Vec::new(),
                    100,
                    Beside::Nobody,
                    None,
                )
                .unwrap();
                looks.get()
            };
            std::thread::spawn(cuts).join().unwrap()
        };
        parts::LEASES.with(|leases| leases.set(true));
        if !parts::local(&tempfile::tempfile().unwrap()) {
            return; // (no lease is asked for)
        }
        // (where no pause is known there are `LONG.1` looks at the least)
        assert!(looks(false) >= LONG.1 as usize);
        // SAFETY: the call only reads.
        if unsafe { libc::geteuid() } == 0 {
            assert!(looks(true) < LONG.1 as usize);
        }
    }

    #[test]
    #[cfg(all(target_os = "linux", feature = "cli"))]
    fn a_shell_that_appends_as_the_file_is_cut_waits_until_it_is() {
        // (Its row came between the last look and the cut, and was gone. Nothing of this process has the file open but the rewrite: a store that was read for
        // it would keep the lease away.)
        let _alone = lock::forking();
        let dir = tempfile::tempdir().unwrap();
        parts::LEASES.with(|leases| leases.set(true));
        let free = |p: &Path| parts::local(&opened(p)) && lock::alone(&opened(p)).is_some();
        type Act = fn(&Path);
        let acts: [(&str, &str, Act); 4] = [
            ("s.tsvz", "a\t1\nw\n", |p| {
                cut(
                    &opened(p),
                    strict("s.tsvz", "").form,
                    4,
                    Vec::new(),
                    100,
                    Beside::Nobody,
                    None,
                )
                .unwrap()
            }),
            ("t.tsvz", "#_version_#\t1\na\t1\nw\n", |p| {
                scrub(p, &Options::default()).map(drop).unwrap()
            }),
            ("c.tsvz", "w\n", |p| {
                clear(p, &Options::default()).map(drop).unwrap()
            }),
            ("jobs.tsv", "a\nw\n", |p| {
                let mut keys = |_| Ok(vec!["b".to_string()]);
                let none = &mut false;
                let done = crate::maint::take_out(p, &Options::default(), none, &mut keys, &|_| ());
                assert!(done.is_ok_and(|done| done.is_some()));
            }),
        ];
        for (name, left, act) in acts {
            let p = dir.path().join(name);
            let begun = match name {
                "jobs.tsv" => "a\nb\n".to_string() + &"\n".repeat(96),
                _ => "a\t1\n".to_string() + &"\n".repeat(96),
            };
            std::fs::write(&p, &begun).unwrap();
            // SAFETY: these calls only use the descriptor. (The lease is given back at once: a child that another test starts holds the descriptor too for a moment,
            // and the next open would end the tests with SIGIO.)
            let asked = |file: File| unsafe {
                let given = libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK);
                libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK);
                given
            };
            if !parts::local(&opened(&p)) || asked(opened(&p)) != 0 {
                return; // (a file system without leases)
            }
            assert!(free(&p));
            let shell = std::rc::Rc::new(std::cell::RefCell::new(None));
            let (file, begun) = (p.clone(), shell.clone());
            crate::write::another_program(move |at| {
                if at == "sure" && begun.borrow().is_none() {
                    let size = || std::fs::metadata(&file).unwrap().len();
                    let was = size();
                    let mut sh = std::process::Command::new("sh");
                    sh.args(["-c", "echo w >> \"$0\""]).arg(&file);
                    *begun.borrow_mut() = Some(sh.spawn().unwrap());
                    std::thread::sleep(Duration::from_millis(200));
                    assert_eq!(size(), was);
                }
            });
            act(&p);
            crate::write::another_program(|_| ());
            assert!(shell.take().unwrap().wait().unwrap().success(), "{name}");
            let now = std::fs::read_to_string(&p).unwrap();
            let lines = now.lines().filter(|line| !line.is_empty());
            assert!(lines.eq(left.lines()), "{name}: {now}");
        }
        // A shell that has the file open as it is to be cut is about to write its row: it is waited for, and not cut right then.
        let p = dir.path().join("s.tsvz");
        std::fs::write(&p, "a\t1\n".to_string() + &"\n".repeat(96)).unwrap();
        let shell = std::rc::Rc::new(std::cell::RefCell::new(None));
        *shell.borrow_mut() = Some(File::options().append(true).open(&p).unwrap());
        let (open, mut looks) = (shell.clone(), 0);
        crate::write::another_program(move |at| {
            looks += usize::from(at == "cuts");
            if looks == 3 {
                open.take()
                    .into_iter()
                    .for_each(|mut file| file.write_all(b"w\n").unwrap());
            }
        });
        let form = strict("s.tsvz", "").form;
        cut(&opened(&p), form, 4, Vec::new(), 100, Beside::Nobody, None).unwrap();
        crate::write::another_program(|_| ());
        assert!(shell.borrow().is_none(), "cut while it was open");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\t1\nw\n");
        // Not where the program that embeds this crate handles the signal that tells of somebody who waits: that would be called.
        extern "C" fn handler(_: libc::c_int) {}
        let p = dir.path().join("s.tsvz");
        assert!(free(&p));
        let handler = handler as *const () as libc::sighandler_t;
        // SAFETY: the handler does nothing; what was there is put back.
        let was = unsafe { libc::signal(libc::SIGURG, handler) };
        assert!(!free(&p));
        unsafe { libc::signal(libc::SIGURG, was) };
        assert!(free(&p));
        parts::LEASES.with(|leases| leases.set(false));
    }

    #[test]
    fn a_program_that_pauses_as_long_as_the_cut_waits_loses_no_row() {
        // Two rows back to back, and then a pause of just the long wait: each time that was over the next two came.
        for drawn in [2.0, 3.0, 4.0] {
            DRAWN.with(|d| d.set(Some(drawn)));
            let pause = LONG.0.mul_f64(drawn);
            assert!(once_in_ten(|| {
                // From the last row to the last look: what the test does behind the cut takes time too.
                let held = std::rc::Rc::new(std::cell::Cell::new(None::<Duration>));
                let (since, mut last, mut second) = (held.clone(), None::<Instant>, false);
                let twos = move |_| {
                    let now = Instant::now();
                    since.set(last.map(|last| now - last));
                    let due = last.is_none_or(|last| now - last >= pause);
                    let comes = due || std::mem::take(&mut second);
                    if comes {
                        second = due;
                        last = Some(now);
                    }
                    comes
                };
                let (rows, cut) = cut_beside("cuts", "w\t1\n", Beside::Some, twos);
                rows > 2 && cut && held.get() < Some(pause * 3 / 4)
            }));
        }
        DRAWN.with(|d| d.set(None));
    }

    #[test]
    fn a_file_that_is_begun_anew_while_the_cut_looks_stays_as_it_is_begun() {
        // It was made as long as the cut had it, with thousands of zero bytes behind the rows.
        for step in ["cuts", "sure"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, "a\t1\n".to_string() + &"\n".repeat(96)).unwrap();
            let file = p.clone();
            crate::write::another_program(move |at| {
                if at == step {
                    std::fs::write(&file, "b\n").unwrap(); // (`cp`, or a `>` of a script)
                }
            });
            let form = strict("s.tsvz", "").form;
            cut(&opened(&p), form, 4, Vec::new(), 100, Beside::Nobody, None).unwrap();
            crate::write::another_program(|_| ());
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "b\n", "{step}");
        }
    }

    #[test]
    fn a_row_that_comes_between_the_last_look_and_the_cut_is_seen_by_one_more() {
        // On a busy machine it was hundreds of rows: the program that the wait lets go can have this one's processor just then.
        assert_eq!(
            cut_beside("sure", "w\t1\n", Beside::Nobody, |look| look == 1),
            (1, true)
        );
    }

    #[test]
    fn a_cut_writes_into_no_page_that_another_host_can_append_to() {
        // An NFS client writes the whole page, with zero bytes for what it has not seen: a row of another host was gone, and the one before it torn.
        for (on_nfs, beside, writes) in [
            (false, Beside::Some, true),
            (true, Beside::Some, false),
            (true, Beside::Here, false),
        ] {
            parts::ON_NFS.with(|on| on.set(on_nfs));
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, "a\t1\n".to_string() + &"\n".repeat(96)).unwrap();
            let form = strict("s.tsvz", "").form;
            let made =
                recorded(|| cut(&opened(&p), form, 4, Vec::new(), 100, beside, None).unwrap());
            let first = Made::Wrote(0, b"a".to_vec());
            assert_eq!(made.contains(&first), writes, "{on_nfs}");
            assert_eq!(std::fs::read(&p).unwrap(), b"a\t1\n");
        }
        parts::ON_NFS.with(|on| on.set(false));
    }

    #[test]
    fn a_piece_of_a_line_that_comes_while_the_file_is_cut_is_no_row_meanwhile() {
        // A program that writes in blocks ends each anywhere: `k1`, the beginning of `k12`, was a key, or its deletion, until the file was cut, and for good after a kill.
        let dir = tempfile::tempdir().unwrap();
        let (p, r) = (dir.path().join("s.tsvz"), dir.path().join("r.tsvz"));
        let own = "a\t1\nk1\t1\nk12\t1\n";
        let begun = own.to_string() + "#" + &"\n".repeat(95);
        std::fs::write(&p, &begun).unwrap();
        let right = |text: &[u8]| {
            let rows = read(&r, &r, text);
            let one = |key: &str| rows.get(key).map(|row| row[0].clone()).unwrap_or_default();
            assert!(
                rows.keys()
                    .all(|key| ["a", "k1", "k12", "k34"].contains(&&key[..])),
                "{rows:?}"
            );
            assert_eq!((one("a"), one("k1")), ("1".into(), "1".into()));
            assert!(["1", "22"].contains(&&one("k12")[..]), "{rows:?}");
        };
        let mut pieces = ["k1", "2\t2", "2\nk1", "", "2\t22\nk3", "4\t5\nk"].into_iter();
        let file = p.clone();
        let made = recorded(|| {
            crate::write::another_program(move |at| {
                if at == "cuts" {
                    pieces
                        .next()
                        .into_iter()
                        .for_each(|piece| appends(&file, piece.as_bytes()));
                }
            });
            let form = strict("s.tsvz", "").form;
            cut(
                &opened(&p),
                form,
                own.len() as u64,
                Vec::new(),
                begun.len() as u64,
                Beside::Some,
                None,
            )
            .unwrap();
            crate::write::another_program(|_| ());
        });
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            own.to_string() + "k12\t22\nk12\t22\nk34\t5\nk"
        );
        kills(begun.as_bytes(), &made, &mut |state| right(&state));
    }

    #[test]
    fn a_cut_that_asks_a_slow_server_holds_the_lock_no_longer_than_it_may() {
        let start = Instant::now();
        let done = cut_beside("cuts", "w\t1\n", Beside::Some, |_| {
            std::thread::sleep(Duration::from_millis(10));
            false
        });
        assert_eq!(done, (0, true));
        assert!(start.elapsed() < LONGEST * 2, "{:?}", start.elapsed());
    }

    #[test]
    fn beside_a_program_that_never_pauses_nothing_is_cut_and_every_row_stays() {
        // It was cut after a while whatever came, and took what had come as the last rows were moved up. (A row of more than a page too, and the first
        // part of one: its rest comes behind it.)
        for row in ["w\t1\n", &format!("w\t{}\n", "v".repeat(5000)), "w\t1"] {
            let start = Instant::now();
            let (rows, cut) = cut_beside("cuts", row, Beside::Nobody, |_| {
                std::thread::sleep(Duration::from_micros(50));
                true
            });
            assert!(rows > 3 && !cut, "{rows} {cut}");
            // (others wait so long, and no longer)
            assert!(start.elapsed() >= LONGEST && start.elapsed() < LONGEST * 5);
        }
    }

    #[test]
    fn rows_just_as_long_as_what_is_left_uncut_stay() {
        // The mark that stood behind them once they were moved up was on the first of them as it had come.
        for last in ["w\t1\n", "w\t1"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, "a\t1\n".to_string() + &"\n".repeat(96)).unwrap();
            let (file, mut look) = (p.clone(), 0);
            crate::write::another_program(move |at| {
                look += usize::from(at == "cuts");
                if at == "cuts" && look < 24 {
                    appends(&file, b"w\t1\n");
                } else if at == "cuts" && look == 24 {
                    std::thread::sleep(LONGEST);
                    appends(&file, last.as_bytes());
                }
            });
            let form = strict("s.tsvz", "").form;
            cut(&opened(&p), form, 4, Vec::new(), 100, Beside::Nobody, None).unwrap();
            crate::write::another_program(|_| ());
            let left = std::fs::read_to_string(&p).unwrap();
            let rows = "w\t1\n".repeat(23) + last;
            let (whole, open) = rows.split_at(rows.rfind('\n').map_or(0, |i| i + 1));
            let passed = "#_rewriting_#\t".to_string() + &"#".repeat(81) + "\n";
            assert_eq!(left, format!("a\t1\n{whole}{passed}{open}"));
        }
    }

    #[test]
    fn a_block_that_a_program_on_this_host_appends_to_a_store_on_a_share_stays() {
        // 26 KB at once: the place was made from its last page on, and what stood behind the first 12 KB of the block was blanked over.
        let rows = |from, to| {
            (from..to)
                .map(|i| format!("w{i}\t{}\n", "v".repeat(60)))
                .collect::<String>()
        };
        // (seen as one of this host while `who_appends` looks, the block comes right before the place; else it comes before that is looked for)
        for (seen, step) in [(true, "places"), (false, "looked")] {
            parts::ON_NFS.with(|on| on.set(true));
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, set_again(60, 350, "", "")).unwrap();
            let (file, mut first, mut block) = (p.clone(), seen, true);
            crate::write::another_program(move |at| {
                if at == "waits" && std::mem::take(&mut first) {
                    appends(&file, rows(0, 1).as_bytes());
                }
                if at == step && std::mem::take(&mut block) {
                    appends(&file, rows(1, 400).as_bytes());
                }
            });
            scrub(&p, &Options::default()).unwrap();
            crate::write::another_program(|_| ());
            parts::ON_NFS.with(|on| on.set(false));
            let store = Store::open(&p, Options::default()).unwrap();
            let gone = (usize::from(!seen)..400).filter(|i| store.get(&format!("w{i}")).is_none());
            assert_eq!(gone.collect::<Vec<_>>(), Vec::<usize>::new(), "{seen}");
        }
    }

    #[test]
    fn some_kilobytes_that_another_host_appends_right_before_the_place_of_a_compressed_copy_stay() {
        // The place ended up to a page short of what the copy and they need: from some 8 KB on the last page went over their end, and the store
        // was damaged there.
        let digits = |n: usize| {
            let all = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut dice = Dice(n as u64);
            let some = (0..n).map(|_| char::from(all[dice.next(64)]));
            some.collect::<String>()
        };
        for name in names("s.tsvz").into_iter().filter(|name| name != "s.tsvz") {
            for size in (4000..15_000).step_by(500) {
                let dir = tempfile::tempdir().unwrap();
                let p = dir.path().join(&name);
                std::fs::write(&p, held(&name, &set_again(60, 350, "", ""), false)).unwrap();
                let row = format!("w\t{}\n", digits(size));
                let mut block = held(&name, &row, false);
                let file = p.clone();
                parts::ON_NFS.with(|on| on.set(true));
                crate::write::another_program(move |at| {
                    if at == "places" {
                        appends(&file, &std::mem::take(&mut block));
                    }
                });
                scrub(&p, &Options::default()).unwrap();
                crate::write::another_program(|_| ());
                parts::ON_NFS.with(|on| on.set(false));
                let store = Store::open(&p, Options::default()).unwrap();
                assert!(
                    !store.damaged() && store.get("w").is_some(),
                    "{name} {size}"
                );
            }
        }
    }

    #[test]
    fn a_compressed_store_is_cut_beside_a_program_that_never_pauses_too() {
        // Left longer it had zero bytes behind what was moved up: under `#_on_corruption_# stop` a `.zst` or `.bz2` store read no further than those.
        for name in names("s.tsvz").into_iter().filter(|name| name != "s.tsvz") {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(&name);
            let (new, row) = (held(&name, "a\t1\n", false), held(&name, "w\t1\n", false));
            std::fs::write(&p, [&new[..], &[0; 96]].concat()).unwrap();
            let count = std::rc::Rc::new(std::cell::Cell::new(0));
            let (file, one, came) = (p.clone(), row.clone(), count.clone());
            let (mut look, mut rest) = (0, Vec::new());
            crate::write::another_program(move |at| {
                // (what is at work ends while it is waited for)
                if at == "settles" && !rest.is_empty() {
                    appends(&file, &std::mem::take(&mut rest));
                    came.set(came.get() + 1);
                }
                if at == "cuts" && rest.is_empty() {
                    look += 1;
                    if look == 3 {
                        // (the disk holds this one up half way, and the cut is past `LONGEST` by the next look)
                        std::thread::sleep(LONGEST);
                        appends(&file, &one[..one.len() / 2]);
                        rest = one[one.len() / 2..].to_vec();
                    } else {
                        std::thread::sleep(Duration::from_micros(50));
                        appends(&file, &one);
                        came.set(came.get() + 1);
                    }
                }
            });
            let start = Instant::now();
            cut(
                &opened(&p),
                strict(&name, "").form,
                new.len() as u64,
                Vec::new(),
                new.len() as u64 + 96,
                Beside::Nobody,
                None,
            )
            .unwrap();
            crate::write::another_program(|_| ());
            let whole = [new, row.repeat(count.get())].concat();
            assert!(
                std::fs::read(&p).unwrap() == whole,
                "{name}: {}",
                count.get()
            );
            assert!(start.elapsed() < LONGEST * 5, "{name}");
        }
    }

    #[test]
    fn what_is_left_uncut_is_passed_over_wherever_a_kill_ends_that() {
        // What another program has appended stays where the cut has moved it up, but a line whose end is still to come: that one, which can have
        // begun in the content, goes behind what every reader passes over, right in front of where it goes on. It is there once at least at any kill.
        let rows = |from: usize, to: usize, wide: usize| {
            (from..to)
                .map(|i| format!("w{i}\t{}{i}\n", "v".repeat(wide)))
                .collect::<String>()
        };
        type Sets = Vec<(&'static str, String)>;
        let long = "h".repeat(5000);
        // (the content's own end, what the cut has moved up, what the program appends then, and how each key that they set reads at last)
        let cases: [(&str, String, &str, Sets); 9] = [
            ("", rows(1, 2, 0), "", vec![("w1", "1".into())]),
            ("", rows(1, 40, 0), "", vec![("w39", "39".into())]),
            (
                "",
                rows(1, 4, 0) + "w0\tha",
                "lf\n",
                vec![("w3", "3".into()), ("w0", "half".into())],
            ),
            ("", "w0\tha".into(), "lf\n", vec![("w0", "half".into())]),
            (
                "q\tha",
                "lf\n".to_string() + &rows(1, 4, 0),
                "",
                vec![("q", "half".into()), ("w3", "3".into())],
            ),
            ("q\tha", "l".into(), "f\n", vec![("q", "half".into())]),
            (
                &format!("q\t{long}"),
                "l".into(),
                "f\n",
                vec![("q", long.clone() + "lf")],
            ),
            (
                "",
                format!("w0\t{long}"),
                "lf\n",
                vec![("w0", long.clone() + "lf")],
            ),
            (
                "",
                rows(1, 3, 9000) + "w0\tha",
                "lf\n",
                vec![("w2", "v".repeat(9000) + "2"), ("w0", "half".into())],
            ),
        ];
        for name in ["s.tsvz", "s.tsv"] {
            for left in [1, 5, 14, 15, 20, 90, 100, 1000, 5000, 3 * PAGE, 6 * PAGE] {
                for (n, (own, came, next, sets)) in cases.iter().enumerate() {
                    let what = format!("{name} {left} {n}");
                    let new = set_again(40, 40, "", "") + own;
                    let dir = tempfile::tempdir().unwrap();
                    let (p, killed) = (dir.path().join(name), dir.path().join(format!("k{name}")));
                    // (as the cut has it by then: what came is moved up over what is left, with what hides the rest behind it)
                    let came = came.as_bytes();
                    let form = strict(name, "").form;
                    let mut moved = came.to_vec();
                    match form.tail(came).len() < left {
                        true => moved.extend_from_slice(form.tail(came)),
                        false => moved.resize(came.len() + left, b'\n'),
                    }
                    let mut begun = [new.as_bytes(), &vec![b'\n'; left], came].concat();
                    begun[new.len()..new.len() + moved.len()].copy_from_slice(&moved);
                    std::fs::write(&p, &begun).unwrap();
                    let made = recorded(|| {
                        let whole = [new.as_bytes(), came].concat();
                        let line = whole.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                        pass_over(&opened(&p), form, line as u64, left, &whole[line..]).unwrap();
                    });
                    let done = std::fs::read(&p).unwrap();
                    // (the line that is not whole, from its beginning)
                    let whole = [new.as_bytes(), came].concat();
                    let line = whole.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                    let piece = &whole[line..];
                    assert_eq!(done.len(), begun.len(), "{what}");
                    assert!(done.starts_with(&whole[..line]), "{what}");
                    let passed = &done[line..line + left];
                    assert!(passed.ends_with(b"\n"), "{what}");
                    assert_eq!(&done[line + left..], piece, "{what}");
                    assert!(
                        passed.iter().all(|b| *b == b'\n')
                            || passed.starts_with(b"#_rewriting_#\t"),
                        "{what}"
                    );
                    if left > 14 {
                        let lines = passed.split_inclusive(|b| *b == b'\n');
                        assert_eq!(lines.clone().count(), left.div_ceil(PAGE), "{what}");
                        assert!(lines.clone().all(|line| line.len() <= PAGE), "{what}");
                    }
                    kills(&begun, &made, &mut |state| {
                        // (a line of `left` bytes or more cannot stand in both places at once)
                        if piece.len() < left {
                            let there = state.windows(piece.len().max(1)).any(|w| w == piece);
                            assert!(there || piece.is_empty(), "{what}: the line is gone");
                        }
                        // (before its new place is whole, what the program appends then does not go on behind it: the line is read without
                        // that, as it is where the cut is killed right after it has moved what came)
                        let placed = state[line + left..] == done[line + left..];
                        let read = read(&killed, &killed, &[&state[..], next.as_bytes()].concat());
                        let value = |key: &str| read.get(key).map(|row| row[0].clone());
                        assert_eq!(value("key39"), Some(value_of(&new, "key39")), "{what}");
                        for (key, last) in sets {
                            let open = !piece.is_empty() && piece.starts_with(key.as_bytes());
                            let got = value(key);
                            if !open || piece.len() < left && placed {
                                assert_eq!(got.as_ref(), Some(last), "{what}: {key}");
                            } else if piece.len() < left {
                                let got = got.unwrap_or_default();
                                assert!(
                                    last.starts_with(&got) && !got.is_empty(),
                                    "{what}: {key} {}",
                                    got.len()
                                );
                            }
                        }
                    });
                }
            }
        }
    }

    /// The first cell that the last line of `key` in `text` sets.
    fn value_of(text: &str, key: &str) -> String {
        let line = text
            .lines()
            .rev()
            .find(|l| l.split('\t').next() == Some(key));
        line.unwrap().split('\t').nth(1).unwrap().to_string()
    }

    #[test]
    fn on_a_network_mount_a_program_on_another_host_is_known_by_sixteen_rows() {
        let beside = |step: &'static str, mut comes: Box<dyn FnMut(usize) -> bool>| {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.tsvz");
            std::fs::write(&p, "").unwrap();
            let (file, mut look) = (p.clone(), 0);
            crate::write::another_program(move |at| {
                look += usize::from(at == step);
                if at == step && comes(look) {
                    appends(&file, b"w\t1\n");
                }
            });
            who_appends(&opened(&p)).unwrap()
        };
        let nobody = Some(Beside::Nobody);
        // (a local disk holds up every program now and then)
        assert!(beside("waits", Box::new(|_| true)) == nobody);
        parts::ON_NFS.with(|on| on.set(true));
        // One on this host shows without the server.
        assert!(beside("waits", Box::new(|look| look == 9)) == Some(Beside::Here));
        assert!(beside("asks", Box::new(|look| look <= 16)).is_none());
        assert!(beside("asks", Box::new(|look| look <= 15)) == nobody);
        assert!(once_in_ten(|| {
            beside("asks", Box::new(every(STILL / 2, 16))).is_none()
        }));
        assert!(beside("asks", Box::new(every(STILL * 3 / 2, 16))) == nobody);
        parts::ON_NFS.with(|on| on.set(false));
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
                ("an open last line", plain.clone() + open(&name)),
                ("defaults first", format!("#_defaults_#\t\tQ\n{late}")),
                ("narrower defaults", format!("id\tv\tw\n{narrow}")),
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
                let begun = held(&name, &format!("{jobs}job1\n"), false);
                let mut keys = |_| Ok(vec![key.to_string()]);
                let act = || {
                    let options = Options::default();
                    let done = crate::maint::take_out(&p, &options, &mut false, &mut keys, &|_| ());
                    assert!(done.is_ok(), "{done:?}");
                };
                cut_everywhere(&p, &p, &begun, act, &format!("{name}: {what}"));
            }
        }
    }
}
