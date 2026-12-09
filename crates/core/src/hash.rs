#![allow(dead_code)]

use xxhash_rust::xxh3;
use xxhash_rust::xxh32::xxh32;

pub type ShortHash = u8;

/// 16-bit short hash (anchor v2): the LOW 16 bits of the same xxh32.
/// A v2 hash's low byte IS the v1 hash, so v1 anchors keep matching
/// exactly the lines they matched before, and v2 anchors are a strict
/// refinement (1/65536 collision per pair instead of 1/256).
pub type ShortHash16 = u16;

/// A line-content anchor hash in either wire format: the legacy 8-bit
/// form (`N:hh`, 2 hex) or the v2 16-bit form (`N:hhhh`, 4 hex).
/// `matches` compares at the anchor's own width, so a v1 anchor still
/// matches any line whose low byte agrees (old behavior), while a v2
/// anchor requires the full 16 bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct AnchorHash {
    pub value: u16,
    /// 8 (v1) or 16 (v2).
    pub bits: u8,
}

impl AnchorHash {
    pub fn v1(value: u8) -> Self {
        Self {
            value: value as u16,
            bits: 8,
        }
    }

    pub fn v2(value: u16) -> Self {
        Self { value, bits: 16 }
    }

    pub fn matches(&self, actual16: u16) -> bool {
        if self.bits == 16 {
            actual16 == self.value
        } else {
            (actual16 as u8) as u16 == self.value
        }
    }

    /// Render the anchor itself (`hh` for v1, `hhhh` for v2).
    pub fn render(&self) -> String {
        if self.bits == 16 {
            format_short_hash16(self.value)
        } else {
            format_short_hash(self.value as u8)
        }
    }

    /// Render an actual line hash at this anchor's width, for stale-anchor
    /// errors (a v1 anchor reports the 2-hex actual, a v2 anchor the 4-hex).
    pub fn render_actual(&self, actual16: u16) -> String {
        if self.bits == 16 {
            format_short_hash16(actual16)
        } else {
            format_short_hash(actual16 as u8)
        }
    }
}

/// Parse a bare short hash (`hh` for v1, `hhhh` for v2) into an
/// [`AnchorHash`]. 1, 3, or 5+ hex digits are rejected — the structured
/// JSON patch format is strict where the text DSL tokenizer still accepts
/// a 1-digit v1 shorthand for legacy input.
pub fn parse_short_hash(s: &str) -> Option<AnchorHash> {
    match s.len() {
        2 => u8::from_str_radix(s, 16).ok().map(AnchorHash::v1),
        4 => u16::from_str_radix(s, 16).ok().map(AnchorHash::v2),
        _ => None,
    }
}

pub fn full_hash(line: &str) -> u32 {
    // Strip trailing whitespace (including CR) before hashing.
    //
    // This makes anchors stable across formatter runs that adjust trailing
    // whitespace (Prettier, Black, gofmt, etc.) and across CRLF/LF newline
    // changes. Matches the behavior of hashfile-mcp,
    // mcp-hashline-edit-server, and pi-hashline-edit.
    full_hash_bytes(line.trim_end().as_bytes())
}

pub fn full_hash_bytes(bytes: &[u8]) -> u32 {
    xxh32(bytes, 0)
}

/// 64-bit content hash using xxh3 — 2-4x faster than xxh32 on modern
/// CPUs with SIMD (SSE2/AVX2). Used by the hash sidecar for collision
/// resistance at no extra cost. Not used for anchor generation (short
/// hashes remain xxh32 for backward compatibility).
pub fn full_hash64(line: &str) -> u64 {
    full_hash_bytes64(line.trim_end().as_bytes())
}

/// Raw xxh3 64-bit hash for byte slices. Approximately 2-4x faster
/// than xxh32 on modern x86_64 and arm64 hardware.
pub fn full_hash_bytes64(bytes: &[u8]) -> u64 {
    xxh3::xxh3_64(bytes)
}

pub fn short_hash(line: &str) -> String {
    format_short_hash(short_hash_value(line))
}

pub fn short_hash_value(line: &str) -> ShortHash {
    short_from_full(full_hash(line))
}

pub fn short_hash_value16(line: &str) -> ShortHash16 {
    short_from_full16(full_hash(line))
}

/// True when a line has no letters or digits — only punctuation/symbols/
/// whitespace (`}`, `)`, `]`, `//`, blank). These lines carry no content
/// signal on their own, so identical ones hash identically; position-seeding
/// (see [`short_hash_value_indexed`]) disambiguates them.
pub fn is_symbol_only(line: &str) -> bool {
    !line.chars().any(|c| c.is_alphanumeric())
}

