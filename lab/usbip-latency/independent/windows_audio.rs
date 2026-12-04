use super::process_loopback;
use super::report::{self, Packet, Recording, Schedule, Submission};
use super::signal::{Code, Generator, BLOCK, RATE};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use usbip_audio::uac2::{Uac2Config, Uac2Device, Uac2Streams};
use usbip_audio::{usbip_exe, MonotonicClock, Server};
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::{
    eCapture, eMultimedia, eRender, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClient3,
    IAudioClock, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

const EVENT_CALLBACK: u32 = 0x0004_0000;
const LOOPBACK: u32 = 0x0002_0000;
const AUTOCONVERT_PCM: u32 = 0x8000_0000;
const SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
const FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        attributes: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn WaitForMultipleObjects(
        count: u32,
        handles: *const HANDLE,
        wait_all: i32,
        timeout_ms: u32,
    ) -> u32;
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

#[link(name = "avrt")]
unsafe extern "system" {
    fn AvSetMmThreadCharacteristicsW(task: *const u16, index: *mut u32) -> *mut c_void;
    fn AvRevertMmThreadCharacteristics(handle: *mut c_void) -> i32;
}

fn at(call: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |error| format!("{call}: {error}")
}

struct Com;
impl Com {
    fn new() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(at("CoInitializeEx"))?;
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Event(NonNull<c_void>);
impl Event {
    fn new() -> Result<Self, String> {
        let handle = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(|| format!("CreateEventW: {}", std::io::Error::last_os_error()))
    }
    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_ptr())
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0.as_ptr()) };
    }
}

struct Mmcss(NonNull<c_void>);
impl Mmcss {
    fn new() -> Result<Self, String> {
        let name = [
            b'A' as u16,
            b'u' as u16,
            b'd' as u16,
            b'i' as u16,
            b'o' as u16,
            0,
        ];
        let handle = unsafe { AvSetMmThreadCharacteristicsW(name.as_ptr(), &mut 0) };
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(|| format!("MMCSS Audio: {}", std::io::Error::last_os_error()))
    }
}
impl Drop for Mmcss {
    fn drop(&mut self) {
        unsafe { AvRevertMmThreadCharacteristics(self.0.as_ptr()) };
    }
}

