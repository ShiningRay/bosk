//! 纯 Rust BLAKE2b-512（RFC 7693），零第三方依赖。
//!
//! minisign 默认的 `ED`（prehashed Ed25519）签名对文件做未加盐 64 字节
//! BLAKE2b（libsodium `crypto_generichash` 默认即 BLAKE2b-512）后再做纯
//! Ed25519 签名。为了在不引入新 crate 的前提下流式验证 `.minisig`（大文件
//! 无需整包读入内存），这里实现 RFC 7693 的 BLAKE2b-512 流式哈希。

const IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const SIGMA: [[usize; 16]; 12] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
];

const BLOCK_SIZE: usize = 128;

/// 流式 BLAKE2b-512 哈希器（64 字节输出）。
#[derive(Clone)]
pub struct Blake2b512 {
    h: [u64; 8],
    buf: [u8; BLOCK_SIZE],
    buf_len: usize,
    total_bytes: u128,
}

impl Default for Blake2b512 {
    fn default() -> Self {
        Self::new()
    }
}

impl Blake2b512 {
    /// 创建未加盐 BLAKE2b-512 实例。
    pub fn new() -> Self {
        // RFC 7693 参数块字：digest_length=64 (0x40)、key_length=0、fanout=1、depth=1。
        let mut h = IV;
        h[0] ^= 0x0101_0040;
        Self {
            h,
            buf: [0u8; BLOCK_SIZE],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    /// 一次性计算字节切片的 BLAKE2b-512。
    pub fn digest(data: &[u8]) -> [u8; 64] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }

    /// 追加一段输入数据。
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            // 缓冲已满且后面还有数据时先压缩当前块（保证最后一块留给 finalize）。
            if self.buf_len == BLOCK_SIZE {
                self.total_bytes += BLOCK_SIZE as u128;
                let block = self.buf;
                self.compress(&block, false);
                self.buf_len = 0;
            }
            let take = (BLOCK_SIZE - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
        }
    }

    /// 输出最终 64 字节摘要。
    pub fn finalize(mut self) -> [u8; 64] {
        self.total_bytes += self.buf_len as u128;
        self.buf[self.buf_len..].fill(0);
        let block = self.buf;
        self.compress(&block, true);
        let mut out = [0u8; 64];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; BLOCK_SIZE], last: bool) {
        let mut m = [0u64; 16];
        for (i, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
            m[i] = u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
        }
        let mut v = [0u64; 16];
        v[..8].copy_from_slice(&self.h);
        v[8..].copy_from_slice(&IV);
        let t0 = self.total_bytes as u64;
        let t1 = (self.total_bytes >> 64) as u64;
        v[12] ^= t0;
        v[13] ^= t1;
        if last {
            v[14] = !v[14];
        }

        for s in &SIGMA {
            g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
        }

        for i in 0..8 {
            self.h[i] ^= v[i] ^ v[i + 8];
        }
    }
}

#[inline]
fn g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn patterned(n: usize) -> Vec<u8> {
        (0..n).map(|i| ((i * 7) % 256) as u8).collect()
    }

    #[test]
    fn rfc7693_and_python_hashlib_vectors() {
        // Python hashlib.blake2b(...) 实测值。
        assert_eq!(
            hex(&Blake2b512::digest(b"")),
            "786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce"
        );
        assert_eq!(
            hex(&Blake2b512::digest(b"abc")),
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        );
        let vectors = [
            (
                0,
                "786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce",
            ),
            (
                1,
                "2fa3f686df876995167e7c2e5d74c4c7b6e48f8068fe0e44208344d480f7904c36963e44115fe3eb2a3ac8694c28bcb4f5a0f3276f2e79487d8219057a506e4b",
            ),
            (
                3,
                "fed14d4674b95b8f01131200012dea8038f0527549cf3a4b7a9479e3d31cef171de96eca5ba7037ab0c4ab9a409c316da23f4587cc9d37af686edf712ddc73cc",
            ),
            (
                64,
                "4f22eb776750038601ce338252d5e411027c097e78024cbe220355392e5bb32468fdb0ebba193436d781f4fa9d6eca6c6a8479aad634038cc8880cdd13c22d7d",
            ),
            (
                128,
                "0be555525cf1e0b9b74d2a743dd1ee3164b1de36feaa6084a1d054af06a5091346d6a2be5068fd5c612e0f8cbcefaacac2f5b309226bfc28817916fbc3ef0b23",
            ),
            (
                129,
                "31f95aa8eb1487ce670bc3c0c60ef98b83b7d7d88ff6b7d719fdc8838f301785591eed59d633b5f47b73aa828cf2dcdc775fc92c0de005ae9b7922b0f3251885",
            ),
            (
                1000,
                "b49dc7bf928d7dee879fafc64c1c93088810acc1f4a02264c4c09809c0f3dbc771e25e2dedce3dbbc0640da14af9fe42fb42b02c9fdff701b817f22192b7b2db",
            ),
        ];
        for (len, expected) in vectors {
            assert_eq!(
                hex(&Blake2b512::digest(&patterned(len))),
                expected,
                "len={len}"
            );
            // 乱序小块流式喂入必须得到相同结果。
            let mut h = Blake2b512::new();
            let data = patterned(len);
            let mut pos = 0;
            let mut step = 1;
            while pos < data.len() {
                let end = (pos + step).min(data.len());
                h.update(&data[pos..end]);
                pos = end;
                step = step % 37 + 1;
            }
            assert_eq!(hex(&h.finalize()), expected, "streaming len={len}");
        }
    }
}
