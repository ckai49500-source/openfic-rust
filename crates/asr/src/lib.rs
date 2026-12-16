//! OpenFic 本地 ASR 外壳（Phase 3）：sherpa-onnx SenseVoice，与主仓 Python worker 逐段等价。
//!
//! 复刻规则（主仓 app/asr/worker.py）：
//!
//! - VAD 参数 min_silence=0.4 / min_speech=0.1 / max_speech=25，sample_rate=16000，num_threads=2；
//! - 按 512 采样直喂 VAD，每帧后 drain；首段回补 segment.start 前 3200 采样（还原冷启动迟检）；
//! - 每段离线识别后 strip，空段丢弃，最终以空格拼接。
//!
//! 识别器与 VAD 每次调用新建（与主仓「一次录音一进程」的隔离语义一致），音频只在内存中。

use std::path::Path;

use sha2::{Digest, Sha256};
use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, OfflineSenseVoiceModelConfig, SileroVadModelConfig,
    VadModelConfig, VoiceActivityDetector,
};
use thiserror::Error;

pub const SAMPLE_RATE: i32 = 16000;
pub const WINDOW_SIZE: usize = 512;
pub const FIRST_SEGMENT_PAD: usize = 3200;
pub const SUPPORTED_LANGUAGES: &[&str] = &["auto", "zh", "en", "ja", "ko", "yue"];

#[derive(Debug, Error)]
pub enum AsrError {
    #[error("unsupported language: {0}")]
    UnsupportedLanguage(String),
    #[error("model files not ready: model={model_exists} tokens={tokens_exists} vad={vad_exists}")]
    ModelsNotReady {
        model_exists: bool,
        tokens_exists: bool,
        vad_exists: bool,
    },
    #[error("create recognizer failed")]
    RecognizerCreate,
    #[error("create VAD failed")]
    VadCreate,
    #[error("decode failed")]
    Decode,
}

#[derive(Debug, Clone)]
pub struct AsrConfig {
    pub model_path: String,
    pub tokens_path: String,
    pub vad_path: String,
    pub language: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranscribeOutcome {
    pub text: String,
    pub segments: usize,
    /// 每段 strip 后文本的 sha256 十六进制（与段序一一对应；空段已丢弃不计）。
    pub segment_sha256: Vec<String>,
}

fn configure_silero(vad_path: &str) -> SileroVadModelConfig {
    // Python worker 不设 threshold/window_size，靠 sherpa 默认 0.5/512；Rust Default 为零值，须显式对齐。
    SileroVadModelConfig {
        model: Some(vad_path.to_string()),
        threshold: 0.5,
        min_silence_duration: 0.4,
        min_speech_duration: 0.1,
        window_size: 512,
        max_speech_duration: 25.0,
    }
}

fn create_recognizer(config: &AsrConfig) -> Result<OfflineRecognizer, AsrError> {
    let model_config = openfic_asr_model_config(config);
    let recognizer_config = OfflineRecognizerConfig {
        model_config,
        ..Default::default()
    };
    OfflineRecognizer::create(&recognizer_config).ok_or(AsrError::RecognizerCreate)
}

fn openfic_asr_model_config(config: &AsrConfig) -> sherpa_onnx::OfflineModelConfig {
    // 结构体更新语法构造，避免 clippy::field_reassign_with_default 在 CI -D warnings 下失败。
    // 注：OfflineModelConfig 的其余字段（feat_config 等）保持 crate 默认，与 Python worker 默认一致面已核对（sample_rate 由流采样率决定）。
    sherpa_onnx::OfflineModelConfig {
        sense_voice: OfflineSenseVoiceModelConfig {
            model: Some(config.model_path.clone()),
            language: Some(config.language.clone()),
            use_itn: true,
        },
        tokens: Some(config.tokens_path.clone()),
        provider: Some("cpu".to_string()),
        num_threads: 2,
        ..Default::default()
    }
}

fn create_detector(config: &AsrConfig) -> Result<VoiceActivityDetector, AsrError> {
    let vad_config = VadModelConfig {
        silero_vad: configure_silero(&config.vad_path),
        ten_vad: Default::default(),
        sample_rate: SAMPLE_RATE,
        num_threads: 2,
        provider: Some("cpu".to_string()),
        debug: false,
    };
    VoiceActivityDetector::create(&vad_config, 30.0).ok_or(AsrError::VadCreate)
}

fn drain(
    detector: &mut VoiceActivityDetector,
    recognizer: &OfflineRecognizer,
    samples: &[f32],
    first: &mut bool,
    texts: &mut Vec<String>,
) -> Result<(), AsrError> {
    while let Some(segment) = detector.front() {
        let mut speech: Vec<f32> = segment.samples().to_vec();
        let start = segment.start().max(0) as usize;
        if *first {
            *first = false;
            let from = start.saturating_sub(FIRST_SEGMENT_PAD);
            let mut padded = samples[from..start.min(samples.len())].to_vec();
            padded.extend_from_slice(&speech);
            speech = padded;
        }
        let stream = recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE, &speech);
        recognizer.decode(&stream);
        let text = stream
            .get_result()
            .map(|result| result.text.trim().to_string())
            .unwrap_or_default();
        if !text.is_empty() {
            texts.push(text);
        }
        detector.pop();
    }
    Ok(())
}

