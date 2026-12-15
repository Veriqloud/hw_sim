use configs::backend::{AfterpulseComponent, DecoyStatesConfig, QberConfig, SourceSettingOffset};
use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg64Mcg;
use std::time::{Duration, Instant};

use bitvec::prelude::*;

use crate::{
    BATCH, BATCH_BYTES, BATCH_SIZE, OVERLAP_PROBABILITIES,
    errors::{HardwareError, ProtocolError, SimulationError},
    hardware::{Hardware, modes::SimulatorMode, modulator_state::ModulatorState},
    simulation::{
        batches::QkdBatch,
        detector::{ClickDraws, DetectorModel},
    },
};

pub mod batches;
pub mod builder;
pub(crate) mod detector;
pub mod service;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GenerationProgress {
    /// Batches generated since the session started. Alice and Bob consume the
    /// same random draws per batch, so equal counts mean aligned streams.
    pub batch_count: u64,
}

/// Clicks the software filter may reject in a row before one is reported anyway.
///
/// At any usable acceptance the expected number of candidate clicks per reported
/// one is `1/P(accept)`, barely above one — 1.5 even at the reference detector's
/// 45 % afterpulse share and `f = 0.25`. Hitting this cap means `P(accept)` is
/// essentially zero: `f` at or near zero with an illumination too dim to click on
/// its own, i.e. a detector that reports nothing at all. The simulator still owes
/// its consumer a batch, so the last candidate is reported and a warning logged.
const MAX_FILTER_REJECTIONS: usize = 1 << 12;

/// Angle values the node maps to the Z basis; the rest are X.
///
/// This mirrors `TryFrom<&DataPoint> for Basis` on the node side, which reads
/// the angle *value* and not its position in the table — the shipped table is
/// `[0, 32, 96, 64]`, so grouping by index would pick the wrong pairs.
const Z_BASIS_ANGLES: [u8; 2] = [0, 64];

/// Indices into an angle table, grouped by the basis the node will infer.
///
/// Returns `(z_indices, x_indices)`. Both groups must be non-empty for a biased
/// draw to be possible at all.
fn basis_groups(angles: &[u8]) -> (Vec<usize>, Vec<usize>) {
    let mut z = Vec::new();
    let mut x = Vec::new();

    for (index, angle) in angles.iter().enumerate() {
        if Z_BASIS_ANGLES.contains(angle) {
            z.push(index);
        } else {
            x.push(index);
        }
    }

    (z, x)
}

/// Pick an angle index with `p_z` probability of landing in the Z basis.
///
/// Consumes exactly one `u16` draw, the same as the uniform path it replaces, so
/// switching the bias on does not shift any other random stream: the low bit
/// picks the state within the basis and the remaining fifteen pick the basis.
/// The state within a basis therefore stays uniform — this biases *which basis*
/// a pulse is prepared in, never which state.
fn biased_basis_index(draw: u16, p_z: f64, z: &[usize], x: &[usize]) -> usize {
    let within = (draw & 1) as usize;
    let selector = f64::from(draw >> 1) / f64::from(1u16 << 15);

    let group = if selector < p_z { z } else { x };

    group[within % group.len()]
}

/// Mixed into the session seed so that the detector stream differs from the
/// stream that draws bases and results.
const DETECTOR_STREAM_TAG: u64 = 0x9E37_79B9_7F4A_7C15;

/// Initial state of the detector stream for a given session seed.
pub(crate) fn detector_rng_for(seed: u64) -> Pcg64Mcg {
    Pcg64Mcg::seed_from_u64(seed ^ DETECTOR_STREAM_TAG)
}

#[derive(Debug, PartialEq)]
pub struct Simulator {
    pub(crate) angles: Vec<u8>,
    /// Offset used by the physical correlation model. It never changes the
    /// setting indices serialized on the hardware FIFOs.
    pub(crate) source_setting_offset: SourceSettingOffset,
    pub eta: f64,
    pub(crate) hw: Hardware,
    pub(crate) modulator_state: ModulatorState,
    pub now: Instant,
    pub qb_err: QberConfig,
    pub(crate) rng: Pcg64Mcg,
    pub(crate) qber_oscillation_rng: Pcg64Mcg,
    /// Dedicated stream for the detector draws (intensity, dark counts, arrival
    /// gaps). Kept apart from `rng` for the same reason as `qber_oscillation_rng`:
    /// changing a detector parameter must not shift the angle and measurement
    /// sequences that Alice and Bob correlate through.
    pub(crate) detector_rng: Pcg64Mcg,
    /// Seed of the current session. Advances by one at every session start.
    pub(crate) seed: u64,
    pub simulator_mode: SimulatorMode,
    pub(crate) time_of_start: Option<Instant>,
    pub(crate) last_event_count: u64,
    pub(crate) generated_batches: u64,
    pub(crate) use_gcr_padding: bool,
    pub rate_limiting_enabled: bool,
    pub attack_qber: Option<f64>,
    /// Decoy-state parameters. None means decoy mode is disabled.
    pub decoy_states: Option<DecoyStatesConfig>,
    /// Source's key-basis probability for the asymmetric protocol. See
    /// [`configs::backend::Configuration::source_key_basis_probability`]. None
    /// keeps the uniform four-angle draw of the symmetric protocol.
    pub source_key_basis_probability: Option<f64>,
    /// Detector dead time in seconds. 0 disables it.
    pub dead_time: f64,
    /// Per-gate dark-count probability. 0 disables it. See
    /// [`configs::backend::Configuration::dark_count_probability`].
    pub dark_count_probability: f64,
    /// Software-filter acceptance. See
    /// [`configs::backend::Configuration::software_filter`]. 1.0 disables it.
    pub software_filter: f64,
    /// Exponential components of the afterpulse hazard. Empty disables it.
    pub afterpulse: Vec<AfterpulseComponent>,
    /// How much faster than real time the simulation runs. See
    /// [`configs::backend::Configuration::speedup`].
    pub speedup: f64,
}

impl Simulator {
    pub fn generation_progress(&self) -> GenerationProgress {
        GenerationProgress {
            batch_count: self.generated_batches,
        }
    }

    pub fn discard_batches(&mut self, count: u64) -> Result<(), SimulationError> {
        for _ in 0..count {
            self.generate_batch()?;
        }
        Ok(())
    }

    /// Detector statistics for the current configuration.
    ///
    /// Rebuilt per batch so a reconfigured `eta`, dead time or dark-count
    /// probability takes effect on the next batch rather than at session start.
    fn detector_model(&self) -> DetectorModel {
        DetectorModel::new(
            self.eta,
            self.hw.pulse_distance,
            self.dead_time,
            self.dark_count_probability,
            self.decoy_states.as_ref(),
            &self.afterpulse,
        )
        .with_software_filter(self.software_filter)
    }

    /// Configured speedup, falling back to real time for non-positive values.
    fn effective_speedup(&self) -> f64 {
        if self.speedup > 0.0 {
            self.speedup
        } else {
            1.0
        }
    }

    pub fn start_attack(&mut self, qber: f64) {
        self.attack_qber = Some(qber);
        tracing::warn!("QKD Attack started: QBER forced to {}", qber);
    }

    pub fn stop_attack(&mut self) {
        self.attack_qber = None;
        tracing::info!("QKD Attack stopped: returning to configured QBER");
    }

