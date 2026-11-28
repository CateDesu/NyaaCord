use std::fmt;

use memchr::memmem;

/// Inline compiled capacity in bytes. Patterns up to this length avoid all
/// runtime parsing and temporary heap allocations.
const INLINE_CAP: usize = 128;

/// A byte-pattern signature such as `"48 8B ?? ?? 89"`. `??` and `?` match
/// any byte.
///
/// Patterns are checked and compiled when the constant is evaluated, so a typo
/// fails the build and searches never re-parse the pattern string.
#[derive(Clone, Copy)]
pub struct Pattern {
   source:       &'static str,
   bytes:        [u8; INLINE_CAP],
   /// Bit `i` is set when byte `i` is a literal (0 means wildcard).
   mask:         u128,
   /// Byte length when compiled inline, or `0` for patterns longer than
   /// `INLINE_CAP` that fall back to dynamic parsing.
   len:          u8,
   anchor_start: u8,
   anchor_len:   u8,
}

impl PartialEq for Pattern {
   fn eq(&self, other: &Self) -> bool {
      self.source == other.source
   }
}

impl Eq for Pattern {}

const fn hex_digit(byte: u8) -> Option<u8> {
   match byte {
      b'0'..=b'9' => Some(byte - b'0'),
      b'a'..=b'f' => Some(byte - b'a' + 10),
      b'A'..=b'F' => Some(byte - b'A' + 10),
      _ => None,
   }
}

const fn valid(source: &str) -> bool {
   let bytes = source.as_bytes();
   let mut index = 0;
   let mut literals = 0;
   while index < bytes.len() {
      if bytes[index] == b' ' {
         index += 1;
         continue;
      }
      let mut end = index;
      while end < bytes.len() && bytes[end] != b' ' {
         end += 1;
      }
      match end - index {
         1 if bytes[index] == b'?' => {},
         2 if bytes[index] == b'?' && bytes[index + 1] == b'?' => {},
         2 if hex_digit(bytes[index]).is_some() && hex_digit(bytes[index + 1]).is_some() => {
            literals += 1;
         },
         _ => return false,
      }
      index = end;
   }
   literals > 0
}

#[expect(
   clippy::cast_possible_truncation,
   reason = "len, best_start and best_len are all bounded by INLINE_CAP <= 128"
)]
const fn compile_inline(source: &str) -> ([u8; INLINE_CAP], u128, u8, u8, u8) {
   let raw = source.as_bytes();
   let mut out_bytes = [0u8; INLINE_CAP];
   let mut out_mask = 0u128;
   let mut len = 0usize;
   let mut index = 0usize;
   let mut run_start = 0usize;
   let mut run_len = 0usize;
   let mut best_start = 0usize;
   let mut best_len = 0usize;

   while index < raw.len() {
      if raw[index] == b' ' {
         index += 1;
         continue;
      }
      let mut end = index;
      while end < raw.len() && raw[end] != b' ' {
         end += 1;
      }
      if len >= INLINE_CAP {
         return ([0; INLINE_CAP], 0, 0, 0, 0);
      }
      if end - index == 2
         && let (Some(high), Some(low)) = (hex_digit(raw[index]), hex_digit(raw[index + 1]))
      {
         out_bytes[len] = (high << 4) | low;
         out_mask |= 1u128 << len;
         if run_len == 0 {
            run_start = len;
            run_len = 1;
         } else {
            run_len += 1;
         }
         if run_len > best_len {
            best_start = run_start;
            best_len = run_len;
         }
      } else {
         run_len = 0;
      }
      len += 1;
      index = end;
   }

   (
      out_bytes,
      out_mask,
      len as u8,
      best_start as u8,
      best_len as u8,
   )
}

impl Pattern {
   #[must_use]
   pub const fn new(source: &'static str) -> Self {
      assert!(
         valid(source),
         "pattern tokens are two hex digits, `?` or `??`, with at least one literal byte"
      );
      let (bytes, mask, len, anchor_start, anchor_len) = compile_inline(source);
      Self {
         source,
         bytes,
         mask,
         len,
         anchor_start,
         anchor_len,
      }
   }

