//! Chia's HF2 interned CLVM serialization. Pair references index previously
//! constructed pairs. Both traversal and tree hashing preserve DAG sharing.
use crate::blockchain::sized_bytes::Bytes32;
use crate::clvm::sexp::{AtomBuf, PairBuf, SExp};
use crate::curry_and_treehash::{shatree_atom, shatree_pair};
use crate::errors::ClvmError;
use std::collections::HashMap;
use std::sync::Arc;

pub const MAGIC: &[u8; 6] = b"\xfd\xff2026";

fn invalid() -> ClvmError {
    ClvmError::SerializationError("invalid 2026 CLVM serialization".into())
}

pub fn max_blob_size(max_cost: u64, cost_per_byte: u64) -> usize {
    let Some(vbytes) = max_cost.checked_div(cost_per_byte) else {
        return usize::MAX;
    };
    let bytes = if vbytes <= (1 << 20) + 1 {
        vbytes * 4 / 3 + 9 + MAGIC.len() as u64
    } else if let Some(w) = (1..=8).find(|w| vbytes < 1 << (7 * w - 1)) {
        vbytes
            .saturating_mul(w)
            .saturating_add(3 * w + MAGIC.len() as u64)
    } else {
        return usize::MAX;
    };
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

fn varint(bytes: &mut &[u8]) -> Result<i64, ClvmError> {
    let (&first, rest) = bytes.split_first().ok_or_else(invalid)?;
    let extra = first.leading_ones();
    if extra >= 8 {
        return Err(invalid());
    }
    let (tail, remaining) = rest.split_at_checked(extra as usize).ok_or_else(invalid)?;
    let mut v = i64::from(first & (0x7f >> extra));
    for b in tail {
        v = (v << 8) | i64::from(*b);
    }
    *bytes = remaining;
    let shift = 64 - 7 * (extra + 1);
    Ok((v << shift) >> shift)
}

fn put_varint(buf: &mut Vec<u8>, v: i64) -> Result<(), ClvmError> {
    let magnitude = if v < 0 { !v } else { v };
    let width = (1..=8u32)
        .find(|n| magnitude < 1i64 << (7 * n - 1))
        .ok_or_else(invalid)?;
    let mut field = v.to_be_bytes();
    let start = 8 - width as usize;
    let mask = 0xffu8 >> (width - 1);
    field[start] = (field[start] & (mask >> 1)) | !mask;
    buf.extend_from_slice(&field[start..]);
    Ok(())
}

enum Node {
    Atom(Arc<Vec<u8>>),
    Pair(usize, usize),
}

#[derive(Default)]
struct Table {
    nodes: Vec<Node>,
    atoms: HashMap<Vec<u8>, usize>,
    pairs: HashMap<(usize, usize), usize>,
}

impl Table {
    fn atom(&mut self, bytes: &[u8]) -> usize {
        if let Some(id) = self.atoms.get(bytes) {
            return *id;
        }
        let id = self.nodes.len();
        self.atoms.insert(bytes.to_vec(), id);
        self.nodes.push(Node::Atom(Arc::new(bytes.to_vec())));
        id
    }
    fn pair(&mut self, l: usize, r: usize) -> usize {
        if let Some(id) = self.pairs.get(&(l, r)) {
            return *id;
        }
        let id = self.nodes.len();
        self.nodes.push(Node::Pair(l, r));
        self.pairs.insert((l, r), id);
        id
    }
    fn from_sexp(root: &SExp) -> Result<(Self, usize), ClvmError> {
        let mut table = Self::default();
        let mut memo = HashMap::new();
        let mut work = vec![(root, false)];
        while let Some((node, visited)) = work.pop() {
            let address = std::ptr::from_ref(node);
            if memo.contains_key(&address) {
                continue;
            }
            let id = match node {
                SExp::Atom(a) => table.atom(a.as_ref()),
                SExp::Pair(p) if visited => table.pair(
                    *memo
                        .get(&std::ptr::from_ref(p.first()))
                        .ok_or_else(invalid)?,
                    *memo
                        .get(&std::ptr::from_ref(p.rest()))
                        .ok_or_else(invalid)?,
                ),
                SExp::Pair(p) => {
                    work.push((node, true));
                    work.push((p.rest(), false));
                    work.push((p.first(), false));
                    continue;
                }
            };
            memo.insert(address, id);
        }
        Ok((
            table,
            *memo.get(&std::ptr::from_ref(root)).ok_or_else(invalid)?,
        ))
    }
    fn weight(n: &Node) -> u64 {
        match n {
            Node::Atom(a) => a.len() as u64 + 2,
            Node::Pair(_, _) => 3,
        }
    }
}

pub struct Decoded {
    pub tree: SExp<'static>,
    pub tree_hash: Bytes32,
    pub vbytes: u64,
}

pub fn decode(blob: &[u8], limit: usize) -> Result<Decoded, ClvmError> {
    if blob.len() > limit {
        return Err(invalid());
    }
    let mut bytes = blob.strip_prefix(MAGIC).ok_or_else(invalid)?;
    let groups = usize::try_from(varint(&mut bytes)?).map_err(|_| invalid())?;
    let mut table = Table::default();
    let mut atoms = Vec::new();
    for _ in 0..groups {
        let n = varint(&mut bytes)?;
        let size = usize::try_from(n.unsigned_abs()).map_err(|_| invalid())?;
        let count = if n < 0 {
            usize::try_from(varint(&mut bytes)?).map_err(|_| invalid())?
        } else {
            1
        };
        let length = size.checked_mul(count).ok_or_else(invalid)?;
        if size == 0 || count == 0 {
            return Err(invalid());
        }
        let (data, remaining) = bytes.split_at_checked(length).ok_or_else(invalid)?;
        for value in data.chunks_exact(size) {
            atoms.push(table.atom(value));
        }
        bytes = remaining;
    }
    let count = usize::try_from(varint(&mut bytes)?).map_err(|_| invalid())?;
    if count == 0 || count > bytes.len() {
        return Err(invalid());
    }
    let mut stack = Vec::new();
    let mut pairs = Vec::new();
    for _ in 0..count {
        let instruction = varint(&mut bytes)?;
        let node = match instruction {
            0 => table.atom(&[]),
            1 | -1 => {
                let b = stack.pop().ok_or_else(invalid)?;
                let a = stack.pop().ok_or_else(invalid)?;
                let id = if instruction == 1 {
                    table.pair(a, b)
                } else {
                    table.pair(b, a)
                };
                pairs.push(id);
                id
            }
            n if n >= 2 => *atoms
                .get(usize::try_from(n - 2).map_err(|_| invalid())?)
                .ok_or_else(invalid)?,
            n => *pairs
                .get(usize::try_from(-n - 2).map_err(|_| invalid())?)
                .ok_or_else(invalid)?,
        };
        stack.push(node);
    }
    let [root] = stack.as_slice() else {
        return Err(invalid());
    };
    // Every constructed pair belongs to the final stack result. Atom tables
    // may also contain unused entries, which carry no consensus byte cost.
    let mut used = vec![false; table.nodes.len()];
    used[*root] = true;
    for entry in table.nodes.iter().enumerate().rev() {
        let (id, node) = entry;
        if used[id]
            && let Node::Pair(l, r) = node
        {
            used[*l] = true;
            used[*r] = true;
        }
    }
    let mut vbytes = 0;
    let mut trees: Vec<Option<(Arc<SExp<'static>>, Bytes32)>> =
        Vec::with_capacity(table.nodes.len());
    for (node, used) in table.nodes.iter().zip(used) {
        if !used {
            trees.push(None);
            continue;
        }
        vbytes += Table::weight(node);
        let item = match node {
            Node::Atom(a) => (SExp::Atom(AtomBuf::Owned(a.clone())), shatree_atom(a)),
            Node::Pair(l, r) => {
                let (left, lh) = trees[*l].as_ref().ok_or_else(invalid)?;
                let (right, rh) = trees[*r].as_ref().ok_or_else(invalid)?;
                (
                    SExp::Pair(PairBuf::Owned((left.clone(), right.clone()))),
                    shatree_pair(lh, rh),
                )
            }
        };
        trees.push(Some((Arc::new(item.0), item.1)));
    }
    let (root, tree_hash) = trees[*root].take().ok_or_else(invalid)?;
    Ok(Decoded {
        tree: (*root).clone(),
        tree_hash,
        vbytes,
    })
}

pub fn vbytes(tree: &SExp) -> Result<u64, ClvmError> {
    Ok(Table::from_sexp(tree)?
        .0
        .nodes
        .iter()
        .map(Table::weight)
        .sum())
}

pub fn encode(tree: &SExp) -> Result<Vec<u8>, ClvmError> {
    let (table, root) = Table::from_sexp(tree)?;
    let mut refs = vec![0usize; table.nodes.len()];
    refs[root] = 1;
    for node in &table.nodes {
        if let Node::Pair(l, r) = node {
            refs[*l] += 1;
            refs[*r] += 1;
        }
    }
    let mut atoms: Vec<_> = table
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(id, node)| match node {
            Node::Atom(data) if !data.is_empty() => Some((id, data)),
            _ => None,
        })
        .collect();
    atoms.sort_by_key(|(id, a)| (std::cmp::Reverse(refs[*id]), a.len(), *id));
    let mut blob = MAGIC.to_vec();
    let lengths = |first: &(usize, &Arc<Vec<u8>>), second: &(usize, &Arc<Vec<u8>>)| {
        first.1.len() == second.1.len()
    };
    put_varint(&mut blob, atoms.chunk_by(lengths).count() as i64)?;
    let mut atom_index = vec![0i64; table.nodes.len()];
    let mut next = 2;
    for group in atoms.chunk_by(lengths) {
        let len = group[0].1.len() as i64;
        if group.len() == 1 {
            put_varint(&mut blob, len)?;
        } else {
            put_varint(&mut blob, -len)?;
            put_varint(&mut blob, group.len() as i64)?;
        }
        for &(id, data) in group {
            blob.extend_from_slice(data);
            atom_index[id] = next;
            next += 1;
        }
    }
    let mut work = vec![(root, false)];
    let mut built = HashMap::new();
    let mut instructions = Vec::new();
    let mut count = 0;
    while let Some((id, visited)) = work.pop() {
        let inst = match &table.nodes[id] {
            Node::Atom(_) => atom_index[id],
            Node::Pair(_, _) if visited => {
                built.insert(id, -2 - built.len() as i64);
                1
            }
            Node::Pair(l, r) => {
                if let Some(i) = built.get(&id) {
                    *i
                } else {
                    work.push((id, true));
                    work.push((*r, false));
                    work.push((*l, false));
                    continue;
                }
            }
        };
        put_varint(&mut instructions, inst)?;
        count += 1;
    }
    put_varint(&mut blob, count)?;
    blob.extend(instructions);
    Ok(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_encodings_charge_and_commit_to_the_shared_tree() {
        // chia-consensus 0.56.1 reencode_2026 fixtures, all (hello . hello).
        let canonical = [MAGIC.as_slice(), b"\x01\x05hello\x03\x02\x02\x01"].concat();
        for body in [
            b"\x01\x05hello\x03\x02\x02\x01\x00".as_slice(),
            b"\x01\x05hello\x80\x03\x02\x02\x01",
            b"\x01\x80\x05hello\x03\x02\x02\x01",
            b"\x01\x7b\x02hellohello\x03\x02\x03\x01",
            b"\x02\x05hello\x03abc\x03\x02\x02\x01",
            b"\x01\x05hello\x03\x02\x02\x7f",
        ] {
            let bytes = [MAGIC.as_slice(), body].concat();
            let decoded = decode(&bytes, bytes.len()).unwrap();
            assert_eq!(decoded.vbytes, 10);
            assert_eq!(
                decoded.tree_hash,
                shatree_pair(&shatree_atom(b"hello"), &shatree_atom(b"hello"))
            );
            assert_eq!(encode(&decoded.tree).unwrap(), canonical);
            assert!(decode(&bytes, bytes.len() - 1).is_err());
        }
    }

    #[test]
    fn shared_branches_remain_linear_in_size() {
        let mut wire = MAGIC.to_vec();
        wire.extend([0]);
        put_varint(&mut wire, 3 + 2 * 256).unwrap();
        wire.extend([0, 0, 1]);
        for depth in 0..256 {
            put_varint(&mut wire, -2 - depth).unwrap();
            wire.push(1);
        }
        let d = decode(&wire, wire.len()).unwrap();
        assert_eq!(d.vbytes, 2 + 3 * 257);
        assert_eq!(encode(&d.tree).unwrap(), wire);
        assert_eq!(vbytes(&d.tree).unwrap(), d.vbytes);
    }

    #[test]
    fn malformed_counts_refs_and_stack_fail() {
        for body in [
            &[1, 0][..],
            &[1, 0x7f, 0],
            &[0, 1, 0x7e],
            &[0, 1, 2],
            &[0, 2, 0, 0],
            &[0, 1, 1],
            &[0xff],
            &[1, 5, 1],
        ] {
            assert!(decode(&[MAGIC.as_slice(), body].concat(), 128).is_err());
        }
    }
}
