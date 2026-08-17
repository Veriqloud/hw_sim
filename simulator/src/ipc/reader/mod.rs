pub mod errors;

use memmap2::MmapOptions;
use sim_lib::hardware::modes::SimulatorMode;
use sim_lib::simulation::batches::QkdBatch;
use std::collections::VecDeque;
use std::fs::OpenOptions as StdOpenOptions;
use std::time::Duration;
use std::{fs::File, io::Read};

use crate::{backend::actor::ActorHandle as SimulatorHandle, ipc::Command};

use super::writer::actor::IPCWriterActorHandle;

// --- MMIO Constants ---
const INIT_RESET_MMIO_MAP_OFFSET: u64 = 0x12000;
const COMMAND_TRIGGER_ADDR_BYTES: usize = 16;
const GENERATION_START_MMIO_MAP_OFFSET: u64 = 0x1000;
const MMIO_MAP_LEN: usize = 0x1000;
const GENERATION_START_ADDR_BYTES: usize = 24;
const POLLING_INTERVAL_MS: u64 = 50;

pub struct IPCReader {
    command_path: String,
    gc_read_file: File,
    writer_handle: IPCWriterActorHandle,
    simulator_handle: SimulatorHandle,
    last_known_command_trigger_value: u32,
    last_known_init_reset_value: u32,
    simulator_mode: SimulatorMode,
    /// Pre-generated batches waiting to be consumed by the next GC arrival.
    batch_queue: VecDeque<QkdBatch>,
    /// Whether to interleave 8-byte zero pads between GCR records (hardware protocol).
    use_gcr_padding: bool,
    /// Reused landing buffer for one batch of echoed GC records. Grows to the
    /// largest batch handshaked so far and is never shrunk, so a steady stream of
    /// equal-sized batches allocates once.
    gc_record_scratch: Vec<u8>,
}

/// Synchronously reads a u32 value from a memory-mapped device.
fn read_u32_from_mmio(
    device_path: &str,
    map_offset: u64,
    map_len: usize,
    value_addr_bytes: usize,
) -> Result<u32, std::io::Error> {
    if !value_addr_bytes.is_multiple_of(4) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "MMIO address must be u32-aligned",
        ));
    }
    if value_addr_bytes + 4 > map_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "MMIO address out of bounds for the mapped length",
        ));
    }

    let file = StdOpenOptions::new().read(true).open(device_path)?;
    unsafe {
        let mmap = MmapOptions::new()
            .len(map_len)
            .offset(map_offset)
            .map(&file)?;
        let ptr = mmap.as_ptr().add(value_addr_bytes) as *const u32;
        Ok(ptr.read_volatile())
    }
}

fn update_binary_mmio_state(last_known_value: &mut u32, current_value: u32) -> (u32, u32) {
    let previous_value = *last_known_value;
    if current_value == 0 || current_value == 1 {
        *last_known_value = current_value;
    }
    (previous_value, current_value)
}

fn classify_generation_start_transition(
    last_known_value: &mut u32,
    current_value: u32,
) -> Option<Command> {
    let (previous_value, current_value) = update_binary_mmio_state(last_known_value, current_value);

    if current_value == 1 && previous_value == 0 {
        Some(Command::Start)
    } else if current_value == 0 && previous_value == 1 {
        Some(Command::Stop)
    } else {
        None
    }
}

/// One echoed GC record on the wire: an 8-byte little-endian GC value followed by
/// 8 bytes the simulator does not interpret.
const GC_RECORD_BYTES: usize = 16;

