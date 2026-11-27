//! The on-disk session directory: recordings, responses, settings and outputs.

use crate::files as fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::audio::Channel;
use crate::dsp::SAMPLE_RATE;
use crate::dsp::spectrum::Response;

/// Settings recorded with a session, enough to redo the analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub created: String,
    pub mic_serial: Option<String>,
    pub calibration_file: Option<PathBuf>,
    pub sens_factor: f64,
    pub spl_offset_db: f64,
    pub sweep_dbfs: f64,
    pub sink: String,
    pub simulated: bool,
    /// Number of mic positions per channel.
    pub positions: [usize; 2],
    /// Background noise from the level step, dB SPL in its 500–2000 Hz band.
    #[serde(default)]
    pub ambient_spl: Option<f64>,
    /// The level the amplifier was set to, dB SPL on the level step's meter (sessions from
    /// before it was worked out from the room: 75).
    #[serde(default)]
    pub level_spl: Option<f64>,
    /// The level the room's background called for, dB SPL (`level_spl` may be louder).
    #[serde(default)]
    pub needed_spl: Option<f64>,
    /// The room's background noise per octave ([`crate::dsp::ambient::OCTAVES`]), dB SPL.
    #[serde(default)]
    pub room_noise_spl: Option<Vec<f64>>,
    /// The room and where the speakers and the seat were, when entered.
    #[serde(default)]
    pub room: Option<crate::dsp::roommodel::Setup>,
    /// Target and tuning options last used in this session (restored on `review`).
    #[serde(default)]
    pub design_options: Option<crate::eq::target::DesignOptions>,
}

/// A session directory.
#[derive(Debug, Clone)]
pub struct Session {
    dir: PathBuf,
}

