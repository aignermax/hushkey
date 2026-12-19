//! Push-to-talk: record until stopped, with a live preview.
//!
//! A long dictation is transcribed in parts while the key is held: at a
//! pause, the audio before it is transcribed with the final settings and
//! kept. On stop only the rest is left to transcribe, so the wait after
//! letting go does not grow with the length of the dictation.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

use crate::audio::{AudioInput, AudioSink, SAMPLE_RATE};
use crate::chunk::{find_cut, is_quiet, CutRules};
use crate::engine::{Segment, TranscribeOptions, Transcriber, Transcript};
use crate::error::{Error, Result};
use crate::event::{Event, EventSink};
use crate::filter::is_non_speech;

#[derive(Clone, Debug)]
pub struct RecordConfig {
    /// Emit [`Event::Preview`]s while recording.
    pub preview: bool,
    /// How often the preview is refreshed.
    pub preview_interval: Duration,
    /// How much of the recording's end the preview transcribes; bounds its
    /// cost on long dictations.
    pub preview_window: Duration,
    /// Settings for the final transcription.
    pub options: TranscribeOptions,
    /// Bound capture memory (and notify the host when reached). None is
    /// unlimited; remote hosts commonly accept at most ten minutes.
    pub max_duration: Option<Duration>,
    /// Transcribe the recording in parts while it goes on, cut at pauses,
    /// once this much of it is not yet transcribed. None transcribes it
    /// whole on stop.
    pub commit_after: Option<Duration>,
}

impl Default for RecordConfig {
    fn default() -> Self {
        RecordConfig {
            preview: true,
            preview_interval: Duration::from_secs(2),
            preview_window: Duration::from_secs(30),
            options: TranscribeOptions::accurate(),
            max_duration: None,
            commit_after: Some(Duration::from_secs(8)),
        }
    }
}

#[derive(Default)]
struct State {
    /// The audio not yet transcribed for good: transcribed parts are
    /// dropped from its start.
    audio: Vec<f32>,
    /// All samples captured, transcribed parts included.
    captured: usize,
    /// The text of the parts transcribed for good.
    committed: String,
    stop: bool,
    input_errors: Vec<String>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// Set by stop(); also aborts a preview transcription in flight, so the
    /// final one is not delayed by it.
    stopping: AtomicBool,
    cancelled: AtomicBool,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A recording in progress. Stop it to get the final transcript; dropping it
/// stops it too.
pub struct RecordSession {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<Result<Option<Transcript>>>>,
    worker_id: ThreadId,
}

impl RecordSession {
    pub fn start(
        engine: Arc<dyn Transcriber>,
        mut input: Box<dyn AudioInput>,
        config: RecordConfig,
        sink: EventSink,
    ) -> Result<RecordSession> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            stopping: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        });
        let (for_samples, for_errors) = (shared.clone(), shared.clone());
        let max_samples = config
            .max_duration
            .map(|d| (d.as_secs_f64() * SAMPLE_RATE as f64) as usize);
        input.start(AudioSink {
            on_samples: Box::new(move |samples| {
                let mut state = for_samples.lock();
                if state.stop { return; }
                let count = max_samples.map_or(samples.len(), |max| max.saturating_sub(state.captured).min(samples.len()));
                state.audio.extend_from_slice(&samples[..count]);
                state.captured += count;
                if max_samples.is_some_and(|max| state.captured >= max) {
                    state.stop = true;
                    state.input_errors.push("Recording limit reached; capture stopped. Release the key to finish this dictation.".into());
                    for_samples.wake.notify_all();
                }
            }),
            on_error: Box::new(move |message| {
                for_errors.lock().input_errors.push(message);
                for_errors.wake.notify_all();
            }),
            // A file ran out: keep the session open until the host stops it,
            // exactly like a microphone that went quiet.
            on_end: Box::new(|| {}),
        })?;
        let worker_shared = shared.clone();
        let worker = std::thread::Builder::new()
            .name("hushkey-record".into())
            .spawn(move || {
                let on_panic = sink.clone();
                // The host waits for Stopped (it may have stopped from its
                // callback and can only free its state then): a panic must
                // still end with it.
                catch_unwind(AssertUnwindSafe(|| {
                    run(engine, input, config, sink, worker_shared)
                }))
                .unwrap_or_else(|_| {
                    on_panic(Event::Error {
                        message: "internal error: the recording thread panicked".into(),
                    });
                    on_panic(Event::Stopped);
                    Err(Error::Transcribe("the recording thread panicked".into()))
                })
            })
            .map_err(Error::Io)?;
        let worker_id = worker.thread().id();
        Ok(RecordSession {
            shared,
            worker: Some(worker),
            worker_id,
        })
    }

    /// Stop recording and transcribe it. Emits [`Event::Final`] and
    /// [`Event::Stopped`]. Returns the transcript, or `None` when called
    /// from inside the session's own event callback: the stop then completes
    /// as soon as that callback returns.
    pub fn stop(&mut self) -> Result<Option<Transcript>> {
        self.shared.stopping.store(true, Ordering::Relaxed);
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
        if std::thread::current().id() == self.worker_id {
            return Ok(None);
        }
        match self.worker.take() {
            None => Err(Error::Stopped),
            Some(worker) => worker
                .join()
                .map_err(|_| Error::Transcribe("the recording thread panicked".into()))?,
        }
    }

    /// The text of the parts already transcribed for good. After a failed
    /// [`Self::stop`] this is what the dictation had before the part that
    /// failed: the rest is the audio of the last call to the transcriber.
    pub fn committed_text(&self) -> String {
        self.shared.lock().committed.clone()
    }

    /// Stop capture and abandon this dictation without a final inference.
    /// Used for a tap of the hotkey or when the user discards a recording.
    pub fn cancel(&mut self) -> Result<Option<Transcript>> {
        self.shared.cancelled.store(true, Ordering::Relaxed);
        self.stop()
    }
}

