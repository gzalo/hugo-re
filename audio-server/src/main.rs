//! Low-latency UDP audio service for Hugo.
//!
//! Every configured UDP port owns one output stream and accepts JSON `PLAY`
//! and `STOP` commands.

use std::{
    collections::HashMap,
    f64::consts::PI,
    fs::File,
    io,
    net::UdpSocket,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use clap::Parser;
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    BufferSize, Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedBufferSize, SupportedStreamConfig, I24, U24,
};
use serde::{Deserialize, Serialize};
use symphonia::{
    core::{
        audio::{AudioBufferRef, SampleBuffer},
        codecs::DecoderOptions,
        errors::Error as SymphoniaError,
        formats::FormatOptions,
        io::MediaSourceStream,
        meta::MetadataOptions,
        probe::Hint,
    },
    default::{get_codecs, get_probe},
};
use uuid::Uuid;

const BLOCK_SIZE: u32 = 1024;
#[derive(Debug, Parser)]
#[command(about = "Hugo UDP audio server")]
struct Args {
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    #[arg(long, default_value = "9001,9002,9003,9004")]
    ports: String,
    #[arg(long)]
    assets: Option<PathBuf>,
    #[arg(long)]
    resources: Option<PathBuf>,
    #[arg(
        long,
        default_value = "virtual_sink_0,virtual_sink_1,virtual_sink_2,virtual_sink_3"
    )]
    sinks: String,
    #[arg(long)]
    list_devices: bool,
}

#[derive(Debug, Deserialize)]
struct Command {
    cmd: Option<String>,
    resource: Option<String>,
    loops: Option<i32>,
    volume: Option<f32>,
    instance_id: Option<String>,
    duration: Option<f32>,
}

#[derive(Serialize)]
struct Response {
    #[serde(skip_serializing_if = "Option::is_none")]
    instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    success: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Response {
    fn error(message: impl Into<String>) -> Self {
        Self {
            instance_id: None,
            success: None,
            error: Some(message.into()),
        }
    }

    fn playing(instance_id: impl Into<String>) -> Self {
        Self {
            instance_id: Some(instance_id.into()),
            success: None,
            error: None,
        }
    }

    fn stopped(instance_id: impl Into<String>) -> Self {
        Self {
            instance_id: Some(instance_id.into()),
            success: Some(true),
            error: None,
        }
    }
}

struct AudioInstance {
    samples: Vec<f32>,
    loops: i32,
    current_loop: i32,
    frame: usize,
    volume: f32,
    fade: Option<Fade>,
}

struct Fade {
    started: Instant,
    duration: Duration,
}

impl AudioInstance {
    fn new(samples: Vec<f32>, loops: i32, volume: f32) -> Self {
        Self {
            samples,
            loops,
            current_loop: 0,
            frame: 0,
            volume,
            fade: None,
        }
    }

