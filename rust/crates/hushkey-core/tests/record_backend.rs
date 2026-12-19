use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use hushkey_core::{
    AudioInput, AudioSink, Error, Event, RecordConfig, RecordSession, Result, TranscribeOptions,
    Transcriber, Transcript,
};

struct Input;
impl AudioInput for Input {
    fn start(&mut self, mut sink: AudioSink) -> Result<()> {
        (sink.on_samples)(&vec![0.25; 16_000]);
        Ok(())
    }
    fn stop(&mut self) {}
}

struct Backend {
    fail: bool,
    calls: Mutex<Vec<(usize, u32)>>,
}
impl Transcriber for Backend {
    fn transcribe_cancellable(
        &self,
        audio: &[f32],
        options: &TranscribeOptions,
        abort: Option<&dyn Fn() -> bool>,
    ) -> Result<Transcript> {
        if abort.is_some_and(|f| f()) {
            return Err(Error::Cancelled);
        }
        self.calls
            .lock()
            .unwrap()
            .push((audio.len(), options.beam_size));
        if self.fail {
            return Err(Error::Transcribe("server disconnected".into()));
        }
        assert!(audio.iter().all(|&s| s == 0.25));
        Ok(Transcript {
            text: "Recognized on server".into(),
            ..Default::default()
        })
    }
}

#[test]
fn capture_uses_selected_backend_for_preview_and_final() {
    let backend = Arc::new(Backend {
        fail: false,
        calls: Mutex::new(Vec::new()),
    });
    let (tx, rx) = mpsc::channel();
    let mut session = RecordSession::start(
        backend.clone(),
        Box::new(Input),
        RecordConfig {
            preview_interval: Duration::from_millis(10),
            ..Default::default()
        },
        Arc::new(move |e| {
            tx.send(e).unwrap();
        }),
    )
    .unwrap();
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        Event::Preview { .. }
    ));
    assert_eq!(
        session.stop().unwrap().unwrap().text,
        "Recognized on server"
    );
    assert_eq!(
        *backend.calls.lock().unwrap(),
        vec![(16_000, 1), (16_000, 5)]
    );
    assert!(matches!(rx.recv().unwrap(), Event::Final { .. }));
    assert_eq!(rx.recv().unwrap(), Event::Stopped);
}

#[test]
fn failed_final_is_an_error_instead_of_successful_empty_dictation() {
    let backend = Arc::new(Backend {
        fail: true,
        calls: Mutex::new(Vec::new()),
    });
    let (tx, rx) = mpsc::channel();
    let mut session = RecordSession::start(
        backend,
        Box::new(Input),
        RecordConfig {
            preview: false,
            ..Default::default()
        },
        Arc::new(move |e| {
            tx.send(e).unwrap();
        }),
    )
    .unwrap();
    assert!(session
        .stop()
        .unwrap_err()
        .to_string()
        .contains("server disconnected"));
    assert!(matches!(rx.recv().unwrap(), Event::Error { .. }));
    assert_eq!(rx.recv().unwrap(), Event::Stopped);
}