/// Reads `count` echoed GC records from `reader` in one pass, returning their GC
/// values.
///
/// `count` is the number of clicks being handshaked, taken from the batch itself
/// rather than from a batch-size constant: a high-loss (low `eta`) session can
/// hand over far fewer clicks than a full batch, down to a single one, and this
/// has to be correct — and cheap — at either end of that range.
///
/// The whole batch is read with one `read_exact` over a caller-owned scratch
/// buffer instead of a `read_exact` per record. The per-record version cost one
/// syscall per detection, which measured as the throughput ceiling of the entire
/// stack: Bob's generation loop blocks here once per batch, so ~1024 syscalls of
/// GC echo sat between every batch and the next. A bulk read costs one syscall
/// per pipe-full instead, and exactly one when `count` is small.
///
/// Deliberately not a `BufReader`: this reads the bytes of the current batch and
/// never past them. The FIFOs are recreated between sessions, so read-ahead held
/// in a buffer across a teardown would be replayed into the next session.
fn read_gc_records<R: Read>(
    reader: &mut R,
    scratch: &mut Vec<u8>,
    count: usize,
) -> Result<Vec<u64>, errors::Error> {
    if count == 0 {
        return Ok(Vec::new());
    }

    let wanted = count * GC_RECORD_BYTES;
    if scratch.len() < wanted {
        scratch.resize(wanted, 0);
    }
    let records = &mut scratch[..wanted];

    tracing::debug!(
        "IPCReader: Attempting to read {} {}-byte GC records from gc_read_file.",
        count,
        GC_RECORD_BYTES
    );
    if let Err(e) = reader.read_exact(records) {
        let reason = format!(
            "Failed to read {} {}-byte GC records ({} bytes) from gc_read_file: {}",
            count, GC_RECORD_BYTES, wanted, e
        );
        tracing::error!("{}", &reason);
        return Err(errors::Error::Unexpected { reason });
    }

    let gc_values: Vec<u64> = records
        .chunks_exact(GC_RECORD_BYTES)
        .map(|record| {
            let gc_bytes: [u8; 8] = record[0..8].try_into().unwrap();
            u64::from_le_bytes(gc_bytes)
        })
        .collect();
    tracing::debug!(
        "IPCReader: Successfully read {} GC values.",
        gc_values.len()
    );
    Ok(gc_values)
}

impl IPCReader {
    /// Reads `count` echoed GC records from the gc_read_file. See [`read_gc_records`].
    fn read_gc_batch_from_file(&mut self, count: usize) -> Result<Vec<u64>, errors::Error> {
        let Self {
            gc_read_file,
            gc_record_scratch,
            ..
        } = self;
        read_gc_records(gc_read_file, gc_record_scratch, count)
    }

    /// Pops the next batch from the queue, generating a fresh one if the queue is empty.
    fn next_batch(&mut self) -> Result<QkdBatch, errors::Error> {
        if let Some(batch) = self.batch_queue.pop_front() {
            return Ok(batch);
        }
        self.simulator_handle
            .generate_qkd_batch()
            .map_err(|e| errors::Error::Unexpected {
                reason: format!("generate_qkd_batch failed: {}", e),
            })
    }

    pub fn new(
        command_path: String,
        gc_read_file: File,
        simulator_handle: SimulatorHandle,
        writer_handle: IPCWriterActorHandle,
        simulator_mode: SimulatorMode,
    ) -> Self {
        let use_gcr_padding = simulator_handle.use_gcr_padding;
        IPCReader {
            command_path,
            gc_read_file,
            writer_handle,
            simulator_handle,
            last_known_command_trigger_value: 0,
            last_known_init_reset_value: 0,
            simulator_mode,
            batch_queue: VecDeque::new(),
            use_gcr_padding,
            gc_record_scratch: Vec::new(),
        }
    }

    fn observe_init_reset_transition(&mut self, current_value: u32) {
        let previous_value = self.last_known_init_reset_value;
        if current_value == 1 && self.last_known_init_reset_value == 0 {
            tracing::info!(
                "Init/reset detected via MMIO (0->1 transition at map offset {:#X}, addr {:#X}); generation is not started by this signal.",
                INIT_RESET_MMIO_MAP_OFFSET,
                COMMAND_TRIGGER_ADDR_BYTES
            );
        } else if current_value == 0 && self.last_known_init_reset_value == 1 {
            tracing::info!(
                "Init/reset deasserted via MMIO (1->0 transition at map offset {:#X}, addr {:#X}).",
                INIT_RESET_MMIO_MAP_OFFSET,
                COMMAND_TRIGGER_ADDR_BYTES
            );
        }

        update_binary_mmio_state(&mut self.last_known_init_reset_value, current_value);
        if current_value != previous_value && current_value != 0 && current_value != 1 {
            tracing::debug!(
                "Ignoring non-binary init/reset MMIO value {} at map offset {:#X}, addr {:#X}.",
                current_value,
                INIT_RESET_MMIO_MAP_OFFSET,
                COMMAND_TRIGGER_ADDR_BYTES
            );
        }
    }