    /// Mixes into a mono buffer. Returns false once playback is complete.
    fn mix_into(&mut self, output: &mut [f32]) -> bool {
        let gain = match &self.fade {
            Some(fade) => {
                if fade.duration.is_zero() || fade.started.elapsed() >= fade.duration {
                    return false;
                }
                self.volume
                    * (1.0 - fade.started.elapsed().as_secs_f32() / fade.duration.as_secs_f32())
            }
            None => self.volume,
        };

        for sample in output {
            if self.frame == self.samples.len() {
                if self.loops == -1 || self.current_loop < self.loops {
                    self.frame = 0;
                    self.current_loop += 1;
                } else {
                    return false;
                }
            }
            *sample += self.samples[self.frame] * gain;
            self.frame += 1;
        }
        true
    }
}

struct Mixer {
    instances: Mutex<HashMap<String, AudioInstance>>,
    sample_rate: u32,
}

impl Mixer {
    fn new(sample_rate: u32) -> Self {
        Self {
            instances: Mutex::new(HashMap::new()),
            sample_rate,
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.list_devices {
        return list_devices();
    }

    let assets = args
        .assets
        .context("--assets is required unless --list-devices is used")?;
    if !assets.is_dir() {
        bail!("Assets path does not exist: {}", assets.display());
    }
    if let Some(resources) = &args.resources {
        if !resources.is_dir() {
            bail!("Resources path does not exist: {}", resources.display());
        }
    }

    let ports = parse_ports(&args.ports)?;
    let sinks = parse_sinks(&args.sinks)?;
    if sinks.len() < ports.len() {
        bail!("You must provide at least as many sink names as ports");
    }

    println!("Starting Audio Server on {} ports {:?}", args.host, ports);
    println!("Assets path: {}", assets.display());
    if let Some(resources) = &args.resources {
        println!("Resources path (fallback): {}", resources.display());
    }

    let host = cpal::default_host();
    let devices: Vec<_> = output_devices(&host)?.collect();
    let names: Vec<_> = devices.iter().map(|(name, _)| name.as_str()).collect();
    let routes = ports
        .iter()
        .zip(&sinks)
        .map(|(&port, sink)| {
            find_device(&names, sink).with_context(|| format!("Cannot route UDP port {port}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut streams = Vec::with_capacity(ports.len());
    let mut mixers = Vec::with_capacity(ports.len());
    for (&port, index) in ports.iter().zip(routes) {
        let (name, device) = &devices[index];
        let (stream, mixer) = build_stream(device, port)
            .with_context(|| format!("Could not open output '{name}' for UDP port {port}"))?;
        println!("  {port} -> {name} ({} Hz)", mixer.sample_rate);
        streams.push(stream);
        mixers.push(mixer);
    }
    drop(devices);
    for stream in &streams {
        stream.play().context("Could not start output stream")?;
    }

    let assets = assets
        .canonicalize()
        .context("Could not resolve assets path")?;
    let resources = args
        .resources
        .map(|path| path.canonicalize())
        .transpose()
        .context("Could not resolve resources path")?;
    let mut listeners = Vec::new();
    for (port, mixer) in ports.into_iter().zip(mixers) {
        let address = format!("{}:{port}", args.host);
        let socket =
            UdpSocket::bind(&address).with_context(|| format!("Could not bind {address}"))?;
        println!("Listening on {address}");
        let assets = assets.clone();
        let resources = resources.clone();
        listeners.push(thread::spawn(move || {
            listen(socket, mixer, assets, resources)
        }));
    }

    println!("Audio Server ready. Press Ctrl+C to stop.");
    // Listener threads own the process lifetime. The audio streams must remain alive.
    for listener in listeners {
        let _ = listener.join();
    }
    drop(streams);
    Ok(())
}

fn parse_ports(value: &str) -> Result<Vec<u16>> {
    let ports = value
        .split(',')
        .map(|port| port.trim().parse::<u16>())
        .collect::<Result<Vec<_>, _>>()
        .context("Invalid ports format")?;
    if ports.is_empty() {
        bail!("At least one port is required");
    }
    if ports.contains(&0) {
        bail!("Ports must be between 1 and 65535");
    }
    if ports
        .iter()
        .enumerate()
        .any(|(index, port)| ports[..index].contains(port))
    {
        bail!("Ports must be unique");
    }
    Ok(ports)
}

fn parse_sinks(value: &str) -> Result<Vec<String>> {
    let sinks = value
        .split(',')
        .map(|item| item.trim().to_owned())
        .collect::<Vec<_>>();
    if sinks.iter().any(String::is_empty) {
        bail!("Sink names cannot be empty");
    }
    Ok(sinks)
}

fn output_devices(host: &cpal::Host) -> Result<impl Iterator<Item = (String, Device)>> {
    let host_id = host.id();
    Ok(host
        .output_devices()
        .context("Could not enumerate output devices")?
        .filter_map(move |device| {
            let name = match host_id {
                // Use the ALSA PCM alias so the launcher's vCable names still identify the routes.
                #[cfg(any(
                    target_os = "linux",
                    target_os = "dragonfly",
                    target_os = "freebsd",
                    target_os = "netbsd"
                ))]
                cpal::HostId::Alsa => device.id().ok()?.1,
                _ => device.description().ok()?.name().to_owned(),
            };
            Some((name, device))
        }))
}

fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    println!("Available audio output devices:");
    for (index, (name, _)) in output_devices(&host)?.enumerate() {
        println!("  {index}: {name}");
    }
    Ok(())
}

fn find_device(names: &[&str], sink: &str) -> Result<usize> {
    let has_exact_match = names.contains(&sink);
    let matches: Vec<_> = names
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, name)| {
            if has_exact_match {
                *name == sink
            } else {
                name.contains(sink)
            }
        })
        .collect();
    match matches.as_slice() {
        [(index, _)] => Ok(*index),
        [] => bail!("No output device matches '{sink}'. Use --list-devices to see available names"),
        _ => {
            let names: Vec<_> = matches.iter().map(|(_, name)| *name).collect();
            bail!(
                "Output device name '{sink}' is ambiguous: {}",
                names.join(", ")
            )
        }
    }
}

fn build_stream(device: &Device, port: u16) -> Result<(Stream, Arc<Mixer>)> {
    let default = device
        .default_output_config()
        .context("Could not query the device's default output format")?;
    // Preserve mono on hardware that can open it at the device's preferred rate.
    if default.channels() > 1 {
        let mono = device
            .supported_output_configs()
            .ok()
            .and_then(|mut configs| {
                let rate = default.sample_rate();
                configs
                    .find(|range| {
                        range.channels() == 1
                            && range.sample_format() == default.sample_format()
                            && range.min_sample_rate() <= rate
                            && range.max_sample_rate() >= rate
                    })
                    .map(|range| range.with_sample_rate(rate))
            });
        if let Some(mono) = mono {
            match try_stream_config(device, &mono, port) {
                Ok(output) => return Ok(output),
                Err(error) => eprintln!("UDP port {port}: could not open mono output: {error:#}"),
            }
        }
    }
    try_stream_config(device, &default, port)
}

fn try_stream_config(
    device: &Device,
    supported: &SupportedStreamConfig,
    port: u16,
) -> Result<(Stream, Arc<Mixer>)> {
    let mut config = supported.config();
    let mixer = Arc::new(Mixer::new(config.sample_rate));
    let open_stream = |config: &StreamConfig| {
        let mixer = Arc::clone(&mixer);
        match supported.sample_format() {
            SampleFormat::I8 => open_output::<i8>(device, config, mixer, port),
            SampleFormat::I16 => open_output::<i16>(device, config, mixer, port),
            SampleFormat::I24 => open_output::<I24>(device, config, mixer, port),
            SampleFormat::I32 => open_output::<i32>(device, config, mixer, port),
            SampleFormat::I64 => open_output::<i64>(device, config, mixer, port),
            SampleFormat::U8 => open_output::<u8>(device, config, mixer, port),
            SampleFormat::U16 => open_output::<u16>(device, config, mixer, port),
            SampleFormat::U24 => open_output::<U24>(device, config, mixer, port),
            SampleFormat::U32 => open_output::<u32>(device, config, mixer, port),
            SampleFormat::U64 => open_output::<u64>(device, config, mixer, port),
            SampleFormat::F32 => open_output::<f32>(device, config, mixer, port),
            SampleFormat::F64 => open_output::<f64>(device, config, mixer, port),
            format => bail!("Unsupported output sample format: {format:?}"),
        }
    };

    if !matches!(
        supported.buffer_size(),
        SupportedBufferSize::Range { min, max } if BLOCK_SIZE < *min || BLOCK_SIZE > *max
    ) {
        config.buffer_size = BufferSize::Fixed(BLOCK_SIZE);
        match open_stream(&config) {
            Ok(stream) => return Ok((stream, mixer)),
            Err(error) => {
                eprintln!("UDP port {port}: could not open a {BLOCK_SIZE}-frame buffer: {error:#}")
            }
        }
    }
    config.buffer_size = BufferSize::Default;
    Ok((open_stream(&config)?, mixer))
}

fn open_output<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: &StreamConfig,
    mixer: Arc<Mixer>,
    port: u16,
) -> Result<Stream> {
    let channels = config.channels as usize;
    device
        .build_output_stream(
            config,
            move |output: &mut [T], _| mix_callback(output, &mixer, channels),
            move |error| eprintln!("UDP port {port}: audio stream error: {error}"),
            None,
        )
        .context("Could not create output stream")
}

