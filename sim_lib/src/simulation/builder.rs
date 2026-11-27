use rand::SeedableRng;
use rand_pcg::Pcg64Mcg;
use std::time::Instant;

use configs::backend::{
    AfterpulseComponent, Configuration, DEFAULT_DARK_COUNT_PROBABILITY, DEFAULT_DEAD_TIME,
    DEFAULT_ETA, DEFAULT_SOFTWARE_FILTER, DEFAULT_SPEEDUP, DecoyStatesConfig, QberConfig,
    SourceSettingOffset,
};

use crate::{
    hardware::{
        Hardware, builder::HardwareBuilder, modes::SimulatorMode, modulator_state::ModulatorState,
    },
    simulation::{Simulator, detector_rng_for},
}; // Keep SimulatorMode

pub struct SimulatorBuilder {
    pub eta: f64,
    pub hw: Hardware,
    pub modulator_state: ModulatorState,
    pub angles: Vec<u8>,
    pub source_setting_offset: SourceSettingOffset,
    pub now: Instant,
    pub qb_err: QberConfig,
    pub rng: Pcg64Mcg,
    pub seed: u64,
    pub mode: SimulatorMode,
    pub use_gcr_padding: bool,
    pub use_rate_limiter: bool,
    pub decoy_states: Option<DecoyStatesConfig>,
    pub source_key_basis_probability: Option<f64>,
    pub dead_time: f64,
    pub dark_count_probability: f64,
    pub software_filter: f64,
    pub afterpulse: Vec<AfterpulseComponent>,
    pub speedup: f64,
}

impl SimulatorBuilder {
    pub fn new() -> SimulatorBuilder {
        SimulatorBuilder::default()
    }

    pub fn from_config(conf: &Configuration, mode: SimulatorMode) -> Simulator {
        let hw = HardwareBuilder::new()
            .with_pulse_distance(conf.pulse_distance)
            .build();
        SimulatorBuilder::default()
            .with_hardware(hw)
            .with_angles(conf.angles.to_owned())
            .with_source_setting_offset(conf.source_setting_offset)
            .with_qb_err(conf.qberr.to_owned())
            .with_eta(conf.eta)
            .with_rng(Pcg64Mcg::seed_from_u64(conf.seed))
            .with_seed(conf.seed)
            .with_mode(mode)
            .with_decoy_states(conf.decoy_states.clone())
            .with_source_key_basis_probability(conf.source_key_basis_probability)
            .with_dead_time(conf.dead_time)
            .with_dark_count_probability(conf.dark_count_probability)
            .with_software_filter(conf.software_filter)
            .with_afterpulse(conf.afterpulse.clone())
            .with_speedup(conf.speedup)
            .build()
    }

    pub fn build(&self) -> Simulator {
        Simulator {
            hw: self.hw.to_owned(),
            simulator_mode: self.mode,
            rng: self.rng.to_owned(),
            qber_oscillation_rng: Pcg64Mcg::seed_from_u64(self.seed),
            detector_rng: detector_rng_for(self.seed),
            seed: self.seed,
            eta: self.eta,
            qb_err: self.qb_err.to_owned(),
            now: self.now,
            modulator_state: self.modulator_state.to_owned(),
            angles: self.angles.to_owned(),
            source_setting_offset: self.source_setting_offset,
            time_of_start: None,
            use_gcr_padding: self.use_gcr_padding,
            rate_limiting_enabled: self.use_rate_limiter,
            last_event_count: 0,
            generated_batches: 0,
            is_under_attack: false,
            decoy_states: self.decoy_states.clone(),
            source_key_basis_probability: self.source_key_basis_probability,
            dead_time: self.dead_time,
            dark_count_probability: self.dark_count_probability,
            software_filter: self.software_filter,
            afterpulse: self.afterpulse.to_owned(),
            speedup: self.speedup,
        }
    }

    pub fn with_angles(&mut self, angles: Vec<u8>) -> &mut Self {
        self.angles = angles;
        self
    }

    pub fn with_source_setting_offset(
        &mut self,
        source_setting_offset: SourceSettingOffset,
    ) -> &mut Self {
        self.source_setting_offset = source_setting_offset;
        self
    }

    pub fn with_hardware(&mut self, hw: Hardware) -> &mut Self {
        self.hw = hw;
        self
    }

    pub fn with_mode(&mut self, mode: SimulatorMode) -> &mut Self {
        self.mode = mode;
        self
    }

    pub fn with_rng(&mut self, rng: Pcg64Mcg) -> &mut Self {
        self.rng = rng;
        self
    }

    pub fn with_seed(&mut self, seed: u64) -> &mut Self {
        self.seed = seed;
        self
    }

    pub fn with_eta(&mut self, eta: f64) -> &mut Self {
        self.eta = eta;
        self
    }

    pub fn with_qb_err(&mut self, qb_err: QberConfig) -> &mut Self {
        self.qb_err = qb_err;
        self
    }

    pub fn with_now(&mut self, now: Instant) -> &mut Self {
        self.now = now;
        self
    }

    pub fn with_modulator_state(&mut self, state: ModulatorState) -> &mut Self {
        self.modulator_state = state;
        self
    }

    pub fn with_gcr_padding(&mut self, use_padding: bool) -> &mut Self {
        self.use_gcr_padding = use_padding;
        self
    }

    pub fn with_rate_limiter(&mut self, use_limiter: bool) -> &mut Self {
        self.use_rate_limiter = use_limiter;
        self
    }

