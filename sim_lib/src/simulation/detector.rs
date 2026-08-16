//! Per-pulse-slot detector statistics: coherent-state gain, dark counts and dead time.
//!
//! The simulator works in *click space* — every event it emits is a detection —
//! so the channel and detector are not modelled by discarding events but by
//! deciding how many laser pulses pass between two consecutive clicks and what
//! each click was caused by. [`DetectorModel`] holds everything needed for that:
//! the per-slot click probability, the dead-time floor on the gap, and the
//! posteriors used to label a click with its intensity and its origin.

use configs::backend::DecoyStatesConfig;

/// Which intensity a click was sent at. Indexes into [`DetectorModel::dark_given_click`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intensity {
    Mu1 = 0,
    Mu2 = 1,
}

/// Detector statistics for one pulse slot.
///
/// A "live" slot is one in which the detector is not recovering from a previous
/// click. In a live slot the detector fires if either a transmitted photon or a
/// dark count arrives, so with signal click probability `R` and per-slot dark
/// probability `d` the gain is
///
/// ```text
/// Q = 1 − (1 − R)·(1 − d) = R + d − R·d
/// ```
///
/// which is the usual `Q_µ = 1 − (1 − Y0)·e^(−µη)` written for a threshold detector.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DetectorModel {
    /// Click probability in a live slot, averaged over the intensity prior.
    pub click_probability: f64,
    /// Slots the detector stays blind for after each click.
    pub dead_slots: u64,
    /// `P(µ1 | click)`. Always `1.0` when decoy mode is off.
    pub p1_given_click: f64,
    /// `P(click came from a dark count alone | click, µ)`, indexed by [`Intensity`].
    ///
    /// This depends on the intensity: a dim pulse is more often missed, so a
    /// larger share of its clicks are dark. That asymmetry is what gives the
    /// decoy bound a non-zero vacuum yield to find.
    pub dark_given_click: [f64; 2],
}

