//! The ASR boundary (plan §6, §23.5, §23.7).
//!
//! Everything outside this module thinks in terms of `audio -> transcription`.
//! Model-specific detail — ONNX sessions, quantisation, chunking, tokenisers —
//! lives behind `SpeechRecognizer` and must not leak past it.

pub mod onnx;
pub mod segment;
pub mod stream;
pub mod types;

pub use segment::SplitPolicy;
pub use stream::Stream;
pub use types::{
    AudioBuffer, Capability, Language, LanguageSelection, Transcription, TranscriptionOptions,
};

#[derive(Debug, thiserror::Error)]
pub enum AsrError {
    #[error("no model is installed")]
    ModelNotInstalled,
    #[error("model failed to load: {0}")]
    ModelLoad(String),
    #[error("transcription failed: {0}")]
    Transcription(String),
    #[error("{language} is not supported by this model")]
    UnsupportedLanguage { language: String },
    #[error("this model cannot {0}")]
    UnsupportedCapability(&'static str),
    #[error("cancelled")]
    Cancelled,
}

/// A loadable speech-to-text model.
///
/// Implementations are expected to be usable across threads (`Send`) so the
/// recogniser can live behind a mutex and be driven from the hotkey thread.
pub trait SpeechRecognizer: Send {
    /// Stable identifier of the model this recogniser runs, e.g.
    /// `"parakeet-tdt-0.6b-v3"`. Matches the id in the model registry.
    fn model_id(&self) -> &str;

    /// Languages this model can transcribe.
    fn supported_languages(&self) -> &[Language];

    /// Optional features this model provides.
    fn capabilities(&self) -> &[Capability];

    fn supports(&self, capability: Capability) -> bool {
        self.capabilities().contains(&capability)
    }

    /// Whether the model's files are present on disk and ready to load.
    fn is_available(&self) -> bool;

    /// Load the model into memory. Idempotent: loading an already-loaded model
    /// is a no-op rather than an error.
    ///
    /// # Errors
    ///
    /// [`AsrError::ModelNotInstalled`] when the files are absent, or
    /// [`AsrError::ModelLoad`] when they are present but unusable.
    fn load(&mut self) -> Result<(), AsrError>;

    /// Release model memory. Idempotent.
    fn unload(&mut self);

    fn is_loaded(&self) -> bool;

    /// How long a piece of a recording this model may be handed, and where
    /// one may be cut. Engine-owned numbers (decision 0014).
    fn split_policy(&self) -> SplitPolicy;

    /// Decode one piece of 16 kHz audio in a single pass, loading the model
    /// first if need be.
    ///
    /// The piece is never longer than [`SplitPolicy::max_piece`]: everything
    /// that calls this goes through [`stream`], which cuts first. Callers
    /// outside `asr/` want [`transcribe`](Self::transcribe) or a stream.
    ///
    /// # Errors
    ///
    /// [`AsrError::ModelNotInstalled`] or [`AsrError::ModelLoad`] when the
    /// model cannot be loaded, or [`AsrError::Transcription`] when inference
    /// fails.
    fn decode(&mut self, samples: &[f32], language: &LanguageSelection)
        -> Result<String, AsrError>;

    /// Transcribe a complete audio buffer.
    ///
    /// The same path as decoding while recording, fed everything at once, so
    /// a recording is cut and decoded identically either way. May return a
    /// transcription whose text is empty — callers must check
    /// [`Transcription::is_empty`] rather than assuming success means text.
    ///
    /// # Errors
    ///
    /// [`AsrError::Transcription`] when inference fails, or one of the
    /// `Unsupported*` variants when `options` asks for something this model
    /// cannot do.
    fn transcribe(
        &mut self,
        audio: &AudioBuffer,
        options: &TranscriptionOptions,
    ) -> Result<Transcription, AsrError> {
        let stream = self.start_stream(options)?;
        self.finish_stream(stream, audio)
    }

    /// Begin decoding a recording that is still being made.
    ///
    /// # Errors
    ///
    /// One of the `Unsupported*` variants when `options` asks for something
    /// this model cannot do, before any audio is involved.
    fn start_stream(&self, options: &TranscriptionOptions) -> Result<Stream, AsrError> {
        stream::start(self, options)
    }

    /// Hand a stream more audio, decoding any piece that is now finished, and
    /// return the text of those pieces. Usually nothing is finished and this
    /// only appends.
    ///
    /// # Errors
    ///
    /// When decoding fails, or `stream` was started under another model. The
    /// stream is spent after an error.
    fn feed(&mut self, stream: &mut Stream, samples: &[f32]) -> Result<Vec<String>, AsrError> {
        stream::feed(self, stream, samples)
    }

