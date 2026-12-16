//! Where a recording that is still being made may be cut (decision 0014).
//!
//! A speech model here only decodes finished audio. To have most of the text
//! ready by the time the user lets go, the recording is cut into pieces while
//! it grows and each piece is decoded once, in the background. This module
//! decides where those cuts fall, and nothing else: it knows no model, no
//! clock and no thread, so the rule can be tested on synthetic audio.
//!
//! Two properties are load-bearing, and both have tests:
//!
//! - **The cut does not depend on how the audio arrived.** A decision at a
//!   frame reads only frames up to it, so feeding a recording half a second at
//!   a time cuts it exactly where feeding it all at once would. That is what
//!   makes the offline path (`pipeline_check`, the fallback) measure the same
//!   thing the live path ships.
//! - **Cuts only partition the audio; nothing is dropped.** Unlike a voice
//!   activity gate, a pause judged wrongly costs at worst a word split across
//!   two pieces, never a word lost.

/// Length of one analysis frame: 30 ms at 16 kHz.
pub const FRAME: usize = 480;

/// How a recording may be cut. The values belong to the engine, which is the
/// only place that knows what its model tolerates (`asr/onnx.rs`); this module
/// only knows what they mean.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitPolicy {
    /// A piece is never cut shorter than this. Shorter pieces finish sooner
    /// after release but give the model less context and the text more seams.
    pub min_piece_secs: f32,
    /// A quiet stretch at least this long counts as a pause.
    pub pause_secs: f32,
    /// How long speech has to have resumed after a pause before it is cut.
    ///
    /// Cutting only once the speaker carries on means a pause at the very end
    /// of a dictation is never cut, so the last piece always holds the last
    /// words rather than a sliver of silence for the model to invent text in.
    pub resume_secs: f32,
    /// A frame louder than this (dBFS) is never part of a pause.
    pub quiet_dbfs: f32,
    /// A frame must also sit at least this far (dB) below the piece's speech
    /// level to count as quiet, so a softly spoken word is not mistaken for a
    /// gap just because it falls under the absolute ceiling.
    pub below_speech_db: f32,
    /// With no usable pause, cut anyway once the piece reaches
    /// `force_target_secs + force_search_secs`, at the quietest frame within
    /// `force_search_secs` of the target. The sum is also the longest any one
    /// decode ever sees, which is what decision 0001's failure on long
    /// single passes requires.
    pub force_target_secs: f32,
    pub force_search_secs: f32,
}

impl SplitPolicy {
    /// The longest piece this policy ever produces, in samples.
    #[must_use]
    pub fn max_piece(&self, sample_rate: u32) -> usize {
        samples_for(self.force_target_secs + self.force_search_secs, sample_rate)
    }
}

/// Where to end the first piece of `samples`, or `None` to let it grow.
///
/// `samples` is the audio of the current piece only, starting where the last
/// cut fell. The returned index is in `1..=samples.len()`.
#[must_use]
pub fn next_cut(samples: &[f32], policy: &SplitPolicy, sample_rate: u32) -> Option<usize> {
    let max_piece = policy.max_piece(sample_rate);
    if let Some(cut) = pause_cut(samples, policy, sample_rate, max_piece) {
        return Some(cut);
    }
    if samples.len() >= max_piece {
        return Some(forced_cut(samples, policy, sample_rate));
    }
    None
}

