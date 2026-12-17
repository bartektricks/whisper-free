//! Tauri commands — the only way the UI talks to the backend (plan §16).
//!
//! `#[tauri::command]` fixes these signatures: every argument has to be an
//! owned value the macro can deserialise or inject (`State`, `AppHandle`,
//! `String`), so taking them by reference is not an option here.
#![allow(clippy::needless_pass_by_value)]

use tauri::{AppHandle, Manager, State};
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::audio::AudioDevice;
use crate::dictionary::{Dictionary, DictionaryEntry};
use crate::history::{History, HistoryEntry};
use crate::models::download::CancelFlag;
use crate::models::{ModelError, ModelInfo};
use crate::platform::PermissionState;
use crate::settings::Settings;
use crate::state::StateSnapshot;
use crate::update::UpdateStatus;
use crate::{tray, AppContext};

/// Errors crossing into the UI are plain strings written for a person to read
/// (plan §17). Technical detail goes to the log, not to the user.
pub type CommandResult<T> = Result<T, String>;

/// # Errors
///
/// When the state lock is poisoned.
#[tauri::command]
pub fn get_recording_state(ctx: State<'_, AppContext>) -> CommandResult<StateSnapshot> {
    Ok(ctx.state.lock().map_err(lock_err)?.snapshot())
}

/// # Errors
///
/// When the settings lock is poisoned.
#[tauri::command]
pub fn get_settings(ctx: State<'_, AppContext>) -> CommandResult<Settings> {
    Ok(ctx.settings.lock().map_err(lock_err)?.clone())
}

