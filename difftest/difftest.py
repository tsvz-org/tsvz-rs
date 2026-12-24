#!/usr/bin/env python3
"""Differential test: random stores must read the same in tsvz-rs and in TSVZ.py.

Each seed builds a store from random lines (markers valid and invalid, tokens and bare `<`,
CRLF, zero fill, invalid UTF-8, tombstones, empty keys, checksum segments right and wrong,
a byte-order mark, a torn tail), split over one to three parts, some of them compressed
(gzip, bzip2, xz, and zstd when this Python has it) with members cut short, corrupted or, for
gzip, padded. Both tools then answer the same reads, compared byte for byte: tsvz-rs pads
rows to the store's width as TSVZ.py does (§3.6 lets a reader pad). `read`, `verify` and
`parts` are also run on a pseudo-terminal of fixed width, and their tables compared exactly,
and `read` with a `-d` that the strict extension overrides (§20.7.1).

With --loose, each seed builds a loose file instead (`.tsv .csv .psv .nsv`, some compressed):
keys and cells with whitespace at their end, `<sep>` `<LF>` `</sep/>` `</LF/>` tokens,
`#_defaults_#` lines, comments, keys of only whitespace, CRs, NULs, a byte-order mark, invalid
UTF-8, rows wider and narrower than the column count, one-column files and an unterminated last
line. Half the seeds draw for the readers' state instead: line 1 a comment, empty, a header row or
a row, rows narrower and wider than the column count, keys alone, `#_defaults_#` lines that hold a
value (narrower ones too) and resets. tsvz-rs reads them by TSVZ.py's rules (§20.2.4 leaves the
data semantics to the implementation), so the reads must agree byte for byte; then a copy is
changed by tsvz-rs (a `delete` of a key it holds, a `set` of a new one) and TSVZ.py must read the
copy as the original with that change, as tsvz-rs reads it; its strict library read must read a `set`
as TSVZ.py's own, which must leave the same bytes in a plain file. With --scrub as well, the copy is
scrubbed instead, and TSVZ.py's library reads, loaded in this process, must read it as the
original too (strict or not, given no header or the header line 1 holds, or lenient given
another), as must TSVZ.py's command line given line 1 for its `--x-header`. A reader given a
header that counts one column where the command line counts more is not compared: the scrub does
not follow it.

With --scrub, each seed's store is also scrubbed by tsvz-rs, in place for one part and by a
snapshot of the parts before the active one for several (§19.2), on a copy: TSVZ.py, and
tsvz-rs, must then read the copy exactly as they read the original (§19.4), padding aside
(§3.6). A scrub that is refused (exit 1) is counted, not compared.

With --handler, each seed's store is served by `tsvz serve`, so tsvz-rs's operations go through
its handler (§20.8), while TSVZ.py still reads the files (`--x-direct`): what a handler answers
must be what the files give (§20.8.1, §21.8.5).

usage: python3 difftest/difftest.py --rust target/release/tsvz [--tsvz ../TSVZ/TSVZ.py]
                                    [--seeds 0:200] [--keep DIR] [--handler] [--scrub] [--loose]
Exit status: 0 when every seed agrees, 1 when one does not (its files are kept).
"""
import argparse
import bz2
import contextlib
import gzip
import importlib.util
import io
import lzma
import os
import random
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import zlib

try:
    from compression import zstd as _zstd  # Python 3.14+
except ImportError:
    _zstd = None

CODECS = {
    'gz': lambda data: gzip.compress(data, mtime=0),
    'bz2': bz2.compress,
    'xz': lzma.compress,
}
if _zstd is not None:
    CODECS['zst'] = lambda data: _zstd.compress(data, options={_zstd.CompressionParameter.checksum_flag: 1})

