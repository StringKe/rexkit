/// UTF-16 code unit offset <-> Rust UTF-8 byte offset conversion utilities.
///
/// macOS Accessibility APIs (`AXRangeForPosition`, `AXBoundsForRange`, `CFRange`)
/// operate on UTF-16 code units, where BMP characters (ASCII, CJK, etc.) take 1 unit
/// and supplementary-plane characters (e.g. Emoji) take 2 units (surrogate pairs).

/// Returns the length of `s` measured in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Converts a UTF-16 code unit offset into a valid UTF-8 byte offset within `s`.
///
/// - Offsets beyond the end of `s` are clamped to `s.len()`.
/// - Offsets landing on the trailing surrogate of a supplementary-plane character
///   floor to the start byte of that character so the result is always a valid
///   UTF-8 char boundary.
pub fn utf16_to_byte_offset(s: &str, utf16_offset: usize) -> usize {
    if utf16_offset == 0 {
        return 0;
    }
    let mut cur_u16 = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        let len_u16 = ch.len_utf16();
        if utf16_offset < cur_u16 + len_u16 {
            return byte_idx;
        }
        cur_u16 += len_u16;
        if utf16_offset == cur_u16 {
            return byte_idx + ch.len_utf8();
        }
    }
    s.len()
}

/// Converts a UTF-8 byte offset into a UTF-16 code unit offset within `s`.
///
/// - Offsets beyond `s.len()` are clamped to `utf16_len(s)`.
/// - Offsets landing inside a multi-byte UTF-8 sequence floor to the start of that character.
pub fn byte_to_utf16_offset(s: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(s.len());
    let mut cur_u16 = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if byte_idx >= clamped {
            break;
        }
        if byte_idx + ch.len_utf8() > clamped {
            break;
        }
        cur_u16 += ch.len_utf16();
    }
    cur_u16
}

/// Converts a UTF-8 byte span `(byte_start, byte_end)` into a UTF-16 `(start, len)` span
/// matching macOS `CFRange { location, length }`.
pub fn byte_span_to_utf16_span(s: &str, byte_start: usize, byte_end: usize) -> (usize, usize) {
    let start_u16 = byte_to_utf16_offset(s, byte_start);
    let end_u16 = byte_to_utf16_offset(s, byte_end);
    (start_u16, end_u16.saturating_sub(start_u16))
}
