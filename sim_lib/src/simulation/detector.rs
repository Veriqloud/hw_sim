//! Per-pulse-slot detector statistics: coherent-state gain, dark counts and dead time.
//!
//! The simulator works in *click space* — every event it emits is a detection —
//! so the channel and detector are not modelled by discarding events but by
//! deciding how many laser pulses pass between two consecutive clicks and what
//! each click was caused by. [`DetectorModel`] holds everything needed for that:
//! the per-slot click probability, the dead-time floor on the gap, the posteriors
//! used to label a click with its intensity and its origin, and the software gate
//! that decides whether the click is reported at all.

use configs::backend::{AfterpulseComponent, DecoyStatesConfig, MAX_AFTERPULSE_COMPONENTS};
use rand::RngExt;
use rand_pcg::Pcg64Mcg;

/// Acceptance of an unfiltered detector: the software gate spans the whole hardware
/// gate, so nothing is rejected. What [`DetectorModel::new`] starts from — the
/// configuration's own default is a separate question, see
/// [`configs::backend::DEFAULT_SOFTWARE_FILTER`].
const UNFILTERED: f64 = 1.0;

/// Which intensity a click was sent at. Indexes into [`DetectorModel::dark_given_click`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intensity {
    Mu1 = 0,
    Mu2 = 1,
}

/// One exponential component of the afterpulse hazard, in pulse slots.
///
/// `cumulative` is the expected number of afterpulses this trap population
/// produces per armed cycle, `C = p_ap · e^(−n_d/κ)` — the zero-hold-off
/// amplitude suppressed by the dead time. Storing the cumulative rather than the per-gate
/// amplitude is what makes the sampler a single logarithm.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct AfterpulseTerm {
    /// Detrapping constant in pulse slots, `κ = τ / T`.
    kappa: f64,
    /// Expected afterpulses per armed cycle, `C`.
    cumulative: f64,
}

