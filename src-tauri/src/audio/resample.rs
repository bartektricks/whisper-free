//! Turning whatever the microphone gives us into what the model wants.
//!
//! Decision 0001 fixes the ASR contract at 16 kHz mono f32. Devices rarely hand
//! that over directly, so capture is downmixed to mono and resampled here.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};

use super::AudioError;

const CHANNELS: usize = 1;
const CHUNK: usize = 1024;

/// Average interleaved channels down to mono.
///
/// Averaging rather than picking channel 0: on a stereo mic, one channel may
/// carry most of the voice, and dropping it would throw away signal.
#[must_use]
pub fn to_mono(interleaved: &[f32], channels: u16) -> Vec<f32> {
    let channels = channels.max(1);
    if channels == 1 {
        return interleaved.to_vec();
    }
    let divisor = f32::from(channels);
    interleaved
        .chunks_exact(usize::from(channels))
        .map(|frame| frame.iter().sum::<f32>() / divisor)
        .collect()
}

/// Resample mono audio from `from_rate` to `to_rate`.
///
/// Returns the input untouched when the rates already match. The same
/// conversion as pushing everything through a [`StreamingResampler`] at once,
/// which is what it does: a recording converted as it arrives and one
/// converted after the fact come out sample for sample alike.
///
/// # Errors
///
/// [`AudioError::Resample`] when a rate is zero or out of range, or when the
/// resampler itself refuses the conversion.
pub fn resample_mono(samples: &[f32], from_rate: u32, to_rate: u32) -> Result<Vec<f32>, AudioError> {
    let mut resampler = StreamingResampler::new(from_rate, to_rate)?;
    let mut out = resampler.push(samples)?;
    out.extend(resampler.finish()?);
    Ok(out)
}

/// Converts mono audio a piece at a time, as it arrives (decision 0014).
///
/// A recording is decoded while it is still being made, so its 16 kHz form has
/// to exist before the microphone closes. Converting each new stretch on its
/// own would put a filter transient at every seam; this keeps one resampler
/// alive across the whole take instead, so the output is the same as
/// converting the finished recording in one go.
pub struct StreamingResampler {
    /// `None` when the rates already match and samples pass straight through.
    inner: Option<Fft<f32>>,
    from_rate: usize,
    to_rate: usize,
    /// Input that does not yet fill a whole chunk.
    pending: Vec<f32>,
    /// Output frames the resampler emits before the first real one, still to
    /// be dropped from the head.
    to_trim: usize,
    input_total: usize,
    /// Output frames handed back to the caller so far.
    emitted: usize,
}

impl StreamingResampler {
    /// # Errors
    ///
    /// [`AudioError::Resample`] when a rate is zero or out of range, or when
    /// the resampler refuses the pair.
    pub fn new(from_rate: u32, to_rate: u32) -> Result<Self, AudioError> {
        if from_rate == 0 || to_rate == 0 {
            return Err(AudioError::Resample("sample rate of zero".into()));
        }
        let rate_as_usize = |rate: u32| {
            usize::try_from(rate).map_err(|_| AudioError::Resample("sample rate out of range".into()))
        };
        let from = rate_as_usize(from_rate)?;
        let to = rate_as_usize(to_rate)?;

        let inner = if from == to {
            None
        } else {
            Some(
                Fft::<f32>::new(from, to, CHUNK, CHANNELS, FixedSync::Input)
                    .map_err(|e| AudioError::Resample(e.to_string()))?,
            )
        };
        let to_trim = inner.as_ref().map_or(0, Resampler::output_delay);

        Ok(Self {
            inner,
            from_rate: from,
            to_rate: to,
            pending: Vec::new(),
            to_trim,
            input_total: 0,
            emitted: 0,
        })
    }

    /// Hand over more input and get back whatever output it completes.
    ///
    /// Input is converted in whole chunks, so a call may return nothing and
    /// the samples wait for the next one; [`finish`](Self::finish) flushes
    /// whatever is left.
    ///
    /// # Errors
    ///
    /// [`AudioError::Resample`] when the resampler refuses a chunk.
    pub fn push(&mut self, samples: &[f32]) -> Result<Vec<f32>, AudioError> {
        self.input_total = self.input_total.saturating_add(samples.len());
        let Some(resampler) = self.inner.as_mut() else {
            self.emitted = self.emitted.saturating_add(samples.len());
            return Ok(samples.to_vec());
        };

        self.pending.extend_from_slice(samples);
        let mut out = Vec::new();
        let mut consumed = 0usize;
        loop {
            let next = resampler.input_frames_next();
            if self.pending.len().saturating_sub(consumed) < next {
                break;
            }
            let end = consumed.saturating_add(next);
            let chunk = self.pending.get(consumed..end).unwrap_or_default();
            let (used, _) = process_chunk(resampler, chunk, None, &mut out)?;
            // A synchronous resampler takes exactly what it asked for; the
            // floor only guards against a loop that never advances.
            consumed = consumed.saturating_add(used.max(1));
        }
        self.pending.drain(..consumed.min(self.pending.len()));

        let out = self.trim_head(out);
        self.emitted = self.emitted.saturating_add(out.len());
        Ok(out)
    }

