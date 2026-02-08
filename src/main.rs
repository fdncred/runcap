use clap::Parser;
use miette::IntoDiagnostic;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write, stdout};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

// Macro to handle errors by sending them via channel and returning early
macro_rules! try_send {
    ($sender:expr, $expr:expr) => {
        match $expr {
            Ok(val) => val,
            Err(e) => {
                let _ = $sender.send(Err(e));
                return;
            }
        }
    };
}

// ANSI color codes for better output
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const YELLOW: &str = "\x1b[33m";
const RESET: &str = "\x1b[0m";

/// Command-line arguments for runnu
#[derive(Parser)]
#[command(name = "runnu")]
#[command(about = "Run a command in Nushell and capture ANSI escapes")]
struct Args {
    /// The command to execute in Nushell
    #[arg(value_name = "COMMAND")]
    command: String,
    /// Optional log file to save all output including ANSI escapes
    /// The log will contain the exact byte sequence with all ANSI escape codes
    /// for later analysis or replay
    #[arg(long)]
    log_file: Option<String>,
}

/// Represents the different types of OSC progress events
/// that Cargo can emit
#[derive(Debug, Clone, PartialEq)]
enum OscEvent {
    /// Set specific progress value 0-100% (OSC state 1)
    ProgressUpdate(u8),
    /// Clear/remove progress indicator (OSC state 0)
    ProgressCleared,
    /// Build error occurred (OSC state 2)
    BuildError,
    /// Indeterminate progress - build is running but no
    /// specific progress (OSC state 3)
    IndeterminateProgress,
}

/// OSC 9;4 sequence constants
const OSC_START: &str = "\x1b]9;4;";
const OSC_END: &str = "\x1b\\";

/// Buffer for accumulating and parsing OSC sequences from output.
/// OSC sequences are used by various programs to report progress.
struct OscBuffer {
    data: String,
}

impl OscBuffer {
    /// Creates a new empty OSC buffer.
    fn new() -> Self {
        Self {
            data: String::new(),
        }
    }

    /// Appends new bytes to the buffer and extracts any complete OSC sequences.
    /// Returns a vector of parsed OSC events.
    fn append_and_extract(&mut self, buffer: &[u8], n: usize) -> Vec<OscEvent> {
        // Convert bytes to string and append to accumulated data
        let text = String::from_utf8_lossy(&buffer[..n]);
        self.data.push_str(&text);

        let mut events = Vec::new();

        // Find and process all complete OSC sequences
        while let Some(event) = self.extract_next_sequence() {
            events.push(event);
        }

        events
    }

    /// Extracts the next complete OSC sequence from the buffer, if available.
    fn extract_next_sequence(&mut self) -> Option<OscEvent> {
        // Find start of OSC sequence
        let start_idx = self.data.find(OSC_START)?;
        let after_start_idx = start_idx + OSC_START.len();

        // Find end of sequence
        let end_idx = self.data[after_start_idx..].find(OSC_END)?;
        let params_end_idx = after_start_idx + end_idx;
        let sequence_end_idx = params_end_idx + OSC_END.len();

        // Extract and parse parameters
        let params = &self.data[after_start_idx..params_end_idx];
        let event = self.parse_osc_params(params);

        // Remove processed portion from buffer
        self.data.drain(0..sequence_end_idx);

        event
    }

    /// Parses OSC parameters string into an OscEvent.
    /// Expected format: "state;progress" where state is 0-3 and progress is a float.
    fn parse_osc_params(&self, params: &str) -> Option<OscEvent> {
        let parts: Vec<&str> = params.split(';').collect();
        if parts.len() != 2 {
            return None;
        }

        let state = parts[0].parse::<u8>().ok()?;
        let progress = parts[1].parse::<f64>().ok()?;

        match state {
            0 => Some(OscEvent::ProgressCleared),
            1 => Some(OscEvent::ProgressUpdate(progress as u8)),
            2 => Some(OscEvent::BuildError),
            3 => Some(OscEvent::IndeterminateProgress),
            _ => None,
        }
    }
}

