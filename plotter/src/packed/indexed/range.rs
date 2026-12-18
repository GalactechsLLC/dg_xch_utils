//! Byte-normalized integer range coding. A block's two most significant
//! bytes live in its parent. The remaining bytes also carry raw suffixes
//! written from the opposite end. No byte outside the block is lookahead.
use super::model::{LOG, LOOKUP_BITS, Model, Row};
use crate::invalid;
use std::io::Result;

const NORMAL: u32 = 1 << 24;

#[inline]
fn scale(range: u32, probability: u32) -> u32 {
    ((u64::from(range) * u64::from(probability)) >> LOG) as u32
}

#[derive(Default)]
pub(in crate::packed) struct Encoder {
    low: u64,
    range: u32,
    bytes: Vec<u8>,
}

impl Encoder {
    pub(in crate::packed) fn start(&mut self, radix: u32) {
        self.bytes.clear();
        self.range = radix << 16;
        self.low = 0;
    }

    pub(in crate::packed) fn start_directory(&mut self) {
        self.start(0);
        self.range = u32::MAX;
    }

    fn shift(&mut self) {
        if self.low >> 32 != 0 {
            for byte in self.bytes.iter_mut().rev() {
                *byte = byte.wrapping_add(1);
                if *byte != 0 {
                    break;
                }
            }
        }
        self.bytes.push((self.low >> 24) as u8);
        self.low = u64::from((self.low as u32) << 8);
    }

    #[inline]
    fn advance(&mut self, lower: u32, upper: u32) {
        self.low += u64::from(lower);
        self.range = upper - lower;
        while self.range < NORMAL {
            self.range <<= 8;
            self.shift();
        }
    }

    #[inline]
    pub(in crate::packed) fn put(&mut self, row: &Row, v: usize) {
        self.advance(
            scale(self.range, row.cut(v)),
            scale(self.range, row.cut(v + 1)),
        );
    }

    pub(in crate::packed) fn uniform(&mut self, value: u16, radix: u32) {
        self.interval(u32::from(value), 1, radix);
    }

    #[inline]
    pub(in crate::packed) fn interval(&mut self, start: u32, width: u32, radix: u32) {
        debug_assert!(width > 0 && start + width <= radix && radix <= NORMAL);
        let bound = |x: u32| (u64::from(self.range) * u64::from(x) / u64::from(radix)) as u32;
        self.advance(bound(start), bound(start + width));
    }

    /// A ranked region ends on the first byte grid point in its last
    /// interval. Normalization guarantees at least one such point.
    pub(in crate::packed) fn finish_short(&mut self) -> &[u8] {
        self.low = self.low.next_multiple_of(u64::from(NORMAL));
        self.shift();
        &self.bytes
    }

    /// Choose the byte with the most trailing zeros in the final interval.
    /// Its low byte goes in the directory, but any carry still belongs to
    /// the body. Keep both endpoints unwrapped until the carry is applied.
    pub(in crate::packed) fn finish_aligned(&mut self) -> &[u8] {
        let unit = u64::from(NORMAL);
        let first = self.low.div_ceil(unit);
        let last = (self.low + u64::from(self.range) - 1) / unit;
        let shift = if first == 0 {
            8
        } else {
            ((first - 1) ^ last).ilog2().min(8)
        };
        self.low = first.next_multiple_of(1 << shift) * unit;
        self.shift();
        &self.bytes
    }

    pub(in crate::packed) fn finish_directory(&mut self) -> &[u8] {
        for _ in 0..4 {
            self.shift();
        }
        &self.bytes
    }

    /// Prefix space in dst must be zeroed. The suffix is already in place.
    pub(in crate::packed) fn finish(&mut self, dst: &mut [u8], suffix_bits: usize) -> Result<u16> {
        let prefix_bits = (dst.len() * 8)
            .checked_sub(suffix_bits)
            .ok_or_else(|| invalid("indexed suffix exceeds block"))?;
        let left = prefix_bits
            .checked_sub(self.bytes.len() * 8)
            .ok_or_else(|| invalid("indexed range exceeds block"))?;
        // Select a point in the final interval whose continuation is
        // exactly the suffix already written. One grid step suffices.
        let grid = 1u64 << 32usize.saturating_sub(left);
        let mut next = [0u8; 4];
        let rest = &dst[self.bytes.len()..];
        let available = rest.len().min(4);
        next[..available].copy_from_slice(&rest[..available]);
        let tail = u64::from(u32::from_be_bytes(next)) & (grid - 1);
        let mut point = self.low & !(grid - 1);
        if point + tail < self.low {
            point += grid;
        }
        if point + tail >= self.low + u64::from(self.range) {
            return Err(invalid("indexed range too narrow"));
        }
        let emitted = self.bytes.len();
        self.low = point;
        for _ in 0..4 {
            self.shift();
        }
        dst[..emitted].copy_from_slice(&self.bytes[..emitted]);
        for (byte, &value) in dst[emitted..].iter_mut().zip(&self.bytes[emitted..]) {
            *byte |= value;
        }
        Ok(u16::from_be_bytes([dst[0], dst[1]]))
    }
}