/// Position-seeded short hash for a line at 1-based `line_no`.
///
/// Content lines (with a letter/digit) hash exactly as before (seed 0) so
/// anchors are stable across nearby edits. Symbol-only lines (`}`, `)`, `]`,
/// `//`, blank) get the line number mixed into the xxh32 seed, so identical
/// symbols at different positions get different hashes — killing the
/// "5000 identical `}` → 3 hashes" collapse (see accuracy_bench baseline).
///
/// Anchor syntax is unchanged: `42:ab` still names line 42 with a 2-char hash.
/// The value for a symbol line changes when its line number changes (insert/
/// delete above), which is acceptable — such an edit already invalidates the
/// line-number anchor anyway; patch fails closed with a stale-anchor error.
///
/// Neighbor-context seeding (hashing `}` together with adjacent lines) was
/// considered and rejected: it would make the anchor hash of an *unchanged*
/// line change whenever a neighboring line is edited — strictly worse
/// stability than the current position seed, which only shifts on insert/
/// delete. (bd-anchor-integrity-batch-nuzn)
pub fn short_hash_value_indexed(line: &str, line_no: usize) -> ShortHash {
    if is_symbol_only(line) {
        let full = xxh32(line.trim_end().as_bytes(), line_no as u32);
        short_from_full(full)
    } else {
        short_hash_value(line)
    }
}

/// 16-bit counterpart of [`short_hash_value_indexed`]: same xxh32, same
/// position seed for symbol-only lines, low 16 bits instead of low 8.
/// The low byte of the result is exactly the 8-bit value.
pub fn short_hash_value16_indexed(line: &str, line_no: usize) -> ShortHash16 {
    if is_symbol_only(line) {
        let full = xxh32(line.trim_end().as_bytes(), line_no as u32);
        short_from_full16(full)
    } else {
        short_hash_value16(line)
    }
}

/// Residual risk, documented honestly (bd-anchor-integrity-batch-nuzn):
/// anchor hashes are the LOW BYTE of the xxh32 — only 8 bits. Two *different*
/// lines collide with probability ~1/256, so in a few hundred lines some
/// colliding pair is likely (birthday bound). A stale `N:hh` anchor can
/// therefore validate against the wrong line and the patch applies silently.
/// The qualified `N:hh` form plus the ±3-line fuzzy-relocation radius keeps
/// the practical risk low, but it is NOT zero — this is an inherent property
/// of the 2-hex anchor format, which is kept for wire compatibility with
/// upstream hashline / existing agent workflows. Anchor v2 (16-bit,
/// `N:hhhh`) is the deliberate, versioned format decision this comment
/// asked for: the parser accepts both widths, and the 2-hex form stays
/// accepted indefinitely (dual format).
pub fn short_from_full(full: u32) -> ShortHash {
    (full & 0xff) as ShortHash
}

pub fn short_from_full16(full: u32) -> ShortHash16 {
    (full & 0xffff) as ShortHash16
}

pub fn format_short_hash(short: ShortHash) -> String {
    let mut buf = [0u8; 2];
    write_short_hash_bytes(&mut buf, short);
    // SAFETY: write_short_hash_bytes writes only ASCII hex digits, which are
    // always valid UTF-8. This avoids the cost of `format!`'s general
    // formatting machinery on a path that's called once per hot grep/read
    // match (100k+ times on a 100k-line file).
    unsafe { String::from_utf8_unchecked(buf.to_vec()) }
}

/// Write the 2-character lowercase hex representation of `short` into `buf`.
///
/// Exposed so hot output paths can render anchors straight into a stdout
/// byte buffer without going through `format!` or allocating a temporary
/// `String`.
#[inline]
pub fn write_short_hash_bytes(buf: &mut [u8; 2], short: ShortHash) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    buf[0] = HEX[(short >> 4) as usize];
    buf[1] = HEX[(short & 0x0f) as usize];
}

pub fn format_short_hash16(short: ShortHash16) -> String {
    let mut buf = [0u8; 4];
    write_short_hash16_bytes(&mut buf, short);
    // SAFETY: write_short_hash16_bytes writes only ASCII hex digits.
    unsafe { String::from_utf8_unchecked(buf.to_vec()) }
}

/// Write the 4-character lowercase hex representation of a 16-bit hash.
#[inline]
pub fn write_short_hash16_bytes(buf: &mut [u8; 4], short: ShortHash16) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    buf[0] = HEX[((short >> 12) & 0x0f) as usize];
    buf[1] = HEX[((short >> 8) & 0x0f) as usize];
    buf[2] = HEX[((short >> 4) & 0x0f) as usize];
    buf[3] = HEX[(short & 0x0f) as usize];
}

/// Compute a 4-hex-char file-level content hash over `text` using xxh3-64.
/// Uses the top 16 bits of the 64-bit xxh3 hash for a compact but collision-resistant tag.
pub fn compute_file_hash(text: &str) -> String {
    let h = full_hash_bytes64(text.as_bytes());
    format!("{:04x}", (h >> 48) as u16)
}

pub fn collides(a: &str, b: &str) -> bool {
    short_hash_value(a) == short_hash_value(b)
}

#[cfg(test)]
mod tests {
    use super::{
        collides, format_short_hash, full_hash, full_hash_bytes, is_symbol_only, short_from_full,
        short_hash, short_hash_value, short_hash_value_indexed,
    };
    use std::collections::HashMap;
    use xxhash_rust::xxh32::xxh32;

    #[test]
    fn test_empty_line_stable() {
        assert_eq!(short_hash(""), short_hash(""));
    }

