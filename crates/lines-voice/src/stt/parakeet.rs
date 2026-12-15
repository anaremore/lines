//! NVIDIA Parakeet TDT 0.6B v3 (INT8 ONNX export) on the CPU.
//!
//! Three graphs: `nemo128.onnx` turns 16 kHz samples into 128 log-mel features, the encoder turns
//! them into one vector per 80 ms frame, and the decoder-joint network runs greedily over the
//! frames as a Token-and-Duration Transducer: each step yields a token (or blank) and how many
//! frames to skip.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

use ort::{
    session::{Session, builder::GraphOptimizationLevel},
    value::{Tensor, TensorRef, ValueType},
};
use zeroize::Zeroizing;

use super::VoiceEngine;
use crate::{
    VoiceError, VoiceResult,
    layout::{STT_FILES, VoiceLayout},
};

/// CPU threads per graph, at most.
pub const INTRA_OP_THREADS: usize = 6;
/// Tokens emitted on one frame, at most, before the decoder moves on.
const MAX_TOKENS_PER_STEP: usize = 10;
/// Vocabulary entries accepted, at most.
const MAX_VOCAB: usize = 65_536;
/// Shortest input passed to the model (a quarter second); shorter input is padded with silence.
const MIN_SAMPLES: usize = 4_000;

/// The ONNX Runtime library this process loaded, once one has loaded.
static RUNTIME: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Loads ONNX Runtime from `dylib`, once per process. Once a library has loaded, later calls
/// succeed at once (a process can only ever load one runtime library). A failure is not
/// remembered: a call made before the voice pack was installed fails, and the next call, after
/// the install, loads the library without a restart.
pub fn init_runtime(dylib: &Path) -> VoiceResult<()> {
    let mut loaded = RUNTIME.lock().unwrap_or_else(PoisonError::into_inner);
    if loaded.is_some() {
        return Ok(());
    }
    let Some(path) = dylib.to_str() else {
        return Err(VoiceError::Runtime(
            "the runtime library path is not UTF-8".to_owned(),
        ));
    };
    if !std::fs::symlink_metadata(dylib).is_ok_and(|meta| meta.is_file()) {
        return Err(VoiceError::Runtime(
            "the runtime library is missing".to_owned(),
        ));
    }
    // ort panics if the library cannot be loaded; keep that inside this crate.
    match catch_unwind(AssertUnwindSafe(|| {
        ort::init_from(path).with_name("lines-voice").commit()
    })) {
        Ok(Ok(_)) => {
            *loaded = Some(dylib.to_path_buf());
            Ok(())
        }
        Ok(Err(err)) => Err(VoiceError::Runtime(err.to_string())),
        Err(_) => Err(VoiceError::Runtime(
            "the runtime library could not be loaded".to_owned(),
        )),
    }
}

fn build_session(model: &Path) -> VoiceResult<Session> {
    let runtime = |err: ort::Error| VoiceError::Runtime(err.to_string());
    let threads = std::thread::available_parallelism()
        .map_or(INTRA_OP_THREADS, |n| n.get().clamp(1, INTRA_OP_THREADS));
    catch_unwind(AssertUnwindSafe(|| {
        Session::builder()
            .map_err(runtime)?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(runtime)?
            .with_intra_threads(threads)
            .map_err(runtime)?
            .with_inter_threads(1)
            .map_err(runtime)?
            .commit_from_file(model)
            .map_err(runtime)
    }))
    .map_err(|_| VoiceError::Runtime("building a session panicked".to_owned()))?
}

/// Parakeet TDT 0.6B v3 speech-to-text.
pub struct ParakeetStt {
    preprocessor: Session,
    encoder: Session,
    decoder: Session,
    vocab: Vec<String>,
    blank: usize,
    /// Shapes of the decoder's two LSTM states, batch 1.
    state_shapes: [Vec<i64>; 2],
}