/// Validate, apply, and persist new settings.
///
/// # Errors
///
/// When the shortcut is invalid or already taken, when the login item cannot
/// be changed, or when the settings file cannot be written.
#[tauri::command]
pub fn update_settings(
    app: AppHandle,
    ctx: State<'_, AppContext>,
    settings: Settings,
) -> CommandResult<Settings> {
    // Models disagree about what choosing a language means, and this is the
    // one place `model_id` changes: a user who switches from Parakeet to
    // Canary has asked for detection from a model that cannot detect, and
    // saving that verbatim would leave every dictation failing a capability
    // check. See `models::normalise_language`.
    let mut settings = settings;
    if let Some(descriptor) = crate::models::find(&settings.model_id) {
        let normalised = crate::models::normalise_language(descriptor, settings.language.clone());
        if normalised != settings.language {
            tracing::info!(
                event = "language_selection_normalised",
                model_id = %settings.model_id
            );
            settings.language = normalised;
        }
    }
    let settings = settings;

    // The shortcut has to be claimed from the OS before it is persisted —
    // otherwise a taken shortcut would be saved and silently do nothing.
    let previous_hotkey = ctx.settings.lock().map_err(lock_err)?.hotkey.clone();
    if settings.hotkey != previous_hotkey {
        // Parsing is the validation: it is what rejects a malformed chord,
        // which registering the first step alone would happily accept.
        let chord = crate::hotkey::Chord::parse(&settings.hotkey).map_err(|e| e.user_message())?;

        // Only the first step is claimed here. A chord's second step is
        // registered for the moment the window is open — see `dictation`.
        if let Err(e) = ctx.hotkeys.register(&chord.prefix.accelerator) {
            tracing::warn!(event = "hotkey_registration_failed", error = %e);
            // Put the working shortcut back so the user is not left with none.
            if let Ok(previous) = crate::hotkey::Chord::parse(&previous_hotkey) {
                let _ = ctx.hotkeys.register(&previous.prefix.accelerator);
            }
            return Err(e.user_message());
        }

        // Only now that the OS has accepted it: an earlier swap would leave the
        // chord machinery describing a shortcut that is not registered.
        ctx.chord.lock().map_err(lock_err)?.set(chord);
        tracing::info!(event = "hotkey_registered", accelerator = %settings.hotkey);
    }

    // Same reasoning as the hotkey: only persist what the OS actually accepted.
    let previous_autostart = ctx.settings.lock().map_err(lock_err)?.start_at_login;
    if settings.start_at_login != previous_autostart {
        apply_start_at_login(&app, settings.start_at_login)?;
    }

    let overlay_changed = {
        let current = ctx.settings.lock().map_err(lock_err)?;
        current.show_overlay != settings.show_overlay
            || current.overlay_anchor != settings.overlay_anchor
            || current.live_preview != settings.live_preview
    };

    let model_changed = {
        let current = ctx.settings.lock().map_err(lock_err)?;
        current.model_id != settings.model_id
    };

    let refiner_changed = {
        let current = ctx.settings.lock().map_err(lock_err)?;
        current.refine_enabled != settings.refine_enabled
            || current.refine_model_id != settings.refine_model_id
    };

    let muting_switched_off = {
        let current = ctx.settings.lock().map_err(lock_err)?;
        current.mute_while_recording && !settings.mute_while_recording
    };

    // What has to happen to what is already kept, decided before the new
    // settings are written so the old answer is still readable.
    let history_change = {
        let current = ctx.settings.lock().map_err(lock_err)?;
        HistoryChange {
            switched_off: current.history_enabled && !settings.history_enabled,
            retention_changed: current.history_retention != settings.history_retention,
        }
    };

    let path = crate::settings::settings_path(&ctx.data_dir);
    settings.save(&path).map_err(|e| {
        tracing::error!(error = %e, "could not save settings");
        "Could not save your settings. Check that the app has permission to write to its data folder.".to_string()
    })?;

    {
        let mut guard = ctx.settings.lock().map_err(lock_err)?;
        *guard = settings.clone();
    }

    // Only when it actually changed: re-applying on every save would pop the
    // overlay back up for an unrelated edit made while the app is in `Error`.
    // The settings guard above is out of scope by here, which matters because
    // `overlay::apply` takes that same lock.
    if overlay_changed {
        let snapshot = ctx.state.lock().map_err(lock_err)?.snapshot();
        crate::overlay::apply(&app, ctx.inner(), &snapshot);
    }

    // Nothing else swaps the recogniser, so without this the newly chosen
    // model is only the one the app uses after a restart, and until then every
    // dictation goes to the old one under the new settings. Choosing Canary
    // and pinning a language is the visible case: Parakeet is still loaded, it
    // cannot be pinned, and it says so instead of transcribing.
    if model_changed {
        crate::load_installed_model(&app);
    }

    // Loading is a second or so and unloading frees most of a gigabyte, so
    // both directions happen off the command thread and only on a real change.
    if refiner_changed {
        crate::sync_refiner(&app);
    }

    // Someone who unticks this mid-recording means "now", not "after this
    // one": nothing else publishes a state until the run ends, so without this
    // the machine would stay quiet until then. Switching it *on* mid-recording
    // is deliberately not honoured: the run started under the old answer, and
    // un-muting is the direction that cannot surprise anyone.
    if muting_switched_off {
        ctx.mute.restore();
    }

    apply_history_change(&ctx, &settings, history_change)?;

    tracing::info!(event = "settings_updated");
    let _ = app.emit_to_all("settings_changed", &settings);
    Ok(settings)
}

/// What a settings save has to do to the history that already exists.
#[derive(Clone, Copy)]
struct HistoryChange {
    switched_off: bool,
    retention_changed: bool,
}

/// Make the kept history match the settings just saved (decision 0011).
///
/// Switching the feature off, or moving to a retention that does not persist,
/// takes the file with it. Anything else that shortens the window prunes
/// immediately rather than at the next launch: a user who has just chosen
/// "24 hours" is entitled to see the older entries go now.
fn apply_history_change(
    ctx: &AppContext,
    settings: &Settings,
    change: HistoryChange,
) -> CommandResult<()> {
    let keeps_on_disk = settings.history_enabled && settings.history_retention.persists();

    if !keeps_on_disk {
        History::forget_on_disk(&crate::history::history_path(&ctx.data_dir)).map_err(|e| {
            tracing::error!(error = %e, "could not remove the history file");
            e.user_message()
        })?;
    }

    // Emptying the list as well as the file, so switching the feature off is
    // not merely cosmetic until the next restart.
    if change.switched_off {
        ctx.history.lock().map_err(lock_err)?.clear();
        return Ok(());
    }

    if change.retention_changed {
        let mut history = ctx.history.lock().map_err(lock_err)?;
        let dropped = history.prune(settings.history_retention, crate::history::now());
        if dropped > 0 {
            tracing::info!(event = "history_pruned", dropped);
        }
        let saved = if keeps_on_disk {
            persist_history(ctx, &history)
        } else {
            Ok(())
        };
        drop(history);
        saved?;
    }

    Ok(())
}

