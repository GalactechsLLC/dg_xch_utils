//! Lossless binary partition of one strictly increasing integer set. Counts
//! are coded from the high end, singleton suffixes from the low end. See
//! Steinruecken, "Compressing sets and multisets of sequences" (2015).
use super::model::Model;
use super::range::{Decoder, Encoder};
use crate::invalid;
use std::io::Result;

/// Pack the low bits first, in traversal order, at the end of a zeroed buffer.
struct TailWriter<'a> {
    dst: &'a mut [u8],
    end: usize,
    word: u64,
    used: u32,
}

impl TailWriter<'_> {
    fn push(&mut self, value: u64, bits: u32) -> Result<()> {
        self.word |= value << self.used;
        self.used += bits;
        if self.used >= 64 {
            self.used -= 64;
            let start = self
                .end
                .checked_sub(8)
                .ok_or_else(|| invalid("indexed suffix overflow"))?;
            self.dst[start..self.end].copy_from_slice(&self.word.to_be_bytes());
            self.end = start;
            self.word = value >> (bits - self.used);
        }
        Ok(())
    }

    fn finish(self) -> Result<usize> {
        let bytes = (self.used as usize).div_ceil(8);
        let start = self
            .end
            .checked_sub(bytes)
            .ok_or_else(|| invalid("indexed suffix overflow"))?;
        self.dst[start..self.end].copy_from_slice(&self.word.to_be_bytes()[8 - bytes..]);
        Ok((self.dst.len() - self.end) * 8 + self.used as usize)
    }
}

struct TailReader<'a> {
    body: &'a [u8],
    prefix: u16,
    used: usize,
}

impl TailReader<'_> {
    #[inline]
    fn take(&mut self, bits: u32) -> Result<u64> {
        let end = self.body.len() + 2 - self.used / 8;
        let shift = self.used % 8;
        self.used += bits as usize;
        if self.used > (self.body.len() + 2) * 8 {
            return Err(invalid("truncated indexed suffix"));
        }
        let value = if end >= 10 {
            // A pair can use up to 56 bits, even when it starts mid-byte.
            let mut word = [0u8; 8];
            word.copy_from_slice(&self.body[end - 10..end - 2]);
            u64::from_be_bytes(word)
        } else if end <= 2 {
            u64::from(self.prefix) >> (8 * (2 - end))
        } else {
            // Very short lists can have suffix bits in the stored prefix.
            self.body[..end - 2]
                .iter()
                .fold(u64::from(self.prefix), |value, &b| {
                    (value << 8) | u64::from(b)
                })
        };
        Ok((value >> shift) & ((1u64 << bits) - 1))
    }
}

pub(super) fn encode(
    model: &Model,
    k: u8,
    values: &[u64],
    coder: &mut Encoder,
    dst: &mut [u8],
) -> Result<u16> {
    let mut tail = TailWriter {
        end: dst.len(),
        dst,
        word: 0,
        used: 0,
    };
    put(model, values, u32::from(k) + 6, coder, &mut tail)?;
    let suffix_bits = tail.finish()?;
    coder.finish(dst, suffix_bits)
}

fn put(
    model: &Model,
    values: &[u64],
    bits: u32,
    coder: &mut Encoder,
    tail: &mut TailWriter<'_>,
) -> Result<()> {
    let n = values.len();
    if n == 0 || n as u64 == 1u64 << bits {
        return Ok(());
    }
    if n == 1 {
        return tail.push(values[0] & ((1u64 << bits) - 1), bits);
    }
    let half = 1u64 << (bits - 1);
    let left = values.partition_point(|&v| v & half == 0);
    coder.put(&model.splits[n], left);
    put(model, &values[..left], bits - 1, coder, tail)?;
    put(model, &values[left..], bits - 1, coder, tail)
}

pub(super) fn decode(
    model: &Model,
    k: u8,
    base: u64,
    n: usize,
    prefix: u16,
    body: &[u8],
    dst: &mut Vec<u64>,
) -> Result<()> {
    let shape = model.list(k, n);
    let mut decoder = SetDecoder {
        model,
        coder: Decoder::block(body, prefix, shape.radix)?,
        tail: TailReader {
            body,
            prefix,
            used: 0,
        },
        dst,
    };
    decoder.get(n, base, u32::from(k) + 6)?;
    decoder.coder.finish(decoder.tail.used)
}

struct SetDecoder<'a> {
    model: &'a Model,
    coder: Decoder<'a>,
    tail: TailReader<'a>,
    dst: &'a mut Vec<u64>,
}

impl SetDecoder<'_> {
    /// Skip empty siblings until the two values separate. Most pairs then
    /// fit into a single tail read, even at a non-byte-aligned position.
    #[inline]
    fn pair(&mut self, mut base: u64, mut width: u32) -> Result<()> {
        if width == 0 {
            return Err(invalid("indexed pair exceeds range"));
        }
        while width > 1 {
            width -= 1;
            let half = 1u64 << width;
            match self.coder.pair(&self.model.splits[2]) {
                0 => base += half,
                1 => {
                    let (a, b) = if width <= 28 {
                        let v = self.tail.take(width * 2)?;
                        (v & (half - 1), v >> width)
                    } else {
                        (self.tail.take(width)?, self.tail.take(width)?)
                    };
                    self.dst.push(base + a);
                    self.dst.push(base + half + b);
                    return Ok(());
                }
                _ => {}
            }
        }
        self.dst.extend_from_slice(&[base, base + 1]);
        Ok(())
    }

    fn get(&mut self, n: usize, base: u64, bits: u32) -> Result<()> {
        if n == 0 {
            return Ok(());
        }
        if n == 1 {
            self.dst.push(base + self.tail.take(bits)?);
            return Ok(());
        }
        if n == 2 {
            return self.pair(base, bits);
        }
        let capacity = 1u64 << bits;
        if n as u64 >= capacity {
            if n as u64 > capacity {
                return Err(invalid("indexed split exceeds range"));
            }
            self.dst.extend(base..base + capacity);
            return Ok(());
        }
        let left = self.coder.get(&self.model.splits[n]);
        self.get(left, base, bits - 1)?;
        self.get(n - left, base + capacity / 2, bits - 1)
    }
}