/// The first pause worth cutting at, looking only within `max_piece`.
///
/// Limiting the search to the forced-cut window is what keeps the two rules
/// from disagreeing: without it, a pause that completes just after the window
/// would win when the audio arrives all at once and lose to the forced cut
/// when it arrives in pieces.
fn pause_cut(
    samples: &[f32],
    policy: &SplitPolicy,
    sample_rate: u32,
    max_piece: usize,
) -> Option<usize> {
    let min_piece = samples_for(policy.min_piece_secs, sample_rate);
    let pause_frames = frames_for(policy.pause_secs, sample_rate).max(1);
    let resume_frames = frames_for(policy.resume_secs, sample_rate).max(1);
    let ceiling = db_to_amplitude(policy.quiet_dbfs);
    let below_speech = db_to_amplitude(-policy.below_speech_db);

    let usable = samples.len().min(max_piece);
    let (frames, _) = samples
        .get(..usable)
        .unwrap_or_default()
        .as_chunks::<FRAME>();

    // Every frame's level so far, sorted, for a running estimate of how loud
    // this speaker is. Causal on purpose: see the module docs.
    let mut levels: Vec<f32> = Vec::new();
    let mut quiet_since: Option<usize> = None;
    let mut heard_speech = false;
    let mut loud_streak = 0usize;
    let mut candidate: Option<usize> = None;

    for (index, frame) in frames.iter().enumerate() {
        let level = rms(frame);
        let threshold =
            speech_level(&levels).map_or(ceiling, |speech| ceiling.min(speech * below_speech));
        let position = levels.partition_point(|l| *l < level);
        levels.insert(position, level);

        if level < threshold {
            quiet_since.get_or_insert(index);
            loud_streak = 0;
            continue;
        }

        if let Some(start) = quiet_since.take() {
            let long_enough = index.saturating_sub(start) >= pause_frames;
            // A pause before anything was said is leading silence, not a gap
            // between phrases; cutting there would hand the model a piece of
            // nothing.
            if long_enough && heard_speech && candidate.is_none() {
                candidate = place_in_pause(start, index, min_piece);
            }
        }
        heard_speech = true;
        loud_streak = loud_streak.saturating_add(1);

        if loud_streak >= resume_frames {
            if let Some(cut) = candidate {
                return Some(cut);
            }
        }
    }
    None
}

/// The middle of the pause spanning frames `start..end`, moved later if need
/// be so the piece is at least `min_piece` long, or `None` if the whole pause
/// comes too early.
fn place_in_pause(start: usize, end: usize, min_piece: usize) -> Option<usize> {
    let first = start.saturating_mul(FRAME);
    let last = end.saturating_mul(FRAME);
    if last < min_piece {
        return None;
    }
    let middle = start
        .saturating_add(end)
        .checked_div(2)
        .unwrap_or(start)
        .saturating_mul(FRAME);
    Some(middle.max(first).max(min_piece).min(last))
}

/// The quietest point near the target, for speech that never pauses.
///
/// The same rule `transcribe-rs`'s energy-adaptive chunker applies, which is
/// what the app used for long recordings before decision 0014: scan the
/// search window frame by frame and cut after the quietest one.
fn forced_cut(samples: &[f32], policy: &SplitPolicy, sample_rate: u32) -> usize {
    let target = samples_for(policy.force_target_secs, sample_rate);
    let search = samples_for(policy.force_search_secs, sample_rate);
    let end = target.saturating_add(search).min(samples.len());
    let start = target
        .saturating_sub(search)
        .checked_div(FRAME)
        .unwrap_or(0)
        .saturating_mul(FRAME);

    let mut best = target.min(samples.len());
    let mut quietest = f32::MAX;
    let mut offset = start;
    while offset.saturating_add(FRAME) <= end {
        let frame = samples
            .get(offset..offset.saturating_add(FRAME))
            .unwrap_or_default();
        let level = rms(frame);
        if level < quietest {
            quietest = level;
            best = offset.saturating_add(FRAME);
        }
        offset = offset.saturating_add(FRAME);
    }
    best.max(1)
}

/// How loud this speaker is, as far as the piece has got: the 90th percentile
/// of frame levels, so silence does not drag it down and one click does not
/// push it up. `None` until there is anything to go on.
fn speech_level(sorted: &[f32]) -> Option<f32> {
    let last = sorted.len().checked_sub(1)?;
    let index = last.saturating_mul(9) / 10;
    sorted.get(index).copied()
}

fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let energy: f32 = frame.iter().map(|s| s * s).sum();
    #[allow(clippy::cast_precision_loss, clippy::as_conversions)]
    let count = frame.len() as f32;
    (energy / count).sqrt()
}

fn db_to_amplitude(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::as_conversions
)]
fn samples_for(secs: f32, sample_rate: u32) -> usize {
    (secs.max(0.0) * sample_rate as f32).round() as usize
}

