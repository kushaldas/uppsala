//! Accelerated byte scanning for parser hot loops.
//!
//! On x86_64 (where SSE2 is guaranteed), text content and attribute values are
//! scanned 16 bytes at a time instead of 1. Other architectures use a one-pass
//! scalar scanner because XML-character validation must happen while searching
//! for delimiters.

/// Scan `data` for content delimiter bytes (`<`, `&`, `\r`, `]`).
///
/// Returns `(bytes_advanced, needs_validation)` where `needs_validation` is true
/// if any non-ASCII byte (>= 0x80) or illegal control character (< 0x20 except
/// TAB, LF) was encountered in the scanned range.
///
/// **Delimiter-set contract.** The stop set is exactly `{ '<', '&', '\r', ']' }`
/// — all ASCII, so the returned offset is always on a UTF-8 char boundary. The
/// sole production consumer is the pull parser (`pull::parse_text_event`), which
/// dispatches on the byte this scanner stops at. If the stop set ever changes,
/// update that consumer's match arms to match; it degrades gracefully (appends
/// one UTF-8 character as content) rather than panicking on an unexpected stop
/// byte, so a missed update is a correctness bug, not a crash -- keep it that
/// way.
#[inline(always)]
pub(crate) fn scan_content_delimiters(data: &[u8]) -> (usize, bool) {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "avx2")]
        {
            if data.len() >= 32 {
                // SAFETY: AVX2 enabled at compile time.
                return unsafe { scan_content_avx2(data) };
            }
        }
        #[cfg(not(target_feature = "avx2"))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime.
                return unsafe { scan_content_avx2(data) };
            }
        }
        // SAFETY: SSE2 is guaranteed on all x86_64 processors.
        unsafe { scan_content_sse2(data) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_content_scalar(data)
    }
}

/// Scan `data` for attribute delimiter bytes (`&`, `<`) or the closing `quote` byte.
///
/// Returns `(bytes_advanced, needs_validation)` where `needs_validation` is true
/// if any non-ASCII byte or illegal control character was encountered.
#[inline(always)]
pub(crate) fn scan_attr_delimiters(data: &[u8], quote: u8) -> (usize, bool) {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "avx2")]
        {
            if data.len() >= 32 {
                // SAFETY: AVX2 enabled at compile time.
                return unsafe { scan_attr_avx2(data, quote) };
            }
        }
        #[cfg(not(target_feature = "avx2"))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime.
                return unsafe { scan_attr_avx2(data, quote) };
            }
        }
        // SAFETY: SSE2 is guaranteed on all x86_64 processors.
        unsafe { scan_attr_sse2(data, quote) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_attr_scalar(data, quote)
    }
}

/// Fast-path attribute value scanner: returns `Some(len)` iff `data[..len]`
/// consists exclusively of clean printable ASCII bytes (no `&`, `<`, `< 0x20`,
/// or `>= 0x80`) terminated immediately by `quote` at `data[len]`.
///
/// Returns `None` if an entity (`&`), illegal `<`, control char, non-ASCII byte,
/// or EOF is encountered first — letting the caller fall back to the general
/// attribute parser without reloading `data[len]` on the common clean path.
#[inline(always)]
pub(crate) fn scan_attr_clean(data: &[u8], quote: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "avx2")]
        {
            if data.len() >= 32 {
                // SAFETY: AVX2 enabled at compile time.
                return unsafe { scan_attr_clean_avx2(data, quote) };
            }
        }
        #[cfg(not(target_feature = "avx2"))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime.
                return unsafe { scan_attr_clean_avx2(data, quote) };
            }
        }
        // SAFETY: SSE2 is guaranteed on all x86_64 processors.
        unsafe { scan_attr_clean_sse2(data, quote) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_attr_clean_scalar(data, quote)
    }
}

/// Fast-path text content scanner: returns `(len, stopped_at_lt)`.
///
/// `data[..len]` is guaranteed to contain exclusively valid XML ASCII bytes
/// (`0x20..=0x7F`, `\t`, `\n`, excluding `<`, `&`, `]`). `stopped_at_lt` is
/// `true` iff `len < data.len() && data[len] == b'<'`.
///
/// When `stopped_at_lt` is `false`, `data[..len]` is still guaranteed clean, so
/// `scan_text_slow` can resume directly at `len` without rescanning!
#[inline(always)]
pub(crate) fn scan_content_clean(data: &[u8]) -> (usize, bool) {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "avx2")]
        {
            if data.len() >= 32 {
                // SAFETY: AVX2 enabled at compile time.
                return unsafe { scan_content_clean_avx2(data) };
            }
        }
        #[cfg(not(target_feature = "avx2"))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime.
                return unsafe { scan_content_clean_avx2(data) };
            }
        }
        // SAFETY: SSE2 is guaranteed on all x86_64 processors.
        unsafe { scan_content_clean_sse2(data) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_content_clean_scalar(data)
    }
}

/// Find a single byte without adding a dependency.
#[inline(always)]
pub(crate) fn find_byte(data: &[u8], byte: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is guaranteed on all x86_64 processors.
        unsafe { find_byte_sse2(data, byte) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        find_byte_scalar(data, byte)
    }
}

/// Length of the prefix of `data` that the serializer's escaper can copy
/// verbatim: bytes that are not `&`, `<`, `>`, `\r` (plus `"`, `\t`, `\n` in
/// attribute context), not an invalid ASCII control character, and not the
/// start of a multi-byte sequence (>= 0x80, which needs char-level XML
/// validity checking). The serializer bulk-copies this run and handles the
/// single following special byte individually.
#[inline(always)]
pub(crate) fn scan_escape_run(data: &[u8], is_attr: bool) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            return unsafe { scan_escape_avx2(data, is_attr) };
        }
        // SAFETY: SSE2 is guaranteed on all x86_64 processors.
        unsafe { scan_escape_sse2(data, is_attr) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_escape_scalar(data, is_attr)
    }
}

const C14N_TEXT_STOP_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'<' as usize] = 1;
    t[b'>' as usize] = 1;
    t[b'&' as usize] = 1;
    t[b'\r' as usize] = 1;
    t
};

const C14N_ATTR_STOP_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'<' as usize] = 1;
    t[b'&' as usize] = 1;
    t[b'\r' as usize] = 1;
    t[b'\n' as usize] = 1;
    t[b'\t' as usize] = 1;
    t
};

/// Return the offset of the first byte in `data` belonging to `{ '<', '>', '&', '\r' }`,
/// or `data.len()` if none is present.
///
/// Unlike `scan_escape_run`, this does NOT stop on `\t`, `\n`, or non-ASCII
/// UTF-8 bytes (`>= 0x80`), allowing single-pass AVX2 scanning over C14N text.
#[inline(always)]
pub fn scan_c14n_text_clean(data: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            return unsafe { scan_c14n_text_avx2(data) };
        }
        if data.len() >= 16 {
            // SAFETY: SSE2 is guaranteed on all x86_64 processors.
            return unsafe { scan_c14n_text_sse2(data) };
        }
    }
    scan_c14n_text_scalar(data)
}

/// Return the offset of the first byte in `data` belonging to
/// `{ quote, '&', '<', '\r', '\n', '\t' }`, or `data.len()` if none is present.
#[inline(always)]
pub fn scan_c14n_attr_clean(data: &[u8], quote: u8) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            return unsafe { scan_c14n_attr_avx2(data, quote) };
        }
        if data.len() >= 16 {
            // SAFETY: SSE2 is guaranteed on all x86_64 processors.
            return unsafe { scan_c14n_attr_sse2(data, quote) };
        }
    }
    scan_c14n_attr_scalar(data, quote)
}

#[inline(always)]
fn scan_c14n_text_scalar(data: &[u8]) -> usize {
    let mut i = 0;
    while i < data.len() {
        if C14N_TEXT_STOP_LUT[data[i] as usize] != 0 {
            return i;
        }
        i += 1;
    }
    i
}

#[inline(always)]
fn scan_c14n_attr_scalar(data: &[u8], quote: u8) -> usize {
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if b == quote || C14N_ATTR_STOP_LUT[b as usize] != 0 {
            return i;
        }
        i += 1;
    }
    i
}

/// Length of the leading run of ASCII NCName *continuation* characters
/// (`[0-9A-Za-z_.-]`). Any other byte — including any non-ASCII byte
/// (`>= 0x80`) — ends the run.
///
/// This is the SIMD core of `writer::is_valid_xml_ncname`'s ASCII fast path:
/// the caller inspects the byte at the returned offset to decide between
/// "all valid ASCII" (offset == len), an "invalid ASCII name" (offset byte
/// `< 0x80`), and "fall through to the Unicode `NameChar` production" (offset
/// byte `>= 0x80`, the start of a multi-byte character).
#[inline(always)]
pub(crate) fn scan_ncname_continuation(data: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "ssse3")]
        {
            // SAFETY: SSSE3 enabled at compile time.
            unsafe { scan_name_like_continuation_ssse3::<false>(data) }
        }
        #[cfg(not(target_feature = "ssse3"))]
        {
            if data.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
                // SAFETY: SSSE3 detected at runtime.
                return unsafe { scan_name_like_continuation_ssse3::<false>(data) };
            }
            // SAFETY: SSE2 is guaranteed on all x86_64 processors.
            unsafe { scan_name_like_continuation_sse2::<false>(data) }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_name_like_continuation_scalar::<false>(data)
    }
}

/// Length of the leading run of ASCII XML Name continuation characters
/// (`[0-9A-Za-z_.:-]`). Non-ASCII bytes stop the run so the parser can fall
/// through to the full Unicode `NameChar` production.
#[cfg(any(test, feature = "fuzzing"))]
#[inline(always)]
pub(crate) fn scan_name_continuation(data: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "ssse3")]
        {
            // SAFETY: SSSE3 enabled at compile time.
            unsafe { scan_name_like_continuation_ssse3::<true>(data) }
        }
        #[cfg(not(target_feature = "ssse3"))]
        {
            if data.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
                // SAFETY: SSSE3 detected at runtime.
                return unsafe { scan_name_like_continuation_ssse3::<true>(data) };
            }
            // SAFETY: SSE2 is guaranteed on all x86_64 processors.
            unsafe { scan_name_like_continuation_sse2::<true>(data) }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_name_like_continuation_scalar::<true>(data)
    }
}

/// Scan ASCII XML Name continuation characters (`[0-9A-Za-z_.:-]`) AND record
/// the offset of the first `:` encountered within the scanned prefix (or
/// `usize::MAX` if none).
///
/// Uses 32-byte AVX2 `vpshufb` when available (finishing 100% of SAML tag and
/// attribute names in a single iteration!), falling back to 16-byte SSSE3/SSE2.
#[inline(always)]
pub fn scan_name_continuation_and_colon(data: &[u8]) -> (usize, usize) {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "avx2")]
        {
            if data.len() >= 32 {
                // SAFETY: AVX2 enabled at compile time.
                return unsafe { scan_name_and_colon_avx2(data) };
            }
            // SAFETY: SSSE3 is implied by AVX2.
            unsafe { scan_name_and_colon_ssse3(data) }
        }
        #[cfg(all(not(target_feature = "avx2"), target_feature = "ssse3"))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime.
                return unsafe { scan_name_and_colon_avx2(data) };
            }
            // SAFETY: SSSE3 enabled at compile time.
            return unsafe { scan_name_and_colon_ssse3(data) };
        }
        #[cfg(not(target_feature = "ssse3"))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime.
                return unsafe { scan_name_and_colon_avx2(data) };
            }
            if data.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
                // SAFETY: SSSE3 detected at runtime.
                return unsafe { scan_name_and_colon_ssse3(data) };
            }
            // SAFETY: SSE2 is guaranteed on all x86_64 processors.
            unsafe { scan_name_and_colon_sse2(data) }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        scan_name_and_colon_scalar(data)
    }
}

/// Bit flag returned in the top bit of `colon_and_flag` by
/// [`scan_name_continuation_and_colon_flagged`] when the stopping byte at
/// `data[len]` is non-ASCII (`>= 0x80`).
pub(crate) const NAME_STOP_NON_ASCII: usize = 1usize << (usize::BITS - 1);

