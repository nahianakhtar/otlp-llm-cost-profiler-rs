//! Minimal gzip (RFC 1952) and DEFLATE (RFC 1951) decoder, so compressed OTLP bodies and
//! `.gz` trace files can be read without adding a dependency.
//!
//! Output size is capped by the caller to stop decompression bombs. Every malformed input
//! returns an error; nothing here panics on bad bytes.

/// True if the bytes start with the gzip magic number.
pub fn is_gzip(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] == 0x1f && b[1] == 0x8b
}

/// Decode one or more concatenated gzip members. Fails if output would exceed `max_out`.
pub fn gunzip(data: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        pos = member(data, pos, &mut out, max_out)?;
        if pos >= data.len() {
            return Ok(out);
        }
        if !is_gzip(&data[pos..]) {
            return Err("gzip: trailing bytes after last member".into());
        }
    }
}

fn member(d: &[u8], mut pos: usize, out: &mut Vec<u8>, max_out: usize) -> Result<usize, String> {
    let need = |pos: usize, n: usize| -> Result<(), String> {
        if pos.checked_add(n).is_some_and(|e| e <= d.len()) {
            Ok(())
        } else {
            Err("gzip: truncated input".to_string())
        }
    };
    need(pos, 10)?;
    if !is_gzip(&d[pos..]) || d[pos + 2] != 8 {
        return Err("gzip: bad header".into());
    }
    let flags = d[pos + 3];
    pos += 10;
    if flags & 4 != 0 {
        need(pos, 2)?;
        let xlen = d[pos] as usize | (d[pos + 1] as usize) << 8;
        need(pos, 2 + xlen)?;
        pos += 2 + xlen;
    }
    for bit in [8u8, 16] {
        if flags & bit != 0 {
            let end = d[pos..]
                .iter()
                .position(|&b| b == 0)
                .ok_or("gzip: truncated header")?;
            pos += end + 1;
        }
    }
    if flags & 2 != 0 {
        need(pos, 2)?;
        pos += 2;
    }
    let start = out.len();
    let mut r = Bits { d, pos, bit: 0 };
    inflate(&mut r, out, max_out)?;
    let end = r.byte_pos();
    need(end, 8)?;
    let crc = u32::from_le_bytes(d[end..end + 4].try_into().unwrap());
    let isize = u32::from_le_bytes(d[end + 4..end + 8].try_into().unwrap());
    let body = &out[start..];
    if crc32(body) != crc {
        return Err("gzip: checksum mismatch".into());
    }
    if body.len() as u32 != isize {
        return Err("gzip: length mismatch".into());
    }
    Ok(end + 8)
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (!(crc & 1)).wrapping_add(1));
        }
    }
    !crc
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    bit: u8,
}

impl Bits<'_> {
    fn one(&mut self) -> Result<u32, String> {
        let b = *self.d.get(self.pos).ok_or("deflate: truncated input")?;
        let v = (b >> self.bit) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.pos += 1;
        }
        Ok(v as u32)
    }
    fn bits(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for i in 0..n {
            v |= self.one()? << i;
        }
        Ok(v)
    }
    fn align(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.pos += 1;
        }
    }
    fn byte_pos(&self) -> usize {
        self.pos + usize::from(self.bit != 0)
    }
}

struct Huff {
    count: [u16; 16],
    symbol: Vec<u16>,
}

