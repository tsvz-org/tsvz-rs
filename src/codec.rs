//! Compressed parts (§16): decoding members, the damaged-member rules of §16.6, and (Task 6) encoding.

use std::borrow::Cow;
use std::io;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::name::Codec;

/// A damaged member's bytes decoded on their own (§16.6 rule 2).
#[derive(Debug, PartialEq, Eq)]
pub enum Alone {
    /// They merely end before the member does (or decode whole): the output is used.
    Short(Vec<u8>),
    /// Decoding failed: the output decoded before the failure, for the corruption policy.
    Corrupt(Vec<u8>),
}

/// A compressed part as the framer takes it (§16.6). `for_each_item` lends each member's output
/// from a buffer it reuses; `items` collects owned copies.
#[derive(Debug, PartialEq, Eq)]
pub enum Item<'a> {
    /// The output of a member that passed its check: all of it, or a page of it from a part
    /// reader that keeps less than the member's output ([`read_items`]).
    Data(Cow<'a, [u8]>),
    /// A member cut short: its output is used, with a warning.
    CutShort { offset: usize, out: Cow<'a, [u8]> },
    /// A corrupt member: the policy in force decides what happens to `out` (§4.10).
    Corrupt { offset: usize, out: Cow<'a, [u8]> },
    /// A damaged member ended here, with another member after it or at the part's end: the
    /// unfinished line before this point is dropped.
    Break,
}

impl Item<'_> {
    /// The item with its bytes owned.
    pub fn into_owned(self) -> Item<'static> {
        match self {
            Item::Data(d) => Item::Data(Cow::Owned(d.into_owned())),
            Item::CutShort { offset, out } => Item::CutShort {
                offset,
                out: Cow::Owned(out.into_owned()),
            },
            Item::Corrupt { offset, out } => Item::Corrupt {
                offset,
                out: Cow::Owned(out.into_owned()),
            },
            Item::Break => Item::Break,
        }
    }
}

/// Where an RFC 1952 header parse is: the optional fields come in the order FEXTRA, FNAME,
/// FCOMMENT, FHCRC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Fixed,
    XLen(Option<u8>),
    Extra(usize),
    Name,
    Comment,
    Crc(u8),
    Done,
}

/// The optional header fields: (flag bit, the stage that reads the field).
const FIELDS: [(u8, Stage); 4] = [
    (4, Stage::XLen(None)),
    (8, Stage::Name),
    (16, Stage::Comment),
    (2, Stage::Crc(2)),
];

/// An RFC 1952 header parsed a byte at a time, with constant work per byte, so a long or
/// unterminated name or comment costs linear time however the bytes arrive. As zlib does, it
/// rejects reserved flag bits and checks the header CRC when FHCRC is set.
#[derive(Default)]
struct GzipHeader {
    seen: usize,
    flags: u8,
    stage: Stage,
    /// CRC-32 of the header bytes before the FHCRC field.
    crc: crc32fast::Hasher,
    /// The FHCRC field's first byte.
    crc_low: u8,
}

impl GzipHeader {
    /// The stage that reads the first flagged field from `FIELDS[i]` on.
    fn from(&self, i: usize) -> Stage {
        FIELDS[i..]
            .iter()
            .find(|(bit, _)| self.flags & bit != 0)
            .map_or(Stage::Done, |&(_, stage)| stage)
    }

    /// Take one byte: Ok(true) once the header is complete; Err(()) when the bytes are not a gzip
    /// deflate member.
    fn push(&mut self, b: u8) -> Result<bool, ()> {
        self.seen += 1;
        if !matches!(self.stage, Stage::Crc(_) | Stage::Done) {
            self.crc.update(&[b]);
        }
        self.stage = match self.stage {
            Stage::Fixed => {
                let i = self.seen - 1;
                if i < 3 && b != b"\x1f\x8b\x08"[i] {
                    return Err(());
                }
                if i == 3 {
                    if b & 0xe0 != 0 {
                        return Err(()); // reserved flag bits: not a member a gzip writer made
                    }
                    self.flags = b;
                }
                if self.seen == 10 {
                    self.from(0)
                } else {
                    Stage::Fixed
                }
            }
            Stage::XLen(None) => Stage::XLen(Some(b)),
            Stage::XLen(Some(low)) => match low as usize + 256 * b as usize {
                0 => self.from(1),
                n => Stage::Extra(n),
            },
            Stage::Extra(1) => self.from(1),
            Stage::Extra(n) => Stage::Extra(n - 1),
            Stage::Name if b == 0 => self.from(2),
            Stage::Comment if b == 0 => self.from(3),
            Stage::Crc(2) => {
                self.crc_low = b;
                Stage::Crc(1)
            }
            Stage::Crc(_) => {
                if u16::from_le_bytes([self.crc_low, b])
                    != (self.crc.clone().finalize() & 0xffff) as u16
                {
                    return Err(()); // the header CRC does not match
                }
                Stage::Done
            }
            stage => stage,
        };
        Ok(self.stage == Stage::Done)
    }
}

/// The length of the RFC 1952 header at the start of `data`, or None when it is not all there or
/// the bytes are not a gzip deflate member.
pub fn gzip_header_len(data: &[u8]) -> Option<usize> {
    let mut header = GzipHeader::default();
    for (i, &b) in data.iter().enumerate() {
        if header.push(b).ok()? {
            return Some(i + 1);
        }
    }
    None
}

pub(crate) struct GzipDecoder {
    header: GzipHeader,
    /// The raw inflater once the header is complete, and whether its deflate stream ended.
    inflate: Option<(flate2::Decompress, bool)>,
    trailer: Vec<u8>,
    crc: crc32fast::Hasher,
    size: u32,
    done: bool,
}

/// An incremental decoder for one member.
pub(crate) enum Decoder {
    Gzip(Box<GzipDecoder>),
    #[cfg(feature = "bzip2")]
    Bzip2(bzip2::Decompress),
    #[cfg(feature = "xz")]
    Xz(liblzma::stream::Stream),
    #[cfg(feature = "zstd")]
    Zstd(zstd::zstd_safe::DCtx<'static>),
    /// A codec this build does not include: every byte is a data error. `Store::open` refuses
    /// such parts before decoding (§16.5), so this is only a safe default.
    Unsupported,
}

impl Decoder {
    pub(crate) fn new(codec: Codec) -> io::Result<Decoder> {
        Ok(match codec {
            Codec::Gzip => Decoder::Gzip(Box::new(GzipDecoder {
                header: GzipHeader::default(),
                inflate: None,
                trailer: Vec::new(),
                crc: crc32fast::Hasher::new(),
                size: 0,
                done: false,
            })),
            #[cfg(feature = "bzip2")]
            Codec::Bzip2 => Decoder::Bzip2(bzip2::Decompress::new(false)),
            #[cfg(feature = "xz")]
            // At most 2 GiB of decoder memory: `xz` makes no dictionary over 1.5 GiB, so only a member
            // whose header demands more is refused, as damaged, instead of reserving 4 GiB for a few
            // bytes.
            Codec::Xz => Decoder::Xz(
                liblzma::stream::Stream::new_auto_decoder(2 << 30, 0).map_err(xz_error)?,
            ),
            #[cfg(feature = "zstd")]
            Codec::Zstd => {
                use zstd::zstd_safe::{DCtx, DParameter};
                let mut d = DCtx::try_create().ok_or_else(no_memory)?;
                // Any window that `zstd` makes, up to `--long=31`, as TSVZ.py takes it: the library's own
                // limit is 128 MiB, and a whole member over it counted as damaged. (Where an address has
                // 32 bits it refuses 31, and that limit stays.)
                let _ = d.set_parameter(DParameter::WindowLogMax(31));
                Decoder::Zstd(d)
            }
            #[allow(unreachable_patterns)]
            _ => Decoder::Unsupported,
        })
    }

    /// Feed `input`, appending output to `out`: the bytes consumed, and whether the member ended and
    /// passed its check. None where the data is not valid; output decoded before that stays in `out`.
    /// An error (`OutOfMemory`) says nothing of the data: the read fails, since a member taken for
    /// damaged would leave the store at a scrub.
    pub(crate) fn feed(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
    ) -> io::Result<Option<(usize, bool)>> {
        self.feed_upto(input, out, usize::MAX)
    }

