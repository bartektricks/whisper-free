//! `NeMo`'s log-mel filterbank, for the engines whose graphs take features
//! rather than audio (decision 0015).
//!
//! Parakeet and Canary carry their front end as a graph of its own,
//! `nemo128.onnx`. Cohere Transcribe 2 and Nemotron 3.5 do not, and both were
//! trained on `NeMo`'s `FilterbankFeatures` with the same parameters: 0.97
//! pre-emphasis, a 400-sample Hann window centred in a 512-point FFT, a 160
//! sample hop, 128 Slaney mel bands up to 8 kHz, and the natural log of the
//! power with 2^-24 added. They differ only in normalisation, which is the
//! caller's choice here. Getting that wrong is not subtle: Cohere fed
//! unnormalised features decodes every clip to an empty string.

use std::sync::Arc;

use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};

const N_FFT: usize = 512;
const WINDOW: usize = 400;
const HOP: usize = 160;
const SAMPLE_RATE: f64 = 16_000.0;
const PREEMPHASIS: f32 = 0.97;
/// `NeMo`'s `log_zero_guard_value`, 2^-24.
const LOG_GUARD: f32 = 5.960_464_5e-8;
/// Added to the standard deviation when normalising, as `NeMo` does.
const NORMALISE_EPSILON: f32 = 1e-5;

pub const MEL_BANDS: usize = 128;
const BINS: usize = N_FFT / 2 + 1;
const CENTRE_PAD: usize = N_FFT / 2;

/// What happens to each band after the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Normalise {
    /// Zero mean and unit variance per band, over the whole piece.
    PerBand,
    /// The log energies as they are. The streaming models need this: a
    /// piece-wide mean would let audio that has not been heard yet change how
    /// the start of it reads.
    None,
}

/// A planned FFT and the filterbank, built once per model load.
pub struct LogMel {
    fft: Arc<dyn Fft<f32>>,
    /// `MEL_BANDS` rows of `BINS`, row-major.
    filters: Vec<f32>,
    /// The Hann window, already centred in `N_FFT`.
    window: Vec<f32>,
}

impl LogMel {
    #[must_use]
    pub fn new() -> Self {
        Self {
            fft: FftPlanner::new().plan_fft_forward(N_FFT),
            filters: slaney_filters(),
            window: centred_hann(),
        }
    }

    /// Features for `samples` (16 kHz mono), frame-major: `frames` rows of
    /// [`MEL_BANDS`] values. Returns the values and the number of frames.
    #[must_use]
    pub fn compute(&self, samples: &[f32], normalise: Normalise) -> (Vec<f32>, usize) {
        let emphasised = pre_emphasise(samples);

        // Centred frames: half an FFT of zeros either side, so frame `n` is
        // centred on sample `n * HOP` and there are `len / HOP + 1` of them.
        let mut padded = vec![0.0_f32; emphasised.len().saturating_add(N_FFT)];
        if let Some(middle) = padded.get_mut(CENTRE_PAD..CENTRE_PAD.saturating_add(emphasised.len())) {
            middle.copy_from_slice(&emphasised);
        }
        let frames = (samples.len() / HOP).saturating_add(1);

        let mut features = vec![0.0_f32; frames.saturating_mul(MEL_BANDS)];
        let mut buffer = vec![Complex32::new(0.0, 0.0); N_FFT];
        let mut power = vec![0.0_f32; BINS];

        for (frame, out) in features.as_chunks_mut::<MEL_BANDS>().0.iter_mut().enumerate() {
            let start = frame.saturating_mul(HOP);
            let Some(slice) = padded.get(start..start.saturating_add(N_FFT)) else {
                break;
            };
            for ((cell, &x), &w) in buffer.iter_mut().zip(slice).zip(&self.window) {
                *cell = Complex32::new(x * w, 0.0);
            }
            self.fft.process(&mut buffer);
            for (p, c) in power.iter_mut().zip(&buffer) {
                *p = c.re.mul_add(c.re, c.im * c.im);
            }
            for (value, row) in out.iter_mut().zip(self.filters.as_chunks::<BINS>().0) {
                let energy: f32 = row.iter().zip(&power).map(|(f, p)| f * p).sum();
                *value = (energy + LOG_GUARD).ln();
            }
        }

        if normalise == Normalise::PerBand {
            normalise_per_band(&mut features, frames);
        }
        (features, frames)
    }
}