    /// Generates a single batch of correlated QKD events (bases + results).
    ///
    /// `gc_values` come out relative to the batch — the first event sits one gap
    /// past slot 0 rather than at the session's absolute pulse count. Callers that
    /// only need the correlation data (angles, results, decoy states) can use this
    /// directly; for absolute GC timestamps and rate limiting use `generate_batch()`.
    pub fn generate_correlation_batch(&mut self) -> Result<QkdBatch, ProtocolError> {
        // Ensure the simulator is in the correct state for this protocol.
        let (angles_vec, num_angles) = match &self.modulator_state {
            ModulatorState::Random => {
                let angles = &self.angles;
                (angles.as_slice(), angles.len() as u16)
            }
            _ => {
                return Err(ProtocolError::Role {
                    reason: "Modulator state must be Random for generating correlations."
                        .to_string(),
                });
            }
        };

        // Pre-calculate the probability lookup table for measurement outcomes.
        let overlap_probabilities = &OVERLAP_PROBABILITIES;

        // --- QBER Oscillation (using dedicated RNG) ---
        // We use a separate RNG so that changing QBER parameters doesn't
        // desynchronize the main RNG sequence used for angles and measurement results.
        let current_qb_err = if let Some(qber) = self.attack_qber {
            qber
        } else {
            match &self.qb_err {
                QberConfig::Fixed { value } => *value,
                QberConfig::Uniform { min, max } => {
                    self.qber_oscillation_rng.random_range(*min..=*max)
                }
                QberConfig::Gaussian { mean, std_dev } => {
                    // Box-Muller transform for normal distribution
                    let u1: f64 = self.qber_oscillation_rng.random();
                    let u2: f64 = self.qber_oscillation_rng.random();
                    let z0 = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
                    (mean + z0 * std_dev).clamp(0.0, 1.0)
                }
            }
        };

        // Convert the current QBER (a float from 0.0 to 1.0) to a u16 threshold for random comparison.
        let qber_threshold: u16 = (current_qb_err * (u16::MAX as f64)) as u16;

        // --- Random Number Generation (using main RNG) ---
        // These random numbers determine the choices and outcomes for the batch.
        // Since the RNG is seeded, both Alice's and Bob's simulators will generate
        // the identical streams of random numbers, ensuring their results are correlated.

        // Random numbers to select Alice's basis for each event.
        let mut alice_basis_rand = [0u16; BATCH];
        self.rng.fill(&mut alice_basis_rand);

        // Random numbers to select Bob's basis for each event.
        let mut bob_basis_rand = [0u16; BATCH];
        self.rng.fill(&mut bob_basis_rand);

        // Random numbers to determine the measurement outcome based on probability.
        let mut result_rand = [0u16; BATCH];
        self.rng.fill(&mut result_rand);

        // Random numbers to simulate the Quantum Bit Error Rate (QBER).
        let mut qber_rand = [0u16; BATCH];
        self.rng.fill(&mut qber_rand);

        // Detector statistics: which intensity a click came from, whether it was a
        // dark count, and how many pulse slots pass before the next one.
        let detector = self.detector_model();
        let decoy_enabled = self.decoy_states.is_some();

        let mut alice_state_index = [0u8; BATCH];
        let mut bob_state_index = [0u8; BATCH];
        let mut results = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut decoy_states = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut dark_counts = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut afterpulses = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut gc_values = [0u64; BATCH];
        let mut slot = 0u64;
        let mut filter_overrun = false;

        // Asymmetric protocol: bias the source towards the key basis and the
        // detector the opposite way, because sifting keeps a pulse only when the
        // two labels differ. `None` leaves the uniform draw untouched.
        let biased_bases = match self.source_key_basis_probability {
            Some(p) => {
                let (z, x) = basis_groups(angles_vec);
                if z.is_empty() || x.is_empty() {
                    return Err(ProtocolError::Role {
                        reason: format!(
                            "source_key_basis_probability needs angles in both bases, \
                             got {angles_vec:?}"
                        ),
                    });
                }
                if !(0.0..=1.0).contains(&p) {
                    return Err(ProtocolError::Role {
                        reason: format!("source_key_basis_probability must be in [0, 1], got {p}"),
                    });
                }
                Some((p, z, x))
            }
            None => None,
        };

        for i in 0..BATCH {
            let (alice_basis_index, bob_basis_index) = match &biased_bases {
                Some((p, z, x)) => (
                    biased_basis_index(alice_basis_rand[i], *p, z, x),
                    // Mirrored: the detector picks Z with probability 1 - p, so
                    // the pairs that survive sifting are overwhelmingly
                    // (source Z, detector X) — the key set.
                    biased_basis_index(bob_basis_rand[i], 1.0 - *p, z, x),
                ),
                None => (
                    (alice_basis_rand[i] % num_angles) as usize,
                    (bob_basis_rand[i] % num_angles) as usize,
                ),
            };

            // The next *reported* click. Candidates are drawn until one falls
            // inside the software gate; every candidate is a real avalanche, so a
            // rejected one still advances `slot` by its gap — it spends its dead
            // time and seeds the afterpulse tail the next candidate races against.
            // Rejections are therefore what turns the filter's error suppression
            // into a loss of count rate.
            let mut rejections = 0usize;
            let (click, intensity, is_dark) = loop {
                // When this click lands and what fired it. Both come from the same
                // draw: the cause is decided by which hazard won the race to end the
                // interval, so it cannot be sampled independently of the gap.
                let draws = ClickDraws::sample(&mut self.detector_rng);
                let click = detector.sample_click(draws.gap, &draws.afterpulse);
                slot += click.gap;

                // Which intensity Alice sent this click at. Drawn from the posterior
                // P(µ | click) ∝ p_µ·Q_µ, not the prior: the batch is generated in
                // click space, so labelling by the prior would give both intensities
                // the same count rate and destroy the decoy signal.
                // For an afterpulse this is the prior, not the posterior — see
                // `intensity_for_click`.
                let intensity = detector.intensity_for_click(click.afterpulse, draws.intensity);

                // Given the intensity, did the pulse actually arrive or did the
                // detector fire on its own? The dim intensity is missed more often, so
                // it collects the larger dark share — that is what lifts e_mu2 above
                // e_mu1 and leaves a real vacuum yield for the decoy bound to find.
                // An afterpulse has its own cause and is neither.
                let is_dark = !click.afterpulse && detector.is_dark_click(intensity, draws.dark);

                // A dark count or an afterpulse is spread over the whole hardware
                // gate and survives the software gate only with probability f; a
                // photon detection sits inside it by construction.
                if detector.passes_software_filter(click.afterpulse || is_dark, draws.filter) {
                    break (click, intensity, is_dark);
                }
                rejections += 1;
                if rejections >= MAX_FILTER_REJECTIONS {
                    // Only reachable for a configuration that cannot produce clicks
                    // at all (f at or near zero with no illumination). Report the
                    // click rather than spin forever, and say so afterwards.
                    filter_overrun = true;
                    break (click, intensity, is_dark);
                }
            };

            // Calculate the total angle. Angles are u8 offsets in a 128-step circle.
            // The configurable offset models the fixed phase shift introduced by
            // the source hardware without changing its wire setting codes.
            let total_angle_offset = (angles_vec[alice_basis_index] as u32
                + angles_vec[bob_basis_index] as u32
                + self.source_setting_offset.phase_steps() as u32)
                as u8
                & 127;

            let result = if is_dark || click.afterpulse {
                // Neither a dark count nor an afterpulse knows anything about
                // Alice's state: the outcome is uncorrelated, which costs 50 %
                // errors once the bases match.
                result_rand[i] & 1 == 1
            } else {
                // Determine the measurement result based on the total angle.
                // `overlap_probabilities` holds pre-calculated cos^2 values scaled to u16::MAX.
                // This value represents the probability of a '0' outcome.
                let probability_of_0 = overlap_probabilities[total_angle_offset as usize];
                let mut result = result_rand[i] > probability_of_0;

                // Simulate Quantum Bit Error Rate (QBER).
                if qber_rand[i] < qber_threshold {
                    result = !result;
                }
                result
            };

            alice_state_index[i] = alice_basis_index as u8;
            bob_state_index[i] = bob_basis_index as u8;
            results.set(i, result);
            dark_counts.set(i, is_dark);
            afterpulses.set(i, click.afterpulse);

            if decoy_enabled {
                // false = signal (mu1), true = decoy (mu2).
                decoy_states.set(i, intensity == detector::Intensity::Mu2);
            }
            // In non-decoy mode decoy_states[i] stays false.

            // `slot` already stands at this click: the gap of every candidate,
            // reported or filtered out, was added as it was drawn. Each gap
            // includes the dead time, so GC values can never land closer together
            // than the detector allows.
            gc_values[i] = slot;
        }

        if filter_overrun {
            tracing::warn!(
                "Software filter rejected {} clicks in a row: software_filter is too \
                 small for this operating point, and rejected clicks had to be \
                 reported to keep the batch flowing.",
                MAX_FILTER_REJECTIONS
            );
        }

        Ok(QkdBatch {
            gc_values,
            alice_state_index,
            bob_state_index,
            results,
            decoy_states,
            dark_counts,
            afterpulses,
        })
    }

