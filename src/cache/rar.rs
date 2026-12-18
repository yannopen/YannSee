//! RAR 2.9 / 3.x / 4.x decompression ("unpack version 29"), pure Rust.
//!
//! Covers the LZ + Huffman part of the format and WinRAR's standard preprocessing filters
//! (x86 E8 / E8E9, delta, RGB, audio), recognised by the checksum of their RarVM bytecode and
//! run natively, without a virtual machine. Reported as unsupported instead of being guessed:
//! PPMd blocks (chosen by WinRAR for text), the Itanium filter and custom RarVM programs.
//!
//! Written from the published description of the format (and the BSD-licensed libarchive
//! reader as a reference). Callers check each file's CRC32, so a decoding error never shows
//! up as a silently corrupted image.

use std::fmt;

/// Dictionary of RAR 3.x / 4.x: 4 MB at most.
const WINDOW: usize = 4 << 20;
const MASK: usize = WINDOW - 1;

/// Main, distance, low-distance and repeat-length alphabets.
const NC: usize = 299;
const DC: usize = 60;
const LDC: usize = 17;
const RC: usize = 28;
const TABLES: usize = NC + DC + LDC + RC;
/// Code-length alphabet.
const BC: usize = 20;

const LDECODE: [u32; 28] =
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224];
const LBITS: [u32; 28] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5];
const SDDECODE: [u32; 8] = [0, 4, 8, 16, 32, 64, 128, 192];
const SDBITS: [u32; 8] = [2, 2, 3, 4, 5, 6, 6, 6];
/// Number of distance slots per bit count (0, 1, 2… extra bits): 60 slots, 4 MB.
const DBIT_LENGTH_COUNTS: [u32; 19] = [4, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 14, 0, 12];

#[derive(Debug)]
pub enum RarError {
    /// Part of the format this decoder does not implement.
    Unsupported(&'static str),
    /// Data that cannot be valid (truncated or damaged archive, or decoder bug).
    Corrupt(&'static str),
}

impl fmt::Display for RarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RarError::Unsupported(what) => write!(f, "RAR : {what} non pris en charge"),
            RarError::Corrupt(what) => write!(f, "RAR : données invalides ({what})"),
        }
    }
}

impl std::error::Error for RarError {}

type Result<T> = std::result::Result<T, RarError>;

/// MSB-first bit reader over one file's packed data (reads past the end return zeros).
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn byte(&self, i: usize) -> u32 {
        self.data.get(i).copied().unwrap_or(0) as u32
    }

    /// Next 16 bits, without consuming them.
    fn peek16(&self) -> u32 {
        let b = self.pos >> 3;
        let x = (self.byte(b) << 16) | (self.byte(b + 1) << 8) | self.byte(b + 2);
        (x >> (8 - (self.pos & 7))) & 0xFFFF
    }

    fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }

    /// Reads `n` bits (1 to 16).
    fn read(&mut self, n: u32) -> u32 {
        let v = self.peek16() >> (16 - n);
        self.skip(n);
        v
    }

    fn align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }

    /// Well past the end of the data: the stream is truncated.
    fn exhausted(&self) -> bool {
        self.pos > (self.data.len() + 4) * 8
    }
}

