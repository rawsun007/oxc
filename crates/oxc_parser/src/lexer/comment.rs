use oxc_ast::CommentKind;
use oxc_data_structures::branch_hints::cold_path;
use oxc_syntax::line_terminator::is_line_terminator;

use crate::{config::LexerConfig as Config, diagnostics};

use super::{Kind, Lexer};

// Irregular line breaks - '\u{2028}' (LS) and '\u{2029}' (PS)
const LS_OR_PS_FIRST: u8 = 0xE2;
const LS_BYTES_2_AND_3: [u8; 2] = [0x80, 0xA8];
const PS_BYTES_2_AND_3: [u8; 2] = [0x80, 0xA9];

/// Returns `true` if `bytes` starts with the 2nd and 3rd bytes of LS or PS.
#[inline]
fn starts_with_ls_or_ps_tail(bytes: &[u8]) -> bool {
    bytes.starts_with(&LS_BYTES_2_AND_3) || bytes.starts_with(&PS_BYTES_2_AND_3)
}

/// Returns `true` if `bytes`, which follow an `@`, start with `license` or `preserve`.
#[inline]
fn starts_with_legal_tag(bytes: &[u8]) -> bool {
    bytes.starts_with(b"license") || bytes.starts_with(b"preserve")
}

/// What a comment contains. The lexer finds this out while it looks for the end of the comment,
/// so that the comment is only read once.
struct CommentScan {
    /// Index of the end of the comment, or `None` if it continues to the end of the source.
    ///
    /// * Line comment: Index of the line break which ends the comment.
    /// * Block comment: Index of the closing `*/`.
    end: Option<usize>,
    /// `true` if the comment contains a line break. Not used for line comments.
    has_line_break: bool,
    /// `true` if the comment contains `@license` or `@preserve`.
    has_legal_tag: bool,
}

/// Find the end of a line comment. `bytes` is the source from the start of its content,
/// or from within the delimiter which opens it.
#[inline]
fn scan_line_comment(bytes: &[u8]) -> CommentScan {
    /// Handle a byte which may end the comment, or start a tag.
    /// Returns `true` if the byte at `index` is the start of the line break which ends the comment.
    #[inline]
    fn is_end(bytes: &[u8], index: usize, has_legal_tag: &mut bool) -> bool {
        let after = &bytes[index + 1..];
        match bytes[index] {
            b'\r' | b'\n' => true,
            b'@' => {
                *has_legal_tag = *has_legal_tag || starts_with_legal_tag(after);
                false
            }
            LS_OR_PS_FIRST => {
                // Could be first byte of LS/PS, or could be some other Unicode char.
                // Either way, Unicode is uncommon, so make this a cold branch.
                cold_path();
                starts_with_ls_or_ps_tail(after)
            }
            _ => false,
        }
    }

    let mut has_legal_tag = false;
    let (chunks, tail) = bytes.as_chunks::<CHUNK_LEN>();
    for (chunk_index, chunk) in chunks.iter().enumerate() {
        for index_in_chunk in find_bytes(chunk, [b'\r', b'\n', LS_OR_PS_FIRST, b'@']) {
            let index = chunk_index * CHUNK_LEN + index_in_chunk;
            if is_end(bytes, index, &mut has_legal_tag) {
                return CommentScan { end: Some(index), has_line_break: false, has_legal_tag };
            }
        }
    }

    // Fewer than `CHUNK_LEN` bytes remain before the end of the source
    for index in bytes.len() - tail.len()..bytes.len() {
        if is_end(bytes, index, &mut has_legal_tag) {
            return CommentScan { end: Some(index), has_line_break: false, has_legal_tag };
        }
    }

    CommentScan { end: None, has_line_break: false, has_legal_tag }
}

