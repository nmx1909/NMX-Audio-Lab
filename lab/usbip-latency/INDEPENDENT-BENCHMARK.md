# Independent Windows audio benchmark

## Comparison contract

| Group | Route | End of measured path | Windows capture endpoint for another application |
| --- | --- | --- | --- |
| Full | VB-CABLE | WASAPI read of CABLE Output after rendering to CABLE Input | Yes |
| Full | USB/IP | WASAPI read of the UAC2 recording endpoint | Yes |
| Tap | WASAPI render-endpoint loopback | Delivery of a packet from the selected render endpoint's mix | No |
| Tap | WASAPI process loopback | Delivery from the Windows virtual capture interface scoped to a process tree | No |
| Tap | USB/IP direct | Entry into the lab's user-mode UAC2 playback callback | No for this route. The separate USB/IP full route has an endpoint. |

The full experiment alternates the same render and capture harness between VB and USB. `matched` requires the entire application queue target. `pairs.csv` additionally checks the effective render and capture engine periods and formats before declaring two successful trials matched. `adaptive` tests achievable settings separately per architecture. The two WASAPI taps use the same render endpoint when available. They are reported alongside direct USB/IP ingress and have a different scope from the full experiment.

The process test activates `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` with `ActivateAudioInterfaceAsync` on Windows build 20348 or newer. In the positive control it includes the probe's PID and child processes. In the negative control the probe generates the same type of coded audio while capture excludes its process tree. The control checks that capture delivered frames and that none of the probe's code was found. Process capture isolates audio at process-tree granularity. Independent streams in one tree need another separation mechanism, and a virtual microphone needs a Windows recording endpoint. [Microsoft application loopback sample](https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/ApplicationLoopback) · [Microsoft render-endpoint loopback](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording)

## Signal, clock and continuity

- The probe generates 48 kHz stereo continuously. Each 512-frame block carries a source-frame ID, channel-specific sync and whitening, and a CRC salted by channel and run seed. Capture is correlated and decoded after the real-time streams stop. Scheduled marker IDs produce the latency sample. Every block in the measured interval contributes to the continuity check.
- The analysis exports missing, unsent, early, late, duplicate, reordered, wrong-channel and inverted codes. Expected sample offsets reveal dropped or repeated PCM that still resembles a periodic test tone. A least-squares fit against both channel codes estimates gain, channel separation and residual signal. Residual includes filtering and resampling effects as well as added noise. The raw report tracks clipping, discontinuity flags, frame-position jumps and invalid timestamps separately. The block resolution is 10.67 ms. Sub-block alignment residuals are diagnostic and do not give sample-accurate bounds for every corrupt region.
- The render timestamp is bracketed immediately before and after each `ReleaseBuffer`. Marker rows identify the marker's frame offset within that release. For WASAPI capture the raw QPC timestamp belongs to the first frame in its packet. The probe projects it to the marker frame and separately records the read time for the packets containing the first and last samples of the code. Direct USB/IP uses the entry time of the callback that delivered the sample. It has no WASAPI sample QPC. Reported consumer latency measures submission to first-buffer delivery, including application padding. The physical round trip requires the local reference measurement. [Microsoft capture buffer timestamps](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiocaptureclient-getbuffer)
- Capture position and QPC establish a drift estimate when the device position advances. On the hosted process loopback the reported positions remained zero even though capture had valid timestamps and continuous decoded PCM. The probe exposes the missing position clock and omits the corresponding drift estimate. It still checks flags, packet timestamps, and sequence alignment. `render-clock.csv` retains the separate IAudioClock position, frequency and QPC where available. [Microsoft IAudioClock](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nn-audioclient-iaudioclock)
- `IAudioClient3` logs the default, fundamental, minimum, maximum, requested and active periods. Queue targets use actual initialized capacity. For example adaptive 480 frames becomes 280 when the driver allocates 280. Writes use `effective_target.saturating_sub(padding)` after validating the capacity and padding. Fixed profiles retain the requested target or report it unavailable. `event20` uses the common 480-frame engine period with a requested 960-frame application queue. [Microsoft shared engine periods](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclient3-getsharedmodeengineperiod)
- The quick experiment uses two reversed-order rounds and a reproducible seed. The two channels share a run, so 32 channel detections are 16 distinct marker IDs. The short-run p95 describes this runner and configuration. To estimate gaming-load tails, compare confidence intervals over independently repeated matched pairs. Predeclare acceptable dropout, drift, separation, latency and resource limits.

## Windows workflow and raw data