/// Release the hotkey while the user records a new one.
///
/// A registered shortcut is claimed system-wide, including from our own
/// windows, so the recorder in Settings would never see the very combination
/// the user is trying to replace — pressing it would start a dictation instead.
/// That was already true of a plain hotkey and is unavoidable for a chord,
/// whose prefix is the thing being re-recorded.
///
/// # Errors
///
/// When the OS refuses to release the shortcut.
#[tauri::command]
pub fn suspend_hotkey(ctx: State<'_, AppContext>) -> CommandResult<()> {
    ctx.hotkeys.unregister_all().map_err(|e| e.user_message())?;
    // Any chord window open against the registration just dropped is now
    // describing shortcuts nobody holds.
    ctx.chord.lock().map_err(lock_err)?.close();
    tracing::debug!(event = "hotkey_suspended");
    Ok(())
}

/// Claim the hotkey again once recording finishes.
///
/// Registers whatever the live hotkey is now — the newly chosen one if it was
/// accepted, the previous one if it was not — so the user is never left with
/// no shortcut at all.
///
/// # Errors
///
/// When the shortcut cannot be registered again.
#[tauri::command]
pub fn resume_hotkey(ctx: State<'_, AppContext>) -> CommandResult<()> {
    let accelerator = ctx
        .chord
        .lock()
        .map_err(lock_err)?
        .chord()
        .prefix
        .accelerator
        .clone();

    ctx.hotkeys.register(&accelerator).map_err(|e| {
        tracing::warn!(event = "hotkey_resume_failed", error = %e);
        e.user_message()
    })?;
    tracing::debug!(event = "hotkey_resumed", accelerator = %accelerator);
    Ok(())
}

/// # Errors
///
/// When the settings window cannot be shown or focused.
#[tauri::command]
pub fn open_settings_window(app: AppHandle) -> CommandResult<()> {
    tray::show_settings_window(&app).map_err(|e| {
        tracing::error!(error = %e, "could not open settings window");
        "Could not open the settings window.".to_string()
    })
}

/// # Errors
///
/// When no microphone is present or the host cannot be queried.
#[tauri::command]
pub fn list_audio_devices(ctx: State<'_, AppContext>) -> CommandResult<Vec<AudioDevice>> {
    ctx.audio.list_devices().map_err(|e| {
        tracing::warn!(error = %e, "could not list microphones");
        e.user_message()
    })
}

/// What a microphone test produced. Levels and durations only — the audio
/// itself is discarded (plan §9, §18).
#[derive(Debug, Clone, serde::Serialize)]
pub struct MicrophoneTest {
    pub duration_ms: u64,
    /// Loudest sample in the take, 0.0–1.0.
    pub peak_level: f32,
    /// False when the take was silent, which usually means permission was
    /// granted in name only or the wrong device is selected.
    pub heard_audio: bool,
}

/// # Errors
///
/// When the settings lock is poisoned, or the microphone cannot be opened.
#[tauri::command]
pub fn start_microphone_test(ctx: State<'_, AppContext>) -> CommandResult<()> {
    let device = ctx.settings.lock().map_err(lock_err)?.input_device.clone();

    // The take id only matters to decoding while recording, which the test
    // never does.
    ctx.audio.start(device).map(drop).map_err(|e| {
        tracing::warn!(error = %e, "microphone test could not start");
        e.user_message()
    })
}

/// # Errors
///
/// When nothing was being recorded, or the take could not be converted.
#[tauri::command]
pub fn stop_microphone_test(ctx: State<'_, AppContext>) -> CommandResult<MicrophoneTest> {
    let buffer = ctx.audio.stop().map_err(|e| {
        tracing::warn!(error = %e, "microphone test could not finish");
        e.user_message()
    })?;

    let peak = buffer.samples.iter().fold(0.0f32, |max, s| max.max(s.abs()));

    // macOS hands back digital silence when microphone access is refused, so a
    // flat take is worth calling out rather than reporting as success.
    let heard_audio = peak > 0.0005;
    let duration_ms = crate::millis(buffer.duration());

    tracing::info!(
        event = "microphone_test_finished",
        duration_ms,
        heard_audio
    );

    Ok(MicrophoneTest {
        duration_ms,
        peak_level: peak,
        heard_audio,
    })
}

