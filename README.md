# Hardware Simulator

> **Vendored copy.** This is `Veriqloud/hw_sim`, brought into this repository so
> the simulator can be changed alongside the node. It keeps its own cargo
> workspace and is excluded from the top-level one, so it stays a self-contained
> project that can be diffed against upstream. `node` depends on `sim_lib` by
> path; `kiwi_hw_control/config/gen_config` still takes the `configs` crate from
> the public upstream repo, which is deliberate — that build must stay free of
> private dependencies.
>
> Changes made here that are not yet upstream:
> - decoy click rates follow the per-pulse intensity (`P(mu1 | click)` posterior)
> - the echoed GC batch is read in one bulk `read_exact` rather than one 16-byte
>   `read_exact` per click, and the record count comes from the batch being
>   handshaked instead of `BATCH_SIZE`

This project contains a simulator of the VeriQloud QKD hardware, along with a controller to manage it for test purposes.
The simulator mimics a quantum key distribution protocol between Alice (the source) and Bob (the detector). In this simulator, no communication is used to have the expected correlation but instead a preshared seed. This simulator is not intended to be used in any production environment, and only used for test and debug purposes.


## Building the Binaries

The project is built using Rust and Cargo. The binaries can be built for release with the following command:

```bash
cargo build --release
```


### Configuration

The simulator expects a configuration file, likely in JSON format. The configuration file specifies various parameters for the simulation. While the exact structure is defined in the `configs` crate, it includes:

*   Paths to input and output files
*   Hardware parameters (qber, pulse_rate, etc.)
*   Logging configuration