DELIMITERS = {'tsvz': '\t', 'csvz': ',', 'psvz': '|', 'nsvz': '\0'}
TOKENS = ['<sep>', '<LF>', '<CR>', '<NUL>', '<lt>', '<#>', '<TAB>', '<', '<lf>']
KEYS = ['a', 'b', 'c', 'k1', 'k2', '<#>x', ' sp', 'tr ', 'ü', '']
MARKERS = [
    ('#_defaults_#', lambda r: [cell(r) for _ in range(r.randint(0, 3))]),
    ('#_strip_trailing_whites_#', lambda r: [r.choice(['true', 'false', 'maybe', ''])]),
    ('#_fill_empty_with_default_#', lambda r: [r.choice(['true', 'false', 'yes', 'no'])]),
    ('#_return_defaults_when_missing_#', lambda r: [r.choice(['true', 'false'])]),
    ('#_version_#', lambda r: [r.choice(['1', '2', '0', 'x'])]),
    ('#_on_corruption_#', lambda r: [r.choice(['recover', 'skip', 'stop', 'recover'])]),
    ('#__ext__#', lambda r: ['v']),
    ('#_rotate_#', lambda r: [r.choice(['keep', 'rename', 'delete'])]),
    ('#_DEFAULTS_#', lambda r: ['up']),
]


def cell(rng):
    parts = [rng.choice(['x', 'yy', 'ü', ' ', '', '#', '|', ',']) for _ in range(rng.randint(0, 3))]
    if rng.random() < 0.3:
        parts.insert(rng.randint(0, len(parts)), rng.choice(TOKENS))
    text = ''.join(parts)
    return text + '  ' if rng.random() < 0.1 else text


def line(rng, d):
    r = rng.random()
    if r < 0.08:
        return rng.choice(['#comment', '#name' + d + 'age', '#'])
    if r < 0.22:
        key, values = rng.choice(MARKERS)
        return d.join([key] + values(rng))
    key = rng.choice(KEYS)
    if rng.random() < 0.15:
        return key
    return d.join([key] + [cell(rng) for _ in range(rng.randint(1, 3))])


def body(rng, d, n, checksums):
    lines = [line(rng, d).encode('utf-8') for _ in range(n)]
    out = []
    for raw in lines:
        r = rng.random()
        if r < 0.03:
            raw = b'\0\0' + raw  # zero fill
        elif r < 0.05:
            raw += b'\xff\xfe'  # invalid UTF-8
        out.append(raw + (b'\r\n' if rng.random() < 0.1 else b'\n'))
    if checksums and out:
        # crc32 segments: the first marker arms; later ones carry the right digest, or a wrong one.
        marks = sorted(rng.sample(range(len(out) + 1), min(3, len(out) + 1)))
        with_marks, segment, armed = [], b'', False
        for i, raw in enumerate(out + [None]):
            if i in marks:
                value = 'ignored'
                if armed:
                    value = '%08x' % (zlib.crc32(segment) & 0xffffffff) if rng.random() < 0.7 else '00000000'
                with_marks.append(('#_checksum_crc32_#' + d + value + '\n').encode())
                segment, armed = b'', True
            if raw is not None:
                with_marks.append(raw)
                segment += raw
        out = with_marks
    data = b''.join(out)
    if rng.random() < 0.05:
        data = b'\xef\xbb\xbf' + data
    if rng.random() < 0.2:
        data += b'torn' + d.encode()
    return data


def compressed_part(rng, data, suffix):
    cuts = sorted(rng.sample(range(len(data) + 1), min(2, len(data) + 1)))
    out, prev = b'', 0
    for cut in cuts + [len(data)]:
        member = CODECS[suffix](data[prev:cut])
        prev = cut
        r = rng.random()
        if r < 0.1:
            member = member[:rng.randint(10, len(member))]  # cut short
        elif r < 0.2:
            b = bytearray(member)
            b[rng.randrange(len(b))] ^= 0xff  # corrupt
            member = bytes(b)
        out += member
        if suffix == 'gz' and rng.random() < 0.1:
            out += b'\0' * rng.randint(1, 20)  # padding
    return out


def make(rng, directory):
    ext = rng.choice(['tsvz', 'tsvz', 'csvz', 'psvz', 'nsvz'])
    d = DELIMITERS[ext]
    store = os.path.join(directory, 's.' + ext)
    count = rng.choice([1, 1, 1, 2, 3])
    names = ([] if rng.random() < 0.3 else ['s.' + ext])
    names += ['s.%s.%s' % (ext, o) for o in rng.sample(['1', 'a', 'B', '10', '002', 'ff'], count)]
    for name in names[:count]:
        data = body(rng, d, rng.randint(0, 25), checksums=count == 1)
        if rng.random() < 0.3:
            suffix = rng.choice(sorted(CODECS))
            name, data = name + '.' + suffix, compressed_part(rng, data, suffix)
            if name == 's.%s.%s' % (ext, suffix):
                store = os.path.join(directory, name)  # a compressed part 0 is named by its path
        with open(os.path.join(directory, name), 'wb') as f:
            f.write(data)
    return store, d