    #[test]
    fn test_is_symbol_only() {
        assert!(is_symbol_only("}"));
        assert!(is_symbol_only(")"));
        assert!(is_symbol_only("]"));
        assert!(is_symbol_only("//"));
        assert!(is_symbol_only(""));
        assert!(is_symbol_only("  "));
        assert!(!is_symbol_only("} else {"));
        assert!(!is_symbol_only("fn main() {"));
        assert!(!is_symbol_only("    let x = 1;"));
    }

    #[test]
    fn test_symbol_only_lines_disambiguate_by_position() {
        // Identical symbol-only lines must spread across many hash values once
        // position-seeded (Phase 2). A single (line, hash) pair can still
        // collide at 8 bits, but across 1000 positions the values must be
        // well-distributed — NOT all collapsing to one value.
        use std::collections::HashSet;
        let mut distinct: HashSet<u8> = HashSet::new();
        for i in 1..=1000usize {
            distinct.insert(short_hash_value_indexed("}", i));
        }
        assert!(
            distinct.len() >= 100,
            "position-seeding should spread `}}` across many hashes, got {} distinct",
            distinct.len()
        );
    }

    #[test]
    fn test_content_lines_keep_plain_hash() {
        // Content lines (with a letter/digit) hash exactly as before — seed 0 —
        // so the indexed hash is identical to the plain hash for them.
        let line = "    let x = 1;";
        assert_eq!(
            short_hash_value_indexed(line, 1),
            short_hash_value_indexed(line, 999)
        );
        assert_eq!(short_hash_value_indexed(line, 1), short_hash_value(line));
    }

    #[test]
    fn test_whitespace_only_stable() {
        assert_eq!(short_hash("  "), short_hash("  "));
        assert_eq!(short_hash("\t"), short_hash("\t"));
    }

    #[test]
    fn test_trailing_space_does_not_affect_hash() {
        // After Phase 1: trailing whitespace is stripped before hashing.
        // This keeps anchors stable across formatter runs (Prettier, Black, gofmt, etc.)
        assert_eq!(short_hash("return decoded "), short_hash("return decoded"));
        assert_eq!(
            short_hash("return decoded   "),
            short_hash("return decoded")
        );
        assert_eq!(short_hash("return decoded\t"), short_hash("return decoded"));
    }

    #[test]
    fn test_leading_space_still_affects_hash() {
        // Leading whitespace (indentation) is meaningful — formatter changes
        // to indentation should still invalidate anchors.
        assert_ne!(short_hash("  return decoded"), short_hash("return decoded"));
    }

    #[test]
    fn test_short_hash_always_2_chars() {
        assert_eq!(short_hash("demo").len(), 2);
    }

    #[test]
    fn test_short_hash_always_lowercase_hex() {
        let hash = short_hash("demo");
        assert!(
            hash.chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );
    }

    #[test]
    fn test_deterministic_across_calls() {
        let first = short_hash("same line");
        let second = short_hash("same line");
        assert_eq!(first, second);
    }

    #[test]
    fn test_crlf_content_stripped_before_hashing() {
        // After Phase 1: trailing CR (and any whitespace) is stripped before hashing.
        // This makes hashes stable across CRLF/LF newline conversions.
        assert_eq!(short_hash("line"), short_hash("line\r"));
        assert_eq!(short_hash("line"), short_hash("line\r\n"));
    }

    #[test]
    fn test_collides_returns_true_on_collision() {
        let (left, right) = find_collision_pair();
        assert!(collides(&left, &right));
    }

    #[test]
    fn test_collides_returns_false_on_distinct() {
        let (left, right) = find_distinct_pair();
        assert!(!collides(&left, &right));
    }

    #[test]
    fn test_full_hash_seed_zero() {
        assert_eq!(full_hash("abc"), xxh32(b"abc", 0));
    }

    #[test]
    fn test_full_hash_bytes_seed_zero() {
        assert_eq!(full_hash_bytes(b"abc\ndef"), xxh32(b"abc\ndef", 0));
    }

    #[test]
    fn test_short_from_full_matches_short_hash() {
        let line = "alpha beta gamma";
        assert_eq!(
            format_short_hash(short_from_full(full_hash(line))),
            short_hash(line)
        );
    }

    #[test]
    fn test_numeric_short_hash_matches_string_format() {
        let line = "alpha beta gamma";
        assert_eq!(format_short_hash(short_hash_value(line)), short_hash(line));
    }

    fn find_collision_pair() -> (String, String) {
        let mut seen: HashMap<_, String> = HashMap::new();
        for i in 0..10_000 {
            let candidate = format!("line-{i}");
            let hash = short_hash_value(&candidate);
            if let Some(existing) = seen.insert(hash, candidate.clone()) {
                if existing != candidate {
                    return (existing, candidate);
                }
            }
        }
        panic!("failed to find a short-hash collision in search space");
    }

    fn find_distinct_pair() -> (String, String) {
        for i in 0..1_000 {
            let left = format!("left-{i}");
            let right = format!("right-{i}");
            if short_hash_value(&left) != short_hash_value(&right) {
                return (left, right);
            }
        }
        panic!("failed to find distinct short hashes in search space");
    }
}
