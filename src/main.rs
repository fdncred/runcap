use std::env;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::mpsc::unbounded_channel;
use tokio::task;
use tokio::time::{sleep, timeout};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: {} \"command to run in reedline demo\"", args[0]);
        std::process::exit(1);
    }
    let command = &args[1];

    let reedline_bin =
        "/Users/fdncred/src/reedline/target/debug/examples/semantic_prompt_interactive";

    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows: 30,
        cols: 140,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    let controller = pair.master;
    let slave = pair.slave;

    let mut cmd = CommandBuilder::new(reedline_bin);
    cmd.cwd(env::current_dir()?);

    let mut child = slave.spawn_command(cmd)?;

    let mut reader = controller.try_clone_reader()?;
    let writer_inner = controller.take_writer()?;
    let writer = Arc::new(Mutex::new(writer_inner));

    controller.resize(PtySize {
        rows: 30,
        cols: 140,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    let log_path = Path::new("reedline_log.txt");
    let mut log_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(log_path)?;

    let (prompt_sender, mut prompt_receiver) = unbounded_channel::<()>();

    let prompt_marker = "〉";
    let cursor_query = "\x1b[6n";

    let writer_clone = writer.clone();
    let reader_handle = task::spawn_blocking(move || {
        let mut buffer = [0u8; 16384];
        let mut detect_buf = String::new();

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

            log_file.write_all(&buffer[0..n]).ok();

            let chunk = String::from_utf8_lossy(&buffer[0..n]).to_string();
            detect_buf.push_str(&chunk);

            // Handle cursor position queries
            let mut handled = 0;
            while let Some(qpos) = detect_buf[handled..].find(cursor_query) {
                let pos = handled + qpos;
                println!("DEBUG: \\x1b[6n at {}", pos);
                {
                    let mut w = writer_clone.lock().unwrap();
                    let resp = b"\x1b[1;1R";
                    w.write_all(resp).ok();
                    w.flush().ok();
                    println!("DEBUG: Sent \\x1b[1;1R");
                }
                handled = pos + cursor_query.len();
            }
            if handled > 0 {
                detect_buf = detect_buf[handled..].to_string();
            }

            // Detect prompt ready
            if detect_buf.contains(prompt_marker) {
                println!("DEBUG: Prompt detected");
                let _ = prompt_sender.send(());
                detect_buf.clear();
            }

            if detect_buf.len() > 65536 {
                detect_buf = detect_buf[detect_buf.len() - 32768..].to_string();
            }
        }

        Ok::<(), io::Error>(())
    });

    println!("Waiting for reedline demo to start...");
    sleep(Duration::from_millis(1200)).await;

    // Pre-answer cursor query
    {
        let mut w = writer.lock().unwrap();
        w.write_all(b"\x1b[1;1R")?;
        w.flush()?;
    }

    // Kick start
    {
        let mut w = writer.lock().unwrap();
        w.write_all(b"\r\n")?;
        w.flush()?;
    }

    println!("→ Waiting for first prompt...");
    let timeout_dur = Duration::from_secs(10);
    timeout(timeout_dur, prompt_receiver.recv())
        .await
        .context("Timeout waiting for next prompt")?
        .context("Prompt channel closed unexpectedly")?;
    println!("→ First prompt ready");

    sleep(Duration::from_millis(300)).await;

    println!("→ Sending command: {}", command);
    {
        let mut w = writer.lock().unwrap();
        w.write_all(format!("{}\r\n", command).as_bytes())?;
        w.flush()?;
    }

    println!("→ Waiting for next prompt...");
    timeout(timeout_dur, prompt_receiver.recv()).await.ok(); // don't fail if no second detect

    sleep(Duration::from_millis(500)).await;

    println!("→ Sending exit");
    {
        let mut w = writer.lock().unwrap();
        w.write_all(b"exit\r\n")?;
        w.flush()?;
    }

    let status_handle = task::spawn_blocking(move || child.wait());
    let status = status_handle.await??;
    println!("Exited with: {:?}", status);

    drop(slave);
    drop(writer);
    sleep(Duration::from_millis(800)).await;
    let _ = reader_handle.await?;

    println!("Done. Full ANSI capture in reedline_log.txt");
    println!("View colors: cat reedline_log.txt | less -R");

    Ok(())
}
