use std::env;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// anyhow for clean error handling with context and bail!
use anyhow::{Result, bail};

// portable-pty: our PTY (pseudo-terminal) library that lets us emulate a terminal
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

// structopt: parses command-line arguments (--cmd1, --cmd2)
use structopt::StructOpt;

// tokio channels for communicating between reader thread and main async task
use tokio::sync::mpsc::unbounded_channel;

// tokio task spawning (for blocking reader loop)
use tokio::task;

// tokio timing utilities for sleeps and timeouts
use tokio::time::error::Elapsed;
use tokio::time::{sleep, timeout}; // explicit import for timeout error type

// Example: cargo run -- --cmd1 "ls" --cmd2 "pwd" --bin /Users/fdncred/src/reedline/target/debug/examples/semantic_prompt_interactive
#[derive(StructOpt, Debug)]
#[structopt(
    name = "reedline-runcap",
    about = "Run commands in Reedline semantic prompt demo via PTY"
)]
struct Opt {
    /// First command to send to the REPL (optional)
    #[structopt(long = "cmd1")]
    cmd1: Option<String>,

    /// Second command to send to the REPL (optional)
    #[structopt(long = "cmd2")]
    cmd2: Option<String>,

    /// PTY width (columns) – default 100
    #[structopt(long = "width", default_value = "140")]
    width: u16,

    /// PTY height (rows) – default 24
    #[structopt(long = "height", default_value = "24")]
    height: u16,

    /// Path to the binary to run (must be absolute and exist)
    #[structopt(long = "bin")]
    bin: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Parse command line arguments
    let opt = Opt::from_args();

    // Validate the binary path
    let path = Path::new(&opt.bin);
    if !path.is_absolute() {
        bail!("Binary path must be absolute");
    }
    if !path.exists() {
        bail!("Binary does not exist: {}", opt.bin);
    }

    let reedline_bin = &opt.bin;

    // Create the PTY system (platform-specific pseudo-terminal factory)
    let pty_system = native_pty_system();