/// Same as [`scan_name_continuation_and_colon`], except the top bit of the
/// second tuple element is set (`NAME_STOP_NON_ASCII`) if and only if
/// `len < data.len() && data[len] >= 0x80`. Eliminates a data-dependent
/// memory reload of `data[len]` in `scan_name_fast`.
#[inline(always)]
pub(crate) fn scan_name_continuation_and_colon_flagged(data: &[u8]) -> (usize, usize) {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(target_feature = "avx2")]
        {
            if data.len() >= 32 {
                // SAFETY: AVX2 enabled at compile time.
                return unsafe { scan_name_and_colon_avx2_flagged(data) };
            }
            // SAFETY: SSSE3 is implied by AVX2.
            unsafe { scan_name_and_colon_ssse3_flagged(data) }
        }
        #[cfg(all(not(target_feature = "avx2"), target_feature = "ssse3"))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected at runtime.
                return unsafe { scan_name_and_colon_avx2_flagged(data) };
            }
            // SAFETY: SSSE3 enabled at compile time.
            unsafe { scan_name_and_colon_ssse3_flagged(data) }
        }
        #[cfg(all(not(target_feature = "avx2"), not(target_feature = "ssse3")))]
        {
            if data.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                return unsafe { scan_name_and_colon_avx2_flagged(data) };
            }
            if data.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
                return unsafe { scan_name_and_colon_ssse3_flagged(data) };
            }
            let (len, colon) = unsafe { scan_name_and_colon_sse2(data) };
            let flag = if len < data.len() && data[len] >= 0x80 {
                NAME_STOP_NON_ASCII
            } else {
                0
            };
            let c = if colon == usize::MAX {
                !NAME_STOP_NON_ASCII
            } else {
                colon
            };
            (len, c | flag)
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let (len, colon) = scan_name_and_colon_scalar(data);
        let flag = if len < data.len() && data[len] >= 0x80 {
            NAME_STOP_NON_ASCII
        } else {
            0
        };
        let c = if colon == usize::MAX {
            !NAME_STOP_NON_ASCII
        } else {
            colon
        };
        (len, c | flag)
    }
}

/// 40-byte streaming 64-byte AVX2 structural bitmask window.
///
/// Classifies 64 input bytes in a single branchless, stack-frame-free AVX2 call
/// into FOUR `u64` bitmasks (only 8 `vpmovmskb` instructions per 64 bytes, zero
/// callee-saved register spills, zero stack padding on the hot path):
/// - `non_name`: bytes NOT in `[0-9A-Za-z_.:-]`
/// - `colon`: bytes equal to `':'`
/// - `stop_text`: bytes stopping clean text (`<`, `&`, `]`, `\r`, illegal ctrl, `>= 0x80`)
/// - `stop_attr`: bytes stopping clean double-quoted attr (`"`, `&`, `<`, `< 0x20`, `>= 0x80`)
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Block64 {
    /// Byte offset in `input` corresponding to bit 0 of every mask.
    /// Initialized to `usize::MAX - 64` so the first `ensure()` always loads.
    pub base: usize,
    pub non_name: u64,
    pub colon: u64,
    pub stop_text: u64,
    pub stop_attr: u64,
}

#[cfg(target_arch = "x86_64")]
impl Block64 {
    pub const EMPTY: Self = Block64 {
        base: usize::MAX - 64,
        non_name: 0,
        colon: 0,
        stop_text: 0,
        stop_attr: 0,
    };

    /// Ensure `pos` lies inside `[self.base, self.base + 64)`.
    /// Caller must guarantee `pos < bytes.len()`.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub unsafe fn ensure(&mut self, bytes: &[u8], pos: usize) {
        if pos.wrapping_sub(self.base) >= 64 {
            if pos + 64 <= bytes.len() {
                self.load_full_64(bytes.as_ptr().add(pos), pos);
            } else {
                self.load_tail_64(bytes, pos);
            }
        }
    }

    /// Cold EOF tail loader: copies remaining `< 64` bytes into a zero-padded
    /// stack buffer and reuses `load_full_64`. `0x00` padding sets `non_name`,
    /// `stop_text`, and `stop_attr` at and beyond EOF while clearing `colon`.
    #[target_feature(enable = "avx2")]
    #[cold]
    #[inline(never)]
    unsafe fn load_tail_64(&mut self, bytes: &[u8], pos: usize) {
        let mut pad = [0u8; 64];
        let rem = bytes.len().saturating_sub(pos);
        if rem > 0 {
            std::ptr::copy_nonoverlapping(bytes.as_ptr().add(pos), pad.as_mut_ptr(), rem);
        }
        self.load_full_64(pad.as_ptr(), pos);
    }

    /// Branchless, zero-stack-frame AVX2 classifier over 64 contiguous readable
    /// bytes at `ptr`. Uses shared nibble extraction and dual `vpshufb` LUTs
    /// (one for `NameChar`, one for text/attribute stop characters) to produce
    /// all 4 structural bitmasks in 8 `vpmovmskb` instructions.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    unsafe fn load_full_64(&mut self, ptr: *const u8, pos: usize) {
        use std::arch::x86_64::*;

        #[repr(C, align(32))]
        struct A32([i8; 32]);

        const fn dup16(a: [i8; 16]) -> [i8; 32] {
            let mut out = [0i8; 32];
            let mut i = 0;
            while i < 16 {
                out[i] = a[i];
                out[i + 16] = a[i];
                i += 1;
            }
            out
        }

        // ASCII XML NameChar continuation LUT (`[0-9A-Za-z_.:-]`).
        const LO_NAME_16: [i8; 16] = [
            0x02 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x02 | 0x04 | 0x08,
            0x04,
            0x04,
            0x01 | 0x04,
            0x01 | 0x04,
            0x04 | 0x10,
        ];
        const HI_NAME_16: [i8; 16] = [
            0x00, 0x00, 0x01, 0x02, 0x04, 0x18, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];

        // ASCII stop-character LUT for `stop_text` and `stop_attr` simultaneously:
        //   0x01: 0x00..=0x08, 0x0B..=0x0F (both)
        //   0x02: 0x09 '\t', 0x0A '\n'     (stop_attr only)
        //   0x04: 0x22 '"'                 (stop_attr only)
        //   0x08: 0x26 '&'                 (both)
        //   0x10: 0x3C '<'                 (both)
        //   0x20: 0x5D ']'                 (stop_text only)
        //   0x40: 0x10..=0x1F              (both)
        //   0x80: 0x80..=0xFF via `c & 0x80` (both)
        const LO_SP_16: [i8; 16] = [
            0x01 | 0x40,
            0x01 | 0x40,
            0x01 | 0x40 | 0x04,
            0x01 | 0x40,
            0x01 | 0x40,
            0x01 | 0x40,
            0x01 | 0x40 | 0x08,
            0x01 | 0x40,
            0x01 | 0x40,
            0x02 | 0x40,
            0x02 | 0x40,
            0x01 | 0x40,
            0x01 | 0x40 | 0x10,
            0x01 | 0x40 | 0x20,
            0x01 | 0x40,
            0x01 | 0x40,
        ];
        const HI_SP_16: [i8; 16] = [
            0x01 | 0x02,
            0x40,
            0x04 | 0x08,
            0x10,
            0x00,
            0x20,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
        ];

        static LO_NAME: A32 = A32(dup16(LO_NAME_16));
        static HI_NAME: A32 = A32(dup16(HI_NAME_16));
        static LO_SP: A32 = A32(dup16(LO_SP_16));
        static HI_SP: A32 = A32(dup16(HI_SP_16));
        static MASK_0F: A32 = A32([0x0F; 32]);
        static MASK_80: A32 = A32([0x80u8 as i8; 32]);
        static MASK_ST: A32 = A32([0xF9u8 as i8; 32]); // all except 0x02 (\t,\n) and 0x04 (")
        static MASK_SA: A32 = A32([0xDFu8 as i8; 32]); // all except 0x20 (])
        static V_COLON: A32 = A32([b':' as i8; 32]);

        let lo_name = _mm256_load_si256(LO_NAME.0.as_ptr() as *const __m256i);
        let hi_name = _mm256_load_si256(HI_NAME.0.as_ptr() as *const __m256i);
        let lo_sp = _mm256_load_si256(LO_SP.0.as_ptr() as *const __m256i);
        let hi_sp = _mm256_load_si256(HI_SP.0.as_ptr() as *const __m256i);
        let mask_0f = _mm256_load_si256(MASK_0F.0.as_ptr() as *const __m256i);
        let mask_80 = _mm256_load_si256(MASK_80.0.as_ptr() as *const __m256i);
        let mask_st = _mm256_load_si256(MASK_ST.0.as_ptr() as *const __m256i);
        let mask_sa = _mm256_load_si256(MASK_SA.0.as_ptr() as *const __m256i);
        let v_colon = _mm256_load_si256(V_COLON.0.as_ptr() as *const __m256i);
        let zero = _mm256_setzero_si256();

        // First 32 bytes (c0)
        let c0 = _mm256_loadu_si256(ptr as *const __m256i);
        let hi_idx0 = _mm256_and_si256(_mm256_srli_epi16(c0, 4), mask_0f);
        let nn0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_and_si256(
                _mm256_shuffle_epi8(lo_name, c0),
                _mm256_shuffle_epi8(hi_name, hi_idx0),
            ),
            zero,
        )) as u32;
        let col0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(c0, v_colon)) as u32;
        let sp0 = _mm256_or_si256(
            _mm256_and_si256(
                _mm256_shuffle_epi8(lo_sp, c0),
                _mm256_shuffle_epi8(hi_sp, hi_idx0),
            ),
            _mm256_and_si256(c0, mask_80),
        );
        let st0_clean =
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(sp0, mask_st), zero)) as u32;
        let sa0_clean =
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(sp0, mask_sa), zero)) as u32;

        // Second 32 bytes (c1)
        let c1 = _mm256_loadu_si256(ptr.add(32) as *const __m256i);
        let hi_idx1 = _mm256_and_si256(_mm256_srli_epi16(c1, 4), mask_0f);
        let nn1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(
            _mm256_and_si256(
                _mm256_shuffle_epi8(lo_name, c1),
                _mm256_shuffle_epi8(hi_name, hi_idx1),
            ),
            zero,
        )) as u32;
        let col1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(c1, v_colon)) as u32;
        let sp1 = _mm256_or_si256(
            _mm256_and_si256(
                _mm256_shuffle_epi8(lo_sp, c1),
                _mm256_shuffle_epi8(hi_sp, hi_idx1),
            ),
            _mm256_and_si256(c1, mask_80),
        );
        let st1_clean =
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(sp1, mask_st), zero)) as u32;
        let sa1_clean =
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(sp1, mask_sa), zero)) as u32;

        self.base = pos;
        self.non_name = (nn0 as u64) | ((nn1 as u64) << 32);
        self.colon = (col0 as u64) | ((col1 as u64) << 32);
        self.stop_text = !((st0_clean as u64) | ((st1_clean as u64) << 32));
        self.stop_attr = !((sa0_clean as u64) | ((sa1_clean as u64) << 32));
    }

    /// Scan clean text content starting at `pos`: returns `(end_pos, stopped_at_lt)`.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub unsafe fn scan_content_clean(&mut self, bytes: &[u8], pos: usize) -> (usize, bool) {
        let off = pos.wrapping_sub(self.base);
        if off < 64 {
            let stop = self.stop_text >> off;
            if stop != 0 {
                let end = pos + stop.trailing_zeros() as usize;
                let is_lt = end < bytes.len() && *bytes.get_unchecked(end) == b'<';
                return (end, is_lt);
            }
        }
        self.scan_content_clean_slow(bytes, pos)
    }

    #[target_feature(enable = "avx2")]
    #[cold]
    #[inline(never)]
    unsafe fn scan_content_clean_slow(&mut self, bytes: &[u8], mut pos: usize) -> (usize, bool) {
        if pos.wrapping_sub(self.base) < 64 {
            pos = self.base + 64;
        }
        loop {
            if pos >= bytes.len() {
                return (pos, false);
            }
            self.ensure(bytes, pos);
            let off = pos - self.base;
            let stop = self.stop_text >> off;
            if stop != 0 {
                let end = pos + stop.trailing_zeros() as usize;
                let is_lt = end < bytes.len() && *bytes.get_unchecked(end) == b'<';
                return (end, is_lt);
            }
            pos = self.base + 64;
        }
    }

    /// Scan a clean double-quoted attribute value starting at `pos` (right after `"`):
    /// returns `(end_pos, stopped_at_dquote)`. `bytes[pos..end_pos]` is guaranteed
    /// clean printable ASCII so entity-bearing attributes can resume directly at `end_pos`.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub unsafe fn scan_attr_dquote_clean_pos(&mut self, bytes: &[u8], pos: usize) -> (usize, bool) {
        let off = pos.wrapping_sub(self.base);
        if off < 64 {
            let stop = self.stop_attr >> off;
            if stop != 0 {
                let end = pos + stop.trailing_zeros() as usize;
                let is_dq = end < bytes.len() && *bytes.get_unchecked(end) == b'"';
                return (end, is_dq);
            }
        }
        self.scan_attr_dquote_clean_pos_slow(bytes, pos)
    }

    #[target_feature(enable = "avx2")]
    #[cold]
    #[inline(never)]
    unsafe fn scan_attr_dquote_clean_pos_slow(
        &mut self,
        bytes: &[u8],
        mut pos: usize,
    ) -> (usize, bool) {
        if pos.wrapping_sub(self.base) < 64 {
            pos = self.base + 64;
        }
        loop {
            if pos >= bytes.len() {
                return (pos, false);
            }
            self.ensure(bytes, pos);
            let off = pos - self.base;
            let stop = self.stop_attr >> off;
            if stop != 0 {
                let end = pos + stop.trailing_zeros() as usize;
                let is_dq = end < bytes.len() && *bytes.get_unchecked(end) == b'"';
                return (end, is_dq);
            }
            pos = self.base + 64;
        }
    }

    /// Scan a clean double-quoted attribute value starting at `pos` (right after `"`):
    /// returns `Some(val_end)` if terminated cleanly by `"`, or `None` otherwise.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub unsafe fn scan_attr_dquote_clean(&mut self, bytes: &[u8], pos: usize) -> Option<usize> {
        let (end, ok) = self.scan_attr_dquote_clean_pos(bytes, pos);
        if ok {
            Some(end)
        } else {
            None
        }
    }

    /// Scan ASCII NCName continuation bytes (`[0-9A-Za-z_.-]`, NO `:`) starting at `pos`:
    /// returns `end_pos`.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub unsafe fn scan_ncname_end(&mut self, bytes: &[u8], pos: usize) -> usize {
        let off = pos.wrapping_sub(self.base);
        if off < 64 {
            let stop = (self.non_name | self.colon) >> off;
            if stop != 0 {
                return pos + stop.trailing_zeros() as usize;
            }
        }
        self.scan_ncname_end_slow(bytes, pos)
    }

    #[target_feature(enable = "avx2")]
    #[cold]
    #[inline(never)]
    unsafe fn scan_ncname_end_slow(&mut self, bytes: &[u8], mut pos: usize) -> usize {
        if pos.wrapping_sub(self.base) < 64 {
            pos = self.base + 64;
        }
        loop {
            if pos >= bytes.len() {
                return pos;
            }
            self.ensure(bytes, pos);
            let off = pos - self.base;
            let stop = (self.non_name | self.colon) >> off;
            if stop != 0 {
                return pos + stop.trailing_zeros() as usize;
            }
            pos = self.base + 64;
        }
    }

    /// Scan ASCII XML Name continuation bytes (`[0-9A-Za-z_.:-]`) starting at `start`:
    /// returns `(end_pos, first_colon_rel_u16)` where `first_colon_rel_u16` is the
    /// 0-based offset of the first `:` relative to `start`, or `u16::MAX`.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub unsafe fn scan_name_and_colon_end(&mut self, bytes: &[u8], start: usize) -> (usize, u16) {
        let off = start.wrapping_sub(self.base);
        if off < 64 {
            let stop = self.non_name >> off;
            if stop != 0 {
                let d = stop.trailing_zeros() as usize;
                let cm = (self.colon >> off) & ((1u64 << d).wrapping_sub(1));
                let colon = if cm != 0 {
                    cm.trailing_zeros() as u16
                } else {
                    u16::MAX
                };
                return (start + d, colon);
            }
        }
        self.scan_name_and_colon_end_slow(bytes, start)
    }

    #[target_feature(enable = "avx2")]
    #[cold]
    #[inline(never)]
    unsafe fn scan_name_and_colon_end_slow(&mut self, bytes: &[u8], start: usize) -> (usize, u16) {
        if start >= bytes.len() {
            return (start, u16::MAX);
        }
        self.ensure(bytes, start);
        let off = start - self.base;
        let stop = self.non_name >> off;
        let col_shifted = self.colon >> off;
        if stop != 0 {
            let d = stop.trailing_zeros() as usize;
            let cm = col_shifted & ((1u64 << d).wrapping_sub(1));
            let colon = if cm != 0 {
                cm.trailing_zeros() as u16
            } else {
                u16::MAX
            };
            return (start + d, colon);
        }
        let mut first_colon = if col_shifted != 0 {
            col_shifted.trailing_zeros() as u16
        } else {
            u16::MAX
        };
        let mut pos = self.base + 64;
        loop {
            if pos >= bytes.len() {
                return (pos, first_colon);
            }
            self.ensure(bytes, pos);
            let off = pos - self.base;
            let stop = self.non_name >> off;
            let col_shifted = self.colon >> off;
            if stop != 0 {
                let d = stop.trailing_zeros() as usize;
                if first_colon == u16::MAX {
                    let cm = col_shifted & ((1u64 << d).wrapping_sub(1));
                    if cm != 0 {
                        let rel_c = (pos - start) + cm.trailing_zeros() as usize;
                        if rel_c < u16::MAX as usize {
                            first_colon = rel_c as u16;
                        }
                    }
                }
                return (pos + d, first_colon);
            }
            if first_colon == u16::MAX && col_shifted != 0 {
                let rel_c = (pos - start) + col_shifted.trailing_zeros() as usize;
                if rel_c < u16::MAX as usize {
                    first_colon = rel_c as u16;
                }
            }
            pos = self.base + 64;
        }
    }
}