    fn observe_generation_start_transition(&mut self, current_value: u32) -> Option<Command> {
        let previous_value = self.last_known_command_trigger_value;
        let command = classify_generation_start_transition(
            &mut self.last_known_command_trigger_value,
            current_value,
        );

        match command {
            Some(Command::Start) => {
                tracing::info!(
                    "Generation start detected via MMIO (0->1 transition at map offset {:#X}, addr {:#X}).",
                    GENERATION_START_MMIO_MAP_OFFSET,
                    GENERATION_START_ADDR_BYTES
                );
            }
            Some(Command::Stop) => {
                tracing::info!(
                    "Generation stop detected via MMIO (1->0 transition at map offset {:#X}, addr {:#X}).",
                    GENERATION_START_MMIO_MAP_OFFSET,
                    GENERATION_START_ADDR_BYTES
                );
            }
            None if current_value != previous_value && current_value != 0 && current_value != 1 => {
                tracing::debug!(
                    "Ignoring non-binary generation start MMIO value {} at map offset {:#X}, addr {:#X}.",
                    current_value,
                    GENERATION_START_MMIO_MAP_OFFSET,
                    GENERATION_START_ADDR_BYTES
                );
            }
            None => {}
        }
        command
    }

    fn await_next_command(&mut self) -> Result<Command, errors::Error> {
        loop {
            let device_path_clone = self.command_path.clone();
            let init_reset_read_result = read_u32_from_mmio(
                &device_path_clone,
                INIT_RESET_MMIO_MAP_OFFSET,
                MMIO_MAP_LEN,
                COMMAND_TRIGGER_ADDR_BYTES,
            );

            match init_reset_read_result {
                Ok(current_value) => self.observe_init_reset_transition(current_value),
                Err(join_err) => {
                    tracing::warn!(
                        "Task join error for MMIO init/reset read: {}. Continuing.",
                        join_err
                    );
                }
            }

            let generation_start_read_result = read_u32_from_mmio(
                &device_path_clone,
                GENERATION_START_MMIO_MAP_OFFSET,
                MMIO_MAP_LEN,
                GENERATION_START_ADDR_BYTES,
            );

            match generation_start_read_result {
                Ok(current_value) => {
                    if let Some(command) = self.observe_generation_start_transition(current_value) {
                        return Ok(command);
                    }
                }
                Err(join_err) => {
                    tracing::warn!(
                        "Task join error for MMIO generation start read: {}. Continuing.",
                        join_err
                    );
                }
            }
            std::thread::sleep(Duration::from_millis(POLLING_INTERVAL_MS));
        }
    }

