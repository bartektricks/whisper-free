//! WhisperFree — fully local dictation.
//!
//! Architecture (plan §4): the UI is a thin Svelte layer that renders state and
//! sends commands. Rust owns the state machine, audio, the ASR engine, and text
//! insertion. Nothing leaves the machine.

// The no-panic lints exist to keep failures out of the *shipped* app. In a test
// a panic is the reporting mechanism, and indexing or casting a value the test
// just constructed is how the assertion stays readable.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_lossless,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::float_cmp,
    )
)]

pub mod asr;
pub mod audio;
pub mod commands;
pub mod dictation;
pub mod dictionary;
pub mod history;
pub mod hotkey;
pub mod live;
pub mod logging;
pub mod models;
pub mod mute;
pub mod overlay;
pub mod platform;
pub mod refine;
pub mod settings;
pub mod state;
pub mod text_insertion;
pub mod tray;
pub mod update;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tracing_appender::non_blocking::WorkerGuard;

use settings::Settings;
use state::{AppState, StateMachine, StateSnapshot};
use tray::TrayHandles;

/// Everything the backend owns, shared with commands via Tauri managed state.
pub struct AppContext {
    pub state: Mutex<StateMachine>,
    pub settings: Mutex<Settings>,
    /// The app data directory Tauri resolves for this platform, e.g.
    /// `~/Library/Application Support/com.bartek.whisperfree` on macOS and
    /// `%APPDATA%\com.bartek.whisperfree` on Windows.
    pub data_dir: PathBuf,
    pub tray: Mutex<Option<TrayHandles>>,
    /// Owns the microphone on its own thread.
    pub audio: audio::AudioEngine,
    /// Owns the output device on its own thread, so the rest of the machine
    /// can be hushed while that microphone is open.
    ///
    /// A thread rather than a pair of functions because Windows reaches the
    /// endpoint through COM, whose interfaces belong to the apartment that
    /// created them, which is the same reason `cpal::Stream` has one. Every
    /// send is fire and forget, since `publish_state` may be running on the
    /// hotkey handler's thread.
    pub mute: mute::MuteEngine,
    /// The loaded speech model, absent until one is installed and loaded.
    ///
    /// Held for one decode at a time, by the `dictation` thread or by the
    /// `live` thread of the take being recorded, so it can be held for most of
    /// a second. Never wait on it from the hotkey handler.
    pub recognizer: Mutex<Option<Box<dyn asr::SpeechRecognizer>>>,
    /// The thread decoding the current take while it is recorded, if any
    /// (decision 0014). Taken by whatever ends the take.
    pub live: Mutex<Option<live::Feeder>>,
    /// The loaded refinement model. Absent whenever the feature is switched
    /// off, which is the default — it is loaded on demand and dropped again
    /// when the setting is turned off, because it is the second model resident
    /// alongside the speech model's 1.4 GB.
    pub refiner: Mutex<Option<Box<dyn refine::TextRefiner>>>,
    /// When the refinement model was last used, for the idle unload below.
    pub refiner_last_used: Mutex<Option<Instant>>,
    /// System-wide shortcut registration.
    pub hotkeys: Box<dyn hotkey::GlobalHotkeys>,
    /// The hotkey as parsed, plus the state of a chord waiting for its second
    /// step. The string in `settings` stays the source of truth; this is that
    /// string parsed once, so the hot path compares keys rather than text.
    pub chord: Mutex<hotkey::Arming>,
    /// Installed models on disk.
    pub models: models::ModelStore,
    /// Cancel handles for downloads currently in flight, keyed by model id.
    pub downloads: Mutex<HashMap<String, models::download::CancelFlag>>,
    /// User replacements applied after transcription.
    pub dictionary: Mutex<dictionary::Dictionary>,
    /// What was dictated, when the user has asked for it to be kept
    /// (decision 0011). Always in memory; on disk only when
    /// `settings.history_retention` says so.
    pub history: Mutex<history::History>,
    /// Places the final text into the focused application.
    pub inserter: Box<dyn text_insertion::TextInserter>,
    /// Claimed by whichever hotkey event gets to end a recording first.
    ///
    /// Windows repeats `WM_HOTKEY` while a key is held and `global-hotkey`
    /// watches for the release on a thread per repeat, so several `Released`
    /// events can arrive at once from different threads. Without this, two of
    /// them would both see `is_recording()` and both start a pipeline.
    pub finishing: AtomicBool,
    /// Set when Escape abandons the run in progress, so a transcription that is
    /// already under way is thrown away instead of pasted.
    pub cancelled: AtomicBool,
    /// Whether Escape is currently claimed from the OS. Escape belongs to every
    /// other app the rest of the time, so add and remove must never double up.
    pub cancel_key_held: AtomicBool,
    /// How far an update check or download has got. Its own channel, never
    /// `AppState`: updating runs beside the dictation loop and must not be
    /// able to fail one (decision 0006).
    pub update: Mutex<update::UpdateStatus>,
    /// Claimed for the life of a check or a download, so a second click is a
    /// no-op rather than a second request.
    pub update_busy: AtomicBool,
    /// When a check was last *attempted*. In memory only: a launch check per
    /// run is the intent, and persisting it would be one more file to keep
    /// correct for no benefit.
    pub last_update_check: Mutex<Option<Instant>>,
    /// Kept alive for the process lifetime so buffered log lines are flushed.
    _log_guard: Option<WorkerGuard>,
}