/// # Errors
///
/// When the audio thread is no longer running.
#[tauri::command]
pub fn cancel_microphone_test(ctx: State<'_, AppContext>) -> CommandResult<()> {
    ctx.audio.cancel().map_err(|e| e.user_message())
}

/// # Errors
///
/// Never; the signature matches the other commands so the UI can treat them
/// alike.
#[tauri::command]
pub fn get_models(ctx: State<'_, AppContext>) -> CommandResult<Vec<ModelInfo>> {
    Ok(ctx.models.list())
}

/// Start downloading a model. Returns immediately; progress arrives as
/// `model_download_progress` events (plan §16).
///
/// # Errors
///
/// When the model id is unknown, the downloads lock is poisoned, or the worker
/// thread cannot be started. Failures during the download itself arrive as
/// `model_download_failed` events instead.
#[tauri::command]
pub fn download_model(
    app: AppHandle,
    ctx: State<'_, AppContext>,
    model_id: String,
) -> CommandResult<()> {
    let descriptor = crate::models::find(&model_id)
        .ok_or_else(|| ModelError::Unknown(model_id.clone()).user_message())?;

    let cancel = CancelFlag::new();
    {
        let mut downloads = ctx.downloads.lock().map_err(lock_err)?;
        if downloads.contains_key(&model_id) {
            // Already running — a double click should not start a second one.
            return Ok(());
        }
        downloads.insert(model_id.clone(), cancel.clone());
    }

    let store = ctx.models.clone();
    let app_for_thread = app;

    std::thread::Builder::new()
        .name("model-download".into())
        .spawn(move || {
            use tauri::Emitter;

            let result = crate::models::download::install(
                &store,
                descriptor,
                &cancel,
                |progress| {
                    let _ = app_for_thread.emit("model_download_progress", &progress);
                },
            );

            if let Some(ctx) = app_for_thread.try_state::<AppContext>() {
                if let Ok(mut downloads) = ctx.downloads.lock() {
                    downloads.remove(descriptor.id);
                }
            }

            // An update arrives beside the copy in use, and only becomes the
            // model once it is moved into place with that copy unloaded.
            let result = result.and_then(|installed| match installed {
                crate::models::download::Installed::InPlace => Ok(()),
                crate::models::download::Installed::Staged => {
                    crate::finish_model_update(&app_for_thread, descriptor)
                }
            });

            match result {
                Ok(()) => {
                    let _ = app_for_thread.emit("model_download_completed", descriptor.id);
                    // The model is on disk now, so the app can become usable.
                    // Both are cheap no-ops for the kind that did not change.
                    crate::load_installed_model(&app_for_thread);
                    crate::sync_refiner(&app_for_thread);
                }
                Err(e) => {
                    tracing::warn!(event = "model_download_failed", error = %e);
                    let _ = app_for_thread.emit(
                        "model_download_failed",
                        serde_json::json!({
                            "model_id": descriptor.id,
                            "message": e.user_message(),
                        }),
                    );
                }
            }
        })
        .map_err(|e| {
            tracing::error!(error = %e, "could not start the download thread");
            "The download could not be started.".to_string()
        })?;

    Ok(())
}

/// # Errors
///
/// When the downloads lock is poisoned.
#[tauri::command]
pub fn cancel_model_download(ctx: State<'_, AppContext>, model_id: String) -> CommandResult<()> {
    if let Some(flag) = ctx.downloads.lock().map_err(lock_err)?.get(&model_id) {
        flag.cancel();
    }
    Ok(())
}

