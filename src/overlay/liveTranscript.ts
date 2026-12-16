import { readable } from "svelte/store";
import { listen } from "@tauri-apps/api/event";
import { appState } from "../stores/appState";
import type { AppState, LiveTranscript } from "../types";

const EMPTY: LiveTranscript = { settled: "", tentative: "" };

/** The states a dictation passes through; the preview belongs to them. */
const IN_A_RUN: ReadonlySet<AppState> = new Set<AppState>([
  "recording",
  "transcribing",
  "refining",
  "inserting",
]);

/**
 * What the overlay shows of what is being said (decision 0014), fed by the
 * `live_transcript` event the backend sends to this window alone.
 *
 * Emptied whenever a run starts or ends, so the words of one dictation never
 * appear, even for a frame, over the next. Nothing here is kept anywhere else.
 */
export const liveTranscript = readable<LiveTranscript>(EMPTY, (set) => {
  let inRun = false;
  let stop: (() => void) | undefined;
  let cancelled = false;

  const unsubscribe = appState.subscribe((snapshot) => {
    const now = IN_A_RUN.has(snapshot.state);
    if (now !== inRun) set(EMPTY);
    inRun = now;
  });

  listen<LiveTranscript>("live_transcript", (event) => {
    if (inRun) set(event.payload);
  })
    .then((unlisten) => {
      if (cancelled) unlisten();
      else stop = unlisten;
    })
    .catch((e) => console.error("could not subscribe to the live preview", e));

  return () => {
    cancelled = true;
    stop?.();
    unsubscribe();
  };
});
