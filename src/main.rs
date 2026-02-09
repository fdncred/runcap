use std::env;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tempfile::NamedTempFile;
use tokio::sync::mpsc::unbounded_channel;
use tokio::task;
use tokio::time::{sleep, timeout};

fn strip_basic_ansi(input: &[u8]) -> String {
    let mut result = Vec::new();
    let mut bytes = input.iter().peekable();
    while let Some(&&b) = bytes.peek() {
        if b == 0x1b {
            bytes.next();
            if let Some(&&next) = bytes.peek() {
                if next == b'[' {
                    bytes.next();
                    while let Some(&&inner) = bytes.peek() {
                        bytes.next();
                        if inner.is_ascii_alphabetic() || inner == b'm' {
                            break;
                        }
                    }
                } else {
                    result.push(b);
                    result.push(next);
                    bytes.next();
                }
            } else {
                result.push(b);
            }
        } else {
            result.push(b);
            bytes.next();
        }
    }
    String::from_utf8_lossy(&result).into_owned()
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: {} \"your nu command here\"", args[0]);
        std::process::exit(1);
    }
    let nu_command = &args[1];

    // Create temporary env config file to force unique prompt indicator
    let mut temp_env_file = NamedTempFile::new().context("create temp env file")?;
    temp_env_file.write_all(b"$env.PROMPT_INDICATOR = \"UNIQUE_PROMPT> \"\n")?;
    let temp_env_path = temp_env_file.path().to_owned();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 30,
            cols: 140,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("openpty failed")?;

    let controller = pair.master;
    let slave = pair.slave;

    let mut cmd = CommandBuilder::new("nu");
    cmd.arg("--interactive");
    cmd.arg("--env-config");
    cmd.arg(&temp_env_path);
    cmd.arg("--no-config-file");
    cmd.cwd(env::current_dir()?);

    let mut child = slave.spawn_command(cmd).context("spawn nu failed")?;

    let mut reader = controller
        .try_clone_reader()
        .context("clone reader failed")?;

    let writer_inner = controller.take_writer().context("take writer failed")?;
    let writer = Arc::new(Mutex::new(writer_inner));

    controller
        .resize(PtySize {
            rows: 30,
            cols: 140,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("resize pty")?;

    let log_path = Path::new("nu_log.txt");
    let mut log_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(log_path)
        .context("open log file failed")?;

    let (prompt_sender, mut prompt_receiver) = unbounded_channel::<()>();

    let unique_indicator = "UNIQUE_PROMPT> ";

    let writer_clone = writer.clone();
    let reader_handle = task::spawn_blocking(move || {
        let mut buffer = vec![0u8; 16384];
        let mut accum = Vec::with_capacity(65536);
        let mut detect_buffer = String::new();
        let cursor_query = "\x1b[6n";

        loop {
            let n = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("PTY read error: {}", e);
                    break;
                }
            };

            if let Err(e) = log_file.write_all(&buffer[0..n]) {
                eprintln!("Log write error: {}", e);
            }

            let text = String::from_utf8_lossy(&buffer[0..n]).to_string();
            detect_buffer.push_str(&text);

            // Detect cursor position query and respond
            if detect_buffer.contains(cursor_query) {
                let mut w = writer_clone.lock().unwrap();
                if let Err(e) = w.write_all(b"\x1b[1;1R") {
                    eprintln!("Failed to respond to cursor query: {}", e);
                }
                if let Err(e) = w.flush() {
                    eprintln!("Flush error: {}", e);
                }
                // Clear detect_buffer to avoid repeated responses
                detect_buffer.clear();
            }

            accum.extend_from_slice(&buffer[0..n]);

            let tail_start = accum.len().saturating_sub(8192);
            let tail = &accum[tail_start..];

            let cleaned = strip_basic_ansi(tail);
            if cleaned.contains(unique_indicator) {
                let _ = prompt_sender.send(());
                accum.clear();
            }
        }

        Ok::<(), io::Error>(())
    });

    println!("Waiting for Nushell to start with forced unique prompt...");
    sleep(Duration::from_millis(800)).await;

    println!(
        "→ Waiting for initial prompt (looking for '{}')",
        unique_indicator.trim()
    );
    let recv_timeout = Duration::from_secs(5);
    if timeout(recv_timeout, prompt_receiver.recv())
        .await
        .ok()
        .flatten()
        .is_none()
    {
        anyhow::bail!(
            "Timeout ({:?}) waiting for initial prompt. Check nu_log.txt — is there any output? \
             Does it contain '{}' (possibly with colors)? \
             Ensure 'nu' is in PATH and runs interactively. If log shows \x1b[6n but no prompt, the cursor response may need adjustment.",
            recv_timeout,
            unique_indicator.trim()
        );
    }
    println!("→ Initial prompt detected!");

    sleep(Duration::from_millis(200)).await;

    println!("→ Sending command: {}", nu_command);
    let mut w = writer.lock().unwrap();
    w.write_all(format!("{}\r\n", nu_command).as_bytes())
        .context("write command failed")?;
    w.flush().context("flush command")?;

    println!("→ Waiting for prompt after command...");
    if timeout(recv_timeout, prompt_receiver.recv())
        .await
        .ok()
        .flatten()
        .is_none()
    {
        anyhow::bail!(
            "Timeout ({:?}) waiting for prompt after command. Check nu_log.txt for errors/output.",
            recv_timeout
        );
    }
    println!("→ Prompt after command detected!");

    sleep(Duration::from_millis(300)).await;

    println!("→ Sending exit");
    w.write_all(b"exit\r\n").context("write exit")?;
    w.flush().context("flush exit")?;

    let status_handle = task::spawn_blocking(move || child.wait());
    let status = status_handle.await??;
    println!("→ Nushell exited with: {:?}", status);

    drop(slave);

    sleep(Duration::from_millis(500)).await;

    let _ = reader_handle.await?;

    // Clean up temp file
    drop(temp_env_file);

    println!("→ Done. Raw ANSI session (with colors + escapes) saved to nu_log.txt");
    println!("   View with: cat nu_log.txt | less -R");

    Ok(())
}
