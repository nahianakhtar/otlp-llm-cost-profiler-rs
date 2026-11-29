//! Minimal gzip reader (RFC 1952 wrapper around RFC 1951 deflate), so the receiver and the
//! file reader accept compressed OTLP bodies without adding a dependency.

/// Largest decompressed size accepted, to stop a tiny body from expanding without bound.
pub const MAX_OUTPUT: usize = 128 * 1024 * 1024;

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
            let byte = *self.data.get(self.pos).ok_or("gzip data ends early")?;
            self.pos += 1;
            self.bit |= (byte as u32) << self.nbits;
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

/// Canonical Huffman table: symbol counts per code length plus symbols in code order.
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
        let mut left: i32 = 1;
        for &c in &count[1..] {
            left = (left << 1) - c as i32;
            if left < 0 {
                return Err("over-subscribed huffman code".into());
            }
        }
        let mut offs = [0u16; 16];
        for len in 1..15 {
            offs[len + 1] = offs[len] + count[len];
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
        Err("invalid huffman code".into())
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

fn codes(b: &mut Bits, out: &mut Vec<u8>, lit: &Huff, dist: &Huff) -> Result<(), String> {
    loop {
        let sym = lit.decode(b)? as usize;
        if sym < 256 {
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else {
            let i = sym - 257;
            if i >= 29 {
                return Err("bad length symbol".into());
            }
            let len = LEN_BASE[i] as usize + b.get(LEN_EXTRA[i] as u32)? as usize;
            let d = dist.decode(b)? as usize;
            if d >= 30 {
                return Err("bad distance symbol".into());
            }
            let dist_v = DIST_BASE[d] as usize + b.get(DIST_EXTRA[d] as u32)? as usize;
            if dist_v > out.len() {
                return Err("distance reaches before start of data".into());
            }
            for _ in 0..len {
                let byte = out[out.len() - dist_v];
                out.push(byte);
            }
        }
        if out.len() > MAX_OUTPUT {
            return Err("decompressed body is larger than 128 MiB".into());
        }
    }
}

fn inflate(data: &[u8]) -> Result<(Vec<u8>, usize), String> {
    let mut b = Bits {
        data,
        pos: 0,
        bit: 0,
        nbits: 0,
    };
    let mut out = Vec::new();
    loop {
        let last = b.get(1)?;
        match b.get(2)? {
            0 => {
                b.bit = 0;
                b.nbits = 0;
                let h = data.get(b.pos..b.pos + 4).ok_or("gzip data ends early")?;
                let len = u16::from_le_bytes([h[0], h[1]]);
                let nlen = u16::from_le_bytes([h[2], h[3]]);
                if len != !nlen {
                    return Err("stored block length check failed".into());
                }
                b.pos += 4;
                let chunk = data
                    .get(b.pos..b.pos + len as usize)
                    .ok_or("gzip data ends early")?;
                out.extend_from_slice(chunk);
                b.pos += len as usize;
            }
            1 => {
                let mut l = [8u8; 288];
                l[144..256].fill(9);
                l[256..280].fill(7);
                let lit = Huff::new(&l)?;
                let dist = Huff::new(&[5u8; 30])?;
                codes(&mut b, &mut out, &lit, &dist)?;
            }
            2 => {
                let nlen = b.get(5)? as usize + 257;
                let ndist = b.get(5)? as usize + 1;
                let ncode = b.get(4)? as usize + 4;
                if nlen > 286 || ndist > 30 {
                    return Err("bad dynamic block header".into());
                }
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut cl = [0u8; 19];
                for &o in ORDER.iter().take(ncode) {
                    cl[o] = b.get(3)? as u8;
                }
                let clh = Huff::new(&cl)?;
                let mut lengths = vec![0u8; nlen + ndist];
                let mut i = 0;
                while i < nlen + ndist {
                    let sym = clh.decode(&mut b)?;
                    if sym < 16 {
                        lengths[i] = sym as u8;
                        i += 1;
                    } else {
                        let (val, rep) = match sym {
                            16 => {
                                if i == 0 {
                                    return Err("repeat with no previous length".into());
                                }
                                (lengths[i - 1], 3 + b.get(2)? as usize)
                            }
                            17 => (0, 3 + b.get(3)? as usize),
                            _ => (0, 11 + b.get(7)? as usize),
                        };
                        if i + rep > nlen + ndist {
                            return Err("too many code lengths".into());
                        }
                        lengths[i..i + rep].fill(val);
                        i += rep;
                    }
                }
                if lengths[256] == 0 {
                    return Err("missing end of block code".into());
                }
                let lit = Huff::new(&lengths[..nlen])?;
                let dist = Huff::new(&lengths[nlen..])?;
                codes(&mut b, &mut out, &lit, &dist)?;
            }
            _ => return Err("bad deflate block type".into()),
        }
        if out.len() > MAX_OUTPUT {
            return Err("decompressed body is larger than 128 MiB".into());
        }
        if last == 1 {
            return Ok((out, b.pos));
        }
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, t) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *t = c;
    }
    let mut c = !0u32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Decompress one gzip member and verify its CRC32 and length.
pub fn decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    if !is_gzip(data) || data.len() < 18 {
        return Err("not a gzip stream".into());
    }
    if data[2] != 8 {
        return Err("unsupported gzip compression method".into());
    }
    let flg = data[3];
    let mut p = 10usize;
    let short = || "gzip header ends early".to_string();
    if flg & 4 != 0 {
        let n = data.get(p..p + 2).ok_or_else(short)?;
        p += 2 + u16::from_le_bytes([n[0], n[1]]) as usize;
    }
    for bit in [8u8, 16] {
        if flg & bit != 0 {
            let z = data
                .get(p..)
                .ok_or_else(short)?
                .iter()
                .position(|&c| c == 0);
            p += z.ok_or_else(short)? + 1;
        }
    }
    if flg & 2 != 0 {
        p += 2;
    }
    let body = data.get(p..).ok_or_else(short)?;
    let (out, used) = inflate(body)?;
    let t = body.get(used..used + 8).ok_or("gzip trailer missing")?;
    let crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
    let isize = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
    if crc != crc32(&out) || isize != out.len() as u32 {
        return Err("gzip checksum mismatch".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(h: &str) -> Vec<u8> {
        (0..h.len() / 2)
            .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    // Fixtures written by Python's gzip module at levels 9 (dynamic and fixed codes) and 0 (stored).
    const DYNAMIC: &str = "1f8b08000000000002ffab562a4a2dce2f2d4a4e0d2e48cc2b56b28a8ead55484fcd8b4fccd42b2d4e4c4fd5cbcc2b282d892fc9cf4ecd2b56303432303018951f951f951f951fb6f20c8c4ccc2cac6cec1c9c5cdc3cbc7cfc028242c222a262e2129252d232b272f20a8a4aca2aaa6aea1a9a5ada3aba7afa068646c626a666e6169656d636b676f60e8e4ece2eae6eee1e9e5ede3ebe7efe018141c121a161e1119151d131b171f1098949c929a969e9199959d939b979f9058545c525a565e5159555d535b575f50d8d4dcd2dad6ded1d9d5ddd3dbd7dfd13264e9a3c65eab4e93366ce9a3d67eebcf90b162e5abc64e9b2e52b56ae5abd66edbaf51b366edabc65ebb6ed3b76eedabd67efbefd070e1e3a7ce4e8b1e3274e9e3a7de6ecb9f3172e5eba7ce5eab5eb376edeba7de7eebdfb0f1e3e7afce4e9b3e72f5ebe7afde6edbbf71f3e7efafce5ebb7ef3f7efefafde7efbfff006c02cc3615060000";
    const FIXED: &str = "1f8b08000000000002ffcb48cdc9c957c84090008088f9e511000000";
    const STORED: &str =
        "1f8b08000000000000ff011100eeff68656c6c6f2068656c6c6f2068656c6c6f8088f9e511000000";

    #[test]
    fn dynamic_block() {
        let mut want = b"{\"resourceSpans\":[]} ".to_vec();
        for _ in 0..40 {
            want.extend_from_slice(b"gen_ai.usage.input_tokens 12000 ");
        }
        want.extend(0..=255u8);
        assert_eq!(decompress(&unhex(DYNAMIC)).unwrap(), want);
    }

    #[test]
    fn fixed_and_stored_blocks() {
        assert_eq!(decompress(&unhex(FIXED)).unwrap(), b"hello hello hello");
        assert_eq!(decompress(&unhex(STORED)).unwrap(), b"hello hello hello");
    }

    #[test]
    fn rejects_corruption_without_panicking() {
        let good = unhex(DYNAMIC);
        let mut bad_crc = good.clone();
        let n = bad_crc.len();
        bad_crc[n - 8] ^= 1;
        assert!(decompress(&bad_crc).is_err());
        for cut in 0..good.len() {
            assert!(decompress(&good[..cut]).is_err(), "cut at {cut}");
        }
        for i in 10..good.len() {
            let mut b = good.clone();
            b[i] ^= 0xff;
            let _ = decompress(&b);
        }
        assert!(decompress(b"not gzip at all, just text").is_err());
    }

    #[test]
    fn crc32_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