    /// [`Decoder::feed`], which also returns once `out` has grown by `room` bytes or more: then
    /// it may have taken less than `input`, or all of it with output still to come (fed the rest,
    /// or nothing, it gives that). A return short of `input`, with less output than `room` and
    /// the member not ended, means the decoder takes no more. A call grows `out` by less than
    /// `room` plus what `out` has spare (a decoder fills the room reserved for it), or plus
    /// [`ROOM`] for gzip.
    pub(crate) fn feed_upto(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        room: usize,
    ) -> io::Result<Option<(usize, bool)>> {
        // Whether `out` has grown by `room` (gzip keeps its own count, the only codec of a build
        // without features).
        #[cfg(any(feature = "bzip2", feature = "xz", feature = "zstd"))]
        let full = {
            let start = out.len();
            move |out: &Vec<u8>| out.len() - start >= room
        };
        match self {
            Decoder::Gzip(g) => g.feed(input, out, room),
            #[cfg(feature = "bzip2")]
            Decoder::Bzip2(d) => {
                let before = d.total_in();
                loop {
                    out.try_reserve(ROOM)?;
                    let rest = &input[(d.total_in() - before) as usize..];
                    let status = match d.decompress_vec(rest, out) {
                        Ok(bzip2::Status::MemNeeded) => return Err(no_memory()),
                        Ok(status) => status,
                        Err(_) => return Ok(None),
                    };
                    let used = (d.total_in() - before) as usize;
                    if status == bzip2::Status::StreamEnd {
                        return Ok(Some((used, true)));
                    }
                    if (used >= input.len() && out.len() < out.capacity()) || full(out) {
                        return Ok(Some((used, false)));
                    }
                }
            }
            #[cfg(feature = "xz")]
            Decoder::Xz(s) => {
                use liblzma::stream::{Action, Error, Status};
                let before = s.total_in();
                loop {
                    out.try_reserve(ROOM)?;
                    let rest = &input[(s.total_in() - before) as usize..];
                    let status = match s.process_vec(rest, out, Action::Run) {
                        Ok(status) => status,
                        Err(Error::Mem) => return Err(no_memory()),
                        Err(_) => return Ok(None),
                    };
                    let used = (s.total_in() - before) as usize;
                    if status == Status::StreamEnd {
                        return Ok(Some((used, true)));
                    }
                    if (used >= input.len() && out.len() < out.capacity()) || full(out) {
                        return Ok(Some((used, false)));
                    }
                }
            }
            #[cfg(feature = "zstd")]
            Decoder::Zstd(d) => {
                let mut src = zstd::zstd_safe::InBuffer::around(input);
                loop {
                    out.try_reserve(ROOM)?;
                    let at = out.len();
                    let mut dst = zstd::zstd_safe::OutBuffer::around_pos(out, at);
                    let hint = match d.decompress_stream(&mut dst, &mut src) {
                        Ok(hint) => hint,
                        Err(ZSTD_NO_MEMORY) => return Err(no_memory()),
                        Err(_) => return Ok(None),
                    };
                    if hint == 0 {
                        return Ok(Some((src.pos(), true)));
                    }
                    if (src.pos() >= input.len() && out.len() < out.capacity()) || full(out) {
                        return Ok(Some((src.pos(), false)));
                    }
                }
            }
            Decoder::Unsupported => Ok(None),
        }
    }
}

/// What a codec that gets no memory says.
#[cfg(any(feature = "bzip2", feature = "xz", feature = "zstd"))]
fn no_memory() -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// The code that zstd returns where it gets no memory.
#[cfg(feature = "zstd")]
const ZSTD_NO_MEMORY: usize =
    (zstd::zstd_safe::zstd_sys::ZSTD_ErrorCode::ZSTD_error_memory_allocation as usize)
        .wrapping_neg();

/// An error of liblzma's, one that got no memory as [`no_memory`] says it.
#[cfg(feature = "xz")]
fn xz_error(e: liblzma::stream::Error) -> io::Error {
    match e {
        liblzma::stream::Error::Mem => no_memory(),
        e => e.into(),
    }
}

/// The room a decoder is given at least for its output (it fills it in one step).
const ROOM: usize = 64 * 1024;

impl GzipDecoder {
    fn feed(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        room: usize,
    ) -> io::Result<Option<(usize, bool)>> {
        let start = out.len();
        let mut used = 0;
        if self.done {
            return Ok(Some((0, true)));
        }
        if self.inflate.is_none() {
            loop {
                let Some(&b) = input.get(used) else {
                    return Ok(Some((used, false)));
                };
                used += 1;
                match self.header.push(b) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(()) => return Ok(None),
                }
            }
            self.inflate = Some((flate2::Decompress::new(false), false));
        }
        let (z, ended) = self.inflate.as_mut().expect("set above");
        // Fed until the input is taken and the inflater gives no more for it, or `room` is used.
        let mut more = true;
        while !*ended && more && out.len() - start < room {
            let (before_in, before) = (z.total_in(), z.total_out());
            let before_out = out.len();
            // 64 KiB at a time, not all that `out` has spare: this inflater zeroes the room it is
            // given each time, for each small member as much as the largest before it took.
            out.try_reserve(ROOM)?;
            out.resize(before_out + ROOM, 0);
            let none = flate2::FlushDecompress::None;
            let status = z.decompress(&input[used..], &mut out[before_out..], none);
            out.truncate(before_out + (z.total_out() - before) as usize);
            let Ok(status) = status else {
                return Ok(None);
            };
            used += (z.total_in() - before_in) as usize;
            self.crc.update(&out[before_out..]);
            self.size = self.size.wrapping_add((out.len() - before_out) as u32);
            if status == flate2::Status::StreamEnd {
                *ended = true;
            } else if z.total_in() == before_in && out.len() == before_out {
                break;
            }
            // Input left, or the output filled its room (more may be pending).
            more = used < input.len() || out.len() - before_out == ROOM;
        }
        if !*ended {
            return Ok(Some((used, false)));
        }
        while self.trailer.len() < 8 && used < input.len() {
            self.trailer.push(input[used]);
            used += 1;
        }
        if self.trailer.len() < 8 {
            return Ok(Some((used, false)));
        }
        let crc = u32::from_le_bytes(self.trailer[..4].try_into().expect("4 bytes"));
        let size = u32::from_le_bytes(self.trailer[4..].try_into().expect("4 bytes"));
        if crc != self.crc.clone().finalize() || size != self.size {
            return Ok(None);
        }
        self.done = true;
        Ok(Some((used, true)))
    }
}

#[cfg(test)]
enum Judged {
    Complete(usize),
    Short,
    Bad,
}

/// Decode the member at the start of `data` into `out`, which is cleared first.
#[cfg(test)]
fn member_into(codec: Codec, data: &[u8], out: &mut Vec<u8>) -> Judged {
    out.clear();
    match Decoder::new(codec).unwrap().feed(data, out).unwrap() {
        None => Judged::Bad,
        Some((end, true)) => Judged::Complete(end),
        Some((_, false)) => Judged::Short,
    }
}

/// Decode a damaged member's bytes on their own (§16.6 rule 2). They are fed in large steps;
/// when a step fails, they are decoded again with that step fed a byte at a time, so nothing
/// decoded before the failing byte is lost with the call that fails (the runner's oracle feeds
/// every byte alone; decoders are deterministic, so the result is the same in linear time).
/// What the failing byte itself decodes is dropped with it, as the oracle's decoders raise
/// without returning it.
pub fn decode_alone(codec: Codec, data: &[u8]) -> io::Result<Alone> {
    const STEP: usize = 1 << 16;
    let mut d = Decoder::new(codec)?;
    let mut out = Vec::new();
    let mut failed = None;
    for (i, chunk) in data.chunks(STEP).enumerate() {
        match d.feed(chunk, &mut out)? {
            None => {
                failed = Some(i);
                break;
            }
            Some((_, true)) => return Ok(Alone::Short(out)),
            Some(_) => {}
        }
    }
    let Some(step) = failed else {
        return Ok(Alone::Short(out));
    };
    let (before, failing) = data.split_at(step * STEP);
    let mut d = Decoder::new(codec)?;
    let mut out = Vec::new();
    for piece in before
        .chunks(STEP)
        .chain(failing[..failing.len().min(STEP)].chunks(1))
    {
        let kept = out.len();
        match d.feed(piece, &mut out)? {
            None => {
                out.truncate(kept);
                return Ok(Alone::Corrupt(out));
            }
            Some((_, true)) => return Ok(Alone::Short(out)),
            Some(_) => {}
        }
    }
    Ok(Alone::Short(out))
}

/// Feed `input` to a raw inflater and discard the output: Ok(Some(bytes consumed)) when the
/// deflate stream ended within `input`, Ok(None) when it needs more, Err on a data error.
fn inflate_to_end(
    z: &mut flate2::Decompress,
    input: &[u8],
    scratch: &mut [u8],
) -> Result<Option<usize>, ()> {
    let mut pos = 0;
    loop {
        let (in0, out0) = (z.total_in(), z.total_out());
        let status = z
            .decompress(&input[pos..], scratch, flate2::FlushDecompress::None)
            .map_err(|_| ())?;
        pos += (z.total_in() - in0) as usize;
        if status == flate2::Status::StreamEnd {
            return Ok(Some(pos));
        }
        let produced = (z.total_out() - out0) as usize;
        if (pos >= input.len() && produced < scratch.len())
            || (z.total_in() == in0 && produced == 0)
        {
            return Ok(None);
        }
    }
}