/// Find the end of a block comment. `bytes` is the source from after the opening `/*`.
#[inline]
fn scan_block_comment(bytes: &[u8]) -> CommentScan {
    /// Handle a byte which may end the comment, be a line break, or start a tag.
    /// Returns `true` if the byte at `index` is the `/` of the closing `*/`.
    #[inline]
    fn is_end(bytes: &[u8], index: usize, scan: &mut CommentScan) -> bool {
        match bytes[index] {
            // The `*` of the opening `/*` is before `bytes`, so `/` at index 0 is not the end
            b'/' => index > 0 && bytes[index - 1] == b'*',
            b'@' => {
                scan.has_legal_tag =
                    scan.has_legal_tag || starts_with_legal_tag(&bytes[index + 1..]);
                false
            }
            b'\r' | b'\n' => {
                scan.has_line_break = true;
                false
            }
            LS_OR_PS_FIRST => {
                // Could be first byte of LS/PS, or could be some other Unicode char.
                // Either way, Unicode is uncommon, so make this a cold branch.
                cold_path();
                scan.has_line_break =
                    scan.has_line_break || starts_with_ls_or_ps_tail(&bytes[index + 1..]);
                false
            }
            _ => false,
        }
    }

    let mut scan = CommentScan { end: None, has_line_break: false, has_legal_tag: false };
    let (chunks, tail) = bytes.as_chunks::<CHUNK_LEN>();
    for (chunk_index, chunk) in chunks.iter().enumerate() {
        // `*` starts every line of a JSDoc comment, whereas `/` is uncommon in comments,
        // so look for `/`, then check whether `*` precedes it.
        // Once the comment is known to contain a line break, there is no need to look for more.
        let matches = if scan.has_line_break {
            find_bytes(chunk, [b'/', b'@'])
        } else {
            find_bytes(chunk, [b'/', b'@', b'\r', b'\n', LS_OR_PS_FIRST])
        };
        for index_in_chunk in matches {
            let index = chunk_index * CHUNK_LEN + index_in_chunk;
            if is_end(bytes, index, &mut scan) {
                scan.end = Some(index - 1);
                return scan;
            }
        }
    }

    // Fewer than `CHUNK_LEN` bytes remain before the end of the source
    for index in bytes.len() - tail.len()..bytes.len() {
        if is_end(bytes, index, &mut scan) {
            scan.end = Some(index - 1);
            return scan;
        }
    }

    scan
}

impl<C: Config> Lexer<'_, C> {
    /// Section 12.4 Single Line Comment
    pub(super) fn skip_single_line_comment(&mut self, kind: CommentKind) -> Kind {
        let start = self.source.position();
        let bytes = self.source.remaining().as_bytes();
        let scan = scan_line_comment(bytes);
        let Some(index) = scan.end else {
            self.source.advance_to_end();
            self.trivia_builder.add_line_comment(
                self.token_start,
                self.offset(),
                kind,
                scan.has_legal_tag,
                self.source.whole(),
                &mut self.pending,
            );
            return Kind::Skip;
        };

        // SAFETY: `index` is the index of the line break which ends the comment,
        // so it is in bounds, and on a UTF-8 char boundary
        let end = unsafe { start.add(index) };
        self.trivia_builder.add_line_comment(
            self.token_start,
            self.source.offset_of(end),
            kind,
            scan.has_legal_tag,
            self.source.whole(),
            &mut self.pending,
        );
        // Consume the line break. `\r` and `\n` are 1 byte. LS and PS are 3 bytes.
        let line_break_len = if bytes[index] == LS_OR_PS_FIRST { 3 } else { 1 };
        // SAFETY: The whole of the line break is in bounds, and after it is a UTF-8 char boundary
        self.source.set_position(unsafe { end.add(line_break_len) });
        self.pending.set_is_on_new_line();
        Kind::Skip
    }

    /// Section 12.4 Multi Line Comment
    ///
    /// Position of source must be after the opening `/*`.
    pub(super) fn skip_multi_line_comment(&mut self) -> Kind {
        let start = self.source.position();
        let scan = scan_block_comment(self.source.remaining().as_bytes());

        // We need to identify if comment contains line breaks or not
        // (`CommentKind::SingleLineBlock` or `CommentKind::MultiLineBlock`),
        // even if `Token`'s `is_on_new_line` flag is already set.
        let kind = if scan.has_line_break {
            self.pending.set_is_on_new_line();
            CommentKind::MultiLineBlock
        } else {
            CommentKind::SingleLineBlock
        };

        let Some(index) = scan.end else {
            cold_path();
            self.source.advance_to_end();
            self.error(diagnostics::unterminated_multi_line_comment(self.unterminated_range()));
            return Kind::Eof;
        };

        // SAFETY: `index` is the index of the closing `*/`, so `index + 2` is in bounds,
        // and on a UTF-8 char boundary
        self.source.set_position(unsafe { start.add(index + 2) });
        self.trivia_builder.add_block_comment(
            self.token_start,
            self.offset(),
            kind,
            scan.has_legal_tag,
            self.source.whole(),
            &mut self.pending,
        );
        Kind::Skip
    }

    /// Section 12.5 Hashbang Comments.
    ///
    /// # SAFETY
    /// Next 2 bytes must be `#!`.
    pub(super) unsafe fn read_hashbang_comment(&mut self) -> Kind {
        debug_assert_eq!(self.peek_2_bytes(), Some([b'#', b'!']));

        // SAFETY: Caller guarantees next 2 bytes are `#!`
        unsafe {
            self.source.next_byte_unchecked();
            self.source.next_byte_unchecked();
        }

        while let Some(c) = self.peek_char() {
            if is_line_terminator(c) {
                break;
            }
            self.consume_char();
        }
        Kind::HashbangComment
    }
}