impl ParakeetStt {
    /// Loads ONNX Runtime from `<voice_dir>/lib/` (once per process) and the three graphs from
    /// `<voice_dir>/stt/`. Takes a few seconds: call it off the UI thread
    /// ([`super::VoiceWorker`]).
    pub fn load(layout: &VoiceLayout) -> VoiceResult<Self> {
        if !layout.has_stt() {
            return Err(VoiceError::Missing("the Parakeet model files".to_owned()));
        }
        if !layout.has_runtime() {
            return Err(VoiceError::Missing("the ONNX Runtime library".to_owned()));
        }
        init_runtime(&layout.ort_dylib())?;
        let dir = layout.stt_dir();
        let vocab_text = std::fs::read_to_string(dir.join(STT_FILES[3]))?;
        let (vocab, blank) = parse_vocab(&vocab_text)?;
        let preprocessor = build_session(&dir.join(STT_FILES[0]))?;
        let encoder = build_session(&dir.join(STT_FILES[1]))?;
        let decoder = build_session(&dir.join(STT_FILES[2]))?;
        let state_shape = |name: &str| -> VoiceResult<Vec<i64>> {
            let missing = || VoiceError::Missing(format!("decoder input {name}"));
            let input = decoder
                .inputs
                .iter()
                .find(|input| input.name == name)
                .ok_or_else(missing)?;
            let ValueType::Tensor { shape, .. } = &input.input_type else {
                return Err(missing());
            };
            // The batch dimension is dynamic (-1); it is 1 here.
            Ok(shape.iter().map(|d| if *d < 0 { 1 } else { *d }).collect())
        };
        let state_shapes = [
            state_shape("input_states_1")?,
            state_shape("input_states_2")?,
        ];
        Ok(Self {
            preprocessor,
            encoder,
            decoder,
            vocab,
            blank,
            state_shapes,
        })
    }

    fn features(&mut self, pcm: &[f32]) -> VoiceResult<(Vec<f32>, [usize; 3], i64)> {
        let len = i64::try_from(pcm.len()).map_err(VoiceError::transcription)?;
        let outputs = self
            .preprocessor
            .run(ort::inputs![
                "waveforms" => TensorRef::from_array_view(([1, len], pcm)).map_err(VoiceError::transcription)?,
                "waveforms_lens" => TensorRef::from_array_view(([1_i64], [len].as_slice())).map_err(VoiceError::transcription)?,
            ])
            .map_err(VoiceError::transcription)?;
        let (shape, data) = outputs["features"]
            .try_extract_tensor::<f32>()
            .map_err(VoiceError::transcription)?;
        let dims = dims3(shape)?;
        let (_, lens) = outputs["features_lens"]
            .try_extract_tensor::<i64>()
            .map_err(VoiceError::transcription)?;
        let features_len = *lens
            .first()
            .ok_or_else(|| VoiceError::transcription("no feature length"))?;
        Ok((data.to_vec(), dims, features_len))
    }

    fn encode(
        &mut self,
        features: &[f32],
        dims: [usize; 3],
        features_len: i64,
    ) -> VoiceResult<(Vec<f32>, usize, usize)> {
        let shape = dims.map(|d| d as i64);
        let outputs = self
            .encoder
            .run(ort::inputs![
                "audio_signal" => TensorRef::from_array_view((shape, features)).map_err(VoiceError::transcription)?,
                "length" => TensorRef::from_array_view(([1_i64], [features_len].as_slice())).map_err(VoiceError::transcription)?,
            ])
            .map_err(VoiceError::transcription)?;
        let (shape, data) = outputs["outputs"]
            .try_extract_tensor::<f32>()
            .map_err(VoiceError::transcription)?;
        // [1, D, T]
        let [batch, dim, frames] = dims3(shape)?;
        if batch != 1 || dim.checked_mul(frames).is_none_or(|n| n > data.len()) {
            return Err(VoiceError::transcription(format!(
                "unexpected encoder output shape [{batch}, {dim}, {frames}] for {} values",
                data.len()
            )));
        }
        let (_, lens) = outputs["encoded_lengths"]
            .try_extract_tensor::<i64>()
            .map_err(VoiceError::transcription)?;
        let valid = lens
            .first()
            .and_then(|len| usize::try_from(*len).ok())
            .unwrap_or(frames)
            .min(frames);
        // Frame-major, so each step reads one contiguous vector.
        let mut by_frame = vec![0.0_f32; dim * valid];
        for d in 0..dim {
            for f in 0..valid {
                by_frame[f * dim + d] = data[d * frames + f];
            }
        }
        Ok((by_frame, dim, valid))
    }

