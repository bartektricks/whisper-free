//! The ONNX speech recognisers (plan §6, §23.5, §23.7).
//!
//! This module is the only place that knows any particular speech model
//! exists. Everything model-specific stops here: the ONNX layout,
//! quantisation, how long a piece of audio a model is handed, and
//! `transcribe-rs`'s own API. Adding a model is a `ModelDescriptor` plus, if
//! it is a family we do not run yet, one [`OnnxEngine`] variant.
//!
//! Parakeet and Canary run through `transcribe-rs`. Cohere Transcribe 2 and
//! Nemotron 3.5 are families it does not have, so each has a file here that
//! drives `ort` itself and implements the crate's `SpeechModel` for it, which
//! leaves everything from [`OnnxRecognizer`] outwards unaware of the
//! difference (decision 0015).
//!
//! The Parakeet choices below are justified by measurement in
//! `docs/decisions/0001-parakeet-inference-runtime.md`.

mod cohere;
mod features;
mod nemotron;

use std::path::{Path, PathBuf};
use std::time::Instant;

use transcribe_rs::onnx::canary::CanaryModel;
use transcribe_rs::onnx::parakeet::ParakeetModel;
use transcribe_rs::onnx::Quantization;
use transcribe_rs::{set_ort_accelerator, OrtAccelerator, SpeechModel, TranscribeOptions};

use super::{AsrError, Capability, Language, LanguageSelection, SpeechRecognizer, SplitPolicy};

/// How a recording is cut into pieces for each model (decision 0014).
mod policy {
    use super::SplitPolicy;

    /// Measured on Canary 1B v2 for decision 0014; the forced cut is
    /// decision 0001's.
    ///
    /// Pieces shorter than about 8 s cost Canary context: the same six
    /// seconds decoded alone came back with words wrong that it got right
    /// inside fifteen. Pieces longer than that bought no accuracy and only
    /// lengthened the last one, which is the wait after release. A 0.2 s
    /// pause is a clause or sentence boundary in ordinary dictation, and
    /// cutting there cost nothing measurable against decoding whole.
    ///
    /// No piece is ever longer than 15 + 3 = 18 s, the old chunking threshold,
    /// and speech that never pauses is cut exactly where the old chunker cut.
    pub const CANARY: SplitPolicy = SplitPolicy {
        min_piece_secs: 8.0,
        pause_secs: 0.2,
        resume_secs: 0.15,
        quiet_dbfs: -40.0,
        below_speech_db: 20.0,
        force_target_secs: 15.0,
        force_search_secs: 3.0,
    };

    /// Inherited from Canary; decision 0014 did not measure Parakeet.
    ///
    /// The ceiling is the one that matters here, and it is Parakeet's own:
    /// decision 0001 found a single long Parakeet pass can decode to an empty
    /// string even when it plainly contains speech, and that ~15 s pieces
    /// recover it. Measure before shortening its pieces.
    pub const PARAKEET: SplitPolicy = CANARY;

    /// Inherited from Canary, and safe rather than measured (decision 0015).
    /// Cohere takes up to 35 s in one pass, so the 18 s ceiling never bites;
    /// pieces of eight seconds and more give it the context Canary needed.
    pub const COHERE: SplitPolicy = CANARY;

    /// Inherited from Canary. Nemotron streams, so a long piece costs it no
    /// more per second than a short one, but every piece starts from empty
    /// caches and the same reasons for pieces of eight seconds apply.
    pub const NEMOTRON: SplitPolicy = CANARY;
}

/// Which model family a recogniser drives.
///
/// The variants exist because the families load differently and disagree
/// about language, not because anything outside this module cares which is
/// which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnnxEngine {
    Parakeet,
    Canary,
    Cohere,
    Nemotron,
}

impl OnnxEngine {
    const fn split_policy(self) -> SplitPolicy {
        match self {
            Self::Parakeet => policy::PARAKEET,
            Self::Canary => policy::CANARY,
            Self::Cohere => policy::COHERE,
            Self::Nemotron => policy::NEMOTRON,
        }
    }

