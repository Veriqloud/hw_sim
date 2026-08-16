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

Three `backend_config` parameters describe the single-photon detector and the
pace it runs at. They apply identically in both source modes. All are optional
and fall back to the defaults below, so configuration files written before they
existed keep loading unchanged.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `dead_time` | `10e-6` (10 µs) | Seconds the detector stays blind after a click. `0.0` disables it. |
| `dark_count_rate` | `100.0` | Dark counts per second. `0.0` disables them. |
| `speedup` | `1.0` | How much faster than real time the simulation runs. |

**Dead time** puts a hard floor under the gap between two detections, so the GC
values the simulator emits are never closer together than `dead_time`. Beyond
that floor the gaps are drawn from the detector's arrival statistics rather than
being a fixed stride, which means the observed count rate saturates at
`1 / dead_time` however bright the source is — 100 kcps at the default.

Note that this caps throughput: with the shipped `pulse_distance = 1e-8` and
`eta = 0.01` the raw click rate would be 1 Mcps, but a real detector with a 10 µs
dead time cannot deliver more than 100 kcps, and the simulator's rate limiter
slows generation to match. Lower `dead_time` if a test needs the uncapped rate;
leave it at the physical value for anything that looks at rates.

**Dark counts** fire whether or not Alice's pulse arrived, so they carry a result
uncorrelated with her state and are wrong half the time after sifting. Because a
dim pulse is missed more often, a larger share of its clicks are dark — which is
what makes the decoy intensity's error rate exceed the signal intensity's and
gives the decoy-state analysis a non-zero vacuum yield to work with.

**Speedup** compresses the clock. `"speedup": 10.0` delivers in one second what
the hardware would take ten seconds to produce, so a session of a given wall-clock
length collects ten times the counts — detections, dark counts and all. It is
equivalent to scaling `pulse_distance` and `dead_time` down by the factor while
scaling `dark_count_rate` up by it: every per-pulse probability is left alone, so
the data is bit-identical to a real-time run of the same seed and only arrives
sooner. Use it to reach a decoy-state or finite-key sample size without waiting
out the detector's real 100 kcps ceiling. Values below `1.0` slow the simulation
down instead.

Speedup is bounded by how fast the host can generate batches; past that point the
rate limiter stops sleeping and the simulation simply runs flat out, below the
requested factor.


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