   /// A pattern typed at runtime, like in the debug shell. Each one leaks its
   /// text, which the debug tools can afford.
   #[must_use]
   pub fn leak(source: String) -> Option<Self> {
      valid(&source).then(|| {
         let leaked: &'static str = Box::leak(source.into_boxed_str());
         let (bytes, mask, len, anchor_start, anchor_len) = compile_inline(leaked);
         Self {
            source: leaked,
            bytes,
            mask,
            len,
            anchor_start,
            anchor_len,
         }
      })
   }

   /// Whether this pattern matches `haystack` starting at `offset`.
   #[must_use]
   pub fn matches_at(self, haystack: &[u8], offset: usize) -> bool {
      if self.len > 0 {
         let len = usize::from(self.len);
         let Some(end) = offset.checked_add(len) else {
            return false;
         };
         let Some(window) = haystack.get(offset..end) else {
            return false;
         };
         return window
            .iter()
            .enumerate()
            .all(|(i, &byte)| (self.mask >> i) & 1 == 0 || byte == self.bytes[i]);
      }
      let tokens = self.tokens();
      let Some(end) = offset.checked_add(tokens.len()) else {
         return false;
      };
      let Some(window) = haystack.get(offset..end) else {
         return false;
      };
      tokens
         .iter()
         .zip(window)
         .all(|(token, byte)| token.is_none_or(|want| want == *byte))
   }

   fn tokens(self) -> Vec<Option<u8>> {
      self
         .source
         .split_ascii_whitespace()
         .map(|token| {
            match token.as_bytes() {
               [high, low] => Some(hex_digit(*high)? << 4 | hex_digit(*low)?),
               _ => None,
            }
         })
         .collect()
   }

   /// Offsets in `haystack` where the whole pattern matches. The longest
   /// literal run is located with SIMD `memmem`, then surrounding wildcard
   /// regions are checked against the precompiled mask.
   #[must_use]
   pub fn find_in(self, haystack: &[u8]) -> Vec<usize> {
      if self.len > 0 {
         let anchor_start = usize::from(self.anchor_start);
         let anchor_end = anchor_start + usize::from(self.anchor_len);
         let finder = memmem::Finder::new(&self.bytes[anchor_start..anchor_end]);
         let mut out = Vec::new();
         self.find_inline_with(&finder, haystack, 0, &mut out);
         return out;
      }
      self.find_dynamic(haystack)
   }

   /// Scans multiple `(base_addr, bytes)` segments reusing one `memmem::Finder`.
   pub(crate) fn find_in_segments<'a>(
      self,
      segments: impl Iterator<Item = (usize, &'a [u8])>,
   ) -> Vec<usize> {
      let mut out = Vec::new();
      if self.len > 0 {
         let anchor_start = usize::from(self.anchor_start);
         let anchor_end = anchor_start + usize::from(self.anchor_len);
         let finder = memmem::Finder::new(&self.bytes[anchor_start..anchor_end]);
         for (base, bytes) in segments {
            self.find_inline_with(&finder, bytes, base, &mut out);
         }
         return out;
      }
      let (tokens, anchor_start, anchor) = self.compile_dynamic();
      if tokens.is_empty() || anchor.is_empty() {
         return out;
      }
      let finder = memmem::Finder::new(&anchor);
      for (base, bytes) in segments {
         find_dynamic_with(&tokens, anchor_start, anchor.len(), &finder, bytes, base, &mut out);
      }
      out
   }

   fn find_inline_with(
      self,
      finder: &memmem::Finder<'_>,
      haystack: &[u8],
      base: usize,
      out: &mut Vec<usize>,
   ) {
      let len = usize::from(self.len);
      if haystack.len() < len {
         return;
      }
      let anchor_start = usize::from(self.anchor_start);
      let anchor_len = usize::from(self.anchor_len);
      let anchor_end = anchor_start + anchor_len;
      let prefix_bytes = &self.bytes[..anchor_start];
      let suffix_bytes = &self.bytes[anchor_end..len];

      // Restrict the anchor search to offsets where a full pattern fits, and
      // step by 1 after each anchor hit so overlapping anchors are never missed.
      let mut cursor = anchor_start;
      let search_end = haystack.len() - (len - anchor_end);
      while cursor + anchor_len <= search_end
         && let Some(rel) = finder.find(&haystack[cursor..search_end])
      {
         let found = cursor + rel;
         cursor = found + 1;
         let start = found - anchor_start;
         if anchor_len == len {
            out.push(base + start);
            continue;
         }
         let window = &haystack[start..start + len];
         let prefix_ok = window[..anchor_start]
            .iter()
            .enumerate()
            .all(|(i, &b)| (self.mask >> i) & 1 == 0 || b == prefix_bytes[i]);
         if !prefix_ok {
            continue;
         }
         let suffix_ok = window[anchor_end..]
            .iter()
            .enumerate()
            .all(|(i, &b)| (self.mask >> (anchor_end + i)) & 1 == 0 || b == suffix_bytes[i]);
         if suffix_ok {
            out.push(base + start);
         }
      }
   }