/// Scalar fallback / tail scan for XML name-like continuation scanners. The
/// byte classification is the reference the SIMD paths must match exactly.
#[inline]
fn scan_name_like_continuation_scalar<const ALLOW_COLON: bool>(data: &[u8]) -> usize {
    let mut pos = 0;
    while pos < data.len() {
        let b = data[pos];
        if !(b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'-' | b'.')
            || (ALLOW_COLON && b == b':'))
        {
            break;
        }
        pos += 1;
    }
    pos
}

#[inline]
fn scan_name_and_colon_scalar(data: &[u8]) -> (usize, usize) {
    let mut pos = 0;
    let mut colon = usize::MAX;
    while pos < data.len() {
        let b = data[pos];
        if b == b':' {
            if colon == usize::MAX {
                colon = pos;
            }
            pos += 1;
            continue;
        }
        if !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
            break;
        }
        pos += 1;
    }
    (pos, colon)
}

#[cfg(all(
    target_arch = "x86_64",
    any(not(target_feature = "ssse3"), test, feature = "fuzzing")
))]
#[target_feature(enable = "sse2")]
unsafe fn scan_name_like_continuation_sse2<const ALLOW_COLON: bool>(data: &[u8]) -> usize {
    use std::arch::x86_64::*;

    let mut pos = 0;
    // Signed-bias range checks:
    //   x in [lo, hi]  iff  (x + (-128 - lo)) as i8 < (-128 + (hi - lo + 1))
    // Folding uppercase into lowercase via `(x | 0x20)` merges A-Z and a-z
    // into one range; digits + ':' (0x30..=0x3A) and '-'/'.' (0x2D..=0x2E)
    // are each contiguous.
    let v_20 = _mm_set1_epi8(0x20);
    let v_alpha_bias = _mm_set1_epi8((-128i8).wrapping_sub(b'a' as i8));
    let v_alpha_thresh = _mm_set1_epi8((-128i8).wrapping_add(26));
    let v_digit_bias = _mm_set1_epi8((-128i8).wrapping_sub(b'0' as i8));
    let v_digit_thresh = _mm_set1_epi8((-128i8).wrapping_add(if ALLOW_COLON { 11 } else { 10 }));
    let v_dd_bias = _mm_set1_epi8((-128i8).wrapping_sub(b'-' as i8));
    let v_dd_thresh = _mm_set1_epi8((-128i8).wrapping_add(2));
    let v_us = _mm_set1_epi8(b'_' as i8);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);

        let lower = _mm_or_si128(chunk, v_20);
        let is_alpha = _mm_cmpgt_epi8(v_alpha_thresh, _mm_add_epi8(lower, v_alpha_bias));
        let is_digit = _mm_cmpgt_epi8(v_digit_thresh, _mm_add_epi8(chunk, v_digit_bias));
        let is_dd = _mm_cmpgt_epi8(v_dd_thresh, _mm_add_epi8(chunk, v_dd_bias));
        let is_us = _mm_cmpeq_epi8(chunk, v_us);

        let valid = _mm_or_si128(_mm_or_si128(is_alpha, is_digit), _mm_or_si128(is_dd, is_us));

        let invalid = (!(_mm_movemask_epi8(valid) as u32)) & 0xFFFF;
        if invalid != 0 {
            return pos + invalid.trailing_zeros() as usize;
        }
        pos += 16;
    }

    pos + scan_name_like_continuation_scalar::<ALLOW_COLON>(&data[pos..])
}

#[cfg(all(
    target_arch = "x86_64",
    any(all(not(target_feature = "avx2"), not(target_feature = "ssse3")), test)
))]
#[target_feature(enable = "sse2")]
unsafe fn scan_name_and_colon_sse2(data: &[u8]) -> (usize, usize) {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let mut first_colon = usize::MAX;

    let v_20 = _mm_set1_epi8(0x20);
    let v_alpha_bias = _mm_set1_epi8((-128i8).wrapping_sub(b'a' as i8));
    let v_alpha_thresh = _mm_set1_epi8((-128i8).wrapping_add(26));
    let v_digit_bias = _mm_set1_epi8((-128i8).wrapping_sub(b'0' as i8));
    let v_digit_thresh = _mm_set1_epi8((-128i8).wrapping_add(11)); // '0'..='9' + ':'
    let v_dd_bias = _mm_set1_epi8((-128i8).wrapping_sub(b'-' as i8));
    let v_dd_thresh = _mm_set1_epi8((-128i8).wrapping_add(2));
    let v_us = _mm_set1_epi8(b'_' as i8);
    let v_colon = _mm_set1_epi8(b':' as i8);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);

        let lower = _mm_or_si128(chunk, v_20);
        let is_alpha = _mm_cmpgt_epi8(v_alpha_thresh, _mm_add_epi8(lower, v_alpha_bias));
        let is_digit = _mm_cmpgt_epi8(v_digit_thresh, _mm_add_epi8(chunk, v_digit_bias));
        let is_dd = _mm_cmpgt_epi8(v_dd_thresh, _mm_add_epi8(chunk, v_dd_bias));
        let is_us = _mm_cmpeq_epi8(chunk, v_us);

        let valid = _mm_or_si128(_mm_or_si128(is_alpha, is_digit), _mm_or_si128(is_dd, is_us));

        let invalid = (!(_mm_movemask_epi8(valid) as u32)) & 0xFFFF;
        let colon_mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, v_colon)) as u32;
        if invalid != 0 {
            let d = invalid.trailing_zeros();
            if first_colon == usize::MAX {
                let cm = colon_mask & ((1u32 << d).wrapping_sub(1));
                if cm != 0 {
                    first_colon = pos + cm.trailing_zeros() as usize;
                }
            }
            return (pos + d as usize, first_colon);
        }
        if first_colon == usize::MAX && colon_mask != 0 {
            first_colon = pos + colon_mask.trailing_zeros() as usize;
        }
        pos += 16;
    }

    let (tail_len, tail_colon) = scan_name_and_colon_scalar(&data[pos..]);
    if first_colon == usize::MAX && tail_colon != usize::MAX {
        first_colon = pos + tail_colon;
    }
    (pos + tail_len, first_colon)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_name_and_colon_avx2(data: &[u8]) -> (usize, usize) {
    let (len, flagged) = scan_name_and_colon_avx2_flagged(data);
    let raw = flagged & !NAME_STOP_NON_ASCII;
    let colon = if raw == !NAME_STOP_NON_ASCII {
        usize::MAX
    } else {
        raw
    };
    (len, colon)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_name_and_colon_avx2_flagged(data: &[u8]) -> (usize, usize) {
    use std::arch::x86_64::*;

    const NO_COLON: usize = !NAME_STOP_NON_ASCII;
    let lo_lut_128 = _mm_setr_epi8(
        0x02 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x04,
        0x04,
        0x01 | 0x04,
        0x01 | 0x04,
        0x04 | 0x10,
    );
    let hi_lut_128 = _mm_setr_epi8(
        0x00, 0x00, 0x01, 0x02, 0x04, 0x18, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    );
    let lo_lut = _mm256_broadcastsi128_si256(lo_lut_128);
    let hi_lut = _mm256_broadcastsi128_si256(hi_lut_128);
    let mask_0f = _mm256_set1_epi8(0x0F);
    let zero = _mm256_setzero_si256();
    let v_colon = _mm256_set1_epi8(b':' as i8);

    let mut pos = 0;
    let mut first_colon = NO_COLON;
    while pos + 32 <= data.len() {
        let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);
        let lo = _mm256_shuffle_epi8(lo_lut, chunk);
        let hi_idx = _mm256_and_si256(_mm256_srli_epi16(chunk, 4), mask_0f);
        let hi = _mm256_shuffle_epi8(hi_lut, hi_idx);
        let invalid =
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(lo, hi), zero)) as u32;
        let colon_mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, v_colon)) as u32;
        if invalid != 0 {
            let d = invalid.trailing_zeros();
            if first_colon == NO_COLON {
                let cm = colon_mask & ((1u32 << d).wrapping_sub(1));
                if cm != 0 {
                    first_colon = pos + cm.trailing_zeros() as usize;
                }
            }
            let hi_bits = _mm256_movemask_epi8(chunk) as u32;
            let non_ascii = if (hi_bits & (1u32 << d)) != 0 {
                NAME_STOP_NON_ASCII
            } else {
                0
            };
            return (pos + d as usize, first_colon | non_ascii);
        }
        if first_colon == NO_COLON && colon_mask != 0 {
            first_colon = pos + colon_mask.trailing_zeros() as usize;
        }
        pos += 32;
    }

    let (tail_len, tail_flagged) = scan_name_and_colon_ssse3_flagged(&data[pos..]);
    let tail_non_ascii = tail_flagged & NAME_STOP_NON_ASCII;
    let tail_colon = tail_flagged & NO_COLON;
    if first_colon == NO_COLON && tail_colon != NO_COLON {
        first_colon = pos + tail_colon;
    }
    (pos + tail_len, first_colon | tail_non_ascii)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn scan_name_and_colon_ssse3_flagged(data: &[u8]) -> (usize, usize) {
    use std::arch::x86_64::*;

    const NO_COLON: usize = !NAME_STOP_NON_ASCII;
    let lo_lut = _mm_setr_epi8(
        0x02 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x02 | 0x04 | 0x08,
        0x04,
        0x04,
        0x01 | 0x04,
        0x01 | 0x04,
        0x04 | 0x10,
    );
    let hi_lut = _mm_setr_epi8(
        0x00, 0x00, 0x01, 0x02, 0x04, 0x18, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    );
    let mask_0f = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();
    let v_colon = _mm_set1_epi8(b':' as i8);

    let mut pos = 0;
    let mut first_colon = NO_COLON;
    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let lo = _mm_shuffle_epi8(lo_lut, chunk);
        let hi_idx = _mm_and_si128(_mm_srli_epi16(chunk, 4), mask_0f);
        let hi = _mm_shuffle_epi8(hi_lut, hi_idx);
        let invalid = _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_and_si128(lo, hi), zero)) as u32;
        let colon_mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, v_colon)) as u32;
        if invalid != 0 {
            let d = invalid.trailing_zeros();
            if first_colon == NO_COLON {
                let cm = colon_mask & ((1u32 << d).wrapping_sub(1));
                if cm != 0 {
                    first_colon = pos + cm.trailing_zeros() as usize;
                }
            }
            let hi_bits = _mm_movemask_epi8(chunk) as u32;
            let non_ascii = if (hi_bits & (1u32 << d)) != 0 {
                NAME_STOP_NON_ASCII
            } else {
                0
            };
            return (pos + d as usize, first_colon | non_ascii);
        }
        if first_colon == NO_COLON && colon_mask != 0 {
            first_colon = pos + colon_mask.trailing_zeros() as usize;
        }
        pos += 16;
    }

    let (tail_len, tail_colon) = scan_name_and_colon_scalar(&data[pos..]);
    if first_colon == NO_COLON && tail_colon != usize::MAX {
        first_colon = pos + tail_colon;
    }
    let end = pos + tail_len;
    let non_ascii = if end < data.len() && data[end] >= 0x80 {
        NAME_STOP_NON_ASCII
    } else {
        0
    };
    (end, first_colon | non_ascii)
}

