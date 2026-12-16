use anyhow::{Result, ensure};
use rustpbx::media::wav_reader::{SampleFormat, WavFormat, WavReader, WavSpec, WavWriter};
use std::{f64::consts::TAU, io::Cursor};

pub const SAMPLE_RATE: u32 = 8000;
pub const MAX_SECONDS: u32 = 60;
pub const MAX_BYTES: usize = (SAMPLE_RATE * MAX_SECONDS * 2) as usize + 1024;

pub fn with_beep(upload: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (44..=MAX_BYTES).contains(&upload.len())
            && u32::from_le_bytes(upload[4..8].try_into()?) as usize + 8 == upload.len(),
        "Invalid WAV length"
    );
    let mut input = WavReader::new(Cursor::new(upload))?;
    ensure!(
        input.format() == WavFormat::Pcm
            && *input.spec()
                == (WavSpec {
                    sample_rate: SAMPLE_RATE,
                    channels: 1,
                    bits_per_sample: 16,
                    sample_format: SampleFormat::Int,
                }),
        "Expected 8 kHz mono PCM audio"
    );
    let frames = input.duration();
    ensure!(
        (1..=SAMPLE_RATE * MAX_SECONDS).contains(&frames),
        "Invalid greeting duration"
    );
    let spec = *input.spec();
    let mut data = Cursor::new(Vec::new());
    let mut output = WavWriter::new(&mut data, spec)?;
    let mut samples = input.samples();
    for _ in 0..frames {
        output.write_sample(
            samples
                .next()
                .ok_or_else(|| anyhow::anyhow!("Truncated WAV audio"))??,
        )?;
    }
    for _ in 0..SAMPLE_RATE / 10 {
        output.write_sample(0i16)?;
    }
    let beep_frames = SAMPLE_RATE / 5;
    for frame in 0..beep_frames {
        let envelope = (frame.min(beep_frames - 1 - frame) as f64 / 40.0).min(1.0);
        let wave = (TAU * 1000.0 * f64::from(frame) / f64::from(SAMPLE_RATE)).sin();
        output.write_sample((7000.0 * envelope * wave) as i16)?;
    }
    output.finalize()?;
    Ok(data.into_inner())
}