/// Emitted to the UI whenever the authoritative state changes.
pub const EVENT_STATE_CHANGED: &str = "state_changed";

/// Emitted when the kept history gains or loses an entry.
///
/// Its own event rather than a poll, so a dictation performed while the window
/// is open shows up in the list without the user going and coming back.
pub const EVENT_HISTORY_CHANGED: &str = "history_changed";

/// Asks the settings window to bring a named section to the front.
///
/// The tray is the only sender: a menu-bar app has to be able to point at the
/// panel it is talking about, and the window may not have existed a moment ago.
pub const EVENT_SHOW_SECTION: &str = "show_section";

/// Milliseconds as a `u64`, for log fields.
///
/// Everything measured here is seconds to minutes long, so the saturation is
/// only there to keep the conversion total rather than to handle a real case.
pub(crate) fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Move the app to `next`, then tell the menu bar and the UI about it.
///
/// Invalid transitions are logged and dropped rather than propagated: a stray
/// event should not take the app down.
pub fn set_app_state(app: &AppHandle, next: AppState) {
    let Some(ctx) = app.try_state::<AppContext>() else {
        return;
    };
    let snapshot = {
        let Ok(mut sm) = ctx.state.lock() else {
            tracing::error!("state lock poisoned");
            return;
        };
        match sm.transition_to(next) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                tracing::warn!(error = %e, "ignored invalid state transition");
                return;
            }
        }
    };
    publish_state(app, &ctx, &snapshot);
}

/// Move the app into `Error` with a message written for the user.
pub fn fail_app_state(app: &AppHandle, message: impl Into<String>) {
    let Some(ctx) = app.try_state::<AppContext>() else {
        return;
    };
    let message = message.into();
    tracing::warn!(event = "app_error", message = %message);
    let snapshot = {
        let Ok(mut sm) = ctx.state.lock() else {
            return;
        };
        sm.fail(message)
    };
    publish_state(app, &ctx, &snapshot);
}

fn publish_state(app: &AppHandle, ctx: &AppContext, snapshot: &StateSnapshot) {
    // First, so the machine goes quiet as the recording begins rather than a
    // beat after the overlay says it has. Every path out of a recording
    // publishes something, which is what makes this the one place the restore
    // cannot be missed.
    mute::apply(ctx, snapshot);

    if let Ok(guard) = ctx.tray.lock() {
        if let Some(handles) = guard.as_ref() {
            let _ = handles.status.set_text(tray::status_text(snapshot));
        }
    }
    if let Err(e) = app.emit(EVENT_STATE_CHANGED, snapshot) {
        tracing::warn!(error = %e, "could not emit state change");
    }
    // After the emit, so the overlay webview has already been handed the new
    // snapshot by the time its window appears.
    overlay::apply(app, ctx, snapshot);
}

