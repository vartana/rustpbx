//! Per-message activity gate. No PCM is retained and no file polling is needed.
use rustpbx::media::recorder::CallerPcm;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const INITIAL: Duration = Duration::from_secs(8);
pub const TRAILING: Duration = Duration::from_secs(5);
const ONSET: Duration = Duration::from_millis(60);
const GAP: Duration = Duration::from_millis(180);
// Roughly -48 dBFS. Remove the DC component before measuring frame energy.
const MIN_RMS: f64 = 130.0;

#[derive(Default)]
pub struct Activity {
    started: Option<Instant>,
    last_sound: Option<Instant>,
    candidate: Option<Instant>,
    active: Duration,
}

impl Activity {
    pub fn start(&mut self, now: Instant) {
        *self = Self {
            started: Some(now),
            ..Self::default()
        };
    }

    pub fn observer(state: &Arc<Mutex<Self>>, path: String) -> CallerPcm {
        let state = state.clone();
        CallerPcm {
            path,
            observe: Arc::new(move |pcm, rate| {
                if pcm.is_empty() || rate == 0 {
                    return;
                }
                let (mut sum, mut squares) = (0i64, 0i64);
                for &sample in pcm {
                    let x = i64::from(sample);
                    sum += x;
                    squares += x * x;
                }
                let n = pcm.len() as f64;
                let power = squares as f64 / n - (sum as f64 / n).powi(2);
                if power >= MIN_RMS * MIN_RMS {
                    let duration = Duration::from_secs_f64(n / f64::from(rate));
                    state.lock().unwrap().sound(Instant::now(), duration);
                }
            }),
        }
    }

    fn sound(&mut self, now: Instant, duration: Duration) {
        if self
            .candidate
            .is_none_or(|last| now.duration_since(last) > GAP)
        {
            self.active = Duration::ZERO;
        }
        self.candidate = Some(now);
        self.active += duration;
        if self.active >= ONSET {
            self.last_sound = Some(now);
        }
    }

    pub fn heard(&self) -> bool {
        self.last_sound.is_some()
    }

    // Check at the earliest possible deadline, then again at the next possible
    // hangup time. Allow speech beginning right on a deadline to qualify.
    pub fn remaining(&self, now: Instant) -> Duration {
        let initial = self.started.map_or(Duration::ZERO, |t| {
            INITIAL.saturating_sub(now.duration_since(t))
        });
        let trailing = self
            .last_sound
            .map_or(initial, |t| TRAILING.saturating_sub(now.duration_since(t)));
        let pending = self.candidate.map_or(Duration::ZERO, |t| {
            GAP.saturating_sub(now.duration_since(t))
        });
        trailing.max(pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_packets_or_only_quiet_audio_expires_at_eight_seconds() {
        let state = Arc::new(Mutex::new(Activity::default()));
        let start = Instant::now();
        state.lock().unwrap().start(start);
        let tap = Activity::observer(&state, "test".into());
        for _ in 0..400 {
            (tap.observe)(&[0; 160], 8000);
            (tap.observe)(&[500; 160], 8000); // DC offset
            (tap.observe)(&[50, -50].repeat(80), 8000);
        }
        let gate = state.lock().unwrap();
        assert!(!gate.heard());
        assert_eq!(gate.remaining(start + TRAILING), Duration::from_secs(3));
        assert!(gate.remaining(start + INITIAL).is_zero());
    }

    #[test]
    fn speech_resets_deadline_after_a_pause_across_sample_rates() {
        for rate in [8000, 16000, 48000] {
            let state = Arc::new(Mutex::new(Activity::default()));
            let tap = Activity::observer(&state, "test".into());
            state.lock().unwrap().start(Instant::now());
            for _ in 0..5 {
                (tap.observe)(&[350, -350].repeat(rate as usize / 100), rate);
            }
            let mut gate = state.lock().unwrap();
            let last = gate.last_sound.unwrap();
            assert_eq!(
                gate.remaining(last + Duration::from_secs(4)),
                Duration::from_secs(1)
            );
            let resumed = last + Duration::from_millis(4990);
            gate.sound(resumed, Duration::from_millis(20));
            assert!(!gate.remaining(last + TRAILING).is_zero());
            let end = resumed + Duration::from_millis(40);
            gate.sound(end, Duration::from_millis(40));
            assert_eq!(gate.remaining(end), TRAILING);
            assert!(gate.remaining(end + TRAILING).is_zero());
            assert!(gate.heard());
        }
    }

    #[test]
    fn isolated_clicks_do_not_create_a_message() {
        let start = Instant::now();
        let mut gate = Activity::default();
        gate.start(start);
        for second in 0..8 {
            gate.sound(
                start + Duration::from_secs(second),
                Duration::from_millis(20),
            );
        }
        assert!(!gate.heard());
        assert!(gate.remaining(start + INITIAL).is_zero());
    }
}
