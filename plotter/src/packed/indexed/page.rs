//! Nested variable-radix prefixes, following the spillover representation in
//! Pătraşcu, "Succincter" (FOCS 2008). Each list body has a byte length fixed
//! by its count. Sixteen prefixes and the count splits share a page header.
//! Its own prefix goes into the directory, eliminating per-list byte padding.
use super::{
    model::{LISTS, MAX, MODEL, Model, Shape},
    range::{Decoder, Encoder},
    tree,
};
use crate::invalid;
use std::io::Result;

pub(super) const LIST_LIMIT: usize = 4096;
pub(super) const LIMIT: usize = LIST_LIMIT * LISTS;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Token {
    pub count: usize,
    pub prefix: u16,
}

#[derive(Default)]
pub(super) struct PageEncoder {
    outer: Encoder,
    inner: Encoder,
    list: Vec<u8>,
}

pub(super) fn put_counts(model: &Model, coder: &mut Encoder, counts: &[usize], total: usize) {
    if counts.len() == 1 {
        return;
    }
    let (left, right) = counts.split_at(counts.len() / 2);
    let n = left.iter().sum();
    coder.put(&model.splits[total], n);
    put_counts(model, coder, left, n);
    put_counts(model, coder, right, total - n);
}

fn get_counts(model: &Model, coder: &mut Decoder<'_>, counts: &mut [usize], total: usize) {
    if counts.len() == 1 {
        counts[0] = total;
        return;
    }
    let (left, right) = counts.split_at_mut(counts.len() / 2);
    let n = coder.get(&model.splits[total]);
    get_counts(model, coder, left, n);
    get_counts(model, coder, right, total - n);
}

// The first two bytes are scratch for the prefix carried by the directory.
// Both newly encoded lists and already compressed lists use this same header.
fn encode_page(
    k: u8,
    counts: [usize; LISTS],
    coder: &mut Encoder,
    dst: &mut Vec<u8>,
    mut append: impl FnMut(usize, Shape, &mut Vec<u8>) -> Result<u16>,
) -> Result<Token> {
    let model = &*MODEL;
    let count = counts.iter().sum();
    if count > MAX {
        return Err(invalid("indexed page requires raw lists"));
    }
    let page = model.page(k, count);
    let shapes = counts.map(|n| model.list(k, n));
    let size = shapes.iter().map(|s| s.bytes).sum();
    let header = page
        .bytes
        .checked_sub(size)
        .ok_or_else(|| invalid("indexed page length overflow"))?;
    dst.clear();
    dst.try_reserve(page.bytes + 2)
        .map_err(std::io::Error::other)?;
    dst.resize(header + 2, 0);
    coder.start(page.radix);
    put_counts(model, coder, &counts, count);
    for (i, shape) in shapes.into_iter().enumerate() {
        let prefix = append(i, shape, dst)?;
        coder.uniform(prefix, shape.radix);
    }
    let prefix = coder.finish(dst, size * 8)?;
    Ok(Token { count, prefix })
}