/// Build a recogniser for a model descriptor.
///
/// This is the one place that maps an engine to an implementation; a second
/// engine becomes another match arm rather than a change anywhere else.
fn build_recognizer(
    descriptor: &models::ModelDescriptor,
    model_dir: PathBuf,
) -> Option<Box<dyn asr::SpeechRecognizer>> {
    let engine = match descriptor.engine {
        models::EngineKind::Parakeet => asr::onnx::OnnxEngine::Parakeet,
        models::EngineKind::Canary => asr::onnx::OnnxEngine::Canary,
        models::EngineKind::Cohere => asr::onnx::OnnxEngine::Cohere,
        models::EngineKind::Nemotron => asr::onnx::OnnxEngine::Nemotron,
        // A refinement model cannot transcribe. Unreachable through Settings,
        // which only offers `ModelKind::Speech` here, but returning nothing
        // beats a hand-edited settings.json taking the app down.
        models::EngineKind::RefinerOnnx => return None,
    };
    Some(Box::new(asr::onnx::OnnxRecognizer::new(
        descriptor.id,
        engine,
        model_dir,
        descriptor.languages(),
        descriptor.capabilities.to_vec(),
        descriptor.files.iter().map(|f| f.name.to_string()).collect(),
    )))
}

/// Build a refiner for a model descriptor.
///
/// The mirror of [`build_recognizer`], and the one place an engine maps to a
/// refinement implementation.
fn build_refiner(
    descriptor: &models::ModelDescriptor,
    model_dir: PathBuf,
) -> Option<Box<dyn refine::TextRefiner>> {
    match descriptor.engine {
        models::EngineKind::RefinerOnnx => Some(Box::new(refine::onnx::OnnxRefiner::new(
            descriptor.id,
            model_dir,
        ))),
        models::EngineKind::Parakeet
        | models::EngineKind::Canary
        | models::EngineKind::Cohere
        | models::EngineKind::Nemotron => None,
    }
}

/// How long the refinement model may sit unused before it is dropped.
///
/// It is half a gigabyte resident next to the speech model's 1.4 GB, and the
/// cost of being wrong is one extra second on the next dictation — the trait
/// reloads lazily inside `refine`. Ten minutes is long enough to cover a
/// working session of intermittent dictation and short enough that a menu-bar
/// app left open overnight is not holding the memory in the morning.
pub const REFINER_IDLE_TIMEOUT: Duration = Duration::from_mins(10);

/// How often the watchdog wakes to check.
const REFINER_IDLE_POLL: Duration = Duration::from_mins(1);

/// Should a model last used at `last_used` be dropped by now?
///
/// Pure, so the rule is testable without waiting ten minutes — the same split
/// as [`crate::state::is_valid`] and [`crate::hotkey::decide`].
#[must_use]
pub fn should_unload_refiner(
    last_used: Option<Instant>,
    now: Instant,
    timeout: Duration,
) -> bool {
    // Never used since it was loaded is not idle: the user switched the
    // feature on and has not dictated yet, and unloading underneath them would
    // make their first dictation the slow one.
    last_used.is_some_and(|used| now.saturating_duration_since(used) >= timeout)
}

/// One tick of the idle watchdog.
///
/// Split out so the borrow of managed state ends with the call rather than
/// spanning the loop.
fn drop_refiner_if_idle(ctx: &AppContext) {
    let last_used = match ctx.refiner_last_used.lock() {
        Ok(guard) => *guard,
        Err(_) => return,
    };
    if !should_unload_refiner(last_used, Instant::now(), REFINER_IDLE_TIMEOUT) {
        return;
    }

    if let Ok(mut guard) = ctx.refiner.lock() {
        if let Some(refiner) = guard.as_mut() {
            refiner.unload();
            // Loaded lazily again on the next dictation, so the model stays
            // configured — only its memory goes.
            tracing::info!(event = "refiner_idle_unloaded");
        }
    }
    if let Ok(mut guard) = ctx.refiner_last_used.lock() {
        *guard = None;
    }
}

