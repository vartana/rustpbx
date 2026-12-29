use anyhow::{Result, ensure};
use rustpbx::media::wav_reader::{SampleFormat, WavFormat, WavReader, WavSpec, WavWriter};
use std::{f64::consts::TAU, io::Cursor};

pub const SAMPLE_RATE: u32 = 8000;
pub const MAX_SECONDS: u32 = 60;
pub const MAX_BYTES: usize = (SAMPLE_RATE * MAX_SECONDS * 2) as usize + 1024;

// Send real RTP frames while the handset switches from ringback to playback.
// Keep the lead-in separate so existing greetings and admin previews stay untouched.
pub fn lead_in() -> Result<Vec<u8>> {
    let mut data = Cursor::new(Vec::new());
    let mut output = WavWriter::new(
        &mut data,
        WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        },
    )?;
    for _ in 0..SAMPLE_RATE * 600 / 1000 {
        output.write_sample(0i16)?;
    }
    output.finalize()?;
    Ok(data.into_inner())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(bytes: &[u8]) -> Vec<i16> {
        let mut reader = WavReader::new(Cursor::new(bytes)).unwrap();
        assert_eq!(reader.spec().sample_rate, SAMPLE_RATE);
        assert_eq!(reader.spec().channels, 1);
        reader.samples().map(|sample| sample.unwrap()).collect()
    }

    #[test]
    fn late_receiver_keeps_the_whole_greeting_and_beep() {
        let silence = pcm(&lead_in().unwrap());
        let packet = SAMPLE_RATE as usize / 50;
        assert_eq!(silence.len(), 30 * packet);
        assert!(silence.iter().all(|&sample| sample == 0));
        let prompt = pcm(include_bytes!("../assets/default-greeting.wav"));
        assert!(prompt[..packet * 10].iter().any(|s| s.unsigned_abs() > 500));
        let playback = [silence.as_slice(), prompt.as_slice()].concat();
        for lost in [0, 5, 15, 25, 30] {
            let received = &playback[lost * packet..];
            assert_eq!(&received[(30 - lost) * packet..], prompt.as_slice());
        }
    }
}