    pub fn use_gcr_padding(&self) -> bool {
        self.use_gcr_padding
    }

    /// Reset time to now
    pub fn reset_time(&mut self) {
        self.now = Instant::now();
    }

    /// Initializes the simulator state for starting a generation sequence.
    /// Resets counters, sets the modulator state and moves every random stream to
    /// the next session seed.
    ///
    /// One side may have generated more batches than the other when the previous
    /// session ended, so the streams are not carried over. Alice and Bob stay
    /// correlated as long as both have started the same number of sessions.
    pub fn initialize_session(&mut self) -> Result<(), SimulationError> {
        tracing::info!("Simulator: Start session command received. Initializing for generation.");
        self.time_of_start = Some(Instant::now());
        self.modulator_state = ModulatorState::Random; // Ready to generate
        self.reset_time(); // Reset self.now for internal time calculations if any
        self.last_event_count = 0; // Reset event counter for the new session
        self.generated_batches = 0;
        // Advance rather than reuse the seed, so a new session never replays the
        // previous one.
        self.seed = self.seed.wrapping_add(1);
        self.rng = Pcg64Mcg::seed_from_u64(self.seed);
        self.qber_oscillation_rng = Pcg64Mcg::seed_from_u64(self.seed);
        self.detector_rng = detector_rng_for(self.seed);
        Ok(())
    }

    /// Stops the current generation sequence and resets state.
    pub fn setup_session_end(&mut self) -> Result<(), SimulationError> {
        tracing::info!("Simulator: Stop session command received. Halting generation.");
        self.modulator_state = ModulatorState::Idle;
        self.time_of_start = None;
        tracing::info!("Simulator modulator state changed to IDLE.");
        Ok(())
    }

    /// Generates one batch of correlated QKD events, applies rate limiting, and
    /// advances the internal event counter. This is the primitive the actor calls.
    pub fn generate_batch(&mut self) -> Result<QkdBatch, SimulationError> {
        if self.modulator_state != ModulatorState::Random {
            return Err(SimulationError::HardwareError {
                source: HardwareError::ModulatorStateNotSupported,
            });
        }

        let time_of_start = self.time_of_start.ok_or_else(|| HardwareError::Other {
            reason: "Simulator session not started (time_of_start is None).".to_string(),
        })?;

        let base_gc = self.hw.gc_offset + self.last_event_count;
        let mut batch = self.generate_correlation_batch().map_err(|e| {
            tracing::error!("generate_correlation_batch failed: {:?}", e);
            HardwareError::Other {
                reason: format!("generate_correlation_batch failed: {}", e),
            }
        })?;

        // The correlation batch numbers its events from the start of the batch.
        // Shift them onto the session's running pulse counter.
        for gc in batch.gc_values.iter_mut() {
            *gc += base_gc;
        }

        // Pulse slots this batch consumed, measured click-to-click. Sampling the
        // gaps rather than deriving a fixed stride means the inter-batch gap has
        // the same distribution as the intra-batch ones — no seam at the boundary.
        let batch_pulse_count = batch.gc_values[BATCH - 1] - base_gc;

        tracing::info!(
            "Simulator: Generating batch ({} items, {} pulses).",
            BATCH_SIZE,
            batch_pulse_count
        );

        // last_event_count tracks the total pulse count (= the running GC offset from
        // session start), so it grows at the laser repetition rate, not the click rate.
        self.last_event_count += batch_pulse_count;
        self.generated_batches += 1;

        // Rate limiting: target_time = pulse_count × pulse_distance ÷ speedup.
        // Because the pulse count now comes from the sampled gaps, the wall-clock
        // rate picks up the dead-time suppression for free.
        //
        // `speedup` only compresses the clock. Dividing here is what makes a
        // speedup of s equivalent to scaling pulse_distance and dead_time down by s:
        // every per-gate probability, the dark counts included, is untouched, so the
        // batches are identical to a real-time run and simply arrive s times sooner.
        // Applying it to the detector model instead would change the statistics
        // rather than the pace.
        let target_duration_from_start = Duration::from_secs_f64(
            self.last_event_count as f64 * self.hw.pulse_distance / self.effective_speedup(),
        );

        if self.rate_limiting_enabled && target_duration_from_start > Duration::ZERO {
            let elapsed_since_start = time_of_start.elapsed();
            if elapsed_since_start < target_duration_from_start {
                let sleep_duration = target_duration_from_start - elapsed_since_start;
                tracing::debug!("Rate limiting: sleeping for {:?}", sleep_duration);
                std::thread::sleep(sleep_duration);
            }
        }

        Ok(batch)
    }

