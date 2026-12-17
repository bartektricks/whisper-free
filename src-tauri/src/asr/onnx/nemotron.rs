//! NVIDIA Nemotron 3.5 ASR (decision 0015): a cache-aware streaming
//! `FastConformer` encoder and an RNN-T decoder, prompted with a language.
//!
//! `transcribe-rs` has no engine for it, so the loop lives here. The export
//! takes audio in fixed chunks of 56 feature frames (0.56 s), each preceded
//! by the last 9 frames of the one before, and carries the encoder's
//! attention and convolution state from chunk to chunk in three cache
//! tensors. Each chunk yields 7 encoder frames, and each frame is decoded
//! greedily: the joint network is asked for a token until it answers blank.
//!
//! A piece is decoded as one stream from empty caches, so pieces are
//! independent exactly as they are for every other engine; what streaming
//! buys here is that a piece of any length costs the same per second.

use std::path::Path;

use ort::session::Session;
use ort::value::{DynValue, Tensor, ValueType};
use transcribe_rs::onnx::session::create_session;
use transcribe_rs::{
    ModelCapabilities, SpeechModel, TranscribeError, TranscribeOptions, TranscriptionResult,
};

use super::features::{LogMel, Normalise, MEL_BANDS};

pub const ENCODER: &str = "encoder.onnx";
pub const DECODER: &str = "decoder.onnx";
pub const JOINT: &str = "joint.onnx";
pub const VOCABULARY: &str = "vocab.txt";

/// The app's language codes and the prompt each selects, from NVIDIA's
/// `prompt_dictionary`. Only languages that decoded our clips are here: the
/// model card lists 32 as ready, and this int4 export returned nothing at all
/// for Turkish and Romanian, and mostly the wrong words for eight more.
const PROMPTS: &[(&str, i64)] = &[
    ("cs", 22),
    ("de", 9),
    ("en", 0),
    ("es", 3),
    ("fi", 26),
    ("fr", 8),
    ("hi", 6),
    ("hu", 23),
    ("it", 15),
    ("ja", 10),
    ("ko", 14),
    ("nl", 16),
    ("pl", 17),
    ("pt", 13),
    ("ru", 11),
    ("vi", 33),
    ("zh", 4),
];

/// "Work it out". Never reached through Settings, which only offers a pinned
/// language for this model: detection measured 12% word errors against 7%
/// pinned, and turned the start of Polish into Cyrillic.
const DETECT: i64 = 101;

/// Frames of the previous chunk that precede each one.
const PRE_ENCODE: usize = 9;
/// How many tokens one encoder frame may emit before it is moved past.
const MAX_SYMBOLS_PER_FRAME: usize = 10;

/// Silence either side of every piece. The stream drops the first words of
/// audio that starts at once, the way a recording cut at a pause does, and
/// 1.12 s (two chunks) recovered them on every clip that lost them; 0.56 s,
/// the padding NVIDIA's own pipeline uses, still lost Romanian entirely. The
/// trailing second gives the lookahead something to look ahead into.
const LEADING_SILENCE_MS: u32 = 1_120;
const TRAILING_SILENCE_MS: u32 = 1_000;

pub struct NemotronModel {
    encoder: Session,
    decoder: Session,
    joint: Session,
    vocabulary: Vec<String>,
    blank: usize,
    mel: LogMel,
    /// Feature frames per chunk, read off the graph's fixed input.
    chunk: usize,
    channel_cache: Vec<i64>,
    time_cache: Vec<i64>,
    decoder_state: Vec<i64>,
}

/// What the prediction network has said so far.
struct Prediction {
    output: Vec<f32>,
    hidden: DynValue,
    cell: DynValue,
}

