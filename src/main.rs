use audioadapter_buffers::direct::InterleavedSlice;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rubato::{Fft, FixedSync, Resampler};
use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui;
use rfd::FileDialog;
use signalsmith_stretch::Stretch;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::probe::Hint;

mod beats;

struct AppState {
    file_path: String,
    total_samples: usize,
    sample_rate: u32,
    channels: usize,
    waveform: Vec<f32>,
    beat_markers: Vec<usize>,
    bpm: f32,
    rms: f32,
}

struct AudioControls {
    speed: AtomicU32,
    pitch: AtomicU32,
    volume: AtomicU32,
    cursor: AtomicUsize,
    loop_start: AtomicUsize,
    loop_end: AtomicUsize,
    is_playing: AtomicBool,
    is_loading: AtomicBool,
    is_seeking: AtomicBool,
    pcm_ptr: AtomicPtr<Vec<f32>>,
}

impl Drop for AudioControls {
    fn drop(&mut self) {
        let ptr = self.pcm_ptr.swap(ptr::null_mut(), Ordering::Acquire);
        if !ptr.is_null() {
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }
}

enum ParamUpdate {
    Speed(f32),
    Pitch(f32),
}

/// Resample interleaved audio from `from_rate` to `to_rate`.
fn resample(pcm: Vec<f32>, channels: usize, from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || pcm.is_empty() || channels == 0 {
        return pcm;
    }
    let frames = pcm.len() / channels;
    let mut resampler = match Fft::<f32>::new(
        from_rate as usize,
        to_rate as usize,
        1024,
        channels,
        FixedSync::Input,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("resampler setup failed: {}", e);
            return pcm;
        }
    };
    let out_frames = resampler.process_all_needed_output_len(frames);
    let mut out = vec![0.0f32; out_frames * channels];
    let result = {
        let input = InterleavedSlice::new(&pcm, channels, frames).unwrap();
        let mut output = InterleavedSlice::new_mut(&mut out, channels, out_frames).unwrap();
        resampler.process_all_into_buffer(&input, &mut output, frames, None)
    };
    match result {
        Ok((_, produced)) => {
            out.truncate(produced * channels);
            out
        }
        Err(e) => {
            eprintln!("resampling failed: {}", e);
            pcm
        }
    }
}

/// Draw tick marks under a horizontal slider added with `ui.add`. Each tick is
/// (position along the rail from 0.0 to 1.0, label, long); an empty label draws no text.
fn draw_slider_ticks(ui: &egui::Ui, slider: &egui::Response, ticks: &[(f32, String, bool)]) {
    // Matches egui's slider layout: the rail is slider_width wide
    // and the handle centre stops thickness / 2.5 from each end.
    let thickness = ui
        .text_style_height(&egui::TextStyle::Body)
        .max(ui.spacing().interact_size.y);
    let inset = thickness / 2.5;
    let left = slider.rect.left() + inset;
    let right = slider.rect.left() + ui.spacing().slider_width - inset;
    let y = slider.rect.center().y + thickness / 2.0;
    let stroke = ui.visuals().widgets.noninteractive.fg_stroke;
    let font = egui::FontId::proportional(10.0);
    let painter = ui.painter();
    for (t, label, long) in ticks {
        let x = egui::lerp(left..=right, *t);
        let len = if *long { 7.0 } else { 4.0 };
        painter.line_segment([egui::pos2(x, y), egui::pos2(x, y + len)], stroke);
        if !label.is_empty() {
            painter.text(
                egui::pos2(x, y + len + 1.0),
                egui::Align2::CENTER_TOP,
                label,
                font.clone(),
                stroke.color,
            );
        }
    }
}

/// Position of `value` along a logarithmic slider spanning `min..=max`.
fn log_position(value: f32, min: f32, max: f32) -> f32 {
    (value / min).ln() / (max / min).ln()
}

struct PlayerApp {
    state: Arc<Mutex<AppState>>,
    controls: Arc<AudioControls>,
    dragging_marker: Option<bool>,
    _stream: Option<cpal::Stream>,
    tx: Sender<ParamUpdate>,
    output_rate: u32,
    output_channels: u16,
}

