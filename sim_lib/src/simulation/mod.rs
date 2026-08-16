use configs::backend::{
    AfterpulseComponent, DecoyStatesConfig, MAX_AFTERPULSE_COMPONENTS, QberConfig,
};
use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg64Mcg;
use std::time::{Duration, Instant};

use bitvec::prelude::*;

use crate::{
    BATCH, BATCH_BYTES, BATCH_SIZE, OVERLAP_PROBABILITIES,
    errors::{HardwareError, ProtocolError, SimulationError},
    hardware::{Hardware, modes::SimulatorMode, modulator_state::ModulatorState},
    simulation::{batches::QkdBatch, detector::DetectorModel},
};

pub mod batches;
pub mod builder;
pub(crate) mod detector;
pub mod service;

#[derive(Debug, PartialEq)]
pub struct Simulator {
    pub(crate) angles: Vec<u8>,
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
    pub(crate) seed: u64,
    pub simulator_mode: SimulatorMode,
    pub(crate) time_of_start: Option<Instant>,
    pub(crate) last_event_count: u64,
    pub(crate) use_gcr_padding: bool,
    pub rate_limiting_enabled: bool,
    pub is_under_attack: bool,
    /// Decoy-state parameters. None means decoy mode is disabled.
    pub decoy_states: Option<DecoyStatesConfig>,
    /// Detector dead time in seconds. 0 disables it.
    pub dead_time: f64,
    /// Detector dark count rate in counts per second. 0 disables it.
    pub dark_count_rate: f64,
    /// Exponential components of the afterpulse hazard. Empty disables it.
    pub afterpulse: Vec<AfterpulseComponent>,
    /// How much faster than real time the simulation runs. See
    /// [`configs::backend::Configuration::speedup`].
    pub speedup: f64,
}

impl Simulator {
    /// Detector statistics for the current configuration.
    ///
    /// Rebuilt per batch so a reconfigured `eta`, dead time or dark count rate
    /// takes effect on the next batch rather than at session start.
    fn detector_model(&self) -> DetectorModel {
        DetectorModel::new(
            self.eta,
            self.hw.pulse_distance,
            self.dead_time,
            self.dark_count_rate,
            self.decoy_states.as_ref(),
            &self.afterpulse,
        )
    }

    /// Configured speedup, falling back to real time for non-positive values.
    fn effective_speedup(&self) -> f64 {
        if self.speedup > 0.0 {
            self.speedup
        } else {
            1.0
        }
    }

    pub fn start_attack(&mut self) {
        self.is_under_attack = true;
        tracing::warn!("QKD Attack started: QBER forced to 50%");
    }

