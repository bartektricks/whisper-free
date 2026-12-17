//! Cohere Transcribe 2 (decision 0015): a Conformer encoder and a small
//! cached Transformer decoder, prompted with the language or with "work it
//! out".
//!
//! `transcribe-rs` runs the first Cohere release, whose prompt and file layout
//! this one does not share, so the decoding loop lives here. It is the
//! refiner's loop in miniature: greedy, one token a step, the cache fed back.
//! Two things are particular to this graph. Its front end is not in the
//! export, so the features come from [`super::features`], normalised per band
//! as `NeMo` trained it. And the decoder carries two caches per layer: its own,
//! which grows a token at a time, and the cross-attention keys over the
//! encoder's output, which the graph computes on the first step when handed
//! an empty one and which are then fed back unchanged.

use std::path::Path;

use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, ValueType};
use tokenizers::Tokenizer;
use transcribe_rs::onnx::session::create_session;
use transcribe_rs::{
    ModelCapabilities, SpeechModel, TranscribeError, TranscribeOptions, TranscriptionResult,
};

use super::features::{LogMel, Normalise, MEL_BANDS};

pub const ENCODER: &str = "encoder_model_q4.onnx";
pub const DECODER: &str = "decoder_model_merged_q4.onnx";
pub const TOKENIZER: &str = "tokenizer.json";

/// The model card's fourteen, every one of which decoded our clips.
const LANGUAGES: &[&str] = &[
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

/// The prompt the processor builds, up to the language slot: a word-boundary
/// marker, then context, transcript, punctuation on, and verbatim rather than
/// "clean". Clean drops what it judges to be disfluency, which is the cleanup
/// model's job in this app and is opt-in there; a speech model that rewrote by
/// default would take that choice away.
const PROMPT: [&str; 5] = [
    "\u{2581}",
    "<|startofcontext|>",
    "<|startoftranscript|>",
    "<|pnc|>",
    "<|verbatim|>",
];
const DETECT: &str = "<|unklang|>";
const END: &str = "<|endoftext|>";

/// Generous for anything this app hands it. A piece is at most 18 s (decision
/// 0001's ceiling), which is well under a hundred words in any language the
/// model speaks; this only stops a decode that has stopped making sense.
const TOKENS_PER_SECOND: usize = 12;
const MIN_TOKENS: usize = 32;

pub struct CohereModel {
    encoder: Session,
    decoder: Session,
    tokenizer: Tokenizer,
    mel: LogMel,
    prompt: Vec<i64>,
    detect: i64,
    end: u32,
    cache: Vec<CacheSlot>,
}

/// One `past_key_values.N.{decoder,encoder}.{key,value}` input and the
/// `present.…` output that feeds it next step.
struct CacheSlot {
    input: String,
    output: String,
    heads: usize,
    head_dim: usize,
}

impl CohereModel {
    /// # Errors
    ///
    /// When a file is missing or the graphs are not the shape this expects.
    pub fn load(dir: &Path) -> Result<Self, TranscribeError> {
        for name in [ENCODER, DECODER, TOKENIZER] {
            if !dir.join(name).exists() {
                return Err(TranscribeError::ModelNotFound(dir.join(name)));
            }
        }
        let encoder = create_session(&dir.join(ENCODER))?;
        let decoder = create_session(&dir.join(DECODER))?;
        let tokenizer = Tokenizer::from_file(dir.join(TOKENIZER))
            .map_err(|e| TranscribeError::Config(format!("tokeniser: {e}")))?;

        let id = |token: &str| -> Result<u32, TranscribeError> {
            tokenizer
                .token_to_id(token)
                .ok_or_else(|| TranscribeError::Config(format!("no {token} in the vocabulary")))
        };
        let prompt = PROMPT
            .iter()
            .map(|t| id(t).map(i64::from))
            .collect::<Result<Vec<_>, _>>()?;
        let detect = i64::from(id(DETECT)?);
        let end = id(END)?;
        let cache = read_cache(&decoder)?;

        Ok(Self {
            encoder,
            decoder,
            tokenizer,
            mel: LogMel::new(),
            prompt,
            detect,
            end,
            cache,
        })
    }

    fn language_token(&self, language: Option<&str>) -> i64 {
        language
            .filter(|code| LANGUAGES.contains(code))
            .and_then(|code| self.tokenizer.token_to_id(&format!("<|{code}|>")))
            .map_or(self.detect, i64::from)
    }

    fn encode(&mut self, samples: &[f32]) -> Result<DynValue, TranscribeError> {
        let (features, frames) = self.mel.compute(samples, Normalise::PerBand);
        let input = Tensor::from_array((vec![1_i64, to_i64(frames), to_i64(MEL_BANDS)], features))?;
        let mut outputs = self.encoder.run(ort::inputs!["input_features" => input])?;
        outputs
            .remove("last_hidden_state")
            .ok_or_else(|| TranscribeError::Inference("the encoder produced no hidden state".into()))
    }

    fn generate(
        &mut self,
        hidden: &DynValue,
        language: i64,
        limit: usize,
    ) -> Result<Vec<u32>, TranscribeError> {
        let mut step: Vec<i64> = self.prompt.clone();
        step.push(language);

        let mut past = self
            .cache
            .iter()
            .map(|slot| empty_cache(slot.heads, slot.head_dim))
            .collect::<Result<Vec<_>, _>>()?;
        let mut generated = Vec::new();

        while generated.len() < limit {
            let ids = Tensor::from_array((vec![1_i64, to_i64(step.len())], step.clone()))?;
            let mut inputs: Vec<(String, SessionInputValue<'_>)> = vec![
                ("input_ids".into(), ids.into()),
                ("encoder_hidden_states".into(), hidden.into()),
            ];
            for (slot, value) in self.cache.iter().zip(&past) {
                inputs.push((slot.input.clone(), value.into()));
            }
            let mut outputs = self.decoder.run(inputs)?;

            let next = {
                let (shape, data) = outputs
                    .get("logits")
                    .ok_or_else(|| TranscribeError::Inference("the decoder produced no logits".into()))?
                    .try_extract_tensor::<f32>()?;
                argmax_last(shape, data)?
            };

            let mut next_past = Vec::with_capacity(self.cache.len());
            for slot in &self.cache {
                next_past.push(outputs.remove(slot.output.as_str()).ok_or_else(|| {
                    TranscribeError::Inference(format!("the decoder produced no {}", slot.output))
                })?);
            }
            past = next_past;

            if next == self.end {
                break;
            }
            generated.push(next);
            step = vec![i64::from(next)];
        }
        Ok(generated)
    }
}

impl SpeechModel for CohereModel {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            name: "Cohere Transcribe 2",
            engine_id: "cohere_v2",
            sample_rate: 16_000,
            languages: LANGUAGES,
            supports_timestamps: false,
            supports_translation: false,
            supports_streaming: false,
        }
    }

    fn transcribe_raw(
        &mut self,
        samples: &[f32],
        options: &TranscribeOptions,
    ) -> Result<TranscriptionResult, TranscribeError> {
        if samples.is_empty() {
            return Ok(TranscriptionResult {
                text: String::new(),
                segments: None,
            });
        }
        let language = self.language_token(options.language.as_deref());
        let hidden = self.encode(samples)?;
        let seconds = samples.len() / 16_000;
        let limit = seconds
            .saturating_add(1)
            .saturating_mul(TOKENS_PER_SECOND)
            .max(MIN_TOKENS);
        let ids = self.generate(&hidden, language, limit)?;
        let text = self
            .tokenizer
            .decode(&ids, true)
            // Dropped rather than interpolated: a detokenising error could
            // quote the text, and logs carry shapes, never words.
            .map_err(|_| TranscribeError::Inference("the output could not be detokenised".into()))?;
        Ok(TranscriptionResult {
            text: text.trim().to_string(),
            segments: None,
        })
    }
}

