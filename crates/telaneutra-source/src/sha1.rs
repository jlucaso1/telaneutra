//! SHA-1 (FIPS 180-1), implemented here so piece verification needs
//! no dependency. Only used to check torrent piece hashes before a
//! piece is exposed to readers; not a general crypto surface.
//!
//! Verification runs on every ingested piece (up to 8 MiB), so the
//! block compression uses the x86 SHA extensions when the CPU has
//! them and falls back to the scalar implementation otherwise. Both
//! paths are pinned to the same known vectors and cross-checked
//! against each other at padding boundaries in tests.

/// SHA-1 digest of `data`.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    // Padding tail only: a piece can be 8 MiB and must not be copied
    // just to hash it.
    let mut tail = [0u8; 128];
    let rem = data.len() % 64;
    tail[..rem].copy_from_slice(&data[data.len() - rem..]);
    tail[rem] = 0x80;
    let tail_len = if rem < 56 { 64 } else { 128 };
    tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_be_bytes());

    let full = data[..data.len() - rem].as_chunks::<64>().0;
    let tail_blocks = tail[..tail_len].as_chunks::<64>().0;
    compress(&mut h, full);
    compress(&mut h, tail_blocks);

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn compress(h: &mut [u32; 5], blocks: &[[u8; 64]]) {
    #[cfg(target_arch = "x86_64")]
    {
        // `sha` implies the rounds/message intrinsics; SSSE3 provides
        // the byte shuffle and SSE4.1 the lane extract. Detect all
        // three so the enabled target features are exactly the ones
        // the fast path uses.
        if is_x86_feature_detected!("sha")
            && is_x86_feature_detected!("ssse3")
            && is_x86_feature_detected!("sse4.1")
        {
            // SAFETY: the three features the function requires were
            // just detected on this CPU.
            unsafe { compress_sha_ni(h, blocks) };
            return;
        }
    }
    compress_scalar(h, blocks);
}