/// 与主仓 worker.sensevoice 等价的转写（samples 为 f32、[-1, 1]，16 kHz）。
pub fn transcribe_samples(
    config: &AsrConfig,
    samples: &[f32],
) -> Result<TranscribeOutcome, AsrError> {
    if !SUPPORTED_LANGUAGES.contains(&config.language.as_str()) {
        return Err(AsrError::UnsupportedLanguage(config.language.clone()));
    }
    let status = model_status(config);
    if !status.ready {
        return Err(AsrError::ModelsNotReady {
            model_exists: status.model_exists,
            tokens_exists: status.tokens_exists,
            vad_exists: status.vad_exists,
        });
    }
    let recognizer = create_recognizer(config)?;
    let mut detector = create_detector(config)?;
    let mut texts = Vec::new();
    let mut first = true;
    for chunk in samples.chunks(WINDOW_SIZE) {
        detector.accept_waveform(chunk);
        drain(&mut detector, &recognizer, samples, &mut first, &mut texts)?;
    }
    detector.flush();
    drain(&mut detector, &recognizer, samples, &mut first, &mut texts)?;
    let segments = texts.len();
    let segment_sha256 = texts
        .iter()
        .map(|text| hex(&Sha256::digest(text.as_bytes())))
        .collect();
    Ok(TranscribeOutcome {
        text: texts.join(" "),
        segments,
        segment_sha256,
    })
}

/// s16le 采样入口（与主仓 int16/32768 的换算一致）。
pub fn transcribe_pcm(config: &AsrConfig, samples: &[i16]) -> Result<TranscribeOutcome, AsrError> {
    let floats: Vec<f32> = samples.iter().map(|v| *v as f32 / 32768.0).collect();
    transcribe_samples(config, &floats)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelStatus {
    pub ready: bool,
    pub model_exists: bool,
    pub tokens_exists: bool,
    pub vad_exists: bool,
    pub version: String,
}

fn file_nonempty(path: &str) -> bool {
    Path::new(path)
        .metadata()
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

fn hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

pub fn model_status(config: &AsrConfig) -> ModelStatus {
    let model_exists = file_nonempty(&config.model_path);
    let tokens_exists = file_nonempty(&config.tokens_path);
    let vad_exists = file_nonempty(&config.vad_path);
    ModelStatus {
        ready: model_exists && tokens_exists && vad_exists,
        model_exists,
        tokens_exists,
        vad_exists,
        version: sherpa_onnx::version().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_whitelist_matches_main_repo() {
        assert_eq!(
            SUPPORTED_LANGUAGES,
            &["auto", "zh", "en", "ja", "ko", "yue"]
        );
        let config = AsrConfig {
            model_path: "m".into(),
            tokens_path: "t".into(),
            vad_path: "v".into(),
            language: "fr".into(),
        };
        match transcribe_samples(&config, &[0.0; 512]) {
            Err(AsrError::UnsupportedLanguage(lang)) => assert_eq!(lang, "fr"),
            other => panic!("expected UnsupportedLanguage, got {other:?}"),
        }
    }

    #[test]
    fn segment_sha256_is_full_hash_of_stripped_text() {
        // 逐段哈希口径：对 strip 后 UTF-8 字节做 sha256 十六进制（与 Python hashlib.sha256(text.encode()).hexdigest() 一致）。
        let digest = Sha256::digest("你好".as_bytes());
        let value = hex(&digest);
        assert_eq!(value.len(), 64);
        assert!(value
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn missing_models_are_reported_before_create() {
        let config = AsrConfig {
            model_path: "/definitely-missing-openfic-asr/model.onnx".into(),
            tokens_path: "/definitely-missing-openfic-asr/tokens.txt".into(),
            vad_path: "/definitely-missing-openfic-asr/vad.onnx".into(),
            language: "auto".into(),
        };
        let status = model_status(&config);
        assert!(!status.ready);
        assert!(!status.model_exists && !status.tokens_exists && !status.vad_exists);
        assert!(!status.version.is_empty());
    }
}
