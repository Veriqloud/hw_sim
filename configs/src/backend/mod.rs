use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone, JsonSchema)]
#[serde(tag = "type")]
pub enum QberConfig {
    Fixed {
        value: f64,
    },
    Uniform {
        min: f64,
        max: f64,
    },
    Gaussian {
        mean: f64,
        #[serde(rename = "std_dev")]
        std_dev: f64,
    },
}

impl Default for QberConfig {
    fn default() -> Self {
        QberConfig::Fixed { value: 0.0 }
    }
}

/// Custom deserializer for QberConfig to support both the enum format and a raw f64 (for backward compatibility).
fn deserialize_qber<'de, D>(deserializer: D) -> Result<QberConfig, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum UntaggedQber {
        Fixed(f64),
        Config(QberConfig),
    }

    match UntaggedQber::deserialize(deserializer)? {
        UntaggedQber::Fixed(value) => Ok(QberConfig::Fixed { value }),
        UntaggedQber::Config(config) => Ok(config),
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone, JsonSchema)]
pub struct DecoyStatesConfig {
    /// Mean photon number for signal pulses.
    pub mu1: f64,
    /// Mean photon number for decoy pulses.
    pub mu2: f64,
    /// Probability of selecting signal intensity mu1 (vs decoy mu2).
    pub p1: f64,
}

/// Single-photon transmission of the channel.
pub const DEFAULT_ETA: f64 = 0.01;

/// Detector dead time in seconds. 10 µs is typical for a free-running InGaAs SPAD
/// and caps the sustainable count rate at 1/dead_time = 100 kcps.
pub const DEFAULT_DEAD_TIME: f64 = 10e-6;

/// Detector dark count rate in counts per second.
pub const DEFAULT_DARK_COUNT_RATE: f64 = 100.0;

fn default_dead_time() -> f64 {
    DEFAULT_DEAD_TIME
}

fn default_dark_count_rate() -> f64 {
    DEFAULT_DARK_COUNT_RATE
}

/// Real time per simulated second. 1.0 runs in real time.
pub const DEFAULT_SPEEDUP: f64 = 1.0;

fn default_speedup() -> f64 {
    DEFAULT_SPEEDUP
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone, JsonSchema)]
pub struct Configuration {
    pub angles: Vec<u8>,
    pub seed: u64,
    pub eta: f64,
    #[serde(deserialize_with = "deserialize_qber")]
    pub qberr: QberConfig,
    pub pulse_distance: f64,
    /// Detector dead time in seconds. After a click the detector is blind for this
    /// long, so no two detections can be closer together and the observed count
    /// rate saturates at `1 / dead_time`. Set to `0.0` to disable.
    #[serde(default = "default_dead_time")]
    pub dead_time: f64,
    /// Detector dark count rate in counts per second. Dark counts fire independently
    /// of Alice's pulse, so they carry a random result and are the simulator's source
    /// of a non-zero vacuum yield. Set to `0.0` to disable.
    #[serde(default = "default_dark_count_rate")]
    pub dark_count_rate: f64,
    /// How much faster than real time the simulation runs. `10.0` delivers in one
    /// second what the hardware would take ten seconds to produce, so a session
    /// collects ten times the counts — detections, dark counts and all.
    ///
    /// This is a pure change of clock: it is equivalent to scaling `pulse_distance`
    /// and `dead_time` down by the factor while scaling `dark_count_rate` up by it,
    /// which leaves every per-pulse probability untouched. The generated data is
    /// therefore bit-identical to a real-time run of the same seed — only the
    /// wall-clock time taken to hand it over shrinks.
    ///
    /// Values below 1.0 slow the simulation down. Non-positive values are ignored.
    #[serde(default = "default_speedup")]
    pub speedup: f64,
    /// Decoy-state parameters. Absent means decoy mode is disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decoy_states: Option<DecoyStatesConfig>,
}

impl Default for Configuration {
    fn default() -> Self {
        Self {
            angles: vec![0, 32, 64, 96],
            seed: 42,
            eta: DEFAULT_ETA,
            qberr: QberConfig::default(),
            pulse_distance: 1e-8,
            dead_time: DEFAULT_DEAD_TIME,
            dark_count_rate: DEFAULT_DARK_COUNT_RATE,
            speedup: DEFAULT_SPEEDUP,
            decoy_states: Default::default(),
        }
    }
}
