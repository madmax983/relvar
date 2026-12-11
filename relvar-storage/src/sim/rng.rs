//! The simulation's only source of randomness.

/// `SplitMix64`: a tiny, fast, seedable generator.
///
/// Everything random in a simulation (fault injection, crash outcomes,
/// workload choices) draws from one of these, so a run is a pure function
/// of its seed. It is not cryptographic and does not need to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimRng(u64);

impl SimRng {
    /// A generator that yields the same sequence for the same `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next 64 random bits.
    pub const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..n`, or `0` when `n` is `0`.
    pub const fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }

    /// True with probability `bp` / 10 000 (basis points). `0` never,
    /// `10_000` or more always.
    pub const fn chance_bp(&mut self, bp: u32) -> bool {
        self.below(10_000) < bp as u64
    }

    /// An independent generator derived from this one, for a separate
    /// stream (e.g. the workload versus the disks) that stays stable when
    /// the other stream's draws change.
    #[must_use]
    pub const fn fork(&mut self) -> Self {
        Self(self.next_u64())
    }
}
