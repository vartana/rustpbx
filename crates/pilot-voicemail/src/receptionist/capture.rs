use rustpbx::call::app::ApplicationMedia;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const TRAILING: Duration = Duration::from_millis(650);
const MAX_UTTERANCE: Duration = Duration::from_secs(12);
const ONSET: Duration = Duration::from_millis(40);

pub(super) enum Capture {
    Speech(Vec<u8>),
    Silence,
    Ended,
}

pub(super) async fn listen(
    media: &ApplicationMedia,
    silence_timeout: Duration,
) -> anyhow::Result<Capture> {
    let mut stream = media.caller_pcm()?;
    let rate = stream.sample_rate();
    let started = Instant::now();
    let onset_samples = (f64::from(rate) * ONSET.as_secs_f64()) as usize;
    let maximum_samples = (f64::from(rate) * MAX_UTTERANCE.as_secs_f64()) as usize;
    let mut audio = Vec::new();
    let mut sounding = 0;
    let mut heard = false;
    let mut last_sound = started;
    let mut utterance_end = started;
    loop {
        let deadline = if heard {
            (last_sound + TRAILING).min(utterance_end)
        } else {
            started + silence_timeout
        };
        let frame = match timeout_at(deadline, stream.recv()).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(Capture::Ended),
            Err(_) => break,
        };
        let samples = &frame.frame.samples;
        let speech = !frame.silence && energy(samples) >= 130.0;
        if speech {
            sounding += samples.len();
            if sounding >= onset_samples {
                if !heard {
                    utterance_end = Instant::now() + MAX_UTTERANCE;
                }
                heard = true;
                last_sound = Instant::now();
            }
        } else if !heard {
            sounding = 0;
            audio.clear();
        }
        if speech || heard {
            let remaining = maximum_samples.saturating_sub(audio.len());
            audio.extend(samples.iter().take(remaining));
        }
    }
    Ok(if heard {
        Capture::Speech(pcm_wav(&audio, rate))
    } else {
        Capture::Silence
    })
}

fn energy(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let (sum, squares) = samples
        .iter()
        .map(|sample| f64::from(*sample))
        .fold((0.0, 0.0), |(sum, squares), value| {
            (sum + value, squares + value * value)
        });
    let n = samples.len() as f64;
    (squares / n - (sum / n).powi(2)).max(0.0).sqrt()
}

fn pcm_wav(samples: &[i16], rate: u32) -> Vec<u8> {
    let bytes = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&bytes.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_wave_preserves_source_clock_and_samples() {
        let wav = pcm_wav(&[-200, 100, 120], 8000);
        assert_eq!(&wav[24..28], &8000u32.to_le_bytes());
        assert_eq!(&wav[40..44], &6u32.to_le_bytes());
        assert_eq!(&wav[44..46], &(-200i16).to_le_bytes());
        assert_eq!(energy(&[100, 100, 100]), 0.0);
    }
}