LOOSE_DELIMITERS = {'tsv': '\t', 'csv': ',', 'psv': '|', 'nsv': '\0'}
LOOSE_KEYS = ['a', 'b', 'c', 'a ', 'b\r', ' ', '  ', 'k<sep>1', 'x<LF>', '#_defaults_#', '#_defaults_# ',
              '#_defaults_#x', '\0a', 'a\0', 'ü', '<', 'z</sep/>']
LOOSE_CELLS = ['1', '2', '', ' ', 'v ', 'P', '<sep>', '</LF/>', 'q<LF>r', '<lt>', '\r', 'x\0', '\u3000']


def loose_line(rng, d):
    """One line of a loose file, without its end."""
    roll = rng.random()
    if roll < 0.08:
        return rng.choice(['#c', '#h' + d + 'v', '', '\0\0', '#'])
    key = rng.choice(LOOSE_KEYS)
    cells = [rng.choice(LOOSE_CELLS) for _ in range(rng.choice([0, 1, 1, 1, 2, 2, 3, 4]))]
    return d.join([key] + cells)


def make_loose(rng, directory):
    ext = rng.choice(['tsv', 'tsv', 'csv', 'psv', 'nsv'])
    d = LOOSE_DELIMITERS[ext]
    one = rng.random() < 0.2  # a one-column file: keys alone, but for some lines
    lines = []
    for _ in range(rng.randint(0, 14)):
        line = loose_line(rng, d)
        if one and rng.random() < 0.8:
            line = line.split(d)[0]
        lines.append(line + rng.choice(['\n', '\n', '\n', '\n', '\r\n', '\r\r\n']))
    data = ''.join(lines).encode('utf-8')
    if lines and rng.random() < 0.3:
        data = data.rstrip(b'\n')  # an unterminated last line
    if rng.random() < 0.1:
        data = b'\xef\xbb\xbf' + data
    if rng.random() < 0.1:
        data = data.replace(b'1', b'\xff', 1)
    name = 's.' + ext
    if rng.random() < 0.25:
        suffix = rng.choice(sorted(CODECS))
        name, data = name + '.' + suffix, CODECS[suffix](data)
    store = os.path.join(directory, name)
    with open(store, 'wb') as f:
        f.write(data)
    return store, d


LOOSE_OPS = [['read'], ['len'], ['keys'], ['get', 'a', 'zz', 'a  ', ' ', 'b', 'k\t1', '#_defaults_#']]

STATE_KEYS = ['a', 'b', 'c', 'd', 'e', 'Name']
STATE_VALUES = ['0', '1', '2', '9', 'x', '', '']
STATE_DEFAULTS = ['P', 'Q', '', '']