    // set_angles remains for configuration purposes
    pub fn set_angles(&mut self, angles_config: [u8; 4]) -> Result<(), SimulationError> {
        self.angles = angles_config.to_vec(); // These are configuration angles (bases)
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::hardware::builder::HardwareBuilder;
    use crate::simulation::Simulator;
    use crate::simulation::builder::SimulatorBuilder;
    use crate::{BATCH_SIZE, OVERLAP_PROBABILITIES};
    use configs::backend::{DecoyStatesConfig, QberConfig, SourceSettingOffset};
    use rand::SeedableRng;
    use rand_pcg::Pcg64Mcg;

    const PULSE_DISTANCE: f64 = 1e-8;
    const DEAD_TIME: f64 = 10e-6;
    /// 10 µs of dead time at a 10 ns pulse period.
    const DEAD_SLOTS: u64 = 1000;

    /// A detector with no software filter, so its gain, gap and dark-count
    /// statistics are the closed forms of the model itself rather than the thinned
    /// ones the shipped default reports.
    fn detector_sim(eta: f64, dark_count_probability: f64, qber: f64) -> Simulator {
        SimulatorBuilder::new()
            .with_hardware(
                HardwareBuilder::new()
                    .with_pulse_distance(PULSE_DISTANCE)
                    .build(),
            )
            .with_angles(vec![0, 32, 96, 64])
            .with_qb_err(QberConfig::Fixed { value: qber })
            .with_eta(eta)
            .with_dead_time(DEAD_TIME)
            .with_dark_count_probability(dark_count_probability)
            .with_software_filter(1.0)
            .with_rate_limiter(false)
            .build()
    }

    /// The reference detector's own operating point: 80 MHz gating, 4.19 µs dead
    /// time, the measured afterpulse hazard and an illumination matched to the
    /// fitted uncorrelated hazard `p_uc = 6.03e-5`. `software_filter` is the
    /// acceptance `f`; there are no dark counts, so afterpulses are the only noise.
    fn reference_sim(software_filter: f64) -> Simulator {
        SimulatorBuilder::new()
            .with_hardware(HardwareBuilder::new().with_pulse_distance(12.5e-9).build())
            .with_angles(vec![0, 32, 96, 64])
            .with_qb_err(QberConfig::Fixed { value: 0.0 })
            .with_eta(6.0253e-5)
            .with_dead_time(4.1875e-6)
            .with_dark_count_probability(0.0)
            .with_afterpulse(configs::backend::reference_afterpulse())
            .with_software_filter(software_filter)
            .with_rate_limiter(false)
            .build()
    }

    /// Afterpulse share of the reported clicks and their mean spacing in slots.
    fn click_stats(sim: &mut Simulator, batches: usize) -> (f64, f64) {
        sim.initialize_session().unwrap();
        let (mut clicks, mut afterpulses) = (0usize, 0usize);
        let (mut first, mut last) = (0u64, 0u64);
        for b in 0..batches {
            let batch = sim.generate_batch().unwrap();
            clicks += BATCH_SIZE;
            afterpulses += batch.afterpulses.count_ones();
            if b == 0 {
                first = batch.gc_values[0];
            }
            last = batch.gc_values[BATCH_SIZE - 1];
        }

        (
            afterpulses as f64 / clicks as f64,
            (last - first) as f64 / (clicks - 1) as f64,
        )
    }

    /// Collect the GC values of `batches` consecutive batches from one session.
    fn gc_series(sim: &mut Simulator, batches: usize) -> Vec<u64> {
        sim.initialize_session().unwrap();
        let mut all = Vec::with_capacity(batches * BATCH_SIZE);
        for _ in 0..batches {
            all.extend_from_slice(&sim.generate_batch().unwrap().gc_values);
        }
        all
    }

    /// No two detections may land closer than the dead time — including across the
    /// batch boundary, where the old fixed-stride model left an artificial gap.
    #[test]
    fn gc_values_never_violate_the_dead_time() {
        let mut sim = detector_sim(0.1, 1e-6, 0.0);
        let gcs = gc_series(&mut sim, 8);

        for window in gcs.windows(2) {
            let gap = window[1] - window[0];
            assert!(
                gap > DEAD_SLOTS,
                "gap {gap} between GC {} and {} is inside the {DEAD_SLOTS}-slot dead time",
                window[0],
                window[1]
            );
        }
    }

    /// Gaps must be exponentially spread above the dead-time floor, not a fixed
    /// stride. The old model emitted one constant `gc_step` for a whole batch.
    #[test]
    fn gc_gaps_are_distributed_not_a_fixed_stride() {
        let mut sim = detector_sim(0.01, 0.0, 0.0);
        let gcs = gc_series(&mut sim, 4);

        let gaps: Vec<u64> = gcs.windows(2).map(|w| w[1] - w[0]).collect();
        let distinct = gaps.iter().collect::<std::collections::HashSet<_>>().len();
        assert!(
            distinct > 100,
            "only {distinct} distinct gaps: the arrival process is not being sampled"
        );

        // Mean gap is dead_slots + 1/p, with p the per-slot click probability.
        let mean = gaps.iter().sum::<u64>() as f64 / gaps.len() as f64;
        let expected = DEAD_SLOTS as f64 + 1.0 / 0.01;
        assert!(
            (mean / expected - 1.0).abs() < 0.05,
            "mean gap {mean} deviates from the expected {expected}"
        );
    }

    /// However bright the source, the detector cannot count faster than 1/dead_time.
    #[test]
    fn count_rate_saturates_at_the_dead_time_limit() {
        // eta = 1: every live slot would click if the detector were free.
        let mut sim = detector_sim(1.0, 0.0, 0.0);
        let gcs = gc_series(&mut sim, 4);

        let span_seconds = (gcs[gcs.len() - 1] - gcs[0]) as f64 * PULSE_DISTANCE;
        let rate = (gcs.len() - 1) as f64 / span_seconds;
        let saturation = 1.0 / DEAD_TIME;

        assert!(
            (rate / saturation - 1.0).abs() < 0.01,
            "rate {rate} cps should saturate at {saturation} cps"
        );
    }

    /// Dark counts must show up at the rate the configuration asks for. The share of
    /// clicks that are dark is d·(1−R)/Q per live slot, with d = rate × pulse period.
    #[test]
    fn dark_counts_appear_at_the_configured_rate() {
        let eta = 1e-3;
        // 1e-2 of darks per gate against a 1e-3 signal click probability: a large but
        // representative share, big enough to measure over a few batches.
        let dark_count_probability = 1e-2;
        let mut sim = detector_sim(eta, dark_count_probability, 0.0);

        sim.initialize_session().unwrap();
        let (mut dark, mut total) = (0usize, 0usize);
        for _ in 0..8 {
            let batch = sim.generate_batch().unwrap();
            dark += batch.dark_counts.count_ones();
            total += BATCH_SIZE;
        }

        let d = dark_count_probability;
        let q = eta + d - eta * d;
        let expected = d * (1.0 - eta) / q;
        let observed = dark as f64 / total as f64;

        assert!(
            (observed - expected).abs() < 0.02,
            "dark share {observed} deviates from the expected {expected}"
        );
    }

    /// Dark counts are configured per gate, so the same number describes the same
    /// detector whatever clock it is gated at: changing `pulse_distance` leaves every
    /// per-gate statistic — the dark share and the mean gap in gates — untouched, and
    /// only the counts per *second* move, with the clock.
    ///
    /// A rate in counts per second could not do that: it would have to be rescaled by
    /// hand whenever `pulse_distance` or `speedup` changed, and every value in a
    /// config file would silently mean a different detector.
    #[test]
    fn dark_counts_are_configured_per_gate_not_per_second() {
        let per_gate = |pulse_distance: f64| {
            let mut sim = SimulatorBuilder::new()
                .with_hardware(
                    HardwareBuilder::new()
                        .with_pulse_distance(pulse_distance)
                        .build(),
                )
                .with_angles(vec![0, 32, 96, 64])
                .with_qb_err(QberConfig::Fixed { value: 0.0 })
                .with_eta(1e-3)
                // No dead time: it is configured in seconds, so it is the one
                // parameter that does depend on the clock.
                .with_dead_time(0.0)
                .with_dark_count_probability(1e-2)
                .with_software_filter(1.0)
                .with_rate_limiter(false)
                .build();

            sim.initialize_session().unwrap();
            let (mut dark, mut clicks, mut span) = (0usize, 0usize, 0u64);
            for _ in 0..4 {
                let batch = sim.generate_batch().unwrap();
                dark += batch.dark_counts.count_ones();
                clicks += BATCH_SIZE;
                span = batch.gc_values[BATCH_SIZE - 1];
            }
            (
                dark as f64 / clicks as f64,
                span as f64 / clicks as f64,
                clicks as f64 / (span as f64 * pulse_distance),
            )
        };

        // 80 MHz gating against 100 MHz: 1.25x the gates per second.
        let (share, gap, cps) = per_gate(12.5e-9);
        let (fast_share, fast_gap, fast_cps) = per_gate(1e-8);

        assert!(
            (share - fast_share).abs() < 0.01 && (gap / fast_gap - 1.0).abs() < 0.05,
            "per-gate statistics moved with the clock: {share}/{gap} vs {fast_share}/{fast_gap}"
        );
        assert!(
            (fast_cps / cps - 1.25).abs() < 0.05,
            "counts per second {fast_cps} vs {cps} should follow the gate rate"
        );
    }

    /// A dark count fires without knowing Alice's state, so on a correlated angle
    /// pair it is wrong half the time. With QBER configured to zero, every sifted
    /// error must therefore be a dark count, and the error rate must be half the
    /// dark share.
    #[test]
    fn dark_counts_are_the_only_error_source_at_zero_qber() {
        let eta = 1e-3;
        let mut sim = detector_sim(eta, 1e-2, 0.0);
        let angles = sim.angles.clone();

        sim.initialize_session().unwrap();
        let (mut sifted, mut errors, mut dark_sifted) = (0usize, 0usize, 0usize);
        for _ in 0..8 {
            let batch = sim.generate_batch().unwrap();
            for i in 0..BATCH_SIZE {
                let a = angles[batch.alice_state_index[i] as usize] as u32;
                let b = angles[batch.bob_state_index[i] as usize] as u32;
                let offset = ((a + b + 32) as u8 & 127) as usize;

                // Correlated pairs are the ones with a deterministic outcome.
                let expected = match OVERLAP_PROBABILITIES[offset] {
                    0 => true,
                    u16::MAX => false,
                    _ => continue,
                };

                sifted += 1;
                if batch.dark_counts[i] {
                    dark_sifted += 1;
                }
                if batch.results[i] != expected {
                    assert!(
                        batch.dark_counts[i],
                        "a photon detection erred at zero configured QBER"
                    );
                    errors += 1;
                }
            }
        }

        let qber = errors as f64 / sifted as f64;
        let expected_qber = 0.5 * dark_sifted as f64 / sifted as f64;
        assert!(
            (qber - expected_qber).abs() < 0.02,
            "sifted QBER {qber} should be half the dark share {expected_qber}"
        );
    }

    /// The dim intensity is missed more often, so it collects proportionally more
    /// dark counts and ends up with the higher error rate. That gap is the physics
    /// the decoy bound exists to exploit, and the old model could not produce it.
    #[test]
    fn decoy_dim_intensity_carries_the_higher_error_rate() {
        let ds = DecoyStatesConfig {
            mu1: 0.5,
            mu2: 0.1,
            p1: 0.7,
        };
        let eta = 1e-3;
        // Chosen so the per-gate dark probability sits between R2 and R1: both
        // intensities then collect a measurable, and clearly different, dark share.
        let dark_count_probability = 3e-4;
        let mut sim = SimulatorBuilder::new()
            .with_hardware(
                HardwareBuilder::new()
                    .with_pulse_distance(PULSE_DISTANCE)
                    .build(),
            )
            .with_angles(vec![0, 32, 96, 64])
            .with_qb_err(QberConfig::Fixed { value: 0.0 })
            .with_eta(eta)
            .with_dead_time(DEAD_TIME)
            .with_dark_count_probability(dark_count_probability)
            .with_decoy_states(Some(ds.clone()))
            // Unfiltered: the asymmetry under test is the one the model produces,
            // before the software gate thins the dark counts out of it.
            .with_software_filter(1.0)
            .with_rate_limiter(false)
            .build();

        sim.initialize_session().unwrap();
        // [mu1, mu2] tallies of clicks and of dark clicks.
        let (mut clicks, mut dark) = ([0usize; 2], [0usize; 2]);
        for _ in 0..8 {
            let batch = sim.generate_batch().unwrap();
            for i in 0..BATCH_SIZE {
                let slot = batch.decoy_states[i] as usize;
                clicks[slot] += 1;
                if batch.dark_counts[i] {
                    dark[slot] += 1;
                }
            }
        }

        let share = |k: usize| dark[k] as f64 / clicks[k] as f64;
        assert!(
            share(1) > share(0) + 0.2,
            "mu2 dark share {} must clearly exceed mu1's {}",
            share(1),
            share(0)
        );

        // Counts must still split as p_mu·Q_mu, now with the dark counts folded in.
        let d = dark_count_probability;
        let gain = |mu: f64| {
            let r = 1.0 - (-mu * eta).exp();
            r + d - r * d
        };
        let (q1, q2) = (gain(ds.mu1), gain(ds.mu2));
        let expected = ds.p1 * q1 / (ds.p1 * q1 + (1.0 - ds.p1) * q2);
        let observed = clicks[0] as f64 / (clicks[0] + clicks[1]) as f64;
        assert!(
            (observed - expected).abs() < 0.02,
            "mu1 click share {observed} deviates from the expected {expected}"
        );
    }

    /// End to end at the reference operating point: 80 MHz gating, 4.19 µs dead
    /// time, the measured afterpulse hazard and an illumination matched to the
    /// fitted uncorrelated hazard. The batches must then show what the detector
    /// showed — 45 % of clicks afterpulses — and, since an afterpulse carries no
    /// information about Alice's bit, half of those must land as sifted errors
    /// even with the configured QBER at zero.
    ///
    /// That ~22 % is the honest error floor of this detector before software
    /// filtering, and the reason the report treats afterpulsing as the dominant
    /// term in the error budget rather than a correction.
    #[test]
    fn afterpulses_are_the_error_budget_at_the_reference_operating_point() {
        // f = 1: this is the floor the software filter exists to get under, so it has
        // to be measured without it. See
        // `software_filter_brings_the_afterpulse_qber_below_the_bb84_limit`.
        let mut sim = reference_sim(1.0);
        let angles = sim.angles.clone();

        sim.initialize_session().unwrap();
        let (mut clicks, mut afterpulses) = (0usize, 0usize);
        let (mut sifted, mut errors, mut sifted_ap, mut stray) = (0usize, 0usize, 0usize, 0usize);
        for _ in 0..16 {
            let batch = sim.generate_batch().unwrap();
            clicks += BATCH_SIZE;
            afterpulses += batch.afterpulses.count_ones();
            for i in 0..BATCH_SIZE {
                assert!(
                    !(batch.afterpulses[i] && batch.dark_counts[i]),
                    "a click must have one cause"
                );

                let a = angles[batch.alice_state_index[i] as usize] as u32;
                let b = angles[batch.bob_state_index[i] as usize] as u32;
                let offset = ((a + b + 32) as u8 & 127) as usize;
                let expected = match OVERLAP_PROBABILITIES[offset] {
                    0 => true,
                    u16::MAX => false,
                    _ => continue,
                };

                sifted += 1;
                if batch.afterpulses[i] {
                    sifted_ap += 1;
                }
                if batch.results[i] != expected {
                    errors += 1;
                    if !batch.afterpulses[i] {
                        // A photon detection can only err on the 1-in-65536 tie in
                        // the u16 outcome comparison, not from any detector effect.
                        stray += 1;
                    }
                }
            }
        }

        let share = afterpulses as f64 / clicks as f64;
        assert!(
            (share - 0.4483).abs() < 0.02,
            "afterpulse share {share} should match the measured 0.45"
        );

        assert!(
            (stray as f64) < 1e-3 * sifted as f64,
            "{stray} of {sifted} sifted errors came from something other than an afterpulse"
        );

        let qber = errors as f64 / sifted as f64;
        let expected = 0.5 * sifted_ap as f64 / sifted as f64;
        assert!(
            (qber - expected).abs() < 0.02,
            "sifted QBER {qber} should be half the afterpulse share {expected}"
        );
        assert!(qber > 0.15, "QBER {qber} should sit near the 22 % floor");
    }

    /// The software filter is a Bernoulli thinning of the *noise* only, and it is
    /// paid for in count rate.
    ///
    /// Per candidate click the acceptance probability is `1 − (1−f)·a`, with `a` the
    /// unfiltered afterpulse share (afterpulses are the only noise at this operating
    /// point). Two things follow, and both are checked against the unfiltered run:
    ///
    /// - of the reported clicks only `f·a / accept` are afterpulses, so the 45 %
    ///   afterpulse share of the raw stream falls to 17 %;
    /// - a rejected candidate still spent its dead time and its gap, so the mean
    ///   spacing of the reported clicks grows by exactly `1/accept` — the count rate
    ///   drops by a third at `f = 0.25`, which is what timing filtering costs.
    #[test]
    fn software_filter_thins_the_noise_and_costs_count_rate() {
        const F: f64 = 0.25;
        let (share, mean) = click_stats(&mut reference_sim(1.0), 16);
        let (filtered_share, filtered_mean) = click_stats(&mut reference_sim(F), 16);

        let accept = 1.0 - (1.0 - F) * share;
        assert!(
            (accept - 0.664).abs() < 0.01,
            "acceptance {accept} at a {share} afterpulse share"
        );

        let expected_share = F * share / accept;
        assert!(
            (filtered_share / expected_share - 1.0).abs() < 0.05,
            "filtered afterpulse share {filtered_share} deviates from {expected_share}"
        );
        assert!(filtered_share < 0.2 && share > 0.4);

        let expected_mean = mean / accept;
        assert!(
            (filtered_mean / expected_mean - 1.0).abs() < 0.05,
            "filtered mean spacing {filtered_mean} deviates from {expected_mean}"
        );
    }

    /// The report's reason for filtering: at the reference operating point
    /// afterpulsing alone puts a ~22 % floor under the QBER, well above the ~11 %
    /// BB84 limit, and dividing the afterpulse contribution by `f` is what brings it
    /// back under. Filtering is not a refinement here, it is what makes the
    /// operating point usable at all.
    #[test]
    fn software_filter_brings_the_afterpulse_qber_below_the_bb84_limit() {
        let mut sim = reference_sim(0.25);
        let angles = sim.angles.clone();

        sim.initialize_session().unwrap();
        let (mut sifted, mut errors, mut sifted_ap) = (0usize, 0usize, 0usize);
        for _ in 0..16 {
            let batch = sim.generate_batch().unwrap();
            for i in 0..BATCH_SIZE {
                let a = angles[batch.alice_state_index[i] as usize] as u32;
                let b = angles[batch.bob_state_index[i] as usize] as u32;
                let offset = ((a + b + 32) as u8 & 127) as usize;
                let expected = match OVERLAP_PROBABILITIES[offset] {
                    0 => true,
                    u16::MAX => false,
                    _ => continue,
                };

                sifted += 1;
                sifted_ap += batch.afterpulses[i] as usize;
                errors += (batch.results[i] != expected) as usize;
            }
        }

        // The afterpulses that survive the filter still err half the time — the
        // filter removes errors by removing the clicks that carry them, not by
        // correcting them.
        let qber = errors as f64 / sifted as f64;
        let expected = 0.5 * sifted_ap as f64 / sifted as f64;
        assert!(
            (qber - expected).abs() < 0.02,
            "sifted QBER {qber} should be half the surviving afterpulse share {expected}"
        );
        assert!(
            qber < 0.11,
            "QBER {qber} is still above the BB84 limit the filter exists to get under"
        );
        assert!(
            qber > 0.05,
            "QBER {qber} is too low to be the 8 % the filter should leave"
        );
    }

    /// Dark counts are flat across the hardware gate for the same reason
    /// afterpulses are, so the filter thins them by the same factor.
    /// `dark_count_probability` therefore keeps meaning the click probability over the
    /// *full* gate, the way it is measured, with `f` applied on top.
    #[test]
    fn software_filter_thins_dark_counts_the_same_way() {
        const F: f64 = 0.25;
        let eta = 1e-3;
        // 1e-2 of darks per gate against a 1e-3 signal click probability: darks
        // dominate, so the thinning shows up in the share and not just in the noise.
        let dark_count_probability = 1e-2;
        let sim_at = |software_filter: f64| {
            SimulatorBuilder::new()
                .with_hardware(
                    HardwareBuilder::new()
                        .with_pulse_distance(PULSE_DISTANCE)
                        .build(),
                )
                .with_angles(vec![0, 32, 96, 64])
                .with_qb_err(QberConfig::Fixed { value: 0.0 })
                .with_eta(eta)
                .with_dead_time(DEAD_TIME)
                .with_dark_count_probability(dark_count_probability)
                .with_software_filter(software_filter)
                .with_rate_limiter(false)
                .build()
        };

        let dark_share = |software_filter: f64| {
            let mut sim = sim_at(software_filter);
            sim.initialize_session().unwrap();
            let (mut dark, mut total) = (0usize, 0usize);
            for _ in 0..8 {
                dark += sim.generate_batch().unwrap().dark_counts.count_ones();
                total += BATCH_SIZE;
            }
            dark as f64 / total as f64
        };

        // Unfiltered: d·(1−R)/Q of the clicks are dark, as before the filter existed.
        let d = dark_count_probability;
        let q = eta + d - eta * d;
        let unfiltered = d * (1.0 - eta) / q;
        assert!((dark_share(1.0) - unfiltered).abs() < 0.02);

        // Filtered: the same thinning as any other noise.
        let accept = 1.0 - (1.0 - F) * unfiltered;
        let expected = F * unfiltered / accept;
        let observed = dark_share(F);
        assert!(
            (observed - expected).abs() < 0.02,
            "filtered dark share {observed} deviates from the expected {expected}"
        );
        assert!(observed < unfiltered - 0.1);
    }

    /// `f = 0` is a legal setting — an infinitely narrow software gate — and means a
    /// perfect filter: only photon detections are reported, and the noise clicks are
    /// paid for in dead time without ever being seen.
    #[test]
    fn a_perfect_filter_reports_only_photon_detections() {
        let mut sim = reference_sim(0.0);
        sim.dark_count_probability = 1.25e-3;

        sim.initialize_session().unwrap();
        let mut previous = 0u64;
        for _ in 0..4 {
            let batch = sim.generate_batch().unwrap();
            assert_eq!(batch.afterpulses.count_ones(), 0);
            assert_eq!(batch.dark_counts.count_ones(), 0);
            for gc in batch.gc_values {
                assert!(gc > previous, "GC values must still strictly increase");
                previous = gc;
            }
        }
    }

    /// A detector that can report nothing at all — a perfect filter with no
    /// illumination, so every click is a dark count and every dark count is
    /// rejected — must still hand its consumer a batch instead of spinning forever.
    #[test]
    fn an_impossible_filter_still_delivers_a_batch() {
        let mut sim = SimulatorBuilder::new()
            .with_hardware(
                HardwareBuilder::new()
                    .with_pulse_distance(PULSE_DISTANCE)
                    .build(),
            )
            .with_angles(vec![0, 32, 96, 64])
            .with_eta(0.0)
            .with_dead_time(DEAD_TIME)
            .with_dark_count_probability(1e-3)
            .with_software_filter(0.0)
            .with_rate_limiter(false)
            .build();

        sim.initialize_session().unwrap();
        let batch = sim.generate_batch().unwrap();
        // Reported under protest, so they are labelled for what they are.
        assert_eq!(batch.dark_counts.count_ones(), BATCH_SIZE);
        for window in batch.gc_values.windows(2) {
            assert!(window[1] > window[0]);
        }
    }

    /// `f = 1` is the unfiltered detector: every candidate click is reported, so the
    /// stream is the one the simulator produced before the filter existed. An
    /// acceptance above 1 is clamped back to it rather than being allowed to change
    /// the stream, and the configured default visibly does filter.
    #[test]
    fn unfiltered_acceptance_leaves_the_batches_untouched() {
        let batches_at = |software_filter: f64| {
            let mut sim = reference_sim(software_filter);
            sim.initialize_session().unwrap();
            (0..4)
                .map(|_| sim.generate_batch().unwrap())
                .collect::<Vec<_>>()
        };

        let unfiltered = batches_at(1.0);
        let clamped = batches_at(1.5);
        let default = batches_at(configs::backend::DEFAULT_SOFTWARE_FILTER);

        for (i, plain) in unfiltered.iter().enumerate() {
            assert_eq!(plain.gc_values, clamped[i].gc_values);
            assert_eq!(plain.results, clamped[i].results);
            assert_eq!(plain.afterpulses, clamped[i].afterpulses);
        }
        assert_ne!(
            unfiltered[0].gc_values, default[0].gc_values,
            "the default acceptance is supposed to filter"
        );
    }

    /// Afterpulsing is caused by an *earlier* avalanche, so the intensity drawn for
    /// the slot it lands in is still a fresh coin toss: afterpulse clicks must
    /// split between the intensities as the prior, not as the click posterior.
    ///
    /// This is the property that keeps decoy estimation meaningful. Because the
    /// afterpulse background is common to both intensities instead of tracking
    /// their brightness, it behaves like an inflated vacuum yield rather than
    /// corrupting the photon-number structure the decoy bound rests on.
    #[test]
    fn afterpulse_clicks_follow_the_intensity_prior() {
        let ds = DecoyStatesConfig {
            mu1: 0.5,
            mu2: 0.1,
            p1: 0.7,
        };
        let mut sim = SimulatorBuilder::new()
            .with_hardware(HardwareBuilder::new().with_pulse_distance(12.5e-9).build())
            .with_angles(vec![0, 32, 96, 64])
            .with_qb_err(QberConfig::Fixed { value: 0.0 })
            .with_eta(2e-4)
            .with_dead_time(4.1875e-6)
            .with_dark_count_probability(0.0)
            .with_decoy_states(Some(ds.clone()))
            .with_afterpulse(configs::backend::reference_afterpulse())
            // Unfiltered, to keep all the afterpulse clicks the labelling rule is
            // measured on. The filter thins them regardless of intensity, so it
            // cannot change the split either way.
            .with_software_filter(1.0)
            .with_rate_limiter(false)
            .build();

        sim.initialize_session().unwrap();
        // [ordinary, afterpulse] tallies of clicks and of mu1 clicks.
        let (mut clicks, mut mu1) = ([0usize; 2], [0usize; 2]);
        for _ in 0..16 {
            let batch = sim.generate_batch().unwrap();
            for i in 0..BATCH_SIZE {
                let kind = batch.afterpulses[i] as usize;
                clicks[kind] += 1;
                // decoy_states: false = mu1 (signal), true = mu2.
                mu1[kind] += !batch.decoy_states[i] as usize;
            }
        }

        let r = |mu: f64| 1.0 - (-mu * 2e-4f64).exp();
        let posterior = ds.p1 * r(ds.mu1) / (ds.p1 * r(ds.mu1) + (1.0 - ds.p1) * r(ds.mu2));
        let share = |k: usize| mu1[k] as f64 / clicks[k] as f64;

        assert!(
            (share(1) - ds.p1).abs() < 0.02,
            "afterpulse clicks split {} mu1, the prior is {}",
            share(1),
            ds.p1
        );
        assert!(
            (share(0) - posterior).abs() < 0.02,
            "ordinary clicks split {} mu1, the posterior is {posterior}",
            share(0)
        );
        assert!(posterior > ds.p1 + 0.1, "the two must be distinguishable");
    }

    /// A speedup must change only the pace, never the physics: the same seed has to
    /// produce byte-identical batches at any speedup, so a sped-up session is
    /// exactly the data a real-time session would have yielded given more time.
    #[test]
    fn speedup_leaves_the_generated_data_identical() {
        let batches_at = |speedup: f64| {
            let mut sim = SimulatorBuilder::new()
                .with_hardware(
                    HardwareBuilder::new()
                        .with_pulse_distance(PULSE_DISTANCE)
                        .build(),
                )
                .with_angles(vec![0, 32, 96, 64])
                .with_qb_err(QberConfig::Fixed { value: 0.05 })
                .with_eta(0.01)
                .with_dead_time(DEAD_TIME)
                .with_dark_count_probability(1e-3)
                .with_speedup(speedup)
                .with_rate_limiter(false)
                .build();

            sim.initialize_session().unwrap();
            (0..4)
                .map(|_| sim.generate_batch().unwrap())
                .collect::<Vec<_>>()
        };

        let real_time = batches_at(1.0);
        let fast = batches_at(100.0);

        for (slow, quick) in real_time.iter().zip(fast.iter()) {
            assert_eq!(slow.gc_values, quick.gc_values, "GC values must not move");
            assert_eq!(slow.results, quick.results);
            assert_eq!(slow.alice_state_index, quick.alice_state_index);
            assert_eq!(slow.bob_state_index, quick.bob_state_index);
            assert_eq!(slow.decoy_states, quick.decoy_states);
            assert_eq!(slow.dark_counts, quick.dark_counts);
        }
    }

    /// Zeroing both detector effects reproduces the previous loss-only behaviour:
    /// a constant stride of 1/eta pulses between clicks.
    #[test]
    fn disabled_detector_effects_leave_a_plain_thinned_stream() {
        let mut sim = detector_sim(0.5, 0.0, 0.0);
        sim.dead_time = 0.0;
        let gcs = gc_series(&mut sim, 2);

        for window in gcs.windows(2) {
            assert!(window[1] > window[0], "GC values must strictly increase");
        }

        let mean = (gcs[gcs.len() - 1] - gcs[0]) as f64 / (gcs.len() - 1) as f64;
        assert!(
            (mean - 2.0).abs() < 0.1,
            "mean gap {mean} should be 1/eta = 2 slots"
        );
    }

    #[test]
    fn session_restart_resynchronizes_unequal_streams_without_replay() {
        let make_simulator = || {
            SimulatorBuilder::new()
                .with_angles(vec![0, 32, 64, 96])
                .with_rng(Pcg64Mcg::seed_from_u64(42))
                .with_seed(42)
                .with_qb_err(QberConfig::Uniform {
                    min: 0.01,
                    max: 0.10,
                })
                .with_rate_limiter(false)
                .build()
        };
        let mut alice = make_simulator();
        let mut bob = make_simulator();

        alice.initialize_session().unwrap();
        bob.initialize_session().unwrap();
        let first_batch = alice.generate_batch().unwrap();
        assert_eq!(first_batch, bob.generate_batch().unwrap());
        // Bob runs ahead before the session stops.
        for _ in 0..5 {
            bob.generate_batch().unwrap();
        }

        for simulator in [&mut alice, &mut bob] {
            simulator.setup_session_end().unwrap();
            simulator.initialize_session().unwrap();
        }
        let second_batch = alice.generate_batch().unwrap();

        assert_eq!(second_batch, bob.generate_batch().unwrap());
        assert_ne!(
            first_batch.alice_state_index, second_batch.alice_state_index,
            "A session restart must not replay the first random batch"
        );
    }

    #[test]
    fn discarding_missing_batches_resynchronizes_random_streams() {
        let make_simulator = || {
            SimulatorBuilder::new()
                .with_angles(vec![0, 32, 64, 96])
                .with_rng(Pcg64Mcg::seed_from_u64(42))
                .with_seed(42)
                .with_qb_err(QberConfig::Uniform {
                    min: 0.01,
                    max: 0.10,
                })
                .with_rate_limiter(false)
                .build()
        };
        let mut ahead = make_simulator();
        let mut lagging = make_simulator();

        ahead.initialize_session().unwrap();
        lagging.initialize_session().unwrap();
        for _ in 0..5 {
            ahead.generate_batch().unwrap();
        }

        let ahead_progress = ahead.generation_progress();
        let lagging_progress = lagging.generation_progress();
        let missing_batches = ahead_progress.batch_count - lagging_progress.batch_count;
        lagging.discard_batches(missing_batches).unwrap();

        assert_eq!(ahead.generation_progress(), lagging.generation_progress());
        assert_eq!(
            ahead.generate_correlation_batch().unwrap(),
            lagging.generate_correlation_batch().unwrap()
        );
    }

    #[test]
    fn source_setting_offset_does_not_change_fifo_setting_codes() {
        let make_simulator = |source_setting_offset| {
            SimulatorBuilder::new()
                .with_angles(vec![0; 4])
                .with_source_setting_offset(source_setting_offset)
                .with_rng(Pcg64Mcg::seed_from_u64(42))
                .with_seed(42)
                .with_qb_err(QberConfig::Fixed { value: 0.0 })
                .build()
        };
        let mut no_offset = make_simulator(SourceSettingOffset::None);
        let mut half_turn = make_simulator(SourceSettingOffset::HalfTurn);

        no_offset.initialize_session().unwrap();
        half_turn.initialize_session().unwrap();
        let no_offset_batch = no_offset.generate_correlation_batch().unwrap();
        let half_turn_batch = half_turn.generate_correlation_batch().unwrap();

        assert_eq!(
            no_offset_batch.to_alice_fifo(),
            half_turn_batch.to_alice_fifo()
        );
        assert_eq!(
            no_offset_batch.to_bob_angle_fifo(),
            half_turn_batch.to_bob_angle_fifo()
        );
        assert_ne!(no_offset_batch.results, half_turn_batch.results);
    }

    #[test]
    fn detected_intensities_are_conditioned_on_their_click_probabilities() {
        let decoy_states = DecoyStatesConfig {
            mu1: 0.5,
            mu2: 0.1,
            p1: 0.7,
        };
        let eta = 0.1;
        let expected_signal_probability = decoy_states.p1 * (1.0 - (-decoy_states.mu1 * eta).exp())
            / (decoy_states.p1 * (1.0 - (-decoy_states.mu1 * eta).exp())
                + (1.0 - decoy_states.p1) * (1.0 - (-decoy_states.mu2 * eta).exp()));
        let mut simulator = SimulatorBuilder::new()
            .with_angles(vec![0, 32, 64, 96])
            .with_eta(eta)
            .with_decoy_states(Some(decoy_states))
            .build();
        simulator.initialize_session().unwrap();

        let mut signal_count = 0;
        let mut event_count = 0;
        for _ in 0..200 {
            let batch = simulator.generate_correlation_batch().unwrap();
            signal_count += batch.decoy_states.iter().filter(|bit| !**bit).count();
            event_count += batch.decoy_states.len();
        }
        let measured_signal_probability = signal_count as f64 / event_count as f64;

        assert!((measured_signal_probability - expected_signal_probability).abs() < 0.01);
        assert!(
            (measured_signal_probability - 0.7).abs() > 0.1,
            "detected intensities must not follow the unconditioned source probability"
        );
    }

    #[test]
    fn decoy_intensities_determine_the_average_count_rate() {
        let (mu1, mu2, p1, eta) = (0.5_f64, 0.1_f64, 0.7_f64, 0.1_f64);
        let click_probability =
            p1 * (1.0 - (-mu1 * eta).exp()) + (1.0 - p1) * (1.0 - (-mu2 * eta).exp());
        let mut sim = detector_sim(eta, 0.0, 0.0);
        sim.dead_time = 0.0;
        sim.decoy_states = Some(DecoyStatesConfig { mu1, mu2, p1 });
        let gcs = gc_series(&mut sim, 16);

        let mean = (gcs[gcs.len() - 1] - gcs[0]) as f64 / (gcs.len() - 1) as f64;
        assert!((mean * click_probability - 1.0).abs() < 0.05);
    }

    #[test]
    fn test_under_attack_qber() {
        let make_simulator = || {
            SimulatorBuilder::new()
                .with_angles(vec![0, 32, 64, 96])
                .with_qb_err(QberConfig::Fixed { value: 0.0 })
                .build()
        };
        let mut sim = make_simulator();
        let mut control = make_simulator();

        sim.initialize_session().unwrap();
        control.initialize_session().unwrap();
        sim.start_attack(0.5);
        let results_attack = sim.generate_correlation_batch().unwrap().results;
        let results_control = control.generate_correlation_batch().unwrap().results;

        let mut diffs = 0;
        for i in 0..1024 {
            if results_control[i] != results_attack[i] {
                diffs += 1;
            }
        }

        let calculated_qber = diffs as f64 / 1024.0;
        tracing::info!("Calculated attack QBER: {}", calculated_qber);

        // With 1024 samples, QBER should be around 0.5.
        assert!(
            calculated_qber > 0.4 && calculated_qber < 0.6,
            "Attack QBER should be around 0.5, got {}",
            calculated_qber
        );

        assert!(sim.attack_qber.is_some());
        sim.stop_attack();
        assert!(sim.attack_qber.is_none());
    }
}

#[cfg(test)]
mod angle_diagnostics {
    use crate::hardware::builder::HardwareBuilder;
    use crate::simulation::builder::SimulatorBuilder;
    use configs::backend::QberConfig;
    use std::collections::BTreeMap;

