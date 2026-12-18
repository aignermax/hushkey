//! Where a long push-to-talk recording may be cut while the key is still
//! held, so the finished part can be transcribed (and fixed) before the key
//! is released. Only the level of the audio is used: the cut must work with
//! every [`crate::Transcriber`], a remote one included, which has no VAD here.

use crate::audio::{rms, SAMPLE_RATE};

/// 20 ms frames.
const FRAME: usize = SAMPLE_RATE as usize / 50;
/// Below this level everywhere, the whole stretch counts as a pause.
const QUIET: f32 = 0.002;
/// A cut in an ongoing pause stays this far from the recording's end, in
/// case speech is just starting again.
const END_MARGIN: usize = SAMPLE_RATE as usize / 4;

#[derive(Clone, Copy, Debug)]
pub(crate) struct CutRules {
    /// No cut closer than this to the start: whisper needs some context.
    pub min_chunk: usize,
    /// The shortest quiet stretch that counts as a pause.
    pub min_pause: usize,
    /// From this length on, cut at the quietest place when no pause is found.
    pub force: usize,
}

impl CutRules {
    pub(crate) fn seconds(min_chunk: f32, min_pause: f32, force: f32) -> Self {
        let s = |seconds: f32| (seconds * SAMPLE_RATE as f32) as usize;
        CutRules {
            min_chunk: s(min_chunk),
            min_pause: s(min_pause),
            force: s(force),
        }
    }
}

/// Whether `audio` is silence throughout: no 20 ms of it reaches the level
/// below which [`find_cut`] counts everything as a pause.
pub(crate) fn is_quiet(audio: &[f32]) -> bool {
    audio.chunks(FRAME).all(|frame| rms(frame) < QUIET)
}

/// A sample index in `audio` where it may be cut: in the latest pause that
/// leaves at least `min_chunk` before it, else (from `force` on) in the
/// quietest place. `None` means not yet.
pub(crate) fn find_cut(audio: &[f32], rules: CutRules) -> Option<usize> {
    let levels: Vec<f32> = audio.chunks_exact(FRAME).map(rms).collect();
    let n = levels.len();
    if n == 0 {
        return None;
    }
    let mut sorted = levels.clone();
    sorted.sort_by(f32::total_cmp);
    let floor = sorted[n / 20];
    let peak = sorted[n * 9 / 10];
    // Without clear contrast between speech and background (a steady
    // noise, or speech without breaks), level alone cannot tell a pause.
    let threshold = if peak < QUIET {
        Some(f32::INFINITY)
    } else if peak >= 2.0 * floor {
        Some(floor + 0.1 * (peak - floor))
    } else {
        None
    };
    if let Some(threshold) = threshold {
        let min_frames = rules.min_pause.div_ceil(FRAME).max(1);
        let mut best = None;
        let mut start = None;
        // One frame past the end closes a pause that lasts to it.
        let frames = levels.iter().map(|&l| l < threshold).chain([false]);
        for (i, quiet) in frames.enumerate() {
            match (quiet, start) {
                (true, None) => start = Some(i),
                (false, Some(s)) => {
                    start = None;
                    if i - s < min_frames {
                        continue;
                    }
                    let cut = if i == n {
                        (i * FRAME).saturating_sub(END_MARGIN)
                    } else {
                        (s + i) / 2 * FRAME
                    };
                    if cut >= rules.min_chunk {
                        best = Some(cut);
                    }
                }
                _ => {}
            }
        }
        if best.is_some() {
            return best;
        }
    }
    if audio.len() < rules.force {
        return None;
    }
    // Speech without a pause: the quietest 300 ms, at least a second
    // before the end so the word being spoken is not the one cut.
    let window = 15;
    let first = rules.min_chunk / FRAME;
    let last = n.checked_sub(SAMPLE_RATE as usize / FRAME + window)?;
    (first..=last)
        .map(|i| (i, levels[i..i + window].iter().sum::<f32>()))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| (i + window / 2) * FRAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: usize = SAMPLE_RATE as usize;

    fn speech(seconds: f32) -> Vec<f32> {
        (0..(seconds * SR as f32) as usize)
            .map(|i| (i as f32 * 0.05).sin() * 0.2)
            .collect()
    }

    fn silence(seconds: f32, level: f32) -> Vec<f32> {
        (0..(seconds * SR as f32) as usize)
            .map(|i| if i % 2 == 0 { level } else { -level })
            .collect()
    }

    fn rules() -> CutRules {
        CutRules::seconds(3.0, 0.5, 20.0)
    }

    #[test]
    fn cuts_in_the_middle_of_the_latest_pause() {
        let mut audio = speech(4.0);
        audio.extend(silence(0.6, 0.001));
        audio.extend(speech(3.0));
        audio.extend(silence(0.8, 0.001));
        audio.extend(speech(2.0));
        let cut = find_cut(&audio, rules()).unwrap();
        let middle = ((7.6 + 0.4) * SR as f32) as usize;
        assert!(cut.abs_diff(middle) <= FRAME, "{cut} vs {middle}");
    }

    #[test]
    fn a_short_breath_is_not_a_pause() {
        let mut audio = speech(5.0);
        audio.extend(silence(0.3, 0.001));
        audio.extend(speech(5.0));
        assert_eq!(find_cut(&audio, rules()), None);
    }

    #[test]
    fn a_pause_too_close_to_the_start_is_left() {
        let mut audio = speech(1.0);
        audio.extend(silence(1.0, 0.001));
        audio.extend(speech(8.0));
        assert_eq!(find_cut(&audio, rules()), None);
    }

    #[test]
    fn an_ongoing_pause_is_cut_short_of_the_end() {
        let mut audio = speech(6.0);
        audio.extend(silence(1.0, 0.001));
        let cut = find_cut(&audio, rules()).unwrap();
        assert_eq!(cut, audio.len() / FRAME * FRAME - END_MARGIN);
    }

    #[test]
    fn steady_background_noise_does_not_hide_pauses() {
        let noise = 0.02;
        let mut audio: Vec<f32> = speech(4.0).iter().map(|s| s + noise).collect();
        audio.extend(silence(0.7, noise));
        audio.extend(speech(4.0).iter().map(|s| s + noise));
        let cut = find_cut(&audio, rules()).unwrap();
        let middle = ((4.0 + 0.35) * SR as f32) as usize;
        assert!(cut.abs_diff(middle) <= FRAME, "{cut} vs {middle}");
    }

    #[test]
    fn long_silence_is_cut_almost_whole() {
        let audio = silence(10.0, 0.0005);
        let cut = find_cut(&audio, rules()).unwrap();
        assert_eq!(cut, audio.len() - END_MARGIN);
    }

    #[test]
    fn speech_without_a_pause_waits_then_cuts_at_the_quietest_place() {
        let mut audio = speech(19.0);
        assert_eq!(find_cut(&audio, rules()), None);
        // A dip that is too short to be a pause, then more speech.
        let dip = 12 * SR;
        for s in &mut audio[dip..dip + SR / 5] {
            *s *= 0.3;
        }
        audio.extend(speech(3.0));
        let cut = find_cut(&audio, rules()).unwrap();
        assert!(cut.abs_diff(dip + SR / 10) <= 8 * FRAME, "{cut} vs {dip}");
    }
}