impl NemotronModel {
    /// # Errors
    ///
    /// When a file is missing or the graphs are not the shape this expects.
    pub fn load(dir: &Path) -> Result<Self, TranscribeError> {
        for name in [ENCODER, DECODER, JOINT, VOCABULARY] {
            if !dir.join(name).exists() {
                return Err(TranscribeError::ModelNotFound(dir.join(name)));
            }
        }
        let encoder = create_session(&dir.join(ENCODER))?;
        let decoder = create_session(&dir.join(DECODER))?;
        let joint = create_session(&dir.join(JOINT))?;

        let vocabulary: Vec<String> = std::fs::read_to_string(dir.join(VOCABULARY))?
            .lines()
            .map(str::to_string)
            .collect();
        // The blank is the last entry, as in every NeMo RNN-T vocabulary.
        let blank = vocabulary
            .len()
            .checked_sub(1)
            .filter(|last| vocabulary.get(*last).is_some_and(|t| t == "<blank>"))
            .ok_or_else(|| TranscribeError::Config("the vocabulary does not end in <blank>".into()))?;

        let frames = fixed_dims(&encoder, "audio_signal")?;
        let chunk = frames
            .get(1)
            .and_then(|f| usize::try_from(*f).ok())
            .and_then(|f| f.checked_sub(PRE_ENCODE))
            .filter(|c| *c > 0)
            .ok_or_else(|| TranscribeError::Config(format!("unexpected audio_signal {frames:?}")))?;

        Ok(Self {
            channel_cache: fixed_dims(&encoder, "cache_last_channel")?,
            time_cache: fixed_dims(&encoder, "cache_last_time")?,
            decoder_state: state_dims(&decoder)?,
            encoder,
            decoder,
            joint,
            vocabulary,
            blank,
            mel: LogMel::new(),
            chunk,
        })
    }

    fn predict(&mut self, token: usize, hidden: &DynValue, cell: &DynValue) -> Result<Prediction, TranscribeError> {
        let targets = Tensor::from_array((vec![1_i64, 1], vec![to_i64(token)]))?;
        let mut outputs = self.decoder.run(ort::inputs![
            "targets" => targets,
            "h_in" => hidden,
            "c_in" => cell,
        ])?;
        let output = outputs
            .get("decoder_output")
            .ok_or_else(|| missing("decoder_output"))?
            .try_extract_tensor::<f32>()?
            .1
            .to_vec();
        Ok(Prediction {
            output,
            hidden: outputs.remove("h_out").ok_or_else(|| missing("h_out"))?,
            cell: outputs.remove("c_out").ok_or_else(|| missing("c_out"))?,
        })
    }

    fn first_prediction(&mut self) -> Result<Prediction, TranscribeError> {
        let hidden = zeros(&self.decoder_state)?;
        let cell = zeros(&self.decoder_state)?;
        self.predict(self.blank, &hidden, &cell)
    }