def make_loose_state(rng, directory):
    """A loose file drawn for the state its readers keep (the column count, the `#_defaults_#` in force, line 1
    as a header): line 1 a comment, empty, a header row of the column count or another, a `#_defaults_#` line or a
    key alone, or (3 draws in 10) none of those, so that the first line the rest of the file draws is line 1, a
    row in most seeds; rows narrower and wider than the column count, keys alone and with empty cells,
    `#_defaults_#` lines that hold a value (narrower ones too) and resets; messier ones with blanks at a
    cell's end, NULs, CRs, a byte-order mark and an unterminated last line; some compressed."""
    d = rng.choice(['\t', '\t', '\t', '\t', '\t', ',', ',', '\0'])
    width = rng.choice([1, 2, 3, 3, 3, 4])
    keys = STATE_KEYS[:rng.choice([2, 3, 4, 5, 6])]
    messy = rng.random() < 0.3

    def cells(n, values):
        return [rng.choice(values) for _ in range(n)]

    lines = []
    first = rng.choice(['comment', 'blank', 'header', 'header', 'header-other', 'data', 'data', 'defaults', 'bare',
                        'none'])
    if first == 'comment':
        lines.append(rng.choice(['#h', '#Name' + d + 'v']))
    elif first == 'blank':
        lines.append('')
    elif first == 'header':
        lines.append(d.join(['Name'] + ['v%d' % i for i in range(1, width)]))
    elif first == 'header-other':
        lines.append(d.join(['Name'] + ['v%d' % i for i in range(1, max(1, width + rng.choice([-1, 1, 2])))]))
    elif first == 'defaults':
        lines.append(d.join(['#_defaults_#'] + cells(max(1, width - 1), ['P', 'Q', ''])))
    elif first == 'bare':
        lines.append(rng.choice(keys))
    for _ in range(rng.randint(1, 30)):
        r = rng.random()
        key = rng.choice(keys)
        if r < 0.04:
            lines.append(rng.choice(['#c', '#']))
        elif r < 0.07:
            lines.append('')
        elif r < 0.12:
            lines.append('#_defaults_#' + rng.choice(['', '', d, d * (width - 1) if width > 1 else '']))
        elif r < 0.20:
            n = max(1, rng.choice([1, 2, width - 1, width - 1, width - 1, width, width - 2]))
            lines.append(d.join(['#_defaults_#'] + cells(n, STATE_DEFAULTS)))
        elif r < 0.28:
            lines.append(key)
        elif r < 0.31:
            lines.append(key + d * rng.choice([1, max(1, width - 1)]))
        elif r < 0.33 and width == 1:
            lines.append(d.join([key] + cells(rng.choice([1, 2]), STATE_VALUES)))
        else:
            n = max(1, rng.choice([1, 2, width, width, width, width, width - 1, width + 1, width + 2]))
            if width == 1 and rng.random() < 0.7:
                n = 1
            lines.append(d.join([key] + cells(n - 1, STATE_VALUES)))
    if messy:
        def mess(line):
            if line and not line.startswith('#') and rng.random() < 0.15:
                split = line.split(d)
                i = rng.randrange(len(split))
                split[i] += rng.choice([' ', '  ', '\u3000'])
                line = d.join(split)
            if rng.random() < 0.04:
                line = '\0' + line
            if rng.random() < 0.12:
                line += '\r'
            return line
        lines = [mess(line) for line in lines]
    text = '\n'.join(lines)
    if rng.random() < 0.8:
        text += '\n'
    elif messy and rng.random() < 0.3:
        text += '\0'
    data = text.encode('utf-8')
    if messy and rng.random() < 0.1:
        data = b'\xef\xbb\xbf' + data
    name = 's.' + {',': 'csv', '\0': 'nsv'}.get(d, 'tsv')
    if rng.random() < 0.25:
        suffix = rng.choice(sorted(CODECS))
        name, data = name + '.' + suffix, CODECS[suffix](data)
    store = os.path.join(directory, name)
    with open(store, 'wb') as f:
        f.write(data)
    return store, d