impl PlayerApp {
    fn new(_cc: &eframe::CreationContext<'_>, initial_path: Option<PathBuf>) -> Self {
        let (tx, rx) = unbounded();
        let controls = Arc::new(AudioControls {
            speed: AtomicU32::new(1.0f32.to_bits()),
            pitch: AtomicU32::new(1.0f32.to_bits()),
            volume: AtomicU32::new(1.0f32.to_bits()),
            cursor: AtomicUsize::new(0),
            loop_start: AtomicUsize::new(0),
            loop_end: AtomicUsize::new(0),
            is_playing: AtomicBool::new(true),
            is_loading: AtomicBool::new(false),
            is_seeking: AtomicBool::new(false),
            pcm_ptr: AtomicPtr::new(Box::into_raw(Box::new(Vec::new()))),
        });

        let state = Arc::new(Mutex::new(AppState {
            file_path: "No file selected".to_string(),
            total_samples: 0,
            sample_rate: 44100,
            channels: 2,
            waveform: Vec::new(),
            beat_markers: Vec::new(),
            bpm: 0.0,
            rms: 0.0,
        }));

        let mut app = Self {
            state,
            controls,
            dragging_marker: None,
            _stream: None,
            tx,
            output_rate: 44100,
            output_channels: 2,
        };

        app.start_playback(rx);
        if let Some(path) = initial_path {
            app.load_audio_file(path);
        }
        app
    }

    fn load_audio_file(&mut self, path: PathBuf) {
        if !path.exists() {
            return;
        }
        let c = self.controls.clone();
        let s_ptr = self.state.clone();
        let output_rate = self.output_rate;

        c.is_loading.store(true, Ordering::SeqCst);
        {
            let mut s = s_ptr.lock().unwrap();
            s.file_path = path.to_string_lossy().into_owned();
        }

        thread::spawn(move || {
            let file = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(_) => {
                    c.is_loading.store(false, Ordering::SeqCst);
                    return;
                }
            };
            let mss = MediaSourceStream::new(Box::new(file), Default::default());
            let mut hint = Hint::new();
            if let Some(ext) = path.extension() {
                hint.with_extension(&ext.to_string_lossy());
            }

            let probed = symphonia::default::get_probe().format(
                &hint,
                mss,
                &Default::default(),
                &Default::default(),
            );
            let mut format = match probed {
                Ok(p) => p.format,
                Err(_) => {
                    c.is_loading.store(false, Ordering::SeqCst);
                    return;
                }
            };
            let track = match format.default_track() {
                Some(t) => t,
                None => {
                    c.is_loading.store(false, Ordering::SeqCst);
                    return;
                }
            };

            let params = track.codec_params.clone();
            let mut decoder = symphonia::default::get_codecs()
                .make(&params, &Default::default())
                .unwrap();
            let mut pcm = Vec::new();
            // Container headers can disagree with the stream (iPhone voice memos
            // say 2 channels for mono audio), so trust what the decoder produces.
            let mut file_channels = params.channels.map(|c| c.count()).unwrap_or(2);
            let mut file_rate = params.sample_rate.unwrap_or(44100);

            while let Ok(packet) = format.next_packet() {
                if let Ok(decoded) = decoder.decode(&packet) {
                    file_channels = decoded.spec().channels.count();
                    file_rate = decoded.spec().rate;
                    let mut sb =
                        SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
                    sb.copy_interleaved_ref(decoded);
                    pcm.extend_from_slice(sb.samples());
                }
            }

            // Playback reads interleaved stereo, so convert other layouts here:
            // mono is copied to both sides, channels beyond the first two are dropped.
            let file_channels = file_channels.max(1);
            if file_channels != 2 {
                pcm = pcm
                    .chunks_exact(file_channels)
                    .flat_map(|f| [f[0], if file_channels > 1 { f[1] } else { f[0] }])
                    .collect();
            }

            // Playback runs at the output device's rate, so convert to it here
            pcm = resample(pcm, 2, file_rate, output_rate);

            // Calculate RMS (average power) for display; samples are left unchanged
            let rms = if pcm.is_empty() {
                0.0
            } else {
                let square_sum: f64 = pcm.iter().map(|&s| (s as f64) * (s as f64)).sum();
                (square_sum / pcm.len() as f64).sqrt() as f32
            };

            let mut waveform = Vec::new();
            let chunk_size = (pcm.len() / 1000).max(1);
            for chunk in pcm.chunks(chunk_size) {
                waveform.push(chunk.iter().fold(0.0f32, |a, &b| a.max(b.abs())));
            }

            let total_samples = pcm.len();
            let sample_rate = output_rate;
            let channels = 2;

            let (beat_markers, bpm) = beats::detect_beats(&pcm, sample_rate, channels);

            let new_pcm_ptr = Box::into_raw(Box::new(pcm));
            let old_ptr = c.pcm_ptr.swap(new_pcm_ptr, Ordering::AcqRel);

            if !old_ptr.is_null() {
                unsafe {
                    drop(Box::from_raw(old_ptr));
                }
            }

            c.cursor.store(0, Ordering::SeqCst);
            c.loop_start.store(0, Ordering::SeqCst);
            c.loop_end.store(total_samples, Ordering::SeqCst);

            let mut s = s_ptr.lock().unwrap();
            s.total_samples = total_samples;
            s.sample_rate = sample_rate;
            s.channels = channels;
            s.waveform = waveform;
            s.beat_markers = beat_markers;
            s.bpm = bpm;
            s.rms = rms;

            c.is_loading.store(false, Ordering::SeqCst);
        });
    }

    fn start_playback(&mut self, rx: Receiver<ParamUpdate>) {
        let c = self.controls.clone();
        let host = cpal::default_host();
        let device = host.default_output_device().expect("No output device");
        let config = device.default_output_config().unwrap().config();
        self.output_rate = config.sample_rate.0;
        self.output_channels = config.channels;
        if config.channels != 2 {
            eprintln!(
                "warning: output device has {} channels, playback is only correct on stereo",
                config.channels
            );
        }

        let mut stretchers: Vec<Stretch> = (0..config.channels as usize)
            .map(|_| Stretch::preset_default(1, config.sample_rate.0))
            .collect();

        let mut input_scratch = vec![0.0f32; 8192];
        let mut output_scratch = vec![0.0f32; 8192];

        let mut local_speed = 1.0f32;
        let mut local_pitch = 1.0f32;

        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    while let Ok(update) = rx.try_recv() {
                        match update {
                            ParamUpdate::Speed(s) => local_speed = s,
                            ParamUpdate::Pitch(p) => local_pitch = p,
                        }
                    }

                    if !c.is_playing.load(Ordering::Relaxed)
                        || c.is_loading.load(Ordering::Relaxed)
                        || c.is_seeking.load(Ordering::Relaxed)
                    {
                        data.fill(0.0);
                        return;
                    }

                    let pcm_ptr = c.pcm_ptr.load(Ordering::Acquire);
                    if pcm_ptr.is_null() {
                        data.fill(0.0);
                        return;
                    }

                    let pcm = unsafe { &*pcm_ptr };
                    if pcm.is_empty() {
                        data.fill(0.0);
                        return;
                    }

                    let cursor = c.cursor.load(Ordering::Relaxed);
                    let l_start = c.loop_start.load(Ordering::Relaxed);
                    let l_end = c.loop_end.load(Ordering::Relaxed);
                    let volume = f32::from_bits(c.volume.load(Ordering::Relaxed));
                    let channels = 2;

                    let stretch_ratio = 1.0 / local_speed;
                    let output_frames = data.len() / channels;
                    let input_frames_needed = (output_frames as f32 / stretch_ratio) as usize;

                    if cursor + (input_frames_needed * channels) < pcm.len()
                        && input_frames_needed < 8192
                    {
                        let mut active_cursor = cursor;
                        if active_cursor >= l_end && l_end > l_start {
                            active_cursor = l_start;
                        }

                        for ch in 0..channels {
                            stretchers[ch].set_transpose_factor(local_pitch, None);
                            for i in 0..input_frames_needed {
                                input_scratch[i] = pcm[active_cursor + (i * channels) + ch];
                            }
                            let mut output_view = &mut output_scratch[..output_frames];
                            stretchers[ch]
                                .process(&input_scratch[..input_frames_needed], &mut output_view);
                            for i in 0..output_frames {
                                data[i * channels + ch] =
                                    (output_scratch[i] * volume).clamp(-1.0, 1.0);
                            }
                        }
                        c.cursor.store(
                            active_cursor + input_frames_needed * channels,
                            Ordering::Relaxed,
                        );
                    } else {
                        data.fill(0.0);
                    }
                },
                |e| eprintln!("{}", e),
                None,
            )
            .unwrap();

        stream.play().unwrap();
        self._stream = Some(stream);
    }
}