/// SSSE3 nibble-LUT classification for XML name continuation bytes.
///
/// Uses `pshufb` to test all 256 byte values in 6 SIMD ops:
/// - `lo_lut[b & 0xF]` (automatically 0 when `b >= 0x80` because bit 7 zeroes the lane!)
/// - `hi_lut[(b >> 4) & 0xF]`
/// - `lo_bits & hi_bits != 0` iff `b` is a valid ASCII Name continuation char.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn scan_name_like_continuation_ssse3<const ALLOW_COLON: bool>(data: &[u8]) -> usize {
    use std::arch::x86_64::*;

    // Bit 0 (0x01): '-' (2D), '.' (2E)
    // Bit 1 (0x02): '0'..'9' (30..39) [+ ':' (3A) if ALLOW_COLON]
    // Bit 2 (0x04): 'A'..'O' (41..4F), 'a'..'o' (61..6F)
    // Bit 3 (0x08): 'P'..'Z' (50..5A), 'p'..'z' (70..7A)
    // Bit 4 (0x10): '_' (5F)
    let lo_a: i8 = if ALLOW_COLON {
        0x02 | 0x04 | 0x08
    } else {
        0x04 | 0x08
    };
    let lo_lut = _mm_setr_epi8(
        0x02 | 0x08,        // 0: '0', 'P', 'p'
        0x02 | 0x04 | 0x08, // 1: '1', 'A','a','Q','q'
        0x02 | 0x04 | 0x08, // 2
        0x02 | 0x04 | 0x08, // 3
        0x02 | 0x04 | 0x08, // 4
        0x02 | 0x04 | 0x08, // 5
        0x02 | 0x04 | 0x08, // 6
        0x02 | 0x04 | 0x08, // 7
        0x02 | 0x04 | 0x08, // 8
        0x02 | 0x04 | 0x08, // 9
        lo_a,               // A: [':'], 'J','j','Z','z'
        0x04,               // B: 'K','k'
        0x04,               // C: 'L','l'
        0x01 | 0x04,        // D: '-', 'M','m'
        0x01 | 0x04,        // E: '.', 'N','n'
        0x04 | 0x10,        // F: 'O','o', '_'
    );
    let hi_lut = _mm_setr_epi8(
        0x00,        // 0x0_
        0x00,        // 0x1_
        0x01,        // 0x2_
        0x02,        // 0x3_
        0x04,        // 0x4_
        0x08 | 0x10, // 0x5_
        0x04,        // 0x6_
        0x08,        // 0x7_
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
    );
    let mask_0f = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();

    let mut pos = 0;
    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let lo = _mm_shuffle_epi8(lo_lut, chunk);
        let hi_idx = _mm_and_si128(_mm_srli_epi16(chunk, 4), mask_0f);
        let hi = _mm_shuffle_epi8(hi_lut, hi_idx);
        let invalid = _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_and_si128(lo, hi), zero)) as u32;
        if invalid != 0 {
            return pos + invalid.trailing_zeros() as usize;
        }
        pos += 16;
    }
    pos + scan_name_like_continuation_scalar::<ALLOW_COLON>(&data[pos..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn scan_name_and_colon_ssse3(data: &[u8]) -> (usize, usize) {
    use std::arch::x86_64::*;

    let lo_lut = _mm_setr_epi8(
        0x02 | 0x08,        // 0
        0x02 | 0x04 | 0x08, // 1
        0x02 | 0x04 | 0x08, // 2
        0x02 | 0x04 | 0x08, // 3
        0x02 | 0x04 | 0x08, // 4
        0x02 | 0x04 | 0x08, // 5
        0x02 | 0x04 | 0x08, // 6
        0x02 | 0x04 | 0x08, // 7
        0x02 | 0x04 | 0x08, // 8
        0x02 | 0x04 | 0x08, // 9
        0x02 | 0x04 | 0x08, // A (includes ':')
        0x04,               // B
        0x04,               // C
        0x01 | 0x04,        // D
        0x01 | 0x04,        // E
        0x04 | 0x10,        // F
    );
    let hi_lut = _mm_setr_epi8(
        0x00, 0x00, 0x01, 0x02, 0x04, 0x18, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    );
    let mask_0f = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();
    let v_colon = _mm_set1_epi8(b':' as i8);

    let mut pos = 0;
    let mut first_colon = usize::MAX;
    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let lo = _mm_shuffle_epi8(lo_lut, chunk);
        let hi_idx = _mm_and_si128(_mm_srli_epi16(chunk, 4), mask_0f);
        let hi = _mm_shuffle_epi8(hi_lut, hi_idx);
        let invalid = _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_and_si128(lo, hi), zero)) as u32;
        let colon_mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, v_colon)) as u32;
        if invalid != 0 {
            let d = invalid.trailing_zeros();
            if first_colon == usize::MAX {
                let cm = colon_mask & ((1u32 << d).wrapping_sub(1));
                if cm != 0 {
                    first_colon = pos + cm.trailing_zeros() as usize;
                }
            }
            return (pos + d as usize, first_colon);
        }
        if first_colon == usize::MAX && colon_mask != 0 {
            first_colon = pos + colon_mask.trailing_zeros() as usize;
        }
        pos += 16;
    }

    let (tail_len, tail_colon) = scan_name_and_colon_scalar(&data[pos..]);
    if first_colon == usize::MAX && tail_colon != usize::MAX {
        first_colon = pos + tail_colon;
    }
    (pos + tail_len, first_colon)
}

fn find_byte_scalar(data: &[u8], byte: u8) -> Option<usize> {
    data.iter().position(|&b| b == byte)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_byte_sse2(data: &[u8], byte: u8) -> Option<usize> {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let needle = _mm_set1_epi8(byte as i8);
    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, needle)) as u32;
        if mask != 0 {
            return Some(pos + mask.trailing_zeros() as usize);
        }
        pos += 16;
    }
    find_byte_scalar(&data[pos..], byte).map(|tail| pos + tail)
}

