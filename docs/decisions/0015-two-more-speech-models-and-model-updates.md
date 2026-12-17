# 0015: Two more speech models, and updating a model in place

**Status:** accepted
**Date:** 2026-12-17
**Applies to:** `asr/onnx/`, `models/`, Settings › Models; adds two engines beside decision
0008's, and replaces "a model's files never change" with a way for them to

## What happened

On 16 and 17 December istupakov re-exported the Parakeet and Canary repositories this app
downloads from. Every descriptor fetched from `resolve/main`, so from that day each
download failed its digest check, and no new install could get a model at all. The
digests were right; the branch had moved under them.

Every URL now names a commit (`every_file_is_fetched_from_a_commit_rather_than_a_branch`),
so a repository can change without breaking a release that is already out. That fixed
the outage. It also left a question: what to do when an export *is* better.

## Two more models

Wispr Flow's model was the one asked about, and it is not an option: Canto-2 is closed
and runs only on Wispr's servers. Two open models released this autumn are:

- **Cohere Transcribe 2 Nano** (`onnx-community/cohere-transcribe-2.0-nano-ONNX`,
  Apache-2.0): an encoder-decoder that writes punctuated text, in 14 languages, and
  either detects the language or is told it.
- **NVIDIA Nemotron 3.5 ASR Streaming 0.6B** (`onnx-community/…-onnx-int4`, NVIDIA Open
  Model License): a cache-aware streaming RNN-T, prompted with a language.

`transcribe-rs` 0.3.12 has engines for neither, so each is a file under `asr/onnx/` that
implements its `SpeechModel` trait over `ort` directly. Both graphs take log-mel features
rather than audio, so `asr/onnx/features.rs` computes `NeMo`'s front end in Rust:
pre-emphasis 0.97, a 400-sample Hann window centred in a 512-point FFT, hop 160, 128 Slaney
mel bands, `ln(x + 2^-24)`. Cohere then normalises each band over the clip (with
`n - 1` degrees of freedom); handed raw features, it returns nothing. Nemotron wants them
raw. Both inherit Canary's `SplitPolicy`, which already caps a piece at 18 s.

### Measured

Sixteen sentences, two in each of eight languages, read by macOS voices and drawn six
ways each: shifted by 0, 7 and 19 ms, with and without noise at -50 dBFS. WER in percent,
mean of the 12 draws per language, through the Rust engines on an M1 Pro:

| model | en | pl | de | fr | es | it | nl | pt | mean | RTF |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Parakeet, Aug 2025 export | 3.3 | 0.5 | 2.6 | 9.2 | 8.3 | 8.4 | 8.8 | 4.3 | 5.7 | 0.036 |
| Parakeet, Dec 2026 export | 2.5 | 0.0 | 1.7 | 4.2 | 4.7 | 4.7 | 9.3 | 5.3 | 4.0 | 0.039 |
| Cohere 2 Nano, detecting | 3.3 | 0.0 | 0.0 | 6.2 | 2.2 | 0.0 | 5.0 | 3.7 | 2.5 | 0.069 |
| Canary 1B v2, pinned | 3.7 | 2.5 | 11.1 | 15.0 | 10.9 | 62.1 | 8.8 | 1.3 | 14.4 | 0.098 |
| Nemotron 3.5, pinned | 0.8 | 8.3 | 12.5 | 23.8 | 4.3 | 13.3 | 10.9 | 4.0 | 9.7 | 0.201 |

Synthetic voices are kinder than people, so the absolute numbers flatter every model;
the ordering is the finding. Canary's Italian is one noisy draw that looped into a run of
digits. Each model holds about 1.3 GB while loaded and loads in about half a second.

Cohere is the most accurate model the app offers, at under twice Parakeet's cost, and
the only one that both detects a language and can be told one. It goes second in the
list. Nemotron is the best at English and the worst at French, where two noisy draws came
back in Cyrillic; it is offered for the languages it adds (Czech, Russian, Hindi, Japanese
and others) and described as slower and less accurate, because it is.

### Languages are the measured ones

As decision 0008 established, a declared language is one measured to work, not one on a
model card. Cohere's 14 all decoded (Arabic's 35% is mostly its spelling normalisation).
Nemotron returned nothing for Turkish and Romanian and stayed above 20% WER on most of the
other languages it was tried in; it declares the 17 that held. In detection mode it turned the start of Polish into Cyrillic
and averaged 12% against 7.4% pinned, so it declares no `LanguageDetection` and
`normalise_language` makes the user pick, exactly as for Canary.

Nemotron drops the first words of a recording unless decoding starts in silence. 1.12 s of
leading silence recovered them best, and it is what `default_leading_silence_ms` returns;
padding with low-level noise instead helped some failing draws and is not done, since it
would mean leaving the trait's padding behind for a gain not shown to hold.

## Updating a model

The December Parakeet export is the same network re-quantised, and the table says it is
better. Its graph interface is unchanged, so `transcribe-rs` loads it as before. The
December Canary exports are not: their decoders take wider embeddings and more layers of
state, which `transcribe-rs` cannot drive, so Canary stays pinned to its August commits,
including the `nemo128.onnx` it borrows from Parakeet's.

A copy downloaded before this release must keep working after it, so a
`ModelDescriptor` lists its `earlier` file sets beside `files`.
`ModelStore::installed_revision` reports which set is on disk; either counts as
installed, and an earlier one sets `ModelInfo::update_available`, which puts an Update
button in Settings › Models.

Update is the Download command. `download::install` sees an earlier set, downloads into
`models/{id}.update/` beside it, and copies across any file whose digest did not change
(Parakeet's `vocab.txt`). Only when every file is verified does `finish_model_update` take
the slot's lock, unload the model if it is the loaded one, and call
`ModelStore::promote_staged`. That moves the live directory aside, moves the staged one
in, and deletes the old one, undoing the first move if the second fails. So an update
leaves the old set or the new one, never a mixture, and a dictation running when it
finishes completes on the old files. A cancelled update leaves the model as it was; an
update interrupted by quitting leaves a directory no descriptor claims, which
`remove_retired` deletes at the next launch.

Nothing downloads by itself. This is still the one network call decision 0006's privacy
paragraph allows for models: one the user asked for, by pressing the button.

## Consequences

- An export that changes its graph's interface cannot be an update. It is a new engine,
  or it waits.
- An `earlier` set must use the same local file names as `files`, because the engines
  open files by name (`every_earlier_set_uses_the_names_the_engine_loads`).
- `asr/onnx/` is now a directory, and the only module that may name `ort`, `tokenizers`
  or `rustfft` for speech. The boundary is the same one `asr/onnx.rs` drew.