    pub fn stop_attack(&mut self) {
        self.is_under_attack = false;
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
        let current_qb_err = if self.is_under_attack {
            0.5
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

        // Uniforms for the detector draws, taken from the dedicated stream and in a
        // fixed order, so Alice's and Bob's sequences stay aligned regardless of
        // which detector effects a given configuration enables.
        //
        // The afterpulse draws are taken for every click whether or not any
        // components are configured, so switching afterpulsing on and off shifts
        // neither stream.
        let mut intensity_rand = [0f64; BATCH];
        let mut dark_rand = [0f64; BATCH];
        let mut gap_rand = [0f64; BATCH];
        let mut afterpulse_rand = [[0f64; MAX_AFTERPULSE_COMPONENTS]; BATCH];
        for i in 0..BATCH {
            intensity_rand[i] = self.detector_rng.random();
            dark_rand[i] = self.detector_rng.random();
            // `random()` yields [0, 1); the geometric and exponential inverses
            // need (0, 1].
            gap_rand[i] = 1.0 - self.detector_rng.random::<f64>();
            for u in afterpulse_rand[i].iter_mut() {
                *u = 1.0 - self.detector_rng.random::<f64>();
            }
        }

        let mut alice_state_index = [0u8; BATCH];
        let mut bob_state_index = [0u8; BATCH];
        let mut results = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut decoy_states = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut dark_counts = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut afterpulses = BitArray::<[u8; BATCH_BYTES], Lsb0>::ZERO;
        let mut gc_values = [0u64; BATCH];
        let mut slot = 0u64;

        for i in 0..BATCH {
            let alice_basis_index = (alice_basis_rand[i] % num_angles) as usize;
            let bob_basis_index = (bob_basis_rand[i] % num_angles) as usize;

            // When this click lands and what fired it. Both come from the same
            // draw: the cause is decided by which hazard won the race to end the
            // interval, so it cannot be sampled independently of the gap.
            let click = detector.sample_click(gap_rand[i], &afterpulse_rand[i]);

            // Calculate the total angle. Angles are u8 offsets in a 128-step circle.
            // The +32 simulates Alice sending a |+> state instead of |0>.
            let total_angle_offset = (angles_vec[alice_basis_index] as u32
                + angles_vec[bob_basis_index] as u32
                + 32) as u8
                & 127;

            // Which intensity Alice sent this click at. Drawn from the posterior
            // P(µ | click) ∝ p_µ·Q_µ, not the prior: the batch is generated in
            // click space, so labelling by the prior would give both intensities
            // the same count rate and destroy the decoy signal.
            // For an afterpulse this is the prior, not the posterior — see
            // `intensity_for_click`.
            let intensity = detector.intensity_for_click(click.afterpulse, intensity_rand[i]);

            // Given the intensity, did the pulse actually arrive or did the
            // detector fire on its own? The dim intensity is missed more often, so
            // it collects the larger dark share — that is what lifts e_mu2 above
            // e_mu1 and leaves a real vacuum yield for the decoy bound to find.
            // An afterpulse has its own cause and is neither.
            let is_dark = !click.afterpulse && detector.is_dark_click(intensity, dark_rand[i]);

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

            // Advance the pulse counter to this click. The gap already includes the
            // dead time, so GC values can never land closer than the detector allows.
            slot += click.gap;
            gc_values[i] = slot;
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
    /// Resets counters and sets the modulator state.
    pub fn initialize_session(&mut self) -> Result<(), SimulationError> {
        tracing::info!("Simulator: Start session command received. Initializing for generation.");
        self.time_of_start = Some(Instant::now());
        self.modulator_state = ModulatorState::Random; // Ready to generate
        self.reset_time(); // Reset self.now for internal time calculations if any
        self.last_event_count = 0; // Reset event counter for the new session
        self.rng = Pcg64Mcg::seed_from_u64(self.seed); // Re-seed the RNG
        self.qber_oscillation_rng = Pcg64Mcg::seed_from_u64(self.seed); // Re-seed the oscillation RNG
        self.detector_rng = Pcg64Mcg::seed_from_u64(self.seed); // Re-seed the detector RNG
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

        // Rate limiting: target_time = pulse_count × pulse_distance ÷ speedup.
        // Because the pulse count now comes from the sampled gaps, the wall-clock
        // rate picks up the dead-time suppression for free.
        //
        // `speedup` only compresses the clock. Dividing here is what makes a
        // speedup of s equivalent to scaling pulse_distance and dead_time down by s
        // and dark_count_rate up by s: every per-pulse probability is untouched, so
        // the batches are identical to a real-time run and simply arrive s times
        // sooner. Applying it to the detector model instead would change the
        // statistics rather than the pace.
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
    use crate::simulation::builder::SimulatorBuilder;
    use crate::simulation::Simulator;
    use crate::{BATCH_SIZE, OVERLAP_PROBABILITIES};
    use configs::backend::{DecoyStatesConfig, QberConfig};

    const PULSE_DISTANCE: f64 = 1e-8;
    const DEAD_TIME: f64 = 10e-6;
    /// 10 µs of dead time at a 10 ns pulse period.
    const DEAD_SLOTS: u64 = 1000;

    fn detector_sim(eta: f64, dark_count_rate: f64, qber: f64) -> Simulator {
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
            .with_dark_count_rate(dark_count_rate)
            .with_rate_limiter(false)
            .build()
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
        let mut sim = detector_sim(0.1, 100.0, 0.0);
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
        // 1 Mcps of darks against a 1e-3 signal click probability: a large but
        // representative share, big enough to measure over a few batches.
        let dark_count_rate = 1e6;
        let mut sim = detector_sim(eta, dark_count_rate, 0.0);

        sim.initialize_session().unwrap();
        let (mut dark, mut total) = (0usize, 0usize);
        for _ in 0..8 {
            let batch = sim.generate_batch().unwrap();
            dark += batch.dark_counts.count_ones();
            total += BATCH_SIZE;
        }

        let d = dark_count_rate * PULSE_DISTANCE;
        let q = eta + d - eta * d;
        let expected = d * (1.0 - eta) / q;
        let observed = dark as f64 / total as f64;

        assert!(
            (observed - expected).abs() < 0.02,
            "dark share {observed} deviates from the expected {expected}"
        );
    }

    /// A dark count fires without knowing Alice's state, so on a correlated angle
    /// pair it is wrong half the time. With QBER configured to zero, every sifted
    /// error must therefore be a dark count, and the error rate must be half the
    /// dark share.
    #[test]
    fn dark_counts_are_the_only_error_source_at_zero_qber() {
        let eta = 1e-3;
        let dark_count_rate = 1e6;
        let mut sim = detector_sim(eta, dark_count_rate, 0.0);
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
        // Chosen so the per-slot dark probability sits between R2 and R1: both
        // intensities then collect a measurable, and clearly different, dark share.
        let dark_count_rate = 3e4;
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
            .with_dark_count_rate(dark_count_rate)
            .with_decoy_states(Some(ds.clone()))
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
        let d = dark_count_rate * PULSE_DISTANCE;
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
        let mut sim = SimulatorBuilder::new()
            .with_hardware(HardwareBuilder::new().with_pulse_distance(12.5e-9).build())
            .with_angles(vec![0, 32, 96, 64])
            .with_qb_err(QberConfig::Fixed { value: 0.0 })
            .with_eta(6.0253e-5)
            .with_dead_time(4.1875e-6)
            .with_dark_count_rate(0.0)
            .with_afterpulse(configs::backend::reference_afterpulse())
            .with_rate_limiter(false)
            .build();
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
            .with_dark_count_rate(0.0)
            .with_decoy_states(Some(ds.clone()))
            .with_afterpulse(configs::backend::reference_afterpulse())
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
                .with_dark_count_rate(1e5)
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
    fn test_under_attack_qber() {
        let mut sim = SimulatorBuilder::new()
            .with_angles(vec![0, 32, 64, 96])
            .with_qb_err(QberConfig::Fixed { value: 0.0 }) // Normal QBER is 0%
            .build();

        // 1. Normal session
        sim.initialize_session().unwrap();
        let results_normal = sim.generate_correlation_batch().unwrap().results;

        // 2. Attack session (reset session to get the same RNG sequence)
        sim.initialize_session().unwrap();
        sim.start_attack();
        let results_attack = sim.generate_correlation_batch().unwrap().results;

        // 3. Calculate actual QBER (fraction of flipped bits)
        let mut diffs = 0;
        for i in 0..1024 {
            if results_normal[i] != results_attack[i] {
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

        assert!(sim.is_under_attack);
        sim.stop_attack();
        assert!(!sim.is_under_attack);
    }
}

#[cfg(test)]
mod angle_diagnostics {
    use crate::simulation::builder::SimulatorBuilder;
    use configs::backend::QberConfig;
    use std::collections::BTreeMap;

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
}
