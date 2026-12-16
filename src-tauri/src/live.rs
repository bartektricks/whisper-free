//! Decoding a recording while the user is still talking (decision 0014).
//!
//! One `live` thread per take. Twice a second it reads the take's 16 kHz audio
//! so far and hands it to the recogniser, which decodes each piece as soon as a
//! pause finishes it (`asr::stream`). By the time the user lets go most of the
//! text already exists, and the pipeline only decodes the last phrase.
//!
//! When the user has asked for it, the thread also shows what is being said in
//! the overlay: the finished pieces, and a rough decode of the unfinished one.
//! The rough text is only ever shown, never pasted.
//!
//! **Advisory**, in the same sense refinement and muting are. Nothing here
//! touches `AppState` or reports an error to the user: any failure ends the
//! thread with no stream, and the pipeline decodes the recording whole after
//! release, which is what it did before this existed.
//!
//! The thread owns its stream outright and hands it back through
//! [`Feeder::finish`]. That ownership is what keeps a thread left over from a
//! cancelled take away from the next one's stream: it never had a way to
//! reach it.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::asr::{Stream, TranscriptionOptions};
use crate::audio::{AudioError, TakeId};
use crate::AppContext;

/// Emitted to the overlay window, and only to it, while previewing.
pub const EVENT_LIVE_TRANSCRIPT: &str = "live_transcript";

/// How often the take's new audio is handed over.
///
/// Only how soon a finished piece starts decoding, not how it is cut: the cut
/// depends on the audio alone (`asr::segment`).
const FEED_INTERVAL: Duration = Duration::from_millis(500);

/// The least time between two rough decodes of the unfinished piece.
const PREVIEW_INTERVAL: Duration = Duration::from_secs(1);

/// The least new audio worth a fresh rough decode: half a second at 16 kHz.
const PREVIEW_GROWTH: usize = 8_000;

/// What the overlay shows while previewing.
///
/// Crosses IPC to the overlay webview and nowhere else: never logged, never
/// written down, gone when the dictation ends.
#[derive(Debug, Clone, Serialize)]
pub struct LiveTranscript {
    /// Text of the finished pieces. It will not change.
    pub settled: String,
    /// A rough decode of the piece still being spoken, shown dimmed.
    pub tentative: String,
}

/// The `live` thread of one take.
///
/// Dropping it is the stop signal: the thread finishes the decode it is in,
/// if any, and exits. That is what `cancel` does, on the hotkey handler's
/// thread, where waiting for a decode is not an option.
pub struct Feeder {
    stop: Sender<()>,
    handle: JoinHandle<Option<Stream>>,
}

impl Feeder {
    /// Stop feeding and wait for the thread, returning its stream.
    ///
    /// Blocks for as long as a decode in flight takes to finish, which is
    /// work the pipeline would otherwise have had to start from scratch. Never
    /// call it from the hotkey handler.
    #[must_use]
    pub fn finish(self) -> Option<Stream> {
        drop(self.stop);
        // A panic in the thread is a stream lost, nothing worse: the
        // recording itself is still whole.
        self.handle.join().ok().flatten()
    }
}

/// Start decoding `take` as it is recorded.
///
/// `None` when the thread cannot be started, which costs only the head start.
#[must_use]
pub fn start(
    app: &AppHandle,
    take: TakeId,
    options: TranscriptionOptions,
    preview: bool,
) -> Option<Feeder> {
    let (stop, stopped) = mpsc::channel();
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("live".into())
        .spawn(move || run(&app, take, &options, preview, &stopped));

    match spawned {
        Ok(handle) => Some(Feeder { stop, handle }),
        Err(e) => {
            tracing::warn!(error = %e, "could not start decoding while recording");
            None
        }
    }
}

/// Whether the feeder has been told to stop. Nothing is ever sent on the
/// channel; the sender going away is the message.
fn is_stopped(stopped: &Receiver<()>) -> bool {
    !matches!(stopped.try_recv(), Err(TryRecvError::Empty))
}