/// Drop the refinement model once it has gone unused for a while.
///
/// Started once, at setup. Cheap: it wakes a minute at a time, takes two locks,
/// and in the overwhelmingly common case finds no model loaded at all.
fn watch_refiner_idle(app: &AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("refiner-idle".into())
        .spawn(move || loop {
            std::thread::sleep(REFINER_IDLE_POLL);

            let Some(ctx) = app.try_state::<AppContext>() else {
                return;
            };
            drop_refiner_if_idle(&ctx);
        });

    if let Err(e) = spawned {
        tracing::error!(error = %e, "could not start the refiner idle thread");
    }
}

/// Load or drop the refinement model to match the current settings.
///
/// Called at startup, after a download completes, and whenever the setting is
/// toggled. Never touches app state: refinement is advisory, so a refiner that
/// will not load is a feature that quietly does nothing, not an error banner
/// over a dictation loop that still works.
pub fn sync_refiner(app: &AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("refiner-load".into())
        .spawn(move || {
            let Some(ctx) = app.try_state::<AppContext>() else {
                return;
            };

            let (enabled, model_id) = match ctx.settings.lock() {
                Ok(s) => (s.refine_enabled, s.refine_model_id.clone()),
                Err(_) => return,
            };

            if !enabled {
                if let Ok(mut guard) = ctx.refiner.lock() {
                    if let Some(refiner) = guard.as_mut() {
                        refiner.unload();
                    }
                    *guard = None;
                }
                return;
            }

            let Some(descriptor) = models::find(&model_id) else {
                tracing::warn!(model_id = %model_id, "configured refiner is not in the registry");
                return;
            };

            if !ctx.models.is_installed(descriptor) {
                tracing::info!(event = "refiner_not_installed", model_id = %model_id);
                return;
            }

            // Already loaded and unchanged: nothing to do.
            if ctx
                .refiner
                .lock()
                .is_ok_and(|g| g.as_ref().is_some_and(|r| r.model_id() == model_id.as_str()))
            {
                return;
            }

            let Some(mut refiner) = build_refiner(descriptor, ctx.models.dir_for(descriptor.id))
            else {
                tracing::warn!(model_id = %model_id, "configured refiner has no implementation");
                return;
            };

            match refiner.load() {
                Ok(()) => {
                    if let Ok(mut guard) = ctx.refiner.lock() {
                        *guard = Some(refiner);
                    }
                }
                Err(e) => {
                    // Logged, not surfaced: dictation still works without it.
                    tracing::warn!(event = "refiner_load_failed", error = %e);
                }
            }
        });

    if let Err(e) = spawned {
        tracing::error!(error = %e, "could not start the refiner loading thread");
    }
}