impl Drop for RecordSession {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.stop();
        }
    }
}

/// The parts of a dictation transcribed for good, and what the rest is
/// transcribed with.
struct Parts {
    /// Each part, its segments already on the recording's timeline.
    done: Vec<Transcript>,
    /// The recording's sample where the audio not yet transcribed starts.
    start: usize,
    options: TranscribeOptions,
    /// Whether the language is left to detection: then the first part's
    /// language is kept for the rest, as one whole transcription would.
    detect: bool,
}

/// How much of the parts' text goes into the next part's prompt: whisper
/// takes up to 224 prompt tokens, and a sentence or two is the context
/// that matters for the next words.
const CONTEXT_CHARS: usize = 200;

impl Parts {
    fn new(options: TranscribeOptions) -> Self {
        let detect = options
            .language
            .as_deref()
            .is_none_or(|l| l.is_empty() || l == "auto");
        Parts {
            done: Vec::new(),
            start: 0,
            options,
            detect,
        }
    }

    fn text(&self) -> String {
        join(self.done.iter().map(|t| t.text.as_str()))
    }

    /// The options for the audio after the parts: the parts' language, and
    /// the end of their text after the caller's prompt.
    fn options(&self, beam_size: u32) -> TranscribeOptions {
        let text = self.text();
        let skip = text.chars().count().saturating_sub(CONTEXT_CHARS);
        let context: String = text.chars().skip(skip).collect();
        // Start at a word, not in one.
        let context = match context.split_once(' ') {
            Some((_, rest)) if skip > 0 => rest.to_string(),
            _ => context,
        };
        let prompt = join(
            [
                self.options.prompt.as_deref().unwrap_or(""),
                context.as_str(),
            ]
            .into_iter(),
        );
        TranscribeOptions {
            beam_size,
            prompt: (!prompt.is_empty()).then_some(prompt),
            ..self.options.clone()
        }
    }

    /// Keep `transcript` as the part of `len` samples after the parts.
    fn push(&mut self, mut transcript: Transcript, len: usize) {
        let offset = (self.start as i64 * 1000) / SAMPLE_RATE as i64;
        for segment in &mut transcript.segments {
            segment.start_ms += offset;
            segment.end_ms += offset;
        }
        // Text whisper made up from noise says nothing of the language.
        let speech = !is_non_speech(&transcript.text) && transcript.no_speech < 0.5;
        if self.detect && speech {
            if let Some(language) = &transcript.language {
                self.options.language = Some(language.clone());
                self.detect = false;
            }
        }
        self.start += len;
        self.done.push(transcript);
    }

    /// One transcript for the whole recording.
    fn finish(self) -> Transcript {
        let text = self.text();
        let language = self
            .done
            .iter()
            .rev()
            .find_map(|t| t.language.clone())
            .or_else(|| self.options.language.clone().filter(|_| !self.detect));
        let no_speech = self.done.iter().map(|t| t.no_speech).fold(0.0, f32::max);
        let segments: Vec<Segment> = self.done.into_iter().flat_map(|t| t.segments).collect();
        Transcript {
            text,
            segments,
            language,
            no_speech,
        }
    }
}