    /// Flush the input that never filled a chunk, and the resampler's own
    /// delay, and return the last of the output.
    ///
    /// Afterwards the output as a whole is exactly as long as the input's
    /// duration justifies, rounded up. Zeros are pumped through until it is,
    /// the way rubato's own `process_all` does it: without them the last few
    /// milliseconds of a recording would still be inside the filter.
    ///
    /// # Errors
    ///
    /// [`AudioError::Resample`] when the resampler refuses the flush.
    pub fn finish(mut self) -> Result<Vec<f32>, AudioError> {
        let Some(mut resampler) = self.inner.take() else {
            return Ok(Vec::new());
        };

        // ceil(input × to ÷ from), in integers.
        let expected = self
            .input_total
            .saturating_mul(self.to_rate)
            .saturating_add(self.from_rate.saturating_sub(1))
            .checked_div(self.from_rate)
            .unwrap_or(0);
        let owed = expected.saturating_sub(self.emitted);

        let mut produced = Vec::new();
        let pending = std::mem::take(&mut self.pending);
        if !pending.is_empty() {
            process_chunk(&mut resampler, &pending, Some(pending.len()), &mut produced)?;
        }
        let mut tail = self.trim_head(produced);

        while tail.len() < owed {
            let mut more = Vec::new();
            let (_, count) = process_chunk(&mut resampler, &[], Some(0), &mut more)?;
            if count == 0 {
                break; // nothing more will come; stop rather than spin
            }
            tail.extend(self.trim_head(more));
        }
        tail.truncate(owed);
        Ok(tail)
    }

    /// Drop the part of `out` that still falls inside the resampler's delay.
    fn trim_head(&mut self, mut out: Vec<f32>) -> Vec<f32> {
        let cut = self.to_trim.min(out.len());
        self.to_trim = self.to_trim.saturating_sub(cut);
        out.drain(..cut);
        out
    }
}

