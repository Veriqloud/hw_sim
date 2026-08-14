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