#[test]
fn cancelling_a_tap_does_not_send_audio_for_final_inference() {
    let backend = Arc::new(Backend {
        fail: false,
        calls: Mutex::new(Vec::new()),
    });
    let mut session = RecordSession::start(
        backend.clone(),
        Box::new(Input),
        RecordConfig {
            preview: false,
            ..Default::default()
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    assert!(session.cancel().unwrap().is_none());
    assert!(backend.calls.lock().unwrap().is_empty());
}

#[test]
fn a_capture_limit_bounds_memory_and_reports_the_cutoff() {
    let backend = Arc::new(Backend {
        fail: false,
        calls: Mutex::new(Vec::new()),
    });
    let (tx, rx) = mpsc::channel();
    let mut session = RecordSession::start(
        backend.clone(),
        Box::new(Input),
        RecordConfig {
            preview: false,
            max_duration: Some(Duration::from_millis(500)),
            ..Default::default()
        },
        Arc::new(move |e| {
            tx.send(e).unwrap();
        }),
    )
    .unwrap();
    assert_eq!(
        session.stop().unwrap().unwrap().text,
        "Recognized on server"
    );
    assert_eq!(*backend.calls.lock().unwrap(), vec![(8_000, 5)]);
    assert!(rx
        .try_iter()
        .any(|e| matches!(e, Event::Error { message } if message.contains("limit"))));
}

/// Feeds `audio` in quarter seconds, much faster than real time, like a
/// microphone would over a long dictation; `fed` is set at the end.
struct Stream(Option<Vec<f32>>, Arc<AtomicBool>);
impl AudioInput for Stream {
    fn start(&mut self, mut sink: AudioSink) -> Result<()> {
        let audio = self.0.take().unwrap();
        let fed = self.1.clone();
        std::thread::spawn(move || {
            for chunk in audio.chunks(4_000) {
                (sink.on_samples)(chunk);
                std::thread::sleep(Duration::from_millis(3));
            }
            fed.store(true, Ordering::Relaxed);
        });
        Ok(())
    }
    fn stop(&mut self) {}
}

/// Sentences of 4.5 s, each followed by 0.7 s of silence.
fn sentences(count: usize) -> Vec<f32> {
    let mut audio = Vec::new();
    for _ in 0..count {
        audio.extend((0..72_000).map(|i| (i as f32 * 0.05).sin() * 0.2));
        audio.extend(std::iter::repeat_n(0.0, 11_200));
    }
    audio
}

#[derive(Debug, Clone)]
struct Call {
    len: usize,
    beam: u32,
    prompt: Option<String>,
    language: Option<String>,
}

struct Parts {
    calls: Mutex<Vec<Call>>,
    /// Fail final-settings calls from this one on (counted from 1).
    fail_from: Option<usize>,
}
impl Transcriber for Parts {
    fn transcribe_cancellable(
        &self,
        audio: &[f32],
        options: &TranscribeOptions,
        _abort: Option<&dyn Fn() -> bool>,
    ) -> Result<Transcript> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(Call {
            len: audio.len(),
            beam: options.beam_size,
            prompt: options.prompt.clone(),
            language: options.language.clone(),
        });
        if options.beam_size <= 1 {
            return Ok(Transcript {
                text: "draft".into(),
                ..Default::default()
            });
        }
        let n = calls.iter().filter(|c| c.beam > 1).count();
        if self.fail_from.is_some_and(|from| n >= from) {
            return Err(Error::Transcribe("server disconnected".into()));
        }
        Ok(Transcript {
            text: format!("part{n}"),
            segments: vec![hushkey_core::Segment {
                start_ms: 0,
                end_ms: 100,
                text: format!("part{n}"),
            }],
            language: Some("de".into()),
            no_speech: 0.0,
        })
    }
}

/// Record `audio`, and stop once it is all in and the parts caught up.
fn dictate(
    backend: Arc<Parts>,
    audio: Vec<f32>,
) -> (RecordSession, Vec<Event>, Result<Option<Transcript>>) {
    let (tx, rx) = mpsc::channel();
    let fed = Arc::new(AtomicBool::new(false));
    let mut session = RecordSession::start(
        backend,
        Box::new(Stream(Some(audio), fed.clone())),
        RecordConfig {
            preview_interval: Duration::from_millis(5),
            ..Default::default()
        },
        Arc::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .unwrap();
    while !fed.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Room for a slow CI runner's worker to catch up with the parts.
    std::thread::sleep(Duration::from_secs(1));
    let result = session.stop();
    (session, rx.try_iter().collect(), result)
}

#[test]
fn a_long_dictation_is_transcribed_in_parts_and_only_the_rest_on_stop() {
    let backend = Arc::new(Parts {
        calls: Mutex::new(Vec::new()),
        fail_from: None,
    });
    let audio = sentences(8);
    let total = audio.len();
    let (_, events, result) = dictate(backend.clone(), audio);
    let transcript = result.unwrap().unwrap();
    let calls = backend.calls.lock().unwrap().clone();
    let finals: Vec<&Call> = calls.iter().filter(|c| c.beam == 5).collect();
    assert!(finals.len() >= 3, "{calls:?}");
    // Every sample went into exactly one final-settings call.
    assert_eq!(finals.iter().map(|c| c.len).sum::<usize>(), total);
    // No part, and so not the one left for the stop, grows with the length.
    assert!(finals.iter().all(|c| c.len <= 20 * 16_000), "{finals:?}");
    let expected: Vec<String> = (1..=finals.len()).map(|n| format!("part{n}")).collect();
    assert_eq!(transcript.text, expected.join(" "));
    // Segments are on the recording's timeline.
    let starts: Vec<i64> = transcript.segments.iter().map(|s| s.start_ms).collect();
    assert_eq!(starts[0], 0);
    assert!(starts.windows(2).all(|w| w[0] < w[1]), "{starts:?}");
    // The first part's language and the text so far carry into the next.
    assert_eq!(finals[0].language, None);
    assert_eq!(finals[1].language.as_deref(), Some("de"));
    assert_eq!(finals[1].prompt.as_deref(), Some("part1"));
    assert_eq!(finals[2].prompt.as_deref(), Some("part1 part2"));
    // Previews show the parts done, then the draft of the rest.
    assert!(events.iter().any(
        |e| matches!(e, Event::Preview { text } if text.starts_with("part1 ") && text.ends_with("draft"))
    ));
    assert!(
        matches!(&events[events.len() - 2], Event::Final { transcript: t } if *t == transcript)
    );
}

#[test]
fn a_failed_rest_keeps_the_parts_already_transcribed() {
    let backend = Arc::new(Parts {
        calls: Mutex::new(Vec::new()),
        fail_from: Some(3),
    });
    let (session, _, result) = dictate(backend.clone(), sentences(8));
    assert!(result.is_err());
    assert_eq!(session.committed_text(), "part1 part2");
}

#[test]
fn without_parts_the_whole_recording_is_transcribed_on_stop() {
    let backend = Arc::new(Parts {
        calls: Mutex::new(Vec::new()),
        fail_from: None,
    });
    let audio = sentences(5);
    let total = audio.len();
    let fed = Arc::new(AtomicBool::new(false));
    let mut session = RecordSession::start(
        backend.clone(),
        Box::new(Stream(Some(audio), fed.clone())),
        RecordConfig {
            preview: false,
            commit_after: None,
            ..Default::default()
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    while !fed.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(session.stop().unwrap().unwrap().text, "part1");
    let calls = backend.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].len, total);
}

/// A host that never finishes a part (busy with someone else's dictation).
struct Busy {
    part_started: AtomicBool,
    calls: Mutex<Vec<Call>>,
}
impl Transcriber for Busy {
    fn transcribe_cancellable(
        &self,
        audio: &[f32],
        options: &TranscribeOptions,
        abort: Option<&dyn Fn() -> bool>,
    ) -> Result<Transcript> {
        if options.part {
            self.part_started.store(true, Ordering::Relaxed);
            while !abort.is_some_and(|f| f()) {
                std::thread::sleep(Duration::from_millis(5));
            }
            return Err(Error::Cancelled);
        }
        self.calls.lock().unwrap().push(Call {
            len: audio.len(),
            beam: options.beam_size,
            prompt: options.prompt.clone(),
            language: options.language.clone(),
        });
        Ok(Transcript {
            text: "all of it".into(),
            ..Default::default()
        })
    }
}

#[test]
fn letting_go_abandons_a_part_in_progress_and_transcribes_its_audio_with_the_rest() {
    let backend = Arc::new(Busy {
        part_started: AtomicBool::new(false),
        calls: Mutex::new(Vec::new()),
    });
    let audio = sentences(4);
    let total = audio.len();
    let fed = Arc::new(AtomicBool::new(false));
    let mut session = RecordSession::start(
        backend.clone(),
        Box::new(Stream(Some(audio), fed.clone())),
        RecordConfig {
            preview: false,
            preview_interval: Duration::from_millis(5),
            ..Default::default()
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    while !(fed.load(Ordering::Relaxed) && backend.part_started.load(Ordering::Relaxed)) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(session.stop().unwrap().unwrap().text, "all of it");
    let calls = backend.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].len, total);
    assert_eq!(session.committed_text(), "");
}