   fn compile_dynamic(self) -> (Vec<Option<u8>>, usize, Vec<u8>) {
      let tokens = self.tokens();
      let (mut best, mut run) = ((0, 0), (0, 0));
      for (index, token) in tokens.iter().enumerate() {
         if token.is_some() {
            run = if run.1 == 0 {
               (index, 1)
            } else {
               (run.0, run.1 + 1)
            };
            if run.1 > best.1 {
               best = run;
            }
         } else {
            run = (0, 0);
         }
      }

      let (anchor_start, anchor_len) = best;
      let anchor = tokens[anchor_start..anchor_start + anchor_len]
         .iter()
         .flatten()
         .copied()
         .collect::<Vec<u8>>();
      (tokens, anchor_start, anchor)
   }

   fn find_dynamic(self, haystack: &[u8]) -> Vec<usize> {
      let (tokens, anchor_start, anchor) = self.compile_dynamic();
      let mut out = Vec::new();
      if tokens.is_empty() || anchor.is_empty() {
         return out;
      }
      let finder = memmem::Finder::new(&anchor);
      find_dynamic_with(&tokens, anchor_start, anchor.len(), &finder, haystack, 0, &mut out);
      out
   }
}

fn find_dynamic_with(
   tokens: &[Option<u8>],
   anchor_start: usize,
   anchor_len: usize,
   finder: &memmem::Finder<'_>,
   haystack: &[u8],
   base: usize,
   out: &mut Vec<usize>,
) {
   let len = tokens.len();
   if haystack.len() < len {
      return;
   }
   let anchor_end = anchor_start + anchor_len;
   let mut cursor = anchor_start;
   let search_end = haystack.len() - (len - anchor_end);
   while cursor + anchor_len <= search_end
      && let Some(rel) = finder.find(&haystack[cursor..search_end])
   {
      let found = cursor + rel;
      cursor = found + 1;
      let start = found - anchor_start;
      let window = &haystack[start..start + len];
      let hit = tokens
         .iter()
         .zip(window)
         .all(|(token, byte)| token.is_none_or(|want| want == *byte));
      if hit {
         out.push(base + start);
      }
   }
}

impl fmt::Display for Pattern {
   fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str(self.source)
   }
}

impl fmt::Debug for Pattern {
   fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      write!(formatter, "Pattern({:?})", self.source)
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn compiles_longest_literal_anchor() {
      let pat = Pattern::new("48 ?? 8B 40 28 ?? ?? 90 90");
      assert_eq!(pat.len, 9);
      assert_eq!(pat.anchor_start, 2);
      assert_eq!(pat.anchor_len, 3);
      assert_eq!(&pat.bytes[2..5], &[0x8B, 0x40, 0x28]);

      let single = Pattern::new("?? 48 ??");
      assert_eq!(single.len, 3);
      assert_eq!(single.anchor_start, 1);
      assert_eq!(single.anchor_len, 1);

      let all_lit = Pattern::new("55 48 89 E5");
      assert_eq!(all_lit.len, 4);
      assert_eq!(all_lit.anchor_start, 0);
      assert_eq!(all_lit.anchor_len, 4);
   }