def load_library(path):
    """TSVZ.py at `path` as a module, for its library reads."""
    spec = importlib.util.spec_from_file_location('tsvz_py_library', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def library_read(library, store, d, strict, header):
    """A TSVZ.py library read of `store` (`readTabularFile`): its keys and rows in order, or `['raised', the name of
    the exception's type]`."""
    said = io.StringIO()
    try:
        with contextlib.redirect_stdout(said), contextlib.redirect_stderr(said):
            rows = library.readTabularFile(store, strict=strict, delimiter=d, header=header, teeLogger=None)
    except Exception as e:
        return ['raised', type(e).__name__]
    return [[key, list(row)] for key, row in rows.items()]


def keyed_cells(text, d):
    """Per line of `text`, its cells as a reader counts them, or None for a line read as nothing (`_processLine`:
    without the NULs at its start, and at the end of an unterminated last line, and the CRs at its end; a comment,
    an empty line or a key of only whitespace is nothing)."""
    out = []
    lines = text.split('\n')
    if lines[-1] == '':
        lines.pop()  # (the file ends with a newline)
    for i, line in enumerate(lines):
        line = line.lstrip('\0')
        if i == len(lines) - 1 and not text.endswith('\n'):
            line = line.rstrip('\0')
        line = line.rstrip('\r')
        if not line or (line.startswith('#') and not line.startswith('#_defaults_#')) or not line.split(d)[0].rstrip():
            out.append(None)
        else:
            out.append(len(line.split(d)))
    return out


def unfollowed(text, d):
    """The header readers a loose scrub does not follow in `text` (src/loose.rs, `ScrubPlan`): one that counts one
    column where the command line counts more. A reader given the header line 1 holds counts line 1's cells; one
    given another counts the first keyed line after line 1; the command line counts the first keyed line."""
    cells = keyed_cells(text, d)
    line_cells = [c for c in cells if c is not None]
    if not line_cells or line_cells[0] == 1:
        return set()
    out = set()
    if 1 + text.split('\n', 1)[0].count(d) == 1:
        out |= {'header', 'header strict', '--x-header'}
    after = [c for c in cells[1:] if c is not None]
    if after and after[0] == 1:
        out.add('other header')
    return out


def library_reads(library, python, store, changed, d, text):
    """Problems where TSVZ.py's library reads, or its command line given line 1 for its `--x-header`, read the scrubbed
    copy `changed` otherwise than the original `store` (both TSVZ.py): strict or not, given no header or the header
    line 1 holds, and lenient given another (a strict one raises there)."""
    line1 = text.split('\n', 1)[0]
    header = [cell.rstrip() for cell in line1.split(d)]
    off = unfollowed(text, d)
    readers = [('lenient', False, ''), ('strict', True, ''), ('other header', False, ['zz-no', 'such', 'header'])]
    if any(header):
        readers += [('header', False, header), ('header strict', True, header)]
    problems = []
    for name, strict, given in readers:
        if name in off:
            continue
        before, after = (library_read(library, path, d, strict, given) for path in (store, changed))
        if before != after:
            problems.append('  scrub, then TSVZ.py library read (%s): before %r\n    after %r' % (name, before[:20],
                                                                                              after[:20]))
    # TSVZ.py's command line takes the byte-order mark off line 1 and not off the header it is given, so a header
    # with the mark on its first cell never matches line 1, and the read would be the one given no header.
    given = d.join(header).lstrip('\ufeff')
    if any(given.split(d)) and '--x-header' not in off and '\\' not in given and '\0' not in given:
        x = python + ['--x-header', given]
        before, after = ask(x, store, ['read']), ask(x, changed, ['read'])
        if before != after:
            problems.append('  scrub, then TSVZ.py --x-header read: before %r\n    after %r' % (before, after))
    return problems


def decoded(store):
    """What the compressed `store` decodes to; None for a plain file, or one that does not decode."""
    suffix = store.rsplit('.', 1)[-1]
    if suffix not in CODECS:
        return None
    with open(store, 'rb') as f:
        raw = f.read()
    try:
        return {'gz': gzip.decompress, 'bz2': bz2.decompress, 'xz': lzma.decompress,
                'zst': lambda b: _zstd.decompress(b)}[suffix](raw)
    except Exception:
        return None


def changed_reads(rust, python, store, delimiter, directory, how, library=None):
    """Problems where a copy of a loose file that tsvz-rs changed by `how` (a delete of a key it
    holds, a set of a new one, a scrub) is read otherwise by TSVZ.py than the original with that
    change, or otherwise by the two tools; for a scrub, also by TSVZ.py's library reads
    (`library`, TSVZ.py loaded as a module), and for a set by its strict one, against TSVZ.py's own
    set, which must leave a plain file with the same bytes."""
    copy = directory + '-changed'
    shutil.copytree(directory, copy)
    try:
        changed = os.path.join(copy, os.path.basename(store))
        before = {}
        for who, command in (('TSVZ.py', python), ('tsvz-rs', rust)):
            before[who] = ask(command, store, ['read'])
        if before['TSVZ.py'][0] != 0:
            return []
        rows = [line for line in before['TSVZ.py'][1].split(b'\n') if line]
        d = delimiter.encode()
        compressed = store.rsplit('.', 1)[-1] in CODECS
        text = decoded(store)
        if compressed and text is None:
            return []  # no text to compare a change against
        # A compressed file whose text does not end with a newline: tsvz-rs ends its last line before
        # it appends (a member that begins with a newline), as both tools do in a plain file, where
        # TSVZ.py's own append to the compressed file joins that line.
        open_tail = compressed and bool(text) and not text.endswith(b'\n')
        if how == 'delete':
            if not rows:
                return []
            key = rows[len(rows) // 2].split(d)[0].decode('utf-8', errors='replace')
            if '<' in key or '\ufffd' in key or '\0' in key:
                return []  # printed encoded, not as it was written, or no argument can hold it
            with open(store, 'rb') as f:
                if (text if compressed else f.read()).endswith(b'\0'):
                    # An unterminated last line that ends in NULs reads with them once a write ends it
                    # (TSVZ.py's own delete does the same), so the rows no longer follow from the old ones.
                    return []
            op = ['delete', key]
            want = [r for r in rows if r.split(d)[0] != key.encode()]
        elif how == 'set':
            op = ['set', 'new', 'v']
            want = None  # TSVZ.py's own set, below
        else:
            op = ['scrub']
            want = rows
        done = subprocess.run(rust + ['-q'] + op[:1] + [changed] + op[1:], stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, timeout=60)
        if done.returncode != 0:
            return ['  %s: tsvz-rs exit %d: %s' % (' '.join(op), done.returncode, done.stderr[-300:])]
        problems = []
        if want is None:
            mine = directory + '-theirs'
            shutil.copytree(directory, mine)
            try:
                theirs = os.path.join(mine, os.path.basename(store))
                if open_tail:
                    # TSVZ.py's set on the same text, uncompressed: it ends the last line first.
                    os.remove(theirs)
                    theirs = theirs.rsplit('.', 1)[0]
                    with open(theirs, 'wb') as f:
                        f.write(text)
                subprocess.run(python + ['-q', 'set', theirs, 'new', 'v'], stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL, timeout=60)
                want = [line for line in ask(python, theirs, ['read'])[1].split(b'\n') if line]
                # A strict reader leaves out a row narrower than the first keyed line, without a word in the
                # rows: the row must be as wide as TSVZ.py's own set writes it.
                strict = [library_read(library, path, delimiter, True, '') for path in (changed, theirs)]
                if strict[0] != strict[1]:
                    problems.append('  %s, then TSVZ.py library read (strict): %r\n    after its own set %r' % (
                        ' '.join(op), strict[0][-5:], strict[1][-5:]))
                if not compressed:
                    with open(changed, 'rb') as f, open(theirs, 'rb') as g:
                        ends = f.read()[-80:], g.read()[-80:]
                    if ends[0] != ends[1]:
                        problems.append('  %s: tsvz-rs left %r\n    TSVZ.py %r' % (' '.join(op), ends[0], ends[1]))
            finally:
                shutil.rmtree(mine, ignore_errors=True)
        python_after = ask(python, changed, ['read'])
        got = [line for line in python_after[1].split(b'\n') if line]
        if got != want:
            problems.append('  %s, then TSVZ.py read: %r\n    wanted %r' % (' '.join(op), got[:20], want[:20]))
        for o in LOOSE_OPS:
            a, b = ask(rust, changed, o), ask(python, changed, o)
            if a != b:
                problems.append('  %s, then %s: tsvz-rs %s %r\n    TSVZ.py %s %r' % (' '.join(op), ' '.join(o), a[0], a[1][:300], b[0], b[1][:300]))
        if how == 'scrub' and library is not None:
            if not compressed:
                with open(store, 'rb') as f:
                    text = f.read()
            problems += library_reads(library, python, store, changed, delimiter, text.decode('utf-8', 'replace'))
        return problems
    finally:
        shutil.rmtree(copy, ignore_errors=True)


def ask_tty(command, store, op, columns=72):
    """(exit status, output) of an operation whose stdout is a terminal `columns` wide: its table."""
    import fcntl
    import pty
    import select
    import struct
    import termios
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, columns, 0, 0))
    proc = subprocess.Popen(command + ['-q', op[0], store] + op[1:], stdin=subprocess.DEVNULL, stdout=slave,
                            stderr=subprocess.DEVNULL)
    # The slave stays open here until the child has exited and its output is read: on macOS the
    # last close of the slave can discard output the master has not read yet.
    chunks = []
    deadline = time.monotonic() + 60
    code = None
    while True:
        ready, _, _ = select.select([master], [], [], 0.05)
        if ready:
            chunks.append(os.read(master, 65536))
        elif code is not None:
            break  # exited, and everything it wrote is read
        elif time.monotonic() > deadline:
            proc.kill()
            proc.wait()
            os.close(slave)
            os.close(master)
            return ('timeout', b'')
        else:
            code = proc.poll()  # once it has exited, read until nothing is left
    os.close(slave)
    os.close(master)
    return (code, b''.join(chunks).replace(b'\r\n', b'\n'))