impl PageEncoder {
    /// Lists must be ordered within a standard region. Region and member
    /// identity are implicit in their position, so only the low k+6 bits are stored.
    pub(super) fn encode(
        &mut self,
        k: u8,
        lists: [&[u64]; LISTS],
        dst: &mut Vec<u8>,
    ) -> Result<Token> {
        let model = &*MODEL;
        let bits = k + 6;
        for values in lists {
            if !(1..=LIST_LIMIT).contains(&values.len())
                || values[0] >> bits != values[values.len() - 1] >> bits
                || values.windows(2).any(|w| w[1] <= w[0])
            {
                return Err(invalid("invalid indexed list"));
            }
        }
        let counts = lists.map(<[u64]>::len);
        let count = counts.iter().sum::<usize>();
        if count > MAX {
            // Atypical dense pages have a deterministic, bounded escape.
            dst.clear();
            let mask = (1u64 << bits) - 1;
            for n in counts {
                dst.extend_from_slice(&(n as u16).to_le_bytes());
            }
            for &v in lists.into_iter().flatten() {
                dst.extend_from_slice(&(v & mask).to_le_bytes());
            }
            return Ok(Token { count, prefix: 0 });
        }
        let token = encode_page(k, counts, &mut self.outer, dst, |i, shape, dst| {
            self.inner.start(shape.radix);
            self.list.clear();
            self.list.resize(shape.bytes + 2, 0);
            let prefix = tree::encode(model, k, lists[i], &mut self.inner, &mut self.list)?;
            dst.extend_from_slice(&self.list[2..]);
            Ok(prefix)
        })?;
        dst.copy_within(2.., 0);
        dst.truncate(dst.len() - 2);
        Ok(token)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct List<'a> {
    pub count: usize,
    prefix: u16,
    body: &'a [u8],
    raw: bool,
}

/// Join compressed lists from the same k. The caller writes only dst[2..].
pub(super) fn join(
    k: u8,
    lists: [List<'_>; LISTS],
    coder: &mut Encoder,
    dst: &mut Vec<u8>,
) -> Result<Token> {
    let counts = lists.map(|list| list.count);
    encode_page(k, counts, coder, dst, |i, shape, dst| {
        let list = lists[i];
        if list.raw || list.body.len() != shape.bytes || u32::from(list.prefix) >= shape.radix {
            return Err(invalid("invalid indexed list for assembly"));
        }
        dst.extend_from_slice(list.body);
        Ok(list.prefix)
    })
}

impl List<'_> {
    pub fn decode(&self, k: u8, base: u64, dst: &mut Vec<u64>) -> Result<()> {
        if !self.raw {
            return tree::decode(&MODEL, k, base, self.count, self.prefix, self.body, dst);
        }
        let mut last = None;
        for word in self.body.as_chunks::<8>().0 {
            let value = u64::from_le_bytes(*word);
            if value >= 1u64 << (k + 6) || last.is_some_and(|x| x >= value) {
                return Err(invalid("invalid raw indexed value"));
            }
            dst.push(base + value);
            last = Some(value);
        }
        Ok(())
    }
}

pub(super) fn split(k: u8, token: Token, body: &[u8]) -> Result<[List<'_>; LISTS]> {
    if !(LISTS..=LIMIT).contains(&token.count) {
        return Err(invalid("indexed page count out of bounds"));
    }
    let model = &*MODEL;
    let shape = model.page(k, token.count);
    if body.len() != shape.bytes || u32::from(token.prefix) >= shape.radix {
        return Err(invalid("invalid indexed page"));
    }
    let mut counts = [0; LISTS];
    let mut lists = [List::default(); LISTS];
    let mut end = body.len();
    if token.count > MAX {
        let (sizes, payload) = body.split_at(2 * LISTS);
        for (n, &word) in counts.iter_mut().zip(sizes.as_chunks::<2>().0) {
            *n = u16::from_le_bytes(word) as usize;
        }
        if counts.iter().any(|&n| !(1..=LIST_LIMIT).contains(&n))
            || counts.iter().sum::<usize>() != token.count
        {
            return Err(invalid("invalid raw indexed counts"));
        }
        let mut data = payload;
        for (list, count) in lists.iter_mut().zip(counts) {
            let (bytes, rest) = data.split_at(8 * count);
            *list = List {
                count,
                prefix: 0,
                body: bytes,
                raw: true,
            };
            data = rest;
        }
    } else {
        let mut coder = Decoder::block(body, token.prefix, shape.radix)?;
        get_counts(model, &mut coder, &mut counts, token.count);
        if counts.contains(&0) {
            return Err(invalid("empty indexed list"));
        }
        let shapes = counts.map(|n| model.list(k, n));
        for (list, shape) in lists.iter_mut().zip(shapes) {
            list.prefix = coder.uniform(shape.radix);
        }
        // The arithmetic decoder may look ahead into a list. Its final
        // interval must still leave every bit of every list independently usable.
        for ((list, shape), count) in lists.iter_mut().zip(shapes).zip(counts).rev() {
            let start = end
                .checked_sub(shape.bytes)
                .ok_or_else(|| invalid("truncated indexed list"))?;
            list.count = count;
            list.body = &body[start..end];
            end = start;
        }
        coder.finish((body.len() - end) * 8)?;
    }
    Ok(lists)
}