    /// A rough decode of the piece the stream has not finished yet, for
    /// showing while the user talks. Settles nothing.
    ///
    /// # Errors
    ///
    /// When decoding fails, or `stream` was started under another model.
    fn preview(&mut self, stream: &Stream) -> Result<String, AsrError> {
        stream::preview(self, stream)
    }

    /// Decode what remains of `recording` and return the transcription of the
    /// whole of it.
    ///
    /// # Errors
    ///
    /// When decoding fails, or `stream` was started under another model or
    /// fed from another recording.
    fn finish_stream(
        &mut self,
        stream: Stream,
        recording: &AudioBuffer,
    ) -> Result<Transcription, AsrError> {
        stream::finish(self, stream, recording)
    }

    /// Ask an in-flight `transcribe` to stop early.
    ///
    /// The default is a no-op: cancellation is best-effort, and a recogniser
    /// that cannot interrupt itself is still a valid recogniser.
    fn cancel(&self) {}
}

/// Validate a language request against what a recogniser can actually do.
///
/// Keeps the capability check in one place instead of repeating it in each
/// implementation.
///
/// # Errors
///
/// [`AsrError::UnsupportedCapability`] when the recogniser cannot detect or
/// cannot be pinned, and [`AsrError::UnsupportedLanguage`] when it can be
/// pinned but not to the requested language.
pub fn check_language_request<R: SpeechRecognizer + ?Sized>(
    recognizer: &R,
    selection: &LanguageSelection,
) -> Result<(), AsrError> {
    match selection {
        LanguageSelection::Auto => {
            if recognizer.supports(Capability::LanguageDetection) {
                Ok(())
            } else {
                Err(AsrError::UnsupportedCapability("detect the language itself"))
            }
        }
        LanguageSelection::Fixed(code) => {
            if !recognizer.supports(Capability::LanguageSelection) {
                return Err(AsrError::UnsupportedCapability("be pinned to one language"));
            }
            if recognizer
                .supported_languages()
                .iter()
                .any(|l| l.code == *code)
            {
                Ok(())
            } else {
                Err(AsrError::UnsupportedLanguage {
                    language: code.clone(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeRecognizer {
        languages: Vec<Language>,
        capabilities: Vec<Capability>,
    }

    impl SpeechRecognizer for FakeRecognizer {
        fn model_id(&self) -> &'static str {
            "fake"
        }
        fn supported_languages(&self) -> &[Language] {
            &self.languages
        }
        fn capabilities(&self) -> &[Capability] {
            &self.capabilities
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
            SplitPolicy {
                min_piece_secs: 4.0,
                pause_secs: 0.3,
                resume_secs: 0.15,
                quiet_dbfs: -40.0,
                below_speech_db: 20.0,
                force_target_secs: 15.0,
                force_search_secs: 3.0,
            }
        }
        fn decode(&mut self, _: &[f32], _: &LanguageSelection) -> Result<String, AsrError> {
            Ok(String::new())
        }
    }

    fn detecting() -> FakeRecognizer {
        FakeRecognizer {
            languages: vec![Language::new("pl", "Polish"), Language::new("en", "English")],
            capabilities: vec![Capability::LanguageDetection],
        }
    }

    #[test]
    fn auto_is_allowed_when_the_model_detects_languages() {
        let r = detecting();
        assert!(check_language_request(&r, &LanguageSelection::Auto).is_ok());
    }

    #[test]
    fn auto_is_refused_when_the_model_cannot_detect() {
        let r = FakeRecognizer {
            languages: vec![Language::new("en", "English")],
            capabilities: vec![],
        };
        assert!(matches!(
            check_language_request(&r, &LanguageSelection::Auto),
            Err(AsrError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn pinning_a_language_needs_the_selection_capability() {
        // Parakeet v3 detects but cannot be pinned — exactly this case.
        let r = detecting();
        assert!(matches!(
            check_language_request(&r, &LanguageSelection::Fixed("pl".into())),
            Err(AsrError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn unknown_language_is_rejected() {
        let r = FakeRecognizer {
            languages: vec![Language::new("en", "English")],
            capabilities: vec![Capability::LanguageSelection],
        };
        assert!(matches!(
            check_language_request(&r, &LanguageSelection::Fixed("pl".into())),
            Err(AsrError::UnsupportedLanguage { .. })
        ));
    }

    #[test]
    fn supported_language_is_accepted() {
        let r = FakeRecognizer {
            languages: vec![Language::new("pl", "Polish")],
            capabilities: vec![Capability::LanguageSelection],
        };
        assert!(check_language_request(&r, &LanguageSelection::Fixed("pl".into())).is_ok());
    }
}