The configuration files can be generated using the [QLine Auto Setup Tool](https://github.com/Veriqloud/qline_backend/tree/master/auto_setup).

This tool simplifies the setup and deployment of Alice (source) and Bob (detector) nodes by automatically generating all necessary configuration files and run scripts.

#### Source model

`eta` is the single-photon transmission of the channel. What a pulse *is*
depends on whether `decoy_states` is configured, and the two model different
sources on purpose:

*   **With `decoy_states`** the source is an attenuated laser. Each pulse is a
    coherent state of mean photon number µ and clicks with probability
    `1 − e^(−µ·η)`, so the photon-number statistics that the decoy-state
    analysis depends on are present.
*   **Without `decoy_states`** the source is an ideal single-photon source. Every
    pulse carries exactly one photon, which arrives with probability `eta` — so
    `eta` is the click probability directly. There are no multi-photon pulses,
    which is exactly why no decoy analysis is needed in this mode.

#### Detector model

Four `backend_config` parameters describe the single-photon detector and the
pace it runs at. They apply identically in both source modes. All are optional
and fall back to the defaults below, so configuration files written before they
existed keep loading unchanged.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `dead_time` | `10e-6` (10 µs) | Seconds the detector stays blind after a click. `0.0` disables it. |
| `dark_count_rate` | `100.0` | Dark counts per second. `0.0` disables them. |
| `afterpulse` | `[]` | Exponential components of the afterpulse hazard. Empty disables it; the shipped files set the measured ones. |
| `speedup` | `1.0` | How much faster than real time the simulation runs. |

**Dead time** puts a hard floor under the gap between two detections, so the GC
values the simulator emits are never closer together than `dead_time`. Beyond
that floor the gaps are drawn from the detector's arrival statistics rather than
being a fixed stride, which means the observed count rate saturates at
`1 / dead_time` however bright the source is — 100 kcps at the default.

Note that this caps throughput: with the shipped `pulse_distance = 12.5e-9` and
`eta = 0.01` the raw click rate would be 800 kcps, but a real detector with a
10 µs dead time cannot deliver more than 100 kcps, and the simulator's rate
limiter slows generation to match. Lower `dead_time` if a test needs the uncapped
rate; leave it at the physical value for anything that looks at rates.

**Dark counts** fire whether or not Alice's pulse arrived, so they carry a result
uncorrelated with her state and are wrong half the time after sifting. Because a
dim pulse is missed more often, a larger share of its clicks are dark — which is
what makes the decoy intensity's error rate exceed the signal intensity's and
gives the decoy-state analysis a non-zero vacuum yield to work with.

**Afterpulses** are the detector's memory. An avalanche leaves charge trapped in
the multiplication region; each carrier that escapes into a later armed gate
fires the detector again, with nothing to do with what Alice sent. The escape
rate decays with the trap lifetime, so each component is given as

```json
"afterpulse": [
    { "tau": 3.5183e-6,  "p_ap": 1.2543  },
    { "tau": 1.73944e-5, "p_ap": 0.30703 }
]
```

where `tau` is the detrapping time constant in seconds and `p_ap` the afterpulses
that population would produce per avalanche at *zero* hold-off. The dead time
suppresses it to `p_ap · e^(−dead_time/tau)`, so the pair above is a property of
the detector and stays valid when `dead_time` is changed. Real InGaAs SPADs need
two components — a fast one and a slow one — and it is the slow one that survives
a long hold-off and sets the residual floor. At most two are used.

The values shown are the measured parameters of the AUREA detector
(`configs::backend::reference_afterpulse()`), fitted on 521 471 click timestamps,
and are what the shipped configuration files carry. Long dead times are the
lever against them: the expected afterpulses per armed cycle fall 0.46 → 0.21 →
0.095 at 4.19, 10 and 20 µs of hold-off, at the cost of the saturated count rate.

How much they actually cost depends on the operating point, because an
afterpulse only shows up when it beats the illumination to the next gate:

| Operating point | afterpulse share of clicks | count rate | QBER floor |
| --- | --- | --- | --- |
| shipped `hw_sim_config` (10 µs, η = 0.01) | 3 % | 89 kcps (1.003×) | 1.5 % |
| shipped `hw_sim_decoy_config` (10 µs, µ̄η ≈ 3.8e-3) | 6 % | 76 kcps (1.015×) | 3 % |
| detector's own point (4.19 µs, µη = 6e-5) | 45 % | 1.78× | 22 % |

The last row is the regime the detector was characterised in and the one the
decoy-state analysis was done for; reproducing it needs `"dead_time": 4.1875e-6`
and a far smaller `eta`. Note also that the model resets its memory at every
click, so it only tracks the *last* avalanche: at the shipped `eta` the
dimensionless ratio `s = p_uc·tau/T` is well above 1, cumulative afterpulsing
from several recent avalanches is not represented, and the 3 % above is
therefore an under-estimate.

Like dark counts, afterpulses are uncorrelated with Alice's state, but they
differ in one way that matters for decoy analysis: an afterpulse is caused by an
*earlier* avalanche, so its intensity label follows the prior rather than the
click posterior. Afterpulsing is therefore a background common to both
intensities — it inflates the apparent vacuum yield instead of corrupting the
photon-number structure the decoy bound rests on.

**Speedup** compresses the clock. `"speedup": 10.0` delivers in one second what
the hardware would take ten seconds to produce, so a session of a given wall-clock
length collects ten times the counts — detections, dark counts and all. It is
equivalent to scaling `pulse_distance` and `dead_time` down by the factor while
scaling `dark_count_rate` up by it: every per-pulse probability is left alone, so
the data is bit-identical to a real-time run of the same seed and only arrives
sooner. Use it to reach a decoy-state or finite-key sample size without waiting
out the detector's real 100 kcps ceiling. Values below `1.0` slow the simulation
down instead.

**Choosing a value.** The binding limit is the stack, not the simulator's physics.
Standalone, generation sustains ~8 Mcps on a modest 2-core box at the one-decoy
operating point measured below — hundreds of times the count rate of a typical
configuration — but that number says almost nothing about a stack run, because
what binds a stack run is the per-batch IPC round trip and the node's
postprocessing.

Measured end to end on a 4-thread 2.3 GHz box (`hw_sim` + `gc` + `kms` + `node`,
both players, one-decoy, 1e6 `key_size_per_round`, QBER 3.5%):

| | count rate | vs real time |
| --- | --- | --- |
| ceiling | ~1.28 Mcps | 46x |
| largest `speedup` still tracked exactly | ~1.23 Mcps | 44x |

**The ceiling is a count rate, so it is not a speedup.** Divide it by the count
rate your configuration actually produces: that rig runs at 27.9 kcps, hence 46x,
but the shipped `hw_sim_config` (89 kcps) reaches only ~14x and
`hw_sim_decoy_config` (76 kcps) ~17x on the same machine. A `speedup` that is safe
for one operating point will overrun another.

At the ceiling the node's postprocessing is what saturates — a 93% duty cycle,
1.45 s per round of 2.0M counts. It is worth knowing where that ceiling has been
before: the GC echo the simulator blocks on used to be read one 16-byte record per
*click*, and that one syscall per detection, not any part of the physics or the
postprocessing, capped the whole stack at 505 kcps (18x) until it was made a
single bulk read.

Overrunning the consumer does *not* degrade gracefully: the simulator keeps
producing, the FIFOs stay full, and the node stalls without producing key rather
than simply running slower. So leave headroom rather than configuring the measured
edge, and re-measure the pipeline after changing the operating point — a benchmark
of `hw_sim` alone overstates the safe value by orders of magnitude. The shipped
configs use `2.0`, which is well inside the headroom above at any of these
operating points.

Below the ceiling the rate limiter tracks the requested factor exactly. It
schedules against the session start rather than per batch, so a transient stall
is repaid in full afterwards, at a rate equal to the spare capacity — another
reason to leave headroom rather than run near the limit.


### Example

To run the simulator for Alice :
```bash
cargo run --bin simulator -- --config-path ~/.config/qline/alice/hw_sim_config.json
```

The `simu_controller` is a command-line tool provided to test the `simulator`. It acts as a client, sending commands and data to the simulator to verify its functionality and performance. 

To run the simu_controller for Alice :
```bash
cargo run --bin simu_controller -- --config-path ~/.config/qline/alice/hw_sim_config.json alice 1000
```

## Simulating QKD Attacks

The simulator includes a built-in feature to simulate an attack on the quantum channel. When active, this mode forces the Quantum Bit Error Rate (QBER) to **50%**, rendering the key exchange insecure.

This feature is controlled via Unix signals, allowing you to trigger or stop an attack from an external script or terminal without interfering with the hardware registers (MMIO).

*   **Start Attack (QBER -> 50%):**
    ```bash
    pkill -USR1 simulator
    ```
*   **Stop Attack (Back to normal QBER):**
    ```bash
    pkill -USR2 simulator
    ```

When a signal is received, the simulator will log a warning (for `SIGUSR1`) or an info message (for `SIGUSR2`) to confirm the state change.