/// Run one chunk through the resampler, appending what it produces to `out`.
///
/// `partial` is `Some(n)` when `chunk` holds fewer frames than the resampler
/// wants, which it then pads with silence.
fn process_chunk(
    resampler: &mut Fft<f32>,
    chunk: &[f32],
    partial: Option<usize>,
    out: &mut Vec<f32>,
) -> Result<(usize, usize), AudioError> {
    let want = resampler.input_frames_next();
    // The adapter must be able to describe `want` frames even when fewer are
    // real; the resampler reads only `partial` of them and pads the rest.
    let mut input_frames = chunk.to_vec();
    if input_frames.len() < want {
        input_frames.resize(want, 0.0);
    }
    let input = InterleavedSlice::new(&input_frames, CHANNELS, input_frames.len())
        .map_err(|e| AudioError::Resample(e.to_string()))?;

    let capacity = resampler.output_frames_max();
    let mut buffer = vec![0.0f32; capacity];
    let mut output = InterleavedSlice::new_mut(&mut buffer, CHANNELS, capacity)
        .map_err(|e| AudioError::Resample(e.to_string()))?;

    let indexing = Indexing {
        partial_len: partial,
        ..Indexing::new()
    };
    let (used, produced) = resampler
        .process_into_buffer(&input, &mut output, Some(&indexing))
        .map_err(|e| AudioError::Resample(e.to_string()))?;
    out.extend_from_slice(buffer.get(..produced).unwrap_or_default());
    Ok((used, produced))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_input_passes_through_untouched() {
        let samples = vec![0.1, -0.2, 0.3];
        assert_eq!(to_mono(&samples, 1), samples);
    }

    #[test]
    fn stereo_is_averaged_to_mono() {
        // L/R pairs: (1,0) -> 0.5, (0.5,0.5) -> 0.5
        let interleaved = vec![1.0, 0.0, 0.5, 0.5];
        assert_eq!(to_mono(&interleaved, 2), vec![0.5, 0.5]);
    }

    #[test]
    fn quiet_channel_still_contributes() {
        // Picking channel 0 alone would return silence and lose the voice.
        let interleaved = vec![0.0, 0.8, 0.0, 0.6];
        let mono = to_mono(&interleaved, 2);
        assert!(mono.iter().all(|s| *s > 0.0), "got {mono:?}");
    }

    #[test]
    fn trailing_partial_frame_is_dropped() {
        // Three samples cannot form two stereo frames; the stray one is ignored.
        let interleaved = vec![1.0, 1.0, 0.5];
        assert_eq!(to_mono(&interleaved, 2), vec![1.0]);
    }

    #[test]
    fn zero_channels_is_treated_as_mono_rather_than_dividing_by_zero() {
        let samples = vec![0.25, 0.5];
        assert_eq!(to_mono(&samples, 0), samples);
    }

    #[test]
    fn matching_rates_skip_resampling() {
        let samples = vec![0.1, 0.2, 0.3];
        assert_eq!(resample_mono(&samples, 16_000, 16_000).unwrap(), samples);
    }

    #[test]
    fn empty_input_yields_empty_output() {
        assert_eq!(resample_mono(&[], 48_000, 16_000).unwrap(), Vec::<f32>::new());
    }

    #[test]
    fn downsampling_produces_the_expected_length() {
        // One second at 48 kHz becomes one second at 16 kHz.
        let samples = vec![0.0f32; 48_000];
        let out = resample_mono(&samples, 48_000, 16_000).unwrap();
        let drift = (out.len() as i64 - 16_000).abs();
        assert!(drift <= 64, "expected ~16000 samples, got {}", out.len());
    }

    #[test]
    fn non_integer_ratio_produces_the_expected_length() {
        let samples = vec![0.0f32; 44_100];
        let out = resample_mono(&samples, 44_100, 16_000).unwrap();
        let drift = (out.len() as i64 - 16_000).abs();
        assert!(drift <= 64, "expected ~16000 samples, got {}", out.len());
    }

    #[test]
    fn a_sine_survives_resampling_with_its_amplitude_intact() {
        // 440 Hz is well under the 8 kHz Nyquist limit of the target rate, so
        // it should come through cleanly rather than aliased or attenuated.
        let from = 48_000u32;
        let to = 16_000u32;
        let freq = 440.0f32;
        let samples: Vec<f32> = (0..from as usize)
            .map(|i| {
                (2.0 * std::f32::consts::PI * freq * i as f32 / from as f32).sin() * 0.5
            })
            .collect();

        let out = resample_mono(&samples, from, to).unwrap();

        // Ignore the edges, where filter transients live.
        let core = &out[1000..out.len() - 1000];
        let peak = core.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            (peak - 0.5).abs() < 0.05,
            "amplitude should survive, peak was {peak}"
        );

        // Count zero crossings to confirm the frequency is preserved:
        // 440 Hz over ~0.875 s of core audio is ~770 crossings.
        let crossings = core.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        let seconds = core.len() as f32 / to as f32;
        let measured = crossings as f32 / seconds;
        assert!(
            (measured - freq).abs() < 5.0,
            "expected ~{freq} Hz, measured {measured} Hz"
        );
    }

    fn sine(rate: u32, seconds: f32) -> Vec<f32> {
        let len = (rate as f32 * seconds) as usize;
        (0..len)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    #[test]
    fn converting_as_audio_arrives_matches_converting_it_all_at_once() {
        // The live path converts a recording in whatever pieces the audio
        // thread happens to hand over, and the stop path finishes the same
        // conversion. Decoding a piece and then the rest must see the very
        // samples a one-shot conversion would have produced.
        let input = sine(48_000, 2.3);
        let whole = resample_mono(&input, 48_000, 16_000).unwrap();

        for piece in [1, 7, 480, 1023, 1024, 1025, 24_000] {
            let mut resampler = StreamingResampler::new(48_000, 16_000).unwrap();
            let mut streamed = Vec::new();
            for chunk in input.chunks(piece) {
                streamed.extend(resampler.push(chunk).unwrap());
            }
            streamed.extend(resampler.finish().unwrap());
            assert_eq!(streamed, whole, "pieces of {piece} samples diverged");
        }
    }

    #[test]
    fn matching_rates_pass_through_piece_by_piece() {
        let input: Vec<f32> = (0..5_000).map(|i| i as f32 / 5_000.0).collect();
        let mut resampler = StreamingResampler::new(16_000, 16_000).unwrap();
        let mut streamed = Vec::new();
        for chunk in input.chunks(333) {
            streamed.extend(resampler.push(chunk).unwrap());
        }
        streamed.extend(resampler.finish().unwrap());
        assert_eq!(streamed, input);
    }

    #[test]
    fn the_end_of_a_recording_survives_the_filter_delay() {
        // Without pumping the resampler's delay out, the final `output_delay`
        // frames came back as the zeros the output was allocated with: 43 of
        // them from 48 kHz, 80 from 44.1 kHz. Only milliseconds, but they are
        // the end of the last word, so the check looks inside that window.
        let out = resample_mono(&sine(48_000, 1.0), 48_000, 16_000).unwrap();
        let tail = &out[out.len() - 16..];
        let peak = tail.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.3, "the tail went quiet: peak {peak}");
    }

    #[test]
    fn silence_stays_silent() {
        let out = resample_mono(&vec![0.0f32; 24_000], 48_000, 16_000).unwrap();
        assert!(out.iter().all(|s| s.abs() < 1e-6));
    }
}