    /// One decoder-joint step: `(token, duration, new states)`.
    fn step(
        &mut self,
        frame: &[f32],
        prev_token: i32,
        states: &[Vec<f32>; 2],
    ) -> VoiceResult<(usize, usize, [Vec<f32>; 2])> {
        let dim = i64::try_from(frame.len()).map_err(VoiceError::transcription)?;
        let outputs = self
            .decoder
            .run(ort::inputs![
                "encoder_outputs" => TensorRef::from_array_view(([1, dim, 1], frame)).map_err(VoiceError::transcription)?,
                "targets" => Tensor::from_array(([1_i64, 1], vec![prev_token])).map_err(VoiceError::transcription)?,
                "target_length" => Tensor::from_array(([1_i64], vec![1_i32])).map_err(VoiceError::transcription)?,
                "input_states_1" => TensorRef::from_array_view((self.state_shapes[0].clone(), states[0].as_slice())).map_err(VoiceError::transcription)?,
                "input_states_2" => TensorRef::from_array_view((self.state_shapes[1].clone(), states[1].as_slice())).map_err(VoiceError::transcription)?,
            ])
            .map_err(VoiceError::transcription)?;
        let (_, logits) = outputs["outputs"]
            .try_extract_tensor::<f32>()
            .map_err(VoiceError::transcription)?;
        let vocab_size = self.vocab.len();
        if logits.len() <= vocab_size {
            return Err(VoiceError::transcription(
                "the joint network has no durations",
            ));
        }
        let token = argmax(&logits[..vocab_size]);
        let duration = argmax(&logits[vocab_size..]);
        let next = |name: &str| -> VoiceResult<Vec<f32>> {
            Ok(outputs[name]
                .try_extract_tensor::<f32>()
                .map_err(VoiceError::transcription)?
                .1
                .to_vec())
        };
        Ok((
            token,
            duration,
            [next("output_states_1")?, next("output_states_2")?],
        ))
    }

    fn run(&mut self, pcm_16k: &[f32]) -> VoiceResult<String> {
        let padded;
        let pcm = if pcm_16k.len() < MIN_SAMPLES {
            let mut short = Zeroizing::new(vec![0.0_f32; MIN_SAMPLES]);
            short[..pcm_16k.len()].copy_from_slice(pcm_16k);
            padded = short;
            padded.as_slice()
        } else {
            pcm_16k
        };
        let (features, dims, features_len) = self.features(pcm)?;
        let features = Zeroizing::new(features);
        let (frames, dim, count) = self.encode(&features, dims, features_len)?;
        drop(features);
        let frames = Zeroizing::new(frames);
        let state_len = |shape: &[i64]| usize::try_from(shape.iter().product::<i64>()).unwrap_or(0);
        let mut states = [
            vec![0.0_f32; state_len(&self.state_shapes[0])],
            vec![0.0_f32; state_len(&self.state_shapes[1])],
        ];
        let blank = self.blank;
        let mut tokens: Vec<usize> = Vec::new();
        let mut t = 0;
        let mut emitted = 0;
        while t < count {
            let prev = i32::try_from(tokens.last().copied().unwrap_or(blank))
                .map_err(VoiceError::transcription)?;
            let frame = &frames[t * dim..(t + 1) * dim];
            let (token, duration, next_states) = self.step(frame, prev, &states)?;
            if token != blank {
                states = next_states;
                tokens.push(token);
                emitted += 1;
            }
            if duration > 0 {
                t += duration;
                emitted = 0;
            } else if token == blank || emitted == MAX_TOKENS_PER_STEP {
                t += 1;
                emitted = 0;
            }
        }
        Ok(decode_tokens(&self.vocab, &tokens))
    }
}

impl VoiceEngine for ParakeetStt {
    fn name(&self) -> &str {
        "parakeet"
    }

    fn transcribe(&mut self, pcm_16k: &[f32]) -> VoiceResult<String> {
        if pcm_16k.iter().any(|s| !s.is_finite()) {
            return Err(VoiceError::transcription("non-finite audio sample"));
        }
        catch_unwind(AssertUnwindSafe(|| self.run(pcm_16k)))
            .map_err(|_| VoiceError::transcription("inference panicked"))?
    }
}

fn dims3(shape: &[i64]) -> VoiceResult<[usize; 3]> {
    match shape {
        [a, b, c] => Ok([*a, *b, *c].map(|d| usize::try_from(d).unwrap_or(0))),
        _ => Err(VoiceError::transcription("unexpected tensor rank")),
    }
}

fn argmax(values: &[f32]) -> usize {
    values
        .iter()
        .enumerate()
        .fold((0, f32::NEG_INFINITY), |best, (i, v)| {
            if *v > best.1 { (i, *v) } else { best }
        })
        .0
}

/// Reads `vocab.txt` (`<piece> <id>` per line, ids `0..n`). Returns the pieces and the id of
/// `<blk>`, the blank.
pub fn parse_vocab(text: &str) -> VoiceResult<(Vec<String>, usize)> {
    let bad = |what: &str| VoiceError::Missing(format!("a valid vocab.txt ({what})"));
    let mut vocab: Vec<Option<String>> = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (piece, id) = line.rsplit_once(' ').ok_or_else(|| bad("malformed line"))?;
        let id: usize = id.trim().parse().map_err(|_| bad("malformed id"))?;
        if id >= MAX_VOCAB {
            return Err(bad("too large"));
        }
        if vocab.len() <= id {
            vocab.resize(id + 1, None);
        }
        vocab[id] = Some(piece.to_owned());
    }
    let vocab: Vec<String> = vocab
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| bad("gaps"))?;
    let blank = vocab
        .iter()
        .position(|piece| piece == "<blk>")
        .ok_or_else(|| bad("no <blk>"))?;
    Ok((vocab, blank))
}