/// Canonical Huffman decoder (codes up to 15 bits), single lookup table.
struct Huffman {
    /// Indexed by the next 15 bits: symbol | code length << 16 (length 0 = invalid code).
    table: Vec<u32>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self> {
        let mut count = [0u32; 16];
        for &l in lengths {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut next = [0u32; 16];
        let mut code = 0u32;
        for len in 1..16 {
            code = (code + count[len - 1]) << 1;
            next[len] = code;
        }
        let mut table = vec![0u32; 1 << 15];
        for (sym, &len) in lengths.iter().enumerate() {
            let len = len as usize;
            if len == 0 {
                continue;
            }
            let c = next[len];
            next[len] += 1;
            if c >= 1 << len {
                return Err(RarError::Corrupt("table de Huffman"));
            }
            let start = (c as usize) << (15 - len);
            let fill = sym as u32 | (len as u32) << 16;
            table[start..start + (1 << (15 - len))].fill(fill);
        }
        Ok(Self { table })
    }

    fn decode(&self, bits: &mut Bits) -> Result<usize> {
        let e = self.table[(bits.peek16() >> 1) as usize];
        let len = e >> 16;
        if len == 0 {
            return Err(RarError::Corrupt("code de Huffman"));
        }
        bits.skip(len);
        Ok((e & 0xFFFF) as usize)
    }
}

/// Decompression state. Kept from one file to the next in a solid archive.
pub struct Unpack29 {
    window: Vec<u8>,
    /// Total bytes written to the window (position = `pos & MASK`).
    pos: usize,
    old_dist: [u32; 4],
    last_length: u32,
    prev_low_dist: u32,
    low_dist_rep: u32,
    old_table: [u8; TABLES],
    tables_read: bool,
    ld: Option<Huffman>,
    dd: Option<Huffman>,
    ldd: Option<Huffman>,
    rd: Option<Huffman>,
    ddecode: [u32; DC],
    dbits: [u32; DC],
    /// Filter programs defined so far (kept across the files of a solid archive).
    filters: Vec<FilterKind>,
    /// Last block length used by each filter program.
    old_filter_lengths: Vec<u32>,
    last_filter: usize,
    /// Filters to apply to the current file's output.
    pending: Vec<Pending>,
    /// Bytes decoded past the end of a file (a match can straddle two files of a solid
    /// archive): they start the next file.
    carry: Vec<u8>,
}

/// WinRAR's standard RarVM filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterKind {
    E8,
    E8E9,
    Delta,
    Rgb,
    Audio,
    /// Itanium or custom program: not implemented.
    Other,
}

/// A filter to apply to a block of the output.
struct Pending {
    kind: FilterKind,
    /// Absolute position of the block in the unpacked stream.
    start: usize,
    length: usize,
    /// Initial registers R0-R6 (parameters of the filter).
    regs: [u32; 7],
}

impl Default for Unpack29 {
    fn default() -> Self {
        Self::new()
    }
}

impl Unpack29 {
    pub fn new() -> Self {
        let (mut ddecode, mut dbits) = ([0u32; DC], [0u32; DC]);
        let (mut slot, mut dist) = (0usize, 0u32);
        for (bits, &n) in DBIT_LENGTH_COUNTS.iter().enumerate() {
            for _ in 0..n {
                ddecode[slot] = dist;
                dbits[slot] = bits as u32;
                slot += 1;
                dist += 1 << bits;
            }
        }
        Self {
            window: vec![0; WINDOW],
            pos: 0,
            old_dist: [0; 4],
            last_length: 0,
            prev_low_dist: 0,
            low_dist_rep: 0,
            old_table: [0; TABLES],
            tables_read: false,
            ld: None,
            dd: None,
            ldd: None,
            rd: None,
            ddecode,
            dbits,
            filters: Vec::new(),
            old_filter_lengths: Vec::new(),
            last_filter: 0,
            pending: Vec::new(),
            carry: Vec::new(),
        }
    }