fn mix_callback<T: SizedSample + FromSample<f32>>(
    output: &mut [T],
    mixer: &Mixer,
    channels: usize,
) {
    let Ok(mut instances) = mixer.instances.lock() else {
        output.fill(T::EQUILIBRIUM);
        return;
    };
    let mut scratch = [0.0; BLOCK_SIZE as usize];
    for chunk in output.chunks_mut(scratch.len() * channels) {
        let mono = &mut scratch[..chunk.len() / channels];
        mono.fill(0.0);
        instances.retain(|_, instance| instance.mix_into(mono));
        for (sample, frame) in mono.iter().zip(chunk.chunks_exact_mut(channels)) {
            frame.fill(T::from_sample(sample.clamp(-1.0, 1.0)));
        }
    }
}

fn listen(socket: UdpSocket, mixer: Arc<Mixer>, assets: PathBuf, resources: Option<PathBuf>) {
    let mut buffer = [0_u8; 4096];
    loop {
        match socket.recv_from(&mut buffer) {
            Ok((size, address)) => {
                let response =
                    handle_command(&buffer[..size], &mixer, &assets, resources.as_deref());
                if let Ok(json) = serde_json::to_vec(&response) {
                    let _ = socket.send_to(&json, address);
                }
            }
            Err(error) => eprintln!("UDP listener error: {error}"),
        }
    }
}