/// Scalar fallback / tail scan for [`scan_escape_run`]. The byte
/// classification must match `writer::write_escaped_run_dyn`'s special-byte
/// rules exactly.
fn scan_escape_scalar(data: &[u8], is_attr: bool) -> usize {
    let mut pos = 0;
    while pos < data.len() {
        let b = data[pos];
        let special = if b >= 0x80 {
            true
        } else {
            match b {
                b'&' | b'<' | b'>' | b'\r' => true,
                b'"' | b'\t' | b'\n' if is_attr => true,
                0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F => true,
                _ => false,
            }
        };
        if special {
            break;
        }
        pos += 1;
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_escape_avx2(data: &[u8], is_attr: bool) -> usize {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_20 = _mm256_set1_epi8(0x20);
    let v_amp = _mm256_set1_epi8(b'&' as i8);
    let v_lt = _mm256_set1_epi8(b'<' as i8);
    let v_gt = _mm256_set1_epi8(b'>' as i8);

    if is_attr {
        let v_quot = _mm256_set1_epi8(b'"' as i8);
        while pos + 32 <= data.len() {
            let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);
            // Signed `0x20 > chunk` catches BOTH C0 controls (0x00..=0x1F,
            // including \t, \n, \r) AND non-ASCII bytes (0x80..=0xFF).
            let lt_20 = _mm256_cmpgt_epi8(v_20, chunk);
            let delims = _mm256_or_si256(
                _mm256_or_si256(
                    _mm256_cmpeq_epi8(chunk, v_amp),
                    _mm256_cmpeq_epi8(chunk, v_lt),
                ),
                _mm256_or_si256(
                    _mm256_cmpeq_epi8(chunk, v_gt),
                    _mm256_cmpeq_epi8(chunk, v_quot),
                ),
            );
            let mask = _mm256_movemask_epi8(_mm256_or_si256(lt_20, delims)) as u32;
            if mask != 0 {
                return pos + mask.trailing_zeros() as usize;
            }
            pos += 32;
        }
    } else {
        let v_tab = _mm256_set1_epi8(0x09);
        let v_lf = _mm256_set1_epi8(0x0A);
        while pos + 32 <= data.len() {
            let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);
            let lt_20 = _mm256_cmpgt_epi8(v_20, chunk);
            let allowed = _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, v_tab),
                _mm256_cmpeq_epi8(chunk, v_lf),
            );
            let bad = _mm256_andnot_si256(allowed, lt_20);
            let delims = _mm256_or_si256(
                _mm256_or_si256(
                    _mm256_cmpeq_epi8(chunk, v_amp),
                    _mm256_cmpeq_epi8(chunk, v_lt),
                ),
                _mm256_cmpeq_epi8(chunk, v_gt),
            );
            let mask = _mm256_movemask_epi8(_mm256_or_si256(bad, delims)) as u32;
            if mask != 0 {
                return pos + mask.trailing_zeros() as usize;
            }
            pos += 32;
        }
    }

    pos + scan_escape_sse2(&data[pos..], is_attr)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_escape_sse2(data: &[u8], is_attr: bool) -> usize {
    use std::arch::x86_64::*;

    let mut pos = 0;

    let v_amp = _mm_set1_epi8(b'&' as i8);
    let v_lt = _mm_set1_epi8(b'<' as i8);
    let v_gt = _mm_set1_epi8(b'>' as i8);
    let v_cr = _mm_set1_epi8(b'\r' as i8);
    let v_quot = _mm_set1_epi8(b'"' as i8);
    let v_tab = _mm_set1_epi8(0x09);
    let v_lf = _mm_set1_epi8(0x0A);
    let v_1f = _mm_set1_epi8(0x1F_u8 as i8);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);

        // Escaped delimiters common to both contexts.
        let mut special = _mm_or_si128(
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_amp), _mm_cmpeq_epi8(chunk, v_lt)),
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_gt), _mm_cmpeq_epi8(chunk, v_cr)),
        );
        if is_attr {
            special = _mm_or_si128(
                special,
                _mm_or_si128(
                    _mm_cmpeq_epi8(chunk, v_quot),
                    _mm_or_si128(_mm_cmpeq_epi8(chunk, v_tab), _mm_cmpeq_epi8(chunk, v_lf)),
                ),
            );
        }
        // Invalid ASCII control characters: <= 0x1F minus TAB/LF (CR is
        // already a delimiter above; TAB/LF are delimiters in attr context).
        let le_1f = _mm_cmpeq_epi8(_mm_min_epu8(chunk, v_1f), chunk);
        let allowed_ctrl = _mm_or_si128(_mm_cmpeq_epi8(chunk, v_tab), _mm_cmpeq_epi8(chunk, v_lf));
        let bad_ctrl = _mm_andnot_si128(allowed_ctrl, le_1f);

        // High bit set = start/continuation of a multi-byte character.
        let mask = (_mm_movemask_epi8(special) as u32)
            | (_mm_movemask_epi8(bad_ctrl) as u32)
            | (_mm_movemask_epi8(chunk) as u32);
        if mask != 0 {
            return pos + mask.trailing_zeros() as usize;
        }
        pos += 16;
    }

    pos + scan_escape_scalar(&data[pos..], is_attr)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_c14n_text_avx2(data: &[u8]) -> usize {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_lt = _mm256_set1_epi8(b'<' as i8);
    let v_gt = _mm256_set1_epi8(b'>' as i8);
    let v_amp = _mm256_set1_epi8(b'&' as i8);
    let v_cr = _mm256_set1_epi8(b'\r' as i8);

    while pos + 32 <= data.len() {
        let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);
        let m = _mm256_or_si256(
            _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, v_lt),
                _mm256_cmpeq_epi8(chunk, v_gt),
            ),
            _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, v_amp),
                _mm256_cmpeq_epi8(chunk, v_cr),
            ),
        );
        let mask = _mm256_movemask_epi8(m) as u32;
        if mask != 0 {
            return pos + mask.trailing_zeros() as usize;
        }
        pos += 32;
    }
    pos + scan_c14n_text_sse2(&data[pos..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_c14n_text_sse2(data: &[u8]) -> usize {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_lt = _mm_set1_epi8(b'<' as i8);
    let v_gt = _mm_set1_epi8(b'>' as i8);
    let v_amp = _mm_set1_epi8(b'&' as i8);
    let v_cr = _mm_set1_epi8(b'\r' as i8);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let m = _mm_or_si128(
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_lt), _mm_cmpeq_epi8(chunk, v_gt)),
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_amp), _mm_cmpeq_epi8(chunk, v_cr)),
        );
        let mask = _mm_movemask_epi8(m) as u32;
        if mask != 0 {
            return pos + mask.trailing_zeros() as usize;
        }
        pos += 16;
    }
    pos + scan_c14n_text_scalar(&data[pos..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_c14n_attr_avx2(data: &[u8], quote: u8) -> usize {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_q = _mm256_set1_epi8(quote as i8);
    let v_amp = _mm256_set1_epi8(b'&' as i8);
    let v_lt = _mm256_set1_epi8(b'<' as i8);
    let v_cr = _mm256_set1_epi8(b'\r' as i8);
    let v_lf = _mm256_set1_epi8(b'\n' as i8);
    let v_tab = _mm256_set1_epi8(b'\t' as i8);

    while pos + 32 <= data.len() {
        let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);
        let m1 = _mm256_or_si256(
            _mm256_cmpeq_epi8(chunk, v_q),
            _mm256_cmpeq_epi8(chunk, v_amp),
        );
        let m2 = _mm256_or_si256(
            _mm256_cmpeq_epi8(chunk, v_lt),
            _mm256_cmpeq_epi8(chunk, v_cr),
        );
        let m3 = _mm256_or_si256(
            _mm256_cmpeq_epi8(chunk, v_lf),
            _mm256_cmpeq_epi8(chunk, v_tab),
        );
        let mask = _mm256_movemask_epi8(_mm256_or_si256(_mm256_or_si256(m1, m2), m3)) as u32;
        if mask != 0 {
            return pos + mask.trailing_zeros() as usize;
        }
        pos += 32;
    }
    pos + scan_c14n_attr_sse2(&data[pos..], quote)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_c14n_attr_sse2(data: &[u8], quote: u8) -> usize {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_q = _mm_set1_epi8(quote as i8);
    let v_amp = _mm_set1_epi8(b'&' as i8);
    let v_lt = _mm_set1_epi8(b'<' as i8);
    let v_cr = _mm_set1_epi8(b'\r' as i8);
    let v_lf = _mm_set1_epi8(b'\n' as i8);
    let v_tab = _mm_set1_epi8(b'\t' as i8);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let m1 = _mm_or_si128(_mm_cmpeq_epi8(chunk, v_q), _mm_cmpeq_epi8(chunk, v_amp));
        let m2 = _mm_or_si128(_mm_cmpeq_epi8(chunk, v_lt), _mm_cmpeq_epi8(chunk, v_cr));
        let m3 = _mm_or_si128(_mm_cmpeq_epi8(chunk, v_lf), _mm_cmpeq_epi8(chunk, v_tab));
        let mask = _mm_movemask_epi8(_mm_or_si128(_mm_or_si128(m1, m2), m3)) as u32;
        if mask != 0 {
            return pos + mask.trailing_zeros() as usize;
        }
        pos += 16;
    }
    pos + scan_c14n_attr_scalar(&data[pos..], quote)
}

// ---------------------------------------------------------------------------
// SSE2 implementations (x86_64 only)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_content_sse2(data: &[u8]) -> (usize, bool) {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let mut needs_validation = false;

    // Broadcast delimiter bytes to all 16 lanes
    let v_lt = _mm_set1_epi8(b'<' as i8);
    let v_amp = _mm_set1_epi8(b'&' as i8);
    let v_cr = _mm_set1_epi8(b'\r' as i8);
    let v_rsq = _mm_set1_epi8(b']' as i8);

    // Signed `< 0x20` matches BOTH control chars (0x00..=0x1F) AND non-ASCII
    // bytes (0x80..=0xFF, negative in i8) in one instruction!
    let v_20 = _mm_set1_epi8(0x20);
    let v_tab = _mm_set1_epi8(0x09);
    let v_lf = _mm_set1_epi8(0x0A);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);

        let eq_cr = _mm_cmpeq_epi8(chunk, v_cr);
        let delimiters = _mm_or_si128(
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_lt), _mm_cmpeq_epi8(chunk, v_amp)),
            _mm_or_si128(eq_cr, _mm_cmpeq_epi8(chunk, v_rsq)),
        );
        let delim_mask = _mm_movemask_epi8(delimiters) as u32;

        if !needs_validation {
            let mut lt_20_mask = _mm_movemask_epi8(_mm_cmpgt_epi8(v_20, chunk)) as u32;
            if delim_mask != 0 {
                let d = delim_mask.trailing_zeros();
                lt_20_mask &= (1u32 << d).wrapping_sub(1);
            }
            if lt_20_mask != 0 {
                let allowed = _mm_or_si128(
                    _mm_cmpeq_epi8(chunk, v_tab),
                    _mm_or_si128(_mm_cmpeq_epi8(chunk, v_lf), eq_cr),
                );
                let bad_mask = lt_20_mask & !(_mm_movemask_epi8(allowed) as u32);
                if bad_mask != 0 {
                    needs_validation = true;
                }
            }
        }

        if delim_mask != 0 {
            return (pos + delim_mask.trailing_zeros() as usize, needs_validation);
        }
        pos += 16;
    }

    let (tail_advance, tail_flag) = scan_content_scalar(&data[pos..]);
    (pos + tail_advance, needs_validation || tail_flag)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_content_avx2(data: &[u8]) -> (usize, bool) {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let mut needs_validation = false;

    let v_lt = _mm256_set1_epi8(b'<' as i8);
    let v_amp = _mm256_set1_epi8(b'&' as i8);
    let v_cr = _mm256_set1_epi8(b'\r' as i8);
    let v_rsq = _mm256_set1_epi8(b']' as i8);
    let v_20 = _mm256_set1_epi8(0x20);
    let v_tab = _mm256_set1_epi8(0x09);
    let v_lf = _mm256_set1_epi8(0x0A);

    while pos + 32 <= data.len() {
        let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);

        let eq_cr = _mm256_cmpeq_epi8(chunk, v_cr);
        let delimiters = _mm256_or_si256(
            _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, v_lt),
                _mm256_cmpeq_epi8(chunk, v_amp),
            ),
            _mm256_or_si256(eq_cr, _mm256_cmpeq_epi8(chunk, v_rsq)),
        );
        let delim_mask = _mm256_movemask_epi8(delimiters) as u32;

        if !needs_validation {
            let mut lt_20_mask = _mm256_movemask_epi8(_mm256_cmpgt_epi8(v_20, chunk)) as u32;
            if delim_mask != 0 {
                let d = delim_mask.trailing_zeros();
                lt_20_mask &= (1u32 << d).wrapping_sub(1);
            }
            if lt_20_mask != 0 {
                let allowed = _mm256_or_si256(
                    _mm256_cmpeq_epi8(chunk, v_tab),
                    _mm256_or_si256(_mm256_cmpeq_epi8(chunk, v_lf), eq_cr),
                );
                let bad_mask = lt_20_mask & !(_mm256_movemask_epi8(allowed) as u32);
                if bad_mask != 0 {
                    needs_validation = true;
                }
            }
        }

        if delim_mask != 0 {
            return (pos + delim_mask.trailing_zeros() as usize, needs_validation);
        }
        pos += 32;
    }

    let (tail_advance, tail_flag) = scan_content_sse2(&data[pos..]);
    (pos + tail_advance, needs_validation || tail_flag)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_attr_sse2(data: &[u8], quote: u8) -> (usize, bool) {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let mut needs_validation = false;

    let v_amp = _mm_set1_epi8(b'&' as i8);
    let v_lt = _mm_set1_epi8(b'<' as i8);
    let v_quote = _mm_set1_epi8(quote as i8);

    let v_20 = _mm_set1_epi8(0x20);
    let v_tab = _mm_set1_epi8(0x09);
    let v_lf = _mm_set1_epi8(0x0A);
    let v_cr = _mm_set1_epi8(0x0D);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);

        let delimiters = _mm_or_si128(
            _mm_cmpeq_epi8(chunk, v_quote),
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_amp), _mm_cmpeq_epi8(chunk, v_lt)),
        );
        let delim_mask = _mm_movemask_epi8(delimiters) as u32;

        if !needs_validation {
            let mut lt_20_mask = _mm_movemask_epi8(_mm_cmpgt_epi8(v_20, chunk)) as u32;
            if delim_mask != 0 {
                let d = delim_mask.trailing_zeros();
                lt_20_mask &= (1u32 << d).wrapping_sub(1);
            }
            if lt_20_mask != 0 {
                let allowed = _mm_or_si128(
                    _mm_cmpeq_epi8(chunk, v_tab),
                    _mm_or_si128(_mm_cmpeq_epi8(chunk, v_lf), _mm_cmpeq_epi8(chunk, v_cr)),
                );
                let bad_mask = lt_20_mask & !(_mm_movemask_epi8(allowed) as u32);
                if bad_mask != 0 {
                    needs_validation = true;
                }
            }
        }

        if delim_mask != 0 {
            return (pos + delim_mask.trailing_zeros() as usize, needs_validation);
        }
        pos += 16;
    }

    let (tail_advance, tail_flag) = scan_attr_scalar(&data[pos..], quote);
    (pos + tail_advance, needs_validation || tail_flag)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_attr_avx2(data: &[u8], quote: u8) -> (usize, bool) {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let mut needs_validation = false;

    let v_amp = _mm256_set1_epi8(b'&' as i8);
    let v_lt = _mm256_set1_epi8(b'<' as i8);
    let v_quote = _mm256_set1_epi8(quote as i8);
    let v_20 = _mm256_set1_epi8(0x20);
    let v_tab = _mm256_set1_epi8(0x09);
    let v_lf = _mm256_set1_epi8(0x0A);
    let v_cr = _mm256_set1_epi8(0x0D);

    while pos + 32 <= data.len() {
        let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);

        let delimiters = _mm256_or_si256(
            _mm256_cmpeq_epi8(chunk, v_quote),
            _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, v_amp),
                _mm256_cmpeq_epi8(chunk, v_lt),
            ),
        );
        let delim_mask = _mm256_movemask_epi8(delimiters) as u32;

        if !needs_validation {
            let mut lt_20_mask = _mm256_movemask_epi8(_mm256_cmpgt_epi8(v_20, chunk)) as u32;
            if delim_mask != 0 {
                let d = delim_mask.trailing_zeros();
                lt_20_mask &= (1u32 << d).wrapping_sub(1);
            }
            if lt_20_mask != 0 {
                let allowed = _mm256_or_si256(
                    _mm256_cmpeq_epi8(chunk, v_tab),
                    _mm256_or_si256(
                        _mm256_cmpeq_epi8(chunk, v_lf),
                        _mm256_cmpeq_epi8(chunk, v_cr),
                    ),
                );
                let bad_mask = lt_20_mask & !(_mm256_movemask_epi8(allowed) as u32);
                if bad_mask != 0 {
                    needs_validation = true;
                }
            }
        }

        if delim_mask != 0 {
            return (pos + delim_mask.trailing_zeros() as usize, needs_validation);
        }
        pos += 32;
    }

    let (tail_advance, tail_flag) = scan_attr_sse2(&data[pos..], quote);
    (pos + tail_advance, needs_validation || tail_flag)
}