    fn load(self, dir: &Path) -> Result<Box<dyn SpeechModel>, AsrError> {
        let load = |e: transcribe_rs::TranscribeError| {
            tracing::error!(error = %e, "speech model failed to load");
            AsrError::ModelLoad(e.to_string())
        };
        match self {
            Self::Parakeet => ParakeetModel::load(dir, &Quantization::Int8)
                .map(|m| -> Box<dyn SpeechModel> { Box::new(m) })
                .map_err(load),
            Self::Canary => CanaryModel::load(dir, &Quantization::Int8)
                .map(|m| -> Box<dyn SpeechModel> { Box::new(m) })
                .map_err(load),
            Self::Cohere => cohere::CohereModel::load(dir)
                .map(|m| -> Box<dyn SpeechModel> { Box::new(m) })
                .map_err(load),
            Self::Nemotron => nemotron::NemotronModel::load(dir)
                .map(|m| -> Box<dyn SpeechModel> { Box::new(m) })
                .map_err(load),
        }
    }
}

/// Close up the space Canary leaves before punctuation.
///
/// Canary decodes German as `Wie geht es dir heute ? Das ist wunderbar .`,
/// a space before every terminal mark, because the punctuation arrives as its
/// own token and nothing joins it back on. Its English and French output has
/// no such spacing at all, which is what makes this safe to apply everywhere:
/// there is no legitimate space to destroy, not even the narrow one French
/// typography puts before `?` and `!`, because the model never emits it.
/// Parakeet does not produce the artefact either, so this is a no-op there.
///
/// Deliberately only the marks that are always tight against the word before
/// them. Quotes and brackets are left alone: getting those right needs to know
/// which side of a pair each one is, and guessing wrong moves the space to the
/// wrong place rather than removing it.
fn tidy_punctuation(text: &str) -> String {
    const TIGHT: [char; 6] = ['.', ',', '!', '?', ';', ':'];

    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if TIGHT.contains(&ch) {
            while out.ends_with(' ') {
                out.pop();
            }
        }
        out.push(ch);
    }
    out
}

pub struct OnnxRecognizer {
    model_id: String,
    engine: OnnxEngine,
    model_dir: PathBuf,
    languages: Vec<Language>,
    capabilities: Vec<Capability>,
    /// File names the descriptor declares, so availability is checked against
    /// what this model actually needs rather than a name hardcoded here.
    files: Vec<String>,
    model: Option<Box<dyn SpeechModel>>,
}

impl OnnxRecognizer {
    pub fn new(
        model_id: impl Into<String>,
        engine: OnnxEngine,
        model_dir: PathBuf,
        languages: Vec<Language>,
        capabilities: Vec<Capability>,
        files: Vec<String>,
    ) -> Self {
        Self {
            model_id: model_id.into(),
            engine,
            model_dir,
            languages,
            capabilities,
            files,
            model: None,
        }
    }

    /// Translate the app's language selection into what the crate expects.
    ///
    /// `None` means "work it out", which is what Parakeet does and Canary
    /// cannot; a caller only reaches here once `check_language_request` has
    /// agreed the model can honour what was asked.
    fn transcribe_options(selection: &LanguageSelection) -> TranscribeOptions {
        TranscribeOptions {
            language: match selection {
                LanguageSelection::Auto => None,
                LanguageSelection::Fixed(code) => Some(code.clone()),
            },
            ..Default::default()
        }
    }
}

impl SpeechRecognizer for OnnxRecognizer {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn supported_languages(&self) -> &[Language] {
        &self.languages
    }

    fn capabilities(&self) -> &[Capability] {
        &self.capabilities
    }

    fn is_available(&self) -> bool {
        !self.files.is_empty()
            && self
                .files
                .iter()
                .all(|name| self.model_dir.join(name).exists())
    }

