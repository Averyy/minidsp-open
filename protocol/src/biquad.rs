//! Biquad filter coefficients, `[b0, b1, b2, a1, a2]`, as a MiniDSP stores them:
//! `y[n] = b0*x[n] + b1*x[n-1] + b2*x[n-2] + a1*y[n-1] + a2*y[n-2]`.
//!
//! The feedback terms are added, so `a1` and `a2` have the opposite sign of the
//! textbook form. REW's miniDSP export, ezBEQ and minidsp-rs use this form too.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Passes the signal unchanged.
pub const BYPASS: [f32; 5] = [1.0, 0.0, 0.0, 0.0, 0.0];

fn runs_away(a1: f64, a2: f64) -> bool {
    a2.abs() >= 1.0 || 1.0 - a1 - a2 < 0.0 || 1.0 + a1 - a2 < 0.0
}

/// Why a MiniDSP must not get this filter. The output of an unstable filter
/// grows without end, and its channel stays dead until the MiniDSP restarts.
///
/// A filter on the very edge is accepted, because rounding to 32 bits puts
/// correct filters below about 8 Hz there.
pub fn refusal(coeffs: &[f32; 5]) -> Option<&'static str> {
    if coeffs.iter().any(|value| !value.is_finite()) {
        return Some("filter coefficients must be finite numbers");
    }
    let [a1, a2] = [f64::from(coeffs[3]), f64::from(coeffs[4])];
    if !runs_away(a1, a2) {
        None
    } else if runs_away(-a1, -a2) {
        Some("unstable filter")
    } else {
        Some("unstable filter: a1 and a2 need the opposite sign")
    }
}

/// Why no filter may have `value` as its coefficient `index`, whatever its
/// other coefficients are.
pub fn refused_coefficient(index: u16, value: f32) -> Option<&'static str> {
    let limit = match index {
        3 => 2.0,
        4 => 1.0,
        _ => f32::INFINITY,
    };
    if !value.is_finite() {
        Some("filter coefficients must be finite numbers")
    } else if value.abs() >= limit {
        Some("unstable filter")
    } else {
        None
    }
}

/// The highest gain at any frequency, as a factor, if the filter is stable.
///
/// The power at a frequency is a fraction of two polynomials of u = 1 - cos(w).
/// Its extremes are at 0 Hz, at half the sample rate and where its slope is 0.
pub fn peak_gain(coeffs: &[f32; 5]) -> f64 {
    let [b0, b1, b2, a1, a2] = coeffs.map(f64::from);
    let power = |x0: f64, x1: f64, x2: f64| {
        let products = x0 * x1 + 4.0 * x0 * x2 + x1 * x2;
        [(x0 + x1 + x2).powi(2), -2.0 * products, 4.0 * x0 * x2]
    };
    let [n0, n1, n2] = power(b0, b1, b2);
    let [d0, d1, d2] = power(1.0, -a1, -a2);
    let at = |u: f64| (n0 + u * (n1 + u * n2)) / (d0 + u * (d1 + u * d2));

    let [square, half, rest] = [n2 * d1 - n1 * d2, n2 * d0 - n0 * d2, n1 * d0 - n0 * d1];
    let root = (half * half - square * rest).max(0.0).sqrt();
    let sum = -half - root.copysign(half);
    let turns = [sum / square, rest / sum];
    let inside = turns.into_iter().filter(|u| (0.0..=2.0).contains(u));
    inside.map(at).fold(at(0.0).max(at(2.0)), f64::max).sqrt()
}

/// The same filter for a DSP with another sample rate: the bilinear transform
/// undone at one rate and applied at the other. A filter at 200 Hz moves by
/// less than 0.01 Hz.
///
/// The low end of a bass filter depends on the sums of its coefficients, a
/// millionth of the coefficients themselves. So `a2` and `b2` are rounded to
/// keep those sums. Rounding every coefficient alone changes some films by more
/// than 1 dB.
pub fn at_rate(filter: &[f32; 5], from: u32, to: u32) -> [f32; 5] {
    if from == to {
        return *filter;
    }
    let [from, to] = [from, to].map(f64::from);
    let shift = (from - to) / (from + to);
    let moved = |x0: f64, x1: f64, x2: f64| {
        [
            x0 + shift * (x1 + shift * x2),
            2.0 * shift * (x0 + x2) + (1.0 + shift * shift) * x1,
        ]
    };
    let nearest = |value: f64| f64::from(value as f32);

    let [b0, b1, b2, a1, a2] = filter.map(f64::from);
    let feedback = 1.0 - a1 - a2;
    let gain_at_0_hz = (b0 + b1 + b2) / feedback;
    let [n0, n1] = moved(b0, b1, b2);
    let [d0, d1] = moved(1.0, -a1, -a2);

    let [b0, b1, a1] = [n0, n1, -d1].map(|value| nearest(value / d0));
    let a2 = nearest(1.0 - a1 - (1.0 + shift).powi(2) * feedback / d0);
    let b2 = nearest(gain_at_0_hz * (1.0 - a1 - a2) - b0 - b1);
    [b0, b1, b2, a1, a2].map(|value| value as f32)
}

