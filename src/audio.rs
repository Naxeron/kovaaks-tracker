//! Lightweight procedural audio cues for minimized Autoplay sessions.
//!
//! Synthesizes short, click-free PCM tones on a dedicated background worker thread
//! with zero external crate dependencies so playing cues never blocks the GUI thread.

use std::sync::Mutex;
use std::sync::mpsc::{self, Sender};

pub const SAMPLE_RATE: u32 = 44_100;

/// Distinct, subtle audio cues used when Autoplay resolves a completed run while minimized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoplayAudioCue {
    /// Non-PB run counted locally and Autoplay chose to Stay — safe to hit Replay immediately.
    DryRunStay,
    /// Local CSV beat (or tied) cached PB (or first unplayed run) — querying KovaaK's for new rank.
    PbSyncing,
    /// KovaaK's rank updated for a PB and Autoplay chose to Stay — replay for another climb.
    PbSyncedStay,
    /// Autoplay is rotating KovaaK's to the next scenario.
    Rotate,
    /// PB upload timed out / rate-limited / passed the rotation deadline — staying safely.
    SyncWarning,
}

#[derive(Debug, Clone, Copy)]
struct ToneSegment {
    freq_hz: f32,
    duration_ms: u32,
    gain: f32,
    gap_after_ms: u32,
}

fn cue_segments(cue: AutoplayAudioCue) -> &'static [ToneSegment] {
    match cue {
        AutoplayAudioCue::DryRunStay => &[ToneSegment {
            freq_hz: 523.25, // C5 soft single tap
            duration_ms: 60,
            gain: 0.72,
            gap_after_ms: 0,
        }],
        AutoplayAudioCue::PbSyncing => &[ToneSegment {
            freq_hz: 740.0, // F#5 brief subtle ping
            duration_ms: 42,
            gain: 0.50,
            gap_after_ms: 0,
        }],
        AutoplayAudioCue::PbSyncedStay => &[
            ToneSegment {
                freq_hz: 587.33, // D5
                duration_ms: 65,
                gain: 0.75,
                gap_after_ms: 28,
            },
            ToneSegment {
                freq_hz: 880.0, // A5
                duration_ms: 115,
                gain: 0.85,
                gap_after_ms: 0,
            },
        ],
        AutoplayAudioCue::Rotate => &[
            ToneSegment {
                freq_hz: 659.25, // E5
                duration_ms: 55,
                gain: 0.72,
                gap_after_ms: 22,
            },
            ToneSegment {
                freq_hz: 493.88, // B4
                duration_ms: 90,
                gain: 0.75,
                gap_after_ms: 0,
            },
        ],
        AutoplayAudioCue::SyncWarning => &[
            ToneSegment {
                freq_hz: 329.63, // E4
                duration_ms: 55,
                gain: 0.70,
                gap_after_ms: 35,
            },
            ToneSegment {
                freq_hz: 246.94, // B3
                duration_ms: 85,
                gain: 0.65,
                gap_after_ms: 0,
            },
        ],
    }
}

