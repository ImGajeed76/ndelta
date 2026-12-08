//! Floating-point functions that `core` lacks, the same on every platform (the platform's
//! `log2` differs between C libraries in the last bits, and decisions compare these values).
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

/// The base-2 logarithm of `x`: within a few units in the last place, exact for powers of two.
/// A `const fn`, so that tables of it can be made at compile time, with the same roundings.
pub(crate) const fn log2(x: f64) -> f64 {
    const SQRT_2: f64 = core::f64::consts::SQRT_2;
    // 1/(2k+1): ln(m) = 2 atanh(s) = 2 (s + s³/3 + s⁵/5 + …).
    const ODD: [f64; 12] = [
        1.0,
        1.0 / 3.0,
        1.0 / 5.0,
        1.0 / 7.0,
        1.0 / 9.0,
        1.0 / 11.0,
        1.0 / 13.0,
        1.0 / 15.0,
        1.0 / 17.0,
        1.0 / 19.0,
        1.0 / 21.0,
        1.0 / 23.0,
    ];
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x == f64::INFINITY {
        return x;
    }
    let bits = x.to_bits();
    if bits >> 52 == 0 {
        // Subnormal: scale into the normal range.
        return log2(x * f64::from_bits((1023 + 54) << 52)) - 54.0;
    }
    #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
    let mut exponent = ((bits >> 52) as i32) - 1023;
    let mut m = f64::from_bits((bits & ((1 << 52) - 1)) | (1023 << 52));
    if m > SQRT_2 {
        m *= 0.5;
        exponent += 1;
    }
    // |s| < 0.172: twelve terms reach the last bit.
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    let mut sum = ODD[11];
    let mut k = 11;
    while k > 0 {
        k -= 1;
        // Two roundings, no fused multiply-add: the same on every target.
        sum = sum * s2 + ODD[k];
    }
    exponent as f64 + 2.0 * s * sum * core::f64::consts::LOG2_E
}

/// `x` rounded to the nearest integer, halves away from zero, for `0 <= x < 2^64`; saturating
/// outside (`u64::MAX` from 2^64 and for +inf, 0 below 0 and for NaN), where adding the half
/// overflowed (+inf prices of zero frequencies, fixed at the source in 3cf5ca58).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
pub(crate) const fn round_u64(x: f64) -> u64 {
    if x >= u64::MAX as f64 {
        return u64::MAX;
    }
    let whole = x as u64;
    whole + (x - whole as f64 >= 0.5) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_u64_saturates() {
        assert_eq!(round_u64(f64::INFINITY), u64::MAX);
        assert_eq!(round_u64(18_446_744_073_709_551_616.0), u64::MAX);
        assert_eq!(round_u64(1e30), u64::MAX);
        assert_eq!(round_u64(f64::NAN), 0);
        assert_eq!(round_u64(-1.0), 0);
        assert_eq!(round_u64(2.5), 3);
    }

    // The reference is `f64::log2`, whose precision Rust leaves to the platform: Miri varies its
    // last bits on purpose (more than this test's 4 units allow), so there it cannot judge ours.
    // `log2` itself is plain arithmetic, which Miri runs in the other tests.
    #[test]
    #[cfg_attr(miri, ignore = "compares with f64::log2, whose last bits Miri varies")]
    fn log2_close_to_std() {
        for k in -1074i32..1024 {
            #[allow(clippy::cast_sign_loss)]
            let power = f64::from_bits(if k >= -1022 { ((k + 1023) as u64) << 52 } else { 1 << (k + 1074) });
            assert_eq!(log2(power), f64::from(k), "{k}");
        }
        let mut worst = 0.0f64;
        let mut x = 1e-300f64;
        while x < 1e300 {
            for y in [x, x * 1.000_001, x * 1.414, x * 1.415, x * 1.9999] {
                let (ours, std) = (log2(y), y.log2());
                worst = worst.max(((ours - std) / std.abs().max(1e-3)).abs());
            }
            x *= 1.37;
        }
        for c in 1..100_000u32 {
            let y = f64::from(c) / 99_991.0;
            let (ours, std) = (log2(y), y.log2());
            assert!((ours - std).abs() <= 4.0 * f64::EPSILON * std.abs().max(1.0), "{y}: {ours} {std}");
        }
        assert!(worst < 1e-15, "{worst}");
        assert_eq!(log2(0.0), f64::NEG_INFINITY);
        assert!(log2(-1.0).is_nan());
        assert!(log2(f64::NAN).is_nan());
    }

    /// The tables made at compile time hold what the same function gives at run time.
    #[test]
    fn tables_as_at_run_time() {
        let log2 = crate::fast::log2_of();
        for (f, &l) in log2.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let x = core::hint::black_box(f as f64);
            assert_eq!(l.to_bits(), log2_at_run_time(x).to_bits(), "{f}");
        }
    }

    #[inline(never)]
    fn log2_at_run_time(x: f64) -> f64 {
        log2(core::hint::black_box(x))
    }

    #[test]
    fn round_as_std() {
        for x in [0.0f64, 0.499_999_999_999_999_94, 0.5, 1.5, 2.5, 1e15 + 0.5, 3.7, 12345.499] {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let expected = x.round() as u64;
            assert_eq!(round_u64(x), expected, "{x}");
        }
    }
}