/// Move a downloaded update into place, with the model it replaces unloaded.
///
/// Called on the download thread once every new file is verified. The swap
/// happens under the lock of whichever slot holds the model: transcription
/// holds the recogniser's for its whole run, so a dictation already going
/// finishes on the old files, and none can start against a directory that is
/// half moved. Unloading first is not only tidiness: Windows will not move a
/// directory holding a file that is open. Whatever was unloaded comes back
/// through [`load_installed_model`] and [`sync_refiner`], which the caller
/// runs next exactly as it does after any download.
///
/// # Errors
///
/// [`models::ModelError::Io`] when the files cannot be moved, in which case
/// the earlier set is still in place and still loads.
pub fn finish_model_update(
    app: &AppHandle,
    descriptor: &models::ModelDescriptor,
) -> Result<(), models::ModelError> {
    fn lock_failed<T>(_: T) -> models::ModelError {
        models::ModelError::Io("a model slot's lock was poisoned".into())
    }
    let ctx = app.state::<AppContext>();

    match descriptor.kind {
        models::ModelKind::Speech => {
            let mut guard = ctx.recognizer.lock().map_err(lock_failed)?;
            let unloaded = if guard.as_ref().is_some_and(|r| r.model_id() == descriptor.id) {
                if let Some(recognizer) = guard.as_mut() {
                    recognizer.unload();
                }
                *guard = None;
                true
            } else {
                false
            };
            let result = ctx.models.promote_staged(descriptor);
            drop(guard);
            if unloaded {
                // Honest about the gap, as a change of model is: dictation
                // waits for the reload `load_installed_model` is about to do.
                set_app_state(app, AppState::Uninitialized);
            }
            result
        }
        models::ModelKind::Refiner => {
            let mut guard = ctx.refiner.lock().map_err(lock_failed)?;
            if guard.as_ref().is_some_and(|r| r.model_id() == descriptor.id) {
                if let Some(refiner) = guard.as_mut() {
                    refiner.unload();
                }
                *guard = None;
            }
            let result = ctx.models.promote_staged(descriptor);
            drop(guard);
            result
        }
    }
}

/// Load the configured speech model in the background, moving the app to
/// `Ready` when it succeeds.
///
/// The mirror of [`sync_refiner`], and called for the same three reasons: at
/// startup, after a download completes, and whenever the setting changes.
/// Changing model is a swap rather than an addition, so whatever is loaded is
/// dropped first. That is not just about the peak, which two ONNX sessions
/// would put close to two gigabytes: a recogniser outlives the setting that
/// chose it, and one left behind answers for a model the user has stopped
/// asking for. Pinning a language for Canary while Parakeet is still the
/// loaded copy is exactly that, and Parakeet refuses to be pinned.
pub fn load_installed_model(app: &AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("model-load".into())
        .spawn(move || {
            let Some(ctx) = app.try_state::<AppContext>() else {
                return;
            };

            let model_id = match ctx.settings.lock() {
                Ok(s) => s.model_id.clone(),
                Err(_) => return,
            };

            // Already the loaded one: reloading would cost a second and free
            // nothing. This is what makes the call after a download a no-op
            // for the model that was not the one downloaded.
            if ctx
                .recognizer
                .lock()
                .is_ok_and(|g| g.as_ref().is_some_and(|r| r.model_id() == model_id.as_str()))
            {
                return;
            }

            // Resolved before anything is dropped, because the answer decides
            // whether there is a model to load at all, not what happens to the
            // one already loaded. That is settled either way.
            let wanted = match models::find(&model_id) {
                Some(descriptor) if ctx.models.is_installed(descriptor) => Some(descriptor),
                Some(_) => {
                    tracing::info!(event = "model_not_installed", model_id = %model_id);
                    None
                }
                None => {
                    tracing::warn!(model_id = %model_id, "configured model is not in the registry");
                    None
                }
            };

            // Transcription holds this lock for its whole run, so a swap
            // requested mid-dictation waits for it rather than pulling the
            // model out from under one.
            let dropped = {
                let Ok(mut guard) = ctx.recognizer.lock() else {
                    return;
                };
                if let Some(recognizer) = guard.as_mut() {
                    recognizer.unload();
                }
                guard.take().is_some()
            };
            if dropped {
                tracing::info!(event = "recognizer_unloaded");
                // Honest about the gap: dictation is not possible again until
                // the load below finishes, or at all if there is nothing to
                // load.
                set_app_state(&app, AppState::Uninitialized);
            }

            let Some(descriptor) = wanted else {
                return;
            };

            let Some(mut recognizer) =
                build_recognizer(descriptor, ctx.models.dir_for(descriptor.id))
            else {
                tracing::warn!(model_id = %model_id, "configured model cannot transcribe");
                return;
            };
            match recognizer.load() {
                Ok(()) => {
                    if let Ok(mut guard) = ctx.recognizer.lock() {
                        *guard = Some(recognizer);
                    }
                    set_app_state(&app, AppState::Ready);
                }
                Err(e) => {
                    let message = dictation::asr_user_message(&e);
                    fail_app_state(&app, message);
                }
            }
        });

    // Failing to spawn a thread means the machine is in real trouble, but the
    // menu bar is still up and Settings still works — so say what happened
    // instead of taking the app down.
    if let Err(e) = spawned {
        tracing::error!(error = %e, "could not start the model loading thread");
    }
}

