//! hushkey's speech recognition as a library.
//!
//! An [`Engine`] holds a loaded whisper.cpp model and transcribes 16 kHz mono
//! audio. A [`RecordSession`] records from an [`AudioInput`] (the microphone,
//! or a WAV file for tests and integrations), emits live [`Event::Preview`]s
//! while recording and one [`Event::Final`] when stopped. A
//! [`ListenSession`] listens continuously and reports each utterance as an
//! [`Event::Utterance`].

mod acceleration;
mod audio;
mod brain;
mod chunk;
pub mod commands;
pub mod endpoint;
mod engine;
mod error;
mod event;
mod filter;
mod hardware;
mod listen;
pub mod model;
mod resample;
mod session;

pub use acceleration::Acceleration;
pub use audio::{
    read_wav_16k, AudioInput, AudioSink, Microphone, SamplesFn, WavReplay, SAMPLE_RATE,
};
pub use brain::{Brain, Reply};
pub use commands::{CommandMatch, CommandSet};
pub use endpoint::{EndpointConfig, Endpointer};
pub use engine::{
    init_process, Engine, EngineConfig, Segment, TranscribeOptions, Transcriber, Transcript,
    VAD_FRAME,
};
pub use error::{Error, Result};
pub use event::{Event, EventSink};
pub use filter::is_non_speech;
pub use hardware::{recommend_hardware, HardwareRecommendation};
pub use listen::{ListenConfig, ListenSession};
pub use resample::Resampler;
pub use session::{RecordConfig, RecordSession};
