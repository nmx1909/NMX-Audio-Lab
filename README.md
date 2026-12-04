# NMX Audio Lab

Standalone experimental Windows USB audio latency benchmark. This repository contains only the measurement harness and its manual workflow, not an audio mixer or a product driver.

## Run

Open **Actions → USB audio latency lab → Run workflow** on the main branch. The workflow runs on a disposable standard GitHub-hosted Windows runner (`windows-2025`), not on your PC. No test-signing, Secure Boot changes or signature-enforcement bypass. No scheduled or push-triggered runs.

## Method

The workflow checks out MIT-licensed [usbip-audio](https://github.com/network-audio/usbip-audio) at `58032ab0664ffec1d0c178f40a3a69359c21f597`, builds the adapted probe and installs the pinned upstream-tested usbip-win2 0.9.8.1 installer after checking its SHA-256. The probe creates three separate 48 kHz stereo USB audio devices and routes playback to capture through independent bounded FIFOs. One active cable is measured first, then three concurrently, with 20 markers per measured cable and different marker amplitudes. The workflow saves the endpoint listing, min/median/p95/max application-observed round-trip delay, missing markers, wrong-marker frames and capture discontinuities in the job log and a results artifact.

The FIFO capacity of 960 stereo frames (20 ms) is a design limit, not a measured latency. This experiment measures the time from marker submission to capture read, including the Windows audio engine, buffering and polling. It does not measure hardware-to-ear latency, networking between PCs or performance during gameplay. Marker integrity is a preliminary channel separation check, not a full audio fidelity or long-term stability test. The upstream example verifies rendering and recording separately, not round-trip latency.

## Status

The baseline Windows run [47326058545](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47326058545) succeeded: 80/80 markers, no wrong marker frames, no capture discontinuities in the measured clients, one server playback discontinuity. Single cable median 38.950 ms; concurrent A/B/C medians 36.090 / 38.404 / 37.752 ms.

The next manual run compares three profiles on the same runner, each with a single active cable and three concurrent cables (240 markers total if successful):

- baseline: original shared initialization and 480-frame render queue target.
- shared-min: IAudioClient3 minimum supported shared-mode engine period, same 480-frame queue target.
- shared-min-tight: same minimum period, render queue target clamped to 48–480 frames from the reported period.

The test logs supported/default/requested periods and actual allocated capacities in frames. The FIFO limit remains unchanged to isolate host-client changes. A requested period is not a measured delay; unsupported initialization and missing markers are recorded as failures, not silently replaced with baseline. Exclusive mode, event-driven audio, CPU and long-duration load tests remain separate follow-up experiments. The new comparison has not yet been compiled or run under Windows.

## License

The adapted example is MIT-licensed; see [upstream copyright and license](lab/usbip-latency/LICENSE-upstream.txt). The USB/IP driver is separately distributed and is not included in this repository.

## Direct-ingress experiment (next run)

Run [3](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47327053986) reported 480 frames (10 ms) as the sole shared engine period. All 240 markers arrived; the three concurrent channel medians averaged 33.32 / 35.80 / 32.73 ms for baseline / shared-min / shared-min-tight. The latter two settings were effectively identical (480-frame queue and period); their difference is not a demonstrated optimization. Two capture and ten server playback discontinuities were logged.

The next workflow repeats the baseline loopback and then runs a separate server with direct-only ingress, one active cable followed by three concurrent cables. The direct worker and USB playback callback live in the same process, use the same monotonic clock, and measure from submission just before ReleaseBuffer to callback entry. No capture client is opened and no playback samples are copied into the loopback FIFO during this phase. The expected total is 80 reference plus 80 direct markers. Reported gaps include possible stream-start boundaries. This measures ingress to the experimental software process, not NMX IPC, physical device playback, Link network latency, or CPU load. Sparse markers are not a full audio fidelity or sustained stress test. The direct implementation has not yet been built or executed on Windows.

## Scaling and endurance (next run)

[Run 4](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47328390145) measured a direct ingress median of 19.08 ms (mean of three concurrent medians) compared with 37.61 ms for full loopback. All 80 direct markers arrived, no wrong marker frames or direct playback discontinuities. The direct path is the basis for this next experiment.

The manual workflow now attaches eight separately identified 48 kHz stereo devices, then opens one, three and eight concurrently, followed by an approximately two-minute eight-device endurance phase. Each active source plays a low-level continuous sine with a distinct tone frequency and marker amplitude. Expected total: 20 + 60 + 160 + 960 = 1200 markers. Marker amplitudes are separated by 0.075 with tolerance 0.030. The direct callback uses the same process clock as the submission worker and bypasses the capture client. Each result includes latency, marker counts, callback frame discontinuities and longest near-silent run. The latter is a preliminary dropout detector, not a proof of bit-perfect continuous audio. The continuity criterion rejects more than 5 ms near-silence, active callback frame gaps, or insufficient monitored duration (14 seconds for short tests, 110 seconds for endurance). Startup and shutdown are excluded from active continuity checks. Failures still produce logs.

PowerShell samples the benchmark process CPU time, working set and private memory approximately once per second, grouped by phase. CPU percentage is normalized to the runner's logical CPUs; CSV also reports percentage of one core. This includes the emulated server, signal-generating test clients and diagnostics, excludes separate Windows audio-engine and kernel-driver CPU, and is not the eventual NMX production or GPU load. Sampling can itself add some overhead. No physical output, network transport, exclusive or event-driven mode or real gaming load is measured. The new test has not yet been compiled or run under Windows. The driver pin and Windows security policy remain unchanged.

## Event-driven scheduling comparison (next run)

Both attempts of [run 5](https://github.com/nmx1909/NMX-Audio-Lab/actions/runs/47329630074) delivered all 1,200 markers each and detected no wrong marker frames, but failed the existing continuous-audio criterion (near-silence runs up to 30.021 and 40.021 ms respectively). This is not a passed production stability test. The next run compares three profiles with the same eight endpoints on one runner:

- polling: the previous 1 ms polling and 480-frame (10 ms) render queue target.
- event10: shared-mode event callback, MMCSS Audio registration on the WASAPI render worker, prefilled 480-frame queue target.
- event20: the same event-driven MMCSS mode with a 960-frame (20 ms) queue target.

Each profile runs one, three and eight concurrent render workers, then an eight-device two-minute endurance phase: 1,200 markers per profile, 3,600 in total if all finish. The optimized profiles use IAudioClient3 default shared engine period, not exclusive mode, and validate actual capacity. They fail on unsupported event initialization, MMCSS registration failure or event timeouts rather than silently reverting to polling. Events use auto-reset handles and a 100 ms timeout; resources are released on worker exit. MMCSS applies to test render workers, not to the underlying USB/IP server threads or arbitrary third-party apps. Event10 versus polling changes several factors at once (API initialization, wake mechanism, priming and MMCSS); only event10 versus event20 isolates the queue target. The original 5 ms near-silence threshold and active frame-gap criterion remain unchanged. Baseline failure does not stop the remaining profiles; the overall run is red if any phase fails, so inspect individual PHASE_END lines. New SCHEDULER_RESULT lines report worker wake gaps, zero-padding observations and event timeouts, for diagnosis rather than proof of a particular cause. CPU and memory are grouped by profile-phase. The comparison does not measure physical output, production NMX mixing, network latency or a real game. Cloud scheduling can affect results. No Windows build or test of this revision has yet been performed.

## VB-CABLE comparison

A separate manual workflow, **VB-CABLE vs USB audio comparison**, evaluates the unmodified official donationware Pack 46 (November 2026) on a disposable Windows runner. The archive is downloaded directly from the vendor and checked against SHA-256 bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90 from the reviewed archive. The installer and modern x64 driver catalog must have valid Authenticode signatures. No VB binaries are committed or uploaded as artifacts. The vendor recommends a reboot after installation; hosted runner results without reboot are provisional, and missing endpoints stop the test instead of bypassing Windows security. Silent setup arguments -i -h are an experimental automation approach, not a confirmed vendor-supported Pack 46 interface.

The full VB and USB loopbacks use the same shared WASAPI client, requested stereo float 48 kHz (Windows conversion allowed), 480-frame render queue target, continuous 300 Hz tone and 60 sparse markers. Driver default formats are listed. Both measure from marker submission to capture read. A separate USB direct ingress phase measures 60 markers each with event10 and event20; it bypasses capture and is not an identical endpoint-to-endpoint comparison. All loopbacks use the same 5 ms near-silence criterion, reject capture discontinuity flags and require 60 markers. The direct phases retain their own prior marker and continuity checks. Combined process working set and CPU are sampled for each test (USB includes the user-mode server; VB has no additional user-mode server). Kernel and separate Windows audio-engine work is not included; this is not total driver cost or production NMX CPU. No multi-cable VB measurement, physical playback, gaming load or network latency. This revision has not been built or executed on Windows. The original scaling workflow remains available.