fn run(
    app: &AppHandle,
    take: TakeId,
    options: &TranscriptionOptions,
    preview: bool,
    stopped: &Receiver<()>,
) -> Option<Stream> {
    let ctx = app.try_state::<AppContext>()?;
    let mut stream: Option<Stream> = None;
    let mut previewer = Previewer::default();

    // Each wait ends early, and the loop with it, the moment the feeder is
    // dropped: nothing is ever sent, so anything but a timeout means stop.
    while stopped.recv_timeout(FEED_INTERVAL) == Err(RecvTimeoutError::Timeout) {
        let fed = stream.as_ref().map_or(0, Stream::fed);
        let samples = match ctx.audio.peek(take, fed) {
            Ok(samples) => samples,
            // The take ended: stopped, and the pipeline is about to collect
            // the stream, or cancelled, and nobody will.
            Err(AudioError::NotRecording) => break,
            Err(e) => {
                tracing::warn!(event = "live_decoding_stopped", error = %e);
                return None;
            }
        };

        let shown = {
            let Ok(mut guard) = ctx.recognizer.lock() else {
                return None;
            };
            // Checked again now that the lock is ours. Once the take is being
            // finished, a decode started here would only add to the wait of
            // the thread that is waiting on this one.
            if is_stopped(stopped) {
                break;
            }
            let Some(recognizer) = guard.as_mut() else {
                tracing::info!(event = "live_decoding_stopped", reason = "no_model");
                return None;
            };

            if stream.is_none() {
                match recognizer.start_stream(options) {
                    Ok(started) => stream = Some(started),
                    Err(e) => {
                        tracing::info!(event = "live_decoding_stopped", error = %e);
                        return None;
                    }
                }
            }
            let current = stream.as_mut()?;

            let settled = match recognizer.feed(current, &samples) {
                Ok(settled) => settled,
                Err(e) => {
                    tracing::warn!(event = "live_decoding_stopped", error = %e);
                    return None;
                }
            };

            // A rough decode is only ever looked at, so once the user has let
            // go nobody will see it, and the pipeline would be waiting on it.
            if preview && !is_stopped(stopped) {
                previewer.next(recognizer.as_mut(), current, !settled.is_empty())
            } else {
                None
            }
        };

        // A take cancelled during that decode has no business drawing in the
        // overlay, which may already belong to the next one.
        if is_stopped(stopped) {
            break;
        }
        // Outside the lock: the overlay can wait a moment, the pipeline cannot.
        if let Some(transcript) = shown {
            if let Err(e) = app.emit_to(
                crate::overlay::WINDOW_LABEL,
                EVENT_LIVE_TRANSCRIPT,
                transcript,
            ) {
                tracing::debug!(error = %e, "could not send the live preview");
            }
        }
    }

    stream
}

/// Paces the rough decodes, which are the one part of this that costs extra
/// work: the unfinished piece is decoded again each time it is shown.
#[derive(Default)]
struct Previewer {
    /// When the last rough decode ran, and how much unsettled audio it saw.
    last: Option<(Instant, usize)>,
}

impl Previewer {
    /// What to show after a feed, if anything.
    fn next(
        &mut self,
        recognizer: &mut dyn crate::asr::SpeechRecognizer,
        stream: &Stream,
        settled_now: bool,
    ) -> Option<LiveTranscript> {
        // A piece just finished: show it straight away, as it will stay. Its
        // rough version is gone, and the next piece has barely started.
        if settled_now {
            self.last = None;
            return Some(LiveTranscript {
                settled: stream.settled_text(),
                tentative: String::new(),
            });
        }

        let unsettled = stream.unsettled_samples();
        if !preview_is_due(self.last, unsettled, Instant::now()) {
            return None;
        }
        self.last = Some((Instant::now(), unsettled));

        match recognizer.preview(stream) {
            Ok(tentative) => Some(LiveTranscript {
                settled: stream.settled_text(),
                tentative,
            }),
            Err(e) => {
                // Only the preview is lost; the stream itself is untouched.
                tracing::debug!(error = %e, "rough decode failed");
                None
            }
        }
    }
}

/// Whether the unfinished piece has changed enough, and enough time has gone
/// by, to decode it roughly again.
fn preview_is_due(last: Option<(Instant, usize)>, unsettled: usize, now: Instant) -> bool {
    if unsettled < PREVIEW_GROWTH {
        return false;
    }
    let Some((at, seen)) = last else {
        return true;
    };
    now.saturating_duration_since(at) >= PREVIEW_INTERVAL
        && unsettled.saturating_sub(seen) >= PREVIEW_GROWTH
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_rough_decode_waits_for_half_a_second_of_speech() {
        let now = Instant::now();
        assert!(!preview_is_due(None, PREVIEW_GROWTH - 1, now));
        assert!(preview_is_due(None, PREVIEW_GROWTH, now));
    }

    #[test]
    fn rough_decodes_are_spaced_out_in_time_and_in_audio() {
        // Each one decodes the whole unfinished piece again, so running one on
        // every feed would keep the processor busy for nothing new.
        let then = Instant::now();
        let soon = then + Duration::from_millis(500);
        let later = then + PREVIEW_INTERVAL;
        let seen = Some((then, 20_000));

        assert!(!preview_is_due(seen, 40_000, soon), "too soon");
        assert!(
            !preview_is_due(seen, 20_000 + PREVIEW_GROWTH - 1, later),
            "too little new audio"
        );
        assert!(preview_is_due(seen, 20_000 + PREVIEW_GROWTH, later));
    }

    #[test]
    fn a_stopped_feeder_is_seen_as_stopped() {
        let (stop, stopped) = mpsc::channel::<()>();
        assert!(!is_stopped(&stopped));
        drop(stop);
        assert!(is_stopped(&stopped));
    }
}