// ---------- Byte chunks ---------- //
//
// Find which bytes of a chunk of source are any of a few byte values.
//
// [`find_bytes`] checks all bytes of a chunk at once, so what it costs does not depend on what
// the chunk contains, or on how many byte values are searched for. Unlike a search for the first
// matching byte, it finds every match in the chunk, so code which wants to look at each
// of them does not start a new search after each one.
//
// 64-bit ARM and x86 compare 16 bytes at once, with the SIMD instructions which their targets
// enable by default (NEON and SSE2). Other platforms compare 8 bytes at once, using integer
// arithmetic.

/// Indexes of the bytes of a chunk which matched, in ascending order.
struct ByteMatches {
    /// One bit set for each byte which matched.
    /// The bit for byte `index` is one of the `1 << INDEX_SHIFT` bits from `index << INDEX_SHIFT`.
    mask: u64,
}

impl Iterator for ByteMatches {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.mask == 0 {
            return None;
        }
        let index = (self.mask.trailing_zeros() >> imp::INDEX_SHIFT) as usize;
        // Clear lowest bit
        self.mask &= self.mask - 1;
        Some(index)
    }
}

use imp::{CHUNK_LEN, find_bytes};

#[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
mod imp {
    use std::arch::aarch64::{
        vceqq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vorrq_u8, vreinterpret_u64_u8,
        vreinterpretq_u16_u8, vshrn_n_u16,
    };

    use super::ByteMatches;

    /// Number of bytes in a chunk.
    pub const CHUNK_LEN: usize = 16;

    pub const INDEX_SHIFT: u32 = 2;