#[derive(Clone, Copy)]
struct Qpc(i64);
impl Qpc {
    fn new() -> Result<Self, String> {
        let mut frequency = 0;
        if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 || frequency <= 0 {
            return Err("QueryPerformanceFrequency failed".into());
        }
        Ok(Self(frequency))
    }
    fn now(self) -> u64 {
        // QPC is always available on supported Windows versions.
        let mut ticks = 0;
        unsafe { QueryPerformanceCounter(&mut ticks) };
        (i128::from(ticks) * 10_000_000 / i128::from(self.0)) as u64
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Provider {
    Vb,
    Usb,
    System,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Route {
    Full,
    EndpointLoopback,
    ProcessLoopback,
    UsbDirect,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Profile {
    Polling,
    Event10,
    Event20,
    EventMin,
}
impl Profile {
    fn event(self) -> bool {
        self != Self::Polling
    }
    fn target(self) -> u32 {
        if self == Self::Event20 {
            960
        } else {
            480
        }
    }
}

struct Options<'a> {
    provider: Provider,
    route: Route,
    profile: Profile,
    render: &'a str,
    capture: &'a str,
    output: PathBuf,
    matched: bool,
    queue: u32,
    seed: u64,
    schedule: Schedule,
    seconds: u64,
    save_pcm: bool,
    min_separation: f64,
}

impl<'a> Options<'a> {
    fn parse(args: &'a [String]) -> Result<Self, String> {
        let mut args = args.iter().map(String::as_str);
        let mut values = BTreeMap::new();
        let mut save_pcm = false;
        while let Some(key) = args.next() {
            if key == "--save-pcm" && !save_pcm {
                save_pcm = true;
                continue;
            }
            if !matches!(
                key,
                "--provider"
                    | "--route"
                    | "--profile"
                    | "--render"
                    | "--capture"
                    | "--out"
                    | "--queue-policy"
                    | "--queue-frames"
                    | "--seed"
                    | "--markers"
                    | "--interval-ms"
                    | "--warmup-ms"
                    | "--max-delay-ms"
                    | "--min-separation-db"
            ) {
                return Err(format!("unknown benchmark option {key}"));
            }
            let value = args
                .next()
                .filter(|value| !value.starts_with("--"))
                .ok_or_else(|| format!("value required for {key}"))?;
            if values.insert(key, value).is_some() {
                return Err(format!("duplicate benchmark option {key}"));
            }
        }
        let get = |key, default| values.get(key).copied().unwrap_or(default);
        let int = |key, default, min, max| -> Result<u32, String> {
            get(key, default)
                .parse::<u32>()
                .ok()
                .filter(|n| (*n >= min) && (*n <= max))
                .ok_or_else(|| format!("{key} must be between {min} and {max}"))
        };
        let provider = match get("--provider", "system") {
            "vb" => Provider::Vb,
            "usb" => Provider::Usb,
            "system" => Provider::System,
            _ => return Err("--provider must be vb, usb or system".into()),
        };
        let route = match get("--route", "process-loopback") {
            "full" => Route::Full,
            "endpoint-loopback" => Route::EndpointLoopback,
            "process-loopback" => Route::ProcessLoopback,
            "usb-direct" => Route::UsbDirect,
            _ => {
                return Err(
                    "--route must be full, endpoint-loopback, process-loopback or usb-direct"
                        .into(),
                )
            }
        };
        if (route == Route::UsbDirect && provider != Provider::Usb)
            || (route == Route::Full && provider == Provider::System)
        {
            return Err(
                "usb-direct requires --provider usb and full requires --provider usb or vb".into(),
            );
        }
        let profile = match get("--profile", "polling") {
            "polling" => Profile::Polling,
            "event10" => Profile::Event10,
            "event20" => Profile::Event20,
            "eventmin" => Profile::EventMin,
            _ => return Err("--profile must be polling, event10, event20 or eventmin".into()),
        };
        let (render, capture) = match provider {
            Provider::Vb => (
                "CABLE Input (VB-Audio Virtual Cable)",
                "CABLE Output (VB-Audio Virtual Cable)",
            ),
            Provider::Usb => ("Probe 2x2#Independent", "Probe 2x2#Independent"),
            Provider::System => ("default", ""),
        };
        let matched = match get(
            "--queue-policy",
            if profile == Profile::EventMin {
                "adaptive"
            } else {
                "matched"
            },
        ) {
            "matched" => true,
            "adaptive" => false,
            _ => return Err("--queue-policy must be matched or adaptive".into()),
        };
        let queue = if values.contains_key("--queue-frames") {
            int("--queue-frames", "", 1, 9600)?
        } else {
            profile.target()
        };
        let blocks = |ms: u32| (ms * (RATE / 1000)).div_ceil(BLOCK as u32);
        let first = blocks(int("--warmup-ms", "1200", 400, 30_000)?);
        let stride = blocks(int("--interval-ms", "250", 40, 30_000)?);
        let count = int("--markers", "32", 1, 100_000)?;
        let last = first + stride * (count - 1);
        let max_delay_ms = int("--max-delay-ms", "650", 50, 5000)?;
        let seconds = (u64::from(last + 1) * BLOCK as u64).div_ceil(u64::from(RATE))
            + u64::from(max_delay_ms).div_ceil(1000)
            + 10;
        if seconds > 3615 {
            return Err("benchmark input may schedule at most one hour of signal".into());
        }
        let seed = get("--seed", "42")
            .parse()
            .map_err(|_| "--seed must be an unsigned integer")?;
        let min_separation = int("--min-separation-db", "35", 0, 120)?;
        Ok(Self {
            provider,
            route,
            profile,
            render: get("--render", render),
            capture: get("--capture", capture),
            output: PathBuf::from(values.get("--out").ok_or("benchmark requires --out")?),
            matched,
            queue,
            seed,
            schedule: Schedule {
                first,
                last,
                stride,
                max_delay_ms,
            },
            seconds,
            save_pcm,
            min_separation: f64::from(min_separation),
        })
    }
}

struct UsbState {
    fifo: VecDeque<i32>,
    overrun: u64,
    underrun: u64,
    recording: Option<Recording>,
}

struct UsbProbe {
    clock: Qpc,
    direct: bool,
    state: Mutex<UsbState>,
}

impl Uac2Streams for UsbProbe {
    fn playback(&self, frame: u64, samples: &[i32]) {
        let consumer_qpc = self.clock.now();
        let mut state = self.state.lock().unwrap();
        if self.direct {
            if let Some(recording) = &mut state.recording {
                let packet = Packet {
                    start: 0,
                    frames: samples.len() / 2,
                    position: frame,
                    sample_qpc: None,
                    consumer_qpc,
                    flags: 0,
                };
                recording.push(
                    packet,
                    samples
                        .chunks_exact(2)
                        .map(|p| [p[0] as f32 / 2147483648.0, p[1] as f32 / 2147483648.0]),
                );
            }
        } else {
            for &sample in samples {
                if state.fifo.len() == 1920 {
                    state.fifo.pop_front();
                    state.overrun += 1;
                }
                state.fifo.push_back(sample);
            }
        }
    }

    fn capture(&self, _: u64, samples: &mut [i32]) {
        let mut state = self.state.lock().unwrap();
        for sample in samples {
            *sample = state.fifo.pop_front().unwrap_or_else(|| {
                state.underrun += 1;
                0
            });
        }
    }
}

struct AttachedUsb {
    _server: Server,
    executable: PathBuf,
    port: u32,
    probe: Arc<UsbProbe>,
}

impl AttachedUsb {
    fn attach(clock: Qpc, direct: bool) -> Result<Self, String> {
        let executable = usbip_exe::find()
            .ok_or("usbip.exe unavailable (install signed USB/IP driver first)")?;
        let server =
            Server::start(0, Arc::new(MonotonicClock::new())).map_err(|e| e.to_string())?;
        let probe = Arc::new(UsbProbe {
            clock,
            direct,
            state: Mutex::new(UsbState {
                fifo: VecDeque::with_capacity(1920),
                overrun: 0,
                underrun: 0,
                recording: None,
            }),
        });
        let config = Uac2Config {
            vendor_id: 0x1209,
            product_id: 0x0001,
            bcd_device: 0x0100,
            manufacturer: "usbip-audio".into(),
            product: "Probe 2x2#Independent".into(),
            serial: "nmx-independent".into(),
            sample_rate: RATE,
            playback_channels: 2,
            capture_channels: 2,
            playback_name: None,
            capture_name: None,
            capture_connector: false,
        };
        server.add("1-1", Arc::new(Uac2Device::new(config, probe.clone())?));
        let port = usbip_exe::attach(&executable, server.port(), "1-1")?;
        println!("USB_ATTACH server_port={} usbip_port={port}", server.port());
        Ok(Self {
            _server: server,
            executable,
            port,
            probe,
        })
    }
}
impl Drop for AttachedUsb {
    fn drop(&mut self) {
        if let Err(error) = usbip_exe::detach(&self.executable, self.port) {
            eprintln!("USB detach failed: {error}");
        }
    }
}

fn endpoint(flow: EDataFlow, name: &str, wait: bool) -> Result<IMMDevice, String> {
    if name == "default" {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(at("MMDeviceEnumerator"))?;
        return unsafe { enumerator.GetDefaultAudioEndpoint(flow, eMultimedia) }
            .map_err(at("default audio endpoint"));
    }
    let deadline = Instant::now()
        + if wait {
            Duration::from_secs(30)
        } else {
            Duration::ZERO
        };
    let suffix = format!("({name})");
    loop {
        let all = crate::wasapi::list_initialized_endpoints(flow)?;
        let mut matching = all
            .iter()
            .filter(|(candidate, _)| candidate == name || candidate.ends_with(&suffix));
        if let Some((_, device)) = matching.next() {
            if matching.next().is_some() {
                return Err(format!(
                    "ambiguous endpoint {name:?}; pass the full friendly name"
                ));
            }
            return Ok(device.clone());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "endpoint {name:?} unavailable; found: {:?}",
                all.iter().map(|(n, _)| n).collect::<Vec<_>>()
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

struct Format(*mut WAVEFORMATEX);
impl Format {
    fn description(&self) -> String {
        let w = unsafe { self.0.read_unaligned() };
        let (tag, bits, channels, hz) = (
            w.wFormatTag,
            w.wBitsPerSample,
            w.nChannels,
            w.nSamplesPerSec,
        );
        format!("{hz}Hz/{channels}ch/{bits}bit/tag-{tag}")
    }
    fn native_stereo_float(&self) -> bool {
        let w = unsafe { self.0.read_unaligned() };
        let float = w.wFormatTag == 3
            || (w.wFormatTag == 0xfffe
                && w.cbSize >= 22
                && unsafe {
                    ptr::addr_of!((*self.0.cast::<WAVEFORMATEXTENSIBLE>()).SubFormat)
                        .read_unaligned()
                } == FLOAT);
        float
            && w.nSamplesPerSec == RATE
            && w.nChannels == 2
            && w.wBitsPerSample == 32
            && w.nBlockAlign == 8
    }
}
impl Drop for Format {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

#[derive(Clone, Copy)]
enum Encoding {
    Float,
    Pcm16,
}
impl Encoding {
    fn format(self) -> WAVEFORMATEX {
        let (tag, bits) = match self {
            Self::Float => (3, 32),
            Self::Pcm16 => (1, 16),
        };
        let block_align = 2 * bits / 8;
        WAVEFORMATEX {
            wFormatTag: tag,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * u32::from(block_align),
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: 0,
        }
    }
}

struct Stream {
    client: IAudioClient,
    event: Option<Event>,
    capacity: u32,
    encoding: Encoding,
    started: bool,
}

impl Stream {
    fn open(
        direction: &str,
        device: Option<&IMMDevice>,
        route: Option<Route>,
        profile: Profile,
    ) -> Result<Self, String> {
        let process_capture = route == Some(Route::ProcessLoopback);
        let endpoint_loopback = route == Some(Route::EndpointLoopback);
        let loopback = process_capture || endpoint_loopback;
        let client: IAudioClient = if process_capture {
            process_loopback::activate(std::process::id())?
        } else {
            let device = device.ok_or("audio endpoint required")?;
            let id = unsafe { device.GetId() }.map_err(at("endpoint ID"))?;
            let name = unsafe { id.to_string() };
            unsafe { CoTaskMemFree(Some(id.0.cast())) };
            println!(
                "ENDPOINT direction={direction} id={}",
                name.map_err(|e| e.to_string())?
            );
            unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(at("endpoint Activate IAudioClient"))?
        };
        let event = if profile.event() {
            Some(Event::new()?)
        } else {
            None
        };
        let event_flags = if event.is_some() { EVENT_CALLBACK } else { 0 };
        let encoding = if process_capture {
            Encoding::Pcm16
        } else {
            Encoding::Float
        };
        let format = encoding.format();
        if event.is_some() && !loopback {
            let mix = Format(unsafe { client.GetMixFormat() }.map_err(at("GetMixFormat"))?);
            println!("MIX direction={direction} native={}", mix.description());
            if !mix.native_stereo_float() {
                return Err(format!("profile unavailable: {direction} mix must be native 48 kHz stereo float for IAudioClient3"));
            }
            let client3: IAudioClient3 = client.cast().map_err(at("IAudioClient3"))?;
            let (mut default, mut fundamental, mut minimum, mut maximum) = (0, 0, 0, 0);
            unsafe {
                client3.GetSharedModeEnginePeriod(
                    mix.0,
                    &mut default,
                    &mut fundamental,
                    &mut minimum,
                    &mut maximum,
                )
            }
            .map_err(at("GetSharedModeEnginePeriod"))?;
            let requested = if profile == Profile::EventMin {
                minimum
            } else {
                480
            };
            println!("PERIOD_CAPS direction={direction} default={default} fundamental={fundamental} min={minimum} max={maximum} requested={requested}");
            if fundamental == 0
                || requested == 0
                || !(minimum..=maximum).contains(&requested)
                || requested % fundamental != 0
            {
                return Err(format!(
                    "profile unavailable: {direction} does not support {requested} engine frames"
                ));
            }
            unsafe { client3.InitializeSharedAudioStream(event_flags, requested, mix.0, None) }
                .map_err(at("InitializeSharedAudioStream (period may be locked)"))?;
        } else {
            if !process_capture {
                let mix = Format(unsafe { client.GetMixFormat() }.map_err(at("GetMixFormat"))?);
                println!("MIX direction={direction} native={}", mix.description());
            }
            let flags = event_flags
                | AUTOCONVERT_PCM
                | SRC_DEFAULT_QUALITY
                | if loopback { LOOPBACK } else { 0 };
            // Microsoft process and render-loopback samples use the engine-owned buffer.
            let duration = if loopback { 0 } else { 1_000_000 };
            unsafe {
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, duration, 0, &format, None)
            }
            .map_err(at("shared IAudioClient Initialize"))?;
        }
        if let Some(event) = &event {
            unsafe { client.SetEventHandle(event.handle()) }.map_err(at("SetEventHandle"))?;
        }
        let capacity = unsafe { client.GetBufferSize() }.map_err(at("GetBufferSize"))?;
        let bits = format.wBitsPerSample;
        println!("STREAM direction={direction} capacity_frames={capacity} requested_format={RATE}Hz/2ch/{bits}bit event={} process_loopback={process_capture}", event.is_some());
        Ok(Self {
            client,
            event,
            capacity,
            encoding,
            started: false,
        })
    }

    fn active_period(&self, direction: &str) -> Option<u32> {
        let active = self.client.cast::<IAudioClient3>().and_then(|client| {
            let (mut format, mut period) = (ptr::null_mut(), 0);
            unsafe { client.GetCurrentSharedModeEnginePeriod(&mut format, &mut period) }?;
            Ok((Format(format), period))
        });
        match active {
            Ok((format, period)) if !format.0.is_null() && period > 0 => {
                println!(
                    "ACTIVE_PERIOD direction={direction} frames={period} format={}",
                    format.description()
                );
                Some(period)
            }
            Ok(_) => {
                println!("ACTIVE_PERIOD direction={direction} frames=unavailable");
                None
            }
            Err(error) => {
                println!("ACTIVE_PERIOD direction={direction} frames=unavailable reason={error:?}");
                None
            }
        }
    }

    fn start(&mut self) -> Result<(), String> {
        unsafe { self.client.Start() }.map_err(at("Start"))?;
        self.started = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), String> {
        if self.started {
            unsafe { self.client.Stop() }.map_err(at("Stop"))?;
            self.started = false;
        }
        Ok(())
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn render_frames(
    render: &IAudioRenderClient,
    clock: Qpc,
    generator: &mut Generator,
    frames: u32,
    padding: u32,
) -> Result<Submission, String> {
    let frame = generator.frame;
    let data = unsafe { render.GetBuffer(frames) }.map_err(at("render GetBuffer"))?;
    if data.is_null() {
        let _ = unsafe { render.ReleaseBuffer(0, 0) };
        return Err("render returned a null buffer for nonzero frame count".into());
    }
    generator
        .fill(unsafe { std::slice::from_raw_parts_mut(data.cast::<[f32; 2]>(), frames as usize) });
    let before = clock.now();
    unsafe { render.ReleaseBuffer(frames, 0) }.map_err(at("render ReleaseBuffer"))?;
    Ok(Submission {
        frame,
        frames,
        padding,
        before,
        after: clock.now(),
    })
}

fn drain(
    capture: &IAudioCaptureClient,
    format: Encoding,
    clock: Qpc,
    recording: &mut Recording,
) -> Result<(), String> {
    while unsafe { capture.GetNextPacketSize() }.map_err(at("capture GetNextPacketSize"))? != 0 {
        let (mut data, mut frames, mut flags, mut position, mut qpc) =
            (ptr::null_mut(), 0, 0, 0, 0);
        unsafe {
            capture.GetBuffer(
                &mut data,
                &mut frames,
                &mut flags,
                Some(&mut position),
                Some(&mut qpc),
            )
        }
        .map_err(at("capture GetBuffer"))?;
        let consumer_qpc = clock.now();
        if frames == 0 {
            break;
        }
        if qpc == 0 {
            flags |= report::BAD_TIMESTAMP;
        }
        if data.is_null() && flags & report::SILENT == 0 {
            flags |= report::NULL_DATA;
        }
        let packet = Packet {
            start: 0,
            frames: frames as usize,
            position,
            sample_qpc: Some(qpc),
            consumer_qpc,
            flags,
        };
        if flags & (report::SILENT | report::NULL_DATA) != 0 {
            recording.push(packet, std::iter::repeat_n([0.0; 2], frames as usize));
        } else {
            match format {
                Encoding::Float => {
                    let samples = unsafe {
                        std::slice::from_raw_parts(data.cast::<[f32; 2]>(), frames as usize)
                    };
                    recording.push(packet, samples.iter().copied());
                }
                Encoding::Pcm16 => {
                    let samples = unsafe {
                        std::slice::from_raw_parts(data.cast::<[i16; 2]>(), frames as usize)
                    };
                    recording.push(
                        packet,
                        samples
                            .iter()
                            .map(|p| [f32::from(p[0]) / 32768.0, f32::from(p[1]) / 32768.0]),
                    );
                }
            }
        }
        unsafe { capture.ReleaseBuffer(frames) }.map_err(at("capture ReleaseBuffer"))?;
    }
    Ok(())
}

pub(crate) fn run(args: &[String]) -> Result<(), String> {
    let opts = Options::parse(args)?;
    fs::create_dir_all(&opts.output).map_err(|e| format!("output directory: {e}"))?;
    println!(
        "BENCHMARK provider={:?} route={:?} profile={:?} queue_policy={} seed={} marker_first={} marker_last={} marker_stride={} max_delay_ms={} min_separation_db={} pid={}",
        opts.provider, opts.route, opts.profile, if opts.matched { "matched" } else { "adaptive" },
        opts.seed, opts.schedule.first, opts.schedule.last, opts.schedule.stride, opts.schedule.max_delay_ms,
        opts.min_separation, std::process::id()
    );
    let _com = Com::new()?;
    let clock = Qpc::new()?;
    let usb = (opts.provider == Provider::Usb)
        .then(|| AttachedUsb::attach(clock, opts.route == Route::UsbDirect))
        .transpose()?;
    let render_device = endpoint(eRender, opts.render, opts.provider != Provider::System)?;
    let input = match opts.route {
        Route::Full => Some(endpoint(eCapture, opts.capture, true)?),
        Route::EndpointLoopback => Some(render_device.clone()),
        _ => None,
    };
    let mut render_stream = Stream::open("render", Some(&render_device), None, opts.profile)
        .map_err(|error| format!("render setup: {error}"))?;
    let mut capture_stream = if opts.route == Route::UsbDirect {
        None
    } else {
        Some(
            Stream::open("capture", input.as_ref(), Some(opts.route), opts.profile)
                .map_err(|error| format!("capture setup: {error}"))?,
        )
    };
    let queue = super::queue_target(render_stream.capacity, opts.queue, opts.matched)?;
    println!(
        "QUEUE requested={} effective={queue} capacity={} capped={}",
        opts.queue,
        render_stream.capacity,
        queue != opts.queue
    );

    let render: IAudioRenderClient =
        unsafe { render_stream.client.GetService() }.map_err(at("IAudioRenderClient"))?;
    let render_clock: Option<IAudioClock> = unsafe { render_stream.client.GetService() }.ok();
    let frequency = render_clock
        .as_ref()
        .and_then(|c| unsafe { c.GetFrequency() }.ok())
        .unwrap_or(0);
    let mut clock_samples = Vec::with_capacity(opts.seconds as usize * 20);
    let capture = capture_stream
        .as_ref()
        .map(|s| {
            unsafe { s.client.GetService::<IAudioCaptureClient>() }
                .map_err(at("IAudioCaptureClient"))
        })
        .transpose()?;

    let mut recording = Some(Recording::new(opts.seconds as usize * RATE as usize)?);
    let usb_direct = usb.as_ref().filter(|_| opts.route == Route::UsbDirect);
    if let Some(usb) = usb_direct {
        usb.probe.state.lock().unwrap().recording = recording.take();
    }
    let code = Code::new(opts.seed);
    let mut generator = Generator::new(code);
    let mut sent = Vec::with_capacity(opts.seconds as usize * 1000);
    let mut timeouts = 0;
    let mut longest_wake = Duration::ZERO;
    let mut zero_padding = 0u64;
    let finished_frame = u64::from(opts.schedule.last + 1) * BLOCK as u64;
    let _mmcss = opts.profile.event().then(Mmcss::new).transpose()?;
    sent.push(render_frames(&render, clock, &mut generator, queue, 0)?);
    if let Some(input) = &mut capture_stream {
        input.start()?;
    }
    render_stream.start()?;
    let phase_start = Instant::now();
    let qpc_start = clock.now();
    let render_period = render_stream.active_period("render");
    let capture_period = capture_stream
        .as_ref()
        .and_then(|s| s.active_period("capture"));
    println!("MEASUREMENT_BEGIN qpc_100ns={qpc_start}");
    let mut wake = Instant::now();
    let mut last_clock = 0;
    let mut tail_start = None;
    let mut handles = Vec::with_capacity(2);
    if let Some(event) = &render_stream.event {
        handles.push(event.handle());
    }
    if let Some(event) = capture_stream.as_ref().and_then(|s| s.event.as_ref()) {
        handles.push(event.handle());
    }

    let streaming = (|| -> Result<(), String> {
        while phase_start.elapsed() < Duration::from_secs(opts.seconds - 2) {
            let now = Instant::now();
            let warmup = generator.frame >= u64::from(opts.schedule.first) * BLOCK as u64;
            if warmup {
                longest_wake = longest_wake.max(now.duration_since(wake));
            }
            wake = now;
            if let (Some(stream), Some(capture), Some(recording)) =
                (&capture_stream, &capture, &mut recording)
            {
                drain(capture, stream.encoding, clock, recording)?;
            }
            let padding = unsafe { render_stream.client.GetCurrentPadding() }
                .map_err(at("GetCurrentPadding"))?;
            zero_padding += u64::from(warmup && padding == 0);
            let budget = super::render_budget(render_stream.capacity, queue, padding)?;
            if budget > 0 {
                sent.push(render_frames(
                    &render,
                    clock,
                    &mut generator,
                    budget,
                    padding,
                )?);
            }
            let now_qpc = clock.now();
            if now_qpc.saturating_sub(last_clock) >= 500_000 {
                if let Some(render_clock) = &render_clock {
                    let (mut position, mut qpc) = (0, 0);
                    if unsafe { render_clock.GetPosition(&mut position, Some(&mut qpc)) }.is_ok()
                        && qpc != 0
                    {
                        clock_samples.push((qpc, position));
                    }
                }
                last_clock = now_qpc;
            }
            if generator.frame >= finished_frame {
                let tail = tail_start.get_or_insert(now);
                if tail.elapsed()
                    >= Duration::from_millis(u64::from(opts.schedule.max_delay_ms) + 250)
                {
                    break;
                }
            }
            if handles.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            } else {
                let count = handles.len() as u32;
                match unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, 100) } {
                    result if result < count => (),
                    258 => timeouts += u64::from(warmup),
                    _ => return Err(format!("audio wake: {}", std::io::Error::last_os_error())),
                }
            }
        }
        Ok(())
    })();
    let qpc_end = clock.now();
    println!("MEASUREMENT_END qpc_100ns={qpc_end}");
    let render_stop = render_stream.stop();
    let capture_stop = capture_stream.as_mut().map(Stream::stop).transpose();
    if let Some(usb) = usb_direct {
        recording = usb.probe.state.lock().unwrap().recording.take();
    }
    if let Some(usb) = &usb {
        let state = usb.probe.state.lock().unwrap();
        println!(
            "USB_FIFO overrun_samples={} underrun_samples={} includes_startup_and_tail=true",
            state.overrun, state.underrun
        );
    }
    drop(_mmcss);
    drop(capture);
    drop(capture_stream);
    drop(render_clock);
    drop(render);
    drop(render_stream);
    drop(input);
    drop(render_device);
    drop(usb);

    println!("SCHEDULER event_timeouts={timeouts} max_wake_gap_ms={:.3} zero_padding={zero_padding} reached_all_scheduled_blocks={}", longest_wake.as_secs_f64()*1000.0, tail_start.is_some());
    println!(
        "COMPARABILITY queue_policy={} render_period={} capture_period={}",
        if opts.matched { "matched" } else { "adaptive" },
        render_period.map_or_else(|| "unavailable".into(), |v| v.to_string()),
        capture_period.map_or_else(|| "unavailable".into(), |v| v.to_string())
    );
    export_clock(&opts.output, &clock_samples, frequency)
        .map_err(|e| format!("render clock CSV: {e}"))?;
    let recording = recording.ok_or("no recording")?;
    if opts.save_pcm {
        report::save_pcm(&opts.output, &recording.pcm).map_err(|e| format!("PCM write: {e}"))?;
    }
    let quality = report::analyze(&opts.output, code, &opts.schedule, &sent, &recording)
        .map_err(|e| format!("measurement CSV: {e}"))?;
    streaming?;
    render_stop?;
    capture_stop?;
    if tail_start.is_none()
        || timeouts > 0
        || recording.discarded_frames > 0
        || quality.bad_markers > 0
        || quality.bad_blocks > 0
        || quality.missing_blocks > 0
        || quality.alignment_jumps > 0
        || quality.discontinuities > 0
        || quality.position_gaps > 0
        || (!quality.position_clock_available && opts.route != Route::ProcessLoopback)
        || quality.bad_timestamps > 0
        || quality.clipped_samples > 0
        || quality
            .min_separation
            .is_none_or(|value| value < opts.min_separation)
    {
        return Err("benchmark did not pass marker, clock, separation or continuity gates; inspect raw results".into());
    }
    Ok(())
}

fn export_clock(path: &Path, samples: &[(u64, u64)], frequency: u64) -> std::io::Result<()> {
    let mut file = BufWriter::new(File::create(path.join("render-clock.csv"))?);
    writeln!(file, "qpc_100ns,device_position,frequency")?;
    for (qpc, position) in samples {
        writeln!(file, "{qpc},{position},{frequency}")?;
    }
    file.flush()?;
    println!(
        "RENDER_CLOCK frequency={frequency} drift_ppm={}",
        report::drift_ppm(samples.iter().copied(), frequency)
            .map_or_else(|| "unavailable".into(), |v| v.to_string())
    );
    Ok(())
}