#[inline]
fn scan_attr_clean_scalar(data: &[u8], quote: u8) -> Option<usize> {
    let mut pos = 0;
    while pos < data.len() {
        let b = data[pos];
        if b == quote {
            return Some(pos);
        }
        if b == b'&' || b == b'<' || !(0x20..0x80).contains(&b) {
            return None;
        }
        pos += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_attr_clean_sse2(data: &[u8], quote: u8) -> Option<usize> {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_quote = _mm_set1_epi8(quote as i8);
    let v_amp = _mm_set1_epi8(b'&' as i8);
    let v_lt = _mm_set1_epi8(b'<' as i8);
    let v_20 = _mm_set1_epi8(0x20);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let eq_quote = _mm_cmpeq_epi8(chunk, v_quote);
        let any_stop = _mm_or_si128(
            _mm_or_si128(eq_quote, _mm_cmpeq_epi8(chunk, v_amp)),
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_lt), _mm_cmpgt_epi8(v_20, chunk)),
        );
        let stop_mask = _mm_movemask_epi8(any_stop) as u32;
        if stop_mask != 0 {
            let d = stop_mask.trailing_zeros();
            let q_mask = _mm_movemask_epi8(eq_quote) as u32;
            if (q_mask & (1u32 << d)) != 0 {
                return Some(pos + d as usize);
            }
            return None;
        }
        pos += 16;
    }
    scan_attr_clean_scalar(&data[pos..], quote).map(|t| pos + t)
}

#[cfg(target_arch = "x86_64")]
#[cold]
#[inline(never)]
#[target_feature(enable = "sse2")]
unsafe fn scan_attr_clean_sse2_cold(data: &[u8], quote: u8) -> Option<usize> {
    scan_attr_clean_sse2(data, quote)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
pub(crate) unsafe fn scan_attr_clean_avx2(data: &[u8], quote: u8) -> Option<usize> {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_quote = _mm256_set1_epi8(quote as i8);
    let v_amp = _mm256_set1_epi8(b'&' as i8);
    let v_lt = _mm256_set1_epi8(b'<' as i8);
    let v_20 = _mm256_set1_epi8(0x20);

    while pos + 32 <= data.len() {
        let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);
        let eq_quote = _mm256_cmpeq_epi8(chunk, v_quote);
        let any_stop = _mm256_or_si256(
            _mm256_or_si256(eq_quote, _mm256_cmpeq_epi8(chunk, v_amp)),
            _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, v_lt),
                _mm256_cmpgt_epi8(v_20, chunk),
            ),
        );
        let stop_mask = _mm256_movemask_epi8(any_stop) as u32;
        if stop_mask != 0 {
            let d = stop_mask.trailing_zeros();
            let q_mask = _mm256_movemask_epi8(eq_quote) as u32;
            if (q_mask & (1u32 << d)) != 0 {
                return Some(pos + d as usize);
            }
            return None;
        }
        pos += 32;
    }
    scan_attr_clean_sse2_cold(&data[pos..], quote).map(|t| pos + t)
}

#[inline]
fn scan_content_clean_scalar(data: &[u8]) -> (usize, bool) {
    let mut pos = 0;
    while pos < data.len() {
        let b = data[pos];
        if b == b'<' {
            return (pos, true);
        }
        if b == b'&' || b == b']' || b >= 0x80 || (b < 0x20 && b != 0x09 && b != 0x0A) {
            return (pos, false);
        }
        pos += 1;
    }
    (pos, false)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_content_clean_sse2(data: &[u8]) -> (usize, bool) {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_lt = _mm_set1_epi8(b'<' as i8);
    let v_amp = _mm_set1_epi8(b'&' as i8);
    let v_rsq = _mm_set1_epi8(b']' as i8);
    let v_20 = _mm_set1_epi8(0x20);
    let v_tab = _mm_set1_epi8(0x09);
    let v_lf = _mm_set1_epi8(0x0A);

    while pos + 16 <= data.len() {
        let chunk = _mm_loadu_si128(data.as_ptr().add(pos) as *const __m128i);
        let eq_lt = _mm_cmpeq_epi8(chunk, v_lt);
        let lt_20 = _mm_cmpgt_epi8(v_20, chunk);
        let allowed = _mm_or_si128(_mm_cmpeq_epi8(chunk, v_tab), _mm_cmpeq_epi8(chunk, v_lf));
        // Catches '\r', illegal controls, AND non-ASCII (>= 0x80) in one go!
        let bad_ctrl = _mm_andnot_si128(allowed, lt_20);
        let any_stop = _mm_or_si128(
            _mm_or_si128(eq_lt, _mm_cmpeq_epi8(chunk, v_amp)),
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_rsq), bad_ctrl),
        );
        let stop_mask = _mm_movemask_epi8(any_stop) as u32;
        if stop_mask != 0 {
            let d = stop_mask.trailing_zeros();
            let lt_mask = _mm_movemask_epi8(eq_lt) as u32;
            return (pos + d as usize, (lt_mask & (1u32 << d)) != 0);
        }
        pos += 16;
    }
    let (t, ok) = scan_content_clean_scalar(&data[pos..]);
    (pos + t, ok)
}