/// How many bytes of a damaged gzip member's region belong to it (§16.6 rule 2): zero bytes
/// ending the region are padding, except those its compressed data needs to reach its end
/// and those that complete an 8-byte trailer it has begun. Mirrors `_gzip_unpad` in the runner.
pub fn gzip_keep(region: &[u8]) -> usize {
    let stripped = region.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let zeros = region.len() - stripped;
    if zeros == 0 {
        return region.len();
    }
    let start = match gzip_header_len(region) {
        Some(start) if start <= stripped => start,
        _ => return stripped,
    };
    let mut z = flate2::Decompress::new(false);
    let mut scratch = vec![0u8; 1 << 16];
    match inflate_to_end(&mut z, &region[start..stripped], &mut scratch) {
        Err(()) => stripped,
        Ok(Some(used)) => {
            let begun = stripped - start - used; // trailer bytes before the zeros
            if begun > 0 && begun < 8 {
                stripped + (8 - begun).min(zeros)
            } else {
                stripped
            }
        }
        Ok(None) => {
            // Fed only zeros, deflate data in a Huffman block ends within a few hundred bytes, fails or never
            // ends; in a stored block it ends only if the block is final, after the rest of its NLEN (both
            // bytes zero only when LEN is 65535) and its data: at most 2 + 65535 zeros.
            let zeros = zeros.min(2 + 65535);
            let pad = vec![0u8; 1 << 16];
            let mut fed = 0;
            while fed < zeros {
                let n = (zeros - fed).min(pad.len());
                match inflate_to_end(&mut z, &pad[..n], &mut scratch) {
                    Err(()) => return stripped,
                    Ok(Some(used)) => return stripped + fed + used,
                    Ok(None) => fed += n,
                }
            }
            stripped
        }
    }
}

/// Where a compressed part's bytes are read from: at an offset, so that a member can be read
/// again from its start (a file, or bytes in memory).
pub(crate) trait Source {
    /// Read into `buf` from `offset`: how many bytes were read, 0 at the end.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
}

impl Source for [u8] {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let rest = self.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

impl Source for std::fs::File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        loop {
            match std::os::unix::fs::FileExt::read_at(self, buf, offset) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

/// The first `len` bytes of `src`, as a source of their own: past them it ends.
pub(crate) struct Prefix<'a, S: ?Sized> {
    pub(crate) src: &'a S,
    pub(crate) len: u64,
}

impl<S: Source + ?Sized> Source for Prefix<'_, S> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let left = self.len.saturating_sub(offset);
        let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        if n == 0 {
            return Ok(0);
        }
        self.src.read_at(&mut buf[..n], offset)
    }
}

/// How many compressed bytes are read at a time: what `decode_alone` feeds a decoder in one call.
const PAGE: usize = 1 << 16;

/// How the member at a position ended, judged by decoding it.
enum Verdict {
    /// It passed its check: this many bytes long, and whether its output was all kept.
    Complete(u64, bool),
    /// It is damaged: cut short, or not valid (§16.6 rule 2).
    Damaged,
}