    /// Find the bytes of `chunk` which are any of `needles`.
    #[inline]
    pub fn find_bytes<const N: usize>(chunk: &[u8; CHUNK_LEN], needles: [u8; N]) -> ByteMatches {
        // SAFETY: This module is only compiled if NEON is enabled, so the intrinsics are available.
        // `chunk` is 16 bytes, which is what `vld1q_u8` reads.
        let mask = unsafe {
            let bytes = vld1q_u8(chunk.as_ptr());
            let mut matches = vdupq_n_u8(0);
            for needle in needles {
                matches = vorrq_u8(matches, vceqq_u8(bytes, vdupq_n_u8(needle)));
            }
            // Each byte of `matches` is `0xFF` or 0. Narrow each to 4 bits, to fit them all
            // in a `u64`, then keep 1 bit of each.
            let nibbles = vshrn_n_u16::<4>(vreinterpretq_u16_u8(matches));
            vget_lane_u64::<0>(vreinterpret_u64_u8(nibbles)) & 0x1111_1111_1111_1111
        };
        ByteMatches { mask }
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod imp {
    use std::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
        _mm_setzero_si128,
    };

    use super::ByteMatches;

    /// Number of bytes in a chunk.
    pub const CHUNK_LEN: usize = 16;

    pub const INDEX_SHIFT: u32 = 0;

    /// Find the bytes of `chunk` which are any of `needles`.
    #[inline]
    pub fn find_bytes<const N: usize>(chunk: &[u8; CHUNK_LEN], needles: [u8; N]) -> ByteMatches {
        // SAFETY: This module is only compiled if SSE2 is enabled, so the intrinsics are available.
        // `chunk` is 16 bytes, which is what `_mm_loadu_si128` reads. It does not require
        // the pointer to be aligned.
        let mask = unsafe {
            #[expect(clippy::cast_ptr_alignment)]
            let bytes = _mm_loadu_si128(chunk.as_ptr().cast::<__m128i>());
            let mut matches = _mm_setzero_si128();
            for needle in needles {
                #[expect(clippy::cast_possible_wrap)]
                let needle = _mm_set1_epi8(needle as i8);
                matches = _mm_or_si128(matches, _mm_cmpeq_epi8(bytes, needle));
            }
            // Top bit of each byte of `matches`. The mask is 16 bits, so is not negative.
            #[expect(clippy::cast_sign_loss)]
            let mask = _mm_movemask_epi8(matches) as u32;
            mask
        };
        ByteMatches { mask: u64::from(mask) }
    }
}

#[cfg(not(any(
    all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"),
    all(target_arch = "x86_64", target_feature = "sse2"),
)))]
mod imp {
    use super::ByteMatches;

    /// Number of bytes in a chunk.
    pub const CHUNK_LEN: usize = 8;

    pub const INDEX_SHIFT: u32 = 3;

    /// The lower 7 bits of each byte of a chunk.
    const LOW_7_BITS: u64 = u64::from_ne_bytes([0x7F; CHUNK_LEN]);

    /// The top bit of each byte of a chunk.
    const TOP_BITS: u64 = u64::from_ne_bytes([0x80; CHUNK_LEN]);

    /// Find the bytes of `chunk` which are any of `needles`.
    #[inline]
    pub fn find_bytes<const N: usize>(chunk: &[u8; CHUNK_LEN], needles: [u8; N]) -> ByteMatches {
        // Little-endian, so that lower bits are for earlier bytes
        let bytes = u64::from_le_bytes(*chunk);
        // Top bit of each byte is set if that byte of `chunk` is none of `needles`
        let mut differs = TOP_BITS;
        for needle in needles {
            let diff = bytes ^ u64::from_ne_bytes([needle; CHUNK_LEN]);
            // Adding `0x7F` to the lower 7 bits of a byte sets its top bit if any of them is set,
            // and does not carry into the next byte
            differs &= ((diff & LOW_7_BITS) + LOW_7_BITS) | diff;
        }
        ByteMatches { mask: !differs & TOP_BITS }
    }
}

#[cfg(test)]
mod test {
    use super::{CHUNK_LEN, find_bytes};

    #[test]
    fn finds_all_matching_bytes() {
        let needles = [b'/', b'@', 0xE2, 0];
        // Bytes which differ from a needle by 1 bit, by the top bit, or which follow a match
        let others = [b'.', b'A', 0x62, 0x80, 0xFF, b'a'];
        let mut seed = 1u32;
        for _ in 0..2000 {
            let mut chunk = [0u8; CHUNK_LEN];
            for byte in &mut chunk {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let pick = (seed >> 24) as usize;
                *byte = if pick.is_multiple_of(3) {
                    needles[(pick / 3) % needles.len()]
                } else {
                    others[(pick / 3) % others.len()]
                };
            }
            let expected: Vec<usize> =
                (0..CHUNK_LEN).filter(|&index| needles.contains(&chunk[index])).collect();
            assert_eq!(find_bytes(&chunk, needles).collect::<Vec<_>>(), expected, "{chunk:?}");
            assert_eq!(find_bytes(&chunk, []).count(), 0);
        }
    }
}