/// # Errors
///
/// When the recogniser lock is poisoned, or the files cannot be deleted.
#[tauri::command]
pub fn delete_model(
    app: AppHandle,
    ctx: State<'_, AppContext>,
    model_id: String,
) -> CommandResult<()> {
    // Drop the loaded copy first: deleting files out from under a live ONNX
    // session is asking for trouble.
    let was_loaded = {
        let mut guard = ctx.recognizer.lock().map_err(lock_err)?;
        let loaded_this = guard.as_ref().is_some_and(|r| r.model_id() == model_id);
        if loaded_this {
            if let Some(r) = guard.as_mut() {
                r.unload();
            }
            *guard = None;
        }
        loaded_this
    };

    ctx.models
        .remove(&model_id)
        .map_err(|e| e.user_message())?;

    if was_loaded {
        // Dictation is no longer possible until another model is installed.
        crate::set_app_state(&app, crate::state::AppState::Uninitialized);
    }
    Ok(())
}

/// # Errors
///
/// When the dictionary lock is poisoned.
#[tauri::command]
pub fn get_dictionary(ctx: State<'_, AppContext>) -> CommandResult<Vec<DictionaryEntry>> {
    Ok(ctx.dictionary.lock().map_err(lock_err)?.entries.clone())
}

/// # Errors
///
/// When `input` is blank, the lock is poisoned, or the file cannot be saved.
#[tauri::command]
pub fn add_dictionary_entry(
    ctx: State<'_, AppContext>,
    input: String,
    aliases: Vec<String>,
    replacement: String,
) -> CommandResult<Vec<DictionaryEntry>> {
    let mut dictionary = ctx.dictionary.lock().map_err(lock_err)?;
    dictionary
        .add(&input, &aliases, &replacement)
        .map_err(|e| e.user_message())?;
    persist_dictionary(&ctx, &dictionary)?;
    Ok(dictionary.entries.clone())
}

/// # Errors
///
/// When `input` is blank, no entry has that id, the lock is poisoned, or the
/// file cannot be saved.
#[tauri::command]
pub fn update_dictionary_entry(
    ctx: State<'_, AppContext>,
    id: u64,
    input: String,
    aliases: Vec<String>,
    replacement: String,
    enabled: bool,
) -> CommandResult<Vec<DictionaryEntry>> {
    let mut dictionary = ctx.dictionary.lock().map_err(lock_err)?;
    dictionary
        .update(id, &input, &aliases, &replacement, enabled)
        .map_err(|e| e.user_message())?;
    persist_dictionary(&ctx, &dictionary)?;
    Ok(dictionary.entries.clone())
}

/// # Errors
///
/// When no entry has that id, the lock is poisoned, or the file cannot be
/// saved.
#[tauri::command]
pub fn delete_dictionary_entry(
    ctx: State<'_, AppContext>,
    id: u64,
) -> CommandResult<Vec<DictionaryEntry>> {
    let mut dictionary = ctx.dictionary.lock().map_err(lock_err)?;
    dictionary.remove(id).map_err(|e| e.user_message())?;
    persist_dictionary(&ctx, &dictionary)?;
    Ok(dictionary.entries.clone())
}

/// # Errors
///
/// When the dictionary file cannot be written.
fn persist_dictionary(ctx: &AppContext, dictionary: &Dictionary) -> CommandResult<()> {
    let path = crate::dictionary::dictionary_path(&ctx.data_dir);
    dictionary.save(&path).map_err(|e| {
        tracing::error!(error = %e, "could not save the dictionary");
        e.user_message()
    })
}

/// What has been dictated and kept (decision 0011).
///
/// Pruned on the way out as well as at launch, so a window that has been open
/// since yesterday does not go on offering entries that have aged past the
/// retention.
///
/// # Errors
///
/// When a lock is poisoned.
#[tauri::command]
pub fn get_history(ctx: State<'_, AppContext>) -> CommandResult<Vec<HistoryEntry>> {
    let retention = {
        let settings = ctx.settings.lock().map_err(lock_err)?;
        if !settings.history_enabled {
            return Ok(Vec::new());
        }
        settings.history_retention
    };
    let mut history = ctx.history.lock().map_err(lock_err)?;
    if history.prune(retention, crate::history::now()) > 0 && retention.persists() {
        persist_history(&ctx, &history)?;
    }
    Ok(history.entries.clone())
}

