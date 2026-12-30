//! Pure safe-Rust GZIP / DEFLATE decompressor (RFC 1952 + RFC 1951) with zero external dependencies.
//! Transparently passes through uncompressed bytes so `.tzf` and `.tzf.gz` both load seamlessly.

use alloc::vec;
use alloc::vec::Vec;

const MAX_BITS: usize = 15;
const FAST_BITS: usize = 9;
const FAST_MASK: usize = (1 << FAST_BITS) - 1;

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Returns `true` if `data` begins with the GZIP magic header (`0x1f, 0x8b`).
pub fn is_gzip(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b
}

/// Decompresses GZIP bytes, or returns a copy of `data` unchanged if it is not GZIP-compressed.
pub fn decode_maybe_gz(data: &[u8]) -> Result<Vec<u8>, &'static str> {
    if is_gzip(data) {
        decompress_gzip(data)
    } else {
        Ok(data.to_vec())
    }
}

/// Reads a file from disk and decompresses it if GZIP-encoded.
#[cfg(feature = "std")]
pub fn read_file_maybe_gz(path: impl AsRef<std::path::Path>) -> Result<Vec<u8>, &'static str> {
    let raw = std::fs::read(path).map_err(|_| "gzip: cannot read file")?;
    if is_gzip(&raw) {
        decompress_gzip(&raw)
    } else {
        Ok(raw)
    }
}

/// Decompresses one or more concatenated RFC 1952 GZIP members with CRC-32 and ISIZE verification.
pub fn decompress_gzip(data: &[u8]) -> Result<Vec<u8>, &'static str> {
    if data.len() < 18 {
        return Err("gzip: file too short");
    }
    let hint = u32::from_le_bytes([
        data[data.len() - 4],
        data[data.len() - 3],
        data[data.len() - 2],
        data[data.len() - 1],
    ]) as usize;
    let cap = hint.clamp(data.len(), 256 * 1024 * 1024);
    let mut out = Vec::with_capacity(cap);
    let mut pos = 0usize;

    while pos < data.len() {
        if data.len() - pos < 18 {
            return Err("gzip: truncated member header");
        }
        if data[pos] != 0x1f || data[pos + 1] != 0x8b {
            return Err("gzip: invalid magic header");
        }
        if data[pos + 2] != 8 {
            return Err("gzip: unsupported compression method");
        }
        let flg = data[pos + 3];
        pos += 10; // magic(2) + cm(1) + flg(1) + mtime(4) + xfl(1) + os(1)

        if flg & 0x04 != 0 {
            if pos + 2 > data.len() {
                return Err("gzip: truncated FEXTRA");
            }
            let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + xlen > data.len() {
                return Err("gzip: truncated FEXTRA payload");
            }
            pos += xlen;
        }
        if flg & 0x08 != 0 {
            while pos < data.len() && data[pos] != 0 {
                pos += 1;
            }
            if pos >= data.len() {
                return Err("gzip: unterminated FNAME");
            }
            pos += 1;
        }
        if flg & 0x10 != 0 {
            while pos < data.len() && data[pos] != 0 {
                pos += 1;
            }
            if pos >= data.len() {
                return Err("gzip: unterminated FCOMMENT");
            }
            pos += 1;
        }
        if flg & 0x02 != 0 {
            if pos + 2 > data.len() {
                return Err("gzip: truncated FHCRC");
            }
            pos += 2;
        }

        let member_start = out.len();
        let consumed = inflate_into(&data[pos..], &mut out)?;
        pos += consumed;

        if pos + 8 > data.len() {
            return Err("gzip: truncated member trailer");
        }
        let expected_crc = u32::from_le_bytes([
            data[pos],
            data[pos + 1],
            data[pos + 2],
            data[pos + 3],
        ]);
        let expected_isize = u32::from_le_bytes([
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]);
        pos += 8;

        let member_slice = &out[member_start..];
        if crc32(member_slice) != expected_crc {
            return Err("gzip: CRC32 mismatch");
        }
        if (member_slice.len() as u32) != expected_isize {
            return Err("gzip: uncompressed size mismatch");
        }
    }

    Ok(out)
}