fn frames_for(secs: f32, sample_rate: u32) -> usize {
    samples_for(secs, sample_rate).div_ceil(FRAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;

    /// Short enough that the tests stay readable in seconds.
    const POLICY: SplitPolicy = SplitPolicy {
        min_piece_secs: 4.0,
        pause_secs: 0.3,
        resume_secs: 0.15,
        quiet_dbfs: -40.0,
        below_speech_db: 20.0,
        force_target_secs: 15.0,
        force_search_secs: 3.0,
    };

    /// A stand-in for audio: "speech" is a loud tone, a "pause" is a noise
    /// floor at about -50 dBFS, like a quiet room through a laptop microphone.
    struct Take(Vec<f32>);

    impl Take {
        fn new() -> Self {
            Self(Vec::new())
        }

        fn speak(self, secs: f32) -> Self {
            self.speak_at(secs, 0.3)
        }

        /// A tone whose RMS is `peak / sqrt(2)`: 0.3 is about -13 dBFS.
        fn speak_at(mut self, secs: f32, peak: f32) -> Self {
            let len = (secs * RATE as f32) as usize;
            let start = self.0.len();
            self.0.extend((0..len).map(|i| {
                let t = (start + i) as f32 / RATE as f32;
                (2.0 * std::f32::consts::PI * 220.0 * t).sin() * peak
            }));
            self
        }

        fn pause(mut self, secs: f32) -> Self {
            let len = (secs * RATE as f32) as usize;
            // Deterministic, roughly uniform noise at about -50 dBFS RMS.
            let mut seed = 0x2545_f491_u32;
            self.0.extend((0..len).map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.011
            }));
            self
        }

        /// A pause in a quiet room, around -70 dBFS.
        fn hush(mut self, secs: f32) -> Self {
            let start = self.0.len();
            self = self.pause(secs);
            for sample in &mut self.0[start..] {
                *sample *= 0.1;
            }
            self
        }
    }

    fn secs(at: usize) -> f32 {
        at as f32 / RATE as f32
    }

    /// Cut `samples` the way the live path does: feed it in `step`-sized
    /// pieces and cut as soon as a cut is available.
    fn cuts_when_fed_in_steps(samples: &[f32], step: usize) -> Vec<usize> {
        let mut cuts = Vec::new();
        let mut piece_start = 0;
        let mut available = 0;
        while available < samples.len() {
            available = (available + step).min(samples.len());
            while let Some(cut) = next_cut(&samples[piece_start..available], &POLICY, RATE) {
                piece_start += cut;
                cuts.push(piece_start);
            }
        }
        cuts
    }

    #[test]
    fn a_pause_after_enough_speech_is_cut_once_speech_resumes() {
        let take = Take::new().speak(5.0).pause(0.6).speak(2.0);
        let cut = next_cut(&take.0, &POLICY, RATE).expect("the pause should be cut");
        let at = secs(cut);
        assert!(
            (5.0..=5.6).contains(&at),
            "cut at {at:.2}s, outside the pause"
        );
    }

    #[test]
    fn a_pause_is_not_cut_until_the_speaker_carries_on() {
        // The pause at the end of a dictation must stay with the last words:
        // cut here and the final piece would be a sliver of room noise.
        let take = Take::new().speak(5.0).pause(1.5);
        assert_eq!(next_cut(&take.0, &POLICY, RATE), None);
    }

    #[test]
    fn a_pause_too_early_in_the_piece_is_passed_over() {
        let take = Take::new().speak(2.0).pause(0.6).speak(1.0);
        assert_eq!(next_cut(&take.0, &POLICY, RATE), None);

        // The next pause, once the piece is long enough, is the one taken.
        let take = take.speak(2.0).pause(0.6).speak(1.0);
        let at = secs(next_cut(&take.0, &POLICY, RATE).unwrap());
        assert!((5.6..=6.2).contains(&at), "cut at {at:.2}s");
    }

    #[test]
    fn a_short_gap_between_words_is_not_a_pause() {
        let take = Take::new().speak(5.0).pause(0.15).speak(5.0);
        assert_eq!(next_cut(&take.0, &POLICY, RATE), None);
    }

    #[test]
    fn leading_silence_is_never_a_place_to_cut() {
        // Nothing has been said yet, so there is no phrase to end.
        let take = Take::new().pause(6.0).speak(1.0);
        assert_eq!(next_cut(&take.0, &POLICY, RATE), None);
    }

    #[test]
    fn speech_that_never_pauses_is_cut_at_its_quietest_point_near_the_target() {
        // A dip that is not long enough to be a pause, inside the search
        // window around the 15 s target.
        let take = Take::new().speak(13.0).pause(0.1).speak(6.0);
        let cut = next_cut(&take.0, &POLICY, RATE).expect("a forced cut");
        let at = secs(cut);
        assert!(
            (13.0..=13.2).contains(&at),
            "forced cut at {at:.2}s, not in the dip"
        );
    }

    #[test]
    fn no_piece_is_ever_longer_than_the_forced_cut_allows() {
        // The guarantee decision 0001 needs: no single decode sees more than
        // `max_piece`, however the speaker talks.
        let take = Take::new().speak(40.0);
        let cuts = cuts_when_fed_in_steps(&take.0, 8_000);
        let mut start = 0;
        for cut in cuts {
            assert!(cut - start <= POLICY.max_piece(RATE));
            start = cut;
        }
        assert!(take.0.len() - start < POLICY.max_piece(RATE));
    }

    #[test]
    fn nothing_is_cut_before_there_is_enough_audio_to_decide() {
        let take = Take::new().speak(3.0);
        assert_eq!(next_cut(&take.0, &POLICY, RATE), None);
        assert_eq!(next_cut(&[], &POLICY, RATE), None);
    }

    #[test]
    fn feeding_in_steps_cuts_exactly_where_feeding_at_once_does() {
        // The property the offline measurement rests on. Pauses land just
        // either side of every boundary that matters: the minimum piece, the
        // forced window, and one another.
        let take = Take::new()
            .pause(0.4)
            .speak(4.2)
            .pause(0.5)
            .speak(1.0)
            .pause(0.35)
            .speak(7.0)
            .pause(0.8)
            .speak(17.5)
            .pause(0.32)
            .speak(3.0)
            .pause(2.0)
            .speak(9.0)
            .pause(0.4)
            .speak(0.6);
        let at_once = cuts_when_fed_in_steps(&take.0, take.0.len());
        assert!(
            at_once.len() >= 3,
            "the take should be cut several times: {at_once:?}"
        );
        for step in [160, 480, 1_000, 8_000, 16_000, 23_456] {
            assert_eq!(
                cuts_when_fed_in_steps(&take.0, step),
                at_once,
                "feeding {step} samples at a time moved a cut"
            );
        }
    }

    #[test]
    fn cuts_partition_the_audio_without_losing_any_of_it() {
        let take = Take::new()
            .speak(6.0)
            .pause(0.5)
            .speak(6.0)
            .pause(0.5)
            .speak(25.0)
            .pause(0.5)
            .speak(2.0);
        let cuts = cuts_when_fed_in_steps(&take.0, 8_000);
        let mut previous = 0;
        for &cut in &cuts {
            assert!(cut > previous, "cuts must move forward: {cuts:?}");
            previous = cut;
        }
        assert!(previous < take.0.len(), "the last piece must not be empty");
    }

    #[test]
    fn a_soft_speaker_is_judged_against_their_own_level() {
        // Someone speaking at about -36 dBFS whose quieter words dip to about
        // -44, under the absolute ceiling. Judged by the ceiling alone, half a
        // second of soft speech is a pause and would be cut through; judged
        // against their own level it is just a quieter word.
        let take = Take::new()
            .speak_at(5.0, 0.022)
            .speak_at(0.5, 0.0088)
            .speak_at(2.0, 0.022);
        assert_eq!(next_cut(&take.0, &POLICY, RATE), None);

        // The same speaker's real pause, in a quiet room, is still found. In
        // a noisier one it would not be, and the piece would wait for the
        // forced cut: slower to finish, but nothing is lost.
        let take = take.hush(0.6).speak_at(1.0, 0.022);
        let at = secs(next_cut(&take.0, &POLICY, RATE).unwrap());
        assert!((7.5..=8.1).contains(&at), "cut at {at:.2}s");
    }
}
