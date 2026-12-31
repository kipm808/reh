[![Latest Release](https://img.shields.io/github/v/release/kipm808/reh)](https://github.com/kipm808/reh/releases/latest)

# Reh

reh (rehearse) is an mp3 player tailored for musicians to learn or transcribe recorded music.

## Pre-compiled Binaries

1. Click on the release badge above or the Releases section in the right panel to access the latest release.
2. Download the appropriate binary for your platform:
   - **Windows**: `reh_windows.exe`
   - **Linux**: `reh_linux`
   - **Mac**: `reh_mac`

### Linux Setup
```bash
chmod +x reh_linux
./reh_linux
```

### Mac Setup
```bash
chmod +x reh_mac
# First run will require permission - right-click the file and select "Open"
# Or use the command line to remove quarantine:
xattr -d com.apple.quarantine reh_mac
./reh_mac
```

### Windows Setup
Simply double-click `reh_windows.exe` or run from command prompt.

![reh screen shot](/assets/reh.png)

## Features

- rust project
- MIT License

## How to install on Ubuntu 24.04

```cpp
sudo apt install libasound2-dev -y
sudo apt install clang libclang-dev llvm-dev libxml2-dev -y
sudo apt install libaubio5 libaubio-dev aubio-tools -y
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"
cargo build --release
cargo run --release
```

- Rust Crates

| Crate | Function |
| :--- | :--- |
| **cpal** | Manages cross-platform audio device enumeration and low-latency output stream handling. |
| **symphonia** | Handles media probing and decoding of various audio formats into raw PCM data. |
| **rubato** | Resamples each decoded file to the output device's sample rate at load time, so playback speed and pitch are correct. |
| **signalsmith-stretch** | Provides the DSP engine for real-time time-stretching and pitch-shifting. |
| **egui / eframe** | The immediate-mode GUI framework used for the hardware-accelerated interface and waveform rendering. |
| **crossbeam-channel** | Facilitates high-performance, thread-safe message passing of parameter updates (speed/pitch) to the audio thread. |
| **rfd** | Provides native system file dialogs for selecting audio tracks. |
| **std::sync** | Utilized for `Arc`, `Mutex`, and `Atomic` primitives to safely share state between the UI and background threads. |
| **std::ptr** | Used for manual memory management of the PCM buffer to ensure zero-copy access on the audio thread. |


- Supported Containers;
.wav .ogg .webm .mkv .mp4 .m4a .aiff .caf 

- Supported Codecs:
 MP3 AAC-LC Vorbis Opus FLAC ALAC PCM ADPCM WavPack 

## How to use

```cpp
target/release/reh <audio file>
or
target/release/reh # select 'Open' for the file dialog
or
cp target/release/reh into a directory in your $PATH
(if necessary, restart the shell to update the path cache)
```

# Audio Player Controls

## Keyboard Hotkeys

### Playback
- **Space**: Toggle Play/Pause.
- **0 (Number Row)**: Reset playhead to start and begin playback.
- **Keypad 0**: Reset playhead to start and begin playback (works with or without NumLock).
- **R**: Reset Speed and Pitch to 1.0.
- **Q / Escape**: Quit application.

### Loop Markers
- **Left Arrow**:
    - *If Looping*: Move the entire loop window back to the previous beat marker.
    - *If Not Looping*: Jump the cursor back two beat markers.
- **Right Arrow**:
    - *If Looping*: Move the entire loop window forward to the next beat marker.
    - *If Not Looping*: Jump the cursor forward to the next beat marker.
- **Up Arrow**:
    - *If No Loop*: Create a 1-bar loop based on current beat markers.
    - *If Looping*: Extend the loop end to the next beat marker.
- **Down Arrow**:
    - *If Looping*: Shorten the loop by one beat marker or clear the loop if at minimum size.
- **C**: Clear current loop (Reset to full track length).

### Beat Grid Adjustment
- **Number Row 1 / Keypad 1**: Nudge all beat markers left (earlier). Keypad works with or without NumLock.
- **Number Row 3 / Keypad 3**: Nudge all beat markers right (later). Keypad works with or without NumLock.

---

## Mouse Functions

### Waveform Interaction
- **Single Click**: Seek playhead to clicked position.
- **Click & Drag**:
    - *Standard*: Scrub through the waveform.
    - *On Loop Edge*: Resize the loop start or end point.
- **Cmd + Drag Loop Edge**: Move the entire loop window while maintaining its current width.
- **Double Click**: Automatically create a 1-bar loop at the clicked beat.
- **Triple Click**: Automatically create a 2-bar loop at the clicked beat.

### Volume Slider
- **Range**: -30 dB to +12 dB, in 0.5 dB steps. Tick marks are drawn every 6 dB, with a longer tick at 0 dB.
- **Default**: 0 dB plays the file at its recorded level.
- **Double Click**: Reset the volume to 0 dB.
- **Value Box**: Click the dB value to type an exact level.
- **Clipping**: Boosted output is limited to full scale, so peaks pushed over 0 dBFS are clipped. Lower the volume if loud passages sound harsh.
- **Quiet Playback**: If reh is much quieter than other players at 0 dB, check its per-app level in the system sound settings. The sound server remembers that level separately from the slider.

### Audio Seek Behavior
- **Auto-Mute**: The audio is automatically silenced during any active seeking, scrubbing, or arrow-key navigation to prevent audio artifacts.