    const PULSE_DISTANCE: f64 = 1e-8;

    /// Ground truth: with QBER forced to 0, which (alice_angle, bob_angle) pairs
    /// give a deterministic outcome, and what is `(a+b) mod 128` for them?
    #[test]
    fn dump_simulator_angle_correlation_table() {
        let angles = vec![0u8, 32, 96, 64];
        let mut sim = SimulatorBuilder::new()
            .with_angles(angles.clone())
            .with_qb_err(QberConfig::Fixed { value: 0.0 })
            .build();
        sim.initialize_session().unwrap();

        // (a_angle, b_angle) -> (count_of_0, count_of_1)
        let mut table: BTreeMap<(u8, u8), (u32, u32)> = BTreeMap::new();
        for _ in 0..40 {
            let batch = sim.generate_correlation_batch().unwrap();
            for i in 0..crate::BATCH_SIZE {
                let a = angles[batch.alice_state_index[i] as usize];
                let b = angles[batch.bob_state_index[i] as usize];
                let e = table.entry((a, b)).or_insert((0, 0));
                if batch.results[i] { e.1 += 1 } else { e.0 += 1 }
            }
        }

        println!("\n  a   b | (a+b)%128 (a+b)%64 | zeros  ones | deterministic?");
        println!("  --------------------------------------------------------");
        for ((a, b), (z, o)) in &table {
            let det = *z == 0 || *o == 0;
            println!(
                "  {:3} {:3} |    {:3}       {:3}   | {:5} {:5} | {}",
                a,
                b,
                (*a as u32 + *b as u32) % 128,
                (*a as u32 + *b as u32) % 64,
                z,
                o,
                if det { "YES" } else { "no" }
            );
        }
    }