impl eframe::App for PlayerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (file_path, total_samples, sample_rate, channels, waveform, beat_markers, bpm, rms) = {
            let s = self.state.lock().unwrap();
            (
                s.file_path.clone(),
                s.total_samples,
                s.sample_rate,
                s.channels,
                s.waveform.clone(),
                s.beat_markers.clone(),
                s.bpm,
                s.rms,
            )
        };

        if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            let p = self.controls.is_playing.load(Ordering::Relaxed);
            self.controls.is_playing.store(!p, Ordering::Relaxed);
        }

        let mut trigger_index: Option<usize> = None;

        // --- Nudge Keys: Keypad 1 and 3 (with and without NumLock) ---
        let mut nudge_left = ctx.input(|i| i.key_pressed(egui::Key::Num1) || i.key_pressed(egui::Key::End));
        let mut nudge_right = ctx.input(|i| i.key_pressed(egui::Key::Num3) || i.key_pressed(egui::Key::PageDown));

        // Also check text events for keypad with NumLock on
        ctx.input(|i| {
            for event in &i.events {
                if let egui::Event::Text(t) = event {
                    if let Some(digit) = t.chars().next().and_then(|c| c.to_digit(10)) {
                        if digit == 1 {
                            nudge_left = true;
                        } else if digit == 3 {
                            nudge_right = true;
                        }
                    }
                }
            }
        });

        if nudge_left || nudge_right {
            let mut s = self.state.lock().unwrap();
            if s.beat_markers.len() >= 2 {
                let bar_gap = s.beat_markers[1].saturating_sub(s.beat_markers[0]);
                let beat_nudge = bar_gap / 4;

                for marker in s.beat_markers.iter_mut() {
                    if nudge_left {
                        *marker = marker.saturating_sub(beat_nudge);
                    } else {
                        *marker += beat_nudge;
                    }
                }
                let total_frames = s.total_samples / s.channels.max(1);
                s.beat_markers.retain(|&m| m < total_frames);
            }
        }

        // Handle number row 0 and keypad 0 for rewind (with and without NumLock)
        // Keypad 0 with NumLock off sends Insert key
        if ctx.input(|i| i.key_pressed(egui::Key::Num0) || i.key_pressed(egui::Key::Insert)) {
            trigger_index = Some(0);
        }

        // Also check text events for '0' (keypad with NumLock on)
        ctx.input(|i| {
            for event in &i.events {
                if let egui::Event::Text(t) = event {
                    if let Some(digit) = t.chars().next().and_then(|c| c.to_digit(10)) {
                        if digit == 0 {
                            trigger_index = Some(0);
                        }
                    }
                }
            }
        });

        if let Some(i) = trigger_index
            && i == 0
        {
            self.controls.cursor.store(0, Ordering::Relaxed);
            self.controls.is_playing.store(true, Ordering::Relaxed);
        }

        // --- NAVIGATION & LOOPING ---
        if !ctx.input(|i| i.modifiers.command) {
            let current_cursor = self.controls.cursor.load(Ordering::Relaxed);
            let current_frame = current_cursor / channels.max(1);
            let l_start = self.controls.loop_start.load(Ordering::Relaxed);
            let l_end = self.controls.loop_end.load(Ordering::Relaxed);

            let is_looping = l_start > 0 || l_end < total_samples;

            // Mute audio when using Left/Right keys to navigate (if no loop is active)
            let is_navigating = ctx.input(|i| {
                i.key_down(egui::Key::ArrowLeft)
                    || i.key_down(egui::Key::ArrowRight)
                    || i.pointer.any_down() // Mutes during any mouse interaction/drag
            });

            // 2. Store the mute state
            self.controls
                .is_seeking
                .store(is_navigating, Ordering::SeqCst);

            // --- UP ARROW: Create or Increase Loop ---
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp))
                && let Some(idx) = beat_markers.iter().position(|&m| m > current_frame)
            {
                let bar_start_frame = if idx > 0 { beat_markers[idx - 1] } else { 0 };

                if !is_looping {
                    let bar_end_frame = beat_markers[idx];
                    self.controls
                        .loop_start
                        .store(bar_start_frame * channels, Ordering::Relaxed);
                    self.controls
                        .loop_end
                        .store(bar_end_frame * channels, Ordering::Relaxed);
                    self.controls
                        .cursor
                        .store(bar_start_frame * channels, Ordering::Relaxed);
                } else {
                    let current_end_frame = l_end / channels;
                    if let Some(&next_bar_end) =
                        beat_markers.iter().find(|&&m| m > current_end_frame)
                    {
                        self.controls
                            .loop_end
                            .store(next_bar_end * channels, Ordering::Relaxed);
                    }
                }
            }

            // --- DOWN ARROW: Decrease or Clear Loop ---
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) && is_looping {
                let current_end_frame = l_end / channels;
                let current_start_frame = l_start / channels;

                let prev_marker = beat_markers
                    .iter()
                    .rfind(|&&m| m < current_end_frame && m > current_start_frame);

                if let Some(&new_end) = prev_marker {
                    self.controls
                        .loop_end
                        .store(new_end * channels, Ordering::Relaxed);
                } else {
                    self.controls.loop_start.store(0, Ordering::Relaxed);
                    self.controls
                        .loop_end
                        .store(total_samples, Ordering::Relaxed);
                }
            }

            // --- LEFT ARROW: Move Loop or Cursor ---
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                if is_looping {
                    let start_frame = l_start / channels;
                    let end_frame = l_end / channels;
                    if let Some(idx) = beat_markers.iter().position(|&m| m >= start_frame)
                        && idx > 0
                    {
                        let diff = start_frame.saturating_sub(beat_markers[idx - 1]);
                        self.controls
                            .loop_start
                            .store(beat_markers[idx - 1] * channels, Ordering::Relaxed);
                        self.controls.loop_end.store(
                            (end_frame.saturating_sub(diff)) * channels,
                            Ordering::Relaxed,
                        );
                    }
                } else {
                    let current_marker_idx = beat_markers.iter().position(|&m| m >= current_frame);
                    match current_marker_idx {
                        Some(i) if i >= 2 => {
                            let target_frame = beat_markers[i - 2];
                            self.controls
                                .cursor
                                .store(target_frame * channels, Ordering::Relaxed);
                        }
                        _ => {
                            self.controls.cursor.store(0, Ordering::Relaxed);
                        }
                    }
                }
            }

            // --- RIGHT ARROW: Move Loop or Cursor ---
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                if is_looping {
                    let start_frame = l_start / channels;
                    let end_frame = l_end / channels;

                    // Find the next beat marker relative to the current loop start
                    if let Some(&next_start) = beat_markers.iter().find(|&&m| m > start_frame) {
                        let diff = next_start - start_frame;

                        // Check if moving the loop right stays within file bounds
                        if (end_frame + diff) * channels <= total_samples {
                            let new_start_samples = next_start * channels;

                            // 1. Move the loop boundaries
                            self.controls
                                .loop_start
                                .store(new_start_samples, Ordering::Relaxed);
                            self.controls
                                .loop_end
                                .store((end_frame + diff) * channels, Ordering::Relaxed);

                            // 2. Move the cursor with the loop (Aligning behavior with Left Arrow)
                            self.controls
                                .cursor
                                .store(new_start_samples, Ordering::Relaxed);
                        }
                    }
                } else {
                    // Standard navigation when not looping
                    let right_buffer = (sample_rate as usize / 20).max(500);
                    let next_marker = beat_markers
                        .iter()
                        .find(|&&m| m > current_frame + right_buffer);
                    if let Some(&marker_frame) = next_marker {
                        self.controls
                            .cursor
                            .store(marker_frame * channels, Ordering::Relaxed);
                    }
                }
            }
        }

        // --- GLOBAL HOTKEYS ---
        if ctx.input(|i| i.key_pressed(egui::Key::Q) || i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        if ctx.input(|i| i.key_pressed(egui::Key::R)) {
            self.controls
                .speed
                .store(1.0f32.to_bits(), Ordering::Relaxed);
            self.controls
                .pitch
                .store(1.0f32.to_bits(), Ordering::Relaxed);
            let _ = self.tx.send(ParamUpdate::Speed(1.0));
            let _ = self.tx.send(ParamUpdate::Pitch(1.0));
        }

        if ctx.input(|i| i.key_pressed(egui::Key::C)) {
            self.controls.loop_start.store(0, Ordering::Relaxed);
            self.controls
                .loop_end
                .store(total_samples, Ordering::Relaxed);
        }

        // Command + Arrows for nudging loop position
        if ctx.input(|i| i.modifiers.command) {
            let l_start = self.controls.loop_start.load(Ordering::Relaxed);
            let l_end = self.controls.loop_end.load(Ordering::Relaxed);
            let loop_width = l_end.saturating_sub(l_start);

            let s = self.state.lock().unwrap();
            if s.beat_markers.len() >= 2 {
                let bar_gap_samples = (s.beat_markers[1] - s.beat_markers[0]) * s.channels;

                if bar_gap_samples > 0 {
                    if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                        let new_start = l_start.saturating_sub(bar_gap_samples);
                        self.controls.loop_start.store(new_start, Ordering::Relaxed);
                        self.controls
                            .loop_end
                            .store(new_start + loop_width, Ordering::Relaxed);
                    }

                    if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                        let mut new_start = l_start + bar_gap_samples;
                        if new_start + loop_width > s.total_samples {
                            new_start = s.total_samples.saturating_sub(loop_width);
                        }
                        new_start = (new_start / s.channels) * s.channels;
                        self.controls.loop_start.store(new_start, Ordering::Relaxed);
                        self.controls
                            .loop_end
                            .store(new_start + loop_width, Ordering::Relaxed);
                    }
                }
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.controls.is_loading.load(Ordering::Relaxed) {
                ui.centered_and_justified(|ui| ui.label("Loading..."));
                return;
            }

            ui.vertical_centered(|ui| {
                ui.add_space(10.0);
                let is_loading = self.controls.is_loading.load(Ordering::Relaxed);

                ui.add_enabled_ui(!is_loading, |ui| {
                    if ui.button("Open File").clicked() {
                        // 1. Open the dialog (this blocks the UI thread)
                        if let Some(path) = FileDialog::new().pick_file() {
                            // 2. If a file was picked, load_audio_file handles setting/clearing is_loading
                            self.load_audio_file(path);
                        } else {
                            // 3. If cancelled, ensure we aren't stuck in "loading"
                            self.controls.is_loading.store(false, Ordering::SeqCst);
                        }
                    }
                });

                let current_cursor = self.controls.cursor.load(Ordering::Relaxed);
                let sample_div = (sample_rate as f32 * channels as f32).max(1.0);

                ui.add_space(10.0);
                ui.label(&file_path);
                ui.label(format!(
                    "{:.2}s : {:.2}s",
                    current_cursor as f32 / sample_div,
                    total_samples as f32 / sample_div
                ));
                ui.label(format!("{:.1} BPM", bpm));
                ui.label(format!(
                    "RMS {:.3} ({:.1} dBFS)",
                    rms,
                    20.0 * rms.max(1e-6).log10()
                ));
                if self.output_channels != 2 {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        format!(
                            "Output device has {} channels, playback is only correct on stereo",
                            self.output_channels
                        ),
                    );
                }

                let full_width = ui.available_width();

                let (rect, response) = ui.allocate_at_least(
                    egui::vec2(ui.available_width(), 100.0),
                    egui::Sense::click_and_drag(),
                );

                let mut l_start = self.controls.loop_start.load(Ordering::Relaxed);
                let mut l_end = self.controls.loop_end.load(Ordering::Relaxed);
                let total = total_samples.max(1);

                let start_x = rect.left() + (l_start as f32 / total as f32) * rect.width();
                let end_x = rect.left() + (l_end as f32 / total as f32) * rect.width();

                // Mouse interaction for seeking and defining loops
                if response.clicked()
                    && let Some(pointer) = response.interact_pointer_pos()
                {
                    let total_frames = total_samples / channels.max(1);
                    let clicked_frame = (((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0)
                        * total_frames as f32) as usize;

                    if response.double_clicked() || response.triple_clicked() {
                        let mut start_marker = 0;
                        let mut end_marker_idx = 0;
                        for (i, _marker) in beat_markers.iter().enumerate() {
                            if beat_markers[i] <= clicked_frame {
                                start_marker = beat_markers[i];
                                end_marker_idx = i + 1;
                            } else {
                                break;
                            }
                        }
                        let bars_to_loop = if response.triple_clicked() { 2 } else { 1 };
                        let target_end_idx =
                            (end_marker_idx + (bars_to_loop - 1)).min(beat_markers.len());
                        let end_marker = if target_end_idx < beat_markers.len() {
                            beat_markers[target_end_idx]
                        } else {
                            total_frames
                        };

                        l_start = start_marker * channels;
                        l_end = end_marker * channels;
                        self.controls.loop_start.store(l_start, Ordering::Relaxed);
                        self.controls.loop_end.store(l_end, Ordering::Relaxed);
                        self.controls.cursor.store(l_start, Ordering::Relaxed);
                    }
                }

                if response.drag_started() || response.clicked() {
                    self.controls.is_seeking.store(true, Ordering::Relaxed);
                }

                if let Some(pointer) = response.interact_pointer_pos() {
                    let is_near_start = (pointer.x - start_x).abs() < 12.0;
                    let is_near_end = (pointer.x - end_x).abs() < 12.0;

                    if response.drag_started() || response.clicked() {
                        if is_near_start {
                            self.dragging_marker = Some(true);
                        } else if is_near_end {
                            self.dragging_marker = Some(false);
                        } else {
                            self.dragging_marker = None;
                            let val = (((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0)
                                * total as f32) as usize;
                            self.controls
                                .cursor
                                .store(val - (val % channels.max(1)), Ordering::Relaxed);
                        }
                    }
                }

                if response.dragged()
                    && let Some(pointer) = response.interact_pointer_pos()
                {
                    let val = (((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0)
                        * total as f32) as usize;
                    let val = (val / channels.max(1)) * channels.max(1);

                    if ctx.input(|i| i.modifiers.command) && self.dragging_marker.is_some() {
                        let width = l_end.saturating_sub(l_start);

                        let (new_start, new_end) = if self.dragging_marker == Some(true) {
                            // Dragging START: Move start to mouse, end follows
                            let s = val.min(total_samples.saturating_sub(width));
                            (s, s + width)
                        } else {
                            // Dragging END: Move end to mouse, start follows
                            let e = val.max(width).min(total_samples);
                            (e - width, e)
                        };

                        // 1. Update Loop Boundaries
                        self.controls.loop_start.store(new_start, Ordering::Relaxed);
                        self.controls.loop_end.store(new_end, Ordering::Relaxed);

                        // 2. MOVE CURSOR: Force the playhead to the new start of the loop
                        self.controls.cursor.store(new_start, Ordering::Relaxed);
                    } else if self.dragging_marker == Some(true) {
                        self.controls.loop_start.store(val, Ordering::Relaxed);
                    } else if self.dragging_marker == Some(false) {
                        self.controls.loop_end.store(val, Ordering::Relaxed);
                    } else {
                        // Standard non-modifier drag: just move the cursor
                        self.controls.cursor.store(val, Ordering::Relaxed);
                    }
                }

                if response.drag_stopped() || response.clicked() {
                    self.controls.is_seeking.store(false, Ordering::Relaxed);
                }

                // Drawing Waveform and Overlays
                ui.painter()
                    .rect_filled(rect, 2.0, egui::Color32::from_rgb(10, 10, 10));

                if l_start > 0 || l_end < total_samples {
                    let loop_draw_start =
                        rect.left() + (l_start as f32 / total as f32) * rect.width();
                    let loop_draw_end = rect.left() + (l_end as f32 / total as f32) * rect.width();
                    let loop_rect = egui::Rect::from_x_y_ranges(
                        loop_draw_start..=loop_draw_end,
                        rect.top()..=rect.bottom(),
                    );
                    ui.painter().rect_filled(
                        loop_rect,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(0, 255, 0, 30),
                    );
                }

                if !waveform.is_empty() {
                    let wave_color = egui::Color32::from_rgb(0, 180, 100);
                    let bar_width = (rect.width() / waveform.len() as f32).max(1.0);
                    for (i, &peak) in waveform.iter().enumerate() {
                        let x = rect.left() + (i as f32 / waveform.len() as f32) * rect.width();
                        let h = (peak * rect.height() * 0.45).max(1.0);
                        ui.painter().line_segment(
                            [
                                egui::pos2(x, rect.center().y - h),
                                egui::pos2(x, rect.center().y + h),
                            ],
                            egui::Stroke::new(bar_width, wave_color),
                        );
                    }
                }

                let beat_color = egui::Color32::from_rgb(255, 100, 0);
                for &beat_frame in &beat_markers {
                    let bx = rect.left()
                        + (beat_frame as f32 / (total_samples / channels) as f32) * rect.width();
                    if bx >= rect.left() && bx <= rect.right() {
                        ui.painter().line_segment(
                            [egui::pos2(bx, rect.top()), egui::pos2(bx, rect.bottom())],
                            egui::Stroke::new(1.0, beat_color.linear_multiply(0.5)),
                        );
                    }
                }

                let cur_x = rect.left()
                    + ((current_cursor / channels) as f32 / (total_samples / channels) as f32)
                        * rect.width();
                ui.painter().line_segment(
                    [
                        egui::pos2(cur_x, rect.top()),
                        egui::pos2(cur_x, rect.bottom()),
                    ],
                    (1.5, egui::Color32::WHITE),
                );

                ui.add_space(15.0);
                ui.spacing_mut().slider_width = full_width - 60.0;

                ui.label("Speed");
                let mut speed = f32::from_bits(self.controls.speed.load(Ordering::Relaxed));
                let speed_response = ui.add(
                    egui::Slider::new(&mut speed, 0.25..=4.0)
                        .logarithmic(true)
                        .suffix("x")
                        .max_decimals(1),
                );
                if speed_response.changed() {
                    self.controls
                        .speed
                        .store(speed.to_bits(), Ordering::Relaxed);
                    let _ = self.tx.send(ParamUpdate::Speed(speed));
                }
                // Ticks at common practice speeds, longer at 1x
                let speed_ticks: Vec<(f32, String, bool)> =
                    [0.25f32, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0]
                        .iter()
                        .map(|&s| (log_position(s, 0.25, 4.0), format!("{}x", s), s == 1.0))
                        .collect();
                draw_slider_ticks(ui, &speed_response, &speed_ticks);
                ui.add_space(20.0);

                ui.label("Pitch");
                let mut pitch = f32::from_bits(self.controls.pitch.load(Ordering::Relaxed));
                let pitch_response = ui.add(
                    egui::Slider::new(&mut pitch, 0.5..=2.0)
                        .logarithmic(true)
                        .suffix("x"),
                );
                if pitch_response.changed() {
                    self.controls
                        .pitch
                        .store(pitch.to_bits(), Ordering::Relaxed);
                    let _ = self.tx.send(ParamUpdate::Pitch(pitch));
                }
                // A tick every semitone, labelled every 3, longer at no shift.
                // The range is one octave each way, so semitone st sits at (st + 12) / 24.
                let pitch_ticks: Vec<(f32, String, bool)> = (-12..=12)
                    .map(|st: i32| {
                        let label = if st % 3 == 0 { format!("{:+} st", st) } else { String::new() };
                        ((st + 12) as f32 / 24.0, label, st == 0)
                    })
                    .collect();
                draw_slider_ticks(ui, &pitch_response, &pitch_ticks);
                ui.add_space(20.0);

                const VOLUME_MIN_DB: f32 = -30.0;
                const VOLUME_MAX_DB: f32 = 12.0;
                ui.label("Volume");
                // The slider works in dB; playback uses the matching linear gain
                let vol = f32::from_bits(self.controls.volume.load(Ordering::Relaxed));
                let mut vol_db = 20.0 * vol.max(1e-6).log10();
                let vol_response = ui.add(
                    egui::Slider::new(&mut vol_db, VOLUME_MIN_DB..=VOLUME_MAX_DB)
                        .step_by(0.5)
                        .suffix(" dB"),
                );
                // Sliders only sense drags, so check for a double-click by hand
                let reset = vol_response.hovered()
                    && ui.input(|i| {
                        i.pointer
                            .button_double_clicked(egui::PointerButton::Primary)
                    });
                if reset {
                    vol_db = 0.0;
                }
                if vol_response.changed() || reset {
                    let gain = 10f32.powf(vol_db / 20.0);
                    self.controls.volume.store(gain.to_bits(), Ordering::Relaxed);
                }

                // Tick marks every 6 dB, longer at 0 dB
                let volume_ticks: Vec<(f32, String, bool)> =
                    (VOLUME_MIN_DB as i32..=VOLUME_MAX_DB as i32)
                        .step_by(6)
                        .map(|db| {
                            let t = (db as f32 - VOLUME_MIN_DB) / (VOLUME_MAX_DB - VOLUME_MIN_DB);
                            (t, format!("{:+}", db), db == 0)
                        })
                        .collect();
                draw_slider_ticks(ui, &vol_response, &volume_ticks);
                ui.add_space(20.0);

                ui.add_space(20.0);
                ui.horizontal(|ui| {
                    let is_p = self.controls.is_playing.load(Ordering::Relaxed);
                    if ui.button(if is_p { "Pause" } else { "Play" }).clicked() {
                        self.controls.is_playing.store(!is_p, Ordering::Relaxed);
                    }
                    if ui.button("(R)eset").clicked() {
                        self.controls
                            .speed
                            .store(1.0f32.to_bits(), Ordering::Relaxed);
                        self.controls
                            .pitch
                            .store(1.0f32.to_bits(), Ordering::Relaxed);
                        let _ = self.tx.send(ParamUpdate::Speed(1.0));
                        let _ = self.tx.send(ParamUpdate::Pitch(1.0));
                    }
                    ui.separator();
                    if ui.button("(C)lear Loop").clicked() {
                        self.controls.loop_start.store(0, Ordering::Relaxed);
                        self.controls
                            .loop_end
                            .store(total_samples, Ordering::Relaxed);
                    }
                    ui.separator();
                    let current_l_start = self.controls.loop_start.load(Ordering::Relaxed);
                    let current_l_end = self.controls.loop_end.load(Ordering::Relaxed);
                    if current_l_start > 0 || current_l_end < total_samples {
                        ui.label(
                            egui::RichText::new("LOOP ACTIVE")
                                .color(egui::Color32::GREEN)
                                .strong(),
                        );
                    } else {
                        ui.label("No Loop");
                    }
                });
            });
        });
        ctx.request_repaint();
    }
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let initial_path = args.get(1).map(PathBuf::from);
    eframe::run_native(
        "Reh",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([550.0, 480.0])
                .with_min_inner_size([300.0, 300.0]),
            ..Default::default()
        },
        Box::new(|cc| Ok(Box::new(PlayerApp::new(cc, initial_path)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_beat_detection_logic() {
        // Create a 1-second silent stereo buffer
        let sample_rate = 44100;
        let pcm = vec![0.0; sample_rate * 2];

        let (markers, bpm) = beats::detect_beats(&pcm, sample_rate as u32, 2);

        // Ensure it handles silence without crashing
        assert!(bpm >= 0.0);
        // Ensure markers are within bounds
        for &m in &markers {
            assert!(m < sample_rate);
        }
    }

    #[test]
    fn test_resample_keeps_duration_and_pitch() {
        let (from, to) = (44100u32, 48000u32);
        let pcm: Vec<f32> = (0..from as usize)
            .flat_map(|i| {
                let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / from as f32).sin();
                [s, s]
            })
            .collect();
        let out = resample(pcm, 2, from, to);
        let frames = out.len() / 2;
        assert!((frames as i64 - to as i64).abs() < 100, "frames {}", frames);
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        let rising = left.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        assert!((rising as i64 - 440).abs() <= 2, "cycles {}", rising);
    }
}
