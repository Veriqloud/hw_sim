# Hardware Simulator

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

Set the optional top-level `log_rotation` field in the JSON configuration to select
the log file rotation frequency. For example, add `"log_rotation": "hourly"` to
use a new file every hour.

Accepted values are `minutely`, `hourly`, `daily` (the default when omitted), and
`never` (no time-based rotation). With `hourly`, a new file is used at the start
of each hour. Restart the simulator after changing this setting. Each startup
still creates a new file with a unique ID. This setting does not limit file size
or delete old log files. Use `--logs-location` to select the output directory.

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

Five `backend_config` parameters describe the single-photon detector and the
pace it runs at. They apply identically in both source modes. All are optional
and fall back to the defaults below, so configuration files written before they
existed keep loading — note that `software_filter` then applies its default
quarter-width gate, which does change their statistics.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `dead_time` | `10e-6` (10 µs) | Seconds the detector stays blind after a click. `0.0` disables it. |
| `dark_count_probability` | `1e-6` | Dark-count probability per gate, over the full gate. `0.0` disables them. |
| `afterpulse` | `[]` | Exponential components of the afterpulse hazard, over the full gate. Empty disables it; the shipped files set the measured ones. |
| `software_filter` | `0.25` | Fraction of the gate window the software gate keeps. `1.0` disables filtering. |
| `speedup` | `1.0` | How much faster than real time the simulation runs. |

**Dead time** puts a hard floor under the gap between two detections, so the GC
values the simulator emits are never closer together than `dead_time`. Beyond
that floor the gaps are drawn from the detector's arrival statistics rather than
being a fixed stride, which means the observed count rate saturates at
`1 / dead_time` however bright the source is — 100 kcps at the default.

Note that this caps throughput: with the shipped `pulse_distance = 12.5e-9` and
`eta = 0.01` the raw click rate would be 800 kcps, but a real detector with the
shipped 15 µs dead time cannot deliver more than 67 kcps, and the simulator's rate
limiter slows generation to match. Lower `dead_time` if a test needs the uncapped
rate; leave it at the physical value for anything that looks at rates.

**Dark counts** fire whether or not Alice's pulse arrived, so they carry a result
uncorrelated with her state and are wrong half the time after sifting. Because a
dim pulse is missed more often, a larger share of its clicks are dark — which is
what makes the decoy intensity's error rate exceed the signal intensity's and
gives the decoy-state analysis a non-zero vacuum yield to work with.

They are configured as a probability **per gate**, `p_dc`, not as a rate: that is
the quantity the datasheet and the afterpulse fit both work in, and it is the one
that does not silently change meaning when the clock does. A rate `D` in counts per
second is `p_dc = D · pulse_distance`, so the 100 cps of a typical InGaAs SPAD is
`1.25e-6` at the shipped 12.5 ns gate period — which is what the shipped files
carry. Because the value is per gate, changing `pulse_distance` or `speedup` leaves
the detector it describes alone; only the counts per second follow the clock.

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
afterpulse only shows up when it beats the illumination to the next gate. Measured
with the software filter off (`"software_filter": 1.0`), so these are the raw
afterpulse numbers the filter below then works on:

| Operating point | afterpulse share of clicks | count rate | QBER floor |
| --- | --- | --- | --- |
| `hw_sim_config` at 10 µs (η = 0.01) | 3 % | 89 kcps (1.003×) | 1.5 % |
| `hw_sim_decoy_config` at 10 µs (µ̄η ≈ 3.8e-3) | 6 % | 76 kcps (1.015×) | 3 % |
| detector's own point (4.19 µs, µη = 6e-5) | 45 % | 1.78× | 22 % |

These were measured at a 10 µs dead time. The shipped files now hold 15 µs, which
suppresses both components further — 0.15 rather than 0.21 afterpulses per armed
cycle — so the first two rows are upper bounds on the shipped point, at a count
rate lower in proportion to the longer hold-off.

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

**The software filter** is Bob's timing cut, and the lever against everything in
the two paragraphs above. The hardware gate is a full pulse period wide, but the
signal pulse is temporally narrow and sits at the gate peak, whereas dark counts
and afterpulses are flat in time across the whole gate. Accepting only a narrow
window around the signal therefore keeps every photon detection and throws away
all but a fraction `f` of the background:

```json
"software_filter": 0.25
```

Everything else stays as measured. `dark_count_probability` and the `afterpulse`
amplitudes are referenced to the *full* gate — that is how the reference detector
was characterised, in wide gates with no filter — and `f` is applied on top of
them rather than folded into them, so the two sets of numbers stay independent.