    /// Unpacks one file. `solid`: the file continues the previous one (same window, tables and
    /// distances); otherwise the state starts fresh.
    pub fn unpack(&mut self, packed: &[u8], size: usize, solid: bool) -> Result<Vec<u8>> {
        if !solid {
            self.pos = 0;
            self.old_dist = [0; 4];
            self.last_length = 0;
            self.prev_low_dist = 0;
            self.low_dist_rep = 0;
            self.old_table = [0; TABLES];
            self.tables_read = false;
            self.filters.clear();
            self.old_filter_lengths.clear();
            self.last_filter = 0;
        }
        self.pending.clear();
        let mut out = Vec::with_capacity(size);
        if solid {
            out.extend(self.carry.drain(..).take(size));
        }
        self.carry.clear();
        let file_start = self.pos - out.len();
        let mut bits = Bits { data: packed, pos: 0 };
        if !self.tables_read {
            self.read_tables(&mut bits)?;
        }
        while out.len() < size {
            if bits.exhausted() {
                return Err(RarError::Corrupt("données tronquées"));
            }
            let ld = self.ld.as_ref().ok_or(RarError::Corrupt("tables absentes"))?;
            let number = ld.decode(&mut bits)?;
            if number < 256 {
                self.put(number as u8, &mut out, size);
            } else if number >= 271 {
                let n = number - 271;
                let mut length = LDECODE[n] + 3;
                if LBITS[n] > 0 {
                    length += bits.read(LBITS[n]);
                }
                let dd = self.dd.as_ref().ok_or(RarError::Corrupt("tables absentes"))?;
                let dn = dd.decode(&mut bits)?;
                if dn >= DC {
                    return Err(RarError::Corrupt("distance"));
                }
                let mut distance = self.ddecode[dn] + 1;
                let db = self.dbits[dn];
                if db > 0 {
                    if dn > 9 {
                        if db > 4 {
                            distance += bits.read(db - 4) << 4;
                        }
                        if self.low_dist_rep > 0 {
                            self.low_dist_rep -= 1;
                            distance += self.prev_low_dist;
                        } else {
                            let ldd = self.ldd.as_ref().ok_or(RarError::Corrupt("tables absentes"))?;
                            let low = ldd.decode(&mut bits)? as u32;
                            if low == 16 {
                                self.low_dist_rep = 15;
                                distance += self.prev_low_dist;
                            } else {
                                distance += low;
                                self.prev_low_dist = low;
                            }
                        }
                    } else {
                        distance += bits.read(db);
                    }
                }
                if distance >= 0x2000 {
                    length += 1;
                    if distance >= 0x40000 {
                        length += 1;
                    }
                }
                self.insert_old_dist(distance);
                self.last_length = length;
                self.copy(length, distance, &mut out, size);
            } else if number == 256 {
                // End of block: a new table, or the end of this file's data.
                let bf = bits.peek16();
                let (new_file, new_table) = if bf & 0x8000 != 0 {
                    bits.skip(1);
                    (false, true)
                } else {
                    bits.skip(2);
                    (true, bf & 0x4000 != 0)
                };
                self.tables_read = !new_table;
                if new_file {
                    break;
                }
                self.read_tables(&mut bits)?;
            } else if number == 257 {
                self.read_vm_code(&mut bits)?;
            } else if number == 258 {
                if self.last_length != 0 {
                    self.copy(self.last_length, self.old_dist[0], &mut out, size);
                }
            } else if number < 263 {
                let k = number - 259;
                let distance = self.old_dist[k];
                for i in (1..=k).rev() {
                    self.old_dist[i] = self.old_dist[i - 1];
                }
                self.old_dist[0] = distance;
                let rd = self.rd.as_ref().ok_or(RarError::Corrupt("tables absentes"))?;
                let ln = rd.decode(&mut bits)?;
                if ln >= RC {
                    return Err(RarError::Corrupt("longueur"));
                }
                let mut length = LDECODE[ln] + 2;
                if LBITS[ln] > 0 {
                    length += bits.read(LBITS[ln]);
                }
                self.last_length = length;
                self.copy(length, distance, &mut out, size);
            } else {
                let n = number - 263;
                let mut distance = SDDECODE[n] + 1;
                if SDBITS[n] > 0 {
                    distance += bits.read(SDBITS[n]);
                }
                self.insert_old_dist(distance);
                self.last_length = 2;
                self.copy(2, distance, &mut out, size);
            }
        }
        if out.len() < size {
            return Err(RarError::Corrupt("fichier incomplet"));
        }
        // The file's data ends with an end-of-block marker that says whether the next file of a
        // solid archive starts with new tables: read it (decoding stopped at the file's size).
        // The marker can sit in the very last bits: it must end within the data.
        let total = packed.len() * 8;
        if self.tables_read
            && bits.pos < total
            && let Some(ld) = &self.ld
        {
            match ld.decode(&mut bits) {
                Ok(256) if bits.pos < total => {
                    let bf = bits.peek16();
                    if bf & 0x8000 != 0 {
                        bits.skip(1);
                        self.read_tables(&mut bits)?;
                    } else if bits.pos + 2 <= total {
                        bits.skip(2);
                        self.tables_read = bf & 0x4000 == 0;
                    }
                }
                // No marker: nothing more to read for this file.
                _ => {}
            }
        }
        self.apply_filters(&mut out, file_start)?;
        Ok(out)
    }