/// Synthesize mono 16-bit PCM samples (`SAMPLE_RATE` Hz) for `cue` scaled by `volume` (`0.0..=1.0`).
pub fn synthesize_cue_samples(cue: AutoplayAudioCue, volume: f32) -> Vec<i16> {
    let vol = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let segments = cue_segments(cue);
    let total_ms: u32 = segments
        .iter()
        .map(|s| s.duration_ms + s.gap_after_ms)
        .sum();
    let total_samples = ((SAMPLE_RATE as u64 * total_ms as u64) / 1000) as usize;
    let mut out = Vec::with_capacity(total_samples);

    // Keep peak headroom conservative so tones sit gently under game audio.
    let master_amp = vol * 0.42;

    for seg in segments {
        let n = ((SAMPLE_RATE as u64 * seg.duration_ms as u64) / 1000).max(1) as usize;
        let attack = ((SAMPLE_RATE as f32) * 0.005).round().max(1.0) as usize; // 5ms smooth fade-in
        let release = ((SAMPLE_RATE as f32) * 0.012).round().max(1.0) as usize; // 12ms smooth fade-out
        let amp = master_amp * seg.gain;

        for i in 0..n {
            let t = i as f32 / SAMPLE_RATE as f32;
            let progress = i as f32 / n as f32;

            // Smooth raised-cosine attack + gentle exponential decay + cosine release (zero click).
            let env_in = if i < attack {
                0.5 * (1.0 - (std::f32::consts::PI * (i as f32 / attack as f32)).cos())
            } else {
                1.0
            };
            let env_out = if i + release >= n {
                let rem = (n - 1 - i) as f32 / release as f32;
                0.5 * (1.0 - (std::f32::consts::PI * rem).cos())
            } else {
                1.0
            };
            let decay = (-3.2 * progress).exp();
            let env = env_in * env_out * decay;

            let phase = 2.0 * std::f32::consts::PI * seg.freq_hz * t;
            // Warm fundamental + subtle soft 2nd harmonic.
            let wave = 0.88 * phase.sin() + 0.12 * (2.0 * phase).sin();
            let sample = (wave * env * amp * (i16::MAX as f32)).round();
            out.push(sample.clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }

        if seg.gap_after_ms > 0 {
            let gap_n = ((SAMPLE_RATE as u64 * seg.gap_after_ms as u64) / 1000) as usize;
            out.resize(out.len() + gap_n, 0);
        }
    }

    out
}

/// Convert mono 16-bit PCM samples into little-endian raw bytes.
pub fn samples_to_pcm_s16le(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

/// Encode mono 16-bit PCM samples into a standard RIFF/WAVE byte buffer.
pub fn encode_pcm_to_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate.saturating_mul(2);

    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // 1 channel (mono)
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align (1 * 16 / 8)
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

/// Non-blocking single-worker audio cue player (lazy-spawns its background thread on first use).
pub struct AudioCuePlayer {
    allow_playback: bool,
    tx: Mutex<Option<Sender<(AutoplayAudioCue, f32)>>>,
}

impl AudioCuePlayer {
    pub fn new(allow_playback: bool) -> Self {
        Self {
            allow_playback,
            tx: Mutex::new(None),
        }
    }

    pub fn disabled() -> Self {
        Self::new(false)
    }

    /// Queue a cue for asynchronous playback. Never blocks the caller and is a no-op when disabled.
    pub fn play(&self, cue: AutoplayAudioCue, volume: f32) {
        if !self.allow_playback || !volume.is_finite() || volume <= 0.005 {
            return;
        }
        let vol = volume.clamp(0.0, 1.0);
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref sender) = *guard
            && sender.send((cue, vol)).is_ok()
        {
            return;
        }

        let (tx, rx) = mpsc::channel::<(AutoplayAudioCue, f32)>();
        let spawned = std::thread::Builder::new()
            .name("kovaaks-audio-cue".to_string())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                let mut preferred_backend: Option<usize> = None;

                while let Ok(mut next) = rx.recv() {
                    // Coalesce bursty cues so playback never builds up a stale backlog.
                    while let Ok(newer) = rx.try_recv() {
                        next = newer;
                    }
                    let (play_cue, play_vol) = next;
                    let samples = synthesize_cue_samples(play_cue, play_vol);
                    #[cfg(target_os = "linux")]
                    play_samples_linux(&samples, &mut preferred_backend);
                    #[cfg(target_os = "windows")]
                    play_samples_windows(&samples);
                    #[cfg(target_os = "macos")]
                    play_samples_macos(&samples);
                    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
                    let _ = samples;
                }
            });

        if spawned.is_ok() {
            let _ = tx.send((cue, vol));
            *guard = Some(tx);
        }
    }
}