/// Everything that has to happen once the Tauri app exists: data directories,
/// logging, the tray, managed state, and the global shortcut.
///
/// Split out of [`run`] so the builder chain stays readable.
/// Delete downloads for models the registry no longer offers.
///
/// A model dropped from the registry leaves its files behind with no way to
/// reach them from Settings, so decision 0012 retiring one would have stranded
/// half a gigabyte. Runs on every launch and does nothing when there is nothing
/// to reclaim.
fn reclaim_retired_models(app: &AppHandle) {
    let ctx = app.state::<AppContext>();
    let freed = ctx.models.remove_retired();
    if freed > 0 {
        tracing::info!(event = "retired_models_reclaimed", bytes = freed);
    }
}

fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    let log_dir = app.path().app_log_dir()?;
    let log_guard = logging::init(&log_dir);

    tracing::info!(
        event = "app_started",
        version = env!("CARGO_PKG_VERSION"),
        data_dir = %data_dir.display()
    );

    let settings_file = settings::settings_path(&data_dir);
    let first_run = !settings_file.exists();
    let mut settings = Settings::load(&settings_file);

    // The one place onboarding is ever marked pending (decision 0007). The
    // field defaults to `true` so that a settings file written before
    // onboarding existed does not send an established user through it; no
    // settings file at all is the only evidence of a genuinely fresh install.
    // It is written to disk right away, so quitting halfway through setup
    // resumes it on the next launch rather than skipping it forever.
    if first_run {
        tracing::info!(event = "first_run");
        settings.onboarding_completed = false;
        if let Err(e) = settings.save(&settings_file) {
            tracing::warn!(error = %e, "could not record that onboarding is pending");
        }
    }
    let onboarding_pending = !settings.onboarding_completed;
    let data_dir_for_store = data_dir.clone();
    let dictionary = dictionary::Dictionary::load(&dictionary::dictionary_path(&data_dir));

    // Reads, prunes, and removes the file when the settings say there should
    // not be one. See `history::open`.
    let history = history::open(
        settings.history_enabled,
        settings.history_retention,
        &history::history_path(&data_dir),
    );

    // Menu bar only: no Dock icon, no app menu.
    platform::become_menu_bar_app(app);

    let handles = tray::build(app)?;

    let state = StateMachine::new();
    let initial = state.snapshot();
    let _ = handles.status.set_text(tray::status_text(&initial));

    // Parsed before the context is built, because the chord machinery needs it
    // on every hotkey event and re-parsing a string there would be wasteful.
    // A settings file edited by hand can hold anything, and a hotkey that does
    // not parse must not stop the app from starting. The default is covered by
    // a test, so failing there really is a broken build rather than bad input.
    let startup_chord = match hotkey::Chord::parse(&settings.hotkey) {
        Ok(chord) => chord,
        Err(e) => {
            tracing::warn!(error = %e, "stored hotkey does not parse; falling back to the default");
            hotkey::Chord::parse(settings::DEFAULT_HOTKEY)?
        }
    };

    app.manage(AppContext {
        state: Mutex::new(state),
        settings: Mutex::new(settings),
        data_dir,
        tray: Mutex::new(Some(handles)),
        audio: audio::AudioEngine::spawn(),
        mute: mute::MuteEngine::spawn(),
        recognizer: Mutex::new(None),
        live: Mutex::new(None),
        refiner: Mutex::new(None),
        refiner_last_used: Mutex::new(None),
        hotkeys: Box::new(hotkey::TauriGlobalHotkeys::new(app.handle().clone())),
        // A settings file edited by hand can hold anything, and a hotkey that
        // does not parse must not stop the app from starting.
        chord: Mutex::new(hotkey::Arming::new(startup_chord)),
        models: models::ModelStore::new(&data_dir_for_store),
        downloads: Mutex::new(HashMap::new()),
        dictionary: Mutex::new(dictionary),
        history: Mutex::new(history),
        inserter: platform::text_inserter(app.handle().clone()),
        finishing: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
        cancel_key_held: AtomicBool::new(false),
        update: Mutex::new(update::UpdateStatus::default()),
        update_busy: AtomicBool::new(false),
        last_update_check: Mutex::new(None),
        _log_guard: log_guard,
    });

    // A shortcut another app already owns must not stop startup — the app still
    // runs, and Settings is where the user fixes it.
    let ctx = app.state::<AppContext>();
    let (accelerator, is_chord) = ctx.chord.lock().map_or_else(
        |_| (settings::DEFAULT_HOTKEY.to_string(), false),
        |g| (g.chord().prefix.accelerator.clone(), g.chord().is_chord()),
    );

    // Only the first step is registered. A chord's second step is claimed from
    // the OS for the moment between the prefix firing and the window closing —
    // see `dictation::arm_chord`.
    match ctx.hotkeys.register(&accelerator) {
        Ok(()) => tracing::info!(
            event = "hotkey_registered",
            accelerator = %accelerator,
            chord = is_chord
        ),
        Err(e) => {
            tracing::warn!(event = "hotkey_registration_failed", error = %e);
            let message = e.user_message();
            fail_app_state(app.handle(), message);
        }
    }

    // Clicks must reach whatever is underneath the indicator. There is no
    // config key for this, so it is set once here rather than in
    // `tauri.conf.json` alongside the rest of the overlay's window options.
    if let Some(window) = app.get_webview_window(overlay::WINDOW_LABEL) {
        if let Err(e) = window.set_ignore_cursor_events(true) {
            tracing::error!(error = %e, "overlay will intercept clicks");
        }
        // `alwaysOnTop` only ties with other floating windows on macOS, so
        // another app's picture-in-picture would cover the indicator.
        platform::float_above_other_windows(&window);
    } else {
        tracing::error!("overlay window is missing from the app config");
    }

    reclaim_retired_models(app.handle());

    // Loading takes about a second and ~1.4 GB, so it happens off the startup
    // path. The app stays Uninitialized until it succeeds.
    load_installed_model(app.handle());
    sync_refiner(app.handle());
    watch_refiner_idle(app.handle());
    // Makes no request until the user has switched checking on — see
    // `update::watch`.
    update::watch(app.handle());

    // A menu-bar app that shows nothing at all on first launch reads as a
    // failed install, so introduce ourselves, and keep doing so until setup has
    // actually been finished: a run abandoned halfway leaves the app without a
    // model, without permissions, and with no sign of either.
    if onboarding_pending {
        tracing::info!(event = "onboarding_pending");
        tray::show_settings_window(app.handle())?;
    }

    Ok(())
}