impl Default for LogMel {
    fn default() -> Self {
        Self::new()
    }
}

fn pre_emphasise(samples: &[f32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(samples.len());
    let mut previous = None;
    for &x in samples {
        out.push(previous.map_or(x, |p: f32| PREEMPHASIS.mul_add(-p, x)));
        previous = Some(x);
    }
    out
}

/// `torch.hann_window(400, periodic=False)`, zero-padded to the FFT size the
/// way `torch.stft` pads a short window: centred, the spare split evenly.
fn centred_hann() -> Vec<f32> {
    const OFFSET: usize = (N_FFT - WINDOW) / 2;
    let span = real(WINDOW.saturating_sub(1));
    let mut window = vec![0.0_f32; N_FFT];
    for (n, cell) in window.iter_mut().skip(OFFSET).take(WINDOW).enumerate() {
        let phase = std::f64::consts::TAU * real(n) / span;
        *cell = narrow(0.5_f64.mul_add(-phase.cos(), 0.5));
    }
    window
}

/// `librosa.filters.mel(sr=16000, n_fft=512, n_mels=128, fmin=0, fmax=8000)`:
/// Slaney's mel scale and Slaney's area normalisation, which is what `NeMo`
/// builds its filterbank with.
fn slaney_filters() -> Vec<f32> {
    const POINTS: usize = MEL_BANDS + 2;
    let bins: Vec<f64> = (0..BINS)
        .map(|k| real(k) * SAMPLE_RATE / real(N_FFT))
        .collect();
    let low = hz_to_mel(0.0);
    let high = hz_to_mel(SAMPLE_RATE / 2.0);
    let points: Vec<f64> = (0..POINTS)
        .map(|i| mel_to_hz((high - low).mul_add(real(i) / real(POINTS - 1), low)))
        .collect();

    let mut filters = vec![0.0_f32; MEL_BANDS * BINS];
    for (band, row) in filters.as_chunks_mut::<BINS>().0.iter_mut().enumerate() {
        let Some(&[left, centre, right]) = points.get(band..).and_then(|p| p.first_chunk::<3>())
        else {
            continue;
        };
        let area = 2.0 / (right - left);
        for (cell, &f) in row.iter_mut().zip(&bins) {
            let rising = (f - left) / (centre - left);
            let falling = (right - f) / (right - centre);
            *cell = narrow(rising.min(falling).max(0.0) * area);
        }
    }
    filters
}

/// A count or an index as a float. Every one here is far below 2^52.
#[allow(clippy::as_conversions, clippy::cast_precision_loss)]
const fn real(n: usize) -> f64 {
    n as f64
}

/// Back to the precision the graphs take. Window values, filter weights and
/// normalised features all sit well inside `f32`'s range.
#[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
const fn narrow(x: f64) -> f32 {
    x as f32
}

const MEL_LINEAR_STEP: f64 = 200.0 / 3.0;
const MEL_LOG_FROM_HZ: f64 = 1000.0;

fn mel_log_step() -> f64 {
    6.4_f64.ln() / 27.0
}

fn hz_to_mel(hz: f64) -> f64 {
    let linear = hz / MEL_LINEAR_STEP;
    if hz < MEL_LOG_FROM_HZ {
        linear
    } else {
        MEL_LOG_FROM_HZ / MEL_LINEAR_STEP + (hz / MEL_LOG_FROM_HZ).ln() / mel_log_step()
    }
}

fn mel_to_hz(mel: f64) -> f64 {
    let from = MEL_LOG_FROM_HZ / MEL_LINEAR_STEP;
    if mel < from {
        mel * MEL_LINEAR_STEP
    } else {
        MEL_LOG_FROM_HZ * (mel_log_step() * (mel - from)).exp()
    }
}

/// `NeMo`'s `per_feature` normalisation: each band to zero mean and unit
/// variance, with Bessel's correction and a small epsilon on the deviation.
fn normalise_per_band(features: &mut [f32], frames: usize) {
    if frames == 0 {
        return;
    }
    let count = real(frames);
    let mut mean = [0.0_f64; MEL_BANDS];
    for row in features.as_chunks::<MEL_BANDS>().0 {
        for (m, &v) in mean.iter_mut().zip(row) {
            *m += f64::from(v);
        }
    }
    for m in &mut mean {
        *m /= count;
    }
    let mut variance = [0.0_f64; MEL_BANDS];
    for row in features.as_chunks::<MEL_BANDS>().0 {
        for ((s, &v), &m) in variance.iter_mut().zip(row).zip(&mean) {
            let d = f64::from(v) - m;
            *s = d.mul_add(d, *s);
        }
    }
    let dof = (count - 1.0).max(1.0);
    for row in features.as_chunks_mut::<MEL_BANDS>().0 {
        for ((v, &m), &s) in row.iter_mut().zip(&mean).zip(&variance) {
            let deviation = (s / dof).sqrt() + f64::from(NORMALISE_EPSILON);
            *v = narrow((f64::from(*v) - m) / deviation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_one_frame_per_hop_plus_the_centred_first() {
        let mel = LogMel::new();
        let (values, frames) = mel.compute(&vec![0.0; 16_000], Normalise::None);
        assert_eq!(frames, 101);
        assert_eq!(values.len(), 101 * MEL_BANDS);
    }

    #[test]
    fn silence_reads_as_the_log_of_the_guard() {
        // The floor the models were trained against: nothing but the guard
        // reaches the log, so every value is ln(2^-24).
        let mel = LogMel::new();
        let (values, _) = mel.compute(&vec![0.0; 1_600], Normalise::None);
        let floor = LOG_GUARD.ln();
        assert!(values.iter().all(|v| (v - floor).abs() < 1e-4));
    }

    #[test]
    fn a_tone_lands_in_the_band_that_covers_its_frequency() {
        // 1 kHz is where Slaney's scale turns from linear to logarithmic, at
        // mel 15. 8 kHz is mel 45.25, so 130 edges sit 0.351 mel apart and
        // band `k`, centred on edge `k + 1`, peaks at 1 kHz for `k` = 41.8.
        let samples: Vec<f32> = (0..16_000_u16)
            .map(|n| (2.0 * std::f32::consts::PI * 1_000.0 * f32::from(n) / 16_000.0).sin() * 0.5)
            .collect();
        let mel = LogMel::new();
        let (values, frames) = mel.compute(&samples, Normalise::None);
        let middle = values
            .as_chunks::<MEL_BANDS>()
            .0
            .get(frames / 2)
            .expect("a middle frame");
        let loudest = middle
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(band, _)| band)
            .expect("bands");
        assert!((41..=43).contains(&loudest), "peak in band {loudest}");
    }

    #[test]
    fn every_filter_has_weight_and_none_is_negative() {
        let filters = slaney_filters();
        for row in filters.as_chunks::<BINS>().0 {
            assert!(row.iter().all(|w| *w >= 0.0));
            assert!(row.iter().any(|w| *w > 0.0));
        }
    }

    #[test]
    fn normalising_leaves_each_band_centred_with_unit_spread() {
        let samples: Vec<f32> = (0..32_000_u32)
            .map(|n| {
                let t = f64::from(n) / 16_000.0;
                #[allow(clippy::cast_possible_truncation)]
                let v = ((t * 440.0 * std::f64::consts::TAU).sin() * (t * 3.0).sin()) as f32;
                v * 0.3
            })
            .collect();
        let mel = LogMel::new();
        let (values, frames) = mel.compute(&samples, Normalise::PerBand);
        for band in [0, 40, 127] {
            let column: Vec<f32> = values
                .as_chunks::<MEL_BANDS>()
                .0
                .iter()
                .filter_map(|row| row.get(band).copied())
                .collect();
            let n = f32::from(u16::try_from(frames).unwrap());
            let mean = column.iter().sum::<f32>() / n;
            let var = column.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / (n - 1.0);
            assert!(mean.abs() < 1e-3, "band {band} mean {mean}");
            assert!((var.sqrt() - 1.0).abs() < 1e-2, "band {band} spread {}", var.sqrt());
        }
    }

    #[test]
    fn pre_emphasis_keeps_the_first_sample_and_differences_the_rest() {
        let out = pre_emphasise(&[1.0, 1.0, 0.0]);
        assert!((out[0] - 1.0).abs() < 1e-6);
        assert!((out[1] - 0.03).abs() < 1e-6);
        assert!((out[2] + 0.97).abs() < 1e-6);
    }
}