/// Joins SentencePiece pieces: `▁` starts a word; special `<…>` tokens are dropped.
#[must_use]
pub fn decode_tokens(vocab: &[String], tokens: &[usize]) -> String {
    let mut text = String::new();
    for piece in tokens.iter().filter_map(|t| vocab.get(*t)) {
        if piece.starts_with('<') && piece.ends_with('>') {
            continue;
        }
        text.push_str(&piece.replace('\u{2581}', " "));
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_vocabulary_parses_and_finds_the_blank() {
        let text = "<unk> 0\n\u{2581}buy 1\n\u{2581}ten 2\n\u{2581}M 3\nES 4\n. 5\n<blk> 6\n";
        let (vocab, blank) = parse_vocab(text).expect("vocab");
        assert_eq!(vocab.len(), 7);
        assert_eq!(blank, 6);
        assert_eq!(
            decode_tokens(&vocab, &[1, 2, 3, 4, 5, 0, 6, 99]),
            "buy ten MES."
        );
        assert_eq!(decode_tokens(&vocab, &[]), "");
        assert!(parse_vocab("a 0\nb 2\n<blk> 3\n").is_err(), "gap");
        assert!(parse_vocab("a 0\n").is_err(), "no blank");
        assert!(parse_vocab("a x\n").is_err(), "not a number");
        assert!(parse_vocab("a 999999\n").is_err(), "too large");
        assert!(parse_vocab("nospace\n").is_err(), "malformed");
    }

    #[test]
    fn argmax_picks_the_first_largest_and_skips_nan() {
        assert_eq!(argmax(&[0.1, 0.9, 0.9, -1.0]), 1);
        assert_eq!(argmax(&[f32::NAN, 0.5]), 1);
        assert_eq!(argmax(&[]), 0);
    }

    #[test]
    fn dims_need_rank_three() {
        assert_eq!(dims3(&[1, 128, 50]).expect("rank 3"), [1, 128, 50]);
        assert!(dims3(&[1, 2]).is_err());
    }

    #[test]
    fn loading_an_incomplete_pack_is_a_clean_error() {
        let dir = tempfile::tempdir().expect("dir");
        assert!(matches!(
            ParakeetStt::load(&VoiceLayout::new(dir.path())),
            Err(VoiceError::Missing(_))
        ));
    }

    /// Runs Parakeet on this machine's voice pack, if one is installed. Run with `--ignored`.
    #[test]
    #[ignore = "needs a local Parakeet voice pack (LINES_VOICE_DIR or an installed one)"]
    fn local_parakeet_smoke() {
        let Some(dir) = crate::discover_voice_dir(None) else {
            eprintln!("no local voice pack found; skipping");
            return;
        };
        let mut engine = ParakeetStt::load(&VoiceLayout::new(&dir)).expect("load");
        // Silence, then a tone: neither is speech, both must run cleanly.
        let silence = vec![0.0_f32; 16_000];
        let text = engine.transcribe(&silence).expect("silence");
        assert!(text.len() < 64, "{text:?}");
        let tone: Vec<f32> = (0..24_000)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin() * 0.2)
            .collect();
        engine.transcribe(&tone).expect("tone");
        engine
            .transcribe(&[0.1; 100])
            .expect("shorter than the minimum is padded");
        assert!(engine.transcribe(&[f32::NAN; 10]).is_err());
        assert_eq!(engine.name(), "parakeet");
        // Optional: a 16 kHz mono PCM16 WAV of a spoken command, end to end through the tidier.
        if let Some(wav) = std::env::var_os("LINES_VOICE_SMOKE_WAV") {
            let bytes = std::fs::read(wav).expect("read the smoke WAV");
            let data = bytes
                .windows(4)
                .position(|w| w == b"data")
                .expect("a data chunk")
                + 8;
            let pcm = crate::ptt::pcm16_le_to_f32(&bytes[data..]);
            let raw = engine.transcribe(&pcm).expect("speech");
            let command = crate::tidy_trading_command(&raw);
            eprintln!("raw: {raw:?}\ncommand: {command:?}");
            assert!(!raw.is_empty());
        }
    }
}