#[cfg(target_arch = "x86_64")]
#[cold]
#[inline(never)]
#[target_feature(enable = "sse2")]
unsafe fn scan_content_clean_sse2_cold(data: &[u8]) -> (usize, bool) {
    scan_content_clean_sse2(data)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
pub(crate) unsafe fn scan_content_clean_avx2(data: &[u8]) -> (usize, bool) {
    use std::arch::x86_64::*;

    let mut pos = 0;
    let v_lt = _mm256_set1_epi8(b'<' as i8);
    let v_amp = _mm256_set1_epi8(b'&' as i8);
    let v_rsq = _mm256_set1_epi8(b']' as i8);
    let v_20 = _mm256_set1_epi8(0x20);
    let v_tab = _mm256_set1_epi8(0x09);
    let v_lf = _mm256_set1_epi8(0x0A);

    while pos + 32 <= data.len() {
        let chunk = _mm256_loadu_si256(data.as_ptr().add(pos) as *const __m256i);
        let eq_lt = _mm256_cmpeq_epi8(chunk, v_lt);
        let lt_20 = _mm256_cmpgt_epi8(v_20, chunk);
        let allowed = _mm256_or_si256(
            _mm256_cmpeq_epi8(chunk, v_tab),
            _mm256_cmpeq_epi8(chunk, v_lf),
        );
        let bad_ctrl = _mm256_andnot_si256(allowed, lt_20);
        let any_stop = _mm256_or_si256(
            _mm256_or_si256(eq_lt, _mm256_cmpeq_epi8(chunk, v_amp)),
            _mm256_or_si256(_mm256_cmpeq_epi8(chunk, v_rsq), bad_ctrl),
        );
        let stop_mask = _mm256_movemask_epi8(any_stop) as u32;
        if stop_mask != 0 {
            let d = stop_mask.trailing_zeros();
            let lt_mask = _mm256_movemask_epi8(eq_lt) as u32;
            return (pos + d as usize, (lt_mask & (1u32 << d)) != 0);
        }
        pos += 32;
    }
    let (t, ok) = scan_content_clean_sse2_cold(&data[pos..]);
    (pos + t, ok)
}

// ---------------------------------------------------------------------------
// Scalar fallback (used for SIMD tail bytes and non-x86_64 delimiter scans)
// ---------------------------------------------------------------------------

fn scan_content_scalar(data: &[u8]) -> (usize, bool) {
    let mut pos = 0;
    let mut needs_validation = false;
    while pos < data.len() {
        let b = data[pos];
        if b == b'<' || b == b'&' || b == b'\r' || b == b']' {
            break;
        }
        if b >= 0x80 || (b < 0x20 && b != 0x09 && b != 0x0A) {
            needs_validation = true;
        }
        pos += 1;
    }
    (pos, needs_validation)
}

fn scan_attr_scalar(data: &[u8], quote: u8) -> (usize, bool) {
    let mut pos = 0;
    let mut needs_validation = false;
    while pos < data.len() {
        let b = data[pos];
        if b == quote || b == b'&' || b == b'<' {
            break;
        }
        if b >= 0x80 || (b < 0x20 && b != 0x09 && b != 0x0A && b != 0x0D) {
            needs_validation = true;
        }
        pos += 1;
    }
    (pos, needs_validation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_stops_at_lt() {
        let data = b"hello<world";
        let (pos, flag) = scan_content_delimiters(data);
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn content_stops_at_amp() {
        let data = b"hello&world";
        let (pos, flag) = scan_content_delimiters(data);
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn content_stops_at_cr() {
        let data = b"hello\rworld";
        let (pos, flag) = scan_content_delimiters(data);
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn content_stops_at_bracket() {
        let data = b"hello]world";
        let (pos, flag) = scan_content_delimiters(data);
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn content_scans_full_ascii() {
        let data = b"hello world 12345";
        let (pos, flag) = scan_content_delimiters(data);
        assert_eq!(pos, data.len());
        assert!(!flag);
    }

    #[test]
    fn content_detects_non_ascii() {
        let data = "hello wörld<".as_bytes();
        let (pos, flag) = scan_content_delimiters(data);
        // 'ö' is 2 bytes in UTF-8, so "hello wörld" = 12 bytes, then '<' at byte 12
        assert_eq!(pos, 12);
        assert!(flag);
    }

    #[test]
    fn content_detects_control_char() {
        // "hello" (5) + \x01 (1) + "world" (5) + "<" (1) = 12 bytes; '<' at index 11
        let data = b"hello\x01world<";
        let (pos, flag) = scan_content_delimiters(data);
        assert_eq!(pos, 11);
        assert!(flag);
    }

    #[test]
    fn content_allows_tab_and_lf() {
        let data = b"hello\tworld\n<";
        let (pos, flag) = scan_content_delimiters(data);
        assert_eq!(pos, 12);
        assert!(!flag);
    }

    #[test]
    fn content_empty_input() {
        let (pos, flag) = scan_content_delimiters(b"");
        assert_eq!(pos, 0);
        assert!(!flag);
    }

    #[test]
    fn content_long_text_with_delimiter() {
        // 32 clean bytes then a delimiter — exercises SIMD + tail
        let mut data = vec![b'a'; 32];
        data.push(b'<');
        let (pos, flag) = scan_content_delimiters(&data);
        assert_eq!(pos, 32);
        assert!(!flag);
    }

    #[test]
    fn content_long_text_no_delimiter() {
        let data = vec![b'x'; 100];
        let (pos, flag) = scan_content_delimiters(&data);
        assert_eq!(pos, 100);
        assert!(!flag);
    }

    #[test]
    fn attr_stops_at_double_quote() {
        let data = b"hello\"world";
        let (pos, flag) = scan_attr_delimiters(data, b'"');
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn attr_stops_at_single_quote() {
        let data = b"hello'world";
        let (pos, flag) = scan_attr_delimiters(data, b'\'');
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn attr_stops_at_amp() {
        let data = b"hello&world";
        let (pos, flag) = scan_attr_delimiters(data, b'"');
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn attr_stops_at_lt() {
        let data = b"hello<world";
        let (pos, flag) = scan_attr_delimiters(data, b'"');
        assert_eq!(pos, 5);
        assert!(!flag);
    }

    #[test]
    fn attr_allows_cr_without_flagging() {
        // CR is not a stop byte for attr scan, and is allowed whitespace
        let data = b"hello\rworld\"";
        let (pos, flag) = scan_attr_delimiters(data, b'"');
        assert_eq!(pos, 11);
        assert!(!flag);
    }

    #[test]
    fn attr_detects_non_ascii() {
        let data = "héllo\"".as_bytes();
        let (pos, flag) = scan_attr_delimiters(data, b'"');
        // 'é' is 2 bytes, so "héllo" = 6 bytes
        assert_eq!(pos, 6);
        assert!(flag);
    }

    #[test]
    fn attr_detects_control_char() {
        let data = b"hel\x02lo\"";
        let (pos, flag) = scan_attr_delimiters(data, b'"');
        assert_eq!(pos, 6);
        assert!(flag);
    }

    #[test]
    fn attr_long_text() {
        let mut data = vec![b'z'; 50];
        data.push(b'"');
        let (pos, flag) = scan_attr_delimiters(&data, b'"');
        assert_eq!(pos, 50);
        assert!(!flag);
    }

    #[test]
    fn ncname_continuation_stops_and_lengths() {
        // Full leading run of valid continuation chars.
        assert_eq!(scan_ncname_continuation(b"abc-1.2_z"), 9);
        // Stops at the first invalid ASCII byte.
        assert_eq!(scan_ncname_continuation(b"abc def"), 3);
        assert_eq!(scan_ncname_continuation(b"ab:cd"), 2);
        // Stops at a non-ASCII byte (caller falls through to Unicode).
        assert_eq!(scan_ncname_continuation("ab\u{e9}".as_bytes()), 2);
        // Empty / immediate stop.
        assert_eq!(scan_ncname_continuation(b""), 0);
        assert_eq!(scan_ncname_continuation(b" x"), 0);
        // Length spanning the SIMD chunk boundary + tail.
        assert_eq!(scan_ncname_continuation(b"aaaaaaaaaaaaaaaaaa"), 18);
        assert_eq!(scan_ncname_continuation(b"aaaaaaaaaaaaaaaaa/"), 17);
    }

    #[test]
    fn name_continuation_allows_colon() {
        // Parser XML Names allow ':'; serializer NCNames intentionally do not.
        assert_eq!(scan_name_continuation(b"abc:def-1.2_z"), 13);
        assert_eq!(scan_ncname_continuation(b"abc:def-1.2_z"), 3);
        assert_eq!(scan_name_continuation(b"abc def"), 3);
        assert_eq!(scan_name_continuation("abc\u{e9}".as_bytes()), 3);
        assert_eq!(scan_name_continuation(b"aaaaaaaaaaaaaaaaaa"), 18);
        assert_eq!(scan_name_continuation(b"aaaaaaaaaaaaaaaaa/"), 17);
    }

    #[test]
    fn ncname_continuation_sse2_matches_scalar() {
        // Differential spot-check (the exhaustive check lives in the fuzz
        // harness fuzz_simd_differential): every stop byte at every position
        // across the 16-byte SIMD boundary must agree with the scalar scan.
        for len in 0..40usize {
            for p in 0..len {
                for &sp in &[b' ', b':', b'/', 0x00u8, 0x80u8, 0xFFu8] {
                    let mut d = vec![b'a'; len];
                    d[p] = sp;
                    assert_eq!(
                        scan_ncname_continuation(&d),
                        scan_name_like_continuation_scalar::<false>(&d),
                        "len={len} pos={p} byte={sp:#04x}"
                    );
                }
            }
        }
    }

    #[test]
    fn name_continuation_sse2_matches_scalar() {
        for len in 0..40usize {
            for p in 0..len {
                for &sp in &[b' ', b'/', 0x00u8, 0x80u8, 0xFFu8] {
                    let mut d = vec![b'a'; len];
                    d[p] = sp;
                    assert_eq!(
                        scan_name_continuation(&d),
                        scan_name_like_continuation_scalar::<true>(&d),
                        "len={len} pos={p} byte={sp:#04x}"
                    );
                }
            }
        }
    }

    #[test]
    fn find_byte_matches_scalar() {
        for len in 0..40usize {
            for p in 0..=len {
                let mut d = vec![b'a'; len];
                if p < len {
                    d[p] = b';';
                }
                assert_eq!(
                    find_byte(&d, b';'),
                    find_byte_scalar(&d, b';'),
                    "len={len} pos={p}"
                );
            }
        }
    }

    #[test]
    fn content_flag_matches_scalar_when_delim_precedes_invalid() {
        // Regression: a delimiter at lane 0 followed by an invalid byte within
        // the same 16-byte SIMD chunk must NOT set needs_validation — the
        // returned run is empty, and the scalar reference stops at the
        // delimiter with the flag clear. The SSE2 path previously over-reported
        // here (returned (0, true) vs scalar (0, false)).
        let mut data = vec![b'<', 0xC3];
        data.resize(16, b'a'); // delimiter, invalid byte, then clean fill
        assert_eq!(scan_content_delimiters(&data), (0, false));

        // Non-empty run followed by a delimiter then an invalid byte, all in one
        // chunk: the run "aa" is clean, so the flag stays false.
        let mut data2 = vec![b'a', b'a', b'<', 0xC3];
        data2.resize(16, b'a');
        assert_eq!(scan_content_delimiters(&data2), (2, false));

        // Same shape for attribute scanning (quote at lane 0).
        let mut adata = vec![b'"', 0xC3];
        adata.resize(16, b'a');
        assert_eq!(scan_attr_delimiters(&adata, b'"'), (0, false));
    }

    #[test]
    fn exhaustive_byte_classification_matches_scalar() {
        // Test every single byte value 0x00..=0xFF at multiple offsets across
        // 16-byte (SSE2/SSSE3) and 32-byte (AVX2) chunk boundaries.
        for b in 0u8..=255u8 {
            for pos in [0usize, 1, 7, 15, 16, 31, 32] {
                let mut buf = vec![b'a'; pos + 40];
                buf[pos] = b;

                assert_eq!(
                    scan_content_delimiters(&buf),
                    scan_content_scalar(&buf),
                    "content b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_attr_delimiters(&buf, b'"'),
                    scan_attr_scalar(&buf, b'"'),
                    "attr \" b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_attr_delimiters(&buf, b'\''),
                    scan_attr_scalar(&buf, b'\''),
                    "attr ' b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_name_continuation(&buf),
                    scan_name_like_continuation_scalar::<true>(&buf),
                    "name b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_ncname_continuation(&buf),
                    scan_name_like_continuation_scalar::<false>(&buf),
                    "ncname b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_name_continuation_and_colon(&buf),
                    scan_name_and_colon_scalar(&buf),
                    "name_and_colon b={b:#04x} pos={pos}"
                );
                {
                    let (slen, scolon) = scan_name_and_colon_scalar(&buf);
                    let expected_flag = if slen < buf.len() && buf[slen] >= 0x80 {
                        NAME_STOP_NON_ASCII
                    } else {
                        0
                    };
                    let expected_c = if scolon == usize::MAX {
                        !NAME_STOP_NON_ASCII
                    } else {
                        scolon
                    };
                    assert_eq!(
                        scan_name_continuation_and_colon_flagged(&buf),
                        (slen, expected_c | expected_flag),
                        "name_and_colon_flagged b={b:#04x} pos={pos}"
                    );
                }
                assert_eq!(
                    scan_attr_clean(&buf, b'"'),
                    scan_attr_clean_scalar(&buf, b'"'),
                    "attr_clean \" b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_attr_clean(&buf, b'\''),
                    scan_attr_clean_scalar(&buf, b'\''),
                    "attr_clean ' b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_content_clean(&buf),
                    scan_content_clean_scalar(&buf),
                    "content_clean b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_c14n_text_clean(&buf),
                    scan_c14n_text_scalar(&buf),
                    "c14n_text_clean b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_c14n_attr_clean(&buf, b'"'),
                    scan_c14n_attr_scalar(&buf, b'"'),
                    "c14n_attr_clean \" b={b:#04x} pos={pos}"
                );
                assert_eq!(
                    scan_c14n_attr_clean(&buf, b'\''),
                    scan_c14n_attr_scalar(&buf, b'\''),
                    "c14n_attr_clean ' b={b:#04x} pos={pos}"
                );
                #[cfg(target_arch = "x86_64")]
                unsafe {
                    assert_eq!(
                        scan_content_sse2(&buf),
                        scan_content_scalar(&buf),
                        "content_sse2 b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_content_clean_sse2(&buf),
                        scan_content_clean_scalar(&buf),
                        "content_clean_sse2 b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_attr_sse2(&buf, b'"'),
                        scan_attr_scalar(&buf, b'"'),
                        "attr_sse2 b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_attr_clean_sse2(&buf, b'"'),
                        scan_attr_clean_scalar(&buf, b'"'),
                        "attr_clean_sse2 b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_c14n_text_sse2(&buf),
                        scan_c14n_text_scalar(&buf),
                        "c14n_text_sse2 b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_c14n_attr_sse2(&buf, b'"'),
                        scan_c14n_attr_scalar(&buf, b'"'),
                        "c14n_attr_sse2 \" b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_c14n_attr_sse2(&buf, b'\''),
                        scan_c14n_attr_scalar(&buf, b'\''),
                        "c14n_attr_sse2 ' b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_name_like_continuation_sse2::<true>(&buf),
                        scan_name_like_continuation_scalar::<true>(&buf),
                        "name_sse2 b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_name_like_continuation_sse2::<false>(&buf),
                        scan_name_like_continuation_scalar::<false>(&buf),
                        "ncname_sse2 b={b:#04x} pos={pos}"
                    );
                    assert_eq!(
                        scan_name_and_colon_sse2(&buf),
                        scan_name_and_colon_scalar(&buf),
                        "name_colon_sse2 b={b:#04x} pos={pos}"
                    );
                    if std::arch::is_x86_feature_detected!("ssse3") {
                        assert_eq!(
                            scan_name_like_continuation_ssse3::<true>(&buf),
                            scan_name_like_continuation_scalar::<true>(&buf),
                            "name_ssse3 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_name_like_continuation_ssse3::<false>(&buf),
                            scan_name_like_continuation_scalar::<false>(&buf),
                            "ncname_ssse3 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_name_and_colon_ssse3(&buf),
                            scan_name_and_colon_scalar(&buf),
                            "name_colon_ssse3 b={b:#04x} pos={pos}"
                        );
                        let (slen, scolon) = scan_name_and_colon_scalar(&buf);
                        let expected_flag = if slen < buf.len() && buf[slen] >= 0x80 {
                            NAME_STOP_NON_ASCII
                        } else {
                            0
                        };
                        let expected_c = if scolon == usize::MAX {
                            !NAME_STOP_NON_ASCII
                        } else {
                            scolon
                        };
                        assert_eq!(
                            scan_name_and_colon_ssse3_flagged(&buf),
                            (slen, expected_c | expected_flag),
                            "name_colon_ssse3_flagged b={b:#04x} pos={pos}"
                        );
                    }
                    if std::arch::is_x86_feature_detected!("avx2") {
                        assert_eq!(
                            scan_content_avx2(&buf),
                            scan_content_scalar(&buf),
                            "content_avx2 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_content_clean_avx2(&buf),
                            scan_content_clean_scalar(&buf),
                            "content_clean_avx2 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_attr_avx2(&buf, b'"'),
                            scan_attr_scalar(&buf, b'"'),
                            "attr_avx2 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_attr_clean_avx2(&buf, b'"'),
                            scan_attr_clean_scalar(&buf, b'"'),
                            "attr_clean_avx2 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_name_and_colon_avx2(&buf),
                            scan_name_and_colon_scalar(&buf),
                            "name_colon_avx2 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_c14n_text_avx2(&buf),
                            scan_c14n_text_scalar(&buf),
                            "c14n_text_avx2 b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_c14n_attr_avx2(&buf, b'"'),
                            scan_c14n_attr_scalar(&buf, b'"'),
                            "c14n_attr_avx2 \" b={b:#04x} pos={pos}"
                        );
                        assert_eq!(
                            scan_c14n_attr_avx2(&buf, b'\''),
                            scan_c14n_attr_scalar(&buf, b'\''),
                            "c14n_attr_avx2 ' b={b:#04x} pos={pos}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn c14n_scanners_match_scalar_across_lengths_boundaries_and_quotes() {
        #[cfg(target_arch = "x86_64")]
        let has_avx2 = std::arch::is_x86_feature_detected!("avx2");

        // 1) Sweep lengths 0..=72 (covering <16, 16..32, 32..48, 48..64, >64
        //    vector/tail transitions) with every stop byte at every offset.
        for len in 0..=72usize {
            let clean = vec![b'a'; len];
            assert_eq!(scan_c14n_text_clean(&clean), len);
            assert_eq!(scan_c14n_attr_clean(&clean, b'"'), len);
            #[cfg(target_arch = "x86_64")]
            unsafe {
                assert_eq!(scan_c14n_text_sse2(&clean), len);
                assert_eq!(scan_c14n_attr_sse2(&clean, b'"'), len);
                if has_avx2 {
                    assert_eq!(scan_c14n_text_avx2(&clean), len);
                    assert_eq!(scan_c14n_attr_avx2(&clean, b'"'), len);
                }
            }

            for pos in 0..len {
                for &stop in &[
                    b'<', b'>', b'&', b'\r', b'\n', b'\t', b'"', 0x00, 0x80, 0xFF,
                ] {
                    let mut buf = vec![b'a'; len];
                    buf[pos] = stop;
                    let t_scalar = scan_c14n_text_scalar(&buf);
                    assert_eq!(
                        scan_c14n_text_clean(&buf),
                        t_scalar,
                        "c14n_text len={len} pos={pos} stop={stop:#04x}"
                    );
                    let a_scalar = scan_c14n_attr_scalar(&buf, b'"');
                    assert_eq!(
                        scan_c14n_attr_clean(&buf, b'"'),
                        a_scalar,
                        "c14n_attr len={len} pos={pos} stop={stop:#04x}"
                    );
                    #[cfg(target_arch = "x86_64")]
                    unsafe {
                        assert_eq!(
                            scan_c14n_text_sse2(&buf),
                            t_scalar,
                            "c14n_text_sse2 len={len} pos={pos} stop={stop:#04x}"
                        );
                        assert_eq!(
                            scan_c14n_attr_sse2(&buf, b'"'),
                            a_scalar,
                            "c14n_attr_sse2 len={len} pos={pos} stop={stop:#04x}"
                        );
                        if has_avx2 {
                            assert_eq!(
                                scan_c14n_text_avx2(&buf),
                                t_scalar,
                                "c14n_text_avx2 len={len} pos={pos} stop={stop:#04x}"
                            );
                            assert_eq!(
                                scan_c14n_attr_avx2(&buf, b'"'),
                                a_scalar,
                                "c14n_attr_avx2 len={len} pos={pos} stop={stop:#04x}"
                            );
                        }
                    }
                }
            }
        }

        // 2) Sweep all 256 possible quote bytes across vector boundaries.
        for quote in 0u8..=255u8 {
            let fill = if quote == b'a' { b'b' } else { b'a' };
            for pos in [0usize, 1, 15, 16, 17, 31, 32, 33, 47, 48, 63, 64] {
                let mut buf = vec![fill; pos + 35];
                buf[pos] = quote;
                let expected = scan_c14n_attr_scalar(&buf, quote);
                assert_eq!(expected, pos);
                assert_eq!(
                    scan_c14n_attr_clean(&buf, quote),
                    expected,
                    "c14n_attr quote={quote:#04x} pos={pos}"
                );
                #[cfg(target_arch = "x86_64")]
                unsafe {
                    assert_eq!(
                        scan_c14n_attr_sse2(&buf, quote),
                        expected,
                        "c14n_attr_sse2 quote={quote:#04x} pos={pos}"
                    );
                    if has_avx2 {
                        assert_eq!(
                            scan_c14n_attr_avx2(&buf, quote),
                            expected,
                            "c14n_attr_avx2 quote={quote:#04x} pos={pos}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn block64_matches_scalar_all_bytes_and_boundaries() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }
        // Exhaustively test every byte 0x00..=0xFF across 64-byte boundaries
        for b in 0u8..=255u8 {
            for pos in [0usize, 1, 31, 63, 64, 65, 127, 128] {
                let mut buf = vec![b'a'; pos + 20];
                buf[pos] = b;
                unsafe {
                    let mut blk = Block64::EMPTY;
                    assert_eq!(
                        blk.scan_content_clean(&buf, 0),
                        scan_content_clean_scalar(&buf),
                        "block64 content b={b:#04x} pos={pos}"
                    );
                    blk = Block64::EMPTY;
                    assert_eq!(
                        blk.scan_attr_dquote_clean(&buf, 0),
                        scan_attr_clean_scalar(&buf, b'"'),
                        "block64 attr b={b:#04x} pos={pos}"
                    );
                    blk = Block64::EMPTY;
                    assert_eq!(
                        blk.scan_ncname_end(&buf, 0),
                        scan_name_like_continuation_scalar::<false>(&buf),
                        "block64 ncname b={b:#04x} pos={pos}"
                    );
                    blk = Block64::EMPTY;
                    let (sl, sc) = scan_name_and_colon_scalar(&buf);
                    let ec = if sc < u16::MAX as usize {
                        sc as u16
                    } else {
                        u16::MAX
                    };
                    assert_eq!(
                        blk.scan_name_and_colon_end(&buf, 0),
                        (sl, ec),
                        "block64 name_colon b={b:#04x} pos={pos}"
                    );
                }
            }
        }
    }

    #[test]
    fn name_and_colon_handles_multiple_and_trailing_colons() {
        for sample in [
            &b"saml:Assertion "[..],
            &b"ID=\"1\""[..],
            &b"foo bar:baz"[..],
            &b"a:b:c "[..],
            &b"aaaaaaaaaaaaaaaaa:bb "[..],
            &b"aaaaaaaaaaaaaaaaa:bb:cc "[..],
            &b":leading "[..],
            &b"trailing: "[..],
            &b"short"[..],
        ] {
            assert_eq!(
                scan_name_continuation_and_colon(sample),
                scan_name_and_colon_scalar(sample),
                "sample={:?}",
                std::str::from_utf8(sample)
            );
            let (slen, scolon) = scan_name_and_colon_scalar(sample);
            let expected_c = if scolon == usize::MAX {
                !NAME_STOP_NON_ASCII
            } else {
                scolon
            };
            let expected_flag = if slen < sample.len() && sample[slen] >= 0x80 {
                NAME_STOP_NON_ASCII
            } else {
                0
            };
            assert_eq!(
                scan_name_continuation_and_colon_flagged(sample),
                (slen, expected_c | expected_flag),
                "flagged sample={:?}",
                std::str::from_utf8(sample)
            );
        }
        // Also test non-ASCII stoppers across <16, 16..32, and >=32 lengths.
        for prefix_len in [0, 5, 15, 16, 24, 31, 32, 48] {
            let mut buf = vec![b'a'; prefix_len];
            if prefix_len >= 4 {
                buf[2] = b':';
            }
            buf.push(0xC3);
            buf.push(0xA9);
            let (slen, scolon) = scan_name_and_colon_scalar(&buf);
            let expected_c = if scolon == usize::MAX {
                !NAME_STOP_NON_ASCII
            } else {
                scolon
            };
            assert_eq!(
                scan_name_continuation_and_colon_flagged(&buf),
                (slen, expected_c | NAME_STOP_NON_ASCII),
                "non-ASCII stopper prefix_len={prefix_len}"
            );
        }
    }
}

/// Fuzz-only surface exposing both the scalar reference and the SSE2
/// implementations of every scanner (plus a direct handle on the serializer's
/// escaper), so the differential fuzz harnesses can assert the two paths agree.
/// Compiled only under `--features fuzzing`; never part of a normal or release
/// build. Child module → can reach the parent's private `scan_*_scalar`/`_sse2`.
#[cfg(feature = "fuzzing")]
pub mod fuzz_exports {
    /// Arch-dispatched entry points (what the parser actually calls). Wrapped
    /// rather than `pub use`d because the originals are `pub(crate)`.
    pub fn scan_content_delimiters(data: &[u8]) -> (usize, bool) {
        super::scan_content_delimiters(data)
    }
    pub fn scan_attr_delimiters(data: &[u8], quote: u8) -> (usize, bool) {
        super::scan_attr_delimiters(data, quote)
    }
    pub fn scan_escape_run(data: &[u8], is_attr: bool) -> usize {
        super::scan_escape_run(data, is_attr)
    }
    pub fn scan_c14n_text_clean(data: &[u8]) -> usize {
        super::scan_c14n_text_clean(data)
    }
    pub fn scan_c14n_attr_clean(data: &[u8], quote: u8) -> usize {
        super::scan_c14n_attr_clean(data, quote)
    }
    pub fn scan_ncname_continuation(data: &[u8]) -> usize {
        super::scan_ncname_continuation(data)
    }
    pub fn scan_name_continuation(data: &[u8]) -> usize {
        super::scan_name_continuation(data)
    }
    pub fn find_byte(data: &[u8], byte: u8) -> Option<usize> {
        super::find_byte(data, byte)
    }

    /// Scalar references — the ground truth, available on every architecture.
    pub fn scan_content_scalar(data: &[u8]) -> (usize, bool) {
        super::scan_content_scalar(data)
    }
    pub fn scan_attr_scalar(data: &[u8], quote: u8) -> (usize, bool) {
        super::scan_attr_scalar(data, quote)
    }
    pub fn scan_escape_scalar(data: &[u8], is_attr: bool) -> usize {
        super::scan_escape_scalar(data, is_attr)
    }
    pub fn scan_c14n_text_scalar(data: &[u8]) -> usize {
        super::scan_c14n_text_scalar(data)
    }
    pub fn scan_c14n_attr_scalar(data: &[u8], quote: u8) -> usize {
        super::scan_c14n_attr_scalar(data, quote)
    }
    pub fn scan_ncname_continuation_scalar(data: &[u8]) -> usize {
        super::scan_name_like_continuation_scalar::<false>(data)
    }
    pub fn scan_name_continuation_scalar(data: &[u8]) -> usize {
        super::scan_name_like_continuation_scalar::<true>(data)
    }
    pub fn find_byte_scalar(data: &[u8], byte: u8) -> Option<usize> {
        super::find_byte_scalar(data, byte)
    }

    /// SSE2 implementations (x86_64 only). Safe wrappers: SSE2 is guaranteed on
    /// x86_64, matching the SAFETY note at the real call sites.
    #[cfg(target_arch = "x86_64")]
    pub fn scan_content_sse2(data: &[u8]) -> (usize, bool) {
        unsafe { super::scan_content_sse2(data) }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_attr_sse2(data: &[u8], quote: u8) -> (usize, bool) {
        unsafe { super::scan_attr_sse2(data, quote) }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_escape_sse2(data: &[u8], is_attr: bool) -> usize {
        unsafe { super::scan_escape_sse2(data, is_attr) }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_c14n_text_sse2(data: &[u8]) -> usize {
        unsafe { super::scan_c14n_text_sse2(data) }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_c14n_attr_sse2(data: &[u8], quote: u8) -> usize {
        unsafe { super::scan_c14n_attr_sse2(data, quote) }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_c14n_text_avx2(data: &[u8]) -> Option<usize> {
        if std::arch::is_x86_feature_detected!("avx2") {
            Some(unsafe { super::scan_c14n_text_avx2(data) })
        } else {
            None
        }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_c14n_attr_avx2(data: &[u8], quote: u8) -> Option<usize> {
        if std::arch::is_x86_feature_detected!("avx2") {
            Some(unsafe { super::scan_c14n_attr_avx2(data, quote) })
        } else {
            None
        }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_ncname_continuation_sse2(data: &[u8]) -> usize {
        unsafe { super::scan_name_like_continuation_sse2::<false>(data) }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn scan_name_continuation_sse2(data: &[u8]) -> usize {
        unsafe { super::scan_name_like_continuation_sse2::<true>(data) }
    }
    #[cfg(target_arch = "x86_64")]
    pub fn find_byte_sse2(data: &[u8], byte: u8) -> Option<usize> {
        unsafe { super::find_byte_sse2(data, byte) }
    }

    /// Escape `s` through the real serializer escaper (`write_escaped_run_dyn`),
    /// returning the fragment. Lets the escape harness assert the output never
    /// contains an injectable byte, independent of the SSE2/scalar comparison.
    pub fn escape_to_string(s: &str, is_attr: bool) -> String {
        let mut out = String::new();
        let _ = crate::writer::write_escaped_run_dyn(&mut out, s, is_attr, false);
        out
    }
}
