//! Experimental 48 kHz stereo USB/IP loopback benchmark.
//! Adapted from usbip-audio's MIT-licensed uac2_probe example.
//! See LICENSE-upstream.txt. Use serve with 2x2#A,2x2#B,2x2#C,
//! then latency --endpoint "Probe 2x2#A" --amplitude 0.25.
//! Measures application submission to first captured marker read.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use usbip_audio::uac2::{Uac2Config, Uac2Device, Uac2Streams};
use usbip_audio::{usbip_exe, MonotonicClock, Server};

#[cfg(any(windows, test))]
mod independent;

const DEFAULT_RATE: u32 = 48000;

#[derive(Default)]
struct Stats {
    playback_frames: AtomicU64,
    /// per playback channel: largest sample, sign changes
    channels: Mutex<Vec<(i64, u64, bool)>>,
    capture_frames: AtomicU64,
    last_playback_frame: AtomicU64,
    playback_gaps: AtomicU64,
}

#[derive(Default)]
struct DirectMarker {
    submitted: Option<Instant>,
    arrived: Option<Duration>,
    wrong_frames: u64,
    monitoring: bool,
    monitored_frames: u64,
    near_silent_frames: u64,
    silent_run: u64,
    max_silent_run: u64,
    active_next_frame: Option<u64>,
    active_gaps: u64,
}

struct Probe {
    playback_channels: usize,
    capture_channels: usize,
    rate: u32,
    stats: Stats,
    fifo: Mutex<VecDeque<i32>>,
    direct_only: bool,
    stress: bool,
    tone_hz: f64,
    amplitude: f32,
    marker: Mutex<DirectMarker>,
}

impl Uac2Streams for Probe {
    fn playback(&self, frame: u64, samples: &[i32]) {
        // Timestamp at entry into our user-mode audio callback, before the FIFO
        // or any diagnostics. Both ends of the direct benchmark use this process's
        // monotonic clock. No virtual recording client is needed.
        if self.direct_only {
            let at = Instant::now();
            let mut matched = false;
            let mut wrong = 0u64;
            let tolerance = if self.stress { 0.030 } else { 0.07 };
            for pair in samples.chunks_exact(2) {
                let l = pair[0] as f32 / i32::MAX as f32;
                let r = pair[1] as f32 / i32::MAX as f32;
                if l > 0.10 && r < -0.10 {
                    if (l-self.amplitude).abs()<tolerance && (r+self.amplitude).abs()<tolerance { matched=true; }
                    else { wrong+=1; }
                }
            }
            if self.stress || matched || wrong != 0 {
                let mut marker = self.marker.lock().unwrap();
                if self.stress && marker.monitoring {
                    if marker.active_next_frame.is_some_and(|next| next != frame) {
                        marker.active_gaps += 1;
                    }
                    marker.active_next_frame = Some(frame + (samples.len()/2) as u64);
                    for pair in samples.chunks_exact(2) {
                        marker.monitored_frames += 1;
                        // A low-level sine has very short zero crossings. A long
                        // run of near-zero stereo samples indicates a possible dropout.
                        if (pair[0] as i64).abs() < 4_294_967 && (pair[1] as i64).abs() < 4_294_967 {
                            marker.near_silent_frames += 1;
                            marker.silent_run += 1;
                            marker.max_silent_run = marker.max_silent_run.max(marker.silent_run);
                        } else { marker.silent_run=0; }
                    }
                }
                marker.wrong_frames += wrong;
                if matched && marker.arrived.is_none() {
                    if let Some(t) = marker.submitted {
                        marker.arrived = at.checked_duration_since(t);
                    }
                }
            }
        } else {
            let mut fifo=self.fifo.lock().unwrap();
            for &sample in samples { if fifo.len()>=1920 { fifo.pop_front(); } fifo.push_back(sample); }
        }
        let frames = samples.len() / self.playback_channels;
        let last = self.stats.last_playback_frame.swap(frame + frames as u64, Ordering::Relaxed);
        if last != 0 && last != frame {
            self.stats.playback_gaps.fetch_add(1, Ordering::Relaxed);
        }
        self.stats.playback_frames.fetch_add(frames as u64, Ordering::Relaxed);
        let mut channels = self.stats.channels.lock().unwrap();
        channels.resize(self.playback_channels, (0, 0, false));
        for frame in samples.chunks(self.playback_channels) {
            for (stat, &s) in channels.iter_mut().zip(frame) {
                stat.0 = stat.0.max((s as i64).abs());
                let positive = s > 0;
                if positive != stat.2 && s != 0 {
                    stat.1 += 1;
                    stat.2 = positive;
                }
            }
        }
    }

    fn capture(&self, _frame: u64, samples: &mut [i32]) {
        let mut fifo=self.fifo.lock().unwrap(); for s in samples.iter_mut() { *s=fifo.pop_front().unwrap_or(0); }
        self.stats.capture_frames.fetch_add((samples.len() / self.capture_channels) as u64, Ordering::Relaxed);
    }
}

fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|s| s.as_str())
}