/// Put one kept transcription back on the clipboard.
///
/// A command rather than the clipboard plugin's JS half, for the reason the
/// rest of the app is shaped this way: Rust owns the clipboard, and the
/// settings window holds no clipboard capability.
///
/// # Errors
///
/// When no entry has that id, a lock is poisoned, or the clipboard refuses.
#[tauri::command]
pub fn copy_history_entry(ctx: State<'_, AppContext>, app: AppHandle, id: u64) -> CommandResult<()> {
    let history = ctx.history.lock().map_err(lock_err)?;
    let text = history
        .text_of(id)
        .ok_or_else(|| crate::history::HistoryError::NotFound(id).user_message())?
        .to_owned();
    // Dropped before touching the clipboard: the write is someone else's code
    // and has no business running under this lock.
    drop(history);

    app.clipboard().write_text(text).map_err(|e| {
        tracing::warn!(error = %e, "could not copy a history entry");
        "That transcription could not be copied to the clipboard.".to_owned()
    })
}

/// # Errors
///
/// When no entry has that id, a lock is poisoned, or the file cannot be saved.
#[tauri::command]
pub fn delete_history_entry(ctx: State<'_, AppContext>, id: u64) -> CommandResult<Vec<HistoryEntry>> {
    let mut history = ctx.history.lock().map_err(lock_err)?;
    history.remove(id).map_err(|e| e.user_message())?;
    persist_history_if_kept(&ctx, &history)?;
    Ok(history.entries.clone())
}

/// Empty the history, and take the file with it.
///
/// The file is removed rather than rewritten empty: a user who clears their
/// history means the disk, not just the list on screen.
///
/// # Errors
///
/// When a lock is poisoned or the file cannot be removed.
#[tauri::command]
pub fn clear_history(ctx: State<'_, AppContext>) -> CommandResult<Vec<HistoryEntry>> {
    let mut history = ctx.history.lock().map_err(lock_err)?;
    history.clear();
    History::forget_on_disk(&crate::history::history_path(&ctx.data_dir)).map_err(|e| {
        tracing::error!(error = %e, "could not remove the history file");
        e.user_message()
    })?;
    Ok(history.entries.clone())
}

/// Save the history, but only when the current retention keeps it on disk.
fn persist_history_if_kept(ctx: &AppContext, history: &History) -> CommandResult<()> {
    let keeps = {
        let settings = ctx.settings.lock().map_err(lock_err)?;
        settings.history_enabled && settings.history_retention.persists()
    };
    if keeps {
        persist_history(ctx, history)?;
    }
    Ok(())
}

fn persist_history(ctx: &AppContext, history: &History) -> CommandResult<()> {
    let path = crate::history::history_path(&ctx.data_dir);
    history.save(&path).map_err(|e| {
        tracing::error!(error = %e, "could not save the history");
        e.user_message()
    })
}

/// Whether the OS will let us paste into other applications.
///
/// # Errors
///
/// Never; the signature matches the other commands so the UI can treat them
/// alike.
#[tauri::command]
pub fn can_insert_text(ctx: State<'_, AppContext>) -> CommandResult<bool> {
    Ok(ctx.inserter.can_insert())
}

/// Where every permission dictation needs currently stands.
///
/// One command rather than one per permission, because onboarding and the
/// General panel both want the whole picture and poll for it. The user grants
/// these in another application, so there is no event to wait for.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Permissions {
    /// Whether the OS will let us open a microphone.
    pub microphone: PermissionState,
    /// Whether the OS will let us paste into other applications.
    /// [`PermissionState::NotRequired`] where the platform does not ask.
    pub accessibility: PermissionState,
}

/// # Errors
///
/// Never; the signature matches the other commands so the UI can treat them
/// alike.
#[tauri::command]
pub fn get_permissions(ctx: State<'_, AppContext>) -> CommandResult<Permissions> {
    // Accessibility has no "not yet asked": `AXIsProcessTrusted` answers yes or
    // no, and macOS shows its prompt at most once, which is why
    // `request_insert_permission` opens the pane rather than asking again.
    let accessibility = if crate::platform::input_permission_required() {
        if ctx.inserter.can_insert() {
            PermissionState::Granted
        } else {
            PermissionState::Denied
        }
    } else {
        PermissionState::NotRequired
    };

    Ok(Permissions {
        microphone: crate::platform::microphone_permission(),
        accessibility,
    })
}

