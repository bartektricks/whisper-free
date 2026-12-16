//! A recording decoded while it is still being made (decision 0014).
//!
//! The models here only decode finished audio, so "live" means: cut the
//! recording at pauses as it grows ([`super::segment`]), decode each finished
//! piece once in the background, and on release decode only what is left.
//! Every sample is decoded exactly once, so this costs no more work than
//! decoding the whole recording at the end; it only does most of it sooner.
//!
//! Nothing here is model-specific. An engine supplies two things through
//! [`SpeechRecognizer`]: a single-pass `decode`, and the `split_policy` that
//! says how long a piece its model tolerates. Batch transcription goes through
//! the same path, so the offline measurement and the live app agree.

use std::time::{Duration, Instant};

use super::segment::{next_cut, SplitPolicy};
use super::{
    check_language_request, AsrError, AudioBuffer, LanguageSelection, SpeechRecognizer,
    Transcription, TranscriptionOptions,
};

/// Every recogniser takes 16 kHz audio (decision 0001).
const SAMPLE_RATE: u32 = crate::audio::TARGET_SAMPLE_RATE;

/// A recording being decoded piece by piece.
///
/// Opaque outside `asr/`: where it was cut and what each piece said are its
/// own business until [`finish`] hands back the whole transcription. After any
/// error it is spent, and the caller falls back to decoding the recording
/// whole.
pub struct Stream {
    model_id: String,
    language: LanguageSelection,
    policy: SplitPolicy,
    /// Audio of the piece being built, from the last cut on.
    pending: Vec<f32>,
    /// Samples handed over so far, settled or not.
    fed: usize,
    /// Where each settled piece ended, counted from the start of the recording.
    cuts: Vec<usize>,
    /// What each settled piece said, in order.
    pieces: Vec<String>,
    /// Time spent decoding settled pieces.
    inference: Duration,
}

impl Stream {
    /// How many samples of the recording have been handed over.
    #[must_use]
    pub const fn fed(&self) -> usize {
        self.fed
    }

    /// The language this stream was started for. A recording whose settings
    /// changed underneath it is decoded afresh rather than finished here.
    #[must_use]
    pub const fn language(&self) -> &LanguageSelection {
        &self.language
    }

    /// Where the settled pieces end, in samples from the start of the
    /// recording. A shape, for diagnostics: it says nothing about the words.
    #[must_use]
    pub fn cuts(&self) -> &[usize] {
        &self.cuts
    }

    /// The text of every settled piece, joined.
    #[must_use]
    pub fn settled_text(&self) -> String {
        join(&self.pieces)
    }

    /// How much audio is waiting in the piece not yet settled.
    #[must_use]
    pub const fn unsettled_samples(&self) -> usize {
        self.pending.len()
    }

    /// Refuse a recogniser other than the one the stream was started under.
    ///
    /// The recogniser is swapped when the user picks another model, which can
    /// happen mid-recording. Pieces from two models would be stitched into one
    /// text, so the stream is abandoned instead.
    fn belongs_to<R: SpeechRecognizer + ?Sized>(&self, recognizer: &R) -> Result<(), AsrError> {
        if recognizer.model_id() == self.model_id {
            Ok(())
        } else {
            Err(AsrError::Transcription(
                "the recording was started under another model".into(),
            ))
        }
    }
}

/// Begin a stream. The language request is checked here, before any audio,
/// exactly as a one-shot transcription checks it.
pub(super) fn start<R: SpeechRecognizer + ?Sized>(
    recognizer: &R,
    options: &TranscriptionOptions,
) -> Result<Stream, AsrError> {
    check_language_request(recognizer, &options.language)?;
    Ok(Stream {
        model_id: recognizer.model_id().to_owned(),
        language: options.language.clone(),
        policy: recognizer.split_policy(),
        pending: Vec::new(),
        fed: 0,
        cuts: Vec::new(),
        pieces: Vec::new(),
        inference: Duration::ZERO,
    })
}

