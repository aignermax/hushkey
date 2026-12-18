//! A loaded whisper.cpp model and the transcription call.

use std::cell::Cell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
    WhisperVadContext, WhisperVadContextParams, WhisperVadParams,
};

use crate::acceleration::{install_log_hook, observe_state, Acceleration};
use crate::audio::{rms, SAMPLE_RATE};
use crate::error::{Error, Result};

/// Below this level a recording is treated as "nothing was said": a muted
/// or unplugged microphone. Matches the Python hushkey.
const SILENT_RMS: f32 = 0.001;
/// Samples per voice activity probability (Silero's window at 16 kHz).
pub const VAD_FRAME: usize = 512;
/// whisper.cpp rejects very short input; pad to at least this.
const MIN_SAMPLES: usize = SAMPLE_RATE as usize + SAMPLE_RATE as usize / 10;

#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// A GGML whisper model file (see [`crate::model`] to resolve names).
    pub model: PathBuf,
    /// Run on a GPU when the build has a GPU backend.
    pub use_gpu: bool,
    /// Which GPU, as the backend numbers them.
    pub gpu_device: i32,
    /// CPU threads; 0 picks one per core, up to 8.
    pub threads: usize,
    /// Default language (`"de"`, `"en"`, ...); `None` detects it per call.
    pub language: Option<String>,
    /// Silero VAD model: silence is masked before transcription, which keeps
    /// whisper from inventing text in pauses. `None` transcribes everything.
    pub vad_model: Option<PathBuf>,
    /// Load on the CPU when the GPU cannot take the model (too little free
    /// memory, or a failure whisper.cpp reports). `false` returns
    /// [`Error::ModelLoad`] instead, for a caller that would then rather
    /// choose a smaller model for the CPU.
    pub cpu_fallback: bool,
}

impl EngineConfig {
    pub fn new(model: impl Into<PathBuf>) -> Self {
        EngineConfig {
            model: model.into(),
            use_gpu: true,
            gpu_device: 0,
            threads: 0,
            language: None,
            vad_model: None,
            cpu_fallback: true,
        }
    }

    /// Why [`Engine::new`] loads this model on the CPU without trying the
    /// GPU, or `None` when it tries the GPU.
    pub fn cpu_reason(&self) -> Option<Acceleration> {
        self.fixed_cpu_reason().or_else(|| low_gpu_memory(self))
    }

