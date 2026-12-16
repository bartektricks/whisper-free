# 0014: Decoding while the user is still talking

**Status:** accepted
**Date:** 2026-12-16
**Applies to:** the pipeline, `asr/`, `audio/` and the overlay; replaces the chunking of
decision 0001 with a split rule that keeps its 18 s ceiling, and adds a preview to
decision 0004's overlay

Dictation felt slow, and the logs said why: nothing was decoded until the hotkey was
released, so the wait after release grew with everything said before it.

| audio | wait after release |
|---|---|
| 4.8 s | 0.38 s |
| 11.7 s | 1.19 s |
| 16.3 s | 2.79 s |
| 37.2 s | 6.11 s |
| 56.7 s | 8.77 s |

Those are from the app's own `transcription_completed` lines, on Canary 1B v2 pinned to
English, at about a tenth of real time. The paste adds roughly 0.2 s on top. The model is
not the problem: the order of work is. By the time someone lets go of a minute-long
dictation, the first fifty seconds of it have been sitting in memory, finished, for up to
fifty seconds.

## What others do

- **Wispr Flow** budgets 700 ms from the end of speech to text, of which under 200 ms is
  recognition. It gets there with server GPUs, which is not an option here.
- **Handy** decodes after release, as this app did, and uses VAD to drop silence first.
- **Modal's Parakeet example** cuts the audio at pauses of a second or more and decodes
  each piece once, as it is finished. It notes that Parakeet invents "Yeah" when handed
  silence on its own.
- **whisper_streaming and progressive Parakeet** decode a sliding window of up to 15 s
  every half second. whisper_streaming commits what two consecutive decodes agree on
  (LocalAgreement-2); progressive Parakeet commits sentences that end more than 2 s
  before the window does. The text appears as the words are spoken, at about thirty
  times the work.
- **Apple's SpeechAnalyzer** shows volatile results dimmed and replaces them with final
  ones as they settle.
- **FluidAudio** uses models built for streaming, with chunks of 160 ms to 1.6 s. A
  different model, and out of scope here.

## Decision

**Cut the recording at pauses as it grows, and decode each finished piece once, in the
background.** Every sample is still decoded exactly once, so this costs no extra work; it
only moves the work to while the user is talking, where it was free. Release then has
only the last phrase left to decode.

The sliding-window approach was rejected because it buys a live display, which is not
what was slow, at the price of keeping the processor busy for the whole recording.
Silence gating was rejected because cutting is safe and gating is not: a misjudged cut
can at worst split a word between two pieces, while a misjudged gate drops it.

### The split rule (`asr/segment.rs`)

Pure, causal and deterministic, so it gives the same cuts whether the audio arrives in
half-second steps or all at once, and so a recording decoded live reads exactly as the
same recording decoded after release would. Both properties are tests.

- A **pause** is a run of 30 ms frames quieter than both a ceiling (`quiet_dbfs`) and a
  margin below the speaker's own level (`below_speech_db` under the 90th percentile of
  the piece so far). The second clause is what lets a soft speaker be cut at all, and what
  keeps a breath from counting as a pause for a loud one.
- A pause is cut only once **speech has resumed** after it (`resume_secs`), because until
  then nobody knows whether it is a pause or the end, and the end is decoded at release
  regardless. The cut goes in the middle of the pause, so both pieces keep a little
  silence around their edges.
- Nothing is cut before a piece has `min_piece_secs` of audio. Leading silence is never
  a cut point.
- With no pause, the piece is **forced** at its quietest frame within 15 ± 3 s, the same
  rule the old `EnergyAdaptiveChunked` applied, so no piece is ever longer than 18 s and
  decision 0001's failure mode on long buffers stays out of reach.
- Cuts partition the audio. Nothing is ever dropped.

The numbers are the engine's (`asr/onnx.rs`), per the boundary rule: a pause of 0.2 s,
cut no sooner than 8 s into a piece, once 0.15 s of speech has followed it, below
−40 dBFS and 20 dB under the speaker. They were measured on Canary 1B v2, the model in
daily use (below); Parakeet inherits them, as Canary inherited Parakeet's chunk sizes
under decision 0008.

### The stream (`asr/stream.rs`)

`SpeechRecognizer` gained `start_stream`, `feed`, `preview` and `finish_stream`, all
provided in terms of two required methods, `split_policy` and `decode`. **`transcribe` is
now `start_stream`, one `feed` of everything, and `finish_stream`.** There is one code
path, so the live run, the fallback and `pipeline_check` all decode the same way, and what
was measured is what ships.

A stream remembers the model and the language it was started under. A model swapped
mid-take is refused by the stream, and a language changed mid-take is dropped by the
pipeline. Either way the recording is decoded whole, under the current settings.

### The `live` thread (`live.rs`)

Twice a second, it reads the take's new 16 kHz audio and feeds it to the stream under the
recogniser lock. **It owns the stream outright** and hands it back when it is joined,
which is what keeps a thread left over from a cancelled take away from the next one's
stream: it never had a way to reach it.

It is **advisory**, as refinement and muting are: no `AppState`, no error enum. Anything
that goes wrong ends the thread with no stream, and the pipeline decodes the recording
from the start, exactly as it did before this decision. The stream never holds the only
copy of anything.

### The order in `finish`, which is load-bearing

1. `audio.stop()` first, so the microphone closes, and the rest of the machine's sound
   comes back, at the moment of release rather than after a piece finishes decoding.
2. `Transcribing`.
3. Join the `live` thread. It may be mid-decode; that is work the pipeline would otherwise
   be starting from scratch now.
