//! Deterministic transcendentals: plain IEEE arithmetic only.
//!
//! libm `sin`/`cos`/`exp` differ in the last ulp between platforms,
//! which flipped pinned PCM hashes on Windows CI. Rust does not
//! contract arithmetic to FMA, so add/mul/div sequences are
//! bit-identical everywhere. Accuracy ~1e-12 in the ranges used
//! (tone generation, resampler kernel, volume ramp) — far below
//! f32 sample resolution.

/// `sin(2π·cycles)` by quadrant reduction + Taylor polynomial.
pub(crate) fn sin_cycles(cycles: f64) -> f64 {
    let frac = cycles - cycles.floor();
    let quadrant = (frac * 4.0) as i32;
    let x = (frac * 4.0 - quadrant as f64) * std::f64::consts::FRAC_PI_2;
    // sin(x) or cos(x) = sin(π/2 − x) on [0, π/2].
    let x = if quadrant % 2 == 0 {
        x
    } else {
        std::f64::consts::FRAC_PI_2 - x
    };
    let x2 = x * x;
    let mut term = x;
    let mut sum = x;
    for n in 1..=8 {
        term *= -x2 / ((2 * n) as f64 * (2 * n + 1) as f64);
        sum += term;
    }
    if quadrant >= 2 { -sum } else { sum }
}

/// `sin(x)` for the resampler kernel range (|x| ≤ ~64π).
pub(crate) fn sin(x: f64) -> f64 {
    sin_cycles(x / std::f64::consts::TAU)
}

/// `cos(x)` for the resampler kernel range (|x| ≤ ~64π).
pub(crate) fn cos(x: f64) -> f64 {
    sin_cycles(x / std::f64::consts::TAU + 0.25)
}

/// `exp(x)` for small |x| (volume ramp: x ∈ [-0.02, 0]) by Taylor;
/// accurate to ~1e-15 there. Not a general exp.
pub(crate) fn exp_small(x: f64) -> f64 {
    let mut term = 1.0;
    let mut sum = 1.0;
    for n in 1..=12 {
        term *= x / n as f64;
        sum += term;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_libm_within_tolerance() {
        for i in -200..=200 {
            let x = i as f64 * 0.37;
            assert!((sin(x) - x.sin()).abs() < 1e-9, "sin {x}");
            assert!((cos(x) - x.cos()).abs() < 1e-9, "cos {x}");
        }
        for i in -20..=0 {
            let x = i as f64 * 0.001;
            assert!((exp_small(x) - x.exp()).abs() < 1e-12, "exp {x}");
        }
    }
}