    // Create PTY with user-specified (or default) size
    let pair = pty_system.openpty(PtySize {
        rows: opt.height,
        cols: opt.width,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    // master = what we read from / write to
    let controller = pair.master;
    // slave = what the child process sees as its stdin/stdout/stderr
    let slave = pair.slave;

    // Prepare command: run the Reedline demo binary
    let mut cmd = CommandBuilder::new(reedline_bin);
    cmd.cwd(env::current_dir()?); // run in current working directory

    // Spawn the Reedline process attached to the slave side of the PTY
    let child = slave.spawn_command(cmd)?;

    // Wrap child in Arc<Mutex<>> so reader thread can check if it exited
    let child_arc = Arc::new(Mutex::new(child));

    // Clone a reader handle for the master PTY (we read output here)
    let mut reader = controller.try_clone_reader()?;

    // Take ownership of the writer side (we write input here)
    let writer_inner = controller.take_writer()?;
    // Wrap writer in Arc<Mutex<>> so reader thread can also write responses
    let writer = Arc::new(Mutex::new(writer_inner));

    // Ensure PTY size is applied (some implementations need explicit resize after spawn)
    controller.resize(PtySize {
        rows: opt.height,
        cols: opt.width,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    // Open log file where we save all raw PTY output (including ANSI escapes)
    let log_path = Path::new("reedline_log.txt");
    let mut log_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(log_path)?;

    // Channel to notify main task when a prompt is detected
    let (prompt_sender, mut prompt_receiver) = unbounded_channel::<()>();

    // The prompt indicator we look for in output (from Reedline example)
    let prompt_marker = "〉";

    // ANSI escape sequence Reedline sends to query cursor position
    let cursor_query = "\x1b[6n";

    // Clone writer for use inside the blocking reader thread
    // let writer_clone = writer.clone();
    // Clone child for checking exit in reader thread
    let child_clone = child_arc.clone();

    // Spawn a blocking task to continuously read PTY output
    let reader_handle = task::spawn_blocking(move || {
        // Large buffer to read chunks of output
        let mut buffer = [0u8; 16384];
        // Accumulator for detecting patterns across reads
        let mut detect_buf = String::new();

        loop {
            // Read from PTY master
            let n = match reader.read(&mut buffer) {
                Ok(0) => break, // EOF → child exited
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("PTY read error: {}", e);
                    break;
                }
            };

            // Save raw bytes to log file (this captures all ANSI escapes)
            let _ = log_file.write_all(&buffer[0..n]);

            // Convert chunk to string for pattern matching
            let chunk = String::from_utf8_lossy(&buffer[0..n]).to_string();
            detect_buf.push_str(&chunk);

            // Check if child has exited
            {
                let mut c = child_clone.lock().unwrap();
                if c.try_wait()?.is_some() {
                    break; // child exited, stop reading
                }
            }

            // Look for cursor position queries (\x1b[6n)
            // Reedline uses these to know where the cursor is
            let mut handled = 0;
            while let Some(qpos) = detect_buf[handled..].find(cursor_query) {
                let pos = handled + qpos;
                //{
                    // Skip responding to cursor position queries to avoid triggering redraws
                    // eprintln!("Skipping response to cursor position query");
                    // let mut w = writer_clone.lock().unwrap();
                    // let _ = w.write_all(b"\x1b[1;1R");
                    // let _ = w.flush();
                //}
                handled = pos + cursor_query.len();
            }
            // Remove handled portion to avoid re-processing
            if handled > 0 {
                detect_buf = detect_buf[handled..].to_string();
            }

            // Look for our prompt marker to know when Reedline is ready for input
            if detect_buf.contains(prompt_marker) {
                // Notify main task: "prompt is ready!"
                let _ = prompt_sender.send(());
                detect_buf.clear(); // reset buffer for next detection
            }

            // Prevent detect_buf from growing forever
            if detect_buf.len() > 65536 {
                detect_buf = detect_buf[detect_buf.len() - 32768..].to_string();
            }
        }

        Ok::<(), io::Error>(())
    });

    // Give Reedline time to print welcome message and draw first prompt
    println!("Initializing reedline demo...");
    sleep(Duration::from_millis(100)).await;

    // Pre-emptively send a cursor response in case Reedline asks early
    // {
    //       eprintln!("Skipping response to cursor position query");
    //     let mut w = writer.lock().unwrap();
    //     let _ = w.write_all(b"\x1b[1;1R");
    //     let _ = w.flush();
    // }

    // Maximum time to wait for each prompt detection
    let timeout_dur = Duration::from_secs(15);

    // Wait for the very first prompt to appear
    println!("→ Waiting for first prompt...");
    match timeout(timeout_dur, prompt_receiver.recv()).await {
        Ok(Some(_)) => println!("→ First prompt ready"),
        Ok(None) => bail!("Prompt channel closed unexpectedly"),
        Err(Elapsed { .. }) => bail!("Timeout waiting for first prompt"),
    }

    // Small delay to avoid race conditions between detection and writing
    sleep(Duration::from_millis(400)).await;

    // Send cmd1 if user provided it
    if let Some(cmd1) = &opt.cmd1 {
        println!("→ Sending: {}", cmd1);
        {
            let mut w = writer.lock().unwrap();
            // Write command + carriage return + newline (simulates typing Enter)
            let _ = w.write_all(format!("{}\r\n", cmd1).as_bytes());
            let _ = w.flush();
        }
        println!("→ Waiting for prompt after cmd1...");
        match timeout(timeout_dur, prompt_receiver.recv()).await {
            Ok(Some(_)) => println!("→ Prompt after cmd1 detected"),
            Ok(None) => bail!("Prompt channel closed unexpectedly"),
            Err(Elapsed { .. }) => bail!("Timeout waiting after cmd1"),
        }
        sleep(Duration::from_millis(400)).await;
    }

    // Send cmd2 if user provided it
    if let Some(cmd2) = &opt.cmd2 {
        println!("→ Sending: {}", cmd2);
        {
            let mut w = writer.lock().unwrap();
            let _ = w.write_all(format!("{}\r\n", cmd2).as_bytes());
            let _ = w.flush();
        }
        println!("→ Waiting for prompt after cmd2...");
        match timeout(timeout_dur, prompt_receiver.recv()).await {
            Ok(Some(_)) => println!("→ Prompt after cmd2 detected"),
            Ok(None) => bail!("Prompt channel closed unexpectedly"),
            Err(Elapsed { .. }) => bail!("Timeout waiting after cmd2"),
        }
        sleep(Duration::from_millis(400)).await;
    }

    // Always send exit to cleanly terminate the REPL
    println!("→ Sending exit");
    {
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(b"exit\r\n");
        let _ = w.flush();
    }

    // Wait for the child process to actually exit
    println!("→ Waiting for process to exit...");
    let status_handle = task::spawn_blocking(move || {
        let mut c = child_arc.lock().unwrap();
        c.wait()
    });
    let status = status_handle.await??;
    println!("→ Exited with status: {:?}", status);

    // Clean up PTY handles
    drop(slave);
    drop(writer);

    // Give reader thread time to finish writing to log
    sleep(Duration::from_millis(800)).await;
    let _ = reader_handle.await?;

    println!("\nDone. Full session captured in reedline_log.txt");
    println!("View with colors: cat reedline_log.txt | less -R");

    Ok(())
}
