//! A base station added in soft handoff has to pick up a call that is already
//! in traffic. These tests start each receiver part-way into a captured call,
//! so it never sees the Traffic Channel preamble.

use super::*;
use crate::receiver::pipelined::pn_lc_correlator::TrafficJoinConfig;
use crate::receiver::pipelined::{
    ReverseTrafficSettings, reverse_traffic_chain, reverse_traffic_chain_rc2,
    reverse_traffic_chain_rc3,
};

const CHIP_RATE_HZ: u64 = 1_228_800;
const OVERSAMPLE: i32 = 4;
/// Half-width of the delay window a joining base station searches.
const JOIN_HALF_WINDOW_SAMPLES: i32 = 16 * OVERSAMPLE;
/// Time a joining base station is given to deliver its first good frame.
const JOIN_BOUND_MS: f64 = 200.0;
const RUN_SECS: f64 = 6.0;
/// 20 ms frames in `RUN_SECS`, less the few lost while acquiring.
const MIN_VALID_FRAMES: usize = 285;

#[derive(Clone, Copy)]
struct Call {
    file_name: &'static str,
    /// Seconds into the capture where the receiver starts.
    skip_secs: f64,
    esn: u32,
    walsh_code: u8,
    rev_rc: u8,
    /// Signal delay the capture was recorded at, in samples.
    delay_samples: i32,
}

const RC1_CALL: Call = Call {
    file_name: "1807524592937218.wav",
    skip_secs: 0.0,
    esn: 0x8085_7E58,
    walsh_code: 10,
    rev_rc: 1,
    delay_samples: 20,
};
const RC2_CALL: Call = Call {
    file_name: "1805718149755304.wav",
    skip_secs: 8.0,
    esn: 0xC9A4_539E,
    walsh_code: 12,
    rev_rc: 2,
    delay_samples: 6,
};
const RC3_CALL: Call = Call {
    file_name: "1793960586090657.wav",
    skip_secs: 8.0,
    esn: 0x8085_7E58,
    walsh_code: 11,
    rev_rc: 3,
    delay_samples: 0,
};

/// What is done to the capture before the receiver sees it.
#[derive(Clone, Copy, Default)]
struct Channel {
    /// Extra delay, as if the mobile were farther from this base station.
    extra_delay_samples: i32,
    /// White noise added, relative to the capture's own power.
    added_noise_db: Option<f32>,
}

struct MidcallStats {
    frames: usize,
    valid_frames: usize,
    first_valid_ms: Option<f64>,
    processing_secs: f64,
}

struct Noise(u64);

impl Noise {
    fn uniform(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 40) as f32 + 0.5) / (1u64 << 24) as f32
    }

    fn sample(&mut self) -> Complex32 {
        let radius = (-self.uniform().ln()).sqrt();
        let angle = std::f32::consts::TAU * self.uniform();
        Complex32::new(radius * angle.cos(), radius * angle.sin())
    }
}