    /// Runs the Detector (Bob) workflow.
    fn run_detector_workflow(&mut self) -> Result<(), errors::Error> {
        self.last_known_command_trigger_value = 0;
        self.last_known_init_reset_value = 0;

        loop {
            tracing::info!(
                "IPCReader (Bob): Awaiting next command via MMIO (last known trigger value: {})...",
                self.last_known_command_trigger_value
            );
            let cmd = self.await_next_command()?;
            tracing::info!("IPCReader (Bob): Processing command: {:?}", &cmd);

            match cmd {
                Command::Start => {
                    tracing::info!(
                        "IPCReader (Bob): Start command received. Initiating generation loop."
                    );
                    self.simulator_handle.start_session().map_err(|e| {
                        errors::Error::Unexpected {
                            reason: format!("Simulator start_session failed: {}", e),
                        }
                    })?;
                    self.batch_queue.clear();
                    tracing::info!("IPCReader (Bob): Simulator session started.");

                    loop {
                        // Pop a pre-generated batch or generate a fresh one.
                        let batch = match self.next_batch() {
                            Ok(b) => b,
                            Err(e) => {
                                tracing::warn!("IPCReader (Bob): Failed to get batch, ending generation loop. Error: {}", e);
                                break;
                            }
                        };

                        let clicks = batch.gc_values.len();
                        let gcr_data = batch.to_gcr_batch(self.use_gcr_padding);
                        tracing::info!(
                            "IPCReader (Bob): Sending GCR batch ({} items) to writer.",
                            gcr_data.len()
                        );
                        self.writer_handle
                            .write_gcr_batch(gcr_data)
                            .map_err(|e| errors::Error::Unexpected {
                                reason: format!("IPCWriter write_gcr_batch failed: {}", e),
                            })?;

                        // The controller echoes one record per click it was sent, so
                        // the batch just written is what says how many to expect —
                        // a short batch is handshaked as a short batch rather than
                        // blocking for a fixed 1024.
                        let echoed_gc_values = match self.read_gc_batch_from_file(clicks) {
                            Ok(vals) => vals,
                            Err(e) => {
                                tracing::warn!("IPCReader (Bob): Failed to read echoed GC batch, ending generation loop. Error: {}", e);
                                break;
                            }
                        };
                        tracing::info!(
                            "IPCReader (Bob): Received echoed GC batch ({} items) from controller.",
                            echoed_gc_values.len()
                        );

                        let angles = batch.to_bob_angle_fifo();
                        tracing::info!(
                            "IPCReader (Bob): Sending angles batch ({} bytes) to writer.",
                            angles.len()
                        );
                        self.writer_handle
                            .write_angles_batch(angles)
                            .map_err(|e| errors::Error::Unexpected {
                                reason: format!("IPCWriter write_angles_batch failed: {}", e),
                            })?;
                    }

                    tracing::info!("IPCReader (Bob): Generation loop finished. Stopping session.");
                    self.simulator_handle.stop_session().map_err(|e| {
                        errors::Error::Unexpected {
                            reason: format!(
                                "Simulator stop_session failed after generation loop: {}",
                                e
                            ),
                        }
                    })?;
                    // The generation loop only ends when a FIFO peer detached, i.e. the
                    // controller session is gone. Tear down completely so the workflow
                    // loop resets the FIFOs and blocks in open() until the next session
                    // attaches; keeping the stale handles and edge-detector state here
                    // would make every subsequent Start undetectable or abort instantly.
                    self.writer_handle
                        .stop()
                        .map_err(|e| errors::Error::Unexpected {
                            reason: format!("IPCWriter stop failed: {}", e),
                        })?;
                    tracing::info!(
                        "IPCReader (Bob): Session peers detached. Exiting for FIFO reset."
                    );
                    return Ok(());
                }
                Command::Stop => {
                    tracing::info!("IPCReader (Bob): Stop command received.");
                    self.simulator_handle.stop_session().map_err(|e| {
                        errors::Error::Unexpected {
                            reason: format!("Simulator stop_session failed: {}", e),
                        }
                    })?;
                    self.writer_handle
                        .stop()
                        .map_err(|e| errors::Error::Unexpected {
                            reason: format!("IPCWriter stop failed: {}", e),
                        })?;
                    tracing::info!(
                        "IPCReader (Bob): Successfully processed Stop command. Exiting."
                    );
                    return Ok(());
                }
            }
        }
    }

    /// Runs the Source (Alice) workflow.
    fn run_source_workflow(&mut self) -> Result<(), errors::Error> {
        self.last_known_command_trigger_value = 0;
        self.last_known_init_reset_value = 0;

        loop {
            tracing::info!(
                "Awaiting next command via MMIO (last known trigger value: {})...",
                self.last_known_command_trigger_value
            );
            let cmd = self.await_next_command()?;
            tracing::info!("IPCReader (Alice): Processing command: {:?}", &cmd);

            match cmd {
                Command::Start => {
                    tracing::info!(
                        "IPCReader (Alice): Start command received. Initiating generation loop."
                    );
                    self.simulator_handle.start_session().map_err(|e| {
                        errors::Error::Unexpected {
                            reason: format!("Simulator start_session failed: {}", e),
                        }
                    })?;
                    self.batch_queue.clear();
                    tracing::info!("IPCReader (Alice): Simulator session started.");

                    loop {
                        // The batch is taken before the GC read, not after, so that
                        // the number of records to wait for comes from the batch that
                        // is about to be answered rather than from a fixed 1024. The
                        // two counts then match by construction — the old order had
                        // to assert the equality instead, and could only do so
                        // against the constant.
                        let batch = match self.next_batch() {
                            Ok(b) => b,
                            Err(e) => {
                                tracing::warn!("IPCReader (Alice): Failed to get batch, ending generation loop. Error: {}", e);
                                break;
                            }
                        };
                        let clicks = batch.gc_values.len();

                        let received_gc_values = match self.read_gc_batch_from_file(clicks) {
                            Ok(vals) => vals,
                            Err(e) => {
                                tracing::warn!("IPCReader (Alice): Failed to read GC batch, ending generation loop. Error: {}", e);
                                break;
                            }
                        };
                        tracing::info!(
                            "IPCReader (Alice): Received GC batch ({} items) from gc_client.",
                            received_gc_values.len()
                        );

                        let angles = batch.to_alice_fifo();
                        tracing::info!(
                            "IPCReader (Alice): Sending angles batch ({} bytes) to writer.",
                            angles.len()
                        );
                        self.writer_handle
                            .write_angles_batch(angles)
                            .map_err(|e| errors::Error::Unexpected {
                                reason: format!("IPCWriter write_angles_batch failed: {}", e),
                            })?;
                    }

                    tracing::info!(
                        "IPCReader (Alice): Generation loop finished. Stopping session."
                    );
                    self.simulator_handle.stop_session().map_err(|e| {
                        errors::Error::Unexpected {
                            reason: format!(
                                "Simulator stop_session failed after generation loop: {}",
                                e
                            ),
                        }
                    })?;
                    // See the detector workflow: a finished generation loop means the
                    // session peers detached, so exit for a full FIFO reset instead of
                    // waiting for a Start edge on stale handles.
                    self.writer_handle
                        .stop()
                        .map_err(|e| errors::Error::Unexpected {
                            reason: format!("IPCWriter stop failed: {}", e),
                        })?;
                    tracing::info!(
                        "IPCReader (Alice): Session peers detached. Exiting for FIFO reset."
                    );
                    return Ok(());
                }
                Command::Stop => {
                    tracing::info!("IPCReader (Alice): Stop command received.");
                    self.simulator_handle.stop_session().map_err(|e| {
                        errors::Error::Unexpected {
                            reason: format!("Simulator stop_session failed: {}", e),
                        }
                    })?;
                    self.writer_handle
                        .stop()
                        .map_err(|e| errors::Error::Unexpected {
                            reason: format!("IPCWriter stop failed: {}", e),
                        })?;
                    tracing::info!("IPCReader (Alice): Successfully processed Stop command. Exiting.");
                    return Ok(());
                }
            }
        }
    }