/// Ask for microphone access: a system prompt where there is one to raise, the
/// settings pane where there is not.
///
/// # Errors
///
/// Never; what happened is read back through [`get_permissions`], which the UI
/// polls, because the answer is given in another application.
#[tauri::command]
pub fn request_microphone_permission() -> CommandResult<()> {
    crate::platform::request_microphone_permission();
    Ok(())
}

/// Open the Accessibility settings pane so the user can grant permission.
///
/// # Errors
///
/// Never; the signature matches the other commands so the UI can treat them
/// alike.
#[tauri::command]
pub fn request_insert_permission(ctx: State<'_, AppContext>) -> CommandResult<()> {
    ctx.inserter.request_permission();
    Ok(())
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    tracing::info!(event = "app_quit_requested");
    app.exit(0);
}

/// How far an update check or download has got, for a panel that has just
/// opened. Progress after that arrives as `update_status_changed` events.
///
/// # Errors
///
/// Never; the signature matches the other commands so the UI can treat them
/// alike.
#[tauri::command]
pub fn get_update_status(ctx: State<'_, AppContext>) -> CommandResult<UpdateStatus> {
    Ok(crate::update::status(&ctx))
}

/// Ask whether a newer version is published. Returns immediately; the answer
/// arrives as an `update_status_changed` event.
///
/// This is the only network call in the app the user has not asked for by
/// name, which is why the automatic caller behind it is opt-in and off by
/// default (decision 0006). Reaching it from here always counts as asking.
///
/// # Errors
///
/// Never: a check that cannot run reports itself through the status, so the
/// button does not need to distinguish "failed to start" from "failed".
#[tauri::command]
pub fn check_for_updates(app: AppHandle) -> CommandResult<()> {
    crate::update::check(&app, crate::update::Trigger::Manual);
    Ok(())
}

/// Download the offered update and put it in place. Returns immediately;
/// progress arrives as `update_status_changed` events.
///
/// # Errors
///
/// Never; refusals — nothing offered, a dictation in progress — come back
/// through the status, beside the button that caused them.
#[tauri::command]
pub fn install_update(app: AppHandle) -> CommandResult<()> {
    crate::update::install(&app);
    Ok(())
}

/// Open the release notes for the offered version in the browser.
///
/// # Errors
///
/// Never; a link that will not open is logged, not reported — the version
/// number is on screen either way.
#[tauri::command]
pub fn open_release_notes(ctx: State<'_, AppContext>) -> CommandResult<()> {
    crate::update::open_release_notes(&ctx);
    Ok(())
}

/// Restart into the version just installed.
///
/// Only reachable on macOS in practice: the Windows installer exits the app
/// itself, so there is no process left to ask.
///
/// # Errors
///
/// Never; the process is replaced before this could return.
#[tauri::command]
pub fn restart_for_update(app: AppHandle) -> CommandResult<()> {
    crate::update::restart(&app);
    Ok(())
}

/// Register or unregister the app as a login item.
///
/// # Errors
///
/// When the OS refuses to add or remove the login item.
fn apply_start_at_login(app: &AppHandle, enabled: bool) -> CommandResult<()> {
    use tauri_plugin_autostart::ManagerExt;

    let manager = app.autolaunch();
    let result = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };

    result.map_err(|e| {
        tracing::warn!(error = %e, enabled, "could not change the login item");
        format!(
            "Starting at login could not be changed. You can add WhisperFree manually in {}.",
            crate::platform::strings::LOGIN_ITEMS_SETTINGS
        )
    })?;

    tracing::info!(event = "start_at_login_changed", enabled);
    Ok(())
}

fn lock_err<T>(_: T) -> String {
    tracing::error!("application state lock was poisoned");
    "The application hit an internal error. Restarting it should clear this.".to_string()
}

/// Small extension so commands can emit without importing `Emitter` everywhere.
trait EmitToAll {
    fn emit_to_all<S: serde::Serialize + Clone>(&self, event: &str, payload: S)
        -> tauri::Result<()>;
}

impl EmitToAll for AppHandle {
    fn emit_to_all<S: serde::Serialize + Clone>(
        &self,
        event: &str,
        payload: S,
    ) -> tauri::Result<()> {
        use tauri::Emitter;
        self.emit(event, payload)
    }
}
