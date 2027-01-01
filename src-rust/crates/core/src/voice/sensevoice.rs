//! Local push-to-talk transcription on the recorder's dedicated thread.
//! Setting the directory is an explicit choice to keep audio on this machine.

use std::path::Path;

pub(super) fn transcribe(
    dir: Option<&Path>,
    samples: &[f32],
    sample_rate: u32,
) -> anyhow::Result<Option<String>> {
    let Some(dir) = dir else {
        return Ok(None);
    };
    anyhow::ensure!(
        !dir.as_os_str().is_empty(),
        "Set CLAURST_SENSEVOICE_DIR to a local SenseVoice model directory"
    );
    decode(dir, samples, sample_rate).map(Some)
}

#[cfg(not(feature = "sensevoice"))]
fn decode(_: &Path, _: &[f32], _: u32) -> anyhow::Result<String> {
    anyhow::bail!("Local dictation requires a build with --features sensevoice")
}

#[cfg(feature = "sensevoice")]
fn decode(dir: &Path, samples: &[f32], sample_rate: u32) -> anyhow::Result<String> {
    use anyhow::Context;
    use once_cell::sync::OnceCell;
    use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig};
    use std::path::PathBuf;

    // Share weights across recordings. Each utterance gets its own stream.
    static MODEL: OnceCell<(PathBuf, OfflineRecognizer)> = OnceCell::new();
    let (path, recognizer) = MODEL.get_or_try_init(|| -> anyhow::Result<_> {
        let file = |name: &str| -> anyhow::Result<String> {
            let path = dir.join(name);
            anyhow::ensure!(path.is_file(), "Missing SenseVoice file {}", path.display());
            Ok(path
                .to_str()
                .context("SenseVoice requires UTF-8 paths")?
                .to_owned())
        };
        let mut cfg = OfflineRecognizerConfig::default();
        cfg.model_config.sense_voice.model = Some(file("model.int8.onnx")?);
        cfg.model_config.tokens = Some(file("tokens.txt")?);
        cfg.model_config.sense_voice.language = Some("auto".into());
        cfg.model_config.sense_voice.use_itn = true;
        cfg.model_config.num_threads = 2;
        cfg.model_config.provider = Some("cpu".into());
        let recognizer = OfflineRecognizer::create(&cfg).context("Could not load SenseVoice")?;
        Ok((dir.to_owned(), recognizer))
    })?;
    anyhow::ensure!(path == dir, "Restart Claurst to switch SenseVoice models");
    anyhow::ensure!(sample_rate > 0, "Invalid recording sample rate");
    anyhow::ensure!(samples.len() <= i32::MAX as usize, "Recording too long");
    if samples.iter().all(|&s| s == 0.0) {
        return Ok(String::new());
    }
    let stream = recognizer.create_stream();
    stream.accept_waveform(sample_rate.try_into()?, samples);
    recognizer.decode(&stream);
    let result = stream.get_result().context("No result from SenseVoice")?;
    Ok(result.text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unset_directory_selects_the_remote_path() {
        assert_eq!(transcribe(None, &[0.1], 16000).unwrap(), None);
        assert!(transcribe(Some(Path::new("")), &[0.1], 16000).is_err());
    }

    #[test]
    fn unavailable_local_backend_fails_instead_of_uploading() {
        let dir = tempfile::tempdir().unwrap();
        let error = transcribe(Some(dir.path()), &[0.1], 16000).unwrap_err();
        #[cfg(feature = "sensevoice")]
        assert!(error.to_string().contains("model.int8.onnx"));
        #[cfg(not(feature = "sensevoice"))]
        assert!(error.to_string().contains("--features sensevoice"));
    }

    #[cfg(feature = "sensevoice")]
    #[test]
    #[ignore = "requires CLAURST_SENSEVOICE_DIR and a spoken SENSEVOICE_TEST_WAV"]
    fn offline_dictation() {
        let model = std::env::var_os("CLAURST_SENSEVOICE_DIR").unwrap();
        let dir = Some(Path::new(&model));
        let wav = sherpa_onnx::Wave::read(&std::env::var("SENSEVOICE_TEST_WAV").unwrap()).unwrap();
        let text = transcribe(dir, wav.samples(), wav.sample_rate() as u32)
            .unwrap()
            .unwrap();
        assert!(!text.is_empty());
        println!("{text}");
        assert_eq!(
            transcribe(dir, &[0.0; 16000], 16000).unwrap().as_deref(),
            Some("")
        );
    }
}
