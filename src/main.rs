use miette::IntoDiagnostic;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::Read;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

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

/// Buffer for accumulating and parsing OSC sequences
struct OscBuffer {
    data: String,
}

impl OscBuffer {
    fn new() -> Self {
        Self {
            data: String::new(),
        }
    }

    /// Append new bytes and extract complete OSC sequences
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

    /// Extract the next complete OSC sequence from buffer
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

    /// Parse OSC parameters into an OscEvent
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
    // Run cargo clean first to ensure we see progress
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

    // Create channel for OSC events
    let (sender, mut receiver) = unbounded_channel::<OscEvent>();

    // Create channel for build result
    let (result_sender, mut result_receiver) =
        unbounded_channel::<miette::Result<portable_pty::ExitStatus>>();

    // Spawn cargo build task
    let _build_handle = tokio::spawn(spawn_cargo_with_osc_capture(sender, result_sender));

    // Process events until cargo completes
    loop {
        tokio::select! {
            // Check if build completed
            Some(result) = result_receiver.recv() => {
                let status = result?;
                println!(
                    "\n{}✅ Build completed with status: {:?}{}",
                    GREEN, status, RESET
                );
                break;
            }
            // Handle OSC events
            Some(event) = receiver.recv() => {
                match event {
                    OscEvent::ProgressUpdate(percentage) => {
                        println!(
                            "{}📊 cargo build progress: {}%{}",
                            GREEN, percentage, RESET
                        );
                    }
                    OscEvent::ProgressCleared => {
                        println!(
                            "{}✓ Progress tracking cleared{}",
                            GREEN, RESET
                        );
                    }
                    OscEvent::BuildError => {
                        println!(
                            "{}❌ Build error occurred{}",
                            RED, RESET
                        );
                    }
                    OscEvent::IndeterminateProgress => {
                        println!(
                            "{}⏳ Build in progress (indeterminate){}",
                            GREEN, RESET
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

/// Spawn cargo build in a PTY and capture OSC sequences
async fn spawn_cargo_with_osc_capture(
    event_sender: UnboundedSender<OscEvent>,
    result_sender: UnboundedSender<miette::Result<portable_pty::ExitStatus>>,
) -> miette::Result<()> {
    tokio::task::spawn(async move {
        // Create a pseudo-terminal
        let pty_system = native_pty_system();
        let pair = match pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| miette::miette!("Failed to open PTY: {}", e))
        {
            Ok(p) => p,
            Err(e) => {
                let _ = result_sender.send(Err(e));
                return;
            }
        };

        // Configure cargo command
        let mut cmd = CommandBuilder::new("cargo");
        cmd.arg("build");
        cmd.env("TERM_PROGRAM", "WezTerm"); // Critical for OSC

        // Set working directory - PTY defaults to $HOME!
        let cwd = match std::env::current_dir()
            .map_err(|e| miette::miette!("Failed to get current dir: {}", e))
        {
            Ok(d) => d,
            Err(e) => {
                let _ = result_sender.send(Err(e));
                return;
            }
        };
        cmd.cwd(cwd);

        // Spawn cargo with PTY
        let mut child = match pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| miette::miette!("Failed to spawn cargo: {}", e))
        {
            Ok(c) => c,
            Err(e) => {
                let _ = result_sender.send(Err(e));
                return;
            }
        };

        // Clone reader for output processing
        let mut reader = match pair
            .master
            .try_clone_reader()
            .map_err(|e| miette::miette!("Failed to clone reader: {}", e))
        {
            Ok(r) => r,
            Err(e) => {
                let _ = result_sender.send(Err(e));
                return;
            }
        };

        // Spawn detached reader task (won't wait for it)
        // This is critical - waiting would cause a hang!
        tokio::task::spawn_blocking(move || {
            let mut buffer = [0u8; 4096];
            let mut osc_buffer = OscBuffer::new();

            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break, // EOF
                    Ok(n) => {
                        for event in osc_buffer.append_and_extract(&buffer, n) {
                            let _ = event_sender.send(event);
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        // Wait for cargo to complete
        let status = match tokio::task::spawn_blocking(move || child.wait())
            .await
            .into_diagnostic()
        {
            Ok(result) => match result.map_err(|e| miette::miette!("Child wait failed: {:?}", e)) {
                Ok(s) => s,
                Err(e) => {
                    let _ = result_sender.send(Err(e));
                    return;
                }
            },
            Err(e) => {
                let _ = result_sender.send(Err(miette::Report::from(e)));
                return;
            }
        };

        let _ = result_sender.send(Ok(status));
    })
    .await
    .into_diagnostic()?;

    Ok(())
}
