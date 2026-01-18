use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use midir::{Ignore, MidiInput};
use owo_colors::{AnsiColors, OwoColorize, Style};

#[derive(Parser, Debug)]
#[command(name = "midirhythm", about = "Simple MIDI timing trainer")]
struct Args {
    /// Beats per minute
    #[arg(long, default_value_t = 120)]
    bpm: u32,

    /// Offset applied to judging only (latency compensation), in milliseconds
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    offset_ms: i32,

    /// Symmetric early/late window in milliseconds
    #[arg(long, default_value_t = 120)]
    window_ms: u32,

    /// List MIDI input ports and exit
    #[arg(long)]
    list_midi: bool,

    /// MIDI input port index (see --list-midi)
    #[arg(long, default_value_t = 0)]
    midi_port: usize,
}

#[derive(Clone, Copy, Debug)]
struct Hit {
    time: Instant,
}

fn main() -> Result<()> {
    let matches = Args::command().get_matches();
    let window_ms_explicit = matches
        .value_source("window_ms")
        .is_some_and(|source| source == ValueSource::CommandLine);

    let args = Args::from_arg_matches(&matches).context("Failed to parse arguments")?;
    ensure!(args.bpm > 0, "--bpm must be > 0");
    ensure!(args.window_ms > 0, "--window-ms must be > 0");

    let beat_period_secs = 60.0 / args.bpm as f64;
    let offset_ms = args.offset_ms as i64;
    let max_window_ms = ((beat_period_secs * 1000.0) / 2.0).floor() as u32;
    let window_ms = args.window_ms.min(max_window_ms.max(1));

    if args.list_midi {
        list_midi_ports()?;
        return Ok(());
    }

    let stream = build_output_stream(args.bpm)?;
    let t0 = Instant::now();
    stream.play()?;

    let (hit_tx, hit_rx) = mpsc::channel();

    match spawn_midi_thread(hit_tx, args.midi_port) {
        Ok(port_name) => println!("MIDI input: {port_name}"),
        Err(err) => {
            eprintln!("Failed to open MIDI input: {err}");
            return Ok(());
        }
    }

    if window_ms_explicit && window_ms < args.window_ms {
        eprintln!(
            "--window-ms clamped to {window_ms}ms (half-period at {} bpm)",
            args.bpm
        );
    }

    let window = Duration::from_millis(window_ms as u64);
    let display_ms = window_ms as i32;

    let running = Arc::new(AtomicBool::new(true));

    ctrlc::set_handler({
        let running = Arc::clone(&running);
        move || running.store(false, Ordering::SeqCst)
    })?;

    let mut buffered_hits = Vec::new();
    let mut all_deltas = Vec::new();

    for beat in 0_u64.. {
        if !running.load(Ordering::SeqCst) {
            break;
        }

        let click_target = t0 + Duration::from_secs_f64(beat as f64 * beat_period_secs);
        let judged_target = shift_instant(click_target, offset_ms);
        let window_start = judged_target - window;
        let window_end = judged_target + window;

        wait_until(window_end);

        if !running.load(Ordering::SeqCst) {
            break;
        }

        buffered_hits.extend(hit_rx.try_iter());

        let (mut hits_in_window, remaining): (Vec<_>, Vec<_>) = buffered_hits
            .into_iter()
            .filter(|hit| hit.time >= window_start)
            .partition(|hit| hit.time <= window_end);

        buffered_hits = remaining;
        hits_in_window.sort_by_key(|h| h.time);

        let deltas: Vec<_> = hits_in_window
            .iter()
            .map(|hit| delta_ms(hit.time, judged_target))
            .collect();

        println!("{}", render_line(&deltas, display_ms));
        all_deltas.extend(deltas.iter().copied());
    }

    print_offset_suggestion(args.offset_ms, &all_deltas);
    Ok(())
}

fn build_output_stream(bpm: u32) -> Result<Stream> {
    let host = cpal::default_host();

    let device = host
        .default_output_device()
        .context("No default output device")?;

    let supported_config = device
        .default_output_config()
        .context("No default output config")?;

    let config = StreamConfig::from(supported_config.clone());
    let sample_rate = config.sample_rate as f64;

    if supported_config.sample_format() != SampleFormat::F32 {
        bail!("Only f32 output is supported");
    }

    let stream = build_stream_f32(&device, &config, sample_rate, bpm)
        .context("Failed to build audio output stream")?;

    Ok(stream)
}