The workflow uses the standard `windows-2025` runner of this public repository. It builds against the pinned MIT-licensed usbip-audio commit and pinned Rust 1.88.0. Driver setup uses the original pinned USB/IP and VB-CABLE packages only after SHA-256 and Authenticode validation, including VB's modern x64 catalog. Installers run with normal Windows signature enforcement. If Windows denies recording access, the workflow records the denial and continues the independent taps. An incomplete required pair makes the workflow fail.

The branch-only push trigger enables validation before the new workflow is on the default branch. The workflow also has manual inputs for an expanded sweep, optional CPU ETW and synthetic CPU workers. In sweep mode the vendor's visible live menu is used on the disposable runner. Every request needs before/after and post-test panel evidence and human confirmation. The local procedure covers Max Latency and the reboot. VB results from the hosted installation are provisional because of the vendor's reboot requirement. [VB-CABLE reference manual](https://vb-audio.com/Cable/VBCABLE_ReferenceManual.pdf)

Download the `independent-windows-audio-results` artifact for each run. The artifact contains the following files.

| File | Contents |
| --- | --- |
| `machine.json`, `driver-installation.json`, `endpoints-before.txt` | OS build, boot, driver inventory and installer results, endpoint list, probe hash |
| `trials.csv`, `pairs.csv` | Outcome and eligibility of each run and matched pair |
| `markers.csv`, `blocks.csv` | Raw time and classification per marker and continuous block, including channel fidelity |
| `packets.csv`, `submissions.csv`, `render-clock.csv` | Packet positions, QPC and flags, render release brackets and padding, render clock values |
| `process-cpu.csv`, `machine-cpu.csv`, `pretrial-audio-cpu.csv` | Timestamped process counters for the probe, Audio Service hosts and audiodg, machine CPU, privileged CPU, DPC and interrupt counters |
| `cpu.etl` when requested | System-wide CPU trace from WPR |
| `capture.f32le` when requested | Interleaved float32 little-endian stereo at 48 kHz for waveform review |

Use `MEASUREMENT_BEGIN` and `MEASUREMENT_END` to trim CPU measurement to the capture interval. The USB/IP server is in the probe process in the independent harness. Service-host counters can include other services. Machine counters include unrelated work. For attribution inspect the ETL CPU, DPC and ISR views against driver modules and process IDs. Run the same case with and without tracing to quantify overhead. Synthetic workers provide repeatable CPU pressure. Representative Windows gaming and streaming load, GPU scheduling, physical latency, and long-duration stability require a separate local run. [Microsoft Windows Performance Recorder](https://learn.microsoft.com/en-us/windows-hardware/test/wpt/wpr-command-line-options)

## Local Windows reproduction

Run these commands from the repository root in PowerShell 7.

```powershell
git clone https://github.com/network-audio/usbip-audio.git upstream
git -C upstream checkout --detach 58032ab0664ffec1d0c178f40a3a69359c21f597
Copy-Item lab/usbip-latency/nmx_latency.rs upstream/examples/nmx_latency.rs
Copy-Item lab/usbip-latency/independent upstream/examples/independent -Recurse
rustup toolchain install 1.88.0 --profile minimal
cargo +1.88.0 test --locked --release --manifest-path upstream/Cargo.toml --example nmx_latency
cargo +1.88.0 build --locked --release --manifest-path upstream/Cargo.toml --example nmx_latency

$probe = 'upstream/target/release/examples/nmx_latency.exe'
& $probe benchmark --provider system --route process-loopback --out results-process
./lab/usbip-latency/run-independent-benchmark.ps1 -Probe $probe -Out results-paired -Mode sweep
```

Install the signed drivers and authorize desktop recording through the normal Windows UI on the consenting lab PC. For every Max Latency setting, run `local-independent-vb.ps1` with `-Phase Before` and a panel image. Change the setting through the vendor panel, reboot, then run `-Phase Measure -Probe $probe` using an image with actual Current Latency, Max Latency and internal rate visible. Pass those values via `-CurrentSamples`, `-MaxSamples` and `-InternalRate` on each invocation. Run `-Phase Post` with a freshly captured panel image. Use the same `-Out` for the three phases and a new directory per target setting. The script records the boot change, installed driver identity and image hashes. A second reader should verify the image values against the manifest. Perform driver installation and reboot through the documented local workflow.

For a 60-minute finalist run use `--markers 901 --interval-ms 3990` on a single `benchmark` invocation, under a repeatable local load. The probe holds the capture PCM in memory until analysis, so reserve roughly 2 GiB for the probe and avoid `--save-pcm` unless disk space permits. Repeat on the same machine with the other provider, alternating order. A physical measurement needs an independently calibrated two-channel ADC reference and remains a separate experiment.

## Historical and development evidence

Historical workflows and their published results remain linked here. The original README retains the contemporaneous method and figures.

| Run | Evidence | Conclusion |
| --- | --- | --- |
| 47325440981 | [Initial USB/IP attempt](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47325440981) | Failed |
| 47326058545 | [USB/IP baseline](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47326058545) | Passed, 80/80 markers, one reported server playback discontinuity |
| 47327053986 | [USB/IP shared minimum](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47327053986) | Passed, effective minimum profiles both used 480 frames |
| 47328390145 | [Direct ingress](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47328390145) | Passed, ingress and full loopback terminated at different points |
| 47329630074 | [Scaling and endurance](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47329630074) | Failed the continuity criterion despite marker coverage |
| 47332668592 | [Event-driven comparison](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47332668592) | Failed |
| 47336090063 | [First VB versus USB](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47336090063) | Failed, faster USB loopback did not satisfy continuity |
| 47340924557 | [Matched VB versus USB](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47340924557) | Failed |
| 47374992436 | [VB live setting sweep](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47374992436) | Failed overall |
| 47388815734 | [Final historical comparison](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47388815734) | Failed overall |
| 47402395832 | [Independent probe first Windows run](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47402395832) | Native build passed. Full capture access denied. Process capture's constant position was initially misclassified. |
| 47403101021 | [Windows tap validation](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47403101021) | All six tap trials passed. Eight full loopback trials were denied at WASAPI capture initialization. |
| 47404161977 | [Expanded Windows validation](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47404161977) | All eight tap trials and the process exclusion control passed. All 28 full loopback attempts returned access denied from WASAPI capture initialization. |
| 47404427980 | [Windows load and CPU trace run](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47404427980) | With two synthetic CPU workers, all eight tap trials and the exclusion control passed again. Eight full loopback attempts returned capture access denied. |

### Expanded Windows run 47404161977

| Tap and profile | Effective queue | Consumer p50, ms | Consumer p95, ms |
| --- | ---: | ---: | ---: |
| USB/IP callback, polling, rounds 1 / 2 | 480 | 19.705 / 19.025 | 29.824 / 29.926 |
| Process loopback, polling, rounds 1 / 2 | 480 | 51.728 / 45.696 | 61.621 / 55.578 |
| Render-endpoint loopback, polling, rounds 1 / 2 | 480 | 129.289 / 129.240 | 132.332 / 130.786 |
| USB/IP callback, eventmin | 480 of 1,056 available | 20.011 | 30.142 |
| VB render-endpoint loopback, eventmin | 280 of 280 available, requested 480 | 113.855 | 118.838 |

Each tap trial used 16 distinct marker IDs and observed them on both channels. The eight trials reported zero marker errors, PCM alignment jumps, position gaps, packet discontinuities, clipping and invalid QPC flags. Process capture exposed a constant zero position, so its device-position drift is unavailable. The exclusion control captured 284,640 frames and found zero codes from the excluded process. These are measurements of three different delivery points. The runner denied every complete recording path with `0x80070005`, so there is no matched full-loopback result. The workflow uploaded the [raw artifact](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47404161977#artifacts). Vendor panel settings still require evidence review and a local reboot to verify Max Latency.


### Synthetic CPU load run 47404427980

The dispatch requested two synthetic CPU workers and WPR CPU tracing. Across the two polling rounds the consumer medians were 19.040/19.584 ms for direct USB/IP, 44.462/50.214 ms for process loopback, and 128.216/138.565 ms for render-endpoint loopback. The adaptive VB eventmin tap again ran at 280 frames and had a 115.855 ms median. The two runner instances differ, so these results cannot quantify the effect of load or tracing by subtraction. GitHub published the [362 MB raw artifact](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47404427980#artifacts). The Cloud executor could read annotations and artifact metadata. The archive download returned HTTP 403, so individual ETL traces and CPU attribution remain uninspected.

For a streaming consumer that needs only process-isolated delivery, retain process loopback as the driverless comparison. For applications that need an independent Windows recording endpoint, compare full VB-CABLE and USB/IP on an authorized local machine, and use a native virtual endpoint as an additional reference if developing a driver. USB/IP adds a controller driver, a UAC2 class-driver path, transport and a user-mode server, with associated attach and reconnect failure modes. A native endpoint adds driver maintenance and signing work. Production architecture selection still needs valid full-path and sustained-load data. [Microsoft WaveRT low-latency guidance](https://learn.microsoft.com/en-us/windows-hardware/drivers/audio/low-latency-audio)