def ask(command, store, op):
    try:
        done = subprocess.run(command + ['--format', 'records', '-q', op[0], store] + op[1:],
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=60)
    except subprocess.TimeoutExpired:
        return ('timeout', b'')
    return (done.returncode, done.stdout)


def serve(command, store):
    """Start `tsvz serve STORE`; return the process once its pointer file names a socket that answers."""
    proc = subprocess.Popen(command + ['-q', 'serve', store], stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError('serve exited with status %d' % proc.returncode)
        try:
            with open(store + '.serve', encoding='utf-8') as f:
                lines = f.read().split('\n')
            fields = dict(line.split('\t', 1) for line in lines[1:] if '\t' in line)
            address = fields.get('address', '')
            if lines[0] == 'tsvz-handler\t1' and address.startswith('unix:'):
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
                    probe.connect(address[5:])
                return proc
        except OSError:
            pass
        time.sleep(0.02)
    proc.kill()
    proc.wait()
    raise RuntimeError('no handler answered within 10 s')


def unserve(command, store, proc):
    """Stop the handler of STORE and reap it."""
    subprocess.run(command + ['-q', 'stop', store], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                   timeout=60)
    try:
        proc.wait(timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def trimmed(output, delimiter):
    """Output lines without the empty cells a reader pads rows with (§3.6)."""
    d = delimiter.encode()
    return [line.rstrip(d) for line in output.split(b'\n')]


def check_scrub(rust, python, store, delimiter, directory):
    """(why it was refused or None, problems) of scrubbing a copy of the store: TSVZ.py and
    tsvz-rs must read the copy as they read the original. A scrub that crashes (any exit but 1)
    is a problem; so is a refusal by scrub's own fidelity guard (the content it built would
    have read differently), and a refusal that says nothing was written but changed the copy."""
    copy = directory + '-scrubbed'
    shutil.copytree(directory, copy)
    try:
        scrubbed = os.path.join(copy, os.path.basename(store))
        done = subprocess.run(rust + ['-q', 'scrub', scrubbed], stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, timeout=60)
        if done.returncode == 0:
            return None, same_reads(rust, python, store, scrubbed, delimiter)
        text = done.stderr.decode(errors='replace').replace(copy, '<store>').strip()
        lines = text.split('\n')
        why = lines[-1].partition('scrub skipped: ')[2] or lines[-1]
        if done.returncode != 1 or 'panicked' in text:
            return why, ['  scrub failed (exit %d): %s' % (done.returncode, text[-300:])]
        problems = ['  scrub refused by its fidelity guard: %s' % why] if 'please report' in why else []
        if 'nothing was written' in why:
            problems += same_reads(rust, python, store, scrubbed, delimiter)
        return why, problems
    finally:
        shutil.rmtree(copy, ignore_errors=True)


def same_reads(rust, python, store, scrubbed, delimiter):
    """Problems where TSVZ.py or tsvz-rs reads the scrubbed copy otherwise than the original."""
    problems = []
    for who, command in (('TSVZ.py', python), ('tsvz-rs', rust)):
        for op in (['read'], ['len'], ['keys'], ['get', 'a', 'zz', 'tr  ', '#x', ' sp']):
            before, after = ask(command, store, op), ask(command, scrubbed, op)
            if (before[0], trimmed(before[1], delimiter)) != (after[0], trimmed(after[1], delimiter)):
                problems.append('  scrub, then %s %s: before %s %r\n%s after %s %r' % (
                    who, ' '.join(op), before[0], before[1][:300], ' ' * (len(who) + 13), after[0], after[1][:300]))
    return problems


def main():
    parser = argparse.ArgumentParser(description='Differential test of tsvz-rs against TSVZ.py.')
    here = os.path.dirname(os.path.abspath(__file__))
    parser.add_argument('--rust', required=True, help='the tsvz-rs binary')
    parser.add_argument('--tsvz', default=os.path.join(here, '..', '..', 'TSVZ', 'TSVZ.py'), help='TSVZ.py')
    parser.add_argument('--seeds', default='0:200', help='START:END, end excluded')
    parser.add_argument('--keep', help='where to keep the stores of seeds that disagree (default: a temporary directory)')
    parser.add_argument('--scrub', action='store_true',
                        help='also scrub a copy of each store with tsvz-rs and check that both tools read it as before')
    parser.add_argument('--handler', action='store_true',
                        help="send tsvz-rs's operations through a tsvz-rs handler; TSVZ.py still reads the files")
    parser.add_argument('--loose', action='store_true',
                        help='random loose files instead: reads must agree, and so must reads after a change by tsvz-rs')
    args = parser.parse_args()
    start, end = (int(x) for x in args.seeds.split(':'))
    rust = [os.path.abspath(args.rust)]
    python = [sys.executable, os.path.abspath(args.tsvz)]
    if args.handler:
        python.append('--x-direct')  # the files, not the handler that serves them
    keep = args.keep or None
    library = load_library(args.tsvz) if args.loose else None
    failed = 0
    refused = {}
    ops = [['read'], ['len'], ['keys'], ['verify'], ['parts'], ['get', 'a', 'zz', 'tr  ', '#x', ' sp'],
           ['read', '-d', 'comma']]
    for seed in range(start, end):
        rng = random.Random(seed)
        directory = tempfile.mkdtemp(prefix='seed%d-' % seed)
        try:
            if args.loose:
                store, delimiter = (make_loose if rng.random() < 0.5 else make_loose_state)(rng, directory)
                problems = []
                for op in LOOSE_OPS:
                    a, b = ask(rust, store, op), ask(python, store, op)
                    if a != b:
                        problems.append('  %s: tsvz-rs %s %r\n  %s  TSVZ.py %s %r' % (' '.join(op), a[0], a[1][:300], ' ' * len(' '.join(op)), b[0], b[1][:300]))
                for how in (['scrub'] if args.scrub else ['delete', 'set']):
                    problems += changed_reads(rust, python, store, delimiter, directory, how, library)
                if problems:
                    failed += 1
                    if keep is None:
                        keep = tempfile.mkdtemp(prefix='difftest-')
                    target = os.path.join(keep, 'seed%d' % seed)
                    shutil.rmtree(target, ignore_errors=True)
                    shutil.copytree(directory, target)
                    print('seed %d disagrees (files in %s):\n%s' % (seed, target, '\n'.join(problems)))
                continue
            store, delimiter = make(rng, directory)
            problems = []
            handler = None
            if args.handler:
                try:
                    handler = serve(rust, store)
                except RuntimeError as e:
                    problems.append('  serve: %s' % e)
            for op in ops + [['table', 'read'], ['table', 'verify'], ['table', 'parts']]:
                if op[0] == 'table':
                    a, b = ask_tty(rust, store, op[1:]), ask_tty(python, store, op[1:])
                else:
                    a, b = ask(rust, store, op), ask(python, store, op)
                if a != b:
                    problems.append('  %s: tsvz-rs %s %r\n  %s  TSVZ.py %s %r' % (' '.join(op), a[0], a[1][:300], ' ' * len(' '.join(op)), b[0], b[1][:300]))
            if handler is not None:
                unserve(rust, store, handler)
            if args.scrub:
                why, scrub_problems = check_scrub(rust, python, store, delimiter, directory)
                if why is not None:
                    refused[why] = refused.get(why, 0) + 1
                problems += scrub_problems
            if problems:
                failed += 1
                if keep is None:
                    keep = tempfile.mkdtemp(prefix='difftest-')  # made only when a seed disagrees
                target = os.path.join(keep, 'seed%d' % seed)
                if os.path.isdir(target) and not os.path.islink(target):  # from an earlier run into the same --keep
                    shutil.rmtree(target)
                elif os.path.lexists(target):
                    os.remove(target)
                shutil.copytree(directory, target)
                print('seed %d disagrees (files in %s):\n%s' % (seed, target, '\n'.join(problems)))
        finally:
            shutil.rmtree(directory, ignore_errors=True)
    if args.scrub:
        print('%d scrubs refused (not compared)' % sum(refused.values()))
        for why, count in sorted(refused.items(), key=lambda r: -r[1]):
            print('  %d: %s' % (count, why))
    print('%d of %d seeds disagree' % (failed, end - start))
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