fn join<'a>(texts: impl Iterator<Item = &'a str>) -> String {
    texts
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

enum Work {
    Commit(Vec<f32>),
    Preview(Vec<f32>),
    Nothing,
}

fn run(
    engine: Arc<dyn Transcriber>,
    mut input: Box<dyn AudioInput>,
    config: RecordConfig,
    sink: EventSink,
    shared: Arc<Shared>,
) -> Result<Option<Transcript>> {
    let window = (config.preview_window.as_secs_f64() * SAMPLE_RATE as f64) as usize;
    let min_preview = SAMPLE_RATE as usize / 2;
    let commit_after = config
        .commit_after
        .map(|d| (d.as_secs_f64() * SAMPLE_RATE as f64) as usize);
    let rules = CutRules::seconds(3.0, 0.5, 20.0);
    let mut parts = Parts::new(config.options.clone());
    // A part that failed is tried again once this much more is pending.
    let mut commit_at = commit_after.unwrap_or(usize::MAX);
    let mut previewed = 0;
    let mut last_preview = String::new();
    // After a part, the next may be due already (a slow computer).
    let mut again = false;
    loop {
        let (work, errors, stop) = {
            let mut state = shared.lock();
            if !again && !state.stop && state.input_errors.is_empty() {
                state = shared
                    .wake
                    .wait_timeout(state, config.preview_interval)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
            again = false;
            let errors = std::mem::take(&mut state.input_errors);
            let pending = state.audio.len();
            let cut = (!state.stop && pending >= commit_at)
                .then(|| find_cut(&state.audio, rules))
                .flatten();
            let work = if let Some(cut) = cut {
                Work::Commit(state.audio[..cut].to_vec())
            } else if config.preview
                && !state.stop
                && pending >= min_preview
                && state.captured > previewed
            {
                previewed = state.captured;
                Work::Preview(state.audio[pending.saturating_sub(window)..].to_vec())
            } else {
                Work::Nothing
            };
            (work, errors, state.stop)
        };
        let input_failed = !errors.is_empty();
        for message in errors {
            sink(Event::Error { message });
        }
        if stop || input_failed {
            break;
        }
        match work {
            Work::Commit(audio) => {
                // Abandoned when the key is let go: its audio stays with
                // the rest, so the stop does not wait for a busy host
                // first. A silent part is not sent at all.
                let stopping = || shared.stopping.load(Ordering::Relaxed);
                let options = TranscribeOptions {
                    part: true,
                    ..parts.options(config.options.beam_size)
                };
                let result = if is_quiet(&audio) {
                    Ok(Transcript::default())
                } else {
                    engine.transcribe_cancellable(&audio, &options, Some(&stopping))
                };
                match result {
                    Ok(t) => {
                        parts.push(t, audio.len());
                        let mut state = shared.lock();
                        state.audio.drain(..audio.len());
                        state.committed = parts.text();
                        commit_at = commit_after.unwrap_or(usize::MAX);
                        again = true;
                    }
                    Err(Error::Cancelled) => {}
                    // Not shown: the audio is transcribed again with the
                    // rest, whose failure is the one that counts.
                    Err(_) => {
                        let pending = shared.lock().audio.len();
                        commit_at = pending.saturating_add(commit_after.unwrap_or(usize::MAX));
                    }
                }
            }
            Work::Preview(audio) => {
                let options = parts.options(1);
                let stopping = || shared.stopping.load(Ordering::Relaxed);
                match engine.transcribe_cancellable(&audio, &options, Some(&stopping)) {
                    Ok(t) => {
                        let text = join([parts.text().as_str(), t.text.as_str()].into_iter());
                        if text != last_preview {
                            last_preview = text.clone();
                            sink(Event::Preview { text });
                        }
                    }
                    Err(Error::Cancelled) => {}
                    Err(e) => sink(Event::Error {
                        message: e.to_string(),
                    }),
                }
            }
            Work::Nothing => {}
        }
    }
    input.stop();
    let audio = std::mem::take(&mut shared.lock().audio);
    if shared.cancelled.load(Ordering::Relaxed) {
        sink(Event::Stopped);
        return Ok(None);
    }
    let rest = if audio.is_empty() && !parts.done.is_empty() {
        Ok(Transcript::default())
    } else {
        engine.transcribe(&audio, &parts.options(config.options.beam_size))
    };
    let transcript = match rest {
        Ok(t) => {
            parts.push(t, audio.len());
            let t = parts.finish();
            sink(Event::Final {
                transcript: t.clone(),
            });
            Ok(Some(t))
        }
        Err(e) => {
            sink(Event::Error {
                message: e.to_string(),
            });
            Err(e)
        }
    };
    sink(Event::Stopped);
    transcript
}