    /// Symbol 257: a filter definition, stored with the block it applies to.
    fn read_vm_code(&mut self, bits: &mut Bits) -> Result<()> {
        let first = bits.read(8);
        let mut length = (first & 7) + 1;
        if length == 7 {
            length = bits.read(8) + 7;
        } else if length == 8 {
            length = bits.read(16);
        }
        if length == 0 {
            return Err(RarError::Corrupt("filtre"));
        }
        let code: Vec<u8> = (0..length).map(|_| bits.read(8) as u8).collect();
        let mut vm = Bits { data: &code, pos: 0 };

        let mut pos = self.last_filter;
        if first & 0x80 != 0 {
            pos = read_data(&mut vm) as usize;
            if pos == 0 {
                self.filters.clear();
                self.old_filter_lengths.clear();
            } else {
                pos -= 1;
            }
        }
        if pos > self.filters.len() || pos > 1024 {
            return Err(RarError::Corrupt("numéro de filtre"));
        }
        self.last_filter = pos;
        let new_filter = pos == self.filters.len();
        if new_filter {
            self.filters.push(FilterKind::Other);
            self.old_filter_lengths.push(0);
        }
        let mut block_start = read_data(&mut vm) as usize;
        if first & 0x40 != 0 {
            block_start += 258;
        }
        let block_length = if first & 0x20 != 0 {
            let l = read_data(&mut vm);
            self.old_filter_lengths[pos] = l;
            l
        } else {
            self.old_filter_lengths[pos]
        };
        let mut regs = [0u32; 7];
        regs[4] = block_length;
        if first & 0x10 != 0 {
            let mask = vm.read(7);
            for (i, r) in regs.iter_mut().enumerate() {
                if mask & (1 << i) != 0 {
                    *r = read_data(&mut vm);
                }
            }
        }
        if new_filter {
            let size = read_data(&mut vm) as usize;
            if size == 0 || size >= 0x10000 || vm.pos / 8 + size > code.len() {
                return Err(RarError::Corrupt("programme de filtre"));
            }
            let prg: Vec<u8> = (0..size).map(|_| vm.read(8) as u8).collect();
            self.filters[pos] = standard_filter(&prg);
        }
        self.pending.push(Pending {
            kind: self.filters[pos],
            start: self.pos + block_start,
            length: block_length as usize,
            regs,
        });
        Ok(())
    }

    /// Runs the filters on the file's output (the window keeps the unfiltered data, which later
    /// matches refer to). Filters defined on the same block run one after the other.
    fn apply_filters(&mut self, out: &mut [u8], file_start: usize) -> Result<()> {
        for f in std::mem::take(&mut self.pending) {
            let start = f.start.checked_sub(file_start).ok_or(RarError::Corrupt("bloc de filtre"))?;
            let block = out.get_mut(start..start + f.length).ok_or(RarError::Corrupt("bloc de filtre"))?;
            run_filter(f.kind, block, &f.regs, start as u32)?;
        }
        Ok(())
    }

    fn put(&mut self, b: u8, out: &mut Vec<u8>, size: usize) {
        self.window[self.pos & MASK] = b;
        self.pos += 1;
        if out.len() < size {
            out.push(b);
        } else {
            self.carry.push(b);
        }
    }

    fn copy(&mut self, length: u32, distance: u32, out: &mut Vec<u8>, size: usize) {
        let d = distance as usize;
        for _ in 0..length {
            let b = self.window[self.pos.wrapping_sub(d) & MASK];
            self.put(b, out, size);
        }
    }

    fn insert_old_dist(&mut self, distance: u32) {
        self.old_dist = [distance, self.old_dist[0], self.old_dist[1], self.old_dist[2]];
    }

    fn read_tables(&mut self, bits: &mut Bits) -> Result<()> {
        bits.align();
        let bf = bits.peek16();
        if bf & 0x8000 != 0 {
            return Err(RarError::Unsupported("compression PPMd"));
        }
        if bf & 0x4000 == 0 {
            self.old_table = [0; TABLES];
        }
        bits.skip(2);

        let mut bl = [0u8; BC];
        let mut i = 0;
        while i < BC {
            let len = bits.read(4) as u8;
            if len == 15 {
                let zeros = bits.read(4) as usize;
                if zeros == 0 {
                    bl[i] = 15;
                    i += 1;
                } else {
                    for _ in 0..zeros + 2 {
                        if i < BC {
                            bl[i] = 0;
                            i += 1;
                        }
                    }
                }
            } else {
                bl[i] = len;
                i += 1;
            }
        }
        let bc = Huffman::new(&bl)?;

        let mut table = [0u8; TABLES];
        let mut i = 0;
        while i < TABLES {
            if bits.exhausted() {
                return Err(RarError::Corrupt("tables tronquées"));
            }
            let n = bc.decode(bits)?;
            if n < 16 {
                table[i] = ((n as u8) + self.old_table[i]) & 0xF;
                i += 1;
            } else if n < 18 {
                let count = if n == 16 { bits.read(3) + 3 } else { bits.read(7) + 11 };
                if i == 0 {
                    return Err(RarError::Corrupt("tables"));
                }
                for _ in 0..count {
                    if i < TABLES {
                        table[i] = table[i - 1];
                        i += 1;
                    }
                }
            } else {
                let count = if n == 18 { bits.read(3) + 3 } else { bits.read(7) + 11 };
                for _ in 0..count {
                    if i < TABLES {
                        table[i] = 0;
                        i += 1;
                    }
                }
            }
        }
        self.tables_read = true;
        self.old_table = table;
        self.ld = Some(Huffman::new(&table[..NC])?);
        self.dd = Some(Huffman::new(&table[NC..NC + DC])?);
        self.ldd = Some(Huffman::new(&table[NC + DC..NC + DC + LDC])?);
        self.rd = Some(Huffman::new(&table[NC + DC + LDC..])?);
        Ok(())
    }
}