    /// The shipped angle table is `[0, 32, 96, 64]`, so the two bases are *not*
    /// index parity. Grouping by index instead of by angle value would pair the
    /// wrong states and silently produce an unbiased stream.
    #[test]
    fn basis_groups_read_the_angle_value_not_its_position() {
        assert_eq!(
            super::basis_groups(&[0, 32, 96, 64]),
            (vec![0, 3], vec![1, 2])
        );
        assert_eq!(
            super::basis_groups(&[0, 32, 64, 96]),
            (vec![0, 2], vec![1, 3])
        );
    }

    /// A biased draw must keep the state within a basis uniform: it decides which
    /// basis a pulse is prepared in, never which state.
    #[test]
    fn the_biased_draw_only_biases_the_basis() {
        let (z, x) = super::basis_groups(&[0, 32, 96, 64]);

        let mut counts = [0usize; 4];
        for draw in 0..=u16::MAX {
            counts[super::biased_basis_index(draw, 0.9, &z, &x)] += 1;
        }

        // Angles 0 and 64 are Z, angles 32 and 96 are X.
        let in_z = counts[0] + counts[3];
        let in_x = counts[1] + counts[2];
        assert!(
            (in_z as f64 / (in_z + in_x) as f64 - 0.9).abs() < 0.01,
            "expected ~90% Z, got {in_z} Z and {in_x} X"
        );
        assert_eq!(counts[0], counts[3], "states within Z must stay uniform");
        assert_eq!(counts[1], counts[2], "states within X must stay uniform");
    }