#[tokio::main]
async fn main() -> miette::Result<()> {
    // Parse command-line arguments
    let args = Args::parse();

    // Open log file if specified
    let mut log_file = if let Some(path) = &args.log_file {
        Some(File::create(path).await.into_diagnostic()?)
    } else {
        None
    };

    println!(
        "{}Starting Nushell to execute: {}{}",
        YELLOW, args.command, RESET
    );
    if let Some(path) = &args.log_file {
        println!(
            "{}Logging all output (including ANSI escapes) to: {}{}",
            YELLOW, path, RESET
        );
    }
    println!(
        "{}========================================{}\n",
        YELLOW, RESET
    );

    // Set up communication channels for output, events, and result
    let (output_sender, mut output_receiver) = unbounded_channel::<Vec<u8>>();
    let (event_sender, mut event_receiver) = unbounded_channel::<OscEvent>();
    let (result_sender, mut result_receiver) =
        unbounded_channel::<miette::Result<portable_pty::ExitStatus>>();

    // Spawn the nushell process in a PTY to capture all output
    let _nu_task = tokio::spawn(spawn_nu_with_capture(
        args.command,
        output_sender,
        event_sender,
        result_sender,
    ));

    // Main event loop: process output and events until command completes
    loop {
        tokio::select! {
            // Command has finished
            Some(result) = result_receiver.recv() => {
                let exit_status = result?;
                println!(
                    "\n{}✅ Command completed with status: {:?}{}",
                    GREEN, exit_status, RESET
                );
                break;
            }
            // Handle incoming output (raw bytes with ANSI escapes)
            Some(output) = output_receiver.recv() => {
                // CAPTURE ALL ANSI ESCAPES: Write the complete raw output to stdout
                // This preserves every ANSI escape sequence exactly as emitted by the command
                // Including: \x1b[... (CSI sequences), \x1b] (OSC), \x1bP (DCS), etc.
                // To process individual ANSI escapes, you could use a parser here
                let mut stdout = stdout();
                stdout.write_all(&output).into_diagnostic()?;
                stdout.flush().into_diagnostic()?;

                // If logging is enabled, write the same raw bytes to the log file
                // This captures EVERY ANSI escape sequence emitted during the session
                // The log file will contain the exact byte sequence for later analysis
                if let Some(ref mut file) = log_file {
                    file.write_all(&output).await.into_diagnostic()?;
                    file.flush().await.into_diagnostic()?;
                }
            }
            // Handle parsed OSC events (for demonstration)
            Some(event) = event_receiver.recv() => {
                handle_osc_event(event);
            }
        }
    }

    Ok(())
}

/// Spawns a nushell process in a pseudo-terminal and captures all output.
/// Sends output bytes via `output_sender`, OSC events via `event_sender`, and the final exit status via `result_sender`.
async fn spawn_nu_with_capture(
    command: String,
    output_sender: UnboundedSender<Vec<u8>>,
    event_sender: UnboundedSender<OscEvent>,
    result_sender: UnboundedSender<miette::Result<portable_pty::ExitStatus>>,
) -> miette::Result<()> {
    // Run the PTY setup and command execution in a separate task
    tokio::task::spawn(async move {
        let pty_pair = try_send!(result_sender, setup_pty());
        let command = try_send!(result_sender, setup_command(command));
        let child = try_send!(result_sender, spawn_child(&pty_pair, command));
        let reader = try_send!(result_sender, clone_reader(&pty_pair));

        // Start background task to read output, parse OSC, and send both raw bytes and events
        spawn_output_reader(reader, output_sender, event_sender);

        // Wait for the command to complete
        let exit_status = try_send!(result_sender, wait_for_child(child));
        let _ = result_sender.send(Ok(exit_status));
    })
    .await
    .into_diagnostic()?;

    Ok(())
}

