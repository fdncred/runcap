# reedline runcap

A Rust library for running commands in pseudo-terminals (PTYs).

## Overview

`runcap` provides a way to execute reedline commands in PTYs while capturing terminal sequences. It's particularly useful for understanding the ansi escape sequences that are being emitted.

## Usage

The repository includes a binary (`src/main.rs`) that demonstrates interaction with Reedline-based REPLs. Run it with:

```bash
cargo run -- --cmd1 "ls" --cmd2 "pwd" --bin /Users/fdncred/src/reedline/target/debug/examples/semantic_prompt_interactive
```

This will start a Reedline demo, send commands, and log all output to `reedline_log.txt`. `semantic_prompt_interactive` is the only reedline binary that it's been tested with.