/// A sampled click: how far it sits behind the previous one, and what caused it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Click {
    /// Pulse slots since the previous click. Never below `dead_slots + 1`.
    pub gap: u64,
    /// True when a detrapped carrier fired the detector rather than the
    /// illumination or a dark count. Such a click knows nothing about the pulse
    /// in its own slot — it is the previous avalanche echoing.
    pub afterpulse: bool,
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
///
/// On top of that sits the detector's *memory*: for a while after a click, traps
/// left over from the avalanche keep firing it. See [`DetectorModel::sample_click`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DetectorModel {
    /// Click probability in a live slot, averaged over the intensity prior.
    ///
    /// This is the *uncorrelated* hazard `p_uc`: illumination plus dark counts,
    /// everything that does not depend on the detector's own history.
    pub click_probability: f64,
    /// Slots the detector stays blind for after each click.
    pub dead_slots: u64,
    /// `P(µ1 | click)` for an uncorrelated click. Always `1.0` when decoy mode is off.
    pub p1_given_click: f64,
    /// `P(µ1)`, the prior Alice draws from. An afterpulse is caused by an earlier
    /// avalanche, so it carries no evidence about the intensity in its own slot
    /// and must be labelled from the prior instead of the posterior.
    pub p1_prior: f64,
    /// Exponential components of the afterpulse hazard; `afterpulse_len` are live.
    afterpulse: [AfterpulseTerm; MAX_AFTERPULSE_COMPONENTS],
    afterpulse_len: usize,
    /// Software-filter acceptance `f`. See [`DetectorModel::with_software_filter`].
    software_filter: f64,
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
    /// `dark_count_probability` the per-gate dark-count probability `p_dc`.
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
        dark_count_probability: f64,
        decoy: Option<&DecoyStatesConfig>,
        afterpulse: &[AfterpulseComponent],
    ) -> Self {
        // The `> 0.0` test also drops NaN, which would otherwise poison every gain.
        let dark_probability = if dark_count_probability > 0.0 {
            dark_count_probability.min(1.0)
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

        let dead_slots = dead_slots(dead_time, pulse_distance);

        // Afterpulse components, converted to slot units and suppressed by the
        // dead time. A component contributes C = p_ap·e^(−n_d/κ) afterpulses per
        // armed cycle: the hold-off simply lets that fraction of the trapped
        // charge escape unseen, which is the measured dependence on dead time.
        let mut terms = [AfterpulseTerm::default(); MAX_AFTERPULSE_COMPONENTS];
        let mut afterpulse_len = 0;
        if pulse_distance > 0.0 {
            for component in afterpulse.iter().take(MAX_AFTERPULSE_COMPONENTS) {
                let kappa = component.tau / pulse_distance;
                // Also drops NaN, which would otherwise poison every gap.
                if kappa > 0.0 && component.p_ap > 0.0 {
                    terms[afterpulse_len] = AfterpulseTerm {
                        kappa,
                        cumulative: component.p_ap * (-(dead_slots as f64) / kappa).exp(),
                    };
                    afterpulse_len += 1;
                }
            }
        }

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
            dead_slots,
            p1_given_click,
            p1_prior: decoy.map_or(1.0, |ds| ds.p1),
            afterpulse: terms,
            afterpulse_len,
            software_filter: UNFILTERED,
            dark_given_click,
        }
    }

    /// Sets the software-filter acceptance `f`, the fraction of the hardware gate
    /// window the software gate keeps. `1.0` — the value [`DetectorModel::new`]
    /// starts from — keeps the whole window, i.e. no filtering.
    ///
    /// The gate is a hardware window one pulse period wide; the signal pulse is
    /// temporally narrow and sits at its peak, whereas dark counts and afterpulses
    /// are flat in time across it. Accepting only a narrow software window around
    /// the signal therefore keeps every photon detection and only the fraction `f`
    /// of the background — the lever that divides the afterpulse and dark-count
    /// contributions to the QBER by `f`.
    ///
    /// Values outside `[0, 1]` are clamped, and a non-finite one falls back to no
    /// filtering rather than rejecting every click.
    pub(crate) fn with_software_filter(mut self, software_filter: f64) -> Self {
        self.software_filter = if software_filter.is_finite() {
            software_filter.clamp(0.0, 1.0)
        } else {
            UNFILTERED
        };
        self
    }

    /// Expected afterpulses per armed cycle, `Σᵢ Cᵢ`.
    ///
    /// The probability that a click leaves at least one afterpulse behind is
    /// `1 − e^(−ΣC)`; for the reference detector at its 4.19 µs dead time that is
    /// 0.46, so nearly half the clicks are echoes of an earlier one.
    ///
    /// Nothing in the sampler needs it — the race works off the per-component
    /// cumulatives directly — so it exists to let the tests check the model
    /// against the measured afterpulse probability.
    #[cfg(test)]
    pub(crate) fn afterpulse_load(&self) -> f64 {
        self.afterpulse[..self.afterpulse_len]
            .iter()
            .map(|t| t.cumulative)
            .sum()
    }

    /// Samples the next click: how many pulse slots after the previous one it
    /// lands, and whether it was an afterpulse.
    ///
    /// # The model
    ///
    /// Write `m` for the slots since the detector re-armed, so the click sits at
    /// `n = dead_slots + m`. Two kinds of event compete for it:
    ///
    /// - **uncorrelated** — illumination or a dark count, a constant hazard
    ///   `p_uc = click_probability` per slot, memoryless;
    /// - **afterpulse** — a carrier trapped by the *previous* avalanche escaping
    ///   into an armed gate, hazard `Σᵢ aᵢ e^(−m/κᵢ)`, which decays away.
    ///
    /// The first of them to fire ends the interval, so the gap survives `m` slots
    /// with probability
    ///
    /// ```text
    /// S(m) = (1 − p_uc)^m · exp[−Σᵢ Cᵢ(1 − e^(−m/κᵢ))]
    /// ```
    ///
    /// — the geometric survival of the flat hazard times the exponential of the
    /// *integrated* afterpulse hazard. Note that the afterpulse term sits in the
    /// survival as well as in the rate: an afterpulse terminates the interval just
    /// as an ordinary count does, and leaving it out of the survival is the
    /// classic way to get a distribution that does not normalise and a rate that
    /// is biased high exactly where afterpulsing matters.
    ///
    /// # The sampler
    ///
    /// Rather than invert `S` — which has no closed-form inverse for more than one
    /// exponential — each hazard is raced against the others, which is exact
    /// because independent competing risks have exactly this product survival:
    ///
    /// - uncorrelated: `M_uc = ⌈ln u / ln(1 − p_uc)⌉`, the geometric inverse;
    /// - component `i`: its integrated hazard grows from `0` to `Cᵢ`, so with
    ///   `E = −ln u` exponential, `Mᵢ = ⌈−κᵢ·ln(1 − E/Cᵢ)⌉` — and if `E ≥ Cᵢ` the
    ///   component never fires at all. That defect is the physics: the trapped
    ///   charge escapes at most once, with probability `1 − e^(−Cᵢ)`.
    ///
    /// The gap is `dead_slots + min(…)` and the winner labels the cause. Cost is
    /// a couple of logarithms per hazard, with no rejection loop and no
    /// iteration, so a click costs the same whatever the parameters are.
    ///
    /// `u_uc` must be uniform on `(0, 1]`; `u_ap` likewise, one per component.
    /// Simultaneous winners are awarded to the earlier hazard — with per-slot
    /// probabilities of order `10⁻⁴` that happens to about one click in `10⁴`,
    /// and only mislabels it, never moves it.
    pub(crate) fn sample_click(&self, u_uc: f64, u_ap: &[f64; MAX_AFTERPULSE_COMPONENTS]) -> Click {
        let p = self.click_probability;
        let mut best = if p >= 1.0 || p <= 0.0 {
            // p >= 1: every live slot clicks. p <= 0: no loss model to apply, so
            // keep the degenerate "one slot per click" behaviour rather than hang.
            1
        } else {
            let ratio = u_uc.ln() / (1.0 - p).ln();
            if ratio.is_finite() {
                (ratio.ceil() as u64).max(1)
            } else {
                1
            }
        };
        let mut afterpulse = false;

        for (term, &u) in self.afterpulse[..self.afterpulse_len].iter().zip(u_ap) {
            // Exponential draw against this component's total escape budget.
            let e = -u.ln();
            if e >= term.cumulative {
                // The carriers of this population never made it into an armed
                // gate before the next click; nothing to race with.
                continue;
            }
            // m = −κ·ln(1 − E/C), rounded up to the next whole gate. Saturating
            // float-to-int keeps a numerically infinite m harmless.
            let m = ((-term.kappa * (-(e / term.cumulative)).ln_1p()).ceil() as u64).max(1);
            if m < best {
                best = m;
                afterpulse = true;
            }
        }

        Click {
            gap: self.dead_slots + best,
            afterpulse,
        }
    }

    /// Labels a click with the intensity it was sent at, given `u` uniform on `[0, 1)`.
    ///
    /// An uncorrelated click is evidence for the brighter intensity — it is more
    /// likely to have produced the photon that caused it — so it is labelled from
    /// the posterior `P(µ | click)`. An afterpulse is not: it was caused by an
    /// avalanche in some earlier slot, and the intensity in *its* slot was drawn
    /// independently, so it gets the prior. That distinction is what makes
    /// afterpulsing an intensity-independent background in the decoy analysis
    /// rather than something that corrupts the photon-number structure.
    pub(crate) fn intensity_for_click(&self, afterpulse: bool, u: f64) -> Intensity {
        let threshold = if afterpulse {
            self.p1_prior
        } else {
            self.p1_given_click
        };
        if u < threshold {
            Intensity::Mu1
        } else {
            Intensity::Mu2
        }
    }

    /// Whether a click at intensity `intensity` was a dark count rather than a
    /// detected photon, given `u` uniform on `[0, 1)`.
    ///
    /// Only meaningful for uncorrelated clicks: an afterpulse already has its own
    /// cause and is neither a dark count nor a detected photon.
    pub(crate) fn is_dark_click(&self, intensity: Intensity, u: f64) -> bool {
        u < self.dark_given_click[intensity as usize]
    }

    /// Whether a click survives the software gate, given `u` uniform on `[0, 1)`.
    ///
    /// `noise` is true for a click no photon of Alice's caused — a dark count or an
    /// afterpulse. Those are uniform over the hardware gate, so they pass with
    /// probability `f`; a photon detection is inside the software gate by
    /// construction and always passes.
    ///
    /// Rejection is a *reporting* decision, not a detector one. The avalanche
    /// happened: the rejected click still blanks the detector for its dead time and
    /// still leaves an afterpulse tail behind, so filtering costs count rate as
    /// well as removing errors.
    pub(crate) fn passes_software_filter(&self, noise: bool, u: f64) -> bool {
        !noise || u < self.software_filter
    }
}