fn handle_command(data: &[u8], mixer: &Mixer, assets: &Path, resources: Option<&Path>) -> Response {
    let command: Command = match serde_json::from_slice(data) {
        Ok(command) => command,
        Err(error) => return Response::error(format!("Invalid JSON: {error}")),
    };
    match command.cmd.as_deref() {
        Some("PLAY") => match play(command, mixer, assets, resources) {
            Ok(instance_id) => Response::playing(instance_id),
            Err(error) => Response::error(format!("Failed to play audio: {error:#}")),
        },
        Some("STOP") => stop(command, mixer),
        other => Response::error(format!("Unknown command: {}", other.unwrap_or("null"))),
    }
}

fn play(
    command: Command,
    mixer: &Mixer,
    assets: &Path,
    resources: Option<&Path>,
) -> Result<String> {
    let resource = command.resource.context("Missing 'resource' field")?;
    let audio_path = resource_path(&resource, assets, resources)
        .with_context(|| format!("Audio file not found: {resource}"))?;
    let (samples, sample_rate) = decode_mono(&audio_path)?;
    let samples = resample(samples, sample_rate, mixer.sample_rate);
    if samples.is_empty() {
        bail!("Audio file has no samples");
    }
    let id = Uuid::new_v4().to_string();
    let mut locked = mixer
        .instances
        .lock()
        .map_err(|_| anyhow::anyhow!("Audio mixer lock poisoned"))?;
    locked.insert(
        id.clone(),
        AudioInstance::new(
            samples,
            command.loops.unwrap_or(0),
            command.volume.unwrap_or(1.0),
        ),
    );
    Ok(id)
}

fn stop(command: Command, mixer: &Mixer) -> Response {
    let Some(id) = command.instance_id.as_deref() else {
        return Response::error("Missing 'instance_id' field");
    };
    let Ok(mut locked) = mixer.instances.lock() else {
        return Response::error("Audio mixer lock poisoned");
    };
    let Some(instance) = locked.get_mut(id) else {
        return Response::error(format!("Instance not found: {id}"));
    };
    let duration = command.duration.unwrap_or(0.0);
    if duration > 0.0 {
        instance.fade = Some(Fade {
            started: Instant::now(),
            duration: Duration::from_secs_f32(duration),
        });
    } else {
        locked.remove(id);
    }
    Response::stopped(id)
}

