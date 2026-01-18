# midirhythm

A simple MIDI timing trainer. It plays a steady click track, listens for MIDI note-on
hits, and prints how early or late each hit is relative to the beat.

## Features

- Click track with adjustable BPM.
- MIDI input port selection with `--list-midi`.
- Configurable timing window and latency offset.
- Per-beat visual ruler plus a suggested offset at the end.

## Usage

List MIDI input ports:

```bash
cargo run -- --list-midi
```

Start training:

```bash
cargo run -- --midi-port 0 --offset-ms 40 --bpm 120
```

Stop the session with `Ctrl+C`.

### Options

- `--bpm <int>`: Beats per minute (default: 120).
- `--offset-ms <int>`: Latency compensation applied to judging only (default: 0).
- `--window-ms <int>`: Symmetric early/late window in milliseconds (default: 120).
- `--list-midi`: Print available MIDI input ports and exit.
- `--midi-port <int>`: MIDI input port index (default: 0).