Filtering is not free, because a rejected click still *happened*: the avalanche
blanked the detector for its full dead time and left its own afterpulse tail
behind. It is simply never reported. So each reported click costs one candidate
click per acceptance probability `1 − (1−f)·(noise share)`, and the count rate
falls by exactly that factor:

| Operating point | afterpulse share | count rate (vs `f = 1`) | QBER floor |
| --- | --- | --- | --- |
| detector's own point (4.19 µs, µη = 6e-5), `f = 1` | 45 % | 8.5 kcps | 22 % |
| the same at `f = 0.25` | 17 % | 5.6 kcps (0.66×) | 8 % |
| `hw_sim_config` at 10 µs, `f = 0.25` | 0.7 % | 87 kcps (0.98×) | 0.3 % |
| `hw_sim_decoy_config` at 10 µs, `f = 0.25` | 1.5 % | 73 kcps (0.96×) | 0.7 % |

The first two rows are why the parameter exists, and why `0.25` is the default: at
the detector's own operating point afterpulsing alone puts a 22 % floor under the
QBER, far above the ~11 % BB84 limit, and a quarter-width software gate is what
brings it under, at the cost of a third of the counts. It is not an optional
refinement for this detector — a real deployment filters, so the simulator does
too. At the shipped operating points the background is small to begin with, so the
same setting costs only 2–4 % of the rate and takes the QBER floor down with it.

Set `"software_filter": 1.0` to switch filtering off, e.g. to see the raw detector
statistics or to reproduce runs from before the parameter existed. `f = 0.0` is
legal too and means a perfect filter: every dark count and afterpulse is rejected,
and only photon detections are reported.

**Speedup** compresses the clock. `"speedup": 10.0` delivers in one second what
the hardware would take ten seconds to produce, so a session of a given wall-clock
length collects ten times the counts — detections, dark counts and all. It is
equivalent to scaling `pulse_distance` and `dead_time` down by the factor: every
per-gate probability, the dark counts included, is left alone, so
the data is bit-identical to a real-time run of the same seed and only arrives
sooner. Use it to reach a decoy-state or finite-key sample size without waiting
out the detector's real `1 / dead_time` ceiling — 67 kcps at the shipped 15 µs.
Values below `1.0` slow the simulation down instead.

**Choosing a value.** The binding limit is the stack, not the simulator's physics.
Standalone, generation sustains several Mcps at a one-decoy operating point even
on a modest box — orders of magnitude above the count rate of a typical
configuration — but that says almost nothing about a stack run, because what
binds a stack run is the per-batch IPC round trip and the node's postprocessing.

Measured end to end on a 12-core / 24-thread Ryzen 9 5900X (`hw_sim` + `gc` +
`kms` + `node`, both players, one-decoy, 1e7 `clicks_per_round`, a 43.0 kcps
source rate and QBER 2.6%):

| | count rate | vs real time |
| --- | --- | --- |
| node's key output keeps pace with acquisition | ~3.44 Mcps | 80x |
| largest `speedup` still tracked exactly | ~4.30 Mcps | 100x |
| ceiling | ~4.86 Mcps | 120x |

**Two thresholds, and they are far apart.** That the rate limiter tracks the
requested factor says only that the *simulator* is on schedule; the node can be
falling behind underneath it. The simulator tracks exactly up to 100x, but there
the node's key deliveries already run 20% slower than acquisition and the gap
between a round's acquisition ending and its keys reaching the kms grows ~0.7 s
per round. 80x is the highest factor at which key output holds the acquisition
cadence over 18 rounds. Measure the delivery cadence, not just the round period,
or the safe value comes out far too high.

**The ceiling is a count rate, so it is not a speedup.** Divide it by the count
rate your configuration actually produces: the shipped decoy config runs at
43.0 kcps, hence 80x, but `hw_sim_config` at a 10 µs dead time (87 kcps) reaches
only ~40x and `hw_sim_decoy_config` at the same dead time (73 kcps) ~47x. A
`speedup` that is safe for one operating point will overrun another. The shipped
15 µs dead time lowers both rates by about a third and raises those factors in
proportion.

Postprocessing is what saturates. An uncontended round of 1e7 counts costs
~2.5 s — sifting 0.2 s, Cascade 1.0 s, privacy amplification 1.2 s — so once
acquisition is shorter than that, rounds overlap and run concurrently. That is
sustainable for a while: at 80x the node holds ~2 rounds in flight on ~1.9
cores, contention inflates each to ~5.7 s, and it still clears them at the rate
they arrive. It breaks when the inflation outruns the added concurrency — at
100x the node spreads to ~2.7 cores and the backlog grows instead. Core count is
not the lever, with 24 threads available and fewer than three ever used; the
per-round working set and single-core speed are.