fn resource_path(resource: &str, assets: &Path, resources: Option<&Path>) -> Option<PathBuf> {
    // Reject absolute paths and path traversal: audio resources must stay in either configured root.
    let relative = Path::new(resource);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    resolve_resource(assets, relative)
        .or_else(|| resources.and_then(|root| resolve_resource(root, relative)))
}

fn resolve_resource(root: &Path, relative: &Path) -> Option<PathBuf> {
    let path = root.join(relative).canonicalize().ok()?;
    (path.is_file() && path.starts_with(root)).then_some(path)
}

fn decode_mono(path: &Path) -> Result<(Vec<f32>, u32)> {
    let file = File::open(path).with_context(|| format!("Could not open {}", path.display()))?;
    let media_source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(extension);
    }
    let probed = get_probe().format(
        &hint,
        media_source,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    let mut format = probed.format;
    let track = format.default_track().context("No default audio track")?;
    let sample_rate = track
        .codec_params
        .sample_rate
        .context("Audio file has no sample rate")?;
    let mut decoder = get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let track_id = track.id;
    let mut mono = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
                break
            }
            Err(error) => return Err(error.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => append_mono(&mut mono, decoded),
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok((mono, sample_rate))
}

fn append_mono(destination: &mut Vec<f32>, decoded: AudioBufferRef<'_>) {
    let spec = *decoded.spec();
    let channels = spec.channels.count();
    let mut samples = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
    samples.copy_interleaved_ref(decoded);
    for frame in samples.samples().chunks_exact(channels) {
        destination.push(frame.iter().sum::<f32>() / channels as f32);
    }
}

fn resample(input: Vec<f32>, source_rate: u32, target_rate: u32) -> Vec<f32> {
    if source_rate == target_rate || input.len() < 2 {
        input
    } else if source_rate < target_rate {
        resample_linear(&input, source_rate, target_rate)
    } else {
        downsample(&input, source_rate, target_rate)
    }
}

fn resample_linear(input: &[f32], source_rate: u32, target_rate: u32) -> Vec<f32> {
    let output_length = ((input.len() as u64 * target_rate as u64) / source_rate as u64) as usize;
    (0..output_length)
        .map(|index| {
            let source_position = index as f64 * source_rate as f64 / target_rate as f64;
            let lower = source_position.floor() as usize;
            let upper = (lower + 1).min(input.len() - 1);
            let fraction = (source_position - lower as f64) as f32;
            input[lower] + (input[upper] - input[lower]) * fraction
        })
        .collect()
}

