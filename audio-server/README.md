# Audio Server

A Rust audio server that listens for JSON UDP packages to control audio playback.

> **Note:** This server is designed for local use or deployment on a low-latency, low packet loss LAN. UDP is used for simplicity and low overhead, but it does not guarantee reliable delivery over unreliable networks.

## Features

- Play audio files with looping support
- Stop audio with optional fade-out
- Multiple simultaneous audio instances
- Real-time mixing
- UDP-based JSON API

## Installation

On Debian or Ubuntu, install `pkg-config` and `libasound2-dev` before building.

```bash
cargo build --release
```

## Usage

```bash
cargo run --release -- --list-devices
```

Use the names printed by `--list-devices` in port order. For the Linux phone setup,
load `snd-aloop` and install the repo's [ALSA configuration](../scripts/asound.conf)
in `/etc/asound.conf` or merge it into `~/.asoundrc`. With the default ports,
`vCable1_Out` through `vCable4_Out` route 9001 through 9004 to the corresponding
`vCable*_In` phone inputs.

```bash
cargo run --release -- \
        --host 0.0.0.0 \
        --assets /home/gzalo/BigFile \
        --resources ../game/resources \
        --sinks vCable1_Out,vCable2_Out,vCable3_Out,vCable4_Out
```

On Windows, use the endpoint names reported by `--list-devices`. This example
uses the same speakers for all four ports.

```
cargo run --release -- --host 0.0.0.0 --assets "D:\Juegos\HugoGoldFlashparty\BigFile" --resources ../game/resources --sinks "Altavoces,Altavoces,Altavoces,Altavoces"
```

You can repeat an endpoint if it supports multiple playback streams. The server
uses the output format reported by each device, preferring mono when supported at
that format and sample rate.

### Command Line Arguments

- `--host`: Host to bind to (default: 0.0.0.0)
- `--ports`: Comma-separated ports to listen on (default: 9001,9002,9003,9004)
- `--assets`: Path to assets directory (required)
- `--resources`: Path to resources directory to use as a fallback
- `--sinks`: Comma-separated device names, mapped to `--ports` in order. Exact names take priority over unique partial matches. Missing and ambiguous matches stop startup.
- `--list-devices`: List available audio devices and exit

## API

### PLAY Command

Start playing an audio file and receive an instance ID.

**Request:**
```json
{
  "cmd": "PLAY",
  "resource": "ForestData/sfx/atmos-lp.wav",
  "loops": -1,
  "volume": 1.0
}
```

**Parameters:**
- `cmd`: Command type (must be "PLAY")
- `resource`: Path to audio file relative to assets directory
- `loops`: Number of times to loop (-1 for infinite, 0 for play once)
- `volume`: Volume level (0.0 to 1.0)

**Response:**
```json
{
  "instance_id": "uuid-string"
}
```

### STOP Command

Stop a playing audio instance.

**Request:**
```json
{
  "cmd": "STOP",
  "instance_id": "uuid-string",
  "duration": 0.5
}
```

**Parameters:**
- `cmd`: Command type (must be "STOP")
- `instance_id`: The instance ID returned from PLAY command
- `duration`: Optional fade-out duration in seconds (default: 0.0)

**Response:**
```json
{
  "success": true,
  "instance_id": "uuid-string"
}
```

## Example Client

```python
import socket
import json

# Create UDP socket
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)

# Play a sound
play_cmd = {
    "cmd": "PLAY",
    "resource": "ForestData/sfx/atmos-lp.wav",
    "loops": -1,
    "volume": 1.0
}
sock.sendto(json.dumps(play_cmd).encode(), ("localhost", 9001))
response, _ = sock.recvfrom(4096)
result = json.loads(response.decode())
instance_id = result["instance_id"]

# Stop the sound with fade
stop_cmd = {
    "cmd": "STOP",
    "instance_id": instance_id,
    "duration": 1.0
}
sock.sendto(json.dumps(stop_cmd).encode(), ("localhost", 9001))
response, _ = sock.recvfrom(4096)
```
