//! Log2 microsecond latency histograms.
//!
//! Bucket 0 holds 0 µs and bucket `n` holds `2^(n-1)..2^n` µs. The top bucket,
//! [`TOP_BUCKET`], is open-ended: it holds everything from `2^23` µs (about
//! 8.4 s) up. A percentile reads as the upper bound of its bucket, so it is
//! never below the true value and at most twice it.

use serde::Serialize;

/// The highest bucket; it also holds every slower sample.
pub const TOP_BUCKET: u8 = 24;
/// The number of buckets, `0..=TOP_BUCKET`.
pub const BUCKETS: usize = TOP_BUCKET as usize + 1;

/// The bucket that holds a latency of `micros`.
pub fn bucket(micros: u64) -> u8 {
    ((u64::BITS - micros.leading_zeros()) as u8).min(TOP_BUCKET)
}

/// The largest latency bucket `bucket` holds, in µs. The open-ended top
/// bucket reports `2^24 - 1`.
pub fn bucket_ceiling_us(bucket: u8) -> u64 {
    (1u64 << bucket.min(TOP_BUCKET)) - 1
}

/// Sample counts per bucket. Fixed-size, so recording never allocates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Histogram {
    counts: [u64; BUCKETS],
}

/// A histogram's readout; every latency is a bucket upper bound in µs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub samples: u64,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub p99_us: Option<u64>,
    pub max_us: Option<u64>,
}

impl Histogram {
    /// Counts read back from storage. A bucket above the top one, from a
    /// wider older layout, folds into the top bucket.
    pub fn from_buckets(buckets: impl IntoIterator<Item = (u8, u64)>) -> Self {
        let mut histogram = Self::default();
        for (bucket, count) in buckets {
            let slot = &mut histogram.counts[usize::from(bucket.min(TOP_BUCKET))];
            *slot = slot.saturating_add(count);
        }
        histogram
    }

    pub fn record(&mut self, micros: u64) {
        let slot = &mut self.counts[usize::from(bucket(micros))];
        *slot = slot.saturating_add(1);
    }

    pub fn add(&mut self, other: &Self) {
        for (slot, count) in self.counts.iter_mut().zip(other.counts) {
            *slot = slot.saturating_add(count);
        }
    }

    /// The non-empty buckets, lowest first.
    pub fn buckets(&self) -> impl Iterator<Item = (u8, u64)> + '_ {
        (0..=TOP_BUCKET)
            .zip(self.counts)
            .filter(|(_, count)| *count > 0)
    }

    pub fn samples(&self) -> u64 {
        self.counts
            .iter()
            .fold(0u64, |sum, count| sum.saturating_add(*count))
    }

    pub fn is_empty(&self) -> bool {
        self.samples() == 0
    }

    /// The nearest-rank `percent` percentile, or `None` with no samples.
    pub fn percentile_us(&self, percent: u8) -> Option<u64> {
        let samples = self.samples();
        if samples == 0 {
            return None;
        }
        let rank = (samples.saturating_mul(u64::from(percent.min(100))))
            .div_ceil(100)
            .max(1);
        let mut seen = 0u64;
        self.buckets().find_map(|(bucket, count)| {
            seen = seen.saturating_add(count);
            (seen >= rank).then(|| bucket_ceiling_us(bucket))
        })
    }

    pub fn max_us(&self) -> Option<u64> {
        self.buckets()
            .last()
            .map(|(bucket, _)| bucket_ceiling_us(bucket))
    }

    pub fn summary(&self) -> Summary {
        Summary {
            samples: self.samples(),
            p50_us: self.percentile_us(50),
            p95_us: self.percentile_us(95),
            p99_us: self.percentile_us(99),
            max_us: self.max_us(),
        }
    }
}