    /// The most likely token for one encoder frame given what has been said.
    fn join(&mut self, frame: &[f32], prediction: &[f32]) -> Result<usize, TranscribeError> {
        let encoder_output = Tensor::from_array((vec![1_i64, 1, to_i64(frame.len())], frame.to_vec()))?;
        // `[1, hidden, 1]` from the decoder is `[1, 1, hidden]` to the joint;
        // with two unit axes the values are in the same order either way.
        let decoder_output =
            Tensor::from_array((vec![1_i64, 1, to_i64(prediction.len())], prediction.to_vec()))?;
        let outputs = self.joint.run(ort::inputs![
            "encoder_output" => encoder_output,
            "decoder_output" => decoder_output,
        ])?;
        let (_, logits) = outputs
            .get("joint_output")
            .ok_or_else(|| missing("joint_output"))?
            .try_extract_tensor::<f32>()?;
        logits
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(index, _)| index)
            .ok_or_else(|| TranscribeError::Inference("empty joint output".into()))
    }

    fn decode(&mut self, samples: &[f32], prompt: i64) -> Result<Vec<usize>, TranscribeError> {
        let (features, frames) = self.mel.compute(samples, Normalise::None);
        let width = self.chunk.saturating_add(PRE_ENCODE);

        let mut channel = zeros(&self.channel_cache)?;
        let mut time = zeros(&self.time_cache)?;
        let mut length: DynValue = Tensor::from_array((vec![1_i64], vec![0_i64]))?.into_dyn();
        let mut prediction = self.first_prediction()?;
        let mut previous = vec![0.0_f32; PRE_ENCODE.saturating_mul(MEL_BANDS)];
        let mut tokens = Vec::new();

        let mut start = 0;
        while start < frames {
            let end = start.saturating_add(self.chunk).min(frames);
            let fresh = features
                .get(start.saturating_mul(MEL_BANDS)..end.saturating_mul(MEL_BANDS))
                .unwrap_or_default();

            let mut window = Vec::with_capacity(width.saturating_mul(MEL_BANDS));
            window.extend_from_slice(&previous);
            window.extend_from_slice(fresh);
            let valid = window.len() / MEL_BANDS;
            window.resize(width.saturating_mul(MEL_BANDS), 0.0);

            let audio = Tensor::from_array((vec![1_i64, to_i64(width), to_i64(MEL_BANDS)], window))?;
            let audio_length = Tensor::from_array((vec![1_i64], vec![to_i64(valid)]))?;
            let language = Tensor::from_array((vec![1_i64], vec![prompt]))?;
            let mut outputs = self.encoder.run(ort::inputs![
                "audio_signal" => audio,
                "length" => audio_length,
                "cache_last_channel" => &channel,
                "cache_last_time" => &time,
                "cache_last_channel_len" => &length,
                "lang_id" => language,
            ])?;

            let encoded = {
                let (shape, data) = outputs
                    .get("outputs")
                    .ok_or_else(|| missing("outputs"))?
                    .try_extract_tensor::<f32>()?;
                let hidden = shape
                    .last()
                    .and_then(|h| usize::try_from(*h).ok())
                    .filter(|h| *h > 0)
                    .ok_or_else(|| TranscribeError::Inference(format!("unexpected encoder output {shape:?}")))?;
                (hidden, data.to_vec())
            };
            let produced = outputs
                .get("encoded_lengths")
                .ok_or_else(|| missing("encoded_lengths"))?
                .try_extract_tensor::<i64>()?
                .1
                .first()
                .and_then(|n| usize::try_from(*n).ok())
                .unwrap_or(0);
            channel = outputs.remove("cache_last_channel_next").ok_or_else(|| missing("cache_last_channel_next"))?;
            time = outputs.remove("cache_last_time_next").ok_or_else(|| missing("cache_last_time_next"))?;
            length = outputs
                .remove("cache_last_channel_len_next")
                .ok_or_else(|| missing("cache_last_channel_len_next"))?;
            drop(outputs);

            let (hidden, data) = encoded;
            for frame in data.chunks_exact(hidden).take(produced) {
                for _ in 0..MAX_SYMBOLS_PER_FRAME {
                    let token = self.join(frame, &prediction.output)?;
                    if token == self.blank {
                        break;
                    }
                    tokens.push(token);
                    prediction = self.predict(token, &prediction.hidden, &prediction.cell)?;
                }
            }

            // The last PRE_ENCODE frames heard, for the next chunk to start with.
            let mut heard = previous;
            heard.extend_from_slice(fresh);
            let keep = PRE_ENCODE.saturating_mul(MEL_BANDS);
            previous = heard.split_off(heard.len().saturating_sub(keep));
            start = end;
        }
        Ok(tokens)
    }

    fn text(&self, tokens: &[usize]) -> String {
        let mut text = String::new();
        for piece in tokens.iter().filter_map(|t| self.vocabulary.get(*t)) {
            // Language tags (`<pl-PL>`), `<unk>` and the like are markers, not words.
            if piece.starts_with('<') && piece.ends_with('>') {
                continue;
            }
            text.push_str(&piece.replace('\u{2581}', " "));
        }
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

impl SpeechModel for NemotronModel {
    fn capabilities(&self) -> ModelCapabilities {
        const CODES: &[&str] = &[
            "cs", "de", "en", "es", "fi", "fr", "hi", "hu", "it", "ja", "ko", "nl", "pl", "pt",
            "ru", "vi", "zh",
        ];
        ModelCapabilities {
            name: "Nemotron 3.5 ASR",
            engine_id: "nemotron_streaming",
            sample_rate: 16_000,
            languages: CODES,
            supports_timestamps: false,
            supports_translation: false,
            supports_streaming: true,
        }
    }

    fn default_leading_silence_ms(&self) -> u32 {
        LEADING_SILENCE_MS
    }

    fn default_trailing_silence_ms(&self) -> u32 {
        TRAILING_SILENCE_MS
    }

    fn transcribe_raw(
        &mut self,
        samples: &[f32],
        options: &TranscribeOptions,
    ) -> Result<TranscriptionResult, TranscribeError> {
        let prompt = prompt_for(options.language.as_deref());
        let tokens = self.decode(samples, prompt)?;
        Ok(TranscriptionResult {
            text: self.text(&tokens),
            segments: None,
        })
    }
}

fn prompt_for(language: Option<&str>) -> i64 {
    language
        .and_then(|code| PROMPTS.iter().find(|(c, _)| *c == code))
        .map_or(DETECT, |(_, prompt)| *prompt)
}

/// An input's dimensions, all of which must be fixed numbers.
fn fixed_dims(session: &Session, name: &str) -> Result<Vec<i64>, TranscribeError> {
    let input = session
        .inputs()
        .iter()
        .find(|i| i.name() == name)
        .ok_or_else(|| TranscribeError::Config(format!("the graph has no {name}")))?;
    let ValueType::Tensor { shape, .. } = input.dtype() else {
        return Err(TranscribeError::Config(format!("{name} is not a tensor")));
    };
    let dims: Vec<i64> = shape.iter().copied().collect();
    if dims.iter().any(|d| *d <= 0) {
        return Err(TranscribeError::Config(format!("{name} has an open shape {dims:?}")));
    }
    Ok(dims)
}

/// `[layers, 1, hidden]` for the LSTM state, whose batch axis is left open.
fn state_dims(decoder: &Session) -> Result<Vec<i64>, TranscribeError> {
    let input = decoder
        .inputs()
        .iter()
        .find(|i| i.name() == "h_in")
        .ok_or_else(|| TranscribeError::Config("the decoder has no h_in".into()))?;
    let ValueType::Tensor { shape, .. } = input.dtype() else {
        return Err(TranscribeError::Config("h_in is not a tensor".into()));
    };
    let dims: &[i64] = shape;
    match dims {
        [layers, _, hidden] if *layers > 0 && *hidden > 0 => Ok(vec![*layers, 1, *hidden]),
        other => Err(TranscribeError::Config(format!("unexpected h_in {other:?}"))),
    }
}

fn zeros(dims: &[i64]) -> Result<DynValue, TranscribeError> {
    let count = dims
        .iter()
        .try_fold(1_usize, |n, d| usize::try_from(*d).ok().and_then(|d| n.checked_mul(d)))
        .ok_or_else(|| TranscribeError::Config(format!("unexpected shape {dims:?}")))?;
    Ok(Tensor::from_array((dims.to_vec(), vec![0.0_f32; count]))?.into_dyn())
}

fn missing(name: &str) -> TranscribeError {
    TranscribeError::Inference(format!("the graph produced no {name}"))
}

fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_language_this_model_was_measured_on_selects_its_prompt() {
        assert_eq!(prompt_for(Some("en")), 0);
        assert_eq!(prompt_for(Some("pl")), 17);
        assert_eq!(prompt_for(Some("zh")), 4);
    }

    #[test]
    fn anything_else_falls_back_to_detection_rather_than_to_english() {
        // Unreachable through Settings, but a prompt for the wrong language
        // is worse than none: Nemotron conditioned on English transliterates.
        assert_eq!(prompt_for(None), DETECT);
        assert_eq!(prompt_for(Some("tr")), DETECT);
    }

    #[test]
    fn the_declared_languages_are_exactly_the_prompted_ones() {
        let declared: Vec<&str> = PROMPTS.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            declared,
            [
                "cs", "de", "en", "es", "fi", "fr", "hi", "hu", "it", "ja", "ko", "nl", "pl",
                "pt", "ru", "vi", "zh"
            ]
        );
    }

    #[test]
    fn a_missing_file_is_reported_as_a_missing_model() {
        let result = NemotronModel::load(Path::new("/nonexistent/nemotron"));
        assert!(matches!(result, Err(TranscribeError::ModelNotFound(_))));
    }
}