    /// The asymmetric protocol's whole point, end to end through the simulator:
    /// biasing the source towards Z drives the sifted pairs towards
    /// (source Z, detector X), and the two sets come out in the intended
    /// `p^2 : (1-p)^2` ratio because the detector is mirrored automatically.
    ///
    /// Sifting keeps a pair when `(a + b) % 64 == 32`, which is the rule the node
    /// derives from the basis labels differing.
    #[test]
    fn a_biased_source_produces_the_intended_key_and_estimation_sets() {
        const ANGLES: [u8; 4] = [0, 32, 96, 64];
        let p = 0.9;

        let mut sim = SimulatorBuilder::new()
            .with_hardware(
                HardwareBuilder::new()
                    .with_pulse_distance(PULSE_DISTANCE)
                    .build(),
            )
            .with_angles(ANGLES.to_vec())
            .with_qb_err(QberConfig::Fixed { value: 0.0 })
            .with_eta(1.0)
            .with_seed(7)
            .with_modulator_state(crate::hardware::modulator_state::ModulatorState::Random)
            .with_source_key_basis_probability(Some(p))
            .with_software_filter(1.0)
            .build();

        let (mut key_set, mut estimation_set, mut dropped) = (0usize, 0usize, 0usize);

        for _ in 0..8 {
            let batch = sim.generate_correlation_batch().unwrap();

            for i in 0..crate::BATCH {
                let a = ANGLES[batch.alice_state_index[i] as usize];
                let b = ANGLES[batch.bob_state_index[i] as usize];

                if (a as u32 + b as u32) % 64 != 32 {
                    dropped += 1;
                    continue;
                }

                // The source's label decides which set a surviving pair joins.
                if super::Z_BASIS_ANGLES.contains(&a) {
                    key_set += 1;
                } else {
                    estimation_set += 1;
                }
            }
        }

        assert!(
            key_set > 0 && estimation_set > 0,
            "both sets must be populated"
        );

        let ratio = key_set as f64 / estimation_set as f64;
        let expected = (p / (1.0 - p)).powi(2);
        assert!(
            (ratio - expected).abs() < expected * 0.25,
            "expected a key/estimation ratio near {expected:.1}, got {ratio:.1} \
             (key {key_set}, estimation {estimation_set}, dropped {dropped})"
        );

        // Sifting efficiency is p^2 + (1-p)^2, well above the symmetric 0.5.
        let sifted = (key_set + estimation_set) as f64;
        let efficiency = sifted / (sifted + dropped as f64);
        assert!(
            efficiency > 0.7,
            "mirrored bias should raise sifting efficiency above 0.5, got {efficiency:.3}"
        );
    }

    /// Leaving the setting unset must not disturb any existing stream.
    #[test]
    fn an_unset_bias_reproduces_the_uniform_draw() {
        let build = |probability: Option<f64>| {
            SimulatorBuilder::new()
                .with_hardware(
                    HardwareBuilder::new()
                        .with_pulse_distance(PULSE_DISTANCE)
                        .build(),
                )
                .with_angles(vec![0, 32, 96, 64])
                .with_qb_err(QberConfig::Fixed { value: 0.0 })
                .with_eta(1.0)
                .with_seed(11)
                .with_modulator_state(crate::hardware::modulator_state::ModulatorState::Random)
                .with_source_key_basis_probability(probability)
                .with_software_filter(1.0)
                .build()
        };

        let unset = build(None).generate_correlation_batch().unwrap();
        let biased = build(Some(0.9)).generate_correlation_batch().unwrap();

        assert_ne!(
            unset.alice_state_index, biased.alice_state_index,
            "a configured bias must actually change the angle stream"
        );

        // And the unset path is stable across builds of the same seed.
        let again = build(None).generate_correlation_batch().unwrap();
        assert_eq!(unset.alice_state_index, again.alice_state_index);
        assert_eq!(unset.bob_state_index, again.bob_state_index);
    }
}
