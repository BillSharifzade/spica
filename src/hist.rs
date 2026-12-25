//! A high-dynamic-range histogram of latencies in microseconds.
//!
//! Values below 256 are stored exactly. Above that, every power of two is split
//! into 128 equal buckets, so a bucket is never wider than 1/128 of the values it
//! holds. The layout is fixed, which makes a
//! histogram a flat array of counters: recording is a shift and an increment, and
//! two histograms merge by adding arrays.
//!
//! Memory is constant: [`BUCKETS`] counters whatever the number or spread of
//! samples.

/// Bits of precision: the relative width of a bucket is at most `2^-PRECISION_BITS`.
pub const PRECISION_BITS: u32 = 7;
const SUB: u64 = 1 << PRECISION_BITS;
/// Largest value tracked, in microseconds (about 71 minutes). Larger values are clamped.
pub const MAX_VALUE: u64 = (1 << 32) - 1;
/// Number of buckets in every histogram.
pub const BUCKETS: usize = ((32 - PRECISION_BITS as usize) + 1) * SUB as usize;

/// Maximum relative error of any reported quantile against the exact one.
pub const MAX_RELATIVE_ERROR: f64 = 1.0 / SUB as f64;

/// Index of the bucket that holds `value` (clamped to [`MAX_VALUE`]).
#[must_use]
pub fn bucket_index(value: u64) -> usize {
    let v = value.min(MAX_VALUE);
    if v < SUB {
        return v as usize;
    }
    let msb = 63 - v.leading_zeros();
    let shift = msb - PRECISION_BITS;
    (((u64::from(shift) + 1) * SUB) + ((v >> shift) - SUB)) as usize
}

/// Inclusive `(low, high)` range of values held by bucket `index`.
#[must_use]
pub fn bucket_range(index: usize) -> (u64, u64) {
    let index = index.min(BUCKETS - 1) as u64;
    if index < SUB {
        return (index, index);
    }
    let shift = index / SUB - 1;
    let mantissa = SUB + index % SUB;
    let low = mantissa << shift;
    (low, low + (1 << shift) - 1)
}

/// Fixed-size latency histogram. See the module documentation.
#[derive(Clone, PartialEq, Eq)]
pub struct Histogram {
    counts: Box<[u64]>,
    total: u64,
    min: u64,
    max: u64,
    sum: u128,
}