    pub fn with_decoy_states(&mut self, config: Option<DecoyStatesConfig>) -> &mut Self {
        self.decoy_states = config;
        self
    }

    /// See [`configs::backend::Configuration::source_key_basis_probability`].
    /// `None` keeps the uniform four-angle draw.
    pub fn with_source_key_basis_probability(&mut self, probability: Option<f64>) -> &mut Self {
        self.source_key_basis_probability = probability;
        self
    }

    /// Detector dead time in seconds. 0 disables it.
    pub fn with_dead_time(&mut self, dead_time: f64) -> &mut Self {
        self.dead_time = dead_time;
        self
    }

    /// Per-gate dark-count probability. 0 disables it.
    pub fn with_dark_count_probability(&mut self, dark_count_probability: f64) -> &mut Self {
        self.dark_count_probability = dark_count_probability;
        self
    }

    /// Software-filter acceptance: the fraction of the hardware gate window the
    /// software gate keeps. 1.0 keeps all of it, i.e. no filtering.
    pub fn with_software_filter(&mut self, software_filter: f64) -> &mut Self {
        self.software_filter = software_filter;
        self
    }

    /// Exponential components of the detector's afterpulse hazard. An empty list
    /// disables afterpulsing; `configs::backend::reference_afterpulse()` holds the
    /// measured parameters of the AUREA detector.
    pub fn with_afterpulse(&mut self, afterpulse: Vec<AfterpulseComponent>) -> &mut Self {
        self.afterpulse = afterpulse;
        self
    }

    /// How much faster than real time the simulation runs. 1.0 is real time.
    pub fn with_speedup(&mut self, speedup: f64) -> &mut Self {
        self.speedup = speedup;
        self
    }
}

impl Default for SimulatorBuilder {
    fn default() -> Self {
        SimulatorBuilder {
            // Shared with `configs::backend::Configuration::default()` so a builder
            // used without `with_eta` matches a config file that omits it.
            // `f64::default()` would be 0.0, i.e. a fully opaque channel in which every
            // click is a dark count — never what such a caller means.
            eta: DEFAULT_ETA,
            hw: Default::default(),
            modulator_state: Default::default(),
            angles: Default::default(),
            source_setting_offset: Default::default(),
            now: Instant::now(),
            qb_err: Default::default(),
            rng: Pcg64Mcg::seed_from_u64(42),
            seed: 42,
            mode: Default::default(),
            use_gcr_padding: true,
            use_rate_limiter: true,
            decoy_states: None,
            source_key_basis_probability: None,
            dead_time: DEFAULT_DEAD_TIME,
            dark_count_probability: DEFAULT_DARK_COUNT_PROBABILITY,
            software_filter: DEFAULT_SOFTWARE_FILTER,
            // Off by default: afterpulsing is a property of a specific detector,
            // and there is no generic value that is better than none.
            afterpulse: Vec::new(),
            speedup: DEFAULT_SPEEDUP,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use rand::SeedableRng;
    use rand_pcg::Pcg64Mcg;
    use std::time::Instant;

    use crate::{
        hardware::{
            builder::HardwareBuilder, modes::SimulatorMode, modulator_state::ModulatorState,
        },
        simulation::{Simulator, builder::SimulatorBuilder, detector_rng_for},
    };

    use configs::backend::{DEFAULT_SOFTWARE_FILTER, QberConfig, SourceSettingOffset};

    #[test]
    fn test_builder() {
        let now = Instant::now();
        let hw = HardwareBuilder::new()
            .with_pulse_distance(1e-9)
            .with_gc_offset(3)
            .build();
        let sim = SimulatorBuilder::new()
            .with_hardware(hw.clone())
            .with_mode(SimulatorMode::Detector)
            .with_rng(Pcg64Mcg::seed_from_u64(5))
            .with_eta(13.)
            .with_qb_err(QberConfig::Fixed { value: 42. })
            .with_now(now)
            .with_modulator_state(ModulatorState::Random)
            .with_seed(5)
            .with_angles(vec![0, 32, 34, 96])
            .with_source_setting_offset(SourceSettingOffset::HalfTurn)
            .with_gcr_padding(false)
            .with_rate_limiter(false)
            .with_dead_time(10e-6)
            .with_dark_count_probability(1e-6)
            .with_speedup(4.)
            .build();

        assert_eq!(
            Simulator {
                hw,
                simulator_mode: SimulatorMode::Detector,
                rng: Pcg64Mcg::seed_from_u64(5),
                qber_oscillation_rng: Pcg64Mcg::seed_from_u64(5),
                detector_rng: detector_rng_for(5),
                seed: 5,
                eta: 13.,
                qb_err: QberConfig::Fixed { value: 42. },
                now,
                modulator_state: ModulatorState::Random,
                angles: vec![0, 32, 34, 96],
                source_setting_offset: SourceSettingOffset::HalfTurn,
                time_of_start: None,
                use_gcr_padding: false,
                rate_limiting_enabled: false,
                last_event_count: 0,
                generated_batches: 0,
                is_under_attack: false,
                decoy_states: None,
                source_key_basis_probability: None,
                dead_time: 10e-6,
                dark_count_probability: 1e-6,
                software_filter: DEFAULT_SOFTWARE_FILTER,
                afterpulse: Vec::new(),
                speedup: 4.,
            },
            sim
        )
    }
}