/// The items of the compressed part read from `src` (§16.6), one at a time: `each` gets every item
/// as it is found and returns false to stop. Mirrors `decompress_items` in the runner, but reads
/// the part a page at a time and holds one member's output at a time, in a buffer reused from
/// member to member, so a part costs its largest member's output, not the part. A member whose
/// output passes `keep` bytes is judged without keeping it, and once it has passed its check it is
/// decoded again and given `keep` bytes at a time (several `Item::Data`): a read that stops early,
/// at a part's first lines, then costs the time of decoding the member to its check and holds
/// less than three times `keep` whatever the member's size or ratio (a decoder is given room for
/// `keep` more at a time, and fills what its buffer has spare, which `keep` bounds). Only a
/// damaged member's bytes, which run to the next member start (rule 2), are held whole.
/// Returns where the part ended as it was read: the offset at which a read gave nothing
/// (meaningless once `each` stopped). A page read before can have reached past it, where a file
/// system shows a size and then an older one for a moment (an SMB mount).
pub(crate) fn read_items<S: Source + ?Sized>(
    codec: Codec,
    src: &S,
    keep: usize,
    each: &mut dyn FnMut(Item<'_>) -> bool,
) -> io::Result<u64> {
    let mut page = vec![0u8; PAGE];
    let mut buf = Vec::new();
    let mut pos = 0u64;
    loop {
        if codec == Codec::Gzip {
            pos = past_zeros(src, pos, &mut page)?; // padding before a member
        }
        let verdict = match judge(codec, src, pos, keep, &mut page, &mut buf)? {
            None => return Ok(pos), // the part ends here
            Some(v) => v,
        };
        if let Verdict::Complete(len, kept) = verdict {
            if kept {
                if !each(Item::Data(Cow::Borrowed(&buf))) {
                    return Ok(pos);
                }
            } else {
                match redecode(codec, src, pos, len, keep, &mut page, &mut buf, each)? {
                    Redone::Whole => {}
                    Redone::Stopped => return Ok(pos),
                    // The bytes ended sooner than they did a moment ago (a failed batch cut back
                    // from the active part, which a reader holds no lock against): what was given
                    // is what is left of the member, and its unfinished line goes.
                    Redone::Cut => {
                        let cut = Item::CutShort {
                            offset: pos as usize,
                            out: Cow::Borrowed(&[]),
                        };
                        if !each(cut) || !each(Item::Break) {
                            return Ok(pos);
                        }
                    }
                }
            }
            pos += len.max(1);
            continue;
        }
        // A damaged member's bytes run to the next member start, complete or not (rule 2), which is
        // looked for in the bytes as they are read, once: a second read could give more of the part.
        let magic = codec.magic();
        let mut region = Vec::new();
        let (mut at, mut following) = (pos, None);
        while following.is_none() {
            let n = src.read_at(&mut page, at)?;
            if n == 0 {
                break;
            }
            // (past the member's own start, and from where one that ends in this page can begin)
            let from = region.len().saturating_sub(magic.len() - 1).max(1);
            region.try_reserve(n)?;
            region.extend_from_slice(&page[..n]);
            at += n as u64;
            let rest = region.get(from..).unwrap_or_default();
            if let Some(i) = memchr::memmem::find(rest, magic) {
                region.truncate(from + i);
                following = Some(pos + (from + i) as u64);
            }
        }
        if codec == Codec::Gzip {
            region.truncate(gzip_keep(&region));
        }
        let offset = pos as usize;
        let item = match decode_alone(codec, &region)? {
            Alone::Short(out) => Item::CutShort {
                offset,
                out: Cow::Owned(out),
            },
            Alone::Corrupt(out) => Item::Corrupt {
                offset,
                out: Cow::Owned(out),
            },
        };
        if !each(item) {
            return Ok(pos);
        }
        // The member's unfinished last line goes with it (a break after it, where another member
        // follows or not).
        if !each(Item::Break) {
            return Ok(pos);
        }
        match following {
            Some(next) => pos = next,
            None => return Ok(at),
        }
    }
}

/// The first position from `pos` that holds no zero byte.
fn past_zeros<S: Source + ?Sized>(src: &S, mut pos: u64, page: &mut [u8]) -> io::Result<u64> {
    loop {
        let n = src.read_at(page, pos)?;
        let zeros = page[..n].iter().take_while(|&&b| b == 0).count();
        pos += zeros as u64;
        if zeros < n || n == 0 {
            return Ok(pos);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The most output this thread's reads of a part held at once ([`judge`], [`redecode`]).
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Note what `out` holds now, for a test.
fn held(_out: &[u8]) {
    #[cfg(test)]
    HELD.with(|h| h.set(h.get().max(_out.len())));
}

/// Decode the member at `pos` to judge it, its output in `out` while it is no longer than `keep`
/// bytes; None when the part ends at `pos`.
fn judge<S: Source + ?Sized>(
    codec: Codec,
    src: &S,
    pos: u64,
    keep: usize,
    page: &mut [u8],
    out: &mut Vec<u8>,
) -> io::Result<Option<Verdict>> {
    let mut decoder = Decoder::new(codec)?;
    out.clear();
    let mut kept = true;
    let mut at = pos;
    loop {
        let n = src.read_at(page, at)?;
        if n == 0 {
            return Ok((at > pos).then_some(Verdict::Damaged)); // cut short, or the end
        }
        // The page is fed only as far as the output may grow past `keep` before it is looked at:
        // a member that decodes to more is never held whole, however well it compresses.
        let mut fed = 0;
        loop {
            let room = keep.saturating_sub(out.len()).saturating_add(1);
            match decoder.feed_upto(&page[fed..n], out, room)? {
                None => return Ok(Some(Verdict::Damaged)),
                Some((used, true)) => {
                    held(out);
                    return Ok(Some(Verdict::Complete(
                        at + (fed + used) as u64 - pos,
                        kept,
                    )));
                }
                Some((used, false)) => {
                    fed += used;
                    held(out);
                    let filled = out.len() > keep;
                    if filled {
                        kept = false;
                        out.clear();
                    } else if fed < n {
                        // A decoder that takes less than it was given and has not ended takes
                        // no more.
                        return Ok(Some(Verdict::Damaged));
                    } else {
                        break; // the page is taken
                    }
                    // Its room filled: on with the rest of the page, or what it still gives.
                }
            }
        }
        at += n as u64;
    }
}

/// How [`redecode`] ended.
enum Redone {
    /// The member decoded to its end again.
    Whole,
    /// `each` stopped.
    Stopped,
    /// The bytes no longer decode as they did: the part was rewritten meanwhile.
    Cut,
}

/// Decode again the member at `pos`, `len` bytes that passed their check, giving its output to
/// `each` a page at a time.
#[allow(clippy::too_many_arguments)]
fn redecode<S: Source + ?Sized>(
    codec: Codec,
    src: &S,
    pos: u64,
    len: u64,
    keep: usize,
    page: &mut [u8],
    out: &mut Vec<u8>,
    each: &mut dyn FnMut(Item<'_>) -> bool,
) -> io::Result<Redone> {
    let mut decoder = Decoder::new(codec)?;
    let room = keep.max(1);
    let mut at = pos;
    while at < pos + len {
        let want = (pos + len - at).min(page.len() as u64) as usize;
        let n = src.read_at(&mut page[..want], at)?;
        // Given `keep` at a time at most (and what `out` has spare), as `judge` holds it.
        let mut fed = 0;
        loop {
            out.clear();
            let step = decoder.feed_upto(&page[fed..n], out, room)?;
            held(out);
            if !out.is_empty() && !each(Item::Data(Cow::Borrowed(out))) {
                return Ok(Redone::Stopped);
            }
            match step {
                Some((_, true)) => return Ok(Redone::Whole),
                Some((used, false)) if out.len() >= room => fed += used, // on with the rest
                Some((used, false)) if n > 0 && fed + used == n => break,
                _ => return Ok(Redone::Cut),
            }
        }
        at += n as u64;
    }
    Ok(if len == 0 { Redone::Whole } else { Redone::Cut })
}

/// A compressed part's bytes as items for the framer (§16.6), one at a time: `each` gets every
/// item as it is found and returns false to stop. Every member's output is one `Item::Data`.
pub fn for_each_item(codec: Codec, data: &[u8], each: &mut dyn FnMut(Item<'_>) -> bool) {
    read_items(codec, data, usize::MAX, each).expect("bytes in memory read without error");
}

/// All the items of a compressed part, owned (`for_each_item` streams them instead).
pub fn items(codec: Codec, data: &[u8]) -> Vec<Item<'static>> {
    let mut all = Vec::new();
    for_each_item(codec, data, &mut |item| {
        all.push(item.into_owned());
        true
    });
    all
}

/// One member holding `data`. An error where the codec gets no memory (`OutOfMemory`; `flate2` ends the
/// program there, for want of a third of a MiB), and for a codec that this build does not include, which
/// a caller has looked for before. gzip members have a fixed header (no name, mtime 0, OS 255); zstd
/// frames carry the content checksum (§16.8).
pub fn encode_member(codec: Codec, data: &[u8]) -> io::Result<Vec<u8>> {
    match codec {
        Codec::Gzip => {
            use std::io::Write;
            let mut out = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff".to_vec();
            let mut e = flate2::write::DeflateEncoder::new(
                out.split_off(10),
                flate2::Compression::default(),
            );
            e.write_all(data)?;
            out.extend(e.finish()?);
            out.extend(crc32fast::hash(data).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            Ok(out)
        }
        #[cfg(feature = "bzip2")]
        Codec::Bzip2 => {
            use libbz2_rs_sys::{BZ_MEM_ERROR, BZ_OK, BZ2_bzBuffToBuffCompress};
            // The library itself: `bzip2`'s own encoder ends the program where it gets no memory. The bytes
            // are the same but where the data ends just as a block is full (one length in 600,000): that
            // one puts the last byte in a block of its own.
            let level = bzip2::Compression::default();
            let most = data.len() + data.len() / 100 + 600; // what the library may need at most
            let Ok(mut len) = u32::try_from(most) else {
                // (a member of 4 GB is more than one call takes: that encoder feeds it in pieces)
                let mut e = bzip2::write::BzEncoder::new(Vec::new(), level);
                std::io::Write::write_all(&mut e, data)?;
                return e.finish();
            };
            let mut out: Vec<u8> = Vec::new();
            out.try_reserve_exact(most)?;
            // SAFETY: `out` has room for `len` bytes, and `data`, which is only read, is shorter.
            let code = unsafe {
                BZ2_bzBuffToBuffCompress(
                    out.as_mut_ptr().cast(),
                    &mut len,
                    data.as_ptr().cast_mut().cast(),
                    data.len() as u32,
                    level.level() as i32,
                    0,
                    30,
                )
            };
            match code {
                BZ_OK => {
                    // SAFETY: the library wrote `len` bytes there.
                    unsafe { out.set_len(len as usize) };
                    Ok(out)
                }
                BZ_MEM_ERROR => Err(no_memory()),
                code => Err(io::Error::other(format!("bzip2 error {code}"))),
            }
        }
        #[cfg(feature = "xz")]
        Codec::Xz => {
            use liblzma::stream::{Action, Check, Filters, LzmaOptions, Status, Stream};
            // `xz -6`, but its dictionary of 8 MiB is no larger than the data, which can use no more:
            // an encoder at work holds some 11 MiB for 1 MiB of data then, and not 23.
            let mut options = LzmaOptions::new_preset(6).map_err(xz_error)?;
            options.dict_size(data.len().clamp(4096, 8 << 20) as u32);
            let mut filters = Filters::new();
            let mut e = Stream::new_stream_encoder(filters.lzma2(&options), Check::Crc64)
                .map_err(xz_error)?;
            let mut out = Vec::new();
            loop {
                out.try_reserve(ROOM.min(data.len() + 128))?;
                let rest = &data[e.total_in() as usize..];
                let step = e.process_vec(rest, &mut out, Action::Finish);
                if step.map_err(xz_error)? == Status::StreamEnd {
                    return Ok(out);
                }
            }
        }
        #[cfg(feature = "zstd")]
        Codec::Zstd => {
            use zstd::zstd_safe::{CCtx, CParameter, compress_bound, get_error_name};
            let failed = |code| match code {
                ZSTD_NO_MEMORY => no_memory(),
                code => io::Error::other(get_error_name(code)),
            };
            let mut c = CCtx::try_create().ok_or_else(no_memory)?;
            c.set_parameter(CParameter::CompressionLevel(3))
                .and_then(|_| c.set_parameter(CParameter::ChecksumFlag(true)))
                .map_err(failed)?;
            let mut out = Vec::new();
            out.try_reserve_exact(compress_bound(data.len()))?;
            c.compress2(&mut out, data).map_err(failed)?;
            Ok(out)
        }
        #[allow(unreachable_patterns)]
        _ => Err(io::ErrorKind::Unsupported.into()),
    }
}

/// `payload` (whole records ending in `\n`) as members of at most `member_size` uncompressed
/// bytes each, ending at record boundaries; a single longer record is a member of its own
/// (§16.7). An error as [`encode_member`]'s. Several members are compressed side by
/// side (see `workers`), each as it is alone: the bytes do not depend on how many cores there are.
pub fn encode_members(codec: Codec, payload: &[u8], member_size: usize) -> io::Result<Vec<u8>> {
    let mut members = Vec::new();
    let mut start = 0;
    while start < payload.len() {
        let mut end = start;
        loop {
            let next =
                memchr::memchr(b'\n', &payload[end..]).map_or(payload.len(), |i| end + i + 1);
            if end > start && next - start > member_size {
                break;
            }
            end = next;
            if end >= payload.len() {
                break;
            }
        }
        members.push(&payload[start..end]);
        start = end;
    }
    side_by_side(&members, workers(&members), |m| encode_member(codec, m))
}

/// Each of `members` compressed (`encode`), `workers` of them at once, put together in order; the error
/// of the first that failed.
fn side_by_side(
    members: &[&[u8]],
    workers: usize,
    encode: impl Fn(&[u8]) -> io::Result<Vec<u8>> + Sync,
) -> io::Result<Vec<u8>> {
    let done: Vec<OnceLock<io::Result<Vec<u8>>>> =
        members.iter().map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(mut bytes) = members.get(i).map(|m| encode(m)) else {
                return; // no member is left
            };
            match &mut bytes {
                // Room for the largest that its bytes could be would stay taken until the last is done.
                Ok(bytes) => bytes.shrink_to_fit(),
                Err(_) => next.store(members.len(), Ordering::Relaxed), // the rest would be for nothing
            }
            let _ = done[i].set(bytes);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..workers {
            // Where the system gives no more threads, those there are do the work.
            if std::thread::Builder::new().spawn_scoped(s, work).is_err() {
                break;
            }
        }
        work();
    });
    // (one that was left is behind one that failed)
    let done: Vec<Vec<u8>> = done
        .into_iter()
        .map_while(OnceLock::into_inner)
        .collect::<io::Result<_>>()?;
    let mut out = Vec::new();
    out.try_reserve_exact(done.iter().map(Vec::len).sum())?;
    done.into_iter().for_each(|bytes| out.extend(bytes));
    Ok(out)
}

/// How many of `members` are compressed at once: one on each core, but at most one for each eight times
/// the longest (taken as 1 MiB where all are shorter), so that a scrub of one part takes no more memory than
/// in 0.2.10. An `.xz` encoder at work holds some 11 MiB for each MiB of its member, up to 93, and a
/// container made for 0.2.10 may give no more. Peaks in MiB on 32 cores (0.2.10; so): with one on each
/// core 282 for 20 MiB of text (114; 66), and 736 for 100 beside a writer (536; 503); with one for each
/// 8 MiB of text 1087 for 100 in members of 8 MiB (517; 333); with one for each eight members 802 for
/// 50 in short rows and six rows of 8 MiB (448; 307). One alone where the address space is limited
/// (`ulimit -v`, as some batch systems set it): each thread takes 64 MiB of it for itself in glibc, so
/// an encoder would find no room (a `.bz2` of 100 MiB and 1.5 GB: it failed).
fn workers(members: &[&[u8]]) -> usize {
    let sizes = members.iter().map(|m| m.len());
    let longest = sizes.clone().max().unwrap_or(0).max(1 << 20);
    let most = sizes.sum::<usize>() / longest / 8;
    if most < 2 {
        return 1; // a `set`, most often
    }
    // SAFETY: an all-zero rlimit is valid, and getrlimit only writes to it.
    let limited = unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        libc::getrlimit(libc::RLIMIT_AS, &mut limit) == 0 && limit.rlim_cur != libc::RLIM_INFINITY
    };
    if limited {
        return 1;
    }
    std::thread::available_parallelism().map_or(1, |cores| most.min(cores.get()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// [`super::decode_alone`], with memory for it.
    fn decode_alone(codec: Codec, data: &[u8]) -> Alone {
        super::decode_alone(codec, data).unwrap()
    }

    /// How the member at the start of some bytes decoded (§16.6 rule 1).
    #[derive(Debug, PartialEq, Eq)]
    enum Member {
        /// Decoded to its end and passed its check; `end` is its length in bytes.
        Complete { out: Vec<u8>, end: usize },
        /// The bytes ended before the member did.
        Short,
        /// The bytes are not a valid member.
        Bad,
    }

    /// Decode the member at the start of `data` (§16.6 rule 1).
    fn member(codec: Codec, data: &[u8]) -> Member {
        let mut out = Vec::new();
        match member_into(codec, data, &mut out) {
            Judged::Bad => Member::Bad,
            Judged::Complete(end) => Member::Complete { out, end },
            Judged::Short => Member::Short,
        }
    }

    /// A member built by the codec crates' own encoders, so decoding is tested independently of Task 6.
    fn fixture(codec: Codec, data: &[u8]) -> Vec<u8> {
        match codec {
            Codec::Gzip => {
                let mut e =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            #[cfg(feature = "bzip2")]
            Codec::Bzip2 => {
                let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            #[cfg(feature = "xz")]
            Codec::Xz => {
                let mut e = liblzma::write::XzEncoder::new(Vec::new(), 6);
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            #[cfg(feature = "zstd")]
            Codec::Zstd => {
                let mut c = zstd::bulk::Compressor::new(3).unwrap();
                c.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
                    .unwrap();
                c.compress(data).unwrap()
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("tests only use codecs this build has"),
        }
    }

    fn codecs() -> Vec<Codec> {
        [Codec::Gzip, Codec::Bzip2, Codec::Xz, Codec::Zstd]
            .into_iter()
            .filter(|c| c.supported())
            .collect()
    }

    #[test]
    fn complete_short_and_bad_members() {
        for codec in codecs() {
            let data = b"a\tx\nb\ty\n".repeat(50);
            let mut two = fixture(codec, &data);
            let first = two.len();
            two.extend(fixture(codec, b"c\tz\n"));
            assert_eq!(
                member(codec, &two),
                Member::Complete {
                    out: data.clone(),
                    end: first
                },
                "{codec:?}"
            );
            assert_eq!(member(codec, &two[..first - 3]), Member::Short, "{codec:?}");
            let mut bad = fixture(codec, &data);
            let n = bad.len();
            bad[n / 2] ^= 0xff;
            assert_eq!(member(codec, &bad), Member::Bad, "{codec:?}");
            assert!(
                matches!(decode_alone(codec, &bad), Alone::Corrupt(_)),
                "{codec:?}"
            );
            assert!(
                matches!(decode_alone(codec, &two[..first - 3]), Alone::Short(_)),
                "{codec:?}"
            );
            assert_eq!(member(codec, b"garbage!garbage!"), Member::Bad, "{codec:?}");
        }
    }

    #[test]
    fn a_failed_gzip_check_is_corrupt_with_its_output() {
        let mut g = fixture(Codec::Gzip, b"hello\n");
        let n = g.len();
        g[n - 8] ^= 1; // the stored CRC-32
        assert_eq!(member(Codec::Gzip, &g), Member::Bad);
        assert_eq!(
            decode_alone(Codec::Gzip, &g),
            Alone::Corrupt(b"hello\n".to_vec())
        );
        let mut l = fixture(Codec::Gzip, b"hello\n");
        l[n - 4] ^= 1; // the stored length
        assert_eq!(member(Codec::Gzip, &l), Member::Bad);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn a_failed_zstd_checksum_is_bad() {
        let mut z = fixture(Codec::Zstd, b"hello world hello world\n");
        let n = z.len();
        z[n - 1] ^= 1;
        assert_eq!(member(Codec::Zstd, &z), Member::Bad);
    }

    #[test]
    fn gzip_header_lengths() {
        assert_eq!(gzip_header_len(b"\x1f\x8b\x08\x00\0\0\0\0\0\xff"), Some(10));
        assert_eq!(
            gzip_header_len(b"\x1f\x8b\x08\x08\0\0\0\0\0\xffname\0rest"),
            Some(15)
        );
        assert_eq!(gzip_header_len(b"\x1f\x8b\x08\x08\0\0\0\0\0\xffname"), None);
        assert_eq!(
            gzip_header_len(b"\x1f\x8b\x08\x04\0\0\0\0\0\xff\x02\0ab"),
            Some(14)
        );
        assert_eq!(gzip_header_len(b"\x1f\x8b\x09\x00\0\0\0\0\0\xff"), None);
    }

    #[test]
    fn items_of_a_healthy_multi_member_part() {
        for codec in codecs() {
            let mut part = fixture(codec, b"a\tx\n");
            part.extend(fixture(codec, b"b\ty\n"));
            assert_eq!(
                items(codec, &part),
                vec![
                    Item::Data(b"a\tx\n".to_vec().into()),
                    Item::Data(b"b\ty\n".to_vec().into())
                ],
                "{codec:?}"
            );
        }
    }

    #[test]
    fn zero_padding_between_gzip_members_is_skipped() {
        let mut part = vec![0u8; 7];
        part.extend(fixture(Codec::Gzip, b"a\tx\n"));
        part.extend([0u8; 100]);
        part.extend(fixture(Codec::Gzip, b"b\ty\n"));
        part.extend([0u8; 3]);
        assert_eq!(
            items(Codec::Gzip, &part),
            vec![
                Item::Data(b"a\tx\n".to_vec().into()),
                Item::Data(b"b\ty\n".to_vec().into())
            ]
        );
    }

    #[test]
    fn a_cut_short_member_before_another() {
        for codec in codecs() {
            let first = fixture(codec, &b"k\tvalue\n".repeat(200));
            let mut part = first[..first.len() / 2].to_vec();
            part.extend(fixture(codec, b"z\t1\n"));
            let got = items(codec, &part);
            assert_eq!(got.len(), 3, "{codec:?}: {got:?}");
            assert!(
                matches!(&got[0], Item::CutShort { offset: 0, .. }),
                "{codec:?}"
            );
            assert_eq!(got[1], Item::Break);
            assert_eq!(got[2], Item::Data(b"z\t1\n".to_vec().into()));
        }
    }

    /// Bytes in memory read through a part reader, counting how far it read.
    struct Counting<'a> {
        data: &'a [u8],
        reached: std::cell::Cell<u64>,
    }

    impl Source for Counting<'_> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            let n = self.data.read_at(buf, offset)?;
            self.reached.set(self.reached.get().max(offset + n as u64));
            Ok(n)
        }
    }

    /// A part that shrinks once its first member has passed its check: from the `shrink_at`th read
    /// from its start on, that member has only its first `cut` bytes (a failed batch cut back from
    /// the active part while a reader holds no lock).
    struct Shrinking<'a> {
        data: &'a [u8],
        first: usize,
        cut: usize,
        shrink_at: usize,
        starts: std::cell::Cell<usize>,
    }

    impl Source for Shrinking<'_> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            if offset == 0 {
                self.starts.set(self.starts.get() + 1);
            }
            let shrunk = self.starts.get() >= self.shrink_at && (offset as usize) < self.first;
            self.data[..if shrunk { self.cut } else { self.data.len() }].read_at(buf, offset)
        }
    }

    #[test]
    fn a_damaged_member_ends_with_a_break_also_when_it_is_the_last() {
        // Its unfinished last line goes: nothing follows to join it to, and a reader must not
        // take it for a line of its own.
        for codec in codecs() {
            let whole = fixture(codec, &b"k\tvalue\n".repeat(200));
            let got = items(codec, &whole[..whole.len() / 2]);
            assert_eq!(got.len(), 2, "{codec:?}: {got:?}");
            assert!(
                matches!(&got[0], Item::CutShort { offset: 0, .. }),
                "{codec:?}"
            );
            assert_eq!(got[1], Item::Break, "{codec:?}");
        }
    }

    #[test]
    fn a_part_is_read_to_its_end_whatever_it_holds() {
        // A store's stamp says how far its last part was read: one that stayed short of the end
        // would have the part read again at every look.
        for codec in codecs() {
            let whole = [fixture(codec, &noise(50_000)), fixture(codec, b"z\t1\n")].concat();
            let n = whole.len();
            let mut bad = whole.clone();
            bad[n / 2] ^= 0xff;
            let cut = |at: usize| whole[..at].to_vec();
            let more = |end: &[u8]| [&whole[..], end].concat();
            for part in [
                cut(n),
                cut(n - 3),
                cut(n / 2),
                cut(1),
                bad,
                more(&[0; 9]),
                more(b"junk"),
                more(&codec.magic()[..1]),
                b"junk".to_vec(),
                Vec::new(),
            ] {
                let src = Prefix {
                    src: &part[..],
                    len: u64::MAX,
                };
                let end = read_items(codec, &src, usize::MAX, &mut |_| true).unwrap();
                assert_eq!(end, part.len() as u64, "{codec:?}");
            }
        }
    }

    #[test]
    fn the_end_of_a_part_is_where_its_last_read_gave_nothing_not_the_furthest_any_gave() {
        // On an SMB mount of a Linux client a file's size goes back for a moment: a page read from
        // its start holds the last member, and the read that decodes that member gives nothing. A
        // stamp up to where the first reached would never have the rows after it read.
        struct Back<'a>(&'a [u8], usize);
        impl Source for Back<'_> {
            fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
                let end = if offset == 0 { self.0.len() } else { self.1 };
                self.0[..end].read_at(buf, offset)
            }
        }
        for codec in codecs() {
            let first = fixture(codec, b"a\t1\n");
            let part = [first.clone(), fixture(codec, b"a\n")].concat();
            let mut got = Vec::new();
            let end = read_items(codec, &Back(&part, first.len()), usize::MAX, &mut |item| {
                got.push(item.into_owned());
                true
            });
            assert_eq!(got, [Item::Data(b"a\t1\n".to_vec().into())], "{codec:?}");
            assert_eq!(end.unwrap(), first.len() as u64, "{codec:?}");
        }
    }

    #[test]
    fn a_part_whose_size_goes_back_during_any_read_is_never_said_to_be_read_whole() {
        // The reads numbered `from` to `to` see the part as it was before its last three members
        // came, the first of them longer than a page: whenever that is, the end said is the part's
        // own only where the last member was given.
        struct Flicker<'a> {
            data: &'a [u8],
            old: usize,
            reads: std::cell::Cell<usize>,
            during: std::ops::Range<usize>,
        }
        impl Source for Flicker<'_> {
            fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
                let nth = self.reads.replace(self.reads.get() + 1);
                let back = self.during.contains(&nth);
                self.data[..if back { self.old } else { self.data.len() }].read_at(buf, offset)
            }
        }
        for codec in codecs() {
            let first = fixture(codec, b"a\t1\n");
            let big = fixture(codec, &noise(8_000));
            assert!(big.len() > PAGE, "{codec:?}");
            let (next, last) = (fixture(codec, b"z\t1\n"), fixture(codec, b"a\n"));
            let part = [first.clone(), big, next, last].concat();
            let mut whole = 0;
            for from in 0..16 {
                for to in from..16 {
                    let src = Flicker {
                        data: &part,
                        old: first.len(),
                        reads: 0.into(),
                        during: from..to,
                    };
                    let mut given = false;
                    let end = read_items(codec, &src, usize::MAX, &mut |item| {
                        given = item == Item::Data(b"a\n".to_vec().into());
                        true
                    });
                    if end.unwrap() == part.len() as u64 {
                        assert!(given, "{codec:?}, {from}..{to}");
                        whole += 1;
                    }
                }
            }
            assert!(whole >= 16, "{codec:?}: {whole}"); // (those that saw no older size at least)
        }
    }

    #[test]
    fn a_member_that_shrinks_between_its_two_passes_is_cut_short_and_ends_with_a_break() {
        // Judged complete, then given again a page at a time: bytes that end sooner are reported,
        // and the member's unfinished line goes, as for any damaged member; the next member is
        // read as it was.
        for codec in codecs() {
            // longer than a page of compressed bytes and than a bzip2 block, so that it is judged as it is read
            let first = fixture(codec, &noise(50_000));
            assert!(first.len() > PAGE, "{codec:?}");
            let part = [first.clone(), fixture(codec, b"z\t1\n")].concat();
            let src = Shrinking {
                data: &part,
                first: first.len(),
                cut: first.len() / 2,
                // the reads from the start: gzip looks for padding, the judging, the second pass
                shrink_at: if codec == Codec::Gzip { 3 } else { 2 },
                starts: 0.into(),
            };
            let mut got = Vec::new();
            read_items(codec, &src, 100, &mut |item| {
                got.push(item.into_owned());
                true
            })
            .unwrap();
            let kinds: Vec<String> = got
                .iter()
                .map(|i| match i {
                    Item::Data(d) => format!("Data({})", d.len()),
                    Item::CutShort { offset, out } => format!("CutShort({offset}, {})", out.len()),
                    Item::Corrupt { offset, out } => format!("Corrupt({offset}, {})", out.len()),
                    Item::Break => "Break".into(),
                })
                .collect();
            assert!(got.len() >= 3, "{codec:?}: {kinds:?}");
            let n = got.len();
            let cut = Item::CutShort {
                offset: 0,
                out: Vec::new().into(),
            };
            assert_eq!(
                got[n - 3..],
                [cut, Item::Break, Item::Data(b"z\t1\n".to_vec().into())],
                "{codec:?}: {kinds:?}"
            );
        }
    }

    /// Rows of pseudo-random hex, which compress little.
    fn noise(n: usize) -> Vec<u8> {
        let mut x: u64 = 1;
        (0..n)
            .flat_map(|i| {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                format!("k{i}\t{x:016x}\n").into_bytes()
            })
            .collect()
    }

    /// `items` with each run of `Item::Data` joined into one.
    fn glue(items: Vec<Item<'static>>) -> Vec<Item<'static>> {
        let mut out: Vec<Item<'static>> = Vec::new();
        for item in items {
            match (item, out.last_mut()) {
                (Item::Data(d), Some(Item::Data(last))) => last.to_mut().extend_from_slice(&d),
                (item, _) => out.push(item),
            }
        }
        out
    }

    /// Every item a part reader keeping `keep` bytes of a member gives.
    fn read_all(codec: Codec, data: &[u8], keep: usize) -> Vec<Item<'static>> {
        let mut all = Vec::new();
        read_items(codec, data, keep, &mut |item| {
            all.push(item.into_owned());
            true
        })
        .unwrap();
        all
    }

    #[test]
    fn a_member_longer_than_what_is_kept_is_given_in_pieces_once_it_passed_its_check() {
        for codec in codecs() {
            // more than one bzip2 block (900 kB), which gives its output whole
            let big = noise(50_000);
            let part = [
                fixture(codec, b"a\tx\n"),
                fixture(codec, &big),
                fixture(codec, b"z\t1\n"),
            ]
            .concat();
            assert_eq!(items(codec, &part).len(), 3, "{codec:?}");
            let got = read_all(codec, &part, 1000);
            assert!(got.len() > 3, "{codec:?}: {} items", got.len());
            let data: Vec<u8> = got
                .iter()
                .flat_map(|i| match i {
                    Item::Data(d) => d.to_vec(),
                    other => panic!("{codec:?}: {other:?}"),
                })
                .collect();
            assert_eq!(
                data,
                [&b"a\tx\n"[..], &big, b"z\t1\n"].concat(),
                "{codec:?}"
            );
        }
    }

    #[test]
    fn what_is_kept_changes_no_item_of_a_damaged_part() {
        // The damage of §16.6 is judged the same whatever part of a member is held: a member cut
        // short before another, a corrupt one in the middle, a cut tail, gzip's zero padding.
        for codec in codecs() {
            let big = noise(5_000);
            let a = fixture(codec, &big);
            let mut corrupt = fixture(codec, &big);
            let n = corrupt.len();
            if codec == Codec::Gzip {
                corrupt[n - 8] ^= 1
            } else {
                corrupt[n / 2] ^= 0xff
            }
            let z = fixture(codec, b"z\t1\n");
            let mut parts = vec![
                [&a[..a.len() / 2], &z[..]].concat(),
                [&a[..], &corrupt, &z].concat(),
                [&a[..], &z, &a[..a.len() - 5]].concat(),
                Vec::new(),
            ];
            if codec == Codec::Gzip {
                parts.push([&a[..], &[0u8; 70_000], &z].concat());
            }
            for (i, part) in parts.iter().enumerate() {
                let want = glue(items(codec, part));
                for keep in [0, 100, 70_000] {
                    assert_eq!(
                        glue(read_all(codec, part, keep)),
                        want,
                        "{codec:?} part {i} keep {keep}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_read_that_stops_at_the_first_member_reads_no_further_than_it_needs() {
        for codec in codecs() {
            let first = fixture(codec, b"a\tx\n");
            let rest = fixture(codec, &noise(50_000));
            assert!(rest.len() > 4 * PAGE, "{codec:?}");
            let part = [&first[..], &rest].concat();
            let src = Counting {
                data: &part,
                reached: std::cell::Cell::new(0),
            };
            let mut seen = 0;
            read_items(codec, &src, usize::MAX, &mut |_| {
                seen += 1;
                false
            })
            .unwrap();
            assert_eq!(seen, 1, "{codec:?}");
            assert!(
                src.reached.get() <= (first.len() + PAGE) as u64,
                "{codec:?}: read {} of {} bytes",
                src.reached.get(),
                part.len()
            );
        }
    }

    /// A member that compresses at the formats' best ratios (deflate 1032 to one, zstd far
    /// more): one 64 KiB page of it decoded at once was 64 MiB of output for deflate, 2 GiB for
    /// zstd, before the read looked at it. A read that keeps 1 MiB holds no more than a few.
    #[test]
    fn a_read_that_keeps_little_holds_little_of_a_member_that_compresses_well() {
        let zeros = vec![0u8; 16 << 20];
        for codec in codecs() {
            let data = encode_member(codec, &zeros).unwrap();
            HELD.with(|h| h.set(0));
            let (mut total, mut largest) = (0, 0);
            read_items(codec, &data[..], 1 << 20, &mut |item| {
                if let Item::Data(out) = item {
                    total += out.len();
                    largest = largest.max(out.len());
                }
                true
            })
            .unwrap();
            assert_eq!(total, zeros.len(), "{codec:?}: every byte, in pieces");
            let held = HELD.with(|h| h.get()).max(largest);
            assert!(held < 3 << 20, "{codec:?} held {held} bytes at once");
        }
    }

    #[test]
    fn a_corrupt_member_in_the_middle() {
        for codec in codecs() {
            let a = fixture(codec, b"a\tx\n");
            let mut b = fixture(codec, &b"b\ty\n".repeat(100));
            let n = b.len();
            // gzip: break the stored CRC-32, a sure check failure; the others: a byte in the middle.
            if codec == Codec::Gzip {
                b[n - 8] ^= 1
            } else {
                b[n / 2] ^= 0xff
            }
            let mut part = a.clone();
            part.extend(&b);
            part.extend(fixture(codec, b"c\tz\n"));
            let got = items(codec, &part);
            assert_eq!(got[0], Item::Data(b"a\tx\n".to_vec().into()), "{codec:?}");
            assert!(
                matches!(&got[1], Item::Corrupt { offset, .. } if *offset == a.len()),
                "{codec:?}: {got:?}"
            );
            assert_eq!(got[2], Item::Break, "{codec:?}");
            assert_eq!(got[3], Item::Data(b"c\tz\n".to_vec().into()), "{codec:?}");
        }
    }

    #[test]
    fn gzip_padding_after_an_unfinished_header_is_not_its_own() {
        // The header's own zero bytes run into the padding: its end lies past the last non-zero byte.
        let mut region = b"\x1f\x8b\x08".to_vec();
        region.extend([0u8; 40]);
        assert_eq!(gzip_keep(&region), 3);
        assert_eq!(gzip_keep(b"\x1f\x8b\x08\x00\x01"), 5); // no trailing zeros: all of it
    }

    #[test]
    fn gzip_zeros_that_complete_a_begun_trailer_are_its_own() {
        let full = fixture(Codec::Gzip, b"hello\n");
        let cut = full.len() - 5; // the deflate data and 3 trailer bytes
        assert!(
            full[cut - 1] != 0,
            "fixture precondition: the last kept byte is not zero"
        );
        let mut region = full[..cut].to_vec();
        region.extend([0u8; 10]);
        assert_eq!(gzip_keep(&region), cut + 5);
    }

    #[test]
    fn encoded_members_decode_back() {
        for codec in codecs() {
            let data = b"a\tx\nb\ty\n";
            let m = encode_member(codec, data).unwrap();
            assert_eq!(
                member(codec, &m),
                Member::Complete {
                    out: data.to_vec(),
                    end: m.len()
                },
                "{codec:?}"
            );
        }
    }

    #[test]
    fn gzip_members_have_a_fixed_header() {
        let m = encode_member(Codec::Gzip, b"x\n").unwrap();
        assert_eq!(&m[..10], b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff");
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_frames_carry_a_checksum() {
        let m = encode_member(Codec::Zstd, b"x\n").unwrap();
        assert_ne!(
            m[4] & 0x04,
            0,
            "frame header descriptor has the content checksum flag"
        );
    }

    #[test]
    fn members_split_at_record_boundaries() {
        let payload: Vec<u8> = (0..100)
            .flat_map(|i| format!("k{i:03}\t{}\n", "v".repeat(20)).into_bytes())
            .collect();
        for codec in codecs() {
            let all = encode_members(codec, &payload, 300).unwrap();
            let got = items(codec, &all);
            let outs: Vec<&Cow<[u8]>> = got
                .iter()
                .map(|i| match i {
                    Item::Data(d) => d,
                    other => panic!("{other:?}"),
                })
                .collect();
            assert!(outs.len() > 5, "{codec:?}");
            assert!(
                outs.iter().all(|o| o.len() <= 300 && o.ends_with(b"\n")),
                "{codec:?}"
            );
            assert_eq!(
                outs.iter()
                    .flat_map(|o| o.iter())
                    .copied()
                    .collect::<Vec<u8>>(),
                payload,
                "{codec:?}"
            );
        }
    }

    #[test]
    fn members_compressed_side_by_side_come_in_order_each_as_it_is_alone() {
        // Members that take unlike times: the first is by far the largest, so later ones are done before it.
        let rows = |n: usize, v: usize| format!("k{n:03}\t{}\n", "v\\w".repeat(v));
        let pieces: Vec<String> = (0..80).map(|i| rows(i, 20_000 >> (i % 20))).collect();
        let members: Vec<&[u8]> = pieces.iter().map(String::as_bytes).collect();
        for codec in codecs() {
            let alone: Vec<u8> = members
                .iter()
                .flat_map(|m| encode_member(codec, m).unwrap())
                .collect();
            let all = side_by_side(&members, 8, |m| encode_member(codec, m));
            assert!(all.unwrap() == alone, "{codec:?}");
        }
    }

    #[test]
    fn a_member_that_cannot_be_compressed_fails_them_all_with_its_error() {
        // One thread finds no memory, whichever it is, and the others are done with theirs, or never begin.
        let pieces: Vec<String> = (0..80).map(|i| format!("k{i}\n")).collect();
        let members: Vec<&[u8]> = pieces.iter().map(String::as_bytes).collect();
        for workers in [1, 8] {
            for bad in [0, 40, 79] {
                let all = side_by_side(&members, workers, |m| match m == members[bad] {
                    true => Err(io::ErrorKind::OutOfMemory.into()),
                    false => encode_member(Codec::Gzip, m),
                });
                assert_eq!(all.unwrap_err().to_string(), "out of memory", "{bad}");
            }
        }
    }

    #[test]
    fn a_member_s_bytes_are_those_the_codec_crates_own_encoders_make() {
        // As up to 0.2.11, where these made them: others would have the first scrub after an upgrade write
        // every store anew. (The longest takes two `.bz2` blocks.)
        let text = noise(40_000);
        for codec in codecs().into_iter().filter(|&c| c != Codec::Gzip) {
            for n in [0, 1, 5_000, text.len()] {
                #[allow(unused_mut)]
                let mut theirs = fixture(codec, &text[..n]);
                #[cfg(feature = "xz")]
                if codec == Codec::Xz {
                    use liblzma::stream::{Check, Filters, LzmaOptions, Stream};
                    let mut options = LzmaOptions::new_preset(6).unwrap();
                    options.dict_size(n.max(4096) as u32);
                    let mut filters = Filters::new();
                    let stream = Stream::new_stream_encoder(filters.lzma2(&options), Check::Crc64);
                    let mut e = liblzma::write::XzEncoder::new_stream(Vec::new(), stream.unwrap());
                    e.write_all(&text[..n]).unwrap();
                    theirs = e.finish().unwrap();
                }
                assert!(
                    encode_member(codec, &text[..n]).unwrap() == theirs,
                    "{codec:?}, {n} bytes"
                );
            }
        }
    }

    #[test]
    fn little_is_compressed_on_few_cores() {
        // An encoder in `.xz` holds 11 MiB for a member of 1 MiB: one on each core for a store of 20 MiB took
        // more than twice the memory of the whole scrub in 0.2.10.
        let block = vec![0; 8 << 20];
        let of = |n: usize, mib: usize| vec![&block[..mib << 20]; n];
        assert_eq!(workers(&[]), 1);
        assert_eq!(workers(&of(15, 1)), 1);
        assert!(workers(&of(20, 1)) <= 2);
        // It holds 93 for one of 8 MiB (`#_member_size_#`, or a long row), and long rows can lie side by side.
        assert_eq!(workers(&of(12, 8)), 1);
        assert_eq!(workers(&[of(50, 1), of(6, 8)].concat()), 1);
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        let many = workers(&of(1024, 1));
        assert!(many == cores.min(128) || many == 1, "{many} on {cores}"); // (1: under `ulimit -v`)
    }

    #[test]
    fn a_record_longer_than_the_size_is_its_own_member() {
        let payload = [b"short\n".to_vec(), vec![b'x'; 1000], b"\nend\n".to_vec()].concat();
        let all = encode_members(Codec::Gzip, &payload, 100).unwrap();
        let got = items(Codec::Gzip, &all);
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[1],
            Item::Data([vec![b'x'; 1000], b"\n".to_vec()].concat().into())
        );
    }

    #[test]
    fn empty_payload_is_no_member() {
        assert_eq!(
            encode_members(Codec::Gzip, b"", 100).unwrap(),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn a_long_unterminated_gzip_name_is_judged_in_linear_time() {
        // FNAME set, then 200 KB without its terminating zero: the header never completes.
        let mut data = b"\x1f\x8b\x08\x08\0\0\0\0\0\xff".to_vec();
        data.extend(std::iter::repeat_n(b'a', 200_000));
        let started = std::time::Instant::now();
        assert_eq!(member(Codec::Gzip, &data), Member::Short);
        assert_eq!(decode_alone(Codec::Gzip, &data), Alone::Short(Vec::new()));
        assert_eq!(gzip_header_len(&data), None);
        assert!(
            started.elapsed().as_millis() < 500,
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_long_cut_short_member_decodes_alone_in_large_steps() {
        for codec in codecs() {
            let data: Vec<u8> = (0..400_000u32)
                .flat_map(|i| format!("k{i}\tv{}\n", i % 97).into_bytes())
                .collect();
            let full = fixture(codec, &data);
            let cut = &full[..full.len() * 9 / 10];
            let started = std::time::Instant::now();
            let Alone::Short(out) = decode_alone(codec, cut) else {
                panic!("{codec:?}: not short")
            };
            assert!(
                data.starts_with(&out) && out.len() > data.len() / 2,
                "{codec:?}"
            );
            assert!(
                started.elapsed().as_secs() < 3,
                "{codec:?}: took {:?}",
                started.elapsed()
            );
        }
    }

    #[cfg(feature = "xz")]
    #[test]
    fn the_byte_that_fails_takes_its_output_with_it() {
        // A corrupt xz member from the differential harness (seed 192): fed a byte at a time,
        // byte 198 decodes the `\n` that ends `k1,ü<LF>#\r` and fails in the same call. The
        // runner's oracle raises there and loses that call's output, so the line stays an
        // uncommitted tail (§16.6 rule 2); keeping the `\n` committed a row TSVZ.py never reads.
        let hex = "fd377a585a000004e6d6b4460200210116000000742fe5a3e000d0ffa85d0016080c10201dfe4563de2fab4affa95f4ff69ca40597288158e95387200d99a217c32a53cc3ecf1bdb015a6e50cfd3eda358917aa0e4d55d5e14bcecdad52799275d2d743b9fae2572083238cd95836d862e677ed36f7941b64ed044e055915f9e7c41a197d6b455b9a6b2e81ea1c41107cc6d7389d51ae5a295713f67cc468b06cede5f249a1eaaeb339689a8df773d9d7920ce5d4cea786a3793bd889dc25523d5f9c89e939d0000a17c4d921b6e786b0001c401d1010000041566ebb1c467fb020000000004595a";
        let member: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let Alone::Corrupt(out) = decode_alone(Codec::Xz, &member) else {
            panic!("not corrupt")
        };
        assert!(
            out.ends_with("k1,ü<LF>#\r".as_bytes()),
            "{:?}",
            String::from_utf8_lossy(&out[out.len().saturating_sub(24)..])
        );
    }

    #[cfg(all(feature = "xz", target_os = "linux"))]
    #[test]
    fn an_xz_member_demanding_a_huge_dictionary_is_not_allocated() {
        // A legacy .lzma header (the xz codec auto-detects it) declaring a 4 GiB dictionary: the
        // decoder must refuse it rather than reserve 4 GiB for 20 bytes (found by cargo fuzz).
        fn vm_peak_kib() -> u64 {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|l| l.starts_with("VmPeak:")).unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        }
        let data = [
            0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0x80, 0x00, 0x00, 0xef,
        ];
        let before = vm_peak_kib();
        assert_eq!(member(Codec::Xz, &data), Member::Bad);
        assert!(matches!(decode_alone(Codec::Xz, &data), Alone::Corrupt(_)));
        let grown = vm_peak_kib() - before;
        assert!(
            grown < 2 * 1024 * 1024,
            "decoding 18 bytes reserved {grown} KiB"
        );
    }

    #[test]
    fn a_gzip_header_with_reserved_flags_is_corrupt() {
        // A damaged flag byte (found by the differential harness): zlib rejects reserved flags.
        let mut m = fixture(Codec::Gzip, b"hello\n");
        m[3] = 0xff;
        assert_eq!(member(Codec::Gzip, &m), Member::Bad);
        assert!(matches!(decode_alone(Codec::Gzip, &m), Alone::Corrupt(_)));
        assert_eq!(gzip_header_len(&m), None);
    }

    #[test]
    fn a_gzip_header_crc_is_checked() {
        let body = &fixture(Codec::Gzip, b"hello\n")[10..];
        let header = b"\x1f\x8b\x08\x02\0\0\0\0\0\xff";
        let crc16 = (crc32fast::hash(header) & 0xffff) as u16;
        let good = [&header[..], &crc16.to_le_bytes(), body].concat();
        assert!(matches!(
            member(Codec::Gzip, &good),
            Member::Complete { .. }
        ));
        let bad = [&header[..], &(crc16 ^ 1).to_le_bytes(), body].concat();
        assert_eq!(member(Codec::Gzip, &bad), Member::Bad);
    }
}
