//! Byte-normalized integer range coding for DGXP directories and regions.
use super::model::{LOG, Row};
use crate::invalid;
use std::io::Result;

const NORMAL: u32 = 1 << 24;

#[inline]
fn scale(range: u32, probability: u32) -> u32 {
    ((u64::from(range) * u64::from(probability)) >> LOG) as u32
}

#[derive(Default)]
pub(super) struct Encoder {
    low: u64,
    range: u32,
    bytes: Vec<u8>,
}

impl Encoder {
    pub(super) fn start_directory(&mut self) {
        self.bytes.clear();
        self.low = 0;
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
    pub(super) fn put(&mut self, row: &Row, v: usize) {
        self.advance(
            scale(self.range, row.cut(v)),
            scale(self.range, row.cut(v + 1)),
        );
    }

    pub(super) fn uniform(&mut self, value: u16, radix: u32) {
        self.interval(u32::from(value), 1, radix);
    }

    #[inline]
    pub(super) fn interval(&mut self, start: u32, width: u32, radix: u32) {
        debug_assert!(width > 0 && start + width <= radix && radix <= NORMAL);
        let bound = |x: u32| (u64::from(self.range) * u64::from(x) / u64::from(radix)) as u32;
        self.advance(bound(start), bound(start + width));
    }

    /// A ranked region ends on the first byte grid point in its last
    /// interval. Normalization guarantees at least one such point.
    pub(super) fn finish_short(&mut self) -> &[u8] {
        self.low = self.low.next_multiple_of(u64::from(NORMAL));
        self.shift();
        &self.bytes
    }

    /// Choose the byte with the most trailing zeros in the final interval.
    /// Its low byte goes in the directory, but any carry still belongs to
    /// the body. Keep both endpoints unwrapped until the carry is applied.
    pub(super) fn finish_aligned(&mut self) -> &[u8] {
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

    #[cfg(test)]
    pub(super) fn lower_bound_bytes(&mut self) -> &[u8] {
        for _ in 0..4 {
            self.shift();
        }
        &self.bytes
    }
}

pub(super) struct Decoder<'a> {
    body: &'a [u8],
    terminal: Option<u8>,
    code: u32,
    range: u32,
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub(super) fn short(body: &'a [u8]) -> Result<Self> {
        Self::ranked(body, None)
    }

    pub(super) fn ranked(body: &'a [u8], terminal: Option<u8>) -> Result<Self> {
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

    pub(super) fn finish_short(self) -> Result<()> {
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
    pub(super) fn get(&mut self, row: &Row) -> usize {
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

    #[inline]
    pub(super) fn point(&self, radix: u32) -> u32 {
        (((u64::from(self.code) + 1) * u64::from(radix) - 1) / u64::from(self.range)) as u32
    }

    #[inline]
    pub(super) fn interval(&mut self, start: u32, width: u32, radix: u32) {
        debug_assert!(width > 0 && start + width <= radix && radix <= NORMAL);
        debug_assert!((start..start + width).contains(&self.point(radix)));
        let bound = |x: u32| (u64::from(self.range) * u64::from(x) / u64::from(radix)) as u32;
        self.advance(bound(start), bound(start + width));
    }

    pub(super) fn uniform(&mut self, radix: u32) -> u16 {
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
