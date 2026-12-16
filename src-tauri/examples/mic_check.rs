//! Developer check for the capture path (plan milestone 2).
//!
//! Lists input devices, records for a few seconds, and reports what arrived.
//! Kept out of the test suite on purpose: it needs a real microphone and a
//! granted permission, neither of which belongs in `cargo test`.
//!
//! Run with: `cargo run --example mic_check [seconds]`
//!
//! It also reads the take twice a second while it records, as the `live`
//! thread does (decision 0014), and checks that what those reads returned is
//! exactly the start of what `stop` hands back. The test corpus for
//! `pipeline_check` is already 16 kHz, so this is the one place the streaming
//! resampler meets a real device rate.

// A diagnostic, not shipped code: it prints numbers about audio, so the casts
// and the arithmetic are the point. The crate itself stays strict.
#![allow(clippy::as_conversions, clippy::cast_precision_loss)]

use std::time::{Duration, Instant};

use whisper_free_lib::audio::{AudioEngine, AudioError};

fn main() {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);

    let engine = AudioEngine::spawn();

    println!("Input devices:");
    match engine.list_devices() {
        Ok(devices) => {
            for d in &devices {
                let marker = if d.is_default { "*" } else { " " };
                println!("  {marker} {}  [{}]", d.name, d.id);
            }
        }
        Err(e) => {
            println!("  could not list devices: {e}");
            return;
        }
    }

    println!("\nRecording for {seconds}s from the default device — say something.");
    let take = match engine.start(None) {
        Ok(take) => take,
        Err(e) => {
            println!("start failed: {e}");
            println!("user-facing message: {}", e.user_message());
            return;
        }
    };

    // Read the take as it grows, the way the `live` thread does.
    let started = Instant::now();
    let mut read: Vec<f32> = Vec::new();
    let mut slowest = Duration::ZERO;
    let mut reads: u32 = 0;
    while started.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(500));
        let asked = Instant::now();
        match engine.peek(take, read.len()) {
            Ok(more) => read.extend(more),
            Err(e) => {
                println!("peek failed: {e}");
                return;
            }
        }
        slowest = slowest.max(asked.elapsed());
        reads = reads.saturating_add(1);
    }

    match engine.stop() {
        Ok(buffer) => {
            let matches = buffer.samples.get(..read.len()) == Some(read.as_slice());
            println!("\nRead while recording:");
            println!("  reads       : {reads}, slowest {} us", slowest.as_micros());
            println!("  samples     : {} of {}", read.len(), buffer.samples.len());
            println!(
                "  prefix      : {}",
                if matches { "OK, identical to the start of the take" } else { "DIFFERS" }
            );
            let stale = matches!(engine.peek(take, 0), Err(AudioError::NotRecording));
            println!(
                "  after stop  : {}",
                if stale { "OK, the take is refused" } else { "NOT REFUSED" }
            );

            let peak = buffer.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            let rms = (buffer.samples.iter().map(|s| s * s).sum::<f32>()
                / buffer.samples.len().max(1) as f32)
                .sqrt();

            println!("\nCaptured:");
            println!("  duration    : {:.2}s", buffer.duration().as_secs_f64());
            println!("  sample rate : {} Hz", buffer.sample_rate);
            println!("  samples     : {}", buffer.samples.len());
            println!("  peak        : {peak:.4}");
            println!("  rms         : {rms:.4}");

            let expected = seconds as f64 * f64::from(buffer.sample_rate);
            let drift = (buffer.samples.len() as f64 - expected).abs() / expected;
            println!(
                "  length      : {} (within {:.1}% of {seconds}s)",
                if drift < 0.05 { "OK" } else { "OFF" },
                drift * 100.0
            );

            if peak < 0.0005 {
                println!(
                    "\n  SILENT — microphone permission is likely denied, or the wrong \
                     device is selected."
                );
            } else {
                println!("\n  Audio is valid.");
            }
        }
        Err(e) => println!("stop failed: {e}"),
    }
}