// `tauri::generate_context!` expands to a `process::exit` call on the bundled
// resource-loading failure path. It is generated code, not ours.
#[allow(clippy::exit)]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        // First, and deliberately so: the plugin has to run before anything
        // else can claim a resource. A second instance would otherwise fight
        // over the global shortcut, load its own ~1.4 GB copy of the model, and
        // race the first one for the clipboard.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tracing::info!(event = "second_instance_blocked");
            if let Err(e) = tray::show_settings_window(app) {
                tracing::error!(error = %e, "could not surface the running instance");
            }
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_os::init())
        // Only registered; nothing is checked until the user asks or switches
        // automatic checks on. `update/` is the one module that drives it.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    // Which shortcut fired matters now: a chord registers its
                    // second step alongside the prefix, so two can be live.
                    let edge = match event.state {
                        tauri_plugin_global_shortcut::ShortcutState::Pressed => {
                            hotkey::HotkeyEvent::Pressed
                        }
                        tauri_plugin_global_shortcut::ShortcutState::Released => {
                            hotkey::HotkeyEvent::Released
                        }
                    };
                    dictation::on_hotkey(app, shortcut, edge);
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            commands::get_recording_state,
            commands::get_settings,
            commands::update_settings,
            commands::suspend_hotkey,
            commands::resume_hotkey,
            commands::open_settings_window,
            commands::list_audio_devices,
            commands::start_microphone_test,
            commands::stop_microphone_test,
            commands::cancel_microphone_test,
            commands::get_models,
            commands::download_model,
            commands::cancel_model_download,
            commands::delete_model,
            commands::get_dictionary,
            commands::add_dictionary_entry,
            commands::update_dictionary_entry,
            commands::delete_dictionary_entry,
            commands::get_history,
            commands::copy_history_entry,
            commands::delete_history_entry,
            commands::clear_history,
            commands::can_insert_text,
            commands::request_insert_permission,
            commands::get_permissions,
            commands::request_microphone_permission,
            commands::quit_app,
            commands::get_update_status,
            commands::check_for_updates,
            commands::install_update,
            commands::open_release_notes,
            commands::restart_for_update,
        ])
        .on_window_event(|window, event| {
            // Closing the settings window must not quit a menu-bar app.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(setup)
        .build(tauri::generate_context!());

    // Nothing has been drawn yet at this point, so there is no window to report
    // into — the log is the only place a startup failure can be recorded.
    match app {
        Ok(app) => app.run(|app, event| {
            // The activation the windowing layer asks for during launch is held
            // by macOS until the app first puts something on screen. For a
            // menu-bar app that is the tray menu, which the activation then
            // closes again — so it is settled here, while nothing is open.
            if matches!(event, RunEvent::Ready) {
                platform::settle_launch_activation();
            }

            // Quitting mid-recording must not leave the machine silent, and
            // managed state is not reliably dropped on the way out. Waiting is
            // the point: a fire-and-forget send would race the teardown.
            if matches!(event, RunEvent::Exit) {
                if let Some(ctx) = app.try_state::<AppContext>() {
                    ctx.mute.restore_blocking();
                }
            }
        }),
        Err(e) => tracing::error!(error = %e, "WhisperFree could not start"),
    }
}

#[cfg(test)]
mod refiner_idle_tests {
    use super::{should_unload_refiner, REFINER_IDLE_TIMEOUT};
    use std::time::{Duration, Instant};

    #[test]
    fn a_model_used_recently_is_kept() {
        let now = Instant::now();
        let recent = now.checked_sub(Duration::from_mins(1)).unwrap_or(now);
        assert!(!should_unload_refiner(Some(recent), now, REFINER_IDLE_TIMEOUT));
    }

    #[test]
    fn a_model_left_idle_is_dropped() {
        let now = Instant::now();
        let stale = now
            .checked_sub(REFINER_IDLE_TIMEOUT + Duration::from_secs(1))
            .unwrap_or(now);
        assert!(should_unload_refiner(Some(stale), now, REFINER_IDLE_TIMEOUT));
    }

    #[test]
    fn a_model_that_has_never_been_used_is_kept() {
        // The user has just switched the feature on and not dictated yet.
        // Unloading here would make their first dictation the slow one, which
        // is exactly the wrong impression to give of the feature.
        assert!(!should_unload_refiner(None, Instant::now(), REFINER_IDLE_TIMEOUT));
    }

    #[test]
    fn the_boundary_itself_unloads() {
        let now = Instant::now();
        let exactly = now.checked_sub(REFINER_IDLE_TIMEOUT).unwrap_or(now);
        assert!(should_unload_refiner(Some(exactly), now, REFINER_IDLE_TIMEOUT));
    }
}