impl DetectorModel {
    /// Builds the model from the channel transmission and detector configuration.
    ///
    /// `eta` is the single-photon transmission, `pulse_distance` the laser period
    /// in seconds, `dead_time` the detector dead time in seconds and
    /// `dark_count_rate` the dark count rate in counts per second.
    ///
    /// The two modes model two different sources, by design:
    ///
    /// - **Decoy mode** models an attenuated laser. Each pulse is a coherent state
    ///   of mean photon number µ, so it clicks with probability `1 − e^(−µ·η)`.
    /// - **Non-decoy mode** models an ideal single-photon source. Every pulse
    ///   carries exactly one photon, which arrives with probability `η` — so `η`
    ///   *is* the signal click probability, with no photon-number statistics to
    ///   average over.
    ///
    /// Both then pass through the same detector: dark counts and dead time apply
    /// identically either way.
    pub(crate) fn new(
        eta: f64,
        pulse_distance: f64,
        dead_time: f64,
        dark_count_rate: f64,
        decoy: Option<&DecoyStatesConfig>,
    ) -> Self {
        let dark_probability = if pulse_distance > 0.0 && dark_count_rate > 0.0 {
            (dark_count_rate * pulse_distance).clamp(0.0, 1.0)
        } else {
            0.0
        };

        // Gain and dark share for a given signal click probability.
        let gain = |r: f64| r + dark_probability - r * dark_probability;
        let dark_share = |r: f64| {
            let q = gain(r);
            if q > 0.0 {
                (dark_probability * (1.0 - r) / q).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };

        let (click_probability, p1_given_click, dark_given_click) = match decoy {
            Some(ds) => {
                let r1 = 1.0 - (-ds.mu1 * eta).exp();
                let r2 = 1.0 - (-ds.mu2 * eta).exp();
                let (q1, q2) = (gain(r1), gain(r2));
                let q_avg = ds.p1 * q1 + (1.0 - ds.p1) * q2;
                let p1_given_click = if q_avg > 0.0 {
                    (ds.p1 * q1 / q_avg).clamp(0.0, 1.0)
                } else {
                    ds.p1
                };
                (q_avg, p1_given_click, [dark_share(r1), dark_share(r2)])
            }
            None => {
                let r = eta.clamp(0.0, 1.0);
                let share = dark_share(r);
                (gain(r), 1.0, [share, share])
            }
        };

        Self {
            click_probability,
            dead_slots: dead_slots(dead_time, pulse_distance),
            p1_given_click,
            dark_given_click,
        }
    }

    /// Pulse slots between the previous click and the next one, given `u` uniform
    /// on `(0, 1]`.
    ///
    /// Non-paralyzable dead time: the detector is blind for `dead_slots` slots and
    /// then resumes firing with probability `click_probability` per slot, so the
    /// gap is `dead_slots + G` with `G` geometric on `{1, 2, …}`. Inverting the
    /// geometric CDF gives `G = ⌈ln u / ln(1 − p)⌉`, which reproduces the
    /// exponential inter-arrival times of a real detector and never returns a gap
    /// shorter than the dead time.
    ///
    /// The mean gap is `dead_slots + 1/p`, i.e. the observed rate saturates at
    /// `1 / dead_time` however bright the source is.
    pub(crate) fn sample_gap(&self, u: f64) -> u64 {
        let p = self.click_probability;
        let live = if p >= 1.0 || p <= 0.0 {
            // p >= 1: every live slot clicks. p <= 0: no loss model to apply, so
            // keep the degenerate "one slot per click" behaviour rather than hang.
            1
        } else {
            let ratio = u.ln() / (1.0 - p).ln();
            if ratio.is_finite() {
                (ratio.ceil() as u64).max(1)
            } else {
                1
            }
        };

        self.dead_slots + live
    }

    /// Labels a click with the intensity it was sent at, given `u` uniform on `[0, 1)`.
    pub(crate) fn intensity_for_click(&self, u: f64) -> Intensity {
        if u < self.p1_given_click {
            Intensity::Mu1
        } else {
            Intensity::Mu2
        }
    }

    /// Whether a click at intensity `intensity` was a dark count rather than a
    /// detected photon, given `u` uniform on `[0, 1)`.
    pub(crate) fn is_dark_click(&self, intensity: Intensity, u: f64) -> bool {
        u < self.dark_given_click[intensity as usize]
    }
}

/// Dead time expressed in whole pulse slots, rounded to the nearest slot.
fn dead_slots(dead_time: f64, pulse_distance: f64) -> u64 {
    if dead_time > 0.0 && pulse_distance > 0.0 {
        (dead_time / pulse_distance).round().max(0.0) as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DS: DecoyStatesConfig = DecoyStatesConfig {
        mu1: 0.5,
        mu2: 0.1,
        p1: 0.7,
    };

    /// Sampled gaps must reproduce the non-paralyzable mean `dead_slots + 1/p`
    /// and never fall below the dead time.
    #[test]
    fn sampled_gaps_respect_dead_time_and_match_the_analytic_mean() {
        // 10 µs dead time at a 10 ns pulse period, 1 % click probability.
        let model = DetectorModel::new(0.01, 1e-8, 10e-6, 0.0, None);
        assert_eq!(model.dead_slots, 1000);

        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut total = 0u64;
        let samples = 200_000;
        for _ in 0..samples {
            // xorshift64* for a self-contained uniform stream.
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            let u = 1.0 - (rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64;

            let gap = model.sample_gap(u);
            assert!(gap > model.dead_slots, "gap {gap} violates the dead time");
            total += gap;
        }

        let mean = total as f64 / samples as f64;
        let expected = model.dead_slots as f64 + 1.0 / model.click_probability;
        assert!(
            (mean / expected - 1.0).abs() < 0.02,
            "mean gap {mean} deviates from {expected}"
        );
    }

    /// Dead time caps the count rate at 1/dead_time no matter how bright the source.
    #[test]
    fn dead_time_saturates_the_count_rate() {
        let pulse_distance = 1e-8;
        let dead_time = 10e-6;
        // eta = 1: every live slot clicks, so the rate is purely dead-time limited.
        let model = DetectorModel::new(1.0, pulse_distance, dead_time, 0.0, None);
        let mean_gap = model.dead_slots as f64 + 1.0 / model.click_probability;
        let rate = 1.0 / (mean_gap * pulse_distance);

        assert!(
            (rate - 1.0 / dead_time).abs() / (1.0 / dead_time) < 0.01,
            "rate {rate} should saturate at {}",
            1.0 / dead_time
        );
    }

    /// A dark count fires whether or not the pulse arrived, so it lifts the gain
    /// above the bare transmission and is the only click a vacuum slot can produce.
    #[test]
    fn dark_counts_lift_the_gain_above_the_transmission() {
        let eta = 1e-4;
        let with_dark = DetectorModel::new(eta, 1e-8, 0.0, 1e5, None);
        let without_dark = DetectorModel::new(eta, 1e-8, 0.0, 0.0, None);

        assert!(with_dark.click_probability > without_dark.click_probability);
        assert_eq!(without_dark.dark_given_click, [0.0, 0.0]);
        // d = 1e5 * 1e-8 = 1e-3 against eta = 1e-4, so darks dominate the clicks.
        assert!(with_dark.dark_given_click[0] > 0.9);
    }

    /// The dim intensity is missed more often, so a larger share of its clicks are
    /// dark. This asymmetry is what makes e_mu2 > e_mu1 and gives the decoy bound
    /// a real vacuum yield to estimate.
    #[test]
    fn dim_intensity_collects_the_larger_dark_share() {
        let model = DetectorModel::new(0.002, 1e-8, 10e-6, 100.0, Some(&DS));

        assert!(
            model.dark_given_click[Intensity::Mu2 as usize]
                > model.dark_given_click[Intensity::Mu1 as usize],
            "mu2 must collect the larger dark share: {:?}",
            model.dark_given_click
        );
    }

    /// Without dark counts the intensity posterior is the pure coherent-state one,
    /// p1·R1 / (p1·R1 + p2·R2), and it exceeds the prior because a click is more
    /// likely to have come from the brighter pulse.
    #[test]
    fn intensity_posterior_matches_the_coherent_state_ratio() {
        let eta = 0.002;
        let model = DetectorModel::new(eta, 1e-8, 0.0, 0.0, Some(&DS));

        let r1 = 1.0 - (-DS.mu1 * eta).exp();
        let r2 = 1.0 - (-DS.mu2 * eta).exp();
        let expected = DS.p1 * r1 / (DS.p1 * r1 + (1.0 - DS.p1) * r2);

        assert!((model.p1_given_click - expected).abs() < 1e-12);
        assert!(model.p1_given_click > DS.p1);
    }

    /// Equal intensities are indistinguishable, so the posterior collapses to the prior.
    #[test]
    fn intensity_posterior_collapses_to_prior_for_equal_intensities() {
        let ds = DecoyStatesConfig {
            mu1: 0.3,
            mu2: 0.3,
            p1: 0.7,
        };
        let model = DetectorModel::new(0.01, 1e-8, 10e-6, 100.0, Some(&ds));

        assert!((model.p1_given_click - ds.p1).abs() < 1e-12);
    }

    /// A dead time shorter than one pulse period cannot block anything.
    #[test]
    fn sub_slot_dead_time_rounds_away() {
        let model = DetectorModel::new(0.1, 1e-8, 1e-9, 0.0, None);
        assert_eq!(model.dead_slots, 0);
        assert!(model.sample_gap(0.5) >= 1);
    }

    /// Disabled detector effects reduce to the previous loss-only behaviour.
    #[test]
    fn disabled_effects_reduce_to_plain_transmission() {
        let model = DetectorModel::new(0.25, 1e-8, 0.0, 0.0, None);

        assert_eq!(model.dead_slots, 0);
        assert!((model.click_probability - 0.25).abs() < 1e-15);
        assert_eq!(model.dark_given_click, [0.0, 0.0]);
    }
}
