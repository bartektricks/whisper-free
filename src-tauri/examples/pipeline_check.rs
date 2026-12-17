//! Developer check for the transcription pipeline (plan milestones 5, 7, 8).
//!
//! Installs the model if needed (downloading only what is missing), loads it
//! through the `SpeechRecognizer` boundary, transcribes a WAV file, and runs
//! the result through a dictionary.
//!
//! Kept out of `cargo test` because it needs ~671 MB on disk and a network
//! connection the first time.
//!
//! Run with: `cargo run --release --example pipeline_check <file.wav>...`
//!
//! Defaults to Parakeet with automatic language detection. To drive another
//! model, or a model that has to be told what it is listening to:
//!
//! ```sh
//! cargo run --release --example pipeline_check -- \
//!     --model canary-180m-flash --language en clip.wav
//! ```
//!
//! `--live` feeds each file half a second at a time, the way the app decodes
//! a recording while it is being made (decision 0014), and reports where it
//! was cut and how long the decode left after "release" took. The policy
//! flags override the engine's split policy for tuning, without a rebuild:
//!
//! ```sh
//! cargo run --release --example pipeline_check -- --live \
//!     --min-piece 4 --pause 0.35 --resume 0.15 --quiet-db -40 --below-speech-db 20 \
//!     clip.wav
//! ```

// A developer diagnostic, not shipped code. Parsing a WAV header is byte
// indexing and integer arithmetic by nature, and a command-line tool reports a
// bad file by exiting non-zero. The crate itself stays strict.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::exit,
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used
)]

use std::path::PathBuf;

use whisper_free_lib::asr::onnx::{OnnxEngine, OnnxRecognizer};
use whisper_free_lib::asr::{
    AsrError, AudioBuffer, Capability, Language, LanguageSelection, SpeechRecognizer,
    SplitPolicy, TranscriptionOptions,
};
use whisper_free_lib::dictionary::Dictionary;
use whisper_free_lib::models::{download, ModelStore};

/// The same directory the app uses, without a Tauri app to ask.
///
/// This deliberately duplicates Tauri's resolution rather than starting an app
/// just to read a path — but it has to stay in step with it, so a model
/// installed here is the one the app finds.
fn data_dir() -> PathBuf {
    const BUNDLE_ID: &str = "com.bartek.whisperfree";

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").expect("HOME is not set");
        PathBuf::from(home)
            .join("Library/Application Support")
            .join(BUNDLE_ID)
    }

    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var("APPDATA").expect("APPDATA is not set");
        PathBuf::from(appdata).join(BUNDLE_ID)
    }
}

/// Minimal 16-bit mono WAV reader — enough for the sample files.
fn read_wav(path: &PathBuf) -> Result<AudioBuffer, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }

    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);

    let mut pos = 12;
    let (mut rate, mut channels, mut bits) = (0u32, 0u16, 0u16);
    let mut samples = Vec::new();

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32_at(pos + 4) as usize;
        let body = pos + 8;

        if id == b"fmt " {
            channels = u16_at(body + 2);
            rate = u32_at(body + 4);
            bits = u16_at(body + 14);
        } else if id == b"data" {
            if bits != 16 {
                return Err(format!("expected 16-bit samples, found {bits}"));
            }
            let end = (body + size).min(bytes.len());
            // `as_chunks` rather than `chunks_exact(2)`: the const-generic
            // form hands back `&[u8; 2]`, which `from_le_bytes` takes whole.
            // Both drop a trailing odd byte, so a truncated `data` chunk is
            // handled the same way.
            samples = bytes[body..end]
                .as_chunks::<2>()
                .0
                .iter()
                // i16::MAX, matching how transcribe-rs scales WAV input.
                .map(|c| f32::from(i16::from_le_bytes(*c)) / f32::from(i16::MAX))
                .collect();
        }
        pos = body + size + (size & 1);
    }

    if channels != 1 {
        return Err(format!("expected mono audio, found {channels} channels"));
    }
    Ok(AudioBuffer::new(samples, rate))
}

struct Args {
    files: Vec<PathBuf>,
    /// Load the model from here instead of installing it, so an export can
    /// be measured before its digests are pinned.
    dir: Option<PathBuf>,
    model_id: String,
    language: Option<String>,
    live: bool,
    policy: PolicyOverrides,
}

/// Split-policy values to try in place of the engine's own.
#[derive(Default)]
struct PolicyOverrides {
    min_piece: Option<f32>,
    pause: Option<f32>,
    resume: Option<f32>,
    quiet_db: Option<f32>,
    below_speech_db: Option<f32>,
}