struct BitReader<'a> {
    src: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self { src, pos: 0, bit_buf: 0, bit_cnt: 0 }
    }

    #[inline]
    fn refill(&mut self) {
        while self.bit_cnt <= 56 && self.pos < self.src.len() {
            self.bit_buf |= (self.src[self.pos] as u64) << self.bit_cnt;
            self.pos += 1;
            self.bit_cnt += 8;
        }
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, &'static str> {
        if n == 0 {
            return Ok(0);
        }
        if self.bit_cnt < n {
            self.refill();
            if self.bit_cnt < n {
                return Err("deflate: unexpected end of bitstream");
            }
        }
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop_bits = self.bit_cnt & 7;
        self.bit_buf >>= drop_bits;
        self.bit_cnt -= drop_bits;
    }

    fn bytes_consumed(&self) -> usize {
        self.pos - (self.bit_cnt as usize / 8)
    }

    fn read_aligned_bytes(&mut self, len: usize, out: &mut Vec<u8>) -> Result<(), &'static str> {
        self.align_byte();
        let buffered_bytes = (self.bit_cnt / 8) as usize;
        let from_buf = buffered_bytes.min(len);
        for _ in 0..from_buf {
            out.push((self.bit_buf & 0xff) as u8);
            self.bit_buf >>= 8;
            self.bit_cnt -= 8;
        }
        let rem = len - from_buf;
        if self.pos + rem > self.src.len() {
            return Err("deflate: truncated stored block");
        }
        out.extend_from_slice(&self.src[self.pos..self.pos + rem]);
        self.pos += rem;
        Ok(())
    }
}

struct HuffTable {
    /// Entry format: `(len << 12) | sym` for codes with `len <= FAST_BITS`, else `0`.
    fast: [u16; 1 << FAST_BITS],
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
    max_len: u32,
}

impl HuffTable {
    fn build(lengths: &[u8]) -> Result<Self, &'static str> {
        let mut counts = [0u16; MAX_BITS + 1];
        let mut max_len = 0usize;
        for &l in lengths {
            if l as usize > MAX_BITS {
                return Err("deflate: invalid huffman code length");
            }
            if l > 0 {
                counts[l as usize] += 1;
                if l as usize > max_len {
                    max_len = l as usize;
                }
            }
        }

        if max_len == 0 {
            return Ok(Self {
                fast: [0; 1 << FAST_BITS],
                counts,
                symbols: Vec::new(),
                max_len: 0,
            });
        }

        let mut left = 1i32;
        for len in 1..=MAX_BITS {
            left <<= 1;
            left -= counts[len] as i32;
            if left < 0 {
                return Err("deflate: oversubscribed huffman tree");
            }
        }

        let mut offsets = [0usize; MAX_BITS + 1];
        let mut total_syms = 0usize;
        for len in 1..=max_len {
            offsets[len] = total_syms;
            total_syms += counts[len] as usize;
        }

        let mut next_code = [0u16; MAX_BITS + 1];
        let mut code = 0u16;
        for bits in 1..=MAX_BITS {
            code = (code + counts[bits - 1]) << 1;
            next_code[bits] = code;
        }

        let mut symbols = vec![0u16; total_syms];
        let mut fast = [0u16; 1 << FAST_BITS];

        for (sym, &len_u8) in lengths.iter().enumerate() {
            let len = len_u8 as usize;
            if len == 0 {
                continue;
            }
            let slot = offsets[len];
            offsets[len] += 1;
            symbols[slot] = sym as u16;

            let c = next_code[len];
            next_code[len] += 1;

            if len <= FAST_BITS {
                let rev = reverse_bits(c, len);
                let entry = ((len as u16) << 12) | (sym as u16);
                let step = 1usize << len;
                let mut idx = rev as usize;
                while idx < (1 << FAST_BITS) {
                    fast[idx] = entry;
                    idx += step;
                }
            }
        }

        Ok(Self {
            fast,
            counts,
            symbols,
            max_len: max_len as u32,
        })
    }

    #[inline]
    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, &'static str> {
        if self.max_len == 0 {
            return Err("deflate: empty huffman table");
        }
        if br.bit_cnt < self.max_len {
            br.refill();
        }
        let fast_entry = self.fast[(br.bit_buf as usize) & FAST_MASK];
        if fast_entry != 0 {
            let len = (fast_entry >> 12) as u32;
            if br.bit_cnt >= len {
                br.bit_buf >>= len;
                br.bit_cnt -= len;
                return Ok(fast_entry & 0x0fff);
            }
        }

        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0usize;
        for len in 1..=(self.max_len as usize) {
            let bit = br.read_bits(1)? as i32;
            code |= bit;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("deflate: invalid huffman code")
    }
}

#[inline]
fn reverse_bits(mut code: u16, len: usize) -> u16 {
    let mut rev = 0u16;
    for _ in 0..len {
        rev = (rev << 1) | (code & 1);
        code >>= 1;
    }
    rev
}

fn build_fixed_tables() -> Result<(HuffTable, HuffTable), &'static str> {
    let mut lit = [0u8; 288];
    for l in &mut lit[0..=143] {
        *l = 8;
    }
    for l in &mut lit[144..=255] {
        *l = 9;
    }
    for l in &mut lit[256..=279] {
        *l = 7;
    }
    for l in &mut lit[280..=287] {
        *l = 8;
    }
    let dist = [5u8; 32];
    Ok((HuffTable::build(&lit)?, HuffTable::build(&dist)?))
}