/// Sets up a new pseudo-terminal pair for running the command.
fn setup_pty() -> miette::Result<portable_pty::PtyPair> {
    let pty_system = native_pty_system();
    pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| miette::miette!("Failed to open PTY: {}", e))
}

/// Sets up the nushell command with the specified command to execute.
fn setup_command(command: String) -> miette::Result<CommandBuilder> {
    let mut cmd = CommandBuilder::new("nu");
    cmd.arg("-c");
    cmd.arg(command);
    // Ensure the command runs in the current working directory
    cmd.cwd(std::env::current_dir().into_diagnostic()?);
    Ok(cmd)
}

/// Handles an OSC event by printing appropriate status messages.
/// This demonstrates how OSC events can be processed separately from raw output.
fn handle_osc_event(event: OscEvent) {
    match event {
        OscEvent::ProgressUpdate(percentage) => {
            println!("{}📊 Progress update: {}%{}", GREEN, percentage, RESET);
        }
        OscEvent::ProgressCleared => {
            println!("{}✓ Progress cleared{}", GREEN, RESET);
        }
        OscEvent::BuildError => {
            println!("{}❌ Build error detected{}", RED, RESET);
        }
        OscEvent::IndeterminateProgress => {
            println!("{}⏳ Indeterminate progress{}", GREEN, RESET);
        }
    }
}

/// Spawns the child process in the PTY slave.
fn spawn_child(
    pty_pair: &portable_pty::PtyPair,
    cmd: CommandBuilder,
) -> miette::Result<Box<dyn portable_pty::Child + Send + Sync>> {
    pty_pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| miette::miette!("Failed to spawn cargo: {}", e))
}

/// Clones the PTY reader for output processing.
fn clone_reader(pty_pair: &portable_pty::PtyPair) -> miette::Result<Box<dyn Read + Send>> {
    pty_pair
        .master
        .try_clone_reader()
        .map_err(|e| miette::miette!("Failed to clone PTY reader: {}", e))
}

/// Spawns a background task to read from the PTY, parse OSC sequences, and send both raw output and events.
///
/// THIS IS WHERE ALL ANSI ESCAPES ARE CAPTURED:
/// - The raw bytes read from the PTY include ALL ANSI escape sequences emitted by the command
/// - ANSI escapes include: cursor movement (\x1b[...), colors (\x1b[...m), OSC sequences (\x1b]9;4;...), etc.
/// - To capture every ANSI escape, we send the complete raw buffer without filtering
/// - For more advanced processing, you could parse all ANSI sequences here using a library like `ansi-parser`
fn spawn_output_reader(
    mut reader: Box<dyn Read + Send>,
    output_sender: UnboundedSender<Vec<u8>>,
    event_sender: UnboundedSender<OscEvent>,
) {
    tokio::task::spawn_blocking(move || {
        let mut buffer = [0u8; 4096];
        let mut osc_buffer = OscBuffer::new();

        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break, // EOF reached
                Ok(n) => {
                    // CAPTURE ALL ANSI ESCAPES: Send the complete raw bytes as received
                    // This includes every ANSI escape sequence: colors, cursor movements, OSC, etc.
                    // No filtering or processing - everything passes through exactly as emitted
                    let _ = output_sender.send(buffer[..n].to_vec());

                    // Additionally parse OSC sequences (a subset of ANSI escapes) for demonstration
                    // This shows how you could filter specific ANSI escape types
                    for event in osc_buffer.append_and_extract(&buffer, n) {
                        let _ = event_sender.send(event);
                    }
                }
                Err(_) => break, // Read error, exit gracefully
            }
        }
    });
}

/// Waits for the child process to complete and returns its exit status.
fn wait_for_child(
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
) -> miette::Result<portable_pty::ExitStatus> {
    child
        .wait()
        .map_err(|e| miette::miette!("Child process wait failed: {:?}", e))
}