fn compress_scalar(h: &mut [u32; 5], blocks: &[[u8; 64]]) {
    for block in blocks {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
}

/// SHA-NI block compression (Intel SHA extensions).
///
/// Register layout: `abcd` holds A in the most significant dword
/// (D in the least), `e` holds E in the most significant dword, and
/// each message vector holds its first word in the most significant
/// dword — the layout `sha1rnds4`/`sha1nexte` operate on. The full
/// 16-byte reversal mask converts a block's big-endian words into
/// that layout in one shuffle.
///
/// # Safety
/// The CPU must support `sha`, `ssse3` and `sse4.1`; the caller
/// detects them before calling.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,ssse3,sse4.1")]
unsafe fn compress_sha_ni(h: &mut [u32; 5], blocks: &[[u8; 64]]) {
    use std::arch::x86_64::*;

    // SAFETY: every intrinsic below is covered by the target
    // features the caller detected; block loads are unaligned loads
    // of exactly one 64-byte block each, in bounds by construction.
    unsafe {
        let mask = _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        let mut abcd = _mm_shuffle_epi32::<0x1b>(_mm_loadu_si128(h.as_ptr().cast()));
        let mut e = _mm_set_epi32(h[4] as i32, 0, 0, 0);

        for block in blocks {
            let abcd_save = abcd;
            let e_save = e;
            let ptr = block.as_ptr();
            let mut msg0 = _mm_shuffle_epi8(_mm_loadu_si128(ptr.cast()), mask);
            let mut msg1 = _mm_shuffle_epi8(_mm_loadu_si128(ptr.add(16).cast()), mask);
            let mut msg2 = _mm_shuffle_epi8(_mm_loadu_si128(ptr.add(32).cast()), mask);
            let mut msg3 = _mm_shuffle_epi8(_mm_loadu_si128(ptr.add(48).cast()), mask);

            // One group of four rounds. `save` keeps the ABCD from
            // before the previous group: the E entering a group is
            // ROTL30(A from four rounds ago), which is exactly what
            // `sha1nexte` adds to the group's first message word.
            macro_rules! group {
                ($f:expr, $msg:ident, $save:ident, $abcd:ident) => {{
                    let ew = _mm_sha1nexte_epu32($save, $msg);
                    $save = $abcd;
                    $abcd = _mm_sha1rnds4_epu32::<$f>($abcd, ew);
                }};
            }
            // Message schedule: expand the oldest vector into the
            // next four words from the three vectors after it.
            macro_rules! sched {
                ($m0:ident, $m1:ident, $m2:ident, $m3:ident) => {{
                    $m0 = _mm_sha1msg1_epu32($m0, $m1);
                    $m0 = _mm_xor_si128($m0, $m2);
                    $m0 = _mm_sha1msg2_epu32($m0, $m3);
                }};
            }

            // Rounds 0-3: E is the running state, not ROTL30(A).
            let ew = _mm_add_epi32(e, msg0);
            let mut save = abcd;
            abcd = _mm_sha1rnds4_epu32::<0>(abcd, ew);
            // Rounds 4-19 (Ch), expanding the schedule as each
            // vector is consumed.
            group!(0, msg1, save, abcd);
            group!(0, msg2, save, abcd);
            group!(0, msg3, save, abcd);
            sched!(msg0, msg1, msg2, msg3);
            group!(0, msg0, save, abcd);
            // Rounds 20-39 (parity).
            sched!(msg1, msg2, msg3, msg0);
            group!(1, msg1, save, abcd);
            sched!(msg2, msg3, msg0, msg1);
            group!(1, msg2, save, abcd);
            sched!(msg3, msg0, msg1, msg2);
            group!(1, msg3, save, abcd);
            sched!(msg0, msg1, msg2, msg3);
            group!(1, msg0, save, abcd);
            sched!(msg1, msg2, msg3, msg0);
            group!(1, msg1, save, abcd);
            // Rounds 40-59 (Maj).
            sched!(msg2, msg3, msg0, msg1);
            group!(2, msg2, save, abcd);
            sched!(msg3, msg0, msg1, msg2);
            group!(2, msg3, save, abcd);
            sched!(msg0, msg1, msg2, msg3);
            group!(2, msg0, save, abcd);
            sched!(msg1, msg2, msg3, msg0);
            group!(2, msg1, save, abcd);
            sched!(msg2, msg3, msg0, msg1);
            group!(2, msg2, save, abcd);
            // Rounds 60-79 (parity).
            sched!(msg3, msg0, msg1, msg2);
            group!(3, msg3, save, abcd);
            sched!(msg0, msg1, msg2, msg3);
            group!(3, msg0, save, abcd);
            sched!(msg1, msg2, msg3, msg0);
            group!(3, msg1, save, abcd);
            sched!(msg2, msg3, msg0, msg1);
            group!(3, msg2, save, abcd);
            sched!(msg3, msg0, msg1, msg2);
            group!(3, msg3, save, abcd);

            // E after round 79 is ROTL30(A from before the last
            // group); `save` still holds that ABCD.
            e = _mm_add_epi32(_mm_sha1nexte_epu32(save, _mm_setzero_si128()), e_save);
            abcd = _mm_add_epi32(abcd, abcd_save);
        }

        _mm_storeu_si128(h.as_mut_ptr().cast(), _mm_shuffle_epi32::<0x1b>(abcd));
        h[4] = _mm_extract_epi32::<3>(e) as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn known_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(&vec![0u8; 1_000_000])),
            "bef3595266a65a2ff36b700a75e8ed95c68210b6"
        );
    }

    /// Deterministic non-trivial bytes (xorshift), so boundary
    /// lengths exercise real message words, not zeros.
    fn sample(len: usize) -> Vec<u8> {
        let mut state = 0x9e3779b97f4a7c15u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    fn digest_with(data: &[u8], compress_fn: fn(&mut [u32; 5], &[[u8; 64]])) -> [u8; 20] {
        // Same padding as `sha1`, with the compression forced to one
        // implementation so the two paths can be cross-checked.
        let mut h: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let mut tail = [0u8; 128];
        let rem = data.len() % 64;
        tail[..rem].copy_from_slice(&data[data.len() - rem..]);
        tail[rem] = 0x80;
        let tail_len = if rem < 56 { 64 } else { 128 };
        tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_be_bytes());
        compress_fn(&mut h, data[..data.len() - rem].as_chunks::<64>().0);
        compress_fn(&mut h, tail[..tail_len].as_chunks::<64>().0);
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    #[test]
    fn scalar_and_dispatched_agree_at_boundaries() {
        // Padding edges (55/56/57), block edges and multi-block
        // lengths: the dispatched path (SHA-NI where available)
        // must be bit-identical to scalar everywhere.
        for len in [
            0, 1, 55, 56, 57, 63, 64, 65, 119, 120, 127, 128, 129, 1_000, 65_536,
        ] {
            let data = sample(len);
            assert_eq!(
                digest_with(&data, compress_scalar),
                sha1(&data),
                "len {len}"
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn sha_ni_agrees_with_scalar_when_present() {
        if !(is_x86_feature_detected!("sha")
            && is_x86_feature_detected!("ssse3")
            && is_x86_feature_detected!("sse4.1"))
        {
            return;
        }
        fn ni(h: &mut [u32; 5], blocks: &[[u8; 64]]) {
            // SAFETY: features detected by the caller of this test.
            unsafe { compress_sha_ni(h, blocks) }
        }
        for len in [0, 55, 56, 64, 120, 128, 1_000, 65_536, 1_000_003] {
            let data = sample(len);
            assert_eq!(
                digest_with(&data, compress_scalar),
                digest_with(&data, ni),
                "len {len}"
            );
        }
    }
}