fn read_dynamic_tables(br: &mut BitReader<'_>) -> Result<(HuffTable, HuffTable), &'static str> {
    let hlit = br.read_bits(5)? as usize + 257;
    let hdist = br.read_bits(5)? as usize + 1;
    let hclen = br.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err("deflate: invalid dynamic table sizes");
    }

    let mut cl_lens = [0u8; 19];
    for i in 0..hclen {
        cl_lens[CL_ORDER[i]] = br.read_bits(3)? as u8;
    }
    let cl_table = HuffTable::build(&cl_lens)?;

    let total = hlit + hdist;
    let mut lens = vec![0u8; total];
    let mut i = 0usize;
    while i < total {
        let sym = cl_table.decode(br)?;
        match sym {
            0..=15 => {
                lens[i] = sym as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err("deflate: repeat code with no previous length");
                }
                let prev = lens[i - 1];
                let rep = br.read_bits(2)? as usize + 3;
                if i + rep > total {
                    return Err("deflate: code length repeat overflow");
                }
                for slot in &mut lens[i..i + rep] {
                    *slot = prev;
                }
                i += rep;
            }
            17 => {
                let rep = br.read_bits(3)? as usize + 3;
                if i + rep > total {
                    return Err("deflate: zero repeat overflow");
                }
                i += rep;
            }
            18 => {
                let rep = br.read_bits(7)? as usize + 11;
                if i + rep > total {
                    return Err("deflate: long zero repeat overflow");
                }
                i += rep;
            }
            _ => return Err("deflate: invalid code length symbol"),
        }
    }

    if lens[256] == 0 {
        return Err("deflate: missing end-of-block symbol");
    }
    let lit_table = HuffTable::build(&lens[..hlit])?;
    let dist_table = HuffTable::build(&lens[hlit..])?;
    Ok((lit_table, dist_table))
}

fn inflate_into(src: &[u8], out: &mut Vec<u8>) -> Result<usize, &'static str> {
    let mut br = BitReader::new(src);
    let mut fixed_cache: Option<(HuffTable, HuffTable)> = None;

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                br.align_byte();
                let len = br.read_bits(16)? as u16;
                let nlen = br.read_bits(16)? as u16;
                if len ^ nlen != 0xffff {
                    return Err("deflate: stored block length complement mismatch");
                }
                br.read_aligned_bytes(len as usize, out)?;
            }
            1 | 2 => {
                let dyn_tables;
                let (lit_table, dist_table) = if btype == 1 {
                    if fixed_cache.is_none() {
                        fixed_cache = Some(build_fixed_tables()?);
                    }
                    fixed_cache.as_ref().unwrap()
                } else {
                    dyn_tables = read_dynamic_tables(&mut br)?;
                    &dyn_tables
                };

                loop {
                    let sym = lit_table.decode(&mut br)?;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let l_idx = (sym as usize) - 257;
                        if l_idx >= LEN_BASE.len() {
                            return Err("deflate: invalid length symbol");
                        }
                        let length = LEN_BASE[l_idx] as usize
                            + br.read_bits(LEN_EXTRA[l_idx] as u32)? as usize;

                        let d_sym = dist_table.decode(&mut br)? as usize;
                        if d_sym >= DIST_BASE.len() {
                            return Err("deflate: invalid distance symbol");
                        }
                        let dist = DIST_BASE[d_sym] as usize
                            + br.read_bits(DIST_EXTRA[d_sym] as u32)? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err("deflate: lookback distance out of bounds");
                        }

                        let start = out.len() - dist;
                        if dist >= length {
                            out.extend_from_within(start..start + length);
                        } else {
                            for i in 0..length {
                                let b = out[start + i];
                                out.push(b);
                            }
                        }
                    }
                }
            }
            _ => return Err("deflate: reserved block type 3"),
        }

        if bfinal != 0 {
            break;
        }
    }

    br.align_byte();
    Ok(br.bytes_consumed())
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        table[i as usize] = c;
    }
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xff) as usize;
        crc = table[idx] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompresses_real_gzip_and_passthrough() {
        // Minimal valid gzip for "Hello TinyASR Meeting!"
        let plain = b"Hello TinyASR Meeting!";
        assert_eq!(decode_maybe_gz(plain).unwrap(), plain);

        // Pre-encoded gzip of "Hello TinyASR!"
        let gz: &[u8] = &[
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0xf3, 0x48, 0xcd, 0xc9,
            0xc9, 0x57, 0x08, 0xc9, 0xcc, 0xab, 0x74, 0x0c, 0x0e, 0x52, 0x04, 0x00, 0xc2, 0x99,
            0xc4, 0xe5, 0x0e, 0x00, 0x00, 0x00,
        ];
        assert_eq!(decompress_gzip(gz).unwrap(), b"Hello TinyASR!");

        #[cfg(feature = "std")]
        if std::path::Path::new("models/tinypar.tpar.gz").exists() {
            let decompressed = read_file_maybe_gz("models/tinypar.tpar.gz").unwrap();
            assert!(decompressed.len() > 500_000);
        }
    }
}
