//! Measure the wait after letting go of the key on a long dictation, with
//! and without transcribing it in parts while recording.
//!
//! cargo run --release --features vulkan -p hushkey-core --example long_dictation -- \
//!     MODEL VAD_MODEL SPEECH.wav [whole|parts]
//!
//! The WAV is replayed in real time, as a microphone would deliver it, and
//! the session is stopped when it ends. Prints every transcription call,
//! the time from stop to text, and the text.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use hushkey_core::{
    read_wav_16k, Engine, EngineConfig, Event, RecordConfig, RecordSession, Result,
    TranscribeOptions, Transcriber, Transcript, WavReplay,
};

struct Timed(Arc<Engine>, Instant);
impl Transcriber for Timed {
    fn transcribe_cancellable(
        &self,
        audio: &[f32],
        options: &TranscribeOptions,
        abort: Option<&dyn Fn() -> bool>,
    ) -> Result<Transcript> {
        let started = Instant::now();
        let result = self.0.transcribe_cancellable(audio, options, abort);
        if options.beam_size > 1 {
            eprintln!(
                "[{:6.1} s] final settings: {:5.1} s of audio in {:5.2} s{}",
                self.1.elapsed().as_secs_f32(),
                audio.len() as f32 / 16_000.0,
                started.elapsed().as_secs_f32(),
                if result.is_err() { " (failed)" } else { "" }
            );
        }
        result
    }
}

fn main() {
    // SAFETY: no other thread runs yet.
    unsafe { hushkey_core::init_process() };
    let args: Vec<String> = std::env::args().collect();
    let [_, model, vad, speech, mode] = &args[..] else {
        eprintln!("usage: long_dictation MODEL VAD_MODEL SPEECH.wav whole|parts");
        std::process::exit(2);
    };
    let audio = read_wav_16k(std::path::Path::new(speech)).expect("speech WAV");
    let length = audio.len() as f32 / 16_000.0;
    let mut config = EngineConfig::new(model);
    config.vad_model = Some(vad.into());
    let engine = Arc::new(Engine::new(config).expect("model loads"));
    eprintln!(
        "{:?}, {length:.1} s of speech, mode {mode}",
        engine.acceleration()
    );
    // Warm the GPU up, as the app does after loading.
    let _ = engine.transcribe(&audio[..32_000], &TranscribeOptions::accurate());
    let started = Instant::now();
    let (tx, rx) = mpsc::channel();
    let mut session = RecordSession::start(
        Arc::new(Timed(engine, started)),
        Box::new(WavReplay::new(speech, true)),
        RecordConfig {
            preview_interval: Duration::from_millis(1500),
            commit_after: (mode == "parts").then_some(Duration::from_secs(8)),
            ..RecordConfig::default()
        },
        Arc::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .expect("session starts");
    std::thread::sleep(Duration::from_secs_f32(length + 0.3));
    let released = Instant::now();
    let transcript = session.stop().expect("transcribed").unwrap_or_default();
    let wait = released.elapsed();
    let previews = rx
        .try_iter()
        .filter(|e| matches!(e, Event::Preview { .. }))
        .count();
    println!(
        "wait after release: {:.2} s ({previews} previews)",
        wait.as_secs_f32()
    );
    println!("{}", transcript.text);
}