impl PolicyOverrides {
    fn apply(&self, mut policy: SplitPolicy) -> SplitPolicy {
        policy.min_piece_secs = self.min_piece.unwrap_or(policy.min_piece_secs);
        policy.pause_secs = self.pause.unwrap_or(policy.pause_secs);
        policy.resume_secs = self.resume.unwrap_or(policy.resume_secs);
        policy.quiet_dbfs = self.quiet_db.unwrap_or(policy.quiet_dbfs);
        policy.below_speech_db = self.below_speech_db.unwrap_or(policy.below_speech_db);
        policy
    }
}

/// The real recogniser with a split policy swapped in, so a policy can be
/// measured before it is written into `asr/onnx.rs`.
struct Tuned {
    inner: OnnxRecognizer,
    policy: SplitPolicy,
}

impl SpeechRecognizer for Tuned {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn supported_languages(&self) -> &[Language] {
        self.inner.supported_languages()
    }
    fn capabilities(&self) -> &[Capability] {
        self.inner.capabilities()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn load(&mut self) -> Result<(), AsrError> {
        self.inner.load()
    }
    fn unload(&mut self) {
        self.inner.unload();
    }
    fn is_loaded(&self) -> bool {
        self.inner.is_loaded()
    }
    fn split_policy(&self) -> SplitPolicy {
        self.policy
    }
    fn decode(&mut self, samples: &[f32], language: &LanguageSelection) -> Result<String, AsrError> {
        self.inner.decode(samples, language)
    }
}

fn parse_args() -> Args {
    let mut args = Args {
        files: Vec::new(),
        dir: None,
        model_id: "parakeet-tdt-0.6b-v3".to_string(),
        language: None,
        live: false,
        policy: PolicyOverrides::default(),
    };

    let mut raw = std::env::args().skip(1);
    let number = |raw: &mut std::iter::Skip<std::env::Args>, flag: &str| -> Option<f32> {
        let value = raw.next().and_then(|v| v.parse().ok());
        if value.is_none() {
            eprintln!("{flag} needs a number");
            std::process::exit(2);
        }
        value
    };
    while let Some(arg) = raw.next() {
        match arg.as_str() {
            "--model" => args.model_id = raw.next().unwrap_or_default(),
            "--language" => args.language = raw.next(),
            "--dir" => args.dir = raw.next().map(PathBuf::from),
            "--live" => args.live = true,
            "--min-piece" => args.policy.min_piece = number(&mut raw, &arg),
            "--pause" => args.policy.pause = number(&mut raw, &arg),
            "--resume" => args.policy.resume = number(&mut raw, &arg),
            "--quiet-db" => args.policy.quiet_db = number(&mut raw, &arg),
            "--below-speech-db" => args.policy.below_speech_db = number(&mut raw, &arg),
            _ => args.files.push(PathBuf::from(arg)),
        }
    }

    if args.files.is_empty() {
        eprintln!(
            "usage: pipeline_check [--model <id>] [--language <code>] [--live] [--dir <path>]\n       \
             [--min-piece <s>] [--pause <s>] [--resume <s>] [--quiet-db <dB>]\n       \
             [--below-speech-db <dB>] <file.wav>..."
        );
        eprintln!("\nmodels:");
        for m in whisper_free_lib::models::of_kind(whisper_free_lib::models::ModelKind::Speech) {
            eprintln!("  {:<20} {}", m.id, m.name);
        }
        std::process::exit(2);
    }
    args
}

fn install_if_missing(store: &ModelStore, descriptor: &whisper_free_lib::models::ModelDescriptor) {
    // An earlier set is updated here rather than measured: an example run is
    // for the files the app would download today.
    if store.installed_revision(descriptor) == Some(whisper_free_lib::models::Revision::Current) {
        println!("Model already installed.\n");
        return;
    }

    let missing = if store.is_installed(descriptor) {
        store.update_bytes(descriptor)
    } else {
        descriptor
            .total_bytes()
            .saturating_sub(store.bytes_on_disk(descriptor))
    };
    println!(
        "Installing {} ({:.0} MB to download)...",
        descriptor.name,
        missing as f64 / 1e6
    );
    let cancel = download::CancelFlag::new();
    let mut last_pct = -1i64;
    let result = download::install(store, descriptor, &cancel, |p| {
        let pct = (p.fraction() * 100.0) as i64;
        if pct != last_pct {
            last_pct = pct;
            println!("  {pct:3}%  {}", p.file);
        }
    });
    let result = result.and_then(|installed| match installed {
        download::Installed::InPlace => Ok(()),
        download::Installed::Staged => store.promote_staged(descriptor),
    });
    match result {
        Ok(()) => println!("Installed and every file verified against its SHA-256.\n"),
        Err(e) => {
            eprintln!("install failed: {e}");
            std::process::exit(1);
        }
    }
}

/// `--dir` measures a set of files as they are, which is how two exports
/// of one model are compared; otherwise the store's copy, installed first.
fn resolve_model_dir(
    store: &ModelStore,
    descriptor: &whisper_free_lib::models::ModelDescriptor,
    dir: Option<PathBuf>,
) -> PathBuf {
    if let Some(dir) = dir {
        println!("Model directory: {} (not installed or verified)\n", dir.display());
        return dir;
    }
    println!("Model store: {}", store.root().display());
    install_if_missing(store, descriptor);
    store.dir_for(descriptor.id)
}

fn main() {
    let Args {
        files,
        dir,
        model_id,
        language,
        live,
        policy,
    } = parse_args();

    let store = ModelStore::new(&data_dir());
    let Some(descriptor) = whisper_free_lib::models::find(&model_id) else {
        eprintln!("unknown model \"{model_id}\"");
        std::process::exit(2);
    };

    // The same rule Settings applies, so the example cannot ask a model for
    // something the app would never ask it for.
    let selection = whisper_free_lib::models::normalise_language(
        descriptor,
        language.map_or(LanguageSelection::Auto, LanguageSelection::Fixed),
    );
    println!("Language: {selection:?}");

    let model_dir = resolve_model_dir(&store, descriptor, dir);

    let engine = match descriptor.engine {
        whisper_free_lib::models::EngineKind::Parakeet => OnnxEngine::Parakeet,
        whisper_free_lib::models::EngineKind::Canary => OnnxEngine::Canary,
        whisper_free_lib::models::EngineKind::Cohere => OnnxEngine::Cohere,
        whisper_free_lib::models::EngineKind::Nemotron => OnnxEngine::Nemotron,
        whisper_free_lib::models::EngineKind::RefinerOnnx => {
            eprintln!("{} is a cleanup model and cannot transcribe", descriptor.id);
            std::process::exit(2);
        }
    };
    let inner = OnnxRecognizer::new(
        descriptor.id,
        engine,
        model_dir,
        descriptor.languages(),
        descriptor.capabilities.to_vec(),
        descriptor.files.iter().map(|f| f.name.to_string()).collect(),
    );
    let tuned = policy.apply(inner.split_policy());
    println!("Split policy: {tuned:?}");
    let mut recognizer = Tuned {
        inner,
        policy: tuned,
    };

    let started = std::time::Instant::now();
    if let Err(e) = recognizer.load() {
        eprintln!("load failed: {e}");
        std::process::exit(1);
    }
    println!("Model loaded in {} ms\n", started.elapsed().as_millis());

    // The plan's own dictionary example, plus a Polish one.
    let mut dictionary = Dictionary::default();
    dictionary.add("cotlin", &[], "Kotlin").unwrap();
    dictionary.add("type script", &[], "TypeScript").unwrap();
    dictionary.add("americans", &[], "Americans").unwrap();

    for path in &files {
        let audio = match read_wav(path) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                continue;
            }
        };