impl Session {
    /// Creates `$XDG_DATA_HOME/correctsound/sessions/<timestamp>/` (appending a suffix if that
    /// second already has a session directory).
    ///
    /// # Errors
    ///
    /// Fails if the directory cannot be created.
    pub fn create() -> Result<Self> {
        let base = crate::paths::data_dir().join("sessions");
        let stamp = chrono::Local::now().format("%Y-%m-%d_%H%M%S").to_string();
        let mut dir = base.join(&stamp);
        let mut suffix = 1u32;
        while fs::read_dir(&dir).is_ok() {
            dir = base.join(format!("{stamp}-{suffix}"));
            suffix += 1;
        }
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self { dir })
    }

    /// Saved sessions with measurements, newest first.
    #[must_use]
    pub fn list() -> Vec<(PathBuf, SessionInfo)> {
        let root = crate::paths::data_dir().join("sessions");
        let mut found: Vec<(PathBuf, SessionInfo)> = fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter_map(|dir| {
                let info = Self::open(&dir).load_info().ok()?;
                (info.positions.iter().all(|&n| n > 0)).then_some((dir, info))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found
    }

    /// Opens an existing session directory.
    #[must_use]
    pub fn open(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn stem(channel: Channel, position: usize) -> String {
        format!("{}-{}", channel.name().to_lowercase(), position + 1)
    }

    /// Saves a raw capture as a 32-bit float WAV.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors.
    pub fn save_capture(&self, channel: Channel, position: usize, samples: &[f32]) -> Result<()> {
        write_wav(
            &self
                .dir
                .join(format!("{}-capture.wav", Self::stem(channel, position))),
            samples,
        )
    }

    /// Saves the Position 1 simultaneous `L+R` capture as a 32-bit float WAV.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors.
    pub fn save_both_capture(&self, samples: &[f32]) -> Result<()> {
        write_wav(&self.both_capture_path(), samples)
    }

    /// Path of the saved Position 1 simultaneous `L+R` capture.
    #[must_use]
    pub fn both_capture_path(&self) -> PathBuf {
        self.dir.join("both-1-capture.wav")
    }

    /// Saves the capture of a verification sweep (through EasyEffects), replacing any
    /// earlier one.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors.
    pub fn save_verify_capture(&self, channel: Channel, samples: &[f32]) -> Result<()> {
        let name = format!("verify-{}-capture.wav", channel.name().to_lowercase());
        write_wav(&self.dir.join(name), samples)
    }

    /// Path of a saved capture.
    #[must_use]
    pub fn capture_path(&self, channel: Channel, position: usize) -> PathBuf {
        self.dir
            .join(format!("{}-capture.wav", Self::stem(channel, position)))
    }

    /// Saves a calibrated response as CSV (Hz, dB SPL).
    ///
    /// # Errors
    ///
    /// Fails on I/O errors.
    pub fn save_response(&self, name: &str, response: &Response) -> Result<()> {
        let mut text = String::from("frequency_hz,spl_db\n");
        for (f, d) in response.freqs.iter().zip(&response.db) {
            text.push_str(&format!("{f:.3},{d:.3}\n"));
        }
        self.write(&format!("{name}.csv"), &text)
    }

    /// Saves the session settings.
    ///
    /// # Errors
    ///
    /// Fails on I/O or serialisation errors.
    pub fn save_info(&self, info: &SessionInfo) -> Result<()> {
        self.write("session.toml", &toml::to_string(info)?)
    }

    /// Loads the session settings.
    ///
    /// # Errors
    ///
    /// Fails if the file is missing or invalid.
    pub fn load_info(&self) -> Result<SessionInfo> {
        let path = self.dir.join("session.toml");
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Writes a text file into the session.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors.
    pub fn write(&self, name: &str, contents: &str) -> Result<()> {
        let path = self.dir.join(name);
        fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))
    }
}

/// Encodes stereo 32-bit IEEE float WAV bytes (interleaved `[left, right]`) at the app sample
/// rate, using standard `WAVE_FORMAT_IEEE_FLOAT` (`0x0003`) with a `fact` chunk for maximum
/// compatibility across convolvers (EasyEffects / libsndfile, Equalizer APO, CamillaDSP, REW).
///
/// # Errors
///
/// Fails on mismatched channel lengths or if the payload exceeds WAV's 4 GiB RIFF limit.
pub fn encode_stereo_wav(channels: &[Vec<f32>; 2]) -> Result<Vec<u8>> {
    if channels[0].len() != channels[1].len() {
        bail!(
            "stereo WAV channels have different lengths ({} vs {})",
            channels[0].len(),
            channels[1].len()
        );
    }
    let frames = u32::try_from(channels[0].len()).context("stereo WAV too long for RIFF")?;
    let data_bytes = frames
        .checked_mul(8)
        .context("stereo WAV byte size exceeds 4 GiB RIFF limit")?;
    // Header: 12 ("RIFF"+size+"WAVE") + 26 ("fmt "+18) + 12 ("fact"+4) + 8 ("data"+size) = 58.
    let riff_size = data_bytes
        .checked_add(50)
        .context("stereo WAV exceeds 4 GiB RIFF limit")?;
    let byte_rate = SAMPLE_RATE * 8;
    let mut out = Vec::with_capacity(58 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&18u32.to_le_bytes()); // chunk size
    out.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    out.extend_from_slice(&2u16.to_le_bytes()); // channels
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes()); // block align (2 * 4)
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(&0u16.to_le_bytes()); // cbSize
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&frames.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for (&l, &r) in channels[0].iter().zip(&channels[1]) {
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
    Ok(out)
}

/// Writes stereo 32-bit float WAV (interleaved `[left, right]`) at the app sample rate.
/// Used for FIR convolution impulse responses (`.irs` / `.wav`).
///
/// # Errors
///
/// Fails on I/O errors or mismatched channel lengths.
pub fn write_stereo_wav(path: &Path, channels: &[Vec<f32>; 2]) -> Result<()> {
    let bytes = encode_stereo_wav(channels)?;
    fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

/// Writes mono 32-bit float WAV at the app sample rate.
///
/// # Errors
///
/// Fails on I/O errors.
pub fn write_wav(path: &Path, samples: &[f32]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    let mut w = hound::WavWriter::new(&mut bytes, spec)?;
    for &s in samples {
        w.write_sample(s)?;
    }
    w.finalize()?;
    fs::write(path, bytes.into_inner()).with_context(|| format!("writing {}", path.display()))
}

/// Reads a mono float WAV written by [`write_wav`].
///
/// # Errors
///
/// Fails on I/O or format errors.
pub fn read_wav(path: &Path) -> Result<Vec<f32>> {
    let bytes = fs::read(path).with_context(|| format!("opening {}", path.display()))?;
    let mut r = hound::WavReader::new(std::io::Cursor::new(bytes))
        .with_context(|| format!("reading {}", path.display()))?;
    let spec = r.spec();
    if spec.channels != 1 {
        bail!(
            "{} has {} channels; expected a mono recording",
            path.display(),
            spec.channels
        );
    }
    if spec.sample_rate != SAMPLE_RATE {
        bail!(
            "{} is at {} Hz; expected {SAMPLE_RATE} Hz",
            path.display(),
            spec.sample_rate
        );
    }
    if spec.sample_format != hound::SampleFormat::Float {
        bail!("{} is not a 32-bit float WAV recording", path.display());
    }
    r.samples::<f32>()
        .collect::<Result<Vec<f32>, _>>()
        .with_context(|| format!("reading {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_custom_wav(path: &Path, spec: hound::WavSpec) {
        let mut bytes = std::io::Cursor::new(Vec::new());
        let mut w = hound::WavWriter::new(&mut bytes, spec).expect("wav writer");
        for _ in 0..spec.channels {
            match spec.sample_format {
                hound::SampleFormat::Float => w.write_sample(0.25f32).expect("write f32"),
                hound::SampleFormat::Int => w.write_sample(100i16).expect("write i16"),
            }
        }
        w.finalize().expect("finalize");
        fs::write(path, bytes.into_inner()).expect("write file");
    }

    #[test]
    fn read_wav_validates_channels_rate_and_format() {
        let dir = std::env::temp_dir().join(format!("correctsound-wav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");

        let ok_path = dir.join("ok.wav");
        write_wav(&ok_path, &[0.1, -0.2, 0.3]).expect("write");
        assert_eq!(read_wav(&ok_path).expect("read"), vec![0.1, -0.2, 0.3]);

        let stereo = dir.join("stereo.wav");
        write_custom_wav(
            &stereo,
            hound::WavSpec {
                channels: 2,
                sample_rate: SAMPLE_RATE,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            },
        );
        assert!(read_wav(&stereo).is_err());

        let wrong_rate = dir.join("rate.wav");
        write_custom_wav(
            &wrong_rate,
            hound::WavSpec {
                channels: 1,
                sample_rate: 44_100,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            },
        );
        assert!(read_wav(&wrong_rate).is_err());

        let pcm = dir.join("pcm.wav");
        write_custom_wav(
            &pcm,
            hound::WavSpec {
                channels: 1,
                sample_rate: SAMPLE_RATE,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        );
        assert!(read_wav(&pcm).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_stereo_wav_writes_standard_ieee_float_with_fact_chunk() {
        let stereo = [vec![0.25f32, -0.5, 0.75], vec![-0.125f32, 0.5, -0.25]];
        let bytes = encode_stereo_wav(&stereo).expect("encode");
        // Verify IEEE float tag (0x0003) and fact chunk are present.
        assert_eq!(&bytes[20..22], &3u16.to_le_bytes());
        assert_eq!(&bytes[38..42], b"fact");
        let mut r = hound::WavReader::new(std::io::Cursor::new(bytes)).expect("hound reads it");
        let spec = r.spec();
        assert_eq!(spec.channels, 2);
        assert_eq!(spec.sample_rate, SAMPLE_RATE);
        assert_eq!(spec.sample_format, hound::SampleFormat::Float);
        let interleaved: Vec<f32> = r.samples::<f32>().map(|s| s.expect("sample")).collect();
        assert_eq!(interleaved, vec![0.25, -0.125, -0.5, 0.5, 0.75, -0.25]);
    }
}