fn build_stream_f32(
    device: &Device,
    config: &StreamConfig,
    sample_rate: f64,
    bpm: u32,
) -> Result<Stream> {
    let channels = config.channels as usize;
    let mut clicker = Clicker::new(sample_rate, bpm);

    let stream = device.build_output_stream(
        config,
        move |data: &mut [f32], _| {
            for frame in data.chunks_mut(channels) {
                let value = clicker.next_sample();
                for out in frame.iter_mut() {
                    *out = value;
                }
            }
        },
        |err| eprintln!("Audio stream error: {err}"),
        None,
    )?;

    Ok(stream)
}

struct Clicker {
    sample_rate: f64,
    sample_index: u64,
    next_beat_sample: f64,
    beat_samples: f64,
    click_remaining: u32,
    click_len: u32,
    phase: f64,
    phase_inc: f64,
    decay: f64,
    amplitude: f32,
}

impl Clicker {
    fn new(sample_rate: f64, bpm: u32) -> Self {
        let freq_hz = 1000.0;

        Self {
            sample_rate,
            sample_index: 0,
            next_beat_sample: 0.0,
            beat_samples: sample_rate * 60.0 / bpm as f64,
            click_remaining: 0,
            click_len: (0.006 * sample_rate) as u32,
            phase: 0.0,
            phase_inc: 2.0 * std::f64::consts::PI * freq_hz / sample_rate,
            decay: 100.0,
            amplitude: 0.4,
        }
    }

    fn next_sample(&mut self) -> f32 {
        let current_sample = self.sample_index as f64;

        if current_sample >= self.next_beat_sample {
            while self.next_beat_sample <= current_sample {
                self.next_beat_sample += self.beat_samples;
            }

            self.click_remaining = self.click_len;
            self.phase = 0.0;
        }

        let value = if self.click_remaining > 0 {
            let elapsed = (self.click_len - self.click_remaining) as f64 / self.sample_rate;
            let env = (-elapsed * self.decay).exp() as f32;
            let value = (self.phase.sin() as f32) * env * self.amplitude;
            self.phase += self.phase_inc;
            self.click_remaining -= 1;
            value
        } else {
            0.0
        };

        self.sample_index += 1;
        value
    }
}

fn list_midi_ports() -> Result<()> {
    let midi_in = MidiInput::new("midirhythm")?;
    let ports = midi_in.ports();

    if ports.is_empty() {
        println!("No MIDI input ports found");
        return Ok(());
    }

    println!("MIDI input ports:");

    for (idx, port) in ports.iter().enumerate() {
        let name = midi_in
            .port_name(port)
            .unwrap_or_else(|_| "Unknown".to_owned());

        println!("  {idx}: {name}");
    }

    Ok(())
}

fn spawn_midi_thread(hit_tx: mpsc::Sender<Hit>, port_index: usize) -> Result<String> {
    let (ready_tx, ready_rx) = mpsc::channel();

    thread::spawn(move || {
        let mut midi_in = match MidiInput::new("midirhythm") {
            Ok(m) => m,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("{err}")));
                return;
            }
        };

        midi_in.ignore(Ignore::None);

        let ports = midi_in.ports();

        if ports.is_empty() {
            let _ = ready_tx.send(Err("No MIDI input ports found".to_owned()));
            return;
        }

        if port_index >= ports.len() {
            let _ = ready_tx.send(Err(format!(
                "Invalid MIDI port index {port_index} (have {})",
                ports.len()
            )));

            return;
        }

        let port = &ports[port_index];
        let port_name = midi_in
            .port_name(port)
            .unwrap_or_else(|_| "Unknown MIDI input".to_owned());

        match midi_in.connect(
            port,
            "midirhythm-in",
            move |_stamp, message, ()| {
                if message.len() >= 3 {
                    let status = message[0] & 0xF0;
                    let velocity = message[2];

                    if status == 0x90 && velocity > 0 {
                        let _ = hit_tx.send(Hit {
                            time: Instant::now(),
                        });
                    }
                }
            },
            (),
        ) {
            Ok(_conn) => {
                let _ = ready_tx.send(Ok(port_name));

                loop {
                    thread::park();
                }
            }
            Err(err) => {
                let _ = ready_tx.send(Err(format!("{err}")));
            }
        }
    });

    match ready_rx.recv() {
        Ok(result) => result.map_err(|e| anyhow!(e)),
        Err(_) => Err(anyhow!("MIDI thread failed to start")),
    }
}

fn shift_instant(base: Instant, offset_ms: i64) -> Instant {
    let offset = Duration::from_millis(offset_ms.unsigned_abs());

    if offset_ms >= 0 {
        base + offset
    } else {
        base - offset
    }
}