/// Read filters written as `b0=1.0,` lines, each filter under a `biquad1,`
/// line, as REW exports them for a miniDSP.
pub fn parse(text: &str) -> Result<Vec<[f32; 5]>, String> {
    fn finish(values: &mut [Option<f32>; 5], filters: &mut Vec<[f32; 5]>) -> Result<(), String> {
        let held = core::mem::take(values);
        if held.iter().all(Option::is_none) {
            return Ok(());
        }
        let [Some(b0), Some(b1), Some(b2), Some(a1), Some(a2)] = held else {
            return Err("each biquad needs b0, b1, b2, a1 and a2".into());
        };
        let filter = [b0, b1, b2, a1, a2];
        if let Some(reason) = refusal(&filter) {
            return Err(format!("biquad {}: {reason}", filters.len() + 1));
        }
        filters.push(filter);
        Ok(())
    }

    let mut filters = Vec::new();
    let mut values = [None; 5];
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line.starts_with("biquad") {
            finish(&mut values, &mut filters)?;
            continue;
        }
        let (key, raw) = line.split_once('=').ok_or("expected coefficient=value")?;
        let key = key.trim();
        let index = ["b0", "b1", "b2", "a1", "a2"]
            .iter()
            .position(|name| *name == key)
            .ok_or_else(|| format!("unsupported coefficient {key}"))?;
        let value = raw.trim().trim_end_matches(',').trim();
        let value = value.parse().map_err(|_| "invalid coefficient")?;
        if values[index].replace(value).is_some() {
            return Err(format!("duplicate coefficient {key}"));
        }
    }
    finish(&mut values, &mut filters)?;
    Ok(filters)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gain_db(filters: &[[f32; 5]], hz: f64, rate: f64) -> f64 {
        let s = (core::f64::consts::PI * hz / rate).sin().powi(2);
        let power = |x0: f64, x1: f64, x2: f64| {
            let products = x0 * x1 + 4.0 * x0 * x2 + x1 * x2;
            (x0 + x1 + x2).powi(2) - 4.0 * products * s + 16.0 * x0 * x2 * s * s
        };
        let gain = |filter: &[f32; 5]| {
            let [b0, b1, b2, a1, a2] = filter.map(f64::from);
            10.0 * (power(b0, b1, b2) / power(1.0, -a1, -a2)).log10()
        };
        filters.iter().map(gain).sum()
    }

    #[test]
    fn a_film_sounds_the_same_at_another_sample_rate() {
        let film = [
            [1.0001131, -1.9994485, 0.999336, 1.9994491, -0.99944943],
            [1.0001696, -1.9986867, 0.99851876, 1.9986874, -0.99868846],
            [1.0001696, -1.9986866, 0.99851876, 1.9986873, -0.9986884],
            [1.0001696, -1.9986866, 0.99851876, 1.9986873, -0.9986884],
            [1.0000324, -1.9997993, 0.99976856, 1.9997998, -0.99980164],
        ];
        let converted = film.map(|filter| at_rate(&filter, 96_000, 48_000));
        for hz in (10..200).map(f64::from) {
            let wanted = gain_db(&film, hz, 96_000.0);
            let error = gain_db(&converted, hz, 48_000.0) - wanted;
            assert!(
                error.abs() < 0.05,
                "{wanted} dB at {hz} Hz is off by {error}"
            );
        }
        assert_eq!(film.map(|filter| at_rate(&filter, 96_000, 96_000)), film);
    }

    #[test]
    fn the_highest_gain_of_a_filter_is_found_at_any_frequency() {
        let boost_at_20_hz = [1.0002413, -1.9987304, 0.9984908, 1.9987304, -0.9987321];
        let boost_at_5_khz = [1.1583, -1.5497, 0.4797, 1.5497, -0.6380];
        let high_pass = [0.9990749, -1.9981498, 0.9990749, 1.998149, -0.9981507];
        for filter in [BYPASS, boost_at_20_hz, boost_at_5_khz, high_pass] {
            let sampled = (0..400_000).map(|step| f64::from(step) * 0.12);
            let highest = sampled.map(|hz| gain_db(&[filter], hz, 96_000.0));
            let highest = highest.filter(|db| !db.is_nan()).fold(f64::MIN, f64::max);
            let found = 20.0 * peak_gain(&filter).log10();
            assert!(
                (found - highest).abs() < 0.01,
                "{found} instead of {highest}"
            );
        }
    }

    #[test]
    fn a_filter_that_would_run_away_is_refused() {
        let peak = [1.0003468, -1.9990215, 0.9986773, 1.9990215, -0.9990241];
        assert_eq!(refusal(&peak), None);
        assert_eq!(refusal(&BYPASS), None);

        let [b0, b1, b2, a1, a2] = peak;
        let reversed = refusal(&[b0, b1, b2, -a1, -a2]).unwrap();
        assert!(reversed.contains("opposite sign"), "{reversed}");
        assert!(
            !refusal(&[1.0, 0.0, 0.0, 0.5, 1.5])
                .unwrap()
                .contains("sign")
        );
        assert!(refusal(&[f32::NAN, 0.0, 0.0, 0.0, 0.0]).is_some());
    }

    #[test]
    fn a_correct_filter_rounded_to_the_edge_is_accepted() {
        let lowest_a2 = -0.999_755_86_f32;
        let edge = 1.0 - lowest_a2;
        assert_eq!(f64::from(edge) + f64::from(lowest_a2), 1.0);
        assert_eq!(refusal(&[1.0, -1.9, 0.9, edge, lowest_a2]), None);
        assert!(refusal(&[1.0, -1.9, 0.9, edge.next_up(), lowest_a2]).is_some());
    }
}
