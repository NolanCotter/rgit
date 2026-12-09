//! Dependency-free core primitives for the small hot-path binary.
//!
//! The code in this module implements only the conservative subset needed for
//! SHA-1 repositories with loose and packed objects. Callers fall back to
//! the full implementation whenever a repository feature outside that
//! subset appears.

use std::ffi::c_ulong;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

#[link(name = "z")]
unsafe extern "C" {
    fn compressBound(source_len: c_ulong) -> c_ulong;
    fn compress2(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
        level: i32,
    ) -> i32;
    fn uncompress(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
    ) -> i32;
}

pub type Oid = [u8; 20];

struct Sha1 {
    h: [u32; 5],
    block: [u8; 64],
    block_len: usize,
    total_len: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            h: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
            block: [0u8; 64],
            block_len: 0,
            total_len: 0,
        }
    }

    fn compress(&mut self, chunk: &[u8]) {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::is_x86_feature_detected;
            // SHA-NI turns each block into ~20 hardware instructions. The
            // feature checks are cached in std after the first call.
            if is_x86_feature_detected!("sha")
                && is_x86_feature_detected!("ssse3")
                && is_x86_feature_detected!("sse4.1")
            {
                // SAFETY: all instruction sets used by the routine were
                // detected at runtime.
                unsafe { sha_ni::compress(&mut self.h, chunk) };
                return;
            }
        }
        self.compress_soft(chunk);
    }

    fn compress_soft(&mut self, chunk: &[u8]) {
        debug_assert_eq!(chunk.len(), 64);
        let mut w = [0u32; 80];
        for (i, word) in w[..16].iter_mut().enumerate() {
            *word = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        w[16] = (w[13] ^ w[8] ^ w[2] ^ w[0]).rotate_left(1);
        w[17] = (w[14] ^ w[9] ^ w[3] ^ w[1]).rotate_left(1);
        w[18] = (w[15] ^ w[10] ^ w[4] ^ w[2]).rotate_left(1);
        w[19] = (w[16] ^ w[11] ^ w[5] ^ w[3]).rotate_left(1);
        w[20] = (w[17] ^ w[12] ^ w[6] ^ w[4]).rotate_left(1);
        w[21] = (w[18] ^ w[13] ^ w[7] ^ w[5]).rotate_left(1);
        w[22] = (w[19] ^ w[14] ^ w[8] ^ w[6]).rotate_left(1);
        w[23] = (w[20] ^ w[15] ^ w[9] ^ w[7]).rotate_left(1);
        w[24] = (w[21] ^ w[16] ^ w[10] ^ w[8]).rotate_left(1);
        w[25] = (w[22] ^ w[17] ^ w[11] ^ w[9]).rotate_left(1);
        w[26] = (w[23] ^ w[18] ^ w[12] ^ w[10]).rotate_left(1);
        w[27] = (w[24] ^ w[19] ^ w[13] ^ w[11]).rotate_left(1);
        w[28] = (w[25] ^ w[20] ^ w[14] ^ w[12]).rotate_left(1);
        w[29] = (w[26] ^ w[21] ^ w[15] ^ w[13]).rotate_left(1);
        w[30] = (w[27] ^ w[22] ^ w[16] ^ w[14]).rotate_left(1);
        w[31] = (w[28] ^ w[23] ^ w[17] ^ w[15]).rotate_left(1);
        w[32] = (w[29] ^ w[24] ^ w[18] ^ w[16]).rotate_left(1);
        w[33] = (w[30] ^ w[25] ^ w[19] ^ w[17]).rotate_left(1);
        w[34] = (w[31] ^ w[26] ^ w[20] ^ w[18]).rotate_left(1);
        w[35] = (w[32] ^ w[27] ^ w[21] ^ w[19]).rotate_left(1);
        w[36] = (w[33] ^ w[28] ^ w[22] ^ w[20]).rotate_left(1);
        w[37] = (w[34] ^ w[29] ^ w[23] ^ w[21]).rotate_left(1);
        w[38] = (w[35] ^ w[30] ^ w[24] ^ w[22]).rotate_left(1);
        w[39] = (w[36] ^ w[31] ^ w[25] ^ w[23]).rotate_left(1);
        w[40] = (w[37] ^ w[32] ^ w[26] ^ w[24]).rotate_left(1);
        w[41] = (w[38] ^ w[33] ^ w[27] ^ w[25]).rotate_left(1);
        w[42] = (w[39] ^ w[34] ^ w[28] ^ w[26]).rotate_left(1);
        w[43] = (w[40] ^ w[35] ^ w[29] ^ w[27]).rotate_left(1);
        w[44] = (w[41] ^ w[36] ^ w[30] ^ w[28]).rotate_left(1);
        w[45] = (w[42] ^ w[37] ^ w[31] ^ w[29]).rotate_left(1);
        w[46] = (w[43] ^ w[38] ^ w[32] ^ w[30]).rotate_left(1);
        w[47] = (w[44] ^ w[39] ^ w[33] ^ w[31]).rotate_left(1);
        w[48] = (w[45] ^ w[40] ^ w[34] ^ w[32]).rotate_left(1);
        w[49] = (w[46] ^ w[41] ^ w[35] ^ w[33]).rotate_left(1);
        w[50] = (w[47] ^ w[42] ^ w[36] ^ w[34]).rotate_left(1);
        w[51] = (w[48] ^ w[43] ^ w[37] ^ w[35]).rotate_left(1);
        w[52] = (w[49] ^ w[44] ^ w[38] ^ w[36]).rotate_left(1);
        w[53] = (w[50] ^ w[45] ^ w[39] ^ w[37]).rotate_left(1);
        w[54] = (w[51] ^ w[46] ^ w[40] ^ w[38]).rotate_left(1);
        w[55] = (w[52] ^ w[47] ^ w[41] ^ w[39]).rotate_left(1);
        w[56] = (w[53] ^ w[48] ^ w[42] ^ w[40]).rotate_left(1);
        w[57] = (w[54] ^ w[49] ^ w[43] ^ w[41]).rotate_left(1);
        w[58] = (w[55] ^ w[50] ^ w[44] ^ w[42]).rotate_left(1);
        w[59] = (w[56] ^ w[51] ^ w[45] ^ w[43]).rotate_left(1);
        w[60] = (w[57] ^ w[52] ^ w[46] ^ w[44]).rotate_left(1);
        w[61] = (w[58] ^ w[53] ^ w[47] ^ w[45]).rotate_left(1);
        w[62] = (w[59] ^ w[54] ^ w[48] ^ w[46]).rotate_left(1);
        w[63] = (w[60] ^ w[55] ^ w[49] ^ w[47]).rotate_left(1);
        w[64] = (w[61] ^ w[56] ^ w[50] ^ w[48]).rotate_left(1);
        w[65] = (w[62] ^ w[57] ^ w[51] ^ w[49]).rotate_left(1);
        w[66] = (w[63] ^ w[58] ^ w[52] ^ w[50]).rotate_left(1);
        w[67] = (w[64] ^ w[59] ^ w[53] ^ w[51]).rotate_left(1);
        w[68] = (w[65] ^ w[60] ^ w[54] ^ w[52]).rotate_left(1);
        w[69] = (w[66] ^ w[61] ^ w[55] ^ w[53]).rotate_left(1);
        w[70] = (w[67] ^ w[62] ^ w[56] ^ w[54]).rotate_left(1);
        w[71] = (w[68] ^ w[63] ^ w[57] ^ w[55]).rotate_left(1);
        w[72] = (w[69] ^ w[64] ^ w[58] ^ w[56]).rotate_left(1);
        w[73] = (w[70] ^ w[65] ^ w[59] ^ w[57]).rotate_left(1);
        w[74] = (w[71] ^ w[66] ^ w[60] ^ w[58]).rotate_left(1);
        w[75] = (w[72] ^ w[67] ^ w[61] ^ w[59]).rotate_left(1);
        w[76] = (w[73] ^ w[68] ^ w[62] ^ w[60]).rotate_left(1);
        w[77] = (w[74] ^ w[69] ^ w[63] ^ w[61]).rotate_left(1);
        w[78] = (w[75] ^ w[70] ^ w[64] ^ w[62]).rotate_left(1);
        w[79] = (w[76] ^ w[71] ^ w[65] ^ w[63]).rotate_left(1);
        let (mut a, mut b, mut c, mut d, mut e) =
            (self.h[0], self.h[1], self.h[2], self.h[3], self.h[4]);
        macro_rules! round {
            ($f:expr, $k:expr, $wi:expr) => {{
                let temp = a
                    .rotate_left(5)
                    .wrapping_add($f)
                    .wrapping_add(e)
                    .wrapping_add($k)
                    .wrapping_add($wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }};
        }
        round!((b & c) | ((!b) & d), 0x5a827999, w[0]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[1]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[2]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[3]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[4]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[5]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[6]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[7]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[8]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[9]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[10]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[11]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[12]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[13]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[14]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[15]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[16]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[17]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[18]);
        round!((b & c) | ((!b) & d), 0x5a827999, w[19]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[20]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[21]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[22]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[23]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[24]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[25]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[26]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[27]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[28]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[29]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[30]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[31]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[32]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[33]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[34]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[35]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[36]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[37]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[38]);
        round!(b ^ c ^ d, 0x6ed9eba1, w[39]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[40]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[41]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[42]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[43]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[44]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[45]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[46]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[47]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[48]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[49]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[50]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[51]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[52]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[53]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[54]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[55]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[56]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[57]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[58]);
        round!((b & c) | (b & d) | (c & d), 0x8f1bbcdc, w[59]);
        round!(b ^ c ^ d, 0xca62c1d6, w[60]);
        round!(b ^ c ^ d, 0xca62c1d6, w[61]);
        round!(b ^ c ^ d, 0xca62c1d6, w[62]);
        round!(b ^ c ^ d, 0xca62c1d6, w[63]);
        round!(b ^ c ^ d, 0xca62c1d6, w[64]);
        round!(b ^ c ^ d, 0xca62c1d6, w[65]);
        round!(b ^ c ^ d, 0xca62c1d6, w[66]);
        round!(b ^ c ^ d, 0xca62c1d6, w[67]);
        round!(b ^ c ^ d, 0xca62c1d6, w[68]);
        round!(b ^ c ^ d, 0xca62c1d6, w[69]);
        round!(b ^ c ^ d, 0xca62c1d6, w[70]);
        round!(b ^ c ^ d, 0xca62c1d6, w[71]);
        round!(b ^ c ^ d, 0xca62c1d6, w[72]);
        round!(b ^ c ^ d, 0xca62c1d6, w[73]);
        round!(b ^ c ^ d, 0xca62c1d6, w[74]);
        round!(b ^ c ^ d, 0xca62c1d6, w[75]);
        round!(b ^ c ^ d, 0xca62c1d6, w[76]);
        round!(b ^ c ^ d, 0xca62c1d6, w[77]);
        round!(b ^ c ^ d, 0xca62c1d6, w[78]);
        round!(b ^ c ^ d, 0xca62c1d6, w[79]);
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.block_len != 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let block = self.block;
                self.compress(&block);
                self.block_len = 0;
            }
        }
        while data.len() >= 64 {
            self.compress(&data[..64]);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    fn finish(mut self) -> Oid {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.block_len != 56 {
            self.update(&[0]);
        }
        self.update(&bit_len.to_be_bytes());
        debug_assert_eq!(self.block_len, 0);
        let mut out = [0u8; 20];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// SHA-1 compression using the x86 SHA extensions (Intel/AMD SHA-NI).
///
/// The round structure follows Intel's published SHA-1 example: four message
/// registers hold a rolling window of the expanded message schedule, and
/// `sha1rnds4` consumes four rounds per instruction while `sha1nexte` folds
/// the next scheduled word into the E state.
#[cfg(target_arch = "x86_64")]
mod sha_ni {
    use std::arch::x86_64::*;

    macro_rules! rounds4 {
        ($h0:ident, $h1:ident, $wk:expr, $i:expr) => {
            _mm_sha1rnds4_epu32($h0, _mm_sha1nexte_epu32($h1, $wk), $i)
        };
    }

    macro_rules! schedule {
        ($v0:expr, $v1:expr, $v2:expr, $v3:expr) => {
            _mm_sha1msg2_epu32(_mm_xor_si128(_mm_sha1msg1_epu32($v0, $v1), $v2), $v3)
        };
    }

    macro_rules! schedule_rounds4 {
        (
            $h0:ident, $h1:ident,
            $w0:expr, $w1:expr, $w2:expr, $w3:expr, $w4:expr,
            $i:expr
        ) => {
            $w4 = schedule!($w0, $w1, $w2, $w3);
            $h1 = rounds4!($h0, $h1, $w4, $i);
        };
    }

    #[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
    pub(super) unsafe fn compress(state: &mut [u32; 5], block: &[u8]) {
        // SAFETY: the caller guarantees the required instruction sets; the
        // loads read exactly the 64 bytes of `block`.
        unsafe {
        debug_assert_eq!(block.len(), 64);
        #[allow(non_snake_case)]
        let MASK: __m128i = _mm_set_epi64x(0x0001_0203_0405_0607, 0x0809_0A0B_0C0D_0E0F);

        let mut state_abcd = _mm_set_epi32(
            state[0] as i32,
            state[1] as i32,
            state[2] as i32,
            state[3] as i32,
        );
        let mut state_e = _mm_set_epi32(state[4] as i32, 0, 0, 0);

        #[allow(clippy::cast_ptr_alignment)]
        let block_ptr = block.as_ptr() as *const __m128i;

        let mut w0 = _mm_shuffle_epi8(_mm_loadu_si128(block_ptr), MASK);
        let mut w1 = _mm_shuffle_epi8(_mm_loadu_si128(block_ptr.offset(1)), MASK);
        let mut w2 = _mm_shuffle_epi8(_mm_loadu_si128(block_ptr.offset(2)), MASK);
        let mut w3 = _mm_shuffle_epi8(_mm_loadu_si128(block_ptr.offset(3)), MASK);
        #[allow(clippy::needless_late_init)]
        let mut w4;

        let mut h0 = state_abcd;
        let mut h1 = _mm_add_epi32(state_e, w0);

        // Rounds 0..20
        h1 = _mm_sha1rnds4_epu32(h0, h1, 0);
        h0 = rounds4!(h1, h0, w1, 0);
        h1 = rounds4!(h0, h1, w2, 0);
        h0 = rounds4!(h1, h0, w3, 0);
        schedule_rounds4!(h0, h1, w0, w1, w2, w3, w4, 0);

        // Rounds 20..40
        schedule_rounds4!(h1, h0, w1, w2, w3, w4, w0, 1);
        schedule_rounds4!(h0, h1, w2, w3, w4, w0, w1, 1);
        schedule_rounds4!(h1, h0, w3, w4, w0, w1, w2, 1);
        schedule_rounds4!(h0, h1, w4, w0, w1, w2, w3, 1);
        schedule_rounds4!(h1, h0, w0, w1, w2, w3, w4, 1);

        // Rounds 40..60
        schedule_rounds4!(h0, h1, w1, w2, w3, w4, w0, 2);
        schedule_rounds4!(h1, h0, w2, w3, w4, w0, w1, 2);
        schedule_rounds4!(h0, h1, w3, w4, w0, w1, w2, 2);
        schedule_rounds4!(h1, h0, w4, w0, w1, w2, w3, 2);
        schedule_rounds4!(h0, h1, w0, w1, w2, w3, w4, 2);

        // Rounds 60..80
        schedule_rounds4!(h1, h0, w1, w2, w3, w4, w0, 3);
        schedule_rounds4!(h0, h1, w2, w3, w4, w0, w1, 3);
        schedule_rounds4!(h1, h0, w3, w4, w0, w1, w2, 3);
        schedule_rounds4!(h0, h1, w4, w0, w1, w2, w3, 3);
        schedule_rounds4!(h1, h0, w0, w1, w2, w3, w4, 3);

        state_abcd = _mm_add_epi32(state_abcd, h0);
        state_e = _mm_sha1nexte_epu32(h1, state_e);

        state[0] = _mm_extract_epi32(state_abcd, 3) as u32;
        state[1] = _mm_extract_epi32(state_abcd, 2) as u32;
        state[2] = _mm_extract_epi32(state_abcd, 1) as u32;
        state[3] = _mm_extract_epi32(state_abcd, 0) as u32;
        state[4] = _mm_extract_epi32(state_e, 3) as u32;
        }
    }
}

pub fn sha1(data: &[u8]) -> Oid {
    let mut hash = Sha1::new();
    hash.update(data);
    hash.finish()
}

fn sha1_parts(parts: &[&[u8]]) -> Oid {
    let mut hash = Sha1::new();
    for part in parts {
        hash.update(part);
    }
    hash.finish()
}

pub fn hex_oid(id: &Oid) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(40);
    for byte in id {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

pub fn parse_hex_oid(text: &str) -> Option<Oid> {
    let bytes = text.as_bytes();
    if bytes.len() != 40 {
        return None;
    }
    let mut out = [0u8; 20];
    for i in 0..20 {
        let hi = hex_digit(bytes[i * 2])?;
        let lo = hex_digit(bytes[i * 2 + 1])?;
        out[i] = hi << 4 | lo;
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for chunk in data.chunks(5552) {
        for byte in chunk {
            a += u32::from(*byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// A valid zlib stream using DEFLATE stored blocks. For tiny objects this is
/// substantially cheaper than a deflate implementation while costing only a
/// handful of bytes; object-file overhead already dwarfs their payload size.
fn zlib_stored(input: &[u8]) -> Vec<u8> {
    let blocks = input.len().div_ceil(65535).max(1);
    let mut out = Vec::with_capacity(input.len() + blocks * 5 + 6);
    out.extend_from_slice(&[0x78, 0x01]);
    if input.is_empty() {
        out.push(1);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        let mut pos = 0usize;
        while pos < input.len() {
            let len = (input.len() - pos).min(65535) as u16;
            pos += len as usize;
            out.push(u8::from(pos == input.len()));
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(&input[pos - len as usize..pos]);
        }
    }
    out.extend_from_slice(&adler32(input).to_be_bytes());
    out
}

pub(crate) fn zlib_compress(input: &[u8]) -> Result<Vec<u8>, String> {
    if input.len() < 65536 {
        return Ok(zlib_stored(input));
    }
    let source_len = input.len() as c_ulong;
    let mut dest_len = unsafe { compressBound(source_len) };
    let mut out = vec![0u8; dest_len as usize];
    let rc = unsafe {
        compress2(
            out.as_mut_ptr(),
            &mut dest_len,
            input.as_ptr(),
            source_len,
            1,
        )
    };
    if rc != 0 {
        return Err(format!("zlib compression failed with status {rc}"));
    }
    out.truncate(dest_len as usize);
    Ok(out)
}

fn zlib_decompress(input: &[u8]) -> Option<Vec<u8>> {
    let mut capacity = input.len().saturating_mul(4).max(8192);
    for _ in 0..24 {
        let mut out = vec![0u8; capacity];
        let mut dest_len = capacity as c_ulong;
        let rc = unsafe {
            uncompress(
                out.as_mut_ptr(),
                &mut dest_len,
                input.as_ptr(),
                input.len() as c_ulong,
            )
        };
        if rc == 0 {
            out.truncate(dest_len as usize);
            return Some(out);
        }
        if rc != -5 {
            return None;
        }
        capacity = capacity.checked_mul(2)?;
    }
    None
}

fn object_path(git_dir: &Path, id: &Oid) -> PathBuf {
    let hex = hex_oid(id);
    git_dir.join("objects").join(&hex[..2]).join(&hex[2..])
}

pub fn write_object(git_dir: &Path, kind: &str, data: &[u8]) -> Result<Oid, String> {
    let header = format!("{} {}\0", kind, data.len());
    let mut plain = Vec::with_capacity(header.len() + data.len());
    plain.extend_from_slice(header.as_bytes());
    plain.extend_from_slice(data);
    let id = sha1(&plain);
    let final_path = object_path(git_dir, &id);
    if final_path.symlink_metadata().is_ok() {
        return Ok(id);
    }
    let compressed = zlib_compress(&plain)?;
    let dir = final_path.parent().expect("object fanout has a parent");
    static TEMP_SERIAL: AtomicU32 = AtomicU32::new(0);
    let temp_serial = TEMP_SERIAL.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!("tmp_obj_{}_{}", std::process::id(), temp_serial));
    for serial in 0..1000u32 {
        let temp = if serial == 0 {
            temp.clone()
        } else {
            dir.join(format!("tmp_obj_{}_{}", std::process::id(), serial))
        };
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o444);
        }
        let mut file = match options.open(&temp) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(dir)
                    .map_err(|err2| format!("create {}: {err2}", dir.display()))?;
                continue;
            }
            Err(err) => return Err(format!("create {}: {err}", temp.display())),
        };
        let result = file
            .write_all(&compressed)
            .map_err(|err| format!("write {}: {err}", temp.display()));
        drop(file);
        if let Err(err) = result {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
        return match fs::rename(&temp, &final_path) {
            Ok(()) => Ok(id),
            Err(err) => {
                let _ = fs::remove_file(&temp);
                Err(format!("install {}: {err}", final_path.display()))
            }
        };
    }
    Err("could not allocate a unique temporary object name".to_owned())
}

pub fn read_object(git_dir: &Path, id: &Oid) -> Result<Option<(String, Vec<u8>)>, String> {
    read_object_inner(git_dir, id, 0)
}

fn read_object_inner(
    git_dir: &Path,
    id: &Oid,
    depth: usize,
) -> Result<Option<(String, Vec<u8>)>, String> {
    let path = object_path(git_dir, id);
    let compressed = match fs::read(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return read_packed_object(git_dir, id, depth);
        }
        Err(err) => return Err(format!("read {}: {err}", path.display())),
    };
    let plain = zlib_decompress(&compressed).ok_or_else(|| {
        format!(
            "object {} is not a readable zlib loose object",
            path.display()
        )
    })?;
    let Some(nul) = plain.iter().position(|byte| *byte == 0) else {
        return Err(format!(
            "object {} has no header terminator",
            path.display()
        ));
    };
    let header = std::str::from_utf8(&plain[..nul])
        .map_err(|_| format!("object {} has non-UTF-8 header", path.display()))?;
    let Some((kind, size)) = header.split_once(' ') else {
        return Err(format!("object {} has a malformed header", path.display()));
    };
    let size = size
        .parse::<usize>()
        .map_err(|_| format!("object {} has a malformed size", path.display()))?;
    let data = plain[nul + 1..].to_vec();
    if data.len() != size {
        return Err(format!("object {} size mismatch", path.display()));
    }
    Ok(Some((kind.to_owned(), data)))
}

fn be32_at(data: &[u8], pos: usize) -> Result<u32, String> {
    let bytes = data
        .get(pos..pos + 4)
        .ok_or_else(|| "truncated pack index".to_owned())?;
    Ok(u32::from_be_bytes(bytes.try_into().expect("four bytes")))
}

/// Find `id`'s offset in a version-2 pack index, or `None` if absent.
/// Malformed indexes are reported as errors so callers can fall back.
fn pack_find_offset(idx: &[u8], id: &Oid) -> Result<Option<u64>, String> {
    if idx.len() < 8 + 256 * 4 + 40 {
        return Err("pack index is truncated".to_owned());
    }
    if &idx[0..4] != b"\xfftOc" {
        return Err("pack index has a bad signature".to_owned());
    }
    if be32_at(idx, 4)? != 2 {
        return Err("unsupported pack index version".to_owned());
    }
    let fanout = 8usize;
    let count = be32_at(idx, fanout + 255 * 4)? as usize;
    let oid_table = fanout + 256 * 4;
    let crc_table = oid_table + count * 20;
    let off_table = crc_table + count * 4;
    let large_table = off_table + count * 4;
    if large_table > idx.len() {
        return Err("pack index tables are truncated".to_owned());
    }
    let bucket = id[0] as usize;
    let lo = if bucket == 0 {
        0
    } else {
        be32_at(idx, fanout + (bucket - 1) * 4)? as usize
    };
    let hi = be32_at(idx, fanout + bucket * 4)? as usize;
    if hi > count || lo > hi {
        return Err("pack index fan-out is malformed".to_owned());
    }
    let (mut lo, mut hi) = (lo, hi);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let candidate = &idx[oid_table + mid * 20..oid_table + mid * 20 + 20];
        match candidate.cmp(id) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Equal => {
                let raw = be32_at(idx, off_table + mid * 4)?;
                if raw & 0x8000_0000 == 0 {
                    return Ok(Some(raw as u64));
                }
                let large = (raw & 0x7fff_ffff) as usize;
                let pos = large_table + large * 8;
                let bytes = idx
                    .get(pos..pos + 8)
                    .ok_or_else(|| "truncated large pack offset".to_owned())?;
                return Ok(Some(u64::from_be_bytes(
                    bytes.try_into().expect("eight bytes"),
                )));
            }
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    Ok(None)
}

fn read_packed_object(
    git_dir: &Path,
    id: &Oid,
    depth: usize,
) -> Result<Option<(String, Vec<u8>)>, String> {
    let pack_dir = git_dir.join("objects").join("pack");
    let entries = match fs::read_dir(&pack_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("read {}: {err}", pack_dir.display())),
    };
    for entry in entries.flatten() {
        let idx_path = entry.path();
        if idx_path.extension() != Some(std::ffi::OsStr::new("idx")) {
            continue;
        }
        let Ok(idx_data) = fs::read(&idx_path) else {
            continue;
        };
        // A malformed index is skipped: another pack may still hold the
        // object, and if none does the caller falls back.
        let Ok(Some(offset)) = pack_find_offset(&idx_data, id) else {
            continue;
        };
        let pack_path = idx_path.with_extension("pack");
        return read_pack_entry(&pack_path, offset, git_dir, depth).map(Some);
    }
    Ok(None)
}

enum PackBase {
    None,
    Ofs(u64),
    Ref(Oid),
}

struct PackHeader {
    kind: u8,
    size: usize,
    data_start: usize,
    base: PackBase,
}

/// Parse a pack entry header at the start of `window`. `None` means the
/// window is too short and the caller should grow it.
fn parse_pack_header(window: &[u8], entry_offset: u64) -> Result<Option<PackHeader>, String> {
    let mut pos = 0usize;
    let byte = |pos: usize| -> Option<u8> { window.get(pos).copied() };
    let Some(mut b) = byte(pos) else {
        return Ok(None);
    };
    let kind = (b >> 4) & 7;
    let mut size: u64 = (b & 15) as u64;
    let mut shift = 4u32;
    while b & 0x80 != 0 {
        pos += 1;
        let Some(next) = byte(pos) else {
            return Ok(None);
        };
        b = next;
        if shift >= 64 {
            return Err("pack entry size overflows".to_owned());
        }
        size |= ((b & 0x7f) as u64) << shift;
        shift += 7;
    }
    pos += 1;
    let base = match kind {
        6 => {
            let Some(mut b) = byte(pos) else {
                return Ok(None);
            };
            let mut off: u64 = (b & 0x7f) as u64;
            while b & 0x80 != 0 {
                pos += 1;
                let Some(next) = byte(pos) else {
                    return Ok(None);
                };
                b = next;
                off = ((off + 1) << 7) | ((b & 0x7f) as u64);
            }
            pos += 1;
            let base_offset = entry_offset
                .checked_sub(off)
                .ok_or_else(|| "pack ofs-delta offset underflows".to_owned())?;
            PackBase::Ofs(base_offset)
        }
        7 => {
            let Some(bytes) = window.get(pos..pos + 20) else {
                return Ok(None);
            };
            let mut base_id = [0u8; 20];
            base_id.copy_from_slice(bytes);
            pos += 20;
            PackBase::Ref(base_id)
        }
        _ => PackBase::None,
    };
    let size = usize::try_from(size).map_err(|_| "pack entry size overflows".to_owned())?;
    Ok(Some(PackHeader {
        kind,
        size,
        data_start: pos,
        base,
    }))
}

fn read_up_to(file: &mut fs::File, buf: &mut [u8]) -> Result<usize, String> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = file
            .read(&mut buf[filled..])
            .map_err(|err| format!("read pack entry: {err}"))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

fn read_pack_entry(
    pack_path: &Path,
    offset: u64,
    git_dir: &Path,
    depth: usize,
) -> Result<(String, Vec<u8>), String> {
    if depth > 100 {
        return Err("pack delta chain is too deep".to_owned());
    }
    let mut file =
        fs::File::open(pack_path).map_err(|err| format!("open {}: {err}", pack_path.display()))?;
    let pack_len = file
        .metadata()
        .map_err(|err| format!("stat {}: {err}", pack_path.display()))?
        .len();
    if offset >= pack_len {
        return Err("pack entry offset is out of range".to_owned());
    }
    let remaining = (pack_len - offset) as usize;
    let mut window_len = 262144usize.min(remaining);
    let (header, inflated): (PackHeader, Vec<u8>) = loop {
        let mut window = vec![0u8; window_len];
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| format!("seek {}: {err}", pack_path.display()))?;
        let got = read_up_to(&mut file, &mut window)?;
        window.truncate(got);
        let at_eof = offset as usize + got >= pack_len as usize;
        let Some(header) = parse_pack_header(&window, offset)? else {
            if at_eof {
                return Err("truncated pack entry header".to_owned());
            }
            window_len = window_len.saturating_mul(4).min(remaining);
            continue;
        };
        let mut dest = vec![0u8; header.size];
        let mut dest_len = header.size as c_ulong;
        let src = &window[header.data_start..];
        let rc = unsafe {
            uncompress(
                dest.as_mut_ptr(),
                &mut dest_len,
                src.as_ptr(),
                src.len() as c_ulong,
            )
        };
        if rc == 0 {
            dest.truncate(dest_len as usize);
            break (header, dest);
        }
        if at_eof {
            return Err("truncated or corrupt pack entry".to_owned());
        }
        window_len = window_len.saturating_mul(4).min(remaining);
    };
    match header.kind {
        1..=4 => {
            let kind = match header.kind {
                1 => "commit",
                2 => "tree",
                3 => "blob",
                _ => "tag",
            };
            Ok((kind.to_owned(), inflated))
        }
        6 => {
            let PackBase::Ofs(base_offset) = header.base else {
                return Err("pack ofs-delta without a base offset".to_owned());
            };
            let (kind, base) = read_pack_entry(pack_path, base_offset, git_dir, depth + 1)?;
            Ok((kind, apply_delta(&base, &inflated)?))
        }
        7 => {
            let PackBase::Ref(base_id) = header.base else {
                return Err("pack ref-delta without a base id".to_owned());
            };
            let (kind, base) = read_object_inner(git_dir, &base_id, depth + 1)?
                .ok_or_else(|| "pack delta base object is missing".to_owned())?;
            Ok((kind, apply_delta(&base, &inflated)?))
        }
        other => Err(format!("unsupported pack object kind {other}")),
    }
}

fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, String> {
    let mut pos = 0usize;
    let read_varint = |delta: &[u8], pos: &mut usize| -> Result<u64, String> {
        let mut value: u64 = 0;
        let mut shift = 0u32;
        loop {
            let byte = *delta
                .get(*pos)
                .ok_or_else(|| "truncated pack delta".to_owned())?;
            *pos += 1;
            if shift >= 64 {
                return Err("pack delta size overflows".to_owned());
            }
            value |= ((byte & 0x7f) as u64) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
    };
    let source_size = read_varint(delta, &mut pos)?;
    if source_size != base.len() as u64 {
        return Err("pack delta source size mismatch".to_owned());
    }
    let target_size = read_varint(delta, &mut pos)? as usize;
    let mut out: Vec<u8> = Vec::with_capacity(target_size);
    while pos < delta.len() {
        let op = delta[pos];
        pos += 1;
        if op & 0x80 != 0 {
            let mut copy_offset: usize = 0;
            let mut copy_size: usize = 0;
            for i in 0..4 {
                if op & (1 << i) != 0 {
                    let byte = *delta
                        .get(pos)
                        .ok_or_else(|| "truncated pack delta copy".to_owned())?;
                    pos += 1;
                    copy_offset |= (byte as usize) << (8 * i);
                }
            }
            for i in 0..3 {
                if op & (0x10 << i) != 0 {
                    let byte = *delta
                        .get(pos)
                        .ok_or_else(|| "truncated pack delta copy".to_owned())?;
                    pos += 1;
                    copy_size |= (byte as usize) << (8 * i);
                }
            }
            if copy_size == 0 {
                copy_size = 0x10000;
            }
            let end = copy_offset
                .checked_add(copy_size)
                .ok_or_else(|| "pack delta copy overflows".to_owned())?;
            let slice = base
                .get(copy_offset..end)
                .ok_or_else(|| "pack delta copy is out of range".to_owned())?;
            out.extend_from_slice(slice);
        } else if op != 0 {
            let len = op as usize;
            let slice = delta
                .get(pos..pos + len)
                .ok_or_else(|| "truncated pack delta insert".to_owned())?;
            out.extend_from_slice(slice);
            pos += len;
        } else {
            return Err("pack delta uses reserved opcode 0".to_owned());
        }
    }
    if out.len() != target_size {
        return Err("pack delta target size mismatch".to_owned());
    }
    Ok(out)
}

#[derive(Clone)]
pub struct PreparedBlob {
    pub id: Oid,
    pub kind: u8,
    pub size: usize,
    pub compressed: Vec<u8>,
    pub crc: u32,
}

#[link(name = "z")]
unsafe extern "C" {
    fn crc32(crc: c_ulong, buf: *const u8, len: u32) -> c_ulong;
}

fn zcrc32_update(crc: u32, data: &[u8]) -> u32 {
    unsafe { crc32(crc as c_ulong, data.as_ptr(), data.len() as u32) as u32 }
}

fn pack_object_header_bytes(kind: u8, mut size: usize) -> ([u8; 16], usize) {
    let mut out = [0u8; 16];
    let mut len = 0usize;
    let mut first = ((size & 15) as u8) | (kind << 4);
    size >>= 4;
    if size != 0 {
        first |= 0x80;
    }
    out[len] = first;
    len += 1;
    while size != 0 {
        let mut byte = (size & 0x7f) as u8;
        size >>= 7;
        if size != 0 {
            byte |= 0x80;
        }
        out[len] = byte;
        len += 1;
    }
    (out, len)
}

pub fn prepare_object(kind: &str, pack_kind: u8, data: &[u8]) -> Result<PreparedBlob, String> {
    // Object headers are tiny and fixed-shape. Build them on the stack rather
    // than allocating a formatting string for every blob in a large add.
    let mut header = [0u8; 40];
    header[..kind.len()].copy_from_slice(kind.as_bytes());
    let mut header_len = kind.len();
    header[header_len] = b' ';
    header_len += 1;
    let mut digits = [0u8; 20];
    let mut digit_count = 0usize;
    let mut size = data.len();
    loop {
        digits[digit_count] = b'0' + (size % 10) as u8;
        digit_count += 1;
        size /= 10;
        if size == 0 {
            break;
        }
    }
    while digit_count != 0 {
        digit_count -= 1;
        header[header_len] = digits[digit_count];
        header_len += 1;
    }
    header[header_len] = 0;
    header_len += 1;
    let id = sha1_parts(&[&header[..header_len], data]);
    let compressed = zlib_compress(data)?;
    let (pack_header, pack_header_len) = pack_object_header_bytes(pack_kind, data.len());
    let crc = zcrc32_update(
        zcrc32_update(0, &pack_header[..pack_header_len]),
        &compressed,
    );
    Ok(PreparedBlob {
        id,
        kind: pack_kind,
        size: data.len(),
        compressed,
        crc,
    })
}

pub fn prepare_blob(data: &[u8]) -> Result<PreparedBlob, String> {
    prepare_object("blob", 3, data)
}

fn pack_object_header(kind: u8, mut size: usize, out: &mut Vec<u8>) {
    let mut first = ((size & 15) as u8) | (kind << 4);
    size >>= 4;
    if size != 0 {
        first |= 0x80;
    }
    out.push(first);
    while size != 0 {
        let mut byte = (size & 0x7f) as u8;
        size >>= 7;
        if size != 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

pub struct PackTmp {
    pub tmp_pack: Option<PathBuf>,
    pub tmp_idx: Option<PathBuf>,
    pub final_pack: PathBuf,
    pub final_idx: PathBuf,
}

/// Build a version-2 pack and pack index for already-compressed objects
/// and write them to temporary files in `objects/pack`. Renaming them to
/// their final content-addressed names is the caller's publish step (see
/// `install_pack_tmp`), which lets a background thread prepare a pack
/// while the caller keeps working. `tag` distinguishes concurrent tmp
/// files from the same process.
pub fn write_object_pack_tmp(
    git_dir: &Path,
    blobs: &[PreparedBlob],
    tag: &str,
) -> Result<PackTmp, String> {
    // Sort object indices instead of cloning every prepared blob; each
    // clone would allocate a fresh compressed buffer.
    let mut order: Vec<usize> = (0..blobs.len()).collect();
    order.sort_unstable_by_key(|&i| blobs[i].id);
    order.dedup_by(|a, b| blobs[*a].id == blobs[*b].id);

    let capacity: usize = order
        .iter()
        .map(|&i| blobs[i].compressed.len() + 16)
        .sum::<usize>()
        + 32;
    let mut pack = Vec::with_capacity(capacity);
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(order.len() as u32).to_be_bytes());
    let mut meta = Vec::with_capacity(order.len());
    for &i in &order {
        let blob = &blobs[i];
        let offset = pack.len() as u64;
        pack_object_header(blob.kind, blob.size, &mut pack);
        pack.extend_from_slice(&blob.compressed);
        meta.push((blob.id, blob.crc, offset));
    }
    let pack_id = sha1(&pack);
    pack.extend_from_slice(&pack_id);

    let mut index = Vec::with_capacity(8 + 256 * 4 + blobs.len() * 28 + 40);
    index.extend_from_slice(&[0xff, b't', b'O', b'c']);
    index.extend_from_slice(&2u32.to_be_bytes());
    let mut fanout = [0u32; 256];
    for (id, _, _) in &meta {
        fanout[id[0] as usize] += 1;
    }
    let mut total = 0u32;
    for count in fanout {
        total += count;
        index.extend_from_slice(&total.to_be_bytes());
    }
    for (id, _, _) in &meta {
        index.extend_from_slice(id);
    }
    for (_, crc, _) in &meta {
        index.extend_from_slice(&crc.to_be_bytes());
    }
    let mut large_offsets = Vec::new();
    for (large_index, (_, _, offset)) in meta.iter().enumerate() {
        let offset = *offset;
        if offset < 0x8000_0000 {
            index.extend_from_slice(&(offset as u32).to_be_bytes());
        } else {
            index.extend_from_slice(&(0x8000_0000u32 | large_index as u32).to_be_bytes());
            large_offsets.push(offset);
        }
    }
    for offset in large_offsets {
        index.extend_from_slice(&offset.to_be_bytes());
    }
    index.extend_from_slice(&pack_id);
    let index_id = sha1(&index);
    index.extend_from_slice(&index_id);

    let pack_dir = git_dir.join("objects/pack");
    fs::create_dir_all(&pack_dir).map_err(|err| format!("create {}: {err}", pack_dir.display()))?;
    let base = format!("pack-{}", hex_oid(&pack_id));
    let final_pack = pack_dir.join(format!("{base}.pack"));
    let final_idx = pack_dir.join(format!("{base}.idx"));
    if final_pack.symlink_metadata().is_ok() && final_idx.symlink_metadata().is_ok() {
        return Ok(PackTmp {
            tmp_pack: None,
            tmp_idx: None,
            final_pack,
            final_idx,
        });
    }
    let serial = std::process::id();
    let pack_tmp = pack_dir.join(format!("tmp_pack_{serial}{tag}.pack"));
    let index_tmp = pack_dir.join(format!("tmp_pack_{serial}{tag}.idx"));
    let write_result = (|| -> Result<(), String> {
        fs::write(&pack_tmp, &pack)
            .map_err(|err| format!("write {}: {err}", pack_tmp.display()))?;
        fs::write(&index_tmp, &index)
            .map_err(|err| format!("write {}: {err}", index_tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&pack_tmp);
        let _ = fs::remove_file(&index_tmp);
        return Err(err);
    }
    Ok(PackTmp {
        tmp_pack: Some(pack_tmp),
        tmp_idx: Some(index_tmp),
        final_pack,
        final_idx,
    })
}

/// Publish a pack prepared by `write_object_pack_tmp` by renaming its
/// temporary files to their final names.
pub fn install_pack_tmp(tmp: &PackTmp) -> Result<(), String> {
    let rename_result = (|| -> Result<(), String> {
        if let Some(pack_tmp) = &tmp.tmp_pack {
            fs::rename(pack_tmp, &tmp.final_pack)
                .map_err(|err| format!("install {}: {err}", tmp.final_pack.display()))?;
        }
        if let Some(index_tmp) = &tmp.tmp_idx {
            fs::rename(index_tmp, &tmp.final_idx)
                .map_err(|err| format!("install {}: {err}", tmp.final_idx.display()))?;
        }
        Ok(())
    })();
    if rename_result.is_err() {
        if let Some(pack_tmp) = &tmp.tmp_pack {
            let _ = fs::remove_file(pack_tmp);
        }
        if let Some(index_tmp) = &tmp.tmp_idx {
            let _ = fs::remove_file(index_tmp);
        }
    }
    rename_result
}

/// Write a version-2 pack and pack index containing already-compressed blob
/// objects. Batching many small blobs into one pack avoids thousands of loose
/// object create/rename operations while remaining a completely ordinary Git
/// object store.
pub fn write_object_pack(git_dir: &Path, blobs: &[PreparedBlob]) -> Result<(), String> {
    if blobs.is_empty() {
        return Ok(());
    }
    let tmp = write_object_pack_tmp(git_dir, blobs, "")?;
    install_pack_tmp(&tmp)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub ctime_s: u32,
    pub ctime_n: u32,
    pub mtime_s: u32,
    pub mtime_n: u32,
    pub dev: u32,
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
    pub id: Oid,
    pub path: Vec<u8>,
}

impl IndexEntry {
    #[allow(clippy::needless_return)]
    pub fn from_metadata(rel: &[u8], id: Oid, md: &fs::Metadata) -> Self {
        Self::from_metadata_owned(rel.to_vec(), id, md)
    }

    pub fn from_metadata_owned(rel: Vec<u8>, id: Oid, md: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let mode = if md.file_type().is_symlink() {
                0o120000
            } else if md.permissions().mode() & 0o111 != 0 {
                0o100755
            } else {
                0o100644
            };
            Self {
                ctime_s: clamp_u32(md.ctime()),
                ctime_n: clamp_u32(md.ctime_nsec()),
                mtime_s: clamp_u32(md.mtime()),
                mtime_n: clamp_u32(md.mtime_nsec()),
                dev: clamp_u32(md.dev()),
                ino: clamp_u32(md.ino()),
                mode,
                uid: md.uid(),
                gid: md.gid(),
                size: clamp_u32(md.size()),
                id,
                path: rel,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                ctime_s: 0,
                ctime_n: 0,
                mtime_s: 0,
                mtime_n: 0,
                dev: 0,
                ino: 0,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                size: md.len().min(u32::MAX as u64) as u32,
                id,
                path: rel.to_vec(),
            }
        }
    }

    pub fn same_stat(&self, other: &Self) -> bool {
        self.ctime_s == other.ctime_s
            && self.ctime_n == other.ctime_n
            && self.mtime_s == other.mtime_s
            && self.mtime_n == other.mtime_n
            && self.dev == other.dev
            && self.ino == other.ino
            && self.mode == other.mode
            && self.uid == other.uid
            && self.gid == other.gid
            && self.size == other.size
    }
}

fn clamp_u32<T: TryInto<i128>>(value: T) -> u32 {
    let value = value.try_into().unwrap_or(0);
    value.clamp(0, u32::MAX as i128) as u32
}

pub fn read_index(path: &Path) -> Result<Option<Vec<IndexEntry>>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("read {}: {err}", path.display())),
    };
    if bytes.len() < 12 + 20 {
        return Err("index is truncated".to_owned());
    }
    // Like normal Git (outside fsck), readers do not pay for a full index
    // checksum verification on every operation. Structural parsing below is
    // still strict, and writers continue to emit the required checksum.
    if &bytes[..4] != b"DIRC" {
        return Err("index signature is invalid".to_owned());
    }
    let version = be32(&bytes, 4)?;
    if version != 2 {
        return Err(format!("index version {version} is outside the hot path"));
    }
    let count = be32(&bytes, 8)? as usize;
    let mut pos = 12usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 62 > bytes.len() - 20 {
            return Err("index is truncated".to_owned());
        }
        let stat32 = |offset: usize| -> Result<u32, String> { be32(&bytes, pos + offset) };
        let flags = u16::from_be_bytes([bytes[pos + 60], bytes[pos + 61]]);
        if flags & 0x4000 != 0 {
            return Err("extended index entries are outside the hot path".to_owned());
        }
        let name_len = (flags & 0x0fff) as usize;
        let name_start = pos + 62;
        let len = if name_len == 0x0fff {
            let Some(nul) = bytes[name_start..bytes.len() - 20]
                .iter()
                .position(|byte| *byte == 0)
            else {
                return Err("long index path is not terminated".to_owned());
            };
            nul
        } else {
            name_len
        };
        if name_start + len > bytes.len() - 20 {
            return Err("index path is truncated".to_owned());
        }
        let path = bytes[name_start..name_start + len].to_vec();
        let entry_len = (62 + len + 8) / 8 * 8;
        let id: Oid = bytes[pos + 40..pos + 60]
            .try_into()
            .expect("20 byte object id");
        entries.push(IndexEntry {
            ctime_s: stat32(0)?,
            ctime_n: stat32(4)?,
            mtime_s: stat32(8)?,
            mtime_n: stat32(12)?,
            dev: stat32(16)?,
            ino: stat32(20)?,
            mode: stat32(24)?,
            uid: stat32(28)?,
            gid: stat32(32)?,
            size: stat32(36)?,
            id,
            path,
        });
        pos += entry_len;
    }

    // Extensions may be present. A split index cannot be interpreted from the
    // entries alone and a sparse index has tree-shaped entries, so both are
    // outside the conservative hot path.
    let end = bytes.len() - 20;
    while pos + 8 <= end {
        let signature = &bytes[pos..pos + 4];
        let len = be32(&bytes, pos + 4)? as usize;
        if signature == b"link" || signature == b"sdir" {
            return Err("split or sparse indexes are outside the hot path".to_owned());
        }
        pos = pos
            .checked_add(8)
            .and_then(|p| p.checked_add(len))
            .ok_or_else(|| "index extension length overflows".to_owned())?;
        if pos > end {
            return Err("index extension is truncated".to_owned());
        }
    }
    if entries.windows(2).any(|pair| pair[0].path >= pair[1].path) {
        return Err("index entries are not sorted".to_owned());
    }
    Ok(Some(entries))
}

pub fn write_index(path: &Path, entries: &[IndexEntry]) -> Result<(), String> {
    write_index_with_extension(path, entries, &[])
}

pub fn write_index_with_extension(
    path: &Path,
    entries: &[IndexEntry],
    extension: &[u8],
) -> Result<(), String> {
    let mut out = Vec::with_capacity(12 + entries.len() * 80 + 20);
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        let start = out.len();
        for value in [
            entry.ctime_s,
            entry.ctime_n,
            entry.mtime_s,
            entry.mtime_n,
            entry.dev,
            entry.ino,
            entry.mode,
            entry.uid,
            entry.gid,
            entry.size,
        ] {
            out.extend_from_slice(&value.to_be_bytes());
        }
        out.extend_from_slice(&entry.id);
        let len = entry.path.len().min(0x0fff) as u16;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&entry.path);
        let written = out.len() - start;
        let target = (written + 8) / 8 * 8;
        out.resize(start + target, 0);
    }
    out.extend_from_slice(extension);
    let digest = sha1(&out);
    out.extend_from_slice(&digest);

    let lock = path.with_extension("lock");
    if lock.symlink_metadata().is_ok() {
        return Err(format!("index lock exists: {}", lock.display()));
    }
    let write_result = (|| -> Result<(), String> {
        let mut file =
            fs::File::create(&lock).map_err(|err| format!("create {}: {err}", lock.display()))?;
        file.write_all(&out)
            .map_err(|err| format!("write {}: {err}", lock.display()))?;
        drop(file);
        fs::rename(&lock, path).map_err(|err| format!("install {}: {err}", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&lock);
    }
    write_result
}

fn be32(bytes: &[u8], pos: usize) -> Result<u32, String> {
    let slice = bytes
        .get(pos..pos + 4)
        .ok_or_else(|| "truncated big-endian integer".to_owned())?;
    Ok(u32::from_be_bytes(slice.try_into().expect("four bytes")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(
            hex_oid(&sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex_oid(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }
}