impl std::fmt::Debug for Histogram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Histogram").field("count", &self.total).field("min", &self.min()).field("max", &self.max).finish()
    }
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    #[must_use]
    pub fn new() -> Self {
        Self { counts: vec![0; BUCKETS].into_boxed_slice(), total: 0, min: u64::MAX, max: 0, sum: 0 }
    }

    pub fn record(&mut self, value: u64) {
        self.record_n(value, 1);
    }

    /// Record `n` samples of `value`.
    pub fn record_n(&mut self, value: u64, n: u64) {
        if n == 0 {
            return;
        }
        let v = value.min(MAX_VALUE);
        if let Some(c) = self.counts.get_mut(bucket_index(v)) {
            *c = c.saturating_add(n);
        }
        self.total = self.total.saturating_add(n);
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.sum = self.sum.saturating_add(u128::from(v) * u128::from(n));
    }

    /// Add every sample of `other` to `self`. The result equals recording both
    /// sample sets into one histogram.
    pub fn merge(&mut self, other: &Histogram) {
        if other.total == 0 {
            return;
        }
        for (a, b) in self.counts.iter_mut().zip(other.counts.iter()) {
            *a = a.saturating_add(*b);
        }
        self.total = self.total.saturating_add(other.total);
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        self.sum = self.sum.saturating_add(other.sum);
    }

    pub fn clear(&mut self) {
        self.counts.fill(0);
        self.total = 0;
        self.min = u64::MAX;
        self.max = 0;
        self.sum = 0;
    }

    #[must_use]
    pub fn count(&self) -> u64 {
        self.total
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Smallest recorded value, or 0 when empty.
    #[must_use]
    pub fn min(&self) -> u64 {
        if self.total == 0 { 0 } else { self.min }
    }

    #[must_use]
    pub fn max(&self) -> u64 {
        self.max
    }

    #[must_use]
    pub fn mean(&self) -> f64 {
        if self.total == 0 { 0.0 } else { self.sum as f64 / self.total as f64 }
    }

    /// The value at quantile `q` (0.0 to 1.0): the smallest bucket upper bound
    /// that covers at least `ceil(q * count)` samples, clamped to the recorded
    /// maximum. It is never below the exact quantile and at most
    /// [`MAX_RELATIVE_ERROR`] above it.
    #[must_use]
    pub fn quantile(&self, q: f64) -> u64 {
        if self.total == 0 {
            return 0;
        }
        let q = if q.is_nan() { 1.0 } else { q.clamp(0.0, 1.0) };
        let rank = ((q * self.total as f64).ceil() as u64).clamp(1, self.total);
        let mut seen = 0u64;
        for (i, &c) in self.counts.iter().enumerate() {
            seen += c;
            if seen >= rank {
                return bucket_range(i).1.clamp(self.min, self.max);
            }
        }
        self.max
    }

    /// Number of samples recorded in buckets that start at or below `value`.
    #[must_use]
    pub fn count_up_to(&self, value: u64) -> u64 {
        self.counts.iter().take(bucket_index(value) + 1).sum()
    }

    /// Non-empty buckets as `(low, high, count)`, in increasing order.
    pub fn buckets(&self) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
        self.counts.iter().enumerate().filter(|&(_, &c)| c > 0).map(|(i, &c)| {
            let (lo, hi) = bucket_range(i);
            (lo, hi, c)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn exact_quantile(sorted: &[u64], q: f64) -> u64 {
        let n = sorted.len();
        let rank = ((q * n as f64).ceil() as usize).clamp(1, n);
        sorted[rank - 1]
    }

    #[test]
    fn count_up_to_counts_buckets_that_start_at_or_below() {
        let mut h = Histogram::new();
        for v in [10, 20, 1_000, 5_000] {
            h.record(v);
        }
        assert_eq!(h.count_up_to(9), 0);
        assert_eq!(h.count_up_to(20), 2);
        assert_eq!(h.count_up_to(4_000), 3);
        assert_eq!(h.count_up_to(u64::MAX), 4);
    }

    #[test]
    fn small_values_are_exact() {
        let mut h = Histogram::new();
        for v in 0..256 {
            h.record(v);
        }
        for v in 0..256u64 {
            let q = (v + 1) as f64 / 256.0;
            assert_eq!(h.quantile(q), v);
        }
    }

    #[test]
    fn empty_histogram_is_all_zero() {
        let h = Histogram::new();
        assert_eq!((h.count(), h.min(), h.max(), h.quantile(0.5)), (0, 0, 0, 0));
        assert_eq!(h.mean(), 0.0);
    }

    #[test]
    fn values_beyond_range_are_clamped() {
        let mut h = Histogram::new();
        h.record(u64::MAX);
        assert_eq!(h.max(), MAX_VALUE);
        assert_eq!(h.quantile(1.0), MAX_VALUE);
    }

    #[test]
    fn layout_covers_the_whole_range() {
        assert_eq!(bucket_index(MAX_VALUE), BUCKETS - 1);
        assert_eq!(bucket_range(BUCKETS - 1).1, MAX_VALUE);
        assert_eq!(bucket_range(0), (0, 0));
        assert_eq!(bucket_range(255), (255, 255));
        assert_eq!(bucket_range(256), (256, 257));
    }

    #[test]
    fn nan_and_out_of_range_quantiles_do_not_panic() {
        let mut h = Histogram::new();
        h.record(10);
        h.record(20);
        assert_eq!(h.quantile(f64::NAN), 20);
        assert_eq!(h.quantile(-1.0), 10);
        assert_eq!(h.quantile(7.0), 20);
    }

    proptest! {
        #[test]
        fn bucket_contains_its_value(v in 0u64..=MAX_VALUE) {
            let (lo, hi) = bucket_range(bucket_index(v));
            prop_assert!(lo <= v && v <= hi);
            // The bucket is never wider than 1/128 of its lowest value.
            prop_assert!((hi - lo) as f64 <= lo as f64 * MAX_RELATIVE_ERROR);
        }

        #[test]
        fn buckets_are_contiguous(i in 0usize..BUCKETS - 1) {
            prop_assert_eq!(bucket_range(i).1 + 1, bucket_range(i + 1).0);
        }

        #[test]
        fn quantiles_stay_within_the_stated_relative_error(
            values in prop::collection::vec(1u64..=MAX_VALUE, 1..400),
            q in 0.0f64..=1.0,
        ) {
            let mut h = Histogram::new();
            for &v in &values {
                h.record(v);
            }
            let mut sorted = values.clone();
            sorted.sort_unstable();
            let exact = exact_quantile(&sorted, q);
            let got = h.quantile(q);
            prop_assert!(got >= exact, "got {got} below exact {exact}");
            prop_assert!(
                (got - exact) as f64 <= exact as f64 * MAX_RELATIVE_ERROR,
                "got {got}, exact {exact}"
            );
        }

        #[test]
        fn merging_equals_recording_together(
            a in prop::collection::vec(0u64..=MAX_VALUE, 0..200),
            b in prop::collection::vec(0u64..=MAX_VALUE, 0..200),
        ) {
            let (mut ha, mut hb, mut both) = (Histogram::new(), Histogram::new(), Histogram::new());
            for &v in &a { ha.record(v); both.record(v); }
            for &v in &b { hb.record(v); both.record(v); }
            ha.merge(&hb);
            prop_assert_eq!(ha, both);
        }

        #[test]
        fn merge_is_commutative_and_associative(
            a in prop::collection::vec(0u64..=MAX_VALUE, 0..60),
            b in prop::collection::vec(0u64..=MAX_VALUE, 0..60),
            c in prop::collection::vec(0u64..=MAX_VALUE, 0..60),
        ) {
            let build = |xs: &[u64]| {
                let mut h = Histogram::new();
                xs.iter().for_each(|&v| h.record(v));
                h
            };
            let (ha, hb, hc) = (build(&a), build(&b), build(&c));
            let mut ab = ha.clone(); ab.merge(&hb);
            let mut ba = hb.clone(); ba.merge(&ha);
            prop_assert_eq!(&ab, &ba);
            let mut ab_c = ab.clone(); ab_c.merge(&hc);
            let mut bc = hb.clone(); bc.merge(&hc);
            let mut a_bc = ha.clone(); a_bc.merge(&bc);
            prop_assert_eq!(ab_c, a_bc);
        }

        #[test]
        fn record_n_equals_repeated_record(v in 0u64..=MAX_VALUE, n in 0u64..50) {
            let mut a = Histogram::new();
            a.record_n(v, n);
            let mut b = Histogram::new();
            for _ in 0..n { b.record(v); }
            prop_assert_eq!(a, b);
        }

        #[test]
        fn count_min_max_are_exact(values in prop::collection::vec(0u64..=MAX_VALUE, 1..200)) {
            let mut h = Histogram::new();
            values.iter().for_each(|&v| h.record(v));
            prop_assert_eq!(h.count(), values.len() as u64);
            prop_assert_eq!(h.min(), *values.iter().min().unwrap_or(&0));
            prop_assert_eq!(h.max(), *values.iter().max().unwrap_or(&0));
            prop_assert_eq!(h.buckets().map(|(_, _, c)| c).sum::<u64>(), h.count());
        }

        #[test]
        fn quantiles_are_monotonic(
            values in prop::collection::vec(0u64..=MAX_VALUE, 1..100),
            q1 in 0.0f64..=1.0,
            q2 in 0.0f64..=1.0,
        ) {
            let mut h = Histogram::new();
            values.iter().for_each(|&v| h.record(v));
            let (lo, hi) = if q1 <= q2 { (q1, q2) } else { (q2, q1) };
            prop_assert!(h.quantile(lo) <= h.quantile(hi));
        }
    }
}
