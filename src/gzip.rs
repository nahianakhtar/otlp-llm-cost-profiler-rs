//! Minimal gzip reader (RFC 1952 container, RFC 1951 deflate) with no dependencies.
//!
//! The OpenTelemetry Collector `otlphttp` exporter compresses request bodies with gzip by
//! default, so a receiver that only takes plain bodies rejects the most common setup.
//! Output is capped by the caller to stop a small body from expanding without limit.

const FIXED_LEN_BASE: [u16; 29] = [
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
const CLEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// True when the bytes start with the gzip magic number.
pub fn is_gzip(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] == 0x1f && b[1] == 0x8b
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    nbits: u32,
}

impl Bits<'_> {
    fn need(&mut self, n: u32) -> Result<(), String> {
        while self.nbits < n {
            let b = *self.data.get(self.pos).ok_or("gzip data ends early")?;
            self.pos += 1;
            self.bit |= (b as u32) << self.nbits;
            self.nbits += 8;
        }
        Ok(())
    }
    fn get(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.need(n)?;
        let v = self.bit & ((1u32 << n) - 1);
        self.bit >>= n;
        self.nbits -= n;
        Ok(v)
    }
}

/// Canonical Huffman table: symbol counts and symbols sorted by code length.
struct Huffman {
    count: [u16; 16],
    symbol: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Huffman, String> {
        let mut count = [0u16; 16];
        for &l in lengths {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut left = 1i32;
        for c in &count[1..] {
            left = (left << 1) - *c as i32;
            if left < 0 {
                return Err("bad huffman table".into());
            }
        }
        let mut offs = [0u16; 16];
        for i in 1..15 {
            offs[i + 1] = offs[i] + count[i];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (s, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbol[offs[l as usize] as usize] = s as u16;
                offs[l as usize] += 1;
            }
        }
        Ok(Huffman { count, symbol })
    }

    fn decode(&self, b: &mut Bits) -> Result<u16, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= b.get(1)? as i32;
            let c = self.count[len] as i32;
            if code - c < first {
                return Ok(self.symbol[(index + (code - first)) as usize]);
            }
            index += c;
            first = (first + c) << 1;
            code <<= 1;
        }
        Err("bad huffman code".into())
    }
}

fn inflate(data: &[u8], max_out: usize) -> Result<(Vec<u8>, usize), String> {
    let mut b = Bits {
        data,
        pos: 0,
        bit: 0,
        nbits: 0,
    };
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = b.get(1)?;
        match b.get(2)? {
            0 => {
                b.bit = 0;
                b.nbits = 0;
                let h = data.get(b.pos..b.pos + 4).ok_or("gzip data ends early")?;
                let len = u16::from_le_bytes([h[0], h[1]]);
                if len != !u16::from_le_bytes([h[2], h[3]]) {
                    return Err("bad stored block length".into());
                }
                b.pos += 4;
                let raw = data
                    .get(b.pos..b.pos + len as usize)
                    .ok_or("gzip data ends early")?;
                b.pos += len as usize;
                if out.len() + raw.len() > max_out {
                    return Err("decompressed body too large".into());
                }
                out.extend_from_slice(raw);
            }
            t @ (1 | 2) => {
                let (lit, dist) = if t == 1 {
                    let mut l = [8u8; 288];
                    l[144..256].fill(9);
                    l[256..280].fill(7);
                    (Huffman::new(&l)?, Huffman::new(&[5u8; 30])?)
                } else {
                    let nlen = b.get(5)? as usize + 257;
                    let ndist = b.get(5)? as usize + 1;
                    let ncode = b.get(4)? as usize + 4;
                    if nlen > 286 || ndist > 30 {
                        return Err("bad dynamic block header".into());
                    }
                    let mut cl = [0u8; 19];
                    for &i in CLEN_ORDER.iter().take(ncode) {
                        cl[i] = b.get(3)? as u8;
                    }
                    let clh = Huffman::new(&cl)?;
                    let mut lens = vec![0u8; nlen + ndist];
                    let mut i = 0;
                    while i < nlen + ndist {
                        let sym = clh.decode(&mut b)?;
                        if sym < 16 {
                            lens[i] = sym as u8;
                            i += 1;
                            continue;
                        }
                        let (val, rep) = match sym {
                            16 => (
                                *lens.get(i.wrapping_sub(1)).ok_or("bad repeat")?,
                                3 + b.get(2)?,
                            ),
                            17 => (0, 3 + b.get(3)?),
                            _ => (0, 11 + b.get(7)?),
                        };
                        if i + rep as usize > nlen + ndist {
                            return Err("bad code length repeat".into());
                        }
                        lens[i..i + rep as usize].fill(val);
                        i += rep as usize;
                    }
                    (Huffman::new(&lens[..nlen])?, Huffman::new(&lens[nlen..])?)
                };
                loop {
                    let sym = lit.decode(&mut b)? as usize;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let s = sym - 257;
                        if s >= 29 {
                            return Err("bad length symbol".into());
                        }
                        let len = FIXED_LEN_BASE[s] as usize + b.get(LEN_EXTRA[s] as u32)? as usize;
                        let ds = dist.decode(&mut b)? as usize;
                        if ds >= 30 {
                            return Err("bad distance symbol".into());
                        }
                        let d = DIST_BASE[ds] as usize + b.get(DIST_EXTRA[ds] as u32)? as usize;
                        if d > out.len() {
                            return Err("distance too far back".into());
                        }
                        for _ in 0..len {
                            out.push(out[out.len() - d]);
                        }
                    }
                    if out.len() > max_out {
                        return Err("decompressed body too large".into());
                    }
                }
            }
            _ => return Err("bad deflate block type".into()),
        }
        if last == 1 {
            break;
        }
    }
    Ok((out, b.pos))
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (!(crc & 1)).wrapping_add(1));
        }
    }
    !crc
}

/// Decompress a single gzip member, verifying its CRC32 and length. `max_out` caps the output.
pub fn decompress(data: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    if !is_gzip(data) || data.len() < 18 {
        return Err("not a gzip stream".into());
    }
    if data[2] != 8 {
        return Err("unsupported gzip method".into());
    }
    let flags = data[3];
    let mut pos = 10usize;
    if flags & 4 != 0 {
        let n = u16::from_le_bytes([
            *data.get(pos).ok_or("gzip header ends early")?,
            *data.get(pos + 1).ok_or("gzip header ends early")?,
        ]) as usize;
        pos += 2 + n;
    }
    for bit in [8u8, 16] {
        if flags & bit != 0 {
            let end = data
                .get(pos..)
                .and_then(|s| s.iter().position(|&c| c == 0))
                .ok_or("gzip header ends early")?;
            pos += end + 1;
        }
    }
    if flags & 2 != 0 {
        pos += 2;
    }
    let body = data.get(pos..).ok_or("gzip header ends early")?;
    let (out, used) = inflate(body, max_out)?;
    let t = body.get(used..used + 8).ok_or("gzip trailer missing")?;
    if u32::from_le_bytes([t[0], t[1], t[2], t[3]]) != crc32(&out) {
        return Err("gzip checksum mismatch".into());
    }
    if u32::from_le_bytes([t[4], t[5], t[6], t[7]]) != out.len() as u32 {
        return Err("gzip length mismatch".into());
    }
    Ok(out)
}