pub(in crate::packed) struct Decoder<'a> {
    body: &'a [u8],
    terminal: Option<u8>,
    code: u32,
    range: u32,
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub(in crate::packed) fn block(body: &'a [u8], prefix: u16, radix: u32) -> Result<Self> {
        if u32::from(prefix) >= radix {
            return Err(invalid("invalid indexed prefix"));
        }
        let code = (u32::from(prefix) << 16)
            | (u32::from(body.first().copied().unwrap_or(0)) << 8)
            | u32::from(body.get(1).copied().unwrap_or(0));
        Ok(Self {
            body,
            terminal: None,
            code,
            range: radix << 16,
            pos: 2,
        })
    }

    pub(in crate::packed) fn directory(body: &'a [u8]) -> Result<Self> {
        let code = u32::from_be_bytes(
            *body
                .first_chunk()
                .ok_or_else(|| invalid("short indexed directory"))?,
        );
        if code == u32::MAX {
            return Err(invalid("invalid indexed directory prefix"));
        }
        Ok(Self {
            body,
            terminal: None,
            code,
            range: u32::MAX,
            pos: 4,
        })
    }

    pub(in crate::packed) fn short(body: &'a [u8]) -> Result<Self> {
        Self::ranked(body, None)
    }

    pub(in crate::packed) fn ranked(body: &'a [u8], terminal: Option<u8>) -> Result<Self> {
        let mut head = [0; 4];
        let n = body.len().min(4);
        head[..n].copy_from_slice(&body[..n]);
        if n < 4 {
            head[n] = terminal.unwrap_or_default();
        }
        let code = u32::from_be_bytes(head);
        if n == 0 || code == u32::MAX {
            return Err(invalid("invalid ranked region prefix"));
        }
        Ok(Self {
            body,
            terminal,
            code,
            range: u32::MAX,
            pos: 4,
        })
    }

    pub(in crate::packed) fn finish_short(self) -> Result<()> {
        if let Some(byte) = self.terminal {
            // Both adjacent coarser points must lie outside the final
            // interval. A zero byte is already at maximum alignment.
            let step = u64::from(NORMAL) << byte.trailing_zeros();
            if self.pos != self.body.len() + 4
                || self.code >= self.range
                || u64::from(self.code) >= step
                || u64::from(self.range - self.code) > step
            {
                return Err(invalid("noncanonical ranked terminal byte"));
            }
        } else if self.pos != self.body.len() + 3 || self.code >= NORMAL {
            return Err(invalid("unexpected ranked region termination"));
        }
        Ok(())
    }

    pub(in crate::packed) fn finish_directory(self) -> Result<()> {
        if self.pos != self.body.len() || self.code != 0 {
            return Err(invalid("unexpected indexed directory termination"));
        }
        Ok(())
    }

    pub(in crate::packed) fn finish(self, suffix_bits: usize) -> Result<()> {
        let left = ((self.body.len() + 4) * 8)
            .checked_sub(self.pos * 8 + suffix_bits)
            .ok_or_else(|| invalid("indexed code overlaps suffix"))?;
        // The encoder picked the first point with this continuation.
        // A wider gap also requires zero padding after the lookahead.
        let grid = 1u64 << 32usize.saturating_sub(left);
        if u64::from(self.code) >= grid {
            return Err(invalid("noncanonical indexed range"));
        }
        if left > 32 {
            let gap = left - 32;
            let tail = &self.body[self.pos..];
            if tail[..gap / 8].iter().any(|&b| b != 0)
                || (gap % 8 != 0 && tail[gap / 8] >> (8 - gap % 8) != 0)
            {
                return Err(invalid("nonzero indexed padding"));
            }
        }
        Ok(())
    }

    #[inline]
    fn advance(&mut self, lower: u32, upper: u32) {
        self.code -= lower;
        self.range = upper - lower;
        while self.range < NORMAL {
            self.range <<= 8;
            let next = self.body.get(self.pos).copied().unwrap_or_else(|| {
                if self.pos == self.body.len() {
                    self.terminal.unwrap_or_default()
                } else {
                    0
                }
            });
            self.code = (self.code << 8) | u32::from(next);
            self.pos += 1;
        }
    }

    #[inline]
    pub(in crate::packed) fn get(&mut self, row: &Row) -> usize {
        if row.symbols >= 5 {
            let key = (u64::from(self.code) << 8) / u64::from(self.range);
            let guess = usize::from(row.hints[key as usize]);
            let upper = scale(self.range, row.cut(guess + 1));
            if self.code < upper {
                self.advance(scale(self.range, row.cut(guess)), upper);
                return guess;
            }
        }
        self.search(row)
    }

    #[inline]
    fn search(&mut self, row: &Row) -> usize {
        let (mut left, mut right, mut a, mut b) = (0, row.symbols, 0, self.range);
        while right - left > 1 {
            let mid = (left + right) / 2;
            let cut = scale(self.range, row.cut(mid));
            if self.code < cut {
                right = mid;
                b = cut;
            } else {
                left = mid;
                a = cut;
            }
        }
        self.advance(a, b);
        left
    }

    /// A 12-bit lower bound usually identifies the page count directly.
    /// Test the exact subdivision before accepting the approximate lookup.
    #[inline]
    pub(in crate::packed) fn page_count(&mut self, model: &Model) -> usize {
        let key = (u64::from(self.code) << LOOKUP_BITS) / u64::from(self.range);
        let guess = usize::from(model.guess[key as usize]);
        let upper = scale(self.range, model.counts.cut(guess + 1));
        if self.code < upper {
            self.advance(scale(self.range, model.counts.cut(guess)), upper);
            guess
        } else {
            self.search(&model.counts)
        }
    }

    /// A two-value subtree only has three possible splits.
    #[inline(always)]
    pub(in crate::packed) fn pair(&mut self, row: &Row) -> usize {
        let a = scale(self.range, row.cut(1));
        let b = scale(self.range, row.cut(2));
        let left = usize::from(self.code >= a) + usize::from(self.code >= b);
        let lower = if self.code >= b {
            b
        } else if self.code >= a {
            a
        } else {
            0
        };
        let upper = if self.code < a {
            a
        } else if self.code < b {
            b
        } else {
            self.range
        };
        self.advance(lower, upper);
        left
    }

    #[inline]
    pub(in crate::packed) fn point(&self, radix: u32) -> u32 {
        (((u64::from(self.code) + 1) * u64::from(radix) - 1) / u64::from(self.range)) as u32
    }

    #[inline]
    pub(in crate::packed) fn interval(&mut self, start: u32, width: u32, radix: u32) {
        debug_assert!(width > 0 && start + width <= radix && radix <= NORMAL);
        debug_assert!((start..start + width).contains(&self.point(radix)));
        let bound = |x: u32| (u64::from(self.range) * u64::from(x) / u64::from(radix)) as u32;
        self.advance(bound(start), bound(start + width));
    }

    pub(in crate::packed) fn uniform(&mut self, radix: u32) -> u16 {
        let v = self.point(radix);
        self.interval(v, 1, radix);
        v as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_point_matches_exhaustive_search_including_carries() {
        let unit = u64::from(NORMAL);
        for lo in [0, 1, 127, 128, 223, 254, 255, 256, 257, 260] {
            for step in [0, 1, unit - 1] {
                let low = lo * unit + step;
                for span in [NORMAL, NORMAL + 1, 7 * NORMAL, 127 * NORMAL, u32::MAX] {
                    // A normalized interval never crosses two carry boundaries.
                    if low + u64::from(span) >= 1u64 << 33 {
                        continue;
                    }
                    let first = low.div_ceil(unit);
                    let last = (low + u64::from(span) - 1) / unit;
                    let point = (first..=last)
                        .max_by_key(|&v| (v as u8).trailing_zeros())
                        .unwrap();
                    let mut encoder = Encoder {
                        low,
                        range: span,
                        bytes: vec![42, 255, 255],
                    };
                    let bytes = encoder.finish_aligned();
                    assert_eq!(bytes[3], point as u8);
                    assert_eq!(
                        &bytes[..3],
                        if point >= 256 {
                            &[43, 0, 0]
                        } else {
                            &[42, 255, 255]
                        }
                    );
                    // Probe every alternative termination in this exact
                    // interval. Only the maximally aligned point is valid.
                    for i in first..=last {
                        let reader = Decoder {
                            body: &bytes[..3],
                            terminal: Some(i as u8),
                            pos: 7,
                            range: span,
                            code: (i * unit - low) as u32,
                        };
                        assert_eq!(reader.finish_short().is_ok(), i == point);
                    }
                }
            }
        }
    }
}
