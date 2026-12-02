//! Minimal gzip decoder (RFC 1952 container, RFC 1951 deflate), no dependencies.
//!
//! Used by the receiver so exporters that compress request bodies, such as the Collector
//! `otlphttp` exporter (gzip is its default), can send spans directly. Output is capped so a
//! small hostile body cannot expand without limit.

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

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    nbits: u32,
}

impl<'a> Bits<'a> {
    fn need(&mut self, n: u32) -> Result<(), String> {
        while self.nbits < n {
            let b = *self.data.get(self.pos).ok_or("truncated gzip data")?;
            self.pos += 1;
            self.bit |= (b as u32) << self.nbits;
            self.nbits += 8;
        }
        Ok(())
    }
    fn take(&mut self, n: u32) -> Result<u32, String> {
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

/// Canonical Huffman table decoded bit by bit (small and plenty fast for trace bodies).
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Huffman, String> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let mut left: i32 = 1;
        for &c in counts.iter().skip(1) {
            left = (left << 1) - c as i32;
            if left < 0 {
                return Err("invalid huffman code lengths".into());
            }
        }
        let mut offs = [0u16; 16];
        for i in 1..15 {
            offs[i + 1] = offs[i] + counts[i];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        Ok(Huffman { counts, symbols })
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.take(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid huffman code".into())
    }
}

fn inflate_block(
    bits: &mut Bits,
    lit: &Huffman,
    dist: &Huffman,
    out: &mut Vec<u8>,
    max: usize,
) -> Result<(), String> {
    loop {
        let sym = lit.decode(bits)? as usize;
        if sym < 256 {
            if out.len() >= max {
                return Err("decompressed body too large".into());
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else {
            let i = sym - 257;
            if i >= 29 {
                return Err("invalid length symbol".into());
            }
            let len = LEN_BASE[i] as usize + bits.take(LEN_EXTRA[i] as u32)? as usize;
            let d = dist.decode(bits)? as usize;
            if d >= 30 {
                return Err("invalid distance symbol".into());
            }
            let dist_v = DIST_BASE[d] as usize + bits.take(DIST_EXTRA[d] as u32)? as usize;
            if dist_v > out.len() {
                return Err("distance too far back".into());
            }
            if out.len() + len > max {
                return Err("decompressed body too large".into());
            }
            let start = out.len() - dist_v;
            for k in 0..len {
                let b = out[start + k];
                out.push(b);
            }
        }
    }
}

fn inflate(data: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let mut bits = Bits {
        data,
        pos: 0,
        bit: 0,
        nbits: 0,
    };
    let mut out = Vec::new();
    loop {
        let last = bits.take(1)?;
        match bits.take(2)? {
            0 => {
                bits.bit = 0;
                bits.nbits = 0;
                let p = bits.pos;
                let hdr = data.get(p..p + 4).ok_or("truncated gzip data")?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]);
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if len != !nlen {
                    return Err("corrupt stored block".into());
                }
                let len = len as usize;
                let body = data.get(p + 4..p + 4 + len).ok_or("truncated gzip data")?;
                if out.len() + len > max {
                    return Err("decompressed body too large".into());
                }
                out.extend_from_slice(body);
                bits.pos = p + 4 + len;
            }
            1 => {
                let mut l = [0u8; 288];
                for (i, v) in l.iter_mut().enumerate() {
                    *v = match i {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    };
                }
                let lit = Huffman::new(&l)?;
                let dist = Huffman::new(&[5u8; 30])?;
                inflate_block(&mut bits, &lit, &dist, &mut out, max)?;
            }
            2 => {
                let nlen = bits.take(5)? as usize + 257;
                let ndist = bits.take(5)? as usize + 1;
                let ncode = bits.take(4)? as usize + 4;
                if nlen > 286 || ndist > 30 {
                    return Err("bad dynamic block header".into());
                }
                let mut cl = [0u8; 19];
                for &o in CL_ORDER.iter().take(ncode) {
                    cl[o] = bits.take(3)? as u8;
                }
                let clh = Huffman::new(&cl)?;
                let mut lengths = vec![0u8; nlen + ndist];
                let mut i = 0;
                while i < nlen + ndist {
                    let sym = clh.decode(&mut bits)?;
                    if sym < 16 {
                        lengths[i] = sym as u8;
                        i += 1;
                    } else {
                        let (prev, rep) = match sym {
                            16 => {
                                if i == 0 {
                                    return Err("bad repeat code".into());
                                }
                                (lengths[i - 1], 3 + bits.take(2)? as usize)
                            }
                            17 => (0, 3 + bits.take(3)? as usize),
                            _ => (0, 11 + bits.take(7)? as usize),
                        };
                        if i + rep > nlen + ndist {
                            return Err("bad repeat length".into());
                        }
                        for _ in 0..rep {
                            lengths[i] = prev;
                            i += 1;
                        }
                    }
                }
                if lengths[256] == 0 {
                    return Err("missing end of block code".into());
                }
                let lit = Huffman::new(&lengths[..nlen])?;
                let dist = Huffman::new(&lengths[nlen..])?;
                inflate_block(&mut bits, &lit, &dist, &mut out, max)?;
            }
            _ => return Err("invalid deflate block type".into()),
        }
        if last == 1 {
            // Stored blocks leave `pos` at the next byte; other blocks may have read ahead
            // whole bytes that were not consumed.
            let consumed = bits.pos - (bits.nbits / 8) as usize;
            return finish(out, data, consumed);
        }
    }
}

fn finish(out: Vec<u8>, data: &[u8], consumed: usize) -> Result<Vec<u8>, String> {
    let trailer = data
        .get(consumed..consumed + 8)
        .ok_or("truncated gzip trailer")?;
    let crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    let isize_ = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
    if isize_ != out.len() as u32 {
        return Err("gzip length check failed".into());
    }
    if crc != crc32(&out) {
        return Err("gzip checksum mismatch".into());
    }
    Ok(out)
}

fn crc32(data: &[u8]) -> u32 {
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
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// Decompress one gzip member. Fails if the output would exceed `max` bytes.
pub fn decompress(data: &[u8], max: usize) -> Result<Vec<u8>, String> {
    if data.len() < 18 || data[0] != 0x1f || data[1] != 0x8b {
        return Err("not a gzip body".into());
    }
    if data[2] != 8 {
        return Err("unsupported gzip method".into());
    }
    let flags = data[3];
    let mut p = 10usize;
    if flags & 4 != 0 {
        let n = u16::from_le_bytes([
            *data.get(p).ok_or("truncated gzip header")?,
            *data.get(p + 1).ok_or("truncated gzip header")?,
        ]) as usize;
        p += 2 + n;
    }
    for bit in [8u8, 16u8] {
        if flags & bit != 0 {
            let end = data
                .get(p..)
                .and_then(|s| s.iter().position(|&b| b == 0))
                .ok_or("truncated gzip header")?;
            p += end + 1;
        }
    }
    if flags & 2 != 0 {
        p += 2;
    }
    let payload = data.get(p..).ok_or("truncated gzip header")?;
    inflate(payload, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const FIXED: &str =
        "1f8b0800000000000203cb48cdc9c957c8c9c92d28ca4f53c840e601008228a8b61b000000";
    pub const DYNAMIC: &str = "1f8b0800000000000203959c5b6e5d370c45a7e209744cc5857b9114719ca0493f3afb023e7e90da6b51f2cf4d7c9e92f8dadca4ceedf1fbfd8fa7db3f5fee0fbf7f7cbb3fff7a78bafdbe3f3ffef7f0ebe7edf9e1cbfdf9cfdbdf6fffdc3e2e7e39fb787bfc7a6f17beddfcf6efebe1ebc2e59a7a5f79523b5d8ebf0eeffb8fbfee4fef17bd1e7c7dca75ae1fbb9e5046dea754def2f8f5dfe76fef4f2e775c27aedf72f87adb75efeb3bdb3c5fcfafb75d07ae937d2ccba46e219a3ec2ba7ee55afe6f9d437f6b1d665d947abc2f7aa8c13ac545022fa7cb4237315d8756bd69c3c1d9b787f48330cef7e75669f5c7b7f114bdbb5edbb4effaad5a09afccf5288f5be76b7693026f2a5615b74f6a955195ecd1955d2e6dfa938675ddaa5a577f9bf6eb70aa06b6255c4dba9e6c8f8ef1a669c5c3aa02f4456867569d7f79b9184ebe63bd3bfd93cad9065cac6c7d3abb19501e50e3f5a6a6916841551acd74db1f29947a5fd5c4656c61a0758d65bd3168bcdc1c42592e4ad385e92d1e245ca959490d3e65f8cd0c3fc4da8e84fcabd65545a92b82b246019b3e625c276b4ef176af5f46880368de7819f1d6bf8f86b5daac04c986454295163757e7d15c4f468a83b86576d29e4cd1272f684768b4fdccc7cc616ddbc83316b5f935e32f4a02b69ae175955079e4c74fbac4665aecaf9a31b01f754f58e7948b4bce65194b4e3edd4a5b88228f29f2c61cc22d4aac0421374dc8e552a5a2e4a1fd91f2e73bc31cc96edae355233f94259d12aa096b5788aa1b3aac5847d68127aa9b19d65d4d2cbc1158e68a06c003d413103dea54c1cf876ef61b206da84bd0d7ceacbf1d4ff7edab19a64a17a1270693f85408194c6a35cd98ee9c43ab474ed85b8e800f264b5bbd04da711a17c6ecf05d048f34b2e66f7f7d7dfa0843153a4b46be46dfd456f522d34a5627d0d62c52de06b0381256b3027a00d88721bb062d22f71aa0085d2700ba164f891230371d9682d40f7a619a754840b234f32c6bf8837553166918d694c1cd5ea86b4c9a7f8e1e22519c05efde4d413dec86b16ba7e9c4265fb59cbdf993b20a3317436489a29a9d37572fb65c5d6310730153e20209497f3df0a646e75503e5b74d185cbc75304cdd0f68ece5942fb26c8864d342ed7257241e53503765c6c9e54c44775d8029af051f6a31510491b60dd1ac8769a1c73d63526222949c393250c4e04152419b72a4d6710a74c0c646328677839d13360dd618535266fb391bea7642a888ad738df8c174302ec82037aafe2e670b468f9fa6546068398209b6b6ac34b06db7d92e0507627fd38aa7f54ac3b232c32a219c15a9038b5258ad9048a237f2568469343afbdcd72c5b997fca31805821a059178a70b1e9d45c7768f9f1c434738974d10acb77f1fc0991acc0474fe4ac4d5c6d0691be325ac8a9f7816cd8b5fae285f65b9761e60630d5170446847f2ad6405c585e20a698ebbafc205e012b703d1b6a78491503cac46a2c7840c8722438076341a12db1014096366115bc9e88ac16e035f957a41aa264b5ab852c9236a19a5a33a048a231126c2ff913693271cea0ec537230e1f572192634b00a6b4701f57f4056bab54c5471eefb5095a40493688fd1f50a0738c33982875c3c0d2c302265cb87b2a2af46194c0a10d707099e7a70ad434e1920f47410b4da334ce6469cb9f48ea6a2aefc186a61d970aa58f8c7b0a0eed17b93802c34dec1c4077883c93022c13298bae308f88279d2d4d0666b4b043b469c8114b5e45d670d2575318a83423327921209861296e5c89bb635512c73f264eb00d7cc774cfd83290772df88bc6104518983e0625e591d6975b9eb3c25744ceb2bb9a7258eb88463554442c1b65d2fe0a228a25aa790ecc7751be089d165f40107ee0a9fc6fa675d875d84048e56094268737064ce7c4d0bc425a6cf47ffc2f481e542ea908968353f768076d0018491517ae61d1ee096b72098725075925cc7935ad684c51d8630022118b9cf0088c121e4270e0d318e74cd3909e83065572fb0e0977d1dda0e35439864136d0d2c6111e7ce89b775be7b124169118b7dc2611e6ff664b9f5f3623e4c852469f04d95f40019f87d5efc04fdd6c0b9ab1e6e5b15c487068db6e14389e8c2cd1ac304e6286bc2d8f40a8f1ce2cc4f5a4c541c90aa98d067d3eba54006dcc408ccd3538ef5c9887f9e3f28dbc51dcdbac705dabdfc1ee3070d8c08257fda8024299420eb91103ac08b508f03189d8d69871d3311c573af4670b9b32d8276ebb0a9e9599c6e3a57f4597b287d92fb9b104c2e07aec8aedf6d56811aead8bcbe7246e1b9b429056cf77ce74b5233ce79ee8b1c409365a54ca59569acb4bf4af0de15b98f3b46ac37fda05249bd396317ca67368c69db2de672a41e889db1c760e859919462e01cb86f7120af7042d8773ac18ed998a7de3f86162a510e16e992bd4f626c46a2e55257b4dd13306c8e3dab4093cd41c96aa411d68d1cde266795d761d7e8d4ffeb65396d1c3ff52389cc284e0a38ce3782ca46a12bda46b46126fa8517289aedfd532332442dca761d70e62a1db5d70f96b36f45d2f61d492301c28daae03553d03083a3874d59195681dcb21de7b010589f04a23eb3fda957ca3273dddbeb5bd17235958f1992807d8d13ec4d5b08081059efc3d4283d4cce1a5e4ff6e1674f87ec899a02a791bc0945540253a57ea02e941794ec71b4a561a32a6d4791567fa3908eead69c2061520476201c19ee62d8c070efa39f3e6c0161d43a5bb5280a3826964912addd7e41ed93b2cce773c8e710666af3e02227623a080d800b1b6a9c537dc5ba3b71f97d1d29a9181b3bfbd0a09027e16926e4e6766426bbcf7694326d0b633a6a742599425c232a8d923d0bfd599b9696b05d2f12b33707a505e01f86d2bd7ff563fa50d069bbaaed80daeea639ad5967c564ac2ecb0e1c6f1fa032185a6394200c9f6277a37c4fc33bbd8f136ffb3480859c9302fe36dde62a4208625adc23caccbf8a33c3da4dc0392193cf361a9b47956065e5c669772836228c7de0439d5e0aaabbaf11cced0dd627bceeeaf10a31b4d15a77ae3a286e36e51833ed1a30a3d016895de0dc7a0e73f033853ce4c3332e3f60e2e51b18232799e9eaa614e9bb0061b6b0a341cdcb3e32147b6cd4f827bc0ce49672af079d1c333b377e2f458b9d095b9cce839e3e368993066336b1cce730c242a0d4aff7f8e62e02e4675f98080c2abbe3fbc3ff0746fb6a04c6510000";
    pub const STORED: &str = "1f8b0800000000000403011b00e4ff68656c6c6f206c6c6d70726f662068656c6c6f206c6c6d70726f668228a8b61b000000";

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn fixed_huffman_block() {
        let out = decompress(&unhex(FIXED), 1 << 20).unwrap();
        assert_eq!(out, b"hello llmprof hello llmprof");
    }

    #[test]
    fn stored_block() {
        let out = decompress(&unhex(STORED), 1 << 20).unwrap();
        assert_eq!(out, b"hello llmprof hello llmprof");
    }

    #[test]
    fn dynamic_huffman_block() {
        let out = decompress(&unhex(DYNAMIC), 1 << 20).unwrap();
        assert_eq!(out.len(), 20934);
        let text = String::from_utf8(out).unwrap();
        let ok = [
            "span",
            "gen_ai",
            "tokens",
            "cache",
            "model",
            "acme-large",
            "latency",
            "chunk",
        ];
        assert!(text.split(' ').all(|w| ok.contains(&w)));
        assert_eq!(text.split(' ').count(), 3000);
    }

    #[test]
    fn output_cap_is_enforced() {
        let err = decompress(&unhex(DYNAMIC), 1000).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn corrupt_checksum_is_rejected() {
        let mut z = unhex(FIXED);
        let n = z.len();
        z[n - 8] ^= 0xff;
        assert!(decompress(&z, 1 << 20).is_err());
    }

    #[test]
    fn every_truncation_errors_without_panicking() {
        for fixture in [FIXED, STORED, DYNAMIC] {
            let z = unhex(fixture);
            for cut in 0..z.len() {
                assert!(decompress(&z[..cut], 1 << 20).is_err(), "cut {cut}");
            }
        }
    }

    #[test]
    fn rejects_non_gzip() {
        assert!(decompress(b"plain text that is long enough to pass", 100).is_err());
    }
}