4. `finish_stream`, falling back to `transcribe` on any error or with no stream.

`cancel`, on the hotkey handler's thread, drops the thread instead of joining it. The
thread finishes the piece it is in, if any, and exits. For the same reason `begin`'s check
for a loaded model is a `try_lock`: a decode left over from a cancelled take can hold the
recogniser for most of a second, and on macOS `begin` runs on the main thread.

### Audio during recording (`audio/`)

The audio thread now converts to 16 kHz as the recording grows rather than all at once on
stop, through a streaming version of the same FFT resampler. Each read copies only the
whole frames that have arrived while it holds the lock, and converts them after letting
go, so the real-time callback is never held up by more than a copy. `start` returns a
`TakeId`, and a read naming an old take is refused, so a thread left over from one
recording can never read the next.

Writing the streaming version turned up a bug in the old one: the FFT resampler delays its
output by 43 samples at 48 kHz, and the old code trimmed that delay off the front without
ever flushing it out of the back, so the last 2.7 ms of every recording came back as
zeros. `finish` now flushes it, and a test checks the end of a recording survives.

### The preview (`settings.live_preview`)

Optional, **off by default**, and only offered while the overlay is on. It puts the user's
words on screen as they speak: finished pieces in full, and the piece still being spoken
re-decoded about once a second and shown dimmed, as Apple does. The dimmed text is never
pasted. It is off by default because anyone who can see the screen can read it, and
because the rough decodes are the one part of this decision that costs extra work.

The overlay grows to a taller box once, when the recording starts, rather than with each
update, so it does not jump about. The webview tells the preview box from the error box by
its height alone, so it needs no signal of its own to switch layout.

## Measurement

Twelve clips of read English, 4.5 s to 59 s, written as dictation (an email, review
comments, a to-do list, a bug report, a run-on with no pauses), spoken by four of macOS's
voices and decoded by Canary 1B v2 pinned to English. Each clip was also decoded with
−50 dBFS noise added, and each version shifted by 0, 7 and 19 ms of near-silence, for six
draws per clip. The original binary was kept and run over the same draws.

The shifts are there because **this model is sensitive enough that one sample changes a
word**. A piece of 146,400 samples decoded as "I bought that timeout"; the same piece one
sample shorter decoded as "I bumped the time out". Decoding is deterministic, so this is
not noise between runs, but it is noise between policies: a single draw per clip cannot
tell a policy's effect from where the cuts happened to land on the frame grid.

| | WER, mean of 6 draws | wait after release, median / p90 / max |
|---|---|---|
| decoded after release (before) | 5.9% (sd 1.0) | 2.20 s / 3.83 s / 8.76 s |
| pause 0.25 s, pieces of 6 s or more | 5.7% (sd 0.8) | 0.37 s / 0.83 s / 1.73 s |
| **pause 0.2 s, pieces of 8 s or more** | **4.9%** (sd 0.9) | **0.54 s / 0.96 s / 1.51 s** |
| pause 0.25 s, pieces of 10 s or more | 4.9% (sd 0.7, 4 draws) | 1.02 s / 1.84 s / 2.30 s |

Waits are counted only from runs where the machine was otherwise idle; a run that
overlapped a compile decoded at ten times its usual cost and was left out.

**Cutting at pauses costs no accuracy.** Every policy is within a standard deviation of
decoding the whole recording. The chosen one scores lower, but read that as "no worse"
rather than as a gain: most of the difference is one hard clip (a fast British voice,
20 to 25% either way) on which every arm, the original included, drops or garbles whole
phrases. **Short pieces do cost context.** With 6 s pieces two clips got consistently worse, and
the original code given the same first 6 s alone makes the same mistakes ("stage 1
deploy" for "staging deploy"), so it is the piece length and not the stream. From 8 s
up that cost is gone, and 10 s bought nothing more while doubling the wait, because
the wait is the length of the last piece.

The wait no longer grows with the recording. The 59 s clip went from 6.4 s to 0.34 s;
a recording shorter than about 10 s is never cut, so it waits what it always did,
about a tenth of its length.

## Consequences

- **A recording shorter than one piece gains nothing.** The split rule never cuts
  before 8 s, so a 5 s dictation decodes after release, as before. It was already the
  fast case.
- **Release can land on a piece mid-decode.** `pipeline_check` feeds as fast as it can,
  so every finished piece is decoded by the time it finishes. In the app the `live`
  thread decodes a piece within half a second of speech resuming, and a decode takes a
  tenth of the piece, so a release in the second or so after a pause can wait for that
  piece as well as the last. The `transcription_completed` line carries `wait_ms`,
  `finish_ms` and `pieces` so this can be read off real use.
- **The processor works while the user talks.** The same total work as before, moved
  earlier, in bursts of about a second every eight or more. The preview adds to it: the
  unfinished piece is decoded again about once a second, which is why it is off by
  default.
- **A model swap or a language change mid-take costs the head start**, never the text:
  both fall back to decoding the whole recording.
- **Parakeet is not measured here.** It is not installed on the machine this was
  measured on. Its pieces are no longer than they were, so decision 0001's ceiling still
  protects it, and it now gets the engine's 250 ms of leading silence on every piece,
  which the old chunker had overridden to none.
- **Out of scope, and worth doing next:** a true streaming model, which would make the
  preview free; pasting while the user is still talking, which conflicts with Escape,
  refinement and the clipboard restore; and warming the model when a recording starts,
  for the occasional first dictation after a long idle that takes several times its
  usual time because the model has been paged out.