   #[test]
   fn find_in_matches_with_longest_literal_anchor() {
      let pat = Pattern::new("48 ?? 8B 40 28 ?? 90");
      let haystack = [
         0x00, 0x48, 0x11, 0x8B, 0x40, 0x28, 0x22, 0x90, // match at 1
         0x48, 0x11, 0x8B, 0x40, 0x28, 0x22, 0x91, // wrong suffix
         0x49, 0x11, 0x8B, 0x40, 0x28, 0x22, 0x90, // wrong prefix
         0x48, 0xFF, 0x8B, 0x40, 0x28, 0x00, 0x90, // match at 22
      ];
      assert_eq!(pat.find_in(&haystack), vec![1, 22]);
      assert!(pat.matches_at(&haystack, 1));
      assert!(!pat.matches_at(&haystack, 8));
      assert!(!pat.matches_at(&haystack, 15));
      assert!(pat.matches_at(&haystack, 22));
      assert!(!pat.matches_at(&haystack, 25));

      let all_lit = Pattern::new("8B 40 28");
      assert_eq!(all_lit.find_in(&haystack), vec![3, 10, 17, 24]);

      let short = [0x8B, 0x40];
      assert_eq!(pat.find_in(&short), Vec::<usize>::new());
   }

   #[test]
   fn find_in_dynamic_fallback_handles_long_patterns() {
      let mut parts = vec!["??"; 140];
      parts[50] = "DE";
      parts[51] = "AD";
      parts[52] = "BE";
      parts[53] = "EF";
      parts[139] = "C3";
      let pat = Pattern::leak(parts.join(" ")).expect("valid long pattern");
      assert_eq!(pat.len, 0);

      let mut haystack = vec![0x11u8; 200];
      haystack[10 + 50..10 + 54].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
      haystack[10 + 139] = 0xC3;
      assert_eq!(pat.find_in(&haystack), vec![10]);
      assert!(pat.matches_at(&haystack, 10));
      assert!(!pat.matches_at(&haystack, 9));
   }

   #[test]
   fn handles_inline_cap_boundary_overlapping_anchors_and_invalid_inputs() {
      assert!(Pattern::leak(String::new()).is_none());
      assert!(Pattern::leak("   ".to_owned()).is_none());
      assert!(Pattern::leak("?? ? ??".to_owned()).is_none());

      // Exact INLINE_CAP (128 bytes) uses inline mask including bit 127.
      let mut parts_128 = vec!["??"; INLINE_CAP];
      parts_128[0] = "AA";
      parts_128[127] = "55";
      let pat_128 = Pattern::leak(parts_128.join(" ")).expect("128-byte inline pattern");
      assert_eq!(pat_128.len, 128);
      let mut buf = vec![0x33u8; 130];
      buf[2] = 0xAA;
      buf[129] = 0x55;
      assert_eq!(pat_128.find_in(&buf), vec![2]);
      assert!(pat_128.matches_at(&buf, 2));

      // 129 bytes falls back to dynamic path cleanly.
      let mut parts_129 = vec!["??"; INLINE_CAP + 1];
      parts_129[0] = "AA";
      parts_129[128] = "55";
      let pat_129 = Pattern::leak(parts_129.join(" ")).expect("129-byte dynamic pattern");
      assert_eq!(pat_129.len, 0);
      let mut buf_129 = vec![0x33u8; 129];
      buf_129[0] = 0xAA;
      buf_129[128] = 0x55;
      assert_eq!(pat_129.find_in(&buf_129), vec![0]);

      // Overlapping anchor hits must not skip a match one byte later.
      let overlap = Pattern::new("90 90 ?? 48");
      let data = [0x90, 0x90, 0x90, 0x11, 0x48];
      assert_eq!(overlap.find_in(&data), vec![1]);

      let all_lit_overlap = Pattern::new("90 90");
      assert_eq!(all_lit_overlap.find_in(&[0x90, 0x90, 0x90]), vec![0, 1]);

      // Segment boundary exact matches at offset 0 and end - len.
      let seg_pat = Pattern::new("?? 48 8B ??");
      let seg_a = [0x01, 0x48, 0x8B, 0x02];
      let seg_b = [0xFF, 0x03, 0x48, 0x8B, 0x04];
      assert_eq!(
         seg_pat.find_in_segments([(0x1000, &seg_a[..]), (0x2000, &seg_b[..])].into_iter()),
         vec![0x1000, 0x2001]
      );
   }
}