fn serve(args: &[String]) -> Result<(), String> {
    let compare_direct = args.iter().any(|a| a == "--compare-direct");
    let stress = compare_direct || args.iter().any(|a| a == "--stress-benchmark");
    let direct = stress || args.iter().any(|a| a == "--direct-benchmark");
    if direct && !cfg!(windows) { return Err("direct benchmark requires Windows".into()); }
    if direct && !args.iter().any(|a| a == "--attach") { return Err("direct benchmark requires --attach".into()); }
    let specs = arg(args, "--devices").unwrap_or("2x2");
    const THREE: &str = "2x2#A,2x2#B,2x2#C";
    const EIGHT: &str = "2x2#A,2x2#B,2x2#C,2x2#D,2x2#E,2x2#F,2x2#G,2x2#H";
    if direct && specs != (if compare_direct { "2x2#A" } else if stress { EIGHT } else { THREE }) {
        return Err("unexpected direct benchmark device list".into());
    }
    let seconds: u64 = arg(args, "--seconds").unwrap_or("60").parse().map_err(|_| "--seconds")?;
    let port: u16 = arg(args, "--port").unwrap_or("0").parse().map_err(|_| "--port")?;
    let stop_file = arg(args, "--stop-file").map(std::path::PathBuf::from);
    let server = Server::start(port, Arc::new(MonotonicClock::new())).map_err(|e| e.to_string())?;
    println!("USB/IP server on port {}", server.port());

    let mut devices = BTreeMap::new();
    for (index, spec) in specs.split(',').enumerate() {
        let (format, _) = spec.split_once('#').unwrap_or((spec, ""));
        let (channels, rate) = format.split_once('@').unwrap_or((format, ""));
        let rate: u32 = if rate.is_empty() { DEFAULT_RATE } else { rate.parse().map_err(|_| "rate")? };
        let (playback, capture) = channels.split_once('x').ok_or(format!("bad device {spec:?}"))?;
        let (playback, capture): (u16, u16) =
            (playback.parse().map_err(|_| "channels")?, capture.parse().map_err(|_| "channels")?);
        if playback!=2 || capture!=2 || rate!=48000 { return Err("benchmark requires stereo 48 kHz".into()); }
        let config = Uac2Config {
            vendor_id: 0x1209,
            product_id: 0x0001, // pid.codes test PID
            bcd_device: 0x0100,
            manufacturer: "usbip-audio".into(),
            product: format!("Probe {spec}"),
            serial: format!("probe-{spec}"),
            sample_rate: rate,
            playback_channels: playback,
            capture_channels: capture,
            playback_name: None,
            capture_name: None,
            capture_connector: false,
        };
        let probe = Arc::new(Probe {
            playback_channels: playback as usize,
            capture_channels: capture as usize,
            rate,
            stats: Default::default(),
            fifo: Mutex::new(VecDeque::with_capacity(1920)),
            direct_only: direct,
            stress,
            tone_hz: 300.0 + 70.0 * index as f64,
            amplitude: if stress { 0.18 + 0.075 * index as f32 } else { [0.25f32, 0.45, 0.65][index % 3] },
            marker: Mutex::new(DirectMarker::default()),
        });
        let device = Arc::new(Uac2Device::new(config, probe.clone())?);
        let busid = format!("1-{}", index + 1);
        server.add(&busid, device);
        devices.insert(spec.to_owned(), (busid, probe, None::<u32>));
    }

    let usbip = args.iter().any(|a| a == "--attach").then(|| usbip_exe::find().ok_or("usbip.exe not found"));
    let usbip = usbip.transpose()?;
    if let Some(usbip) = &usbip {
        for (spec, (busid, _, attached)) in devices.iter_mut() {
            let port = usbip_exe::attach(usbip, server.port(), busid)?;
            println!("attached {spec} ({busid}) to usbip port {port}");
            *attached = Some(port);
        }
    }
    println!("ready");

    let mut direct_failures: Vec<String> = vec![];
    if direct {
        #[cfg(windows)]
        {
            // Each worker initializes COM on its own thread; all workers and the
            // USB/IP callback still share the same Instant clock.
            let run = |phase: &str, selected: &[&str], goal: u32, mode: &'static str| {
                let phase = if stress { format!("{mode}-{phase}") } else { phase.to_owned() };
                println!("PHASE_START phase={phase} active_devices={} marker_goal={goal}", selected.len());
                let workers: Vec<_> = selected.iter().map(|spec| {
                    let name = format!("Probe {spec}");
                    let probe = devices.get(*spec).unwrap().1.clone();
                    let worker_phase=phase.clone();
                    std::thread::spawn(move || wasapi::direct_latency(&name, &probe, &worker_phase, goal, mode))
                }).collect();
                let mut failed = vec![];
                for worker in workers {
                    match worker.join() {
                        Ok(Ok(())) => {},
                        Ok(Err(e)) => failed.push(e),
                        Err(_) => failed.push("direct benchmark worker panicked".into()),
                    }
                }
                println!("PHASE_END phase={phase} failures={}",failed.len());
                failed
            };
            let all: Vec<&str> = specs.split(',').collect();
            if compare_direct {
                for mode in ["event10","event20"] {
                    direct_failures.extend(run("comparison", &all[..1], 60, mode));
                }
            } else if stress {
                // All profiles run on the same runner, using the same devices.
                // Keep the original strict continuity check for every phase.
                for mode in ["polling", "event10", "event20"] {
                    direct_failures.extend(run("single", &all[..1], 20, mode));
                    direct_failures.extend(run("concurrent", &all[..3], 20, mode));
                    direct_failures.extend(run("eight", &all, 20, mode));
                    direct_failures.extend(run("endurance", &all, 120, mode));
                }
            } else {
                direct_failures.extend(run("single", &all[..1], 20, "polling"));
                direct_failures.extend(run("concurrent", &all[..3], 20, "polling"));
            }
        }
    } else {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(seconds) && !stop_file.as_ref().is_some_and(|f| f.exists()) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    let mut failures = vec![];
    for (spec, (_, probe, attached)) in &devices {
        let stats = &probe.stats;
        let (playback, capture) =
            (stats.playback_frames.load(Ordering::Relaxed), stats.capture_frames.load(Ordering::Relaxed));
        let channels = stats.channels.lock().unwrap().clone();
        let silent: Vec<usize> =
            channels.iter().enumerate().filter(|(_, c)| c.0 < 1 << 20).map(|(i, _)| i + 1).collect();
        println!(
            "{spec}: playback {playback} frames ({} s), {} discontinuities, capture {capture} frames ({} s)",
            playback / probe.rate as u64,
            stats.playback_gaps.load(Ordering::Relaxed),
            capture / probe.rate as u64
        );
        for (i, (peak, crossings, _)) in channels.iter().enumerate() {
            let hz = *crossings as f64 / 2.0 / (playback.max(1) as f64 / probe.rate as f64);
            println!("  playback channel {}: peak {:.3}, ~{hz:.0} Hz", i + 1, *peak as f64 / i32::MAX as f64);
        }
        if probe.playback_channels > 0 && (channels.len() < probe.playback_channels || !silent.is_empty()) {
            failures
                .push(format!("{spec}: playback channels without audio: {silent:?} of {}", probe.playback_channels));
        }
        if !direct && probe.capture_channels > 0 && capture < probe.rate as u64 {
            failures.push(format!("{spec}: capture read for less than a second"));
        }
        if let (Some(usbip), Some(port)) = (&usbip, attached) {
            if let Err(e) = usbip_exe::detach(usbip, *port) {
                eprintln!("{e}");
            }
        }
    }
    if !direct_failures.is_empty() { return Err(direct_failures.join("\n")); }
    if (direct || args.iter().any(|a| a == "--expect")) && !failures.is_empty() {
        return Err(failures.join("\n"));
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    let exclusive = args.iter().any(|a| a == "--exclusive");
    let result = match args.first().map(|s| s.as_str()) {
        Some("serve") => serve(&args),
        #[cfg(windows)]
        Some("list") => wasapi::list(),
        #[cfg(windows)]
        Some("benchmark") => independent::run(&args[1..]),
        #[cfg(windows)]
        Some("compare-loopback") => wasapi::compare_loopback(arg(&args,"--render").unwrap_or_default(),arg(&args,"--capture").unwrap_or_default(),arg(&args,"--profile").unwrap_or("polling"),args.iter().any(|a|a=="--capture-render")),
        #[cfg(windows)]
        Some("latency") => wasapi::latency(arg(&args, "--endpoint").unwrap_or_default(), arg(&args,"--amplitude").unwrap_or("0.4").parse().unwrap_or(0.0), arg(&args,"--profile").unwrap_or("baseline")),
        #[cfg(windows)]
        Some("render-test") => wasapi::render_test(arg(&args, "--endpoint").unwrap_or_default(), exclusive),
        #[cfg(windows)]
        Some("capture-test") => wasapi::capture_test(arg(&args, "--endpoint").unwrap_or_default(), exclusive),
        _ => Err("usage: nmx_latency benchmark|serve|list|latency|compare-loopback|render-test|capture-test ...".into()),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod wasapi {
    use std::time::{Duration, Instant};
    use windows::core::{GUID, Interface};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::{
        eCapture, eRender, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioRenderClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
        DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};

    // Minimal Win32 bindings to avoid changing upstream Cargo dependencies.
    // These handles are used only on the benchmark's render worker.
    use std::ffi::c_void;
    pub(super) type RawHandle = *mut c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(attributes: *const c_void, manual_reset: i32, initial_state: i32, name: *const u16) -> RawHandle;
        fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(count: u32, handles: *const RawHandle, wait_all: i32, milliseconds: u32) -> u32;
        fn CloseHandle(handle: RawHandle) -> i32;
    }
    #[link(name = "avrt")]
    unsafe extern "system" {
        fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> RawHandle;
        fn AvRevertMmThreadCharacteristics(handle: RawHandle) -> i32;
    }
    pub(super) struct RenderEvent(pub(super) RawHandle);
    impl RenderEvent {
        pub(super) fn new() -> Result<Self,String> {
            let h=unsafe {CreateEventW(std::ptr::null(),0,0,std::ptr::null())};
            if h.is_null() {Err(format!("CreateEventW: {}",std::io::Error::last_os_error()))}
            else {Ok(Self(h))}
        }
        fn wait(&self) -> Result<bool,String> {
            match unsafe {WaitForSingleObject(self.0,100)} {
                0 => Ok(true),
                258 => Ok(false),
                _ => Err(format!("WaitForSingleObject: {}",std::io::Error::last_os_error())),
            }
        }
    }
    impl Drop for RenderEvent {
        fn drop(&mut self) {unsafe {CloseHandle(self.0);}}
    }
    pub(super) struct Mmcss(RawHandle);
    impl Mmcss {
        pub(super) fn audio() -> Result<Self,String> {
            let name: Vec<u16>="Audio".encode_utf16().chain(std::iter::once(0)).collect();
            let mut index=0u32;
            let h=unsafe {AvSetMmThreadCharacteristicsW(name.as_ptr(),&mut index)};
            if h.is_null() {Err(format!("MMCSS Audio: {}",std::io::Error::last_os_error()))}
            else {Ok(Self(h))}
        }
    }
    impl Drop for Mmcss {
        fn drop(&mut self) {unsafe {AvRevertMmThreadCharacteristics(self.0);}}
    }

    const FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    fn e(error: windows::core::Error) -> String {
        error.to_string()
    }

    fn at(call: &'static str) -> impl Fn(windows::core::Error) -> String {
        move |error| format!("{call}: {error}")
    }

    fn endpoints(flow: EDataFlow) -> Result<Vec<(String, IMMDevice)>, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(e)?;
        list_initialized_endpoints(flow)
    }

    pub(super) fn list_initialized_endpoints(flow: EDataFlow) -> Result<Vec<(String, IMMDevice)>, String> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(e)?;
        let collection = unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }.map_err(e)?;
        let mut found = vec![];
        for index in 0..unsafe { collection.GetCount() }.map_err(e)? {
            let device = unsafe { collection.Item(index) }.map_err(e)?;
            let store = unsafe { device.OpenPropertyStore(STGM_READ) }.map_err(e)?;
            let name = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.map_err(e)?.to_string();
            found.push((name, device));
        }
        Ok(found)
    }

    fn endpoint(flow: EDataFlow, name: &str) -> Result<(String, IMMDevice), String> {
        let all = endpoints(flow)?;
        let names: Vec<String> = all.iter().map(|(n, _)| n.clone()).collect();
        // "Speakers (Probe 2x2)": the device's whole name, not a prefix of another's (e.g. "Probe 2x2@44100")
        let matches = |n: &str| n == name || n.ends_with(&format!("({name})"));
        all.into_iter().find(|(n, _)| matches(n)).ok_or(format!("no endpoint of {name:?} in {names:?}"))
    }

    /// The shared-mode mix format: channels, and whether it is 32-bit float.
    fn mix_format(client: &IAudioClient) -> Result<(*mut WAVEFORMATEX, usize, bool), String> {
        let format = unsafe { client.GetMixFormat() }.map_err(e)?;
        let f = unsafe { format.read_unaligned() };
        let (tag, bits, channels) = (f.wFormatTag, f.wBitsPerSample, f.nChannels);
        let sub_format =
            unsafe { std::ptr::addr_of!((*(format as *const WAVEFORMATEXTENSIBLE)).SubFormat).read_unaligned() };
        let float = tag == 3 || (tag == 0xfffe && sub_format == FLOAT);
        if !float || bits != 32 {
            return Err(format!("mix format is not 32-bit float: tag {tag:#x}, {bits} bits"));
        }
        Ok((format, channels as usize, true))
    }

    pub fn list() -> Result<(), String> {
        for (flow, label) in [(eRender, "render"), (eCapture, "capture")] {
            for (name, device) in endpoints(flow)? {
                let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(e)?;
                let format = unsafe { client.GetMixFormat() }.map_err(e)?;
                let f = unsafe { format.read_unaligned() };
                let (channels, rate, bits) = (f.nChannels, f.nSamplesPerSec, f.wBitsPerSample);
                println!("{label}: {name}: {channels} channels, {rate} Hz, {bits} bits");
            }
        }
        Ok(())
    }

    const PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

    /// An initialised stream: shared mode in the mix format (32-bit float), or exclusive mode in the
    /// device's own format (24 bits in 32-bit integers).
    struct Stream {
        client: IAudioClient,
        channels: usize,
        rate: f64,
        exclusive: bool,
    }

    impl Stream {
        fn open(device: &IMMDevice, exclusive: bool) -> Result<Self, String> {
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(at("Activate"))?;
            let mix = unsafe { client.GetMixFormat() }.map_err(at("GetMixFormat"))?;
            let m = unsafe { mix.read_unaligned() };
            let (channels, rate) = (m.nChannels, m.nSamplesPerSec);
            if exclusive {
                let format = WAVEFORMATEXTENSIBLE {
                    Format: WAVEFORMATEX {
                        wFormatTag: 0xfffe,
                        nChannels: channels,
                        nSamplesPerSec: rate,
                        nAvgBytesPerSec: rate * 4 * channels as u32,
                        nBlockAlign: 4 * channels,
                        wBitsPerSample: 32,
                        cbSize: 22,
                    },
                    Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 24 },
                    dwChannelMask: if channels == 2 { 3 } else { 0 },
                    SubFormat: PCM,
                };
                let (mut default, mut minimum) = (0i64, 0i64);
                unsafe { client.GetDevicePeriod(Some(&mut default), Some(&mut minimum)) }
                    .map_err(at("GetDevicePeriod"))?;
                let format = &format as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX;
                unsafe { client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, 0, 1_000_000, default, format, None) }
                    .map_err(at("Initialize (exclusive)"))?;
            } else {
                mix_format(&client)?;
                unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix, None) }
                    .map_err(at("Initialize"))?;
            }
            Ok(Self { client, channels: channels as usize, rate: rate as f64, exclusive })
        }

        // Query the engine periods instead of assuming every device supports 1 ms.
        fn open_profile(device: &IMMDevice, profile: &str, direction: &str) -> Result<(Self, u32), String> {
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(at("Activate"))?;
            let mix = unsafe { client.GetMixFormat() }.map_err(at("GetMixFormat"))?;
            let m = unsafe { mix.read_unaligned() };
            let (channels, rate, bits, tag) = (m.nChannels, m.nSamplesPerSec, m.wBitsPerSample, m.wFormatTag);
            let float = tag == 3 || (tag == 0xfffe && unsafe {
                std::ptr::addr_of!((*(mix as *const WAVEFORMATEXTENSIBLE)).SubFormat).read_unaligned() == FLOAT
            });
            let result = (|| {
                if !float || bits != 32 || channels != 2 || rate != 48000 {
                    return Err("benchmark requires 48 kHz stereo float mix format".to_owned());
                }
                let client3: IAudioClient3 = client.cast().map_err(at("IAudioClient3"))?;
                let (mut default, mut fundamental, mut minimum, mut maximum) = (0u32, 0u32, 0u32, 0u32);
                unsafe { client3.GetSharedModeEnginePeriod(mix, &mut default, &mut fundamental, &mut minimum, &mut maximum) }
                    .map_err(at("GetSharedModeEnginePeriod"))?;
                if minimum == 0 || fundamental == 0 || default < minimum || default > maximum {
                    return Err("invalid engine period range".to_owned());
                }
                let event_mode=matches!(profile,"event10" | "event20");
                let requested = if profile == "baseline" || event_mode { default } else { minimum };
                if profile == "baseline" {
                    unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix, None) }
                        .map_err(at("Initialize baseline"))?;
                } else {
                    let flags=if event_mode { 0x0004_0000 } else { 0 };
                    unsafe { client3.InitializeSharedAudioStream(flags, requested, mix, None) }
                        .map_err(at("InitializeSharedAudioStream minimum"))?;
                }
                let capacity = unsafe { client.GetBufferSize() }.map_err(at("GetBufferSize"))?;
                println!("PERIOD profile={profile} direction={direction} default_frames={default} fundamental_frames={fundamental} min_frames={minimum} max_frames={maximum} requested_frames={requested} requested_ms={:.3} capacity_frames={capacity}",requested as f64/48.0);
                Ok(requested)
            })();
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(mix.cast())) };
            let period = result?;
            Ok((Self { client, channels: channels as usize, rate: rate as f64, exclusive: false }, period))
        }

        fn mode(&self) -> &'static str {
            if self.exclusive {
                "exclusive"
            } else {
                "shared"
            }
        }
    }

    // Application-observed latency: first marker submit to first captured marker read.
    // Includes WASAPI buffers, software FIFO and polling; not hardware-to-ear latency.
    pub fn latency(name: &str, amplitude: f32, profile: &str) -> Result<(), String> {
        if !matches!(profile, "baseline" | "shared-min" | "shared-min-tight") { return Err("invalid profile".into()); }
        if !(0.15..=0.75).contains(&amplitude) { return Err("invalid marker amplitude".into()); }
        let (_, out)=endpoint(eRender,name)?;
        let (_, input)=endpoint(eCapture,name)?;
        let (render_stream, render_period)=Stream::open_profile(&out,profile,"render")?;
        let (capture_stream, _capture_period)=Stream::open_profile(&input,profile,"capture")?;
        if render_stream.channels!=2 || capture_stream.channels!=2 || render_stream.rate!=48000.0 || capture_stream.rate!=48000.0 { return Err("unexpected mix format".into()); }
        let rc=&render_stream.client; let cc=&capture_stream.client;
        let render: IAudioRenderClient=unsafe {rc.GetService()}.map_err(at("render service"))?;
        let capture: IAudioCaptureClient=unsafe {cc.GetService()}.map_err(at("capture service"))?;
        let capacity=unsafe {rc.GetBufferSize()}.map_err(at("render capacity"))?;
        let target=if profile=="shared-min-tight" {render_period.clamp(48,480)} else {480};
        println!("QUEUE profile={profile} endpoint={name} target_frames={target} capacity_frames={capacity}");
        unsafe {cc.Start()}.map_err(at("capture start"))?;
        unsafe {rc.Start()}.map_err(at("render start"))?;
        let start=Instant::now();
        let mut due=Duration::from_secs(2);
        let mut sent: Option<Instant>=None;
        let mut samples=Vec::new(); let mut missing=0; let mut wrong=0u64; let mut flags_count=0u64;
        let mut count_sent=0;
        while start.elapsed()<Duration::from_secs(35) && (count_sent<20 || sent.is_some()) {
            loop {
                let mut data=std::ptr::null_mut(); let (mut count,mut flags)=(0u32,0u32);
                unsafe {capture.GetBuffer(&mut data,&mut count,&mut flags,None,None)}.map_err(at("capture buffer"))?;
                if count==0 {break;}
                if start.elapsed()>Duration::from_secs(2) && flags&1!=0 { flags_count+=1; }
                if flags&2==0 && !data.is_null() {
                    let values=unsafe {std::slice::from_raw_parts(data as *const f32,count as usize*2)};
                    let mut matched=false;
                    for stereo in values.chunks_exact(2) {
                        let (l,r)=(stereo[0],stereo[1]);
                        if l>0.10 && r< -0.10 {
                            if (l-amplitude).abs()<0.07 && (r+amplitude).abs()<0.07 {matched=true;}
                            else if start.elapsed()>Duration::from_secs(2) {wrong+=1;}
                        }
                    }
                    if matched {if let Some(t)=sent.take(){samples.push(t.elapsed().as_secs_f64()*1000.0);}}
                }
                unsafe {capture.ReleaseBuffer(count)}.map_err(at("capture release"))?;
            }
            if sent.is_some_and(|t|t.elapsed()>Duration::from_millis(450)) {sent=None;missing+=1;}
            let padding=unsafe {rc.GetCurrentPadding()}.map_err(at("padding"))?;
            // Keep at most 10 ms submitted where the endpoint permits it.
            let frames=(capacity.saturating_sub(padding)).min(target.saturating_sub(padding));
            if frames>0 {
                let marker=count_sent<20 && sent.is_none() && start.elapsed()>=due && frames>=48;
                let data=unsafe {render.GetBuffer(frames)}.map_err(at("render buffer"))?;
                let values=unsafe {std::slice::from_raw_parts_mut(data as *mut f32,frames as usize*2)};
                values.fill(0.0);
                if marker {for stereo in values.chunks_exact_mut(2).take(48){stereo[0]=amplitude;stereo[1]=-amplitude;}}
                if marker {sent=Some(Instant::now());count_sent+=1;due=start.elapsed()+Duration::from_millis(800);}
                unsafe {render.ReleaseBuffer(frames,0)}.map_err(at("render release"))?;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        unsafe {rc.Stop()}.map_err(at("render stop"))?;
        unsafe {cc.Stop()}.map_err(at("capture stop"))?;
        if sent.is_some(){missing+=1;}
        samples.sort_by(|a,b|a.total_cmp(b));
        let p=|q:f64| if samples.is_empty(){f64::NAN}else{samples[((samples.len()-1) as f64*q).ceil() as usize]};
        println!("RESULT profile={profile} endpoint={name} sent={count_sent} received={} missing={missing} wrong_marker_frames={wrong} discontinuities={flags_count} min_ms={:.3} median_ms={:.3} p95_ms={:.3} max_ms={:.3}",samples.len(),p(0.0),p(0.5),p(0.95),p(1.0));
        if samples.len()!=20 || missing!=0 || wrong!=0 {return Err("marker integrity failed".into());}
        Ok(())
    }

    // Identical shared WASAPI format and polling client for both full loopbacks.
    // Request explicit stereo float 48 kHz; the Windows engine may convert
    // from a device's default format. Report that format separately with list.
    fn comparison_stream(device: &IMMDevice, event: Option<&RenderEvent>, direction:&str, loopback:bool, minimum_period:bool) -> Result<IAudioClient,String> {
        let client: IAudioClient=unsafe {device.Activate(CLSCTX_ALL,None)}.map_err(at("compare Activate"))?;
        let format=WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {wFormatTag:0xfffe,nChannels:2,nSamplesPerSec:48000,nAvgBytesPerSec:384000,nBlockAlign:8,wBitsPerSample:32,cbSize:22},
            Samples:WAVEFORMATEXTENSIBLE_0{wValidBitsPerSample:32},dwChannelMask:3,SubFormat:FLOAT,
        };
        let ptr=&format as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX;
        if loopback {
            // Render-endpoint capture uses documented IAudioClient loopback.
            // Avoid unsupported IAudioClient3 loopback flags; log this distinct path.
            let flags=0x8802_0000 | if event.is_some(){0x0004_0000}else{0};
            unsafe {client.Initialize(AUDCLNT_SHAREMODE_SHARED,flags,0,0,ptr,None)}
                .map_err(at("render endpoint loopback Initialize"))?;
            if let Some(ev)=event{
                unsafe {client.SetEventHandle(windows::Win32::Foundation::HANDLE(ev.0))}
                    .map_err(at("render endpoint loopback SetEventHandle"))?;
            }
            println!("FAIR_CAPTURE_PATH render_endpoint_loopback=true api=IAudioClient");
        } else if let Some(ev)=event {
            // Require exactly the same 10 ms shared engine period on both
            // providers, rather than silently accepting a different period.
            let mix=unsafe {client.GetMixFormat()}.map_err(at("comparison mix format"))?;
            let result=(|| {
                let m=unsafe {mix.read_unaligned()};
                let (tag,bits,channels,rate)=(m.wFormatTag,m.wBitsPerSample,m.nChannels,m.nSamplesPerSec);
                let float=tag==3 || (tag==0xfffe && unsafe {
                    std::ptr::addr_of!((*(mix as *const WAVEFORMATEXTENSIBLE)).SubFormat).read_unaligned()==FLOAT
                });
                if !float || bits!=32 || channels!=2 || rate!=48000 {
                    return Err("event comparison requires native 48 kHz stereo float mix format".to_owned());
                }
                let c3:IAudioClient3=client.cast().map_err(at("comparison IAudioClient3"))?;
                let (mut default,mut fundamental,mut minimum,mut maximum)=(0u32,0u32,0u32,0u32);
                unsafe {c3.GetSharedModeEnginePeriod(mix,&mut default,&mut fundamental,&mut minimum,&mut maximum)}
                    .map_err(at("comparison GetSharedModeEnginePeriod"))?;
                let requested=if minimum_period{minimum}else{480};
                println!("FAIR_PERIOD direction={direction} default={default} fundamental={fundamental} min={minimum} max={maximum} requested={requested}");
                if fundamental==0 || requested==0 || minimum>requested || maximum<requested || requested%fundamental!=0 {
                    return Err("common 480-frame engine period unsupported".to_owned());
                }
                unsafe {c3.InitializeSharedAudioStream(0x0004_0000,requested,mix,None)}
                    .map_err(at("comparison InitializeSharedAudioStream"))?;
                unsafe {client.SetEventHandle(windows::Win32::Foundation::HANDLE(ev.0))}
                    .map_err(at("comparison SetEventHandle"))?;
                Ok(())
            })();
            unsafe {windows::Win32::System::Com::CoTaskMemFree(Some(mix.cast()))};
            result?;
        } else {
            // AUTOCONVERTPCM | SRC_DEFAULT_QUALITY, shared mode only.
            unsafe {client.Initialize(AUDCLNT_SHAREMODE_SHARED,0x8800_0000,1_000_000,0,ptr,None)}
                .map_err(at("comparison Initialize 48k stereo float"))?;
        }
        let capacity=unsafe {client.GetBufferSize()}.map_err(at("comparison capacity"))?;
        println!("FAIR_STREAM direction={direction} event={} capacity_frames={capacity}",event.is_some());
        Ok(client)
    }

    pub fn compare_loopback(render_name:&str,capture_name:&str,profile:&str,capture_render:bool)->Result<(),String> {
        if !matches!(profile,"polling"|"event10"|"event20"|"eventmin"){return Err("unknown comparison profile".into());}
        let event_mode=profile!="polling";
        let render_event=if event_mode {Some(RenderEvent::new()?)} else {None};
        let capture_event=if event_mode {Some(RenderEvent::new()?)} else {None};
        let (_,out)=endpoint(eRender,render_name)?;
        let (_,input)=if capture_render{endpoint(eRender,render_name)?}else{endpoint(eCapture,capture_name)?};
        // Start the low-period render stream first, then open the capture path.
        let rc=comparison_stream(&out,render_event.as_ref(),"render",false,profile=="eventmin")?;
        let cc=comparison_stream(&input,capture_event.as_ref(),"capture",capture_render,profile=="eventmin")?;
        let _mmcss=if event_mode {Some(Mmcss::audio()?)} else {None};
        let render:IAudioRenderClient=unsafe {rc.GetService()}.map_err(at("render service"))?;
        let capture:IAudioCaptureClient=unsafe {cc.GetService()}.map_err(at("capture service"))?;
        let cap=unsafe {rc.GetBufferSize()}.map_err(at("render capacity"))?;
        let target=if profile=="event20"{960u32}else{480u32};
        let requested_target=target;
        let target=super::independent::queue_target(cap,requested_target,profile!="eventmin")?;
        println!("FAIR_PROFILE profile={profile} requested_queue_frames={requested_target} queue_target_frames={target} capacity_frames={cap} mmcss={event_mode}");
        let mut frame=0u64;
        let amplitude=0.18f32;
        // Same prime for both loopback providers.
        let ptr=unsafe {render.GetBuffer(target)}.map_err(at("prime"))?;
        let values=unsafe {std::slice::from_raw_parts_mut(ptr as *mut f32,target as usize*2)};
        for stereo in values.chunks_exact_mut(2){
            let v=(frame as f64*300.0*std::f64::consts::TAU/48000.0).sin() as f32*0.055;
            stereo[0]=v;stereo[1]=v;frame+=1;
        }
        unsafe {render.ReleaseBuffer(target,0)}.map_err(at("prime release"))?;
        unsafe {cc.Start()}.map_err(at("capture start"))?;
        unsafe {rc.Start()}.map_err(at("render start"))?;
        let start=Instant::now();
        let mut due=Duration::from_secs(2);
        let mut sent:Option<Instant>=None;
        let mut measures=Vec::new();
        let (mut count_sent,mut missing,mut wrong,mut flags_count)=(0u64,0u64,0u64,0u64);
        let (mut monitored,mut silent_run,mut max_silent)=(0u64,0u64,0u64);
        let mut previous_marker=false;
        let mut event_timeouts=0u64;
        while start.elapsed()<Duration::from_secs(85) && (count_sent<60 || sent.is_some()) {
            loop {
                let mut data=std::ptr::null_mut();
                let (mut count,mut flags)=(0u32,0u32);
                unsafe {capture.GetBuffer(&mut data,&mut count,&mut flags,None,None)}.map_err(at("capture buffer"))?;
                if count==0 {break;}
                let read_time=Instant::now();
                let active=start.elapsed()>=Duration::from_secs(2);
                if active && flags&1!=0 {flags_count+=1;}
                if flags&2!=0 || data.is_null(){
                    previous_marker=false;
                    if active {monitored+=count as u64;silent_run+=count as u64;max_silent=max_silent.max(silent_run);}
                }else{
                    let values=unsafe {std::slice::from_raw_parts(data as *const f32,count as usize*2)};
                    for pair in values.chunks_exact(2){
                        let (l,r)=(pair[0],pair[1]);
                        let marker=(l-amplitude).abs()<0.03 && (r+amplitude).abs()<0.03;
                        if marker && !previous_marker {
                            if let Some(t)=sent {
                                if let Some(delay)=read_time.checked_duration_since(t){
                                    // A marker may occupy more than one capture packet.
                                    // Only the leading edge matches one pending submission.
                                    measures.push(delay.as_secs_f64()*1000.0);sent=None;
                                }
                            }
                        }
                        previous_marker=marker;
                        if active {
                            if l>0.10 && r< -0.10 && !marker {wrong+=1;}
                            monitored+=1;
                            if l.abs()<0.002 && r.abs()<0.002 {silent_run+=1;max_silent=max_silent.max(silent_run);}
                            else {silent_run=0;}
                        }
                    }
                }
                unsafe {capture.ReleaseBuffer(count)}.map_err(at("capture release"))?;
            }
            if sent.is_some_and(|t|t.elapsed()>Duration::from_millis(650)){sent=None;missing+=1;}
            let padding=unsafe {rc.GetCurrentPadding()}.map_err(at("padding"))?;
            let frames=cap.saturating_sub(padding).min(target.saturating_sub(padding));
            if frames>0 {
                let marker=count_sent<60 && sent.is_none() && start.elapsed()>=due && frames>=48;
                let ptr=unsafe {render.GetBuffer(frames)}.map_err(at("render buffer"))?;
                let values=unsafe {std::slice::from_raw_parts_mut(ptr as *mut f32,frames as usize*2)};
                for stereo in values.chunks_exact_mut(2){
                    let v=(frame as f64*300.0*std::f64::consts::TAU/48000.0).sin() as f32*0.055;
                    stereo[0]=v;stereo[1]=v;frame+=1;
                }
                if marker {
                    for stereo in values.chunks_exact_mut(2).take(48){stereo[0]=amplitude;stereo[1]=-amplitude;}
                    sent=Some(Instant::now());count_sent+=1;due=start.elapsed()+Duration::from_millis(800);
                }
                unsafe {render.ReleaseBuffer(frames,0)}.map_err(at("render release"))?;
            }
            if let (Some(re),Some(ce))=(&render_event,&capture_event){
                let handles=[re.0,ce.0];
                match unsafe {WaitForMultipleObjects(2,handles.as_ptr(),0,100)} {
                    0|1=>{},
                    258=>{event_timeouts+=1;},
                    _=>return Err(format!("comparison wait: {}",std::io::Error::last_os_error())),
                }
            }else{std::thread::sleep(Duration::from_millis(1));}
        }
        unsafe {rc.Stop()}.map_err(at("render stop"))?;
        unsafe {cc.Stop()}.map_err(at("capture stop"))?;
        if sent.is_some(){missing+=1;}
        measures.sort_by(|a,b|a.total_cmp(b));
        let p=|q:f64| if measures.is_empty(){f64::NAN}else{measures[((measures.len()-1) as f64*q).ceil() as usize]};
        println!("COMPARE_RESULT profile={profile} capture_render={capture_render} event_timeouts={event_timeouts} render={render_name:?} capture={capture_name:?} sent={count_sent} received={} missing={missing} wrong_marker_frames={wrong} capture_discontinuities={flags_count} monitored_seconds={:.3} max_near_silence_ms={:.3} min_ms={:.3} median_ms={:.3} p95_ms={:.3} max_ms={:.3}",measures.len(),monitored as f64/48000.0,max_silent as f64/48.0,p(0.0),p(0.5),p(0.95),p(1.0));
        if count_sent!=60 || measures.len()!=60 || missing!=0 || wrong!=0 || flags_count!=0 || monitored<45*48000 || max_silent>240 || event_timeouts!=0 {
            return Err("loopback comparison integrity or continuity failed".into());
        }
        Ok(())
    }

    // Same-process playback callback benchmark. No IAudioCaptureClient is
    // created here. This measures ingress only, not the physical output path.
    pub(super) fn direct_latency(name: &str, probe: &super::Probe, phase: &str, goal: u32, mode: &str) -> Result<(), String> {
        let event_mode=matches!(mode,"event10" | "event20");
        if !event_mode && mode!="polling" { return Err("invalid direct mode".into()); }
        let endurance=phase.ends_with("endurance");
        let mut found = None;
        for _ in 0..60 {
            if let Ok((_, device)) = endpoint(eRender,name) { found=Some(device); break; }
            std::thread::sleep(Duration::from_millis(500));
        }
        let device = found.ok_or_else(|| format!("{name}: render endpoint missing"))?;
        // Declare the event before the stream so it outlives the audio client.
        let event=if event_mode {Some(RenderEvent::new()?)} else {None};
        let profile=if event_mode {mode} else {"baseline"};
        let (stream, period) = Stream::open_profile(&device,profile,"render")?;
        if let Some(ev)=&event {
            unsafe {stream.client.SetEventHandle(windows::Win32::Foundation::HANDLE(ev.0))}
                .map_err(at("SetEventHandle"))?;
        }
        // MMCSS is required, not silently ignored, for the optimized profiles.
        let _mmcss=if event_mode {Some(Mmcss::audio()?)} else {None};
        if stream.channels!=2 || stream.rate!=48000.0 { return Err("unexpected mix format".into()); }
        let rc=&stream.client;
        let render: IAudioRenderClient=unsafe {rc.GetService()}.map_err(at("render service"))?;
        let capacity=unsafe {rc.GetBufferSize()}.map_err(at("render capacity"))?;
        let target=if mode=="event20" {960u32} else {480u32};
        if capacity<target {return Err(format!("{name}: queue target {target} exceeds capacity {capacity}"));}
        println!("SCHEDULER phase={phase} endpoint={name} mode={mode} event={event_mode} mmcss={event_mode} period_frames={period} queue_target_frames={target} capacity_frames={capacity}");
        *probe.marker.lock().unwrap() = super::DirectMarker::default();
        let gaps_before=probe.stats.playback_gaps.load(std::sync::atomic::Ordering::Relaxed);
        // Prime event-driven streams before starting. Priming is outside the
        // monitored window and does not contain a measurement marker.
        let mut tone_frame=0u64;
        if event_mode {
            let data=unsafe {render.GetBuffer(target)}.map_err(at("prime buffer"))?;
            let values=unsafe {std::slice::from_raw_parts_mut(data as *mut f32,target as usize*2)};
            if probe.stress {
                for stereo in values.chunks_exact_mut(2) {
                    let value=(tone_frame as f64 * probe.tone_hz * std::f64::consts::TAU / 48000.0).sin() as f32 * 0.055;
                    stereo[0]=value; stereo[1]=value; tone_frame+=1;
                }
            } else {values.fill(0.0);}
            unsafe {render.ReleaseBuffer(target,0)}.map_err(at("prime release"))?;
        }
        unsafe {rc.Start()}.map_err(at("render start"))?;
        let start=Instant::now();
        let mut due=Duration::from_secs(2);
        let interval=Duration::from_millis(if endurance {1000} else {800});
        let limit=Duration::from_secs(if endurance {150} else if goal>20 {85} else {35});
        let mut event_timeouts=0u64;
        let mut max_wake_gap=Duration::ZERO;
        let mut last_wake=Instant::now();
        let mut empty_padding=0u64;
        let mut measurements=Vec::new();
        let (mut count_sent,mut missing)=(0u32,0u32);
        loop {
            let now=Instant::now();
            if start.elapsed()>=Duration::from_secs(2) {
                max_wake_gap=max_wake_gap.max(now.duration_since(last_wake));
            }
            last_wake=now;
            let pending = {
                let mut state=probe.marker.lock().unwrap();
                if probe.stress && start.elapsed()>=Duration::from_secs(2) { state.monitoring=true; }
                if let Some(delay)=state.arrived.take() {
                    measurements.push(delay.as_secs_f64()*1000.0);
                    state.submitted=None;
                }
                if state.submitted.is_some_and(|t|t.elapsed()>Duration::from_millis(450)) {
                    state.submitted=None; missing+=1;
                }
                state.submitted.is_some()
            };
            if start.elapsed()>=limit || (count_sent>=goal && !pending) {break;}
            let padding=unsafe {rc.GetCurrentPadding()}.map_err(at("padding"))?;
            if start.elapsed()>=Duration::from_secs(2) && padding==0 {empty_padding+=1;}
            let frames=capacity.saturating_sub(padding).min(target.saturating_sub(padding));
            if frames>0 {
                let marker=count_sent<goal && !pending && start.elapsed()>=due && frames>=48;
                let data=unsafe {render.GetBuffer(frames)}.map_err(at("render buffer"))?;
                let values=unsafe {std::slice::from_raw_parts_mut(data as *mut f32,frames as usize*2)};
                if probe.stress {
                    for stereo in values.chunks_exact_mut(2) {
                        let value=(tone_frame as f64 * probe.tone_hz * std::f64::consts::TAU / 48000.0).sin() as f32 * 0.055;
                        stereo[0]=value; stereo[1]=value;
                        tone_frame+=1;
                    }
                } else { values.fill(0.0); }
                if marker {
                    for stereo in values.chunks_exact_mut(2).take(48) {
                        stereo[0]=probe.amplitude; stereo[1]=-probe.amplitude;
                    }
                    probe.marker.lock().unwrap().submitted=Some(Instant::now());
                    count_sent+=1;
                    due=start.elapsed()+interval;
                }
                unsafe {render.ReleaseBuffer(frames,0)}.map_err(at("render release"))?;
            }
            if let Some(ev)=&event {
                if !ev.wait()? {event_timeouts+=1;}
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let (wrong,monitored,silent,max_silent,active_gaps)={
            let mut state=probe.marker.lock().unwrap();
            state.monitoring=false;
            (state.wrong_frames,state.monitored_frames,state.near_silent_frames,state.max_silent_run,state.active_gaps)
        };
        unsafe {rc.Stop()}.map_err(at("render stop"))?;
        if probe.stress {
            println!("CONTINUITY phase={phase} endpoint={name} monitored_frames={monitored} monitored_seconds={:.3} near_silent_frames={silent} max_near_silence_ms={:.3} active_frame_gaps={active_gaps}",monitored as f64/48000.0,max_silent as f64/48.0);
        }
        println!("SCHEDULER_RESULT phase={phase} endpoint={name} event_timeouts={event_timeouts} max_worker_wake_gap_ms={:.3} zero_padding_observations={empty_padding}",max_wake_gap.as_secs_f64()*1000.0);
        let gaps=probe.stats.playback_gaps.load(std::sync::atomic::Ordering::Relaxed).saturating_sub(gaps_before);
        measurements.sort_by(|a,b|a.total_cmp(b));
        let p=|q:f64| if measurements.is_empty(){f64::NAN}else{measurements[((measurements.len()-1) as f64*q).ceil() as usize]};
        println!("DIRECT_RESULT phase={phase} endpoint={name} sent={count_sent} received={} missing={missing} wrong_marker_frames={wrong} playback_discontinuities={gaps} min_ms={:.3} median_ms={:.3} p95_ms={:.3} max_ms={:.3}",measurements.len(),p(0.0),p(0.5),p(0.95),p(1.0));
        if count_sent!=goal || measurements.len()!=goal as usize || missing!=0 || wrong!=0 {
            return Err(format!("{name}: direct marker integrity failed"));
        }
        // Keep continuity thresholds separate from marker correctness. A failed
        // continuity criterion still prints all measurements for diagnosis.
        if probe.stress && (monitored < (if endurance {110} else if goal>20 {45} else {14}) * 48000 || max_silent > 240 || active_gaps != 0) {
            return Err(format!("{name}: continuity criterion failed (coverage, >5 ms near-silence, or frame gap)"));
        }
        if event_timeouts!=0 {return Err(format!("{name}: {event_timeouts} audio event timeouts"));}
        Ok(())
    }

    pub fn render_test(name: &str, exclusive: bool) -> Result<(), String> {
        let (name, device) = endpoint(eRender, name)?;
        let stream = Stream::open(&device, exclusive)?;
        let (client, channels) = (&stream.client, stream.channels);
        let render: IAudioRenderClient = unsafe { client.GetService() }.map_err(at("GetService"))?;
        let buffer = unsafe { client.GetBufferSize() }.map_err(at("GetBufferSize"))?;
        unsafe { client.Start() }.map_err(at("Start"))?;
        let started = Instant::now();
        let mut frame = 0u64;
        while started.elapsed() < Duration::from_secs(4) {
            let available = buffer - unsafe { client.GetCurrentPadding() }.map_err(at("GetCurrentPadding"))?;
            if available > 0 {
                let data = unsafe { render.GetBuffer(available) }.map_err(at("GetBuffer"))?;
                for i in 0..available as usize {
                    let value = (frame as f64 * 440.0 * std::f64::consts::TAU / stream.rate).sin() * 0.5;
                    for ch in 0..channels {
                        let at = i * channels + ch;
                        unsafe {
                            if stream.exclusive {
                                *(data as *mut i32).add(at) = ((value * i32::MAX as f64) as i32) & !0xff;
                            } else {
                                *(data as *mut f32).add(at) = value as f32;
                            }
                        }
                    }
                    frame += 1;
                }
                unsafe { render.ReleaseBuffer(available, 0) }.map_err(at("ReleaseBuffer"))?;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        unsafe { client.Stop() }.map_err(at("Stop"))?;
        println!("rendered {frame} frames of 440 Hz to {name} ({channels} channels, {})", stream.mode());
        Ok(())
    }

    pub fn capture_test(name: &str, exclusive: bool) -> Result<(), String> {
        let (name, device) = endpoint(eCapture, name)?;
        let stream = Stream::open(&device, exclusive)?;
        let (client, channels, rate) = (&stream.client, stream.channels, stream.rate);
        let capture: IAudioCaptureClient = unsafe { client.GetService() }.map_err(at("GetService"))?;
        unsafe { client.Start() }.map_err(at("Start"))?;
        // per channel: sum of squares, sign changes, last sign
        let mut stats = vec![(0f64, 0u64, false); channels];
        let mut frames = 0u64;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(3) {
            loop {
                let mut data = std::ptr::null_mut();
                let (mut count, mut flags) = (0u32, 0u32);
                unsafe { capture.GetBuffer(&mut data, &mut count, &mut flags, None, None) }.map_err(at("GetBuffer"))?;
                if count == 0 {
                    break;
                }
                // skip the first half second: the stream starting up
                if started.elapsed() > Duration::from_millis(500) {
                    for i in 0..count as usize * channels {
                        let s = unsafe {
                            if stream.exclusive {
                                *(data as *const i32).add(i) as f64 / i32::MAX as f64
                            } else {
                                *(data as *const f32).add(i) as f64
                            }
                        };
                        let stat = &mut stats[i % channels];
                        stat.0 += s * s;
                        let positive = s > 0.0;
                        if positive != stat.2 && s != 0.0 {
                            stat.1 += 1;
                            stat.2 = positive;
                        }
                    }
                    frames += count as u64;
                }
                unsafe { capture.ReleaseBuffer(count) }.map_err(at("ReleaseBuffer"))?;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        unsafe { client.Stop() }.map_err(at("Stop"))?;
        println!("captured {frames} frames from {name} ({channels} channels, {})", stream.mode());
        if frames < rate as u64 {
            return Err(format!("captured only {frames} frames"));
        }
        let mut bad = vec![];
        for (i, (squares, crossings, _)) in stats.iter().enumerate() {
            let rms = (squares / frames as f64).sqrt();
            let hz = *crossings as f64 / 2.0 / (frames as f64 / rate);
            if i < 2 || i + 1 == channels {
                println!("  channel {}: rms {rms:.3}, ~{hz:.0} Hz", i + 1);
            }
            if rms < 0.05 || (hz - 1000.0).abs() > 50.0 {
                bad.push(i + 1);
            }
        }
        if !bad.is_empty() {
            return Err(format!("channels without the 1 kHz test signal: {bad:?}"));
        }
        Ok(())
    }
}