        let options = TranscriptionOptions {
            language: selection.clone(),
        };
        let result = if live {
            transcribe_live(&mut recognizer, &audio, &options)
        } else {
            recognizer.transcribe(&audio, &options)
        };
        match result {
            Ok(t) => {
                println!("{}", path.display());
                println!(
                    "  {:.2}s audio -> {} ms  (RTF {:.3}), {} piece(s), {} ms after release",
                    t.audio_duration.as_secs_f64(),
                    t.duration.as_millis(),
                    t.real_time_factor(),
                    t.pieces,
                    t.finish_duration.as_millis()
                );
                if t.is_empty() {
                    println!("  EMPTY RESULT (surfaced to the user, not swallowed)");
                } else {
                    println!("  asr        : {}", t.text);
                    let corrected = dictionary.apply(&t.text);
                    if corrected != t.text {
                        println!("  dictionary : {corrected}");
                    }
                }
                println!();
            }
            Err(e) => println!("{}: transcription failed: {e}\n", path.display()),
        }
    }
}

/// Feed `audio` half a second at a time, as the app's `live` thread does, then
/// finish it as the pipeline does on release.
///
/// Feeding here is as fast as the decodes allow rather than paced in real
/// time. The app's `live` thread keeps up comfortably (a piece decodes in a
/// fraction of its own length), so the time spent in `finish_stream` is the
/// wait after release either way.
fn transcribe_live(
    recognizer: &mut Tuned,
    audio: &AudioBuffer,
    options: &TranscriptionOptions,
) -> Result<whisper_free_lib::asr::Transcription, AsrError> {
    let mut stream = recognizer.start_stream(options)?;
    for step in audio.samples.chunks(8_000) {
        recognizer.feed(&mut stream, step)?;
    }
    let cuts: Vec<String> = stream
        .cuts()
        .iter()
        .map(|c| format!("{:.2}", *c as f64 / f64::from(audio.sample_rate)))
        .collect();
    println!("  cuts at [{}] s", cuts.join(", "));
    recognizer.finish_stream(stream, audio)
}
