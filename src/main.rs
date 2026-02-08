use miette::IntoDiagnostic;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::Read;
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

/// Buffer for accumulating and parsing OSC sequences from cargo output.
/// OSC sequences are used by cargo to report build progress.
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
    // Clean previous build artifacts to ensure we see fresh progress output
    println!("{}🧹 Running cargo clean...{}", YELLOW, RESET);
    std::process::Command::new("cargo")
        .arg("clean")
        .arg("-q")
        .status()
        .into_diagnostic()?;

    println!(
        "\n{}Starting Cargo build with OSC capture...{}",
        YELLOW, RESET
    );
    println!(
        "{}========================================{}\n",
        YELLOW, RESET
    );

    // Set up communication channels for OSC events and build results
    let (event_sender, mut event_receiver) = unbounded_channel::<OscEvent>();
    let (result_sender, mut result_receiver) =
        unbounded_channel::<miette::Result<portable_pty::ExitStatus>>();

    // Spawn the cargo build process in a PTY to capture OSC sequences
    let _build_task = tokio::spawn(spawn_cargo_with_osc_capture(event_sender, result_sender));

    // Main event loop: process OSC events until build completes
    loop {
        tokio::select! {
            // Build has finished
            Some(result) = result_receiver.recv() => {
                let exit_status = result?;
                println!(
                    "\n{}✅ Build completed with status: {:?}{}",
                    GREEN, exit_status, RESET
                );
                break;
            }
            // Handle incoming OSC progress events
            Some(event) = event_receiver.recv() => {
                handle_osc_event(event);
            }
        }
    }

    Ok(())
}

/// Handles an OSC event by printing appropriate status messages.
fn handle_osc_event(event: OscEvent) {
    match event {
        OscEvent::ProgressUpdate(percentage) => {
            println!("{}📊 cargo build progress: {}%{}", GREEN, percentage, RESET);
        }
        OscEvent::ProgressCleared => {
            println!("{}✓ Progress tracking cleared{}", GREEN, RESET);
        }
        OscEvent::BuildError => {
            println!("{}❌ Build error occurred{}", RED, RESET);
        }
        OscEvent::IndeterminateProgress => {
            println!("{}⏳ Build in progress (indeterminate){}", GREEN, RESET);
        }
    }
}

/// Spawns a cargo build process in a pseudo-terminal and captures OSC sequences.
/// Sends OSC events via `event_sender` and the final exit status via `result_sender`.
async fn spawn_cargo_with_osc_capture(
    event_sender: UnboundedSender<OscEvent>,
    result_sender: UnboundedSender<miette::Result<portable_pty::ExitStatus>>,
) -> miette::Result<()> {
    // Run the PTY setup and command execution in a separate task
    tokio::task::spawn(async move {
        let pty_pair = try_send!(result_sender, setup_pty());
        let command = try_send!(result_sender, setup_command());
        let child = try_send!(result_sender, spawn_child(&pty_pair, command));
        let reader = try_send!(result_sender, clone_reader(&pty_pair));

        // Start background task to read output and parse OSC sequences
        spawn_output_reader(reader, event_sender);

        // Wait for the build to complete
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

/// Sets up the cargo build command with appropriate environment.
fn setup_command() -> miette::Result<CommandBuilder> {
    let mut cmd = CommandBuilder::new("cargo");
    cmd.arg("build");
    // Set TERM_PROGRAM to enable OSC sequences in WezTerm-compatible terminals
    cmd.env("TERM_PROGRAM", "WezTerm");
    // Ensure the command runs in the current working directory
    cmd.cwd(std::env::current_dir().into_diagnostic()?);
    Ok(cmd)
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

/// Spawns a background task to read from the PTY and parse OSC sequences.
fn spawn_output_reader(mut reader: Box<dyn Read + Send>, event_sender: UnboundedSender<OscEvent>) {
    tokio::task::spawn_blocking(move || {
        let mut buffer = [0u8; 4096];
        let mut osc_buffer = OscBuffer::new();

        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break, // EOF reached
                Ok(n) => {
                    // Parse OSC sequences and send events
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