    pub fn start(mut self) -> Result<(), errors::Error> {
        match self.simulator_mode {
            SimulatorMode::Detector => {
                tracing::info!("IPCReader starting in Detector (Bob) mode. Awaiting commands.");
                self.run_detector_workflow()
            }
            SimulatorMode::Source => {
                tracing::info!("IPCReader starting in Source (Alice) mode. Awaiting commands.");
                self.run_source_workflow()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_generation_start_transition, read_gc_records, update_binary_mmio_state,
        COMMAND_TRIGGER_ADDR_BYTES, GC_RECORD_BYTES, GENERATION_START_ADDR_BYTES,
        GENERATION_START_MMIO_MAP_OFFSET, INIT_RESET_MMIO_MAP_OFFSET,
    };
    use crate::ipc::Command;
    use std::io::{Cursor, Read};

    /// Encodes `count` GC records the way the controller echoes them: an 8-byte
    /// little-endian GC value, then 8 bytes the simulator ignores.
    fn echoed_records(gc_values: &[u64]) -> Vec<u8> {
        let mut out = Vec::with_capacity(gc_values.len() * GC_RECORD_BYTES);
        for gc in gc_values {
            out.extend_from_slice(&gc.to_le_bytes());
            out.extend_from_slice(&[0xAA; 8]);
        }
        out
    }

    /// A reader that hands out at most `chunk` bytes per call and counts the calls,
    /// standing in for a pipe that returns whatever is currently buffered.
    struct ChunkedReader {
        data: Cursor<Vec<u8>>,
        chunk: usize,
        reads: usize,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            let take = buf.len().min(self.chunk);
            self.data.read(&mut buf[..take])
        }
    }

    /// The count comes from the batch being handshaked, so every size has to work
    /// — a single click as much as a full 1024-click batch.
    #[test]
    fn reads_any_batch_size_down_to_a_single_click() {
        for count in [1usize, 2, 7, 1023, 1024, 4096] {
            let gc_values: Vec<u64> = (0..count as u64).map(|i| i * 3 + 1).collect();
            let mut reader = Cursor::new(echoed_records(&gc_values));
            let mut scratch = Vec::new();

            let read = read_gc_records(&mut reader, &mut scratch, count).unwrap();

            assert_eq!(read, gc_values, "count {count}");
        }
    }

    /// One bulk read per pipe-full, not one per detection: this is the whole point
    /// of the change, so pin it rather than trust it.
    #[test]
    fn a_batch_costs_one_read_per_pipe_full() {
        let gc_values: Vec<u64> = (0..1024).collect();
        let pipe_bytes = 65536;
        let mut reader = ChunkedReader {
            data: Cursor::new(echoed_records(&gc_values)),
            chunk: pipe_bytes,
            reads: 0,
        };
        let mut scratch = Vec::new();

        let read = read_gc_records(&mut reader, &mut scratch, gc_values.len()).unwrap();

        assert_eq!(read, gc_values);
        assert_eq!(
            reader.reads, 1,
            "1024 records fit in one pipe-full and must cost one read, not 1024"
        );
    }

    /// A pipe hands over what it has, which need not be a whole number of records.
    /// `read_exact` must keep going until the batch is complete.
    #[test]
    fn reassembles_records_split_across_reads() {
        let gc_values: Vec<u64> = (0..64).map(|i| 1 << i).collect();
        let mut reader = ChunkedReader {
            data: Cursor::new(echoed_records(&gc_values)),
            chunk: 13, // deliberately not a multiple of GC_RECORD_BYTES
            reads: 0,
        };
        let mut scratch = Vec::new();

        let read = read_gc_records(&mut reader, &mut scratch, gc_values.len()).unwrap();

        assert_eq!(read, gc_values);
    }

    /// The scratch buffer is reused across batches and only ever grows, so a
    /// smaller batch after a larger one must read its own length and no more.
    #[test]
    fn reused_scratch_does_not_leak_the_previous_batch() {
        let mut scratch = Vec::new();

        let big: Vec<u64> = (0..1024).map(|i| i + 5000).collect();
        let mut reader = Cursor::new(echoed_records(&big));
        assert_eq!(read_gc_records(&mut reader, &mut scratch, big.len()).unwrap(), big);

        let small = vec![7u64, 9];
        let mut reader = Cursor::new(echoed_records(&small));
        let read = read_gc_records(&mut reader, &mut scratch, small.len()).unwrap();

        assert_eq!(read, small);
    }

    /// A truncated batch is an error, not a short batch: the caller pairs the count
    /// with a batch it has already written, so a partial echo means the peer is gone.
    #[test]
    fn a_truncated_batch_is_an_error() {
        let gc_values = vec![1u64, 2, 3];
        let mut truncated = echoed_records(&gc_values);
        truncated.truncate(truncated.len() - 4);
        let mut reader = Cursor::new(truncated);
        let mut scratch = Vec::new();

        assert!(read_gc_records(&mut reader, &mut scratch, gc_values.len()).is_err());
    }

    #[test]
    fn a_zero_length_batch_reads_nothing() {
        let mut reader = ChunkedReader {
            data: Cursor::new(Vec::new()),
            chunk: 16,
            reads: 0,
        };
        let mut scratch = Vec::new();

        assert!(read_gc_records(&mut reader, &mut scratch, 0).unwrap().is_empty());
        assert_eq!(reader.reads, 0, "an empty batch must not touch the pipe");
    }

    #[test]
    fn init_reset_transition_only_updates_reset_state() {
        assert_eq!(INIT_RESET_MMIO_MAP_OFFSET, 0x12000);
        assert_eq!(COMMAND_TRIGGER_ADDR_BYTES, 16);

        let mut init_reset_state = 0;
        let mut generation_state = 0;

        let init_transition = update_binary_mmio_state(&mut init_reset_state, 1);
        let command = classify_generation_start_transition(&mut generation_state, 0);

        assert_eq!(init_transition, (0, 1));
        assert_eq!(init_reset_state, 1);
        assert!(command.is_none());
        assert_eq!(generation_state, 0);
    }

    #[test]
    fn generation_start_uses_sync_at_pps_register() {
        assert_eq!(GENERATION_START_MMIO_MAP_OFFSET, 0x1000);
        assert_eq!(GENERATION_START_ADDR_BYTES, 24);

        let mut generation_state = 0;
        let command = classify_generation_start_transition(&mut generation_state, 1);

        assert!(matches!(command, Some(Command::Start)));
        assert_eq!(generation_state, 1);
    }

    #[test]
    fn generation_stop_is_detected_on_generation_register_falling_edge() {
        let mut generation_state = 1;
        let command = classify_generation_start_transition(&mut generation_state, 0);

        assert!(matches!(command, Some(Command::Stop)));
        assert_eq!(generation_state, 0);
    }

    #[test]
    fn non_binary_mmio_values_do_not_change_generation_state() {
        let mut generation_state = 0;
        let command = classify_generation_start_transition(&mut generation_state, 42);

        assert!(command.is_none());
        assert_eq!(generation_state, 0);
    }
}