/// The cache inputs, in the order the graph declares them, each with the
/// output that refills it and the dimensions an empty one needs.
fn read_cache(decoder: &Session) -> Result<Vec<CacheSlot>, TranscribeError> {
    let mut slots = Vec::new();
    for input in decoder.inputs() {
        let Some(rest) = input.name().strip_prefix("past_key_values.") else {
            continue;
        };
        let ValueType::Tensor { shape, .. } = input.dtype() else {
            return Err(TranscribeError::Config(format!("{} is not a tensor", input.name())));
        };
        let dims: &[i64] = shape;
        let heads = dims.get(1).and_then(|d| usize::try_from(*d).ok()).unwrap_or(0);
        let head_dim = dims.get(3).and_then(|d| usize::try_from(*d).ok()).unwrap_or(0);
        if heads == 0 || head_dim == 0 {
            return Err(TranscribeError::Config(format!(
                "{} has an unexpected shape {dims:?}",
                input.name()
            )));
        }
        slots.push(CacheSlot {
            input: input.name().to_string(),
            output: format!("present.{rest}"),
            heads,
            head_dim,
        });
    }
    if slots.is_empty() {
        return Err(TranscribeError::Config("the decoder has no cache inputs".into()));
    }
    Ok(slots)
}

/// A cache holding nothing yet: `[1, heads, 0, head_dim]`. Built through an
/// array because `ort` refuses a zero-length dimension from a raw slice.
fn empty_cache(heads: usize, head_dim: usize) -> Result<DynValue, TranscribeError> {
    let empty = ndarray::Array4::<f32>::from_shape_vec((1, heads, 0, head_dim), Vec::new())?;
    Ok(Tensor::from_array(empty)?.into_dyn())
}

/// Highest-scoring token at the last position of `[1, positions, vocabulary]`.
fn argmax_last(shape: &[i64], data: &[f32]) -> Result<u32, TranscribeError> {
    let vocabulary = shape
        .last()
        .and_then(|v| usize::try_from(*v).ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| TranscribeError::Inference(format!("unexpected logits shape {shape:?}")))?;
    let last = data
        .len()
        .checked_sub(vocabulary)
        .and_then(|start| data.get(start..))
        .ok_or_else(|| TranscribeError::Inference("logits shorter than one position".into()))?;
    last.iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .and_then(|(index, _)| u32::try_from(index).ok())
        .ok_or_else(|| TranscribeError::Inference("empty logits".into()))
}

fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_position_decides_the_next_token() {
        // Two positions of a four-word vocabulary; only the second counts.
        let data = [9.0, 0.0, 0.0, 0.0, 0.0, 0.0, 5.0, 1.0];
        assert_eq!(argmax_last(&[1, 2, 4], &data).unwrap(), 2);
    }

    #[test]
    fn logits_shorter_than_a_vocabulary_are_refused() {
        assert!(argmax_last(&[1, 1, 8], &[0.0; 4]).is_err());
        assert!(argmax_last(&[1, 1, 0], &[]).is_err());
    }

    #[test]
    fn a_missing_file_is_reported_as_a_missing_model() {
        let result = CohereModel::load(Path::new("/nonexistent/cohere"));
        assert!(matches!(result, Err(TranscribeError::ModelNotFound(_))));
    }
}
