//! Iterative radix-2 Cooley-Tukey FFT (std-only, no external crates).

use crate::error::VisualizerError;

/// Complex number in rectangular form.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Complex {
    /// Real component.
    pub re: f32,
    /// Imaginary component.
    pub im: f32,
}

impl Complex {
    /// Construct a complex number.
    pub fn new(re: f32, im: f32) -> Self {
        Self { re, im }
    }
}

/// Return whether `n` is a power of two (and non-zero).
pub fn is_power_of_two(n: usize) -> bool {
    n != 0 && n.is_power_of_two()
}

/// In-place iterative radix-2 FFT. `samples.len()` must be a power of two.
///
/// Uses bit-reversal permutation followed by butterfly stages. No allocation
/// beyond a small per-stage temporary is required.
pub fn fft_in_place(samples: &mut [Complex]) -> Result<(), VisualizerError> {
    let n = samples.len();
    if !is_power_of_two(n) {
        return Err(VisualizerError::Signal(format!(
            "FFT size must be a power of two, got {n}"
        )));
    }
    if n <= 1 {
        return Ok(());
    }

    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            samples.swap(i, j);
        }
    }

    let mut len = 2;
    while len <= n {
        let angle = -2.0 * std::f32::consts::PI / len as f32;
        let wlen = Complex::new(angle.cos(), angle.sin());
        let half = len / 2;
        for i in (0..n).step_by(len) {
            let mut w = Complex::new(1.0, 0.0);
            for k in 0..half {
                let u = samples[i + k];
                let v = Complex::new(
                    w.re * samples[i + k + half].re - w.im * samples[i + k + half].im,
                    w.re * samples[i + k + half].im + w.im * samples[i + k + half].re,
                );
                samples[i + k] = Complex::new(u.re + v.re, u.im + v.im);
                samples[i + k + half] = Complex::new(u.re - v.re, u.im - v.im);
                w = Complex::new(
                    w.re * wlen.re - w.im * wlen.im,
                    w.re * wlen.im + w.im * wlen.re,
                );
            }
        }
        len <<= 1;
    }
    Ok(())
}

/// Compute the magnitude spectrum (first `n/2` bins) of real-valued `samples`.
///
/// Applies a Hann window to reduce spectral leakage, then normalizes by `n / 4`
/// (`n / 2` for the one-sided spectrum times the Hann window's coherent gain
/// of 0.5), so a full-scale sine on a bin centre has magnitude ~1.0.
pub fn magnitude_spectrum(samples: &[f32]) -> Result<Vec<f32>, VisualizerError> {
    let n = samples.len();
    if !is_power_of_two(n) {
        return Err(VisualizerError::Signal(format!(
            "FFT size must be a power of two, got {n}"
        )));
    }
    let mut buf: Vec<Complex> = samples
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            let window =
                0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos());
            Complex::new(s * window, 0.0)
        })
        .collect();
    fft_in_place(&mut buf)?;
    let scale = 4.0 / n as f32;
    Ok(buf[..n / 2]
        .iter()
        .map(|c| (c.re * c.re + c.im * c.im).sqrt() * scale)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pure_sine_bin() {
        let n = 64;
        let samples: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 4.0 * i as f32 / n as f32).sin())
            .collect();
        let spectrum = magnitude_spectrum(&samples).unwrap();
        assert_eq!(spectrum.len(), n / 2);
        let peak = spectrum
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        assert_eq!(peak.0, 4);
        assert!((*peak.1 - 1.0).abs() < 0.05, "peak magnitude {}", peak.1);
        assert!(spectrum[0] < 0.01);
    }

    #[test]
    fn rejects_non_power_of_two() {
        assert!(magnitude_spectrum(&[0.0; 30]).is_err());
        let mut empty: [Complex; 0] = [];
        assert!(fft_in_place(&mut empty).is_err());
        assert!(fft_in_place(&mut [Complex::default(); 1]).is_ok());
    }
}