/// Runs the receiver for `call` with `traffic_join`, starting `call.skip_secs`
/// into the capture so it never sees the preamble. Returns `None` when the
/// capture is not on this machine.
fn run_midcall(
    call: Call,
    esn: u32,
    traffic_join: Option<TrafficJoinConfig>,
    channel: Channel,
) -> Option<MidcallStats> {
    let wav_path = test_capture_path(call.file_name);
    if !wav_path.exists() {
        eprintln!("skipping: {} not found", wav_path.display());
        return None;
    }
    let mut reader = hound::WavReader::open(&wav_path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", wav_path.display()));
    let sample_rate = reader.spec().sample_rate as u64;
    assert_eq!(sample_rate, CHIP_RATE_HZ * OVERSAMPLE as u64);
    let json_path = wav_path.with_extension("json");
    let first_sample = if json_path.exists() {
        test_capture_metadata_from_path(&json_path).first_absolute_sample_start
    } else {
        let chip: u64 = call
            .file_name
            .trim_end_matches(".wav")
            .parse()
            .expect("capture name is its first absolute chip");
        chip * OVERSAMPLE as u64
    };
    let skip_samples = (call.skip_secs * sample_rate as f64) as u64;
    let run_samples = (RUN_SECS * sample_rate as f64) as usize;
    reader
        .seek(skip_samples as u32)
        .expect("seek into the capture");
    let mut wav_samples = reader.into_samples::<i16>();
    let captured: Vec<Complex32> = std::iter::from_fn(move || {
        let i = wav_samples.next()?.ok()?;
        let q = wav_samples.next()?.ok()?;
        Some(Complex32::new(
            i as f32 / i16::MAX as f32,
            q as f32 / i16::MAX as f32,
        ))
    })
    .take(run_samples)
    .collect();
    let noise_amplitude = channel.added_noise_db.map(|db| {
        let power =
            captured.iter().map(Complex32::norm_sqr).sum::<f32>() / captured.len().max(1) as f32;
        (power * 10f32.powf(db / 10.0)).sqrt()
    });
    let mut noise = Noise(0x9E37_79B9_7F4A_7C15);
    let iq_stream = captured
        .into_iter()
        .map(move |sample| match noise_amplitude {
            Some(amplitude) => sample + noise.sample() * amplitude,
            None => sample,
        });
    // Labeling the samples later than they were taken delays their content.
    let start_sample = first_sample + skip_samples + channel.extra_delay_samples as u64;
    let start_chip = start_sample / OVERSAMPLE as u64;

    let settings = ReverseTrafficSettings {
        long_code_privacy: None,
        oversample: OVERSAMPLE as usize,
        walsh_code: call.walsh_code,
        esn,
        reanchor_origin: true,
        snr_threshold: None,
        preamble_num_pcgs: None,
        epl_pilot: call.rev_rc >= 3,
        rev_fch_gating_mode: false,
        finger_pool_size: 1,
        traffic_join,
    };
    let pipeline = match call.rev_rc {
        3.. => reverse_traffic_chain_rc3(settings),
        2 => reverse_traffic_chain_rc2(settings),
        _ => reverse_traffic_chain(settings),
    };
    let mut receiver = PipelinedReceiver::new(iq_stream)
        .with_batch_size(32_768)
        .with_input_sample_rate_hz(sample_rate as f64)
        .with_absolute_sample_start(start_sample);
    let output = receiver.add_pipeline(pipeline);
    let started = std::time::Instant::now();
    receiver.run_pipeline().expect("run mid-call capture");

    let mut stats = MidcallStats {
        frames: 0,
        valid_frames: 0,
        first_valid_ms: None,
        processing_secs: 0.0,
    };
    for blocks in output {
        for block in blocks {
            if block.tags.get("traffic_phy_frame") != Some(&1)
                && block.tags.get("traffic_phy_status") != Some(&1)
            {
                continue;
            }
            stats.frames += 1;
            if block.tags.get("traffic_phy_valid") == Some(&1) {
                stats.valid_frames += 1;
                stats.first_valid_ms = stats.first_valid_ms.or_else(|| {
                    let chip = u64::try_from(*block.tags.get("absolute_chip_start")?).ok()?;
                    Some(chip.saturating_sub(start_chip) as f64 * 1000.0 / CHIP_RATE_HZ as f64)
                });
            }
        }
    }
    stats.processing_secs = started.elapsed().as_secs_f64();
    eprintln!(
        "{} RC{} esn=0x{esn:08X} join={traffic_join:?} extra_delay={} noise={:?}dB: frames={} valid={} first_valid_ms={:?} processing={:.2}s",
        call.file_name,
        call.rev_rc,
        channel.extra_delay_samples,
        channel.added_noise_db,
        stats.frames,
        stats.valid_frames,
        stats.first_valid_ms,
        stats.processing_secs,
    );
    Some(stats)
}

fn join_window(center_samples: i32) -> Option<TrafficJoinConfig> {
    Some(TrafficJoinConfig {
        delay_min_samples: center_samples - JOIN_HALF_WINDOW_SAMPLES,
        delay_max_samples: center_samples + JOIN_HALF_WINDOW_SAMPLES,
    })
}

fn assert_joined(stats: &MidcallStats) {
    let first_valid_ms = stats.first_valid_ms.expect("a valid frame");
    assert!(
        first_valid_ms <= JOIN_BOUND_MS,
        "first valid frame {first_valid_ms:.0} ms after the start, past the {JOIN_BOUND_MS} ms bound"
    );
    assert!(
        stats.valid_frames >= MIN_VALID_FRAMES,
        "only {} valid frames",
        stats.valid_frames
    );
}

fn assert_never_joined(stats: &MidcallStats) {
    assert_eq!(
        stats.valid_frames, 0,
        "locked onto a call that is not there"
    );
}

#[test]
fn capture_soft_handoff_join_rc1_mid_call() {
    let Some(stats) = run_midcall(
        RC1_CALL,
        RC1_CALL.esn,
        join_window(RC1_CALL.delay_samples),
        Channel::default(),
    ) else {
        return;
    };
    assert_joined(&stats);
}

#[test]
fn capture_soft_handoff_join_rc2_mid_call() {
    let Some(stats) = run_midcall(
        RC2_CALL,
        RC2_CALL.esn,
        join_window(RC2_CALL.delay_samples),
        Channel::default(),
    ) else {
        return;
    };
    assert_joined(&stats);
}

#[test]
fn capture_soft_handoff_join_rc3_mid_call() {
    let Some(stats) = run_midcall(
        RC3_CALL,
        RC3_CALL.esn,
        join_window(RC3_CALL.delay_samples),
        Channel::default(),
    ) else {
        return;
    };
    assert_joined(&stats);
}

/// The RC2 preamble gates never fire in traffic, which is why a joining base
/// station needs its own search.
#[test]
fn capture_soft_handoff_rc2_preamble_search_misses_a_call_in_traffic() {
    let Some(stats) = run_midcall(RC2_CALL, RC2_CALL.esn, None, Channel::default()) else {
        return;
    };
    assert_never_joined(&stats);
}

/// A base station farther from the mobile sees it later and weaker. The
/// noise added here is eight times the capture's own power.
#[test]
fn capture_soft_handoff_join_finds_a_later_weaker_mobile() {
    const EXTRA_DELAY_SAMPLES: i32 = 37 * OVERSAMPLE + 1;
    const ADDED_NOISE_DB: f32 = 9.0;
    const MIN_VALID_FRAMES_IN_NOISE: usize = 265;
    for call in [RC1_CALL, RC2_CALL, RC3_CALL] {
        let channel = Channel {
            extra_delay_samples: EXTRA_DELAY_SAMPLES,
            added_noise_db: Some(ADDED_NOISE_DB),
        };
        let Some(stats) = run_midcall(
            call,
            call.esn,
            join_window(call.delay_samples + EXTRA_DELAY_SAMPLES),
            channel,
        ) else {
            continue;
        };
        assert!(
            stats.first_valid_ms.is_some_and(|ms| ms <= JOIN_BOUND_MS),
            "RC{} did not join inside the bound: {:?}",
            call.rev_rc,
            stats.first_valid_ms
        );
        assert!(
            stats.valid_frames >= MIN_VALID_FRAMES_IN_NOISE,
            "RC{} decoded only {} valid frames",
            call.rev_rc,
            stats.valid_frames
        );
    }
}

/// The search covers only its window, so a mobile outside it is not found.
#[test]
fn capture_soft_handoff_join_ignores_a_mobile_outside_the_window() {
    for call in [RC1_CALL, RC2_CALL, RC3_CALL] {
        let far = call.delay_samples + 4 * JOIN_HALF_WINDOW_SAMPLES;
        let Some(stats) = run_midcall(call, call.esn, join_window(far), Channel::default()) else {
            continue;
        };
        assert_never_joined(&stats);
    }
}

/// Another mobile's long code mask stands in for a call that is not there.
#[test]
fn capture_soft_handoff_join_never_locks_without_the_mobile() {
    const ABSENT_ESN: u32 = 0x1234_5678;
    for call in [RC1_CALL, RC2_CALL, RC3_CALL] {
        let Some(stats) = run_midcall(
            call,
            ABSENT_ESN,
            join_window(call.delay_samples),
            Channel::default(),
        ) else {
            continue;
        };
        assert_never_joined(&stats);
    }
}