#[cfg(target_os = "linux")]
fn play_samples_linux(samples: &[i16], preferred_backend: &mut Option<usize>) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let pcm = samples_to_pcm_s16le(samples);
    let backends: [(&str, &[&str]); 3] = [
        (
            "pw-play",
            &[
                "--raw",
                "--media-role",
                "Notification",
                "--rate",
                "44100",
                "--channels",
                "1",
                "--format",
                "s16",
                "-",
            ],
        ),
        (
            "paplay",
            &[
                "--raw",
                "--rate=44100",
                "--channels=1",
                "--format=s16le",
                "--client-name=KovaaKsTracker",
            ],
        ),
        (
            "aplay",
            &["-q", "-t", "raw", "-f", "S16_LE", "-r", "44100", "-c", "1", "-"],
        ),
    ];

    let try_backend = |idx: usize| -> bool {
        let (bin, args) = backends[idx];
        let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&pcm);
            let _ = stdin.flush();
        }
        child.wait().is_ok_and(|status| status.success())
    };

    if let Some(idx) = *preferred_backend {
        if try_backend(idx) {
            return;
        }
        *preferred_backend = None;
    }

    for idx in 0..backends.len() {
        if try_backend(idx) {
            *preferred_backend = Some(idx);
            return;
        }
    }
    log::debug!("Autoplay audio cue skipped: no working Linux audio backend (pw-play/paplay/aplay)");
}

#[cfg(target_os = "windows")]
fn play_samples_windows(samples: &[i16]) {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC};

    let wav = encode_pcm_to_wav(samples, SAMPLE_RATE);
    // SAFETY: `wav` remains alive for the full synchronous duration of `PlaySoundW` (`SND_SYNC`),
    // and contains a valid RIFF/WAVE header + payload.
    unsafe {
        PlaySoundW(
            wav.as_ptr() as *const u16,
            std::ptr::null_mut(),
            SND_MEMORY | SND_SYNC | SND_NODEFAULT,
        );
    }
}

#[cfg(target_os = "macos")]
fn play_samples_macos(samples: &[i16]) {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let wav = encode_pcm_to_wav(samples, SAMPLE_RATE);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "kovaaks_tracker_cue_{}_{}.wav",
        std::process::id(),
        seq
    ));
    if std::fs::write(&path, &wav).is_ok() {
        let _ = Command::new("afplay")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesize_cues_produce_smooth_bounded_pcm_and_valid_wav() {
        let all_cues = [
            AutoplayAudioCue::DryRunStay,
            AutoplayAudioCue::PbSyncing,
            AutoplayAudioCue::PbSyncedStay,
            AutoplayAudioCue::Rotate,
            AutoplayAudioCue::SyncWarning,
        ];

        for cue in all_cues {
            let samples = synthesize_cue_samples(cue, 0.5);
            assert!(!samples.is_empty(), "cue {cue:?} should produce samples");
            // Smooth fade-in and fade-out keep endpoints near zero to avoid speaker clicks.
            assert_eq!(samples[0], 0, "cue {cue:?} should start at zero");
            assert!(
                samples.last().copied().unwrap_or(999).abs() <= 16,
                "cue {cue:?} should end smoothly near zero"
            );
            let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            assert!(peak > 500, "cue {cue:?} should be audible at 0.5 volume");
            assert!(peak < i16::MAX as u16 / 2, "cue {cue:?} should stay subtle");

            let wav = encode_pcm_to_wav(&samples, SAMPLE_RATE);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            assert_eq!(&wav[12..16], b"fmt ");
            assert_eq!(&wav[36..40], b"data");
            assert_eq!(wav.len(), 44 + samples.len() * 2);
            let data_len = u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]) as usize;
            assert_eq!(data_len, samples.len() * 2);
        }

        // Zero volume produces exact silence.
        let silent = synthesize_cue_samples(AutoplayAudioCue::PbSyncedStay, 0.0);
        assert!(silent.iter().all(|&s| s == 0));

        // Disabled player never spawns threads or errors.
        let disabled = AudioCuePlayer::disabled();
        disabled.play(AutoplayAudioCue::DryRunStay, 0.8);
    }
}
