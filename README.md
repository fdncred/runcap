# runcap

A Rust library for running commands in pseudo-terminals (PTYs) with advanced output processing capabilities, designed for build tools, REPLs, and interactive applications.

## Overview

`runcap` provides a robust way to execute commands in PTYs while capturing and parsing special terminal sequences. It's particularly useful for:

- **Build tool integration**: Parse OSC progress sequences from Cargo, npm, and other build tools
- **REPL automation**: Interact with interactive command-line applications
- **Terminal output processing**: Capture raw output with ANSI escape sequences intact
- **Progress monitoring**: Track build progress and status through structured events

## Key Features

- **PTY-based execution**: Commands run in real pseudo-terminals, ensuring `is_terminal()` returns true
- **OSC sequence parsing**: Automatically detects and parses OSC 9;4 sequences for progress tracking
- **Async/await support**: Built on Tokio for non-blocking I/O operations
- **Flexible configuration**: Configurable PTY size, output capture options, and event streaming
- **Cross-platform**: Works on macOS, Linux, and Windows through `portable-pty`

## Demo Tool

The repository includes a demo binary (`src/main.rs`) that demonstrates interaction with Reedline-based REPLs. Run it with:

```bash
cargo run -- --cmd1 "ls" --cmd2 "pwd"
```

This will start a Reedline demo, send commands, and log all output to `reedline_log.txt`.

## Dependencies

- `portable-pty`: Cross-platform PTY support
- `tokio`: Async runtime
- `miette`: Error handling with context
- `strip-ansi-escapes`: ANSI sequence processing utilities

## Building

```bash
cargo build --release
```