impl Huff {
    fn new(lengths: &[u8]) -> Result<Huff, String> {
        let mut count = [0u16; 16];
        for &l in lengths {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut left = 1i32;
        for &c in &count[1..] {
            left = (left << 1) - c as i32;
            if left < 0 {
                return Err("deflate: over-subscribed code".into());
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
        Ok(Huff { count, symbol })
    }
    fn decode(&self, r: &mut Bits) -> Result<usize, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= r.one()? as i32;
            let c = self.count[len] as i32;
            if code - c < first {
                return Ok(self.symbol[(index + (code - first)) as usize] as usize);
            }
            index += c;
            first = (first + c) << 1;
            code <<= 1;
        }
        Err("deflate: bad code".into())
    }
}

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

fn inflate(r: &mut Bits, out: &mut Vec<u8>, max_out: usize) -> Result<(), String> {
    let base = out.len();
    loop {
        let last = r.one()?;
        match r.bits(2)? {
            0 => {
                r.align();
                let p = r.pos;
                if p + 4 > r.d.len() {
                    return Err("deflate: truncated input".into());
                }
                let len = u16::from_le_bytes([r.d[p], r.d[p + 1]]);
                let nlen = u16::from_le_bytes([r.d[p + 2], r.d[p + 3]]);
                if len != !nlen {
                    return Err("deflate: bad stored block".into());
                }
                let len = len as usize;
                if p + 4 + len > r.d.len() {
                    return Err("deflate: truncated input".into());
                }
                if out.len() - base + len > max_out {
                    return Err("decompressed body too large".into());
                }
                out.extend_from_slice(&r.d[p + 4..p + 4 + len]);
                r.pos = p + 4 + len;
            }
            1 => {
                let mut l = [8u8; 288];
                l[144..256].fill(9);
                l[256..280].fill(7);
                let lit = Huff::new(&l)?;
                let dist = Huff::new(&[5u8; 30])?;
                codes(r, out, base, max_out, &lit, &dist)?;
            }
            2 => {
                let nlen = r.bits(5)? as usize + 257;
                let ndist = r.bits(5)? as usize + 1;
                let ncode = r.bits(4)? as usize + 4;
                if nlen > 286 || ndist > 30 {
                    return Err("deflate: bad counts".into());
                }
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut cl = [0u8; 19];
                for &o in ORDER.iter().take(ncode) {
                    cl[o] = r.bits(3)? as u8;
                }
                let clh = Huff::new(&cl)?;
                let mut lengths = vec![0u8; nlen + ndist];
                let mut i = 0;
                while i < nlen + ndist {
                    let sym = clh.decode(r)?;
                    if sym < 16 {
                        lengths[i] = sym as u8;
                        i += 1;
                    } else {
                        let (val, rep) = match sym {
                            16 => {
                                if i == 0 {
                                    return Err("deflate: bad repeat".into());
                                }
                                (lengths[i - 1], 3 + r.bits(2)? as usize)
                            }
                            17 => (0, 3 + r.bits(3)? as usize),
                            _ => (0, 11 + r.bits(7)? as usize),
                        };
                        if i + rep > nlen + ndist {
                            return Err("deflate: bad repeat".into());
                        }
                        lengths[i..i + rep].fill(val);
                        i += rep;
                    }
                }
                let lit = Huff::new(&lengths[..nlen])?;
                let dist = Huff::new(&lengths[nlen..])?;
                codes(r, out, base, max_out, &lit, &dist)?;
            }
            _ => return Err("deflate: bad block type".into()),
        }
        if last == 1 {
            return Ok(());
        }
    }
}

fn codes(
    r: &mut Bits,
    out: &mut Vec<u8>,
    base: usize,
    max_out: usize,
    lit: &Huff,
    dist: &Huff,
) -> Result<(), String> {
    loop {
        let sym = lit.decode(r)?;
        if sym < 256 {
            if out.len() - base >= max_out {
                return Err("decompressed body too large".into());
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else {
            let s = sym - 257;
            if s >= 29 {
                return Err("deflate: bad length symbol".into());
            }
            let len = LEN_BASE[s] as usize + r.bits(LEN_EXTRA[s] as u32)? as usize;
            let ds = dist.decode(r)?;
            if ds >= 30 {
                return Err("deflate: bad distance symbol".into());
            }
            let d = DIST_BASE[ds] as usize + r.bits(DIST_EXTRA[ds] as u32)? as usize;
            if d > out.len() - base {
                return Err("deflate: distance too far back".into());
            }
            if out.len() - base + len > max_out {
                return Err("decompressed body too large".into());
            }
            for _ in 0..len {
                out.push(out[out.len() - d]);
            }
        }
    }
}