/// Hand over more audio and decode any piece it completes.
pub(super) fn feed<R: SpeechRecognizer + ?Sized>(
    recognizer: &mut R,
    stream: &mut Stream,
    samples: &[f32],
) -> Result<Vec<String>, AsrError> {
    stream.belongs_to(recognizer)?;
    stream.pending.extend_from_slice(samples);
    stream.fed = stream.fed.saturating_add(samples.len());
    settle(recognizer, stream)
}

/// Decode the unsettled piece as it stands, without settling anything.
///
/// For showing the user a rough version of what they are saying. The text
/// pasted at the end never comes from here: the piece is decoded again once
/// it is finished, with the words that complete it.
pub(super) fn preview<R: SpeechRecognizer + ?Sized>(
    recognizer: &mut R,
    stream: &Stream,
) -> Result<String, AsrError> {
    stream.belongs_to(recognizer)?;
    if stream.pending.is_empty() {
        return Ok(String::new());
    }
    recognizer.decode(&stream.pending, &stream.language)
}

/// Decode whatever of `recording` the stream has not settled, and return the
/// transcription of all of it.
///
/// `recording` is the whole take, the same samples the stream was fed from;
/// the stream knows how far it got and takes the rest from there.
pub(super) fn finish<R: SpeechRecognizer + ?Sized>(
    recognizer: &mut R,
    mut stream: Stream,
    recording: &AudioBuffer,
) -> Result<Transcription, AsrError> {
    stream.belongs_to(recognizer)?;
    let started = Instant::now();

    let Some(rest) = recording.samples.get(stream.fed..) else {
        return Err(AsrError::Transcription(
            "the stream was fed more audio than the recording holds".into(),
        ));
    };
    stream.pending.extend_from_slice(rest);
    stream.fed = recording.samples.len();
    settle(recognizer, &mut stream)?;

    let last = std::mem::take(&mut stream.pending);
    if !last.is_empty() {
        let decoding = Instant::now();
        let text = recognizer.decode(&last, &stream.language)?;
        stream.inference = stream.inference.saturating_add(decoding.elapsed());
        stream.pieces.push(text);
    }

    Ok(Transcription {
        text: join(&stream.pieces),
        // The engines do not report which language they detected, so claiming
        // one would be a guess. When the user pinned one we do know.
        language: match &stream.language {
            LanguageSelection::Fixed(code) => recognizer
                .supported_languages()
                .iter()
                .find(|l| l.code == *code)
                .cloned(),
            LanguageSelection::Auto => None,
        },
        duration: stream.inference,
        audio_duration: recording.duration(),
        pieces: stream.pieces.len(),
        finish_duration: started.elapsed(),
    })
}

/// Cut and decode every piece the pending audio now completes.
fn settle<R: SpeechRecognizer + ?Sized>(
    recognizer: &mut R,
    stream: &mut Stream,
) -> Result<Vec<String>, AsrError> {
    let mut settled = Vec::new();
    while let Some(cut) = next_cut(&stream.pending, &stream.policy, SAMPLE_RATE) {
        let piece: Vec<f32> = stream.pending.drain(..cut).collect();
        let decoding = Instant::now();
        let text = recognizer.decode(&piece, &stream.language)?;
        let took = decoding.elapsed();
        stream.inference = stream.inference.saturating_add(took);

        let end = stream.cuts.last().copied().unwrap_or(0).saturating_add(cut);
        stream.cuts.push(end);

        // Shapes only, never the words (plan §18).
        tracing::debug!(
            event = "live_piece_decoded",
            audio_ms = crate::millis(AudioBuffer::new(piece, SAMPLE_RATE).duration()),
            inference_ms = crate::millis(took),
            chars = text.chars().count()
        );
        stream.pieces.push(text.clone());
        settled.push(text);
    }
    Ok(settled)
}

