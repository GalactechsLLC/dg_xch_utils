//! Integer probability tables shared by the indexed writer and reader.
//! A page is sixteen consecutive (Chia region, group member) lists. The
//! outer code stores their counts. Each list can then be read independently.
use std::sync::LazyLock;

pub(in crate::packed) const LISTS: usize = 16;
pub(in crate::packed) const MEAN: usize = 64 * LISTS;
pub(in crate::packed) const MAX: usize = 2 * MEAN;
pub(in crate::packed) const LOG: u32 = 22;
pub(in crate::packed) const SCALE: u32 = 1 << LOG;
pub(in crate::packed) const LOOKUP_BITS: u32 = 12;
pub(in crate::packed) static MODEL: LazyLock<Model> = LazyLock::new(Model::new);

/// Cumulative counts. Far tails have frequency two and need no table entries.
pub(in crate::packed) struct Row {
    first: usize,
    cuts: Box<[u32]>,
    pub(in crate::packed) symbols: usize,
    pub(in crate::packed) hints: Box<[u16]>,
}

impl Row {
    pub(in crate::packed) fn poisson(mean: usize) -> Self {
        let mut weights = vec![0; MAX + 2];
        weights[mean] = 1u64 << 52;
        for i in (1..=mean).rev() {
            weights[i - 1] = weights[i] * i as u64 / mean as u64;
        }
        for i in mean + 1..=MAX {
            weights[i] = weights[i - 1] * mean as u64 / i as u64;
        }
        Self::new(&weights)
    }

    pub(in crate::packed) fn new(weights: &[u64]) -> Self {
        let symbols = weights.len();
        let first = weights.iter().position(|&w| w != 0).unwrap_or(0);
        let last = weights.iter().rposition(|&w| w != 0).unwrap_or(0);
        let sum: u128 = weights.iter().copied().map(u128::from).sum();
        // Reserving two units keeps every subdivision nonempty after
        // rounding both the cumulative frequencies and the range.
        let mass = u128::from(SCALE - 2 * symbols as u32);
        let mut acc = 0u128;
        let mut cuts = Vec::with_capacity(last - first + 2);
        cuts.push(2 * first as u32);
        for (j, &w) in weights.iter().enumerate().take(last + 1).skip(first) {
            acc += u128::from(w);
            cuts.push(2 * (j as u32 + 1) + ((mass * acc + sum / 2) / sum) as u32);
        }
        let mut row = Self {
            first,
            cuts: cuts.into_boxed_slice(),
            symbols,
            hints: Box::default(),
        };
        if symbols >= 5 {
            let mut n = 0;
            row.hints = (0..256)
                .map(|x| {
                    while row.cut(n + 1) <= x << (LOG - 8) {
                        n += 1;
                    }
                    n as u16
                })
                .collect();
        }
        row
    }

    #[inline]
    pub(in crate::packed) fn cut(&self, j: usize) -> u32 {
        if let Some(c) = self.cuts.get(j.wrapping_sub(self.first)) {
            *c
        } else if j < self.first {
            2 * j as u32
        } else {
            SCALE - 2 * (self.symbols - j) as u32
        }
    }
}

/// A block has an integral number of body bytes and a small integer in
/// [0, radix) stored one level up. Both sizes follow solely from its count.
#[derive(Clone, Copy, Debug)]
pub(in crate::packed) struct Shape {
    pub(in crate::packed) bytes: usize,
    pub(in crate::packed) radix: u32,
}

#[derive(Clone, Copy)]
struct Factorial {
    exponent: usize,
    mantissa: u64,
}

impl Factorial {
    fn shape(self, bits: u32, n: usize, numerator: u128, denominator: u128) -> Shape {
        if n == 0 {
            return Shape { bytes: 0, radix: 1 };
        }
        // The binary splits telescope to probability n! / 2^(bits*n).
        // Keep the parent radix in [256, 65535]. This makes the initial
        // range at least 2^24 and bounds both rounding and interval losses.
        let full = n * bits as usize - self.exponent;
        let mut bytes = (full - 9) / 8;
        let scaled = numerator << (63 + full - 8 * bytes);
        let mut radix = scaled.div_ceil(denominator * u128::from(self.mantissa)) as u32;
        if radix > u32::from(u16::MAX) {
            bytes += 1;
            radix = radix.div_ceil(256);
        }
        Shape { bytes, radix }
    }
}

pub(in crate::packed) struct Model {
    pub(in crate::packed) splits: Vec<Row>,
    pub(in crate::packed) counts: Row,
    pub(in crate::packed) guess: Vec<u16>,
    shapes: [Vec<[Shape; 2]>; 11],
}

impl Model {
    fn new() -> Self {
        let mut splits = Vec::with_capacity(MAX + 1);
        let mut factorials = Vec::with_capacity(MAX + 1);
        let mut factorial = Factorial {
            exponent: 0,
            mantissa: 1 << 63,
        };
        for n in 0..=MAX {
            // Binomial(n, 1/2), normalized from the mode outwards. All
            // rounding, including the factorial representation, is fixed.
            let mut weights = vec![0; n + 1];
            let mut w = 1u64 << 52;
            for i in (0..=n / 2).rev() {
                weights[i] = w;
                weights[n - i] = w;
                w = w * i as u64 / (n - i + 1) as u64;
            }
            splits.push(Row::new(&weights));
            if n > 0 {
                let product = u128::from(factorial.mantissa) * n as u128;
                let shift = 64 - product.leading_zeros();
                factorial.mantissa = (product >> shift) as u64;
                factorial.exponent += shift as usize;
            }
            factorials.push(factorial);
        }
        // Poisson(MEAN), followed by an escape for counts above MAX.
        let counts = Row::poisson(MEAN);
        let mut symbol = 0;
        let guess = (0..1u32 << LOOKUP_BITS)
            .map(|x| {
                while counts.cut(symbol + 1) <= x << (LOG - LOOKUP_BITS) {
                    symbol += 1;
                }
                symbol as u16
            })
            .collect();
        // Hoist integer factorial division out of random reads. The same
        // small tables serve every open plot, including different groups.
        let shapes = std::array::from_fn(|i| {
            let k = 18 + i as u32;
            factorials
                .iter()
                .copied()
                .enumerate()
                .map(|(n, f)| {
                    [
                        // For up to 34 levels of binary splits, the sum of
                        // (node size + 1) across internal nodes is bounded by 51n.
                        // For n <= 2048, reserving frequencies costs < 1+n/30000.
                        f.shape(k + 6, n, 30000 + n as u128, 30000),
                        // For radix r, rounding and subdivision cost at most
                        // (r/(r-1))/(1-r/2^24) < 1.004. All sixteen factors
                        // including the four count levels cost < 1.075.
                        // The product of the list margins 1+n_i/30000 is
                        // bounded by 30000/(30000-sum(n_i)).
                        f.shape(k + 10, n, 32250, 30000 - n as u128),
                    ]
                })
                .collect()
        });
        Self {
            splits,
            counts,
            guess,
            shapes,
        }
    }

    pub(in crate::packed) fn list(&self, k: u8, n: usize) -> Shape {
        self.shapes[usize::from(k - 18)][n][0]
    }

    pub(in crate::packed) fn page(&self, k: u8, n: usize) -> Shape {
        if n > MAX {
            // Oversized pages have explicit u16 list counts and u64 values.
            return Shape {
                bytes: LISTS * 2 + n * 8,
                radix: 1,
            };
        }
        self.shapes[usize::from(k - 18)][n][1]
    }
}