/// Number in a filter definition (2 to 34 bits).
fn read_data(bits: &mut Bits) -> u32 {
    let data = bits.peek16();
    match data & 0xC000 {
        0 => {
            bits.skip(6);
            (data >> 10) & 0xF
        }
        0x4000 => {
            if data & 0x3C00 == 0 {
                bits.skip(14);
                0xFFFF_FF00 | ((data >> 2) & 0xFF)
            } else {
                bits.skip(10);
                (data >> 6) & 0xFF
            }
        }
        0x8000 => {
            bits.skip(2);
            bits.read(16)
        }
        _ => {
            bits.skip(2);
            let hi = bits.read(16);
            (hi << 16) | bits.read(16)
        }
    }
}

/// Recognises WinRAR's standard filters by the size and CRC32 of their RarVM bytecode.
fn standard_filter(code: &[u8]) -> FilterKind {
    let xor = code.iter().skip(1).fold(0u8, |a, &b| a ^ b);
    if code.is_empty() || xor != code[0] {
        return FilterKind::Other;
    }
    match (code.len(), crc32fast::hash(code)) {
        (53, 0xad57_6887) => FilterKind::E8,
        (57, 0x3cd7_e57e) => FilterKind::E8E9,
        (29, 0x0e06_077d) => FilterKind::Delta,
        (149, 0x1c2c_5dc8) => FilterKind::Rgb,
        (216, 0xbc85_e701) => FilterKind::Audio,
        _ => FilterKind::Other,
    }
}