/// The pieces as one text. Each was decoded on its own, so each is trimmed and
/// an empty one (a stretch the model heard nothing in) leaves no double space.
fn join(pieces: &[String]) -> String {
    pieces
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::{Capability, Language};

    /// Decodes a piece into a token naming its length, so a test can see
    /// exactly which audio each piece covered.
    struct Counting {
        id: &'static str,
        decoded: Vec<usize>,
    }

    impl Counting {
        fn new(id: &'static str) -> Self {
            Self {
                id,
                decoded: Vec::new(),
            }
        }
    }

    const POLICY: SplitPolicy = SplitPolicy {
        min_piece_secs: 4.0,
        pause_secs: 0.3,
        resume_secs: 0.15,
        quiet_dbfs: -40.0,
        below_speech_db: 20.0,
        force_target_secs: 15.0,
        force_search_secs: 3.0,
    };

    impl SpeechRecognizer for Counting {
        fn model_id(&self) -> &str {
            self.id
        }
        fn supported_languages(&self) -> &[Language] {
            &[]
        }
        fn capabilities(&self) -> &[Capability] {
            &[Capability::LanguageDetection]
        }
        fn is_available(&self) -> bool {
            true
        }
        fn load(&mut self) -> Result<(), AsrError> {
            Ok(())
        }
        fn unload(&mut self) {}
        fn is_loaded(&self) -> bool {
            true
        }
        fn split_policy(&self) -> SplitPolicy {
            POLICY
        }
        fn decode(&mut self, samples: &[f32], _: &LanguageSelection) -> Result<String, AsrError> {
            self.decoded.push(samples.len());
            Ok(format!("[{}]", samples.len()))
        }
    }

    /// Speech as a loud tone, pauses as silence.
    fn take(parts: &[(bool, f32)]) -> AudioBuffer {
        let mut samples = Vec::new();
        for &(speech, secs) in parts {
            let len = (secs * SAMPLE_RATE as f32) as usize;
            let start = samples.len();
            samples.extend((0..len).map(|i| {
                if speech {
                    ((start + i) as f32 * 0.0863).sin() * 0.3
                } else {
                    0.0
                }
            }));
        }
        AudioBuffer::new(samples, SAMPLE_RATE)
    }

    fn options() -> TranscriptionOptions {
        TranscriptionOptions::default()
    }

    #[test]
    fn a_short_recording_is_decoded_in_one_pass() {
        // No pause worth cutting at, so nothing changes for the dictations
        // that were already quick.
        let audio = take(&[(true, 3.0), (false, 0.5), (true, 2.0)]);
        let mut r = Counting::new("m");
        let t = r.transcribe(&audio, &options()).unwrap();
        assert_eq!(r.decoded, vec![audio.samples.len()]);
        assert_eq!(t.pieces, 1);
        assert_eq!(t.text, format!("[{}]", audio.samples.len()));
    }

    #[test]
    fn decoding_while_recording_gives_the_text_decoding_afterwards_would() {
        let audio = take(&[
            (true, 5.0),
            (false, 0.6),
            (true, 6.0),
            (false, 0.5),
            (true, 20.0),
            (false, 0.4),
            (true, 3.0),
        ]);

        let mut batch = Counting::new("m");
        let whole = batch.transcribe(&audio, &options()).unwrap();
        assert!(
            whole.pieces >= 3,
            "expected several pieces, got {}",
            whole.pieces
        );

        let mut live = Counting::new("m");
        let mut stream = live.start_stream(&options()).unwrap();
        for chunk in audio.samples.chunks(8_000) {
            live.feed(&mut stream, chunk).unwrap();
        }
        let streamed = live.finish_stream(stream, &audio).unwrap();

        assert_eq!(streamed.text, whole.text);
        assert_eq!(
            live.decoded, batch.decoded,
            "the same audio decoded differently"
        );
        assert_eq!(live.decoded.iter().sum::<usize>(), audio.samples.len());
    }

    #[test]
    fn finishing_decodes_only_what_the_recording_has_not_settled() {
        // The whole point: by release, the earlier pieces are already done.
        let audio = take(&[(true, 6.0), (false, 0.6), (true, 2.0)]);
        let mut r = Counting::new("m");
        let mut stream = r.start_stream(&options()).unwrap();
        r.feed(&mut stream, &audio.samples).unwrap();
        assert_eq!(
            r.decoded.len(),
            1,
            "the first phrase should settle while recording"
        );
        let settled = r.decoded[0];

        let t = r.finish_stream(stream, &audio).unwrap();
        assert_eq!(r.decoded, vec![settled, audio.samples.len() - settled]);
        assert_eq!(t.pieces, 2);
    }

    #[test]
    fn a_partly_fed_stream_takes_the_rest_from_the_recording() {
        // The feeder stops a beat before the microphone does; whatever it did
        // not hand over is read from the final buffer.
        let audio = take(&[(true, 6.0), (false, 0.6), (true, 4.0)]);
        let mut r = Counting::new("m");
        let mut stream = r.start_stream(&options()).unwrap();
        r.feed(&mut stream, &audio.samples[..50_000]).unwrap();
        let t = r.finish_stream(stream, &audio).unwrap();
        assert_eq!(r.decoded.iter().sum::<usize>(), audio.samples.len());
        assert_eq!(t.pieces, 2);
    }

    #[test]
    fn a_preview_decodes_the_unsettled_piece_and_settles_nothing() {
        let audio = take(&[(true, 6.0), (false, 0.6), (true, 2.0)]);
        let mut r = Counting::new("m");
        let mut stream = r.start_stream(&options()).unwrap();
        r.feed(&mut stream, &audio.samples).unwrap();
        let unsettled = stream.unsettled_samples();

        let preview = r.preview(&stream).unwrap();
        assert_eq!(preview, format!("[{unsettled}]"));
        assert_eq!(stream.unsettled_samples(), unsettled);
        assert_eq!(stream.cuts().len(), 1);
    }

    #[test]
    fn a_stream_is_refused_by_a_model_it_was_not_started_under() {
        // Choosing another model mid-recording swaps the recogniser. Stitching
        // the two models' pieces together is the thing being prevented.
        let audio = take(&[(true, 2.0)]);
        let first = Counting::new("first");
        let stream = first.start_stream(&options()).unwrap();
        let mut second = Counting::new("second");
        assert!(matches!(
            second.finish_stream(stream, &audio),
            Err(AsrError::Transcription(_))
        ));
        assert_eq!(second.decoded, Vec::<usize>::new());
    }

    #[test]
    fn a_stream_ahead_of_its_recording_is_refused_rather_than_misread() {
        let mut r = Counting::new("m");
        let mut stream = r.start_stream(&options()).unwrap();
        r.feed(&mut stream, &[0.0; 2_000]).unwrap();
        let shorter = AudioBuffer::new(vec![0.0; 1_000], SAMPLE_RATE);
        assert!(r.finish_stream(stream, &shorter).is_err());
    }

    #[test]
    fn the_language_request_is_checked_before_any_audio() {
        let r = Counting::new("m");
        let pinned = TranscriptionOptions {
            language: LanguageSelection::Fixed("pl".into()),
        };
        assert!(matches!(
            r.start_stream(&pinned),
            Err(AsrError::UnsupportedCapability(_))
        ));
        assert_eq!(r.decoded, Vec::<usize>::new());
    }

    #[test]
    fn pieces_join_with_single_spaces_and_skip_empty_ones() {
        let pieces = [
            "Hello there. ".to_owned(),
            String::new(),
            " How are you?".to_owned(),
        ];
        assert_eq!(join(&pieces), "Hello there. How are you?");
    }
}
