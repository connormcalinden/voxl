//! Reed-Solomon parity over GF(256), polynomial 0x11d: from `k` data shards, any `k` of the
//! data and parity shards together bring the data back. The parity rows are a Cauchy matrix,
//! whose square parts can all be inverted.

/// Powers of 2, twice over so that two logarithms can be added without a modulo.
const EXP: [u8; 510] = {
    let mut exp = [0; 510];
    let (mut x, mut i) = (1u16, 0);
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        x <<= 1;
        if x > 255 {
            x ^= 0x11d;
        }
        i += 1;
    }
    exp
};

const LOG: [u8; 256] = {
    let mut log = [0; 256];
    let mut i = 0;
    while i < 255 {
        log[EXP[i] as usize] = i as u8;
        i += 1;
    }
    log
};

/// `a` must not be 0.
fn inverse(a: u8) -> u8 {
    EXP[255 - LOG[a as usize] as usize]
}

/// What data shard `data` counts for in parity shard `parity`, of a group of `k` data shards.
fn weight(k: usize, parity: usize, data: usize) -> u8 {
    // Never 0: a parity shard's number is above every data shard's.
    inverse((k + parity) as u8 ^ data as u8)
}

/// Fill the zeroed `parity` shards from the `data` ones, all of one length.
#[cfg(test)]
pub fn encode<'a>(data: impl ExactSizeIterator<Item = &'a [u8]>, parity: &mut [impl AsMut<[u8]>]) {
    let k = data.len();
    debug_assert!(k + parity.len() <= 256);
    for (j, shard) in data.enumerate() {
        for (i, sum) in parity.iter_mut().enumerate() {
            add_scaled(sum.as_mut(), shard, weight(k, i, j));
        }
    }
}

/// `sum ^= shard * by`, a whole shard at a time.
fn add_scaled(sum: &mut [u8], shard: &[u8], by: u8) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2.
        return unsafe { add_scaled_avx2(sum, shard, by) };
    }
    add_scaled_any(sum, shard, by);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn add_scaled_avx2(sum: &mut [u8], shard: &[u8], by: u8) {
    add_scaled_any(sum, shard, by);
}

/// Multiplies bit by bit instead of with a table, which compilers turn into vector code on
/// every processor.
#[inline(always)]
fn add_scaled_any(sum: &mut [u8], shard: &[u8], by: u8) {
    let bits: [u8; 8] = std::array::from_fn(|n| 0u8.wrapping_sub(by >> n & 1));
    for (sum, &byte) in sum.iter_mut().zip(shard) {
        let (mut x, mut product) = (byte, 0);
        for bit in bits {
            product ^= x & bit;
            x = (x << 1) ^ (0x1d & 0u8.wrapping_sub(x >> 7));
        }
        *sum ^= product;
    }
}

/// Bring back the missing ones of the first `k` shards (the data; parity follows). False if
/// fewer than `k` are there. All must have one length.
pub fn reconstruct(shards: &mut [Option<Vec<u8>>], k: usize) -> bool {
    let missing: Vec<usize> = (0..k).filter(|&j| shards[j].is_none()).collect();
    let rows: Vec<usize> = (k..shards.len())
        .filter(|&i| shards[i].is_some())
        .take(missing.len())
        .collect();
    let n = missing.len();
    if rows.len() < n {
        return false;
    }
    // What the missing shards alone add up to in each parity shard.
    let sums: Vec<Vec<u8>> = rows
        .iter()
        .map(|&row| {
            let mut sum = shards[row].clone()?;
            for (j, shard) in shards[..k].iter().enumerate() {
                if let Some(shard) = shard {
                    add_scaled(&mut sum, shard, weight(k, row - k, j));
                }
            }
            Some(sum)
        })
        .collect::<Option<_>>()
        .unwrap_or_default();
    if sums.len() != n {
        return false;
    }
    // Gauss-Jordan on [weights | identity]; the right half becomes the inverse.
    let mut m: Vec<Vec<u8>> = (0..n)
        .map(|r| {
            let weights = missing.iter().map(|&j| weight(k, rows[r] - k, j));
            weights.chain((0..n).map(|c| (c == r) as u8)).collect()
        })
        .collect();
    for col in 0..n {
        // No row swaps: every leading part of a Cauchy matrix can be inverted too.
        let mut pivot = vec![0; 2 * n];
        add_scaled(&mut pivot, &m[col], inverse(m[col][col]));
        for (r, row) in m.iter_mut().enumerate() {
            if r != col {
                let by = row[col];
                add_scaled(row, &pivot, by);
            }
        }
        m[col] = pivot;
    }
    for (row, &j) in m.iter().zip(&missing) {
        let mut shard = vec![0; sums[0].len()];
        for (sum, &by) in sums.iter().zip(&row[n..]) {
            add_scaled(&mut shard, sum, by);
        }
        shards[j] = Some(shard);
    }
    true
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A small seeded generator (splitmix64), so failures repeat.
    pub struct Rng(pub u64);

    impl Rng {
        pub fn draw(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        pub fn below(&mut self, n: usize) -> usize {
            (self.draw() % n as u64) as usize
        }

        pub fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.draw() as u8).collect()
        }
    }

    /// Multiplication as the schoolbook does it.
    pub fn times(a: u8, b: u8) -> u8 {
        let (mut a, mut product) = (a as u16, 0);
        for n in 0..8 {
            if b >> n & 1 == 1 {
                product ^= a;
            }
            a <<= 1;
            if a > 255 {
                a ^= 0x11d;
            }
        }
        product as u8
    }

    #[allow(dead_code)]
    pub fn weights(k: usize, parity: usize) -> Vec<Vec<u8>> {
        (0..parity)
            .map(|i| (0..k).map(|j| weight(k, i, j)).collect())
            .collect()
    }

    #[test]
    fn multiplies_right_for_every_pair() {
        let all: Vec<u8> = (0..=255).collect();
        for by in 0..=255 {
            let want: Vec<u8> = all.iter().map(|&a| times(a, by)).collect();
            for add in [add_scaled, add_scaled_any] {
                let mut sum = vec![0; 256];
                add(&mut sum, &all, by);
                assert_eq!(sum, want, "times {by}");
                // Added to what was there, so twice is nothing.
                add(&mut sum, &all, by);
                assert_eq!(sum, vec![0; 256]);
            }
            if by > 0 {
                assert_eq!(times(by, inverse(by)), 1);
            }
        }
    }

    #[test]
    fn any_k_shards_bring_the_data_back() {
        let mut rng = Rng(1);
        for round in 0..600 {
            // The largest group now and then, small ones mostly.
            let most = if round % 20 == 0 { 32 } else { 8 };
            let (k, m) = (1 + rng.below(most), rng.below(most + 1));
            let len = 1 + rng.below(70);
            let data: Vec<Vec<u8>> = (0..k).map(|_| rng.bytes(len)).collect();
            let mut parity = vec![vec![0; len]; m];
            encode(data.iter().map(Vec::as_slice), &mut parity);
            let all: Vec<_> = data.iter().cloned().chain(parity).map(Some).collect();

            let lost = |n: usize, rng: &mut Rng| {
                let mut some = all.clone();
                let mut left = n;
                while left > 0 {
                    left -= some[rng.below(k + m)].take().is_some() as usize;
                }
                some
            };
            let mut some = lost(m, &mut rng);
            assert!(reconstruct(&mut some, k));
            let back: Vec<_> = some.into_iter().take(k).map(Option::unwrap).collect();
            assert_eq!(back, data, "{k}+{m}");

            assert!(!reconstruct(&mut lost(m + 1, &mut rng), k));
        }
    }
}