    /// The reasons for the CPU that do not change while hushkey runs.
    fn fixed_cpu_reason(&self) -> Option<Acceleration> {
        // hushkey's Vulkan releases carry the shaders for f32/f16 weights
        // only (rust/packaging/glslc-trim, which sets this variable for the
        // build): there a quantized model runs on the CPU.
        let trimmed = option_env!("HUSHKEY_TRIMMED_SHADERS").is_some();
        if !self.use_gpu {
            Some(Acceleration::Cpu)
        } else if !cfg!(any(feature = "vulkan", feature = "metal", feature = "cuda")) {
            Some(Acceleration::CpuBuild)
        } else if trimmed && quantized_weights(&self.model) {
            Some(Acceleration::QuantizedCpu)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TranscribeOptions {
    /// Overrides the engine's language; `Some("auto")` forces detection.
    pub language: Option<String>,
    /// Text whisper treats as preceding the audio: vocabulary, spelling,
    /// punctuation style.
    pub prompt: Option<String>,
    /// Beam search width; 0 or 1 decodes greedily (faster, for previews).
    pub beam_size: u32,
    /// Transcribe pauses as they are instead of masking them with the VAD
    /// model: for audio already cut to speech (listening), where a second
    /// pass would blank its soft onsets and drop short words.
    pub keep_pauses: bool,
    /// A part of a push-to-talk recording that is still going on, not its
    /// last: a failure is not final, since the audio is transcribed again
    /// with the rest. Stays on this computer (not sent to a remote host).
    pub part: bool,
}

impl TranscribeOptions {
    /// Accurate settings for a finished recording.
    pub fn accurate() -> Self {
        TranscribeOptions {
            beam_size: 5,
            ..Default::default()
        }
    }

    /// Fast settings for a live preview.
    pub fn fast() -> Self {
        TranscribeOptions {
            beam_size: 1,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Segment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub segments: Vec<Segment>,
    /// The language whisper decoded in, as an ISO code.
    pub language: Option<String>,
    /// Whisper's highest probability, over the segments, that there was no
    /// speech at all: noise it decoded anyway scores high.
    pub no_speech: f32,
}

/// The computation used by a push-to-talk session. Capture and text insertion
/// stay on the host; implementations may run inference locally or remotely.
pub trait Transcriber: Send + Sync {
    fn transcribe_cancellable(
        &self,
        audio: &[f32],
        options: &TranscribeOptions,
        abort: Option<&dyn Fn() -> bool>,
    ) -> Result<Transcript>;

    fn transcribe(&self, audio: &[f32], options: &TranscribeOptions) -> Result<Transcript> {
        self.transcribe_cancellable(audio, options, None)
    }
}

impl Transcriber for Engine {
    fn transcribe_cancellable(
        &self,
        audio: &[f32],
        options: &TranscribeOptions,
        abort: Option<&dyn Fn() -> bool>,
    ) -> Result<Transcript> {
        Engine::transcribe_cancellable(self, audio, options, abort)
    }
}

/// A loaded model. Thread-safe: calls from several threads are serialized.
pub struct Engine {
    ctx: WhisperContext,
    state: Mutex<WhisperState>,
    vad: Option<Mutex<WhisperVadContext>>,
    config: EngineConfig,
    acceleration: Acceleration,
    /// The last prompt and its tokens: sessions reuse one prompt for every
    /// call, and passing tokens (borrowed by whisper-rs) avoids the copy
    /// `set_initial_prompt` leaks on each call.
    prompt_tokens: Mutex<Option<(String, Arc<Vec<i32>>)>>,
}

/// Prepare the process for hushkey; call it at program start, before other
/// threads run and before the first [`Engine`] loads.
///
/// With the `vulkan` feature it sets `VK_LOADER_LAYERS_DISABLE=~implicit~`:
/// capture and overlay layers that inject themselves into every Vulkan app
/// stalled inference for minutes on an RX 7600 XT (2 s for 11 s of speech
/// without them). The Vulkan loader reads the variable when whisper.cpp first
/// creates its instance. A value the host already set, or
/// `WHISPER_CPP_ALLOW_LAYERS=1` (as for the Python hushkey), is respected.
/// It is a separate call because changing the environment while other
/// threads may read it is undefined behaviour on Linux and macOS.
///
/// # Safety
/// No other thread may read or write the environment during the call.
pub unsafe fn init_process() {
    #[cfg(feature = "vulkan")]
    if std::env::var_os("VK_LOADER_LAYERS_DISABLE").is_none()
        && std::env::var("WHISPER_CPP_ALLOW_LAYERS").as_deref() != Ok("1")
    {
        std::env::set_var("VK_LOADER_LAYERS_DISABLE", "~implicit~");
    }
}

/// What whisper.cpp's abort hook consults: the caller's condition, and
/// whether it ever answered yes (a condition like a deadline may turn true
/// after decoding finished, which must not discard the result).
struct AbortHook<'a> {
    abort: &'a dyn Fn() -> bool,
    fired: Cell<bool>,
}

/// whisper.cpp's abort hook: `user` points to an [`AbortHook`].
unsafe extern "C" fn abort_requested(user: *mut c_void) -> bool {
    let hook = &*(user as *const AbortHook);
    let abort = (hook.abort)();
    if abort {
        hook.fired.set(true);
    }
    abort
}

impl Engine {
    pub fn new(config: EngineConfig) -> Result<Engine> {
        let cpu_reason = config.cpu_reason();
        Engine::with_cpu_reason(config, cpu_reason)
    }

    /// [`Engine::new`] with [`EngineConfig::cpu_reason`] asked by the
    /// caller, who needs to know before the load whether it uses the GPU
    /// (free memory may change in between).
    pub fn with_cpu_reason(
        config: EngineConfig,
        cpu_reason: Option<Acceleration>,
    ) -> Result<Engine> {
        install_log_hook();
        let model = config.model.to_str().ok_or_else(|| {
            Error::InvalidArgument(format!(
                "model path is not UTF-8: {}",
                config.model.display()
            ))
        })?;
        if !config.model.is_file() {
            return Err(Error::ModelNotFound(config.model.display().to_string()));
        }
        let load_error = |reason: String| Error::ModelLoad {
            path: config.model.clone(),
            reason,
        };
        // The caller measured the GPU's memory; the rest is not theirs to say.
        let cpu_reason = config.fixed_cpu_reason().or(cpu_reason);
        let (ctx, state, acceleration) = match cpu_reason {
            Some(Acceleration::LowGpuMemory {
                free_mib,
                needed_mib,
            }) if !config.cpu_fallback => {
                return Err(load_error(format!(
                    "too little free GPU memory ({free_mib} MiB free, {needed_mib} MiB needed)"
                )));
            }
            Some(reason) => {
                let (ctx, state, _) = load_whisper(model, false, 0).map_err(load_error)?;
                (ctx, state, reason)
            }
            None => match load_whisper(model, true, config.gpu_device) {
                Ok(loaded) => loaded,
                Err(reason) if !config.cpu_fallback => return Err(load_error(reason)),
                // An allocation whisper.cpp reports instead of aborting on
                // (cache, compute buffers): the CPU may still have room.
                // The failed attempt's GPU buffers are freed by now.
                Err(reason) => {
                    let (ctx, state, _) = load_whisper(model, false, 0).map_err(load_error)?;
                    (ctx, state, Acceleration::GpuFailed { reason })
                }
            },
        };
        let vad = match &config.vad_model {
            None => None,
            Some(path) => {
                let path_str = path.to_str().ok_or_else(|| {
                    Error::InvalidArgument(format!(
                        "VAD model path is not UTF-8: {}",
                        path.display()
                    ))
                })?;
                if !path.is_file() {
                    return Err(Error::ModelNotFound(path.display().to_string()));
                }
                let mut vad_params = WhisperVadContextParams::new();
                vad_params.set_n_threads(threads(config.threads) as i32);
                // Silero is tiny; the CPU is faster than a GPU round trip.
                vad_params.set_use_gpu(false);
                let ctx =
                    WhisperVadContext::new(path_str, vad_params).map_err(|e| Error::ModelLoad {
                        path: path.clone(),
                        reason: e.to_string(),
                    })?;
                Some(Mutex::new(ctx))
            }
        };
        Ok(Engine {
            ctx,
            state: Mutex::new(state),
            vad,
            config,
            acceleration,
            prompt_tokens: Mutex::new(None),
        })
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Whether whisper.cpp initialized a GPU backend for this model's inference state.
    pub fn on_gpu(&self) -> bool {
        matches!(self.acceleration, Acceleration::Gpu { .. })
    }

    /// The active backend or the reason the model runs on the CPU.
    pub fn acceleration(&self) -> &Acceleration {
        &self.acceleration
    }

    /// Whether a VAD model is loaded (needed for continuous listening).
    pub fn has_vad(&self) -> bool {
        self.vad.is_some()
    }

    /// Speech regions in `audio` as sample ranges, or `None` without a VAD
    /// model.
    pub fn speech_regions(&self, audio: &[f32]) -> Result<Option<Vec<(usize, usize)>>> {
        let Some(vad) = &self.vad else {
            return Ok(None);
        };
        if audio.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut vad = vad.lock().unwrap_or_else(|p| p.into_inner());
        let segments = vad
            .segments_from_samples(WhisperVadParams::default(), audio)
            .map_err(|e| Error::Transcribe(format!("voice activity detection: {e}")))?;
        let per_cs = SAMPLE_RATE as f32 / 100.0; // timestamps are in centiseconds
        Ok(Some(
            segments
                .map(|s| {
                    let start = ((s.start * per_cs) as usize).min(audio.len());
                    let end = ((s.end * per_cs) as usize).min(audio.len());
                    (start, end.max(start))
                })
                .collect(),
        ))
    }

    /// Speech probability for each [`VAD_FRAME`] samples of `audio`, or
    /// `None` without a VAD model. The detector starts fresh on every call,
    /// so give it some context before the samples that matter.
    pub fn speech_probabilities(&self, audio: &[f32]) -> Result<Option<Vec<f32>>> {
        let Some(vad) = &self.vad else {
            return Ok(None);
        };
        if audio.len() < VAD_FRAME {
            return Ok(Some(Vec::new()));
        }
        let mut vad = vad.lock().unwrap_or_else(|p| p.into_inner());
        vad.detect_speech(audio)
            .map_err(|e| Error::Transcribe(format!("voice activity detection: {e}")))?;
        Ok(Some(vad.probabilities().to_vec()))
    }

    /// Transcribe 16 kHz mono audio.
    pub fn transcribe(&self, audio: &[f32], options: &TranscribeOptions) -> Result<Transcript> {
        self.transcribe_cancellable(audio, options, None)
    }

    /// [`Self::transcribe`], abandoned with [`Error::Cancelled`] soon after
    /// `abort` answers true (asked repeatedly while decoding: a stop flag,
    /// a deadline).
    pub fn transcribe_cancellable(
        &self,
        audio: &[f32],
        options: &TranscribeOptions,
        abort: Option<&dyn Fn() -> bool>,
    ) -> Result<Transcript> {
        if audio.is_empty() || rms(audio) < SILENT_RMS {
            return Ok(Transcript::default());
        }
        let regions = if options.keep_pauses {
            None
        } else {
            self.speech_regions(audio)?
        };
        let mut input = match regions {
            None => audio.to_vec(),
            Some(regions) if regions.is_empty() => return Ok(Transcript::default()),
            Some(regions) => {
                // Mask rather than cut: timestamps stay on the recording's
                // timeline. Trailing silence is dropped, since decoding a
                // silent tail is where whisper invents text.
                let mut masked = vec![0.0f32; regions.last().map(|r| r.1).unwrap_or(0)];
                for &(start, end) in &regions {
                    masked[start..end].copy_from_slice(&audio[start..end]);
                }
                masked
            }
        };
        if input.len() < MIN_SAMPLES {
            input.resize(MIN_SAMPLES, 0.0);
        }

        let strategy = if options.beam_size > 1 {
            SamplingStrategy::BeamSearch {
                beam_size: options.beam_size as i32,
                patience: -1.0,
            }
        } else {
            SamplingStrategy::Greedy { best_of: 1 }
        };
        let mut params = FullParams::new(strategy);
        // None detects the language. whisper-rs copies a Some(..) into a
        // string it never frees (a few bytes per call); detection costs
        // nothing that way.
        let language = options
            .language
            .as_deref()
            .or(self.config.language.as_deref())
            .filter(|l| !l.is_empty() && *l != "auto");
        params.set_language(language);
        params.set_n_threads(threads(self.config.threads) as i32);
        params.set_no_context(true);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_special(false);
        params.set_print_timestamps(false);
        let prompt = match options.prompt.as_deref().filter(|p| !p.is_empty()) {
            Some(prompt) => Some(self.prompt_tokens(prompt)?),
            None => None,
        };
        if let Some(tokens) = &prompt {
            params.set_tokens(tokens);
        }
        let hook = abort.map(|abort| AbortHook {
            abort,
            fired: Cell::new(false),
        });
        if let Some(hook) = &hook {
            // SAFETY: `hook` outlives `full` below, which is the only time
            // whisper.cpp calls the hook, on this thread.
            unsafe {
                params.set_abort_callback(Some(abort_requested));
                params.set_abort_callback_user_data(hook as *const AbortHook as *mut c_void);
            }
        }

        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let result = state.full(params, &input);
        if hook.is_some_and(|h| h.fired.get()) {
            return Err(Error::Cancelled);
        }
        result.map_err(|e| Error::Transcribe(e.to_string()))?;
        let duration_ms = (audio.len() as i64 * 1000) / SAMPLE_RATE as i64;
        let mut segments = Vec::new();
        let mut no_speech = 0.0f32;
        for segment in state.as_iter() {
            no_speech = no_speech.max(segment.no_speech_probability());
            let text = segment
                .to_str_lossy()
                .map_err(|e| Error::Transcribe(e.to_string()))?;
            let start_ms = segment.start_timestamp() * 10;
            if start_ms >= duration_ms {
                continue; // decoded from the padding
            }
            segments.push(Segment {
                start_ms,
                end_ms: (segment.end_timestamp() * 10).min(duration_ms),
                text: text.trim().to_string(),
            });
        }
        segments.retain(|s| !s.text.is_empty());
        let text = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let language =
            whisper_rs::get_lang_str(state.full_lang_id_from_state()).map(str::to_string);
        Ok(Transcript {
            text,
            segments,
            language,
            no_speech,
        })
    }
}

impl Engine {
    fn prompt_tokens(&self, prompt: &str) -> Result<Arc<Vec<i32>>> {
        let mut cache = self.prompt_tokens.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((text, tokens)) = cache.as_ref() {
            if text == prompt {
                return Ok(tokens.clone());
            }
        }
        // whisper keeps at most half its text context of prompt, from the end.
        let limit = (self.ctx.n_text_ctx() / 2).max(1) as usize;
        let mut tokens = self
            .ctx
            .tokenize(prompt, prompt.len() + 16)
            .map_err(|e| Error::InvalidArgument(format!("prompt: {e}")))?;
        if tokens.len() > limit {
            tokens.drain(..tokens.len() - limit);
        }
        let tokens = Arc::new(tokens);
        *cache = Some((prompt.to_string(), tokens.clone()));
        Ok(tokens)
    }
}

fn threads(configured: usize) -> usize {
    if configured > 0 {
        return configured;
    }
    std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(4)
}

/// Whether a GGML whisper model stores its weights quantized: the header's
/// `ftype` is 0 for f32, 1 for f16, more for the quantized types (plus 1000
/// per quantization version). A file that does not read as a GGML model
/// counts as not quantized; loading it reports the problem.
fn quantized_weights(path: &Path) -> bool {
    let mut header = [0u8; 48];
    let read = std::fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut header));
    if read.is_err() {
        return false;
    }
    let word = |i: usize| u32::from_le_bytes(header[i * 4..i * 4 + 4].try_into().unwrap());
    // "ggml", n_vocab … n_mels (10 numbers), ftype.
    word(0) == 0x6767_6d6c && word(11) % 1000 > 1
}

/// CPU in place of a GPU that cannot hold the model: whisper.cpp would
/// abort the process on the failed allocation instead of reporting it.
fn low_gpu_memory(config: &EngineConfig) -> Option<Acceleration> {
    use crate::hardware::{gpu_bytes_needed, gpu_memory_short, MIB};
    let needed = gpu_bytes_needed(std::fs::metadata(&config.model).ok()?.len());
    let free = gpu_memory_short(config.gpu_device, needed)?;
    Some(Acceleration::LowGpuMemory {
        free_mib: free / MIB,
        needed_mib: needed / MIB,
    })
}

/// A whisper.cpp context and its inference state, with the backend the
/// state chose.
fn load_whisper(
    model: &str,
    use_gpu: bool,
    gpu_device: i32,
) -> std::result::Result<(WhisperContext, WhisperState, Acceleration), String> {
    let mut params = WhisperContextParameters::default();
    params.use_gpu(use_gpu).gpu_device(gpu_device);
    let ctx = WhisperContext::new_with_params(model, params).map_err(|e| e.to_string())?;
    let (state, observed) = observe_state(|| ctx.create_state());
    let state = state.map_err(|e| e.to_string())?;
    Ok((ctx, state, observed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantized_weights_are_told_by_the_header() {
        let dir = std::env::temp_dir().join(format!("hk-ftype-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let model = |name: &str, magic: u32, ftype: u32| {
            // ggml-tiny.bin's hyperparameters.
            let mut bytes = magic.to_le_bytes().to_vec();
            for n in [51865u32, 1500, 384, 6, 4, 448, 384, 6, 4, 80, ftype] {
                bytes.extend(n.to_le_bytes());
            }
            bytes.extend([0u8; 16]);
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        const GGML: u32 = 0x6767_6d6c;
        assert!(!quantized_weights(&model("f32.bin", GGML, 0)));
        assert!(!quantized_weights(&model("f16.bin", GGML, 1)));
        // q5_0 as quantize writes it (quantization version 2).
        assert!(quantized_weights(&model("q5_0.bin", GGML, 2008)));
        assert!(quantized_weights(&model("q8_0.bin", GGML, 7)));
        assert!(!quantized_weights(&model("other.bin", 0x4655_4747, 8)));
        assert!(!quantized_weights(&dir.join("missing.bin")));
        std::fs::write(dir.join("short.bin"), b"ggml").unwrap();
        assert!(!quantized_weights(&dir.join("short.bin")));
        std::fs::remove_dir_all(&dir).ok();
    }
}