fn wait_until(target: Instant) {
    let now = Instant::now();

    if target <= now {
        return;
    }

    let remaining = target - now;

    if remaining > Duration::from_millis(2) {
        thread::sleep(remaining - Duration::from_millis(1));
    }

    while Instant::now() < target {
        std::hint::spin_loop();
    }
}

fn delta_ms(hit: Instant, target: Instant) -> i32 {
    if hit >= target {
        (hit - target).as_millis() as i32
    } else {
        -((target - hit).as_millis() as i32)
    }
}

fn render_line(deltas: &[i32], display_ms: i32) -> String {
    let width: usize = 61;
    let center = width / 2;

    if deltas.is_empty() {
        let ruler_str: String = (0..width)
            .map(|idx| if idx == center { '|' } else { ' ' })
            .collect();

        let bracket_style = Style::new().red().bold();
        let left = "[".style(bracket_style).to_string();
        let right = "]".style(bracket_style).to_string();

        return format!("{left}{ruler_str}{right}");
    }

    let closest_idx = closest_hit_index(deltas);
    let mut hit_priority = vec![0u8; width];
    let mut hit_color: Vec<Option<AnsiColors>> = vec![None; width];

    for (idx, &delta) in deltas.iter().enumerate() {
        let pos = map_delta(delta, display_ms, center, width);
        let is_closest = idx == closest_idx;

        let color = if is_closest {
            classify_color(delta, display_ms)
        } else {
            AnsiColors::Magenta
        };

        let prio = if is_closest { 2 } else { 1 };

        if prio > hit_priority[pos] {
            hit_priority[pos] = prio;
            hit_color[pos] = Some(color);
        }
    }

    let ruler_str = render_ruler(width, center, &hit_priority, &hit_color);
    let deltas_str = render_delta_list(deltas, closest_idx, display_ms);

    format!("[{ruler_str}] {deltas_str}")
}

fn classify_color(delta: i32, display_ms: i32) -> AnsiColors {
    let ratio = delta.abs() as f64 / display_ms as f64;

    match ratio {
        r if r <= 0.05 => AnsiColors::Cyan,
        r if r <= 0.3 => AnsiColors::Green,
        r if r <= 0.6 => AnsiColors::Yellow,
        _ => AnsiColors::Red,
    }
}

fn closest_hit_index(deltas: &[i32]) -> usize {
    deltas
        .iter()
        .enumerate()
        .min_by_key(|(_, delta)| delta.abs())
        .map_or(0, |(idx, _)| idx)
}

fn render_ruler(
    width: usize,
    center: usize,
    hit_priority: &[u8],
    hit_color: &[Option<AnsiColors>],
) -> String {
    (0..width)
        .map(|idx| {
            let ch = if hit_priority[idx] > 0 {
                'x'
            } else if idx == center {
                '|'
            } else {
                ' '
            };

            let style = if hit_priority[idx] > 0 {
                hit_color[idx].map(|color| Style::new().color(color).bold())
            } else if idx == center {
                Some(Style::new().bold())
            } else {
                None
            };

            match style {
                Some(style) => ch.to_string().style(style).to_string(),
                None => ch.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .concat()
}

fn render_delta_list(deltas: &[i32], closest_idx: usize, display_ms: i32) -> String {
    let parts = deltas
        .iter()
        .enumerate()
        .map(|(idx, &delta)| {
            let color = if idx == closest_idx {
                classify_color(delta, display_ms)
            } else {
                AnsiColors::Magenta
            };

            let style = Style::new().color(color).bold();
            format!("{delta:+}ms").style(style).to_string()
        })
        .collect::<Vec<_>>()
        .join(" ");

    format!("[{parts}]")
}

fn print_offset_suggestion(current_offset: i32, deltas: &[i32]) {
    if deltas.is_empty() {
        return;
    }

    let mean = deltas.iter().map(|&d| d as f64).sum::<f64>() / deltas.len() as f64;
    let mut sorted = deltas.to_vec();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2] as f64;
    let suggested = (current_offset as f64 + mean).round() as i32;

    println!(
        "Suggested --offset-ms {} (current {}, mean {:+.1}ms, median {:+.0}ms, hits {})",
        suggested,
        current_offset,
        mean,
        median,
        deltas.len()
    );
}

fn map_delta(delta_ms: i32, display_ms: i32, center: usize, width: usize) -> usize {
    let scaled = (delta_ms as i64 * center as i64) / display_ms as i64;
    let pos = center as i64 + scaled;
    pos.clamp(0, (width - 1) as i64) as usize
}