Privacy amplification is the term that varies, 1.0 s to 1.5 s between rounds of
the same size even with the machine otherwise idle, because the transform size
follows the final key length.

Overrunning the consumer does *not* degrade gracefully: the simulator keeps
producing, the FIFOs stay full, and the node stalls without producing key rather
than simply running slower. So leave headroom rather than configuring the measured
edge, and re-measure the pipeline after changing the operating point — a benchmark
of `hw_sim` alone overstates the safe value by orders of magnitude. The shipped
configs use `10.0`, an eighth of the 80x the shipped operating point sustains
here — but that is one machine's measurement, so re-check it on a slower box
before trusting it.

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

## Random Streams and Sessions

Alice's and Bob's simulators are correlated only through the configured `seed`. At every session
start, each simulator adds one to its session seed and restarts its random streams from it. A new
session therefore does not replay the previous one, even if one side generated more batches before
it stopped.

Both simulators must see the same number of session starts. If only one of them restarts, or misses
a start, the results are no longer correlated (QBER around 50%) and no error is reported. Restart
both simulators to recover. Restarting them also replays the sequence from the configured seed.

## Simulating QKD Attacks

The simulator includes a built-in feature to simulate an attack on the quantum channel. When active, this mode forces the Quantum Bit Error Rate (QBER) to **50%** by default, or to the value given with `--qber` (e.g. `start_attack --qber 0.2`; JSON: `{"command":"start_attack","qber":0.2}`), rendering the key exchange insecure.

This feature is controlled through the simulator runtime control socket.

## Runtime Control Socket

When the simulator starts, it opens a Unix socket for newline-delimited JSON commands:

* Alice default: `/tmp/hw_sim_alice_control.socket`
* Bob default: `/tmp/hw_sim_bob_control.socket`

The path can be overridden with `control_socket_path` in `ipc_config`.

Supported commands:

```json
{"command":"start_attack"}
{"command":"stop_attack"}
{"command":"pause","duration_ms":5000}
{"command":"synchronize","batches_to_discard":4}
{"command":"resume"}
```

The three recalibration messages form one coordinated exchange. Use `hw_sim_control recalibrate`
instead of sending them manually. `pause` is handled at batch boundaries; it does not interrupt an
in-progress FIFO read/write.

Each command receives a newline-delimited JSON response:

```json
{"status":"ok"}
{"status":"ok","progress":{"batch_count":10}}
{"status":"error","message":"pause already pending or running"}
```

### Local control client

The `hw_sim_control` binary sends a command to both members of a local Alice/Bob pair:

```bash
cargo run -p hw_sim_control -- start_attack
cargo run -p hw_sim_control -- stop_attack
cargo run -p hw_sim_control -- recalibrate --duration 5000
```

It uses the default sockets listed above. Custom local paths can be selected with
`--alice-socket PATH` and `--bob-socket PATH`. Commands are sent to both sockets
concurrently, and the process exits with an error if either simulator rejects the command or
cannot be reached.

The client only supports local Unix sockets. It does not expose TCP, IP address, or port
options.

At startup, the simulator removes its stale idle acknowledgement, starts the filesystem watcher, and creates the configured hardware-ready file.

The recalibration command pauses both simulators, compares their generation progress, and makes the
lagging simulator generate and discard the missing batches. Once both seeded random streams are
synchronized, the simulators wait through the watcher for the idle acknowledgement created by `gc`,
sleep for the requested duration, reset the IPC FIFOs, and recreate their hardware-ready files. A
stale idle acknowledgement is removed before starting, but the new one is left for `gc` to remove
when the node resumes.

The handshake paths must match between each `hw_sim` and `gc` pair:

| `hw_sim` IPC configuration | `gc` configuration |
| --- | --- |
| `qkd_ready_path` | `ready_flag_path` |
| `node_idle_path` | `node_idle_flag_path` |

When Alice and Bob share the same filesystem, use player-specific paths, for example:

| Player | Hardware ready | Node idle |
| --- | --- | --- |
| Alice | `/tmp/qkd_ready_alice` | `/tmp/node_idle_alice` |
| Bob | `/tmp/qkd_ready_bob` | `/tmp/node_idle_bob` |

Do not share one hardware-ready file between two independent simulator processes: the first simulator to finish could advertise readiness while the other is still recalibrating.

To recalibrate a local Alice/Bob pair, run `hw_sim_control recalibrate`. Each consuming node must
also enable `support_recalibration` so it polls `gc`, closes its FIFO readers while the hardware is
unavailable, and reopens the recreated FIFOs afterwards.

This filesystem handshake belongs to the standalone `simulator` runtime. A binary embedding `sim_lib` directly gets batch generation, session lifecycle, and attack controls, but must provide its own recalibration orchestration if it needs to simulate runtime pauses.