/// Runs one standard filter in place on `data`. `file_offset`: position of the block in the file.
fn run_filter(kind: FilterKind, data: &mut [u8], regs: &[u32; 7], file_offset: u32) -> Result<()> {
    let n = data.len();
    match kind {
        FilterKind::E8 | FilterKind::E8E9 => {
            const FILE_SIZE: u32 = 0x100_0000;
            let second = if kind == FilterKind::E8E9 { 0xE9 } else { 0xE8 };
            let mut i = 0;
            while i + 4 < n {
                let b = data[i];
                i += 1;
                if b == 0xE8 || b == second {
                    let offset = (i as u32).wrapping_add(file_offset);
                    let addr = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
                    let new = if addr & 0x8000_0000 != 0 {
                        (addr.wrapping_add(offset) & 0x8000_0000 == 0).then(|| addr.wrapping_add(FILE_SIZE))
                    } else {
                        (addr.wrapping_sub(FILE_SIZE) & 0x8000_0000 != 0).then(|| addr.wrapping_sub(offset))
                    };
                    if let Some(v) = new {
                        data[i..i + 4].copy_from_slice(&v.to_le_bytes());
                    }
                    i += 4;
                }
            }
        }
        FilterKind::Delta => {
            let channels = regs[0] as usize;
            if channels == 0 || channels > 1024 {
                return Err(RarError::Corrupt("filtre delta"));
            }
            let src = data.to_vec();
            let mut s = 0;
            for ch in 0..channels {
                let mut prev = 0u8;
                let mut d = ch;
                while d < n {
                    prev = prev.wrapping_sub(src[s]);
                    data[d] = prev;
                    s += 1;
                    d += channels;
                }
            }
        }
        FilterKind::Rgb => {
            let width = regs[0].wrapping_sub(3) as usize;
            let pos_r = regs[1] as usize;
            if n < 3 || width > n || pos_r > 2 {
                return Err(RarError::Corrupt("filtre RGB"));
            }
            let src = data.to_vec();
            let mut s = 0;
            for ch in 0..3 {
                let mut prev = 0i32;
                let mut i = ch;
                while i < n {
                    let predicted = if i >= width + 3 {
                        let up = data[i - width] as i32;
                        let up_left = data[i - width - 3] as i32;
                        let p = prev + up - up_left;
                        let (pa, pb, pc) = ((p - prev).abs(), (p - up).abs(), (p - up_left).abs());
                        if pa <= pb && pa <= pc {
                            prev
                        } else if pb <= pc {
                            up
                        } else {
                            up_left
                        }
                    } else {
                        prev
                    };
                    let v = (predicted - src[s] as i32) as u8;
                    data[i] = v;
                    prev = v as i32;
                    s += 1;
                    i += 3;
                }
            }
            let mut i = pos_r;
            while i + 2 < n {
                let g = data[i + 1];
                data[i] = data[i].wrapping_add(g);
                data[i + 2] = data[i + 2].wrapping_add(g);
                i += 3;
            }
        }
        FilterKind::Audio => {
            let channels = regs[0] as usize;
            if channels == 0 || channels > 128 {
                return Err(RarError::Corrupt("filtre audio"));
            }
            let src = data.to_vec();
            let mut s = 0;
            for ch in 0..channels {
                let (mut prev_byte, mut prev_delta) = (0u32, 0i32);
                let mut dif = [0u32; 7];
                let (mut d1, mut d2) = (0i32, 0i32);
                let mut d3: i32;
                let (mut k1, mut k2, mut k3) = (0i32, 0i32, 0i32);
                let mut count = 0u32;
                let mut i = ch;
                while i < n {
                    d3 = d2;
                    d2 = prev_delta.wrapping_sub(d1);
                    d1 = prev_delta;
                    let mut predicted = (8u32.wrapping_mul(prev_byte))
                        .wrapping_add((k1.wrapping_mul(d1)) as u32)
                        .wrapping_add((k2.wrapping_mul(d2)) as u32)
                        .wrapping_add((k3.wrapping_mul(d3)) as u32);
                    predicted = (predicted >> 3) & 0xFF;
                    let cur = src[s] as u32;
                    s += 1;
                    predicted = predicted.wrapping_sub(cur);
                    data[i] = predicted as u8;
                    prev_delta = (predicted.wrapping_sub(prev_byte) as u8) as i8 as i32;
                    prev_byte = predicted;
                    let d = (cur as u8 as i8 as i32) * 8;
                    dif[0] += d.unsigned_abs();
                    dif[1] += (d - d1).unsigned_abs();
                    dif[2] += (d + d1).unsigned_abs();
                    dif[3] += (d - d2).unsigned_abs();
                    dif[4] += (d + d2).unsigned_abs();
                    dif[5] += (d - d3).unsigned_abs();
                    dif[6] += (d + d3).unsigned_abs();
                    if count & 0x1F == 0 {
                        let (mut min, mut which) = (dif[0], 0);
                        dif[0] = 0;
                        for (j, v) in dif.iter_mut().enumerate().skip(1) {
                            if *v < min {
                                min = *v;
                                which = j;
                            }
                            *v = 0;
                        }
                        match which {
                            1 if k1 >= -16 => k1 -= 1,
                            2 if k1 < 16 => k1 += 1,
                            3 if k2 >= -16 => k2 -= 1,
                            4 if k2 < 16 => k2 += 1,
                            5 if k3 >= -16 => k3 -= 1,
                            6 if k3 < 16 => k3 += 1,
                            _ => {}
                        }
                    }
                    count += 1;
                    i += channels;
                }
            }
        }
        FilterKind::Other => return Err(RarError::Unsupported("filtre RarVM (Itanium ou personnalisé)")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_slots_cover_the_window() {
        let u = Unpack29::new();
        assert_eq!(u.ddecode[59] + (1 << u.dbits[59]), WINDOW as u32);
        assert_eq!(&u.ddecode[..8], &[0, 1, 2, 3, 4, 6, 8, 12]);
    }

    #[test]
    fn canonical_huffman() {
        // Lengths 1, 2, 3, 3 → codes 0, 10, 110, 111.
        let h = Huffman::new(&[1, 2, 3, 3]).unwrap();
        let data = [0b0101_1011, 0b1000_0000];
        let mut bits = Bits { data: &data, pos: 0 };
        let syms: Vec<usize> = (0..4).map(|_| h.decode(&mut bits).unwrap()).collect();
        assert_eq!(syms, vec![0, 1, 2, 3]);
    }
}