fn downsample(input: &[f32], source_rate: u32, target_rate: u32) -> Vec<f32> {
    const PHASES: usize = 256;
    let output_length =
        (input.len() as u64 * u64::from(target_rate) / u64::from(source_rate)) as usize;
    if output_length == 0 {
        return Vec::new();
    }

    let ratio = f64::from(target_rate) / f64::from(source_rate);
    // Leave room for the filter's transition band below the output Nyquist frequency.
    let cutoff = 0.94 * ratio;
    let radius = (32.0 / ratio).ceil() as isize;
    let kernels: Vec<Vec<f32>> = (0..PHASES)
        .map(|phase| {
            let fraction = phase as f64 / PHASES as f64;
            let mut weights: Vec<f32> = (-radius + 1..=radius)
                .map(|tap| {
                    let distance = tap as f64 - fraction;
                    let angle = PI * distance * cutoff;
                    let sinc = if angle == 0.0 {
                        1.0
                    } else {
                        angle.sin() / angle
                    };
                    let window_angle = PI * distance / radius as f64;
                    let blackman =
                        0.42 + 0.5 * window_angle.cos() + 0.08 * (2.0 * window_angle).cos();
                    (sinc * blackman) as f32
                })
                .collect();
            let sum: f32 = weights.iter().sum();
            for weight in &mut weights {
                *weight /= sum;
            }
            weights
        })
        .collect();

    // Use integer positions to avoid drift and reuse the filter for each fractional phase.
    let last = input.len() as isize - 1;
    (0..output_length as u64)
        .map(|frame| {
            let position = frame * u64::from(source_rate);
            let center = (position / u64::from(target_rate)) as isize;
            let phase =
                (position % u64::from(target_rate)) * PHASES as u64 / u64::from(target_rate);
            let weights = &kernels[phase as usize];
            let first = center - radius + 1;
            weights
                .iter()
                .zip(first..=center + radius)
                .map(|(weight, index)| weight * input[index.clamp(0, last) as usize])
                .sum()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looping_instance_fills_complete_loops_only() {
        let mut instance = AudioInstance::new(vec![0.2, 0.4], 1, 1.0);
        let mut output = [0.0; 5];
        assert!(!instance.mix_into(&mut output));
        assert_eq!(output, [0.2, 0.4, 0.2, 0.4, 0.0]);
    }

    #[test]
    fn mono_mix_is_copied_to_each_output_channel() {
        let mixer = Mixer::new(48_000);
        mixer
            .instances
            .lock()
            .unwrap()
            .insert("test".into(), AudioInstance::new(vec![0.5, -0.5], 0, 1.0));
        let mut output = [0.0; 4];
        mix_callback(&mut output, &mixer, 2);
        assert_eq!(output, [0.5, 0.5, -0.5, -0.5]);
        let mut unsigned = [0_u8; 4];
        mix_callback(&mut unsigned, &mixer, 2);
        assert_eq!(unsigned, [128; 4]);
    }

    #[test]
    fn resampling_preserves_endpoints() {
        let resampled = resample(vec![0.0, 1.0], 2, 4);
        assert_eq!(resampled, vec![0.0, 0.5, 1.0, 1.0]);
    }

    #[test]
    fn downsampling_passes_low_frequencies_and_rejects_aliases() {
        let amplitude = |frequency: f64| {
            let input: Vec<_> = (0..4800)
                .map(|frame| (2.0 * PI * frequency * f64::from(frame) / 48_000.0).sin() as f32)
                .collect();
            let output = resample(input, 48_000, 44_100);
            assert_eq!(output.len(), 4410);
            let interior = &output[64..output.len() - 64];
            (interior.iter().map(|sample| sample * sample).sum::<f32>() / interior.len() as f32)
                .sqrt()
        };
        assert!((0.69..0.72).contains(&amplitude(1_000.0)));
        assert!(amplitude(23_000.0) < 0.005);
    }

    #[test]
    fn device_routing_prefers_exact_names_and_rejects_ambiguous_or_missing_names() {
        let names = ["other_vCable1_Out", "vCable1_Out", "vCable2_Out"];
        assert_eq!(find_device(&names, "vCable1_Out").unwrap(), 1);
        assert_eq!(find_device(&names, "vCable2").unwrap(), 2);
        assert!(find_device(&names, "Out")
            .unwrap_err()
            .to_string()
            .contains("ambiguous"));
        assert!(find_device(&names, "missing_Out").is_err());
        assert!(find_device(&["duplicate", "duplicate"], "duplicate").is_err());
    }

    #[test]
    fn port_configuration_requires_unique_nonzero_ports() {
        assert!(parse_ports("9001,9002").is_ok());
        assert!(parse_ports("0").is_err());
        assert!(parse_ports("9001,9001").is_err());
    }

    #[test]
    fn sink_configuration_rejects_empty_names() {
        assert!(parse_sinks("sink-a,sink-b").is_ok());
        assert!(parse_sinks("sink-a,").is_err());
    }

    #[test]
    fn command_errors_are_returned_as_json_responses() {
        let mixer = Mixer::new(48_000);
        let response = handle_command(br#"{"cmd":"PLAY"}"#, &mixer, Path::new("."), None);
        assert_eq!(
            response.error.as_deref(),
            Some("Failed to play audio: Missing 'resource' field")
        );

        let response = handle_command(b"not json", &mixer, Path::new("."), None);
        assert!(response
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("Invalid JSON:")));
    }
}