    fn load(&mut self) -> Result<(), AsrError> {
        if self.model.is_some() {
            return Ok(());
        }
        if !self.is_available() {
            return Err(AsrError::ModelNotInstalled);
        }

        // CPU, deliberately: CoreML measured 2.9x slower and used 4.5x the
        // memory on this int8 graph (decision 0001).
        set_ort_accelerator(OrtAccelerator::CpuOnly);

        let started = Instant::now();
        let model = self.engine.load(&self.model_dir)?;

        tracing::info!(
            event = "model_loaded",
            model_id = %self.model_id,
            load_ms = crate::millis(started.elapsed())
        );
        self.model = Some(model);
        Ok(())
    }

    fn unload(&mut self) {
        if self.model.take().is_some() {
            tracing::info!(event = "model_unloaded", model_id = %self.model_id);
        }
    }

    fn is_loaded(&self) -> bool {
        self.model.is_some()
    }

    fn split_policy(&self) -> SplitPolicy {
        self.engine.split_policy()
    }

    fn decode(
        &mut self,
        samples: &[f32],
        language: &LanguageSelection,
    ) -> Result<String, AsrError> {
        self.load()?;
        let model = self.model.as_deref_mut().ok_or(AsrError::ModelNotInstalled)?;

        let result = model
            .transcribe(samples, &Self::transcribe_options(language))
            .map_err(|e| {
                tracing::warn!(error = %e, "transcription failed");
                AsrError::Transcription(e.to_string())
            })?;
        Ok(tidy_punctuation(result.text.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::{AudioBuffer, TranscriptionOptions};

    fn parakeet(dir: PathBuf) -> OnnxRecognizer {
        OnnxRecognizer::new(
            "parakeet-tdt-0.6b-v3",
            OnnxEngine::Parakeet,
            dir,
            vec![
                Language::new("pl", "Polish"),
                Language::new("en", "English"),
            ],
            vec![Capability::LanguageDetection, Capability::Punctuation],
            vec!["vocab.txt".to_string()],
        )
    }

    fn canary(dir: PathBuf) -> OnnxRecognizer {
        OnnxRecognizer::new(
            "canary-1b-v2",
            OnnxEngine::Canary,
            dir,
            vec![
                Language::new("pl", "Polish"),
                Language::new("en", "English"),
            ],
            vec![Capability::LanguageSelection, Capability::Punctuation],
            vec!["vocab.txt".to_string()],
        )
    }

    #[test]
    fn a_missing_model_directory_is_not_available() {
        let r = parakeet(PathBuf::from("/nonexistent/model/dir"));
        assert!(!r.is_available());
        assert!(!r.is_loaded());
    }

    #[test]
    fn loading_without_the_files_reports_a_missing_model() {
        let mut r = parakeet(PathBuf::from("/nonexistent/model/dir"));
        assert!(matches!(r.load(), Err(AsrError::ModelNotInstalled)));
    }

    #[test]
    fn unloading_when_nothing_is_loaded_is_harmless() {
        let mut r = parakeet(PathBuf::from("/nonexistent/model/dir"));
        r.unload();
        r.unload();
        assert!(!r.is_loaded());
    }

    #[test]
    fn pinning_a_language_is_refused_before_any_model_work_happens() {
        // Parakeet cannot honour a fixed language, so the request must fail on
        // capability rather than load a 650 MB model and ignore the option.
        let mut r = parakeet(PathBuf::from("/nonexistent/model/dir"));
        let audio = AudioBuffer::new(vec![0.0; 16_000], 16_000);
        let options = TranscriptionOptions {
            language: LanguageSelection::Fixed("pl".into()),
        };
        assert!(matches!(
            r.transcribe(&audio, &options),
            Err(AsrError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn asking_canary_to_detect_is_refused_the_same_way() {
        // The mirror image, and the reason both capabilities exist: Canary is
        // told the language or it is told nothing useful.
        let mut r = canary(PathBuf::from("/nonexistent/model/dir"));
        let audio = AudioBuffer::new(vec![0.0; 16_000], 16_000);
        let options = TranscriptionOptions {
            language: LanguageSelection::Auto,
        };
        assert!(matches!(
            r.transcribe(&audio, &options),
            Err(AsrError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn a_pinned_language_reaches_the_engine_and_auto_leaves_it_open() {
        // The bug this guards against is silent: passing the crate's default
        // options drops the user's language and Canary quietly decodes English.
        let pinned = OnnxRecognizer::transcribe_options(&LanguageSelection::Fixed("pl".into()));
        assert_eq!(pinned.language.as_deref(), Some("pl"));

        let auto = OnnxRecognizer::transcribe_options(&LanguageSelection::Auto);
        assert_eq!(auto.language, None);
    }

    #[test]
    fn availability_is_checked_against_every_file_the_model_declares() {
        let dir = std::env::temp_dir().join("whisperfree-onnx-availability");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut r = canary(dir.clone());
        r.files = vec!["vocab.txt".into(), "nemo128.onnx".into()];
        std::fs::write(dir.join("vocab.txt"), b"x").unwrap();
        assert!(!r.is_available(), "one file present is not installed");

        std::fs::write(dir.join("nemo128.onnx"), b"x").unwrap();
        assert!(r.is_available());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn punctuation_is_closed_up_against_the_word_before_it() {
        // Measured output from Canary 180M Flash on German audio. Pasting this
        // into a document verbatim is visibly wrong, and no later stage in the
        // pipeline would fix it: the dictionary replaces words, and refinement
        // is opt-in and allowed to decline.
        assert_eq!(
            tidy_punctuation("Wie geht es dir heute ? Das ist wunderbar ."),
            "Wie geht es dir heute? Das ist wunderbar."
        );
        assert_eq!(
            tidy_punctuation("Guten Tag . Dies ist ein Test ."),
            "Guten Tag. Dies ist ein Test."
        );
    }

    #[test]
    fn text_that_was_already_right_is_left_exactly_as_it_was() {
        // Parakeet and Canary's own English and French output, which must
        // survive this untouched — the step is a repair, not a style.
        for text in [
            "Bonjour, ceci est un test de reconnaissance vocale en français.",
            "The quick brown fox jumps over the lazy dog.",
            "Hello, this is a test of English speech recognition. Does it work?",
            "Hola, esto es una prueba del reconocimiento de voz en español.",
            "",
        ] {
            assert_eq!(tidy_punctuation(text), text);
        }
    }

    #[test]
    fn only_spaces_immediately_before_the_mark_are_removed() {
        // Nothing else about the text may move: a newline is structure, and
        // the space *after* a mark is what separates the next sentence.
        assert_eq!(tidy_punctuation("one . two"), "one. two");
        assert_eq!(tidy_punctuation("one\n. two"), "one\n. two");
        assert_eq!(tidy_punctuation("a   ,   b"), "a,   b");
        assert_eq!(tidy_punctuation("wait ..."), "wait...");
    }

    // Asserting on constants is the point here: these are tuning values, and
    // the test exists so that editing one past a measured boundary fails.
    #[test]
    fn no_piece_is_longer_than_the_length_that_decoded_cleanly() {
        // Decision 0001: 15 s decoded fine on its own, 20 s and 29 s did not.
        // The forced cut is the longest piece any decode sees, so it must not
        // let a known-bad length through as a single pass.
        for policy in [policy::PARAKEET, policy::CANARY, policy::COHERE, policy::NEMOTRON] {
            let longest = policy.force_target_secs + policy.force_search_secs;
            assert!(longest >= 15.0);
            assert!(longest < 20.0);
            assert!(policy.min_piece_secs < policy.force_target_secs - policy.force_search_secs);
        }
    }
}