/// One candidate click's worth of detector uniforms, drawn in a fixed order.
///
/// Every candidate consumes the same draws in the same order whether or not the
/// configuration enables afterpulsing or software filtering, and whether or not it
/// ends up being reported. That is what keeps Alice's and Bob's detector streams
/// aligned across configuration changes.
pub(crate) struct ClickDraws {
    /// Labels the click with the intensity Alice sent it at.
    pub intensity: f64,
    /// Decides whether an uncorrelated click was a dark count.
    pub dark: f64,
    /// Drives the uncorrelated hazard's geometric inverse; on `(0, 1]`.
    pub gap: f64,
    /// One exponential draw per afterpulse component; on `(0, 1]`.
    pub afterpulse: [f64; MAX_AFTERPULSE_COMPONENTS],
    /// Decides whether a noise click falls inside the software gate; on `[0, 1)`,
    /// so `f = 1` accepts every click.
    pub filter: f64,
}

impl ClickDraws {
    pub(crate) fn sample(rng: &mut Pcg64Mcg) -> Self {
        let intensity = rng.random();
        let dark = rng.random();
        // `random()` yields [0, 1); the geometric and exponential inverses need (0, 1].
        let gap = 1.0 - rng.random::<f64>();
        let mut afterpulse = [0f64; MAX_AFTERPULSE_COMPONENTS];
        for u in afterpulse.iter_mut() {
            *u = 1.0 - rng.random::<f64>();
        }
        Self {
            intensity,
            dark,
            gap,
            afterpulse,
            filter: rng.random(),
        }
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

    /// xorshift64* uniform stream on `(0, 1]`, so the statistical tests carry
    /// their own randomness and never depend on the simulator's RNG choice.
    struct Uniforms(u64);

    impl Uniforms {
        fn new() -> Self {
            Uniforms(0x2545_F491_4F6C_DD1D)
        }

        fn next(&mut self) -> f64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            1.0 - (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
        }

        fn next_click(&mut self, model: &DetectorModel) -> Click {
            let u = self.next();
            let mut u_ap = [0f64; MAX_AFTERPULSE_COMPONENTS];
            for x in u_ap.iter_mut() {
                *x = self.next();
            }
            model.sample_click(u, &u_ap)
        }
    }

    /// The reference detector: 80 MHz gating, 4.19 µs dead time, the measured
    /// double-exponential afterpulse hazard, and an illumination tuned to the
    /// uncorrelated hazard `p_uc = 6.03e-5` that the same fit returned.
    ///
    /// Every number this reproduces below comes from the 521 471-interval data
    /// set the report characterises, so this is the model's calibration point.
    fn reference_detector() -> DetectorModel {
        DetectorModel::new(
            6.025_290_1e-5,
            12.5e-9,
            4.1875e-6,
            0.0,
            None,
            &configs::backend::reference_afterpulse(),
        )
    }

    /// Sampled gaps must reproduce the non-paralyzable mean `dead_slots + 1/p`
    /// and never fall below the dead time.
    #[test]
    fn sampled_gaps_respect_dead_time_and_match_the_analytic_mean() {
        // 10 µs dead time at a 10 ns pulse period, 1 % click probability.
        let model = DetectorModel::new(0.01, 1e-8, 10e-6, 0.0, None, &[]);
        assert_eq!(model.dead_slots, 1000);

        let mut rng = Uniforms::new();
        let mut total = 0u64;
        let samples = 200_000;
        for _ in 0..samples {
            let gap = rng.next_click(&model).gap;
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
        let model = DetectorModel::new(1.0, pulse_distance, dead_time, 0.0, None, &[]);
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
        let with_dark = DetectorModel::new(eta, 1e-8, 0.0, 1e-3, None, &[]);
        let without_dark = DetectorModel::new(eta, 1e-8, 0.0, 0.0, None, &[]);

        assert!(with_dark.click_probability > without_dark.click_probability);
        assert_eq!(without_dark.dark_given_click, [0.0, 0.0]);
        // d = 1e-3 per gate against eta = 1e-4, so darks dominate the clicks.
        assert!(with_dark.dark_given_click[0] > 0.9);
    }

    /// The dim intensity is missed more often, so a larger share of its clicks are
    /// dark. This asymmetry is what makes e_mu2 > e_mu1 and gives the decoy bound
    /// a real vacuum yield to estimate.
    #[test]
    fn dim_intensity_collects_the_larger_dark_share() {
        let model = DetectorModel::new(0.002, 1e-8, 10e-6, 1e-6, Some(&DS), &[]);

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
        let model = DetectorModel::new(eta, 1e-8, 0.0, 0.0, Some(&DS), &[]);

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
        let model = DetectorModel::new(0.01, 1e-8, 10e-6, 1e-6, Some(&ds), &[]);

        assert!((model.p1_given_click - ds.p1).abs() < 1e-12);
    }

    /// A dead time shorter than one pulse period cannot block anything.
    #[test]
    fn sub_slot_dead_time_rounds_away() {
        let model = DetectorModel::new(0.1, 1e-8, 1e-9, 0.0, None, &[]);
        assert_eq!(model.dead_slots, 0);

        let click = model.sample_click(0.5, &[0.0; MAX_AFTERPULSE_COMPONENTS]);
        assert!(click.gap >= 1);
    }

    /// The sampler must reproduce the closed-form survival
    /// `S(m) = (1−p_uc)^m · exp[−ΣᵢCᵢ(1−e^(−m/κᵢ))]` it is supposed to draw from.
    ///
    /// This is the whole correctness claim of the exponential race: racing
    /// independent hazards and keeping the smallest gives exactly the product of
    /// their survivals, so the histogram is the model's — no rejection step, no
    /// discretisation fudge.
    #[test]
    fn afterpulse_sampler_reproduces_the_closed_form_survival() {
        let model = reference_detector();
        let p_uc = model.click_probability;
        let (kappa, c): (Vec<f64>, Vec<f64>) = model.afterpulse[..model.afterpulse_len]
            .iter()
            .map(|t| (t.kappa, t.cumulative))
            .unzip();

        let survival = |m: f64| -> f64 {
            let flat = m * (1.0 - p_uc).ln();
            let ap: f64 = kappa
                .iter()
                .zip(&c)
                .map(|(k, c)| c * (1.0 - (-m / k).exp()))
                .sum();
            (flat - ap).exp()
        };

        let samples = 400_000;
        let ladder = [10u64, 100, 1_000, 10_000, 50_000];
        let mut above = [0u64; 5];
        let mut rng = Uniforms::new();
        for _ in 0..samples {
            let m = rng.next_click(&model).gap - model.dead_slots;
            for (count, threshold) in above.iter_mut().zip(&ladder) {
                if m > *threshold {
                    *count += 1;
                }
            }
        }

        for (count, m) in above.iter().zip(&ladder) {
            let observed = *count as f64 / samples as f64;
            let expected = survival(*m as f64);
            assert!(
                (observed / expected - 1.0).abs() < 0.03,
                "S({m}) sampled as {observed} but the closed form says {expected}"
            );
        }
    }

    /// Calibration: at the operating point the data was taken at, the model has to
    /// return the measured numbers — a mean inter-click interval of 9492 gates
    /// (the data gives 9489) and 45 % of all clicks being afterpulses.
    ///
    /// Both are consequences of the *same* two amplitudes, which is why this is a
    /// test of the model and not of the fit: nothing here was tuned to the mean.
    #[test]
    fn reference_detector_reproduces_the_measured_click_statistics() {
        let model = reference_detector();
        assert_eq!(model.dead_slots, 335);

        // 1 − e^(−ΣC) is the chance a click leaves an afterpulse behind at all.
        let load = model.afterpulse_load();
        assert!(
            (1.0 - (-load).exp() - 0.4636).abs() < 1e-3,
            "afterpulse load {load} does not match the fitted 0.46"
        );

        let samples = 400_000;
        let mut rng = Uniforms::new();
        let (mut total, mut afterpulses) = (0u64, 0u64);
        for _ in 0..samples {
            let click = rng.next_click(&model);
            total += click.gap;
            afterpulses += click.afterpulse as u64;
        }

        let mean = total as f64 / samples as f64;
        assert!(
            (mean / 9491.9 - 1.0).abs() < 0.02,
            "mean interval {mean} gates, measurement says 9489"
        );

        // Fewer than the 46 % above: a click that would have afterpulsed is often
        // beaten to it by the illumination, and then it counts as an ordinary one.
        let share = afterpulses as f64 / samples as f64;
        assert!(
            (share - 0.4483).abs() < 0.01,
            "afterpulse share {share} deviates from the closed-form 0.4483"
        );
    }

    /// Afterpulsing is an extra hazard, so it can only shorten intervals: the
    /// detector counts faster than its illumination alone would justify, which is
    /// exactly why an uncorrected count rate overestimates the channel yield.
    #[test]
    fn afterpulsing_inflates_the_count_rate() {
        let with_ap = reference_detector();
        let without_ap = DetectorModel::new(6.025_290_1e-5, 12.5e-9, 4.1875e-6, 0.0, None, &[]);

        let mean = |model: &DetectorModel| {
            let mut rng = Uniforms::new();
            let samples = 200_000;
            (0..samples).map(|_| rng.next_click(model).gap).sum::<u64>() as f64 / samples as f64
        };

        let (fast, slow) = (mean(&with_ap), mean(&without_ap));
        assert!(
            (slow / fast - 1.784).abs() < 0.05,
            "afterpulsing should raise the rate by 1.78x, got {}",
            slow / fast
        );
        assert_eq!(without_ap.afterpulse_load(), 0.0);
    }

    /// Lengthening the dead time lets more of the trapped charge escape unseen, so
    /// each component is suppressed by `e^(−Δτ_d/τᵢ)`. The slow component decays
    /// far less, which is why it is what survives a long hold-off and sets the
    /// residual afterpulse floor.
    #[test]
    fn dead_time_suppresses_afterpulsing_exponentially() {
        let components = configs::backend::reference_afterpulse();
        let load = |dead_time: f64| {
            DetectorModel::new(1e-4, 12.5e-9, dead_time, 0.0, None, &components).afterpulse_load()
        };

        // Per-component suppression, checked one component at a time.
        for component in &components {
            let single = std::slice::from_ref(component);
            let at = |dead_time: f64| {
                DetectorModel::new(1e-4, 12.5e-9, dead_time, 0.0, None, single).afterpulse_load()
            };
            let expected = (-10e-6f64 / component.tau).exp();
            let ratio = at(14.1875e-6) / at(4.1875e-6);
            assert!(
                (ratio / expected - 1.0).abs() < 1e-3,
                "tau = {} s suppressed by {ratio}, expected {expected}",
                component.tau
            );
        }

        assert!(load(20e-6) < load(10e-6) && load(10e-6) < load(4.1875e-6));
        // The report's figure: 0.46 at 4 µs, 0.21 at 10 µs, 0.095 at 20 µs.
        assert!((1.0 - (-load(10e-6)).exp() - 0.21).abs() < 0.02);
        assert!((1.0 - (-load(20e-6)).exp() - 0.095).abs() < 0.02);
    }

    /// With no components configured the sampler must fall back to exactly the
    /// geometric gap it drew before afterpulsing existed, whatever the afterpulse
    /// uniforms happen to be.
    #[test]
    fn without_components_the_gap_is_untouched() {
        let model = DetectorModel::new(0.01, 1e-8, 10e-6, 0.0, None, &[]);
        let mut rng = Uniforms::new();
        for _ in 0..1_000 {
            let u = rng.next();
            let noisy = model.sample_click(u, &[rng.next(), rng.next()]);
            assert_eq!(
                noisy,
                model.sample_click(u, &[0.0; MAX_AFTERPULSE_COMPONENTS])
            );
            assert!(!noisy.afterpulse);
        }
    }

    /// An afterpulse is fired by an earlier avalanche, so the intensity in its own
    /// slot is still a fresh coin toss: it must be labelled from the prior, while
    /// an ordinary click keeps the posterior that favours the brighter intensity.
    #[test]
    fn afterpulses_are_labelled_from_the_prior() {
        let model = DetectorModel::new(0.002, 1e-8, 10e-6, 0.0, Some(&DS), &[]);
        assert!(model.p1_given_click > DS.p1);

        // Just below the prior: mu1 for an afterpulse, mu2 for an ordinary click.
        let u = DS.p1 - 1e-9;
        assert_eq!(model.intensity_for_click(true, u), Intensity::Mu1);
        assert_eq!(model.intensity_for_click(false, u), Intensity::Mu1);
        let u = DS.p1 + 1e-9;
        assert_eq!(model.intensity_for_click(true, u), Intensity::Mu2);
        assert_eq!(model.intensity_for_click(false, u), Intensity::Mu1);
    }

    /// The software gate keeps every photon detection and only the fraction `f` of
    /// the background, which is flat across the hardware gate.
    #[test]
    fn software_filter_keeps_the_signal_and_thins_the_noise() {
        let model = reference_detector().with_software_filter(0.25);

        for u in [0.0, 0.2499, 0.25, 0.9999] {
            assert!(
                model.passes_software_filter(false, u),
                "a photon detection is inside the software gate by construction"
            );
        }
        assert!(model.passes_software_filter(true, 0.2499));
        assert!(!model.passes_software_filter(true, 0.25));
        assert!(!model.passes_software_filter(true, 0.9999));
    }

    /// `f = 1` is the unfiltered detector, and it has to accept the whole `[0, 1)`
    /// range of the draw — otherwise leaving the filter unconfigured would quietly
    /// discard a sliver of the background.
    #[test]
    fn unfiltered_acceptance_keeps_every_click() {
        let default = reference_detector();
        let explicit = reference_detector().with_software_filter(1.0);

        for u in [0.0, 0.5, 1.0 - f64::EPSILON / 2.0] {
            assert!(default.passes_software_filter(true, u));
            assert!(explicit.passes_software_filter(true, u));
        }
    }

    /// An acceptance outside `[0, 1]` is clamped, and a non-finite one falls back to
    /// no filtering — a `NaN` comparison would otherwise reject every click and
    /// leave the detector mute.
    #[test]
    fn out_of_range_acceptance_is_clamped() {
        let at = |f: f64| reference_detector().with_software_filter(f);

        assert!(at(2.0).passes_software_filter(true, 0.9999));
        assert!(!at(-1.0).passes_software_filter(true, 0.0));
        assert!(at(f64::NAN).passes_software_filter(true, 0.9999));
        // f = 0 is a real setting, not a disabled one: it rejects all background.
        assert!(!at(0.0).passes_software_filter(true, 0.0));
        assert!(at(0.0).passes_software_filter(false, 0.9999));
    }

    /// Disabled detector effects reduce to the previous loss-only behaviour.
    #[test]
    fn disabled_effects_reduce_to_plain_transmission() {
        let model = DetectorModel::new(0.25, 1e-8, 0.0, 0.0, None, &[]);

        assert_eq!(model.dead_slots, 0);
        assert!((model.click_probability - 0.25).abs() < 1e-15);
        assert_eq!(model.dark_given_click, [0.0, 0.0]);
    }
}
