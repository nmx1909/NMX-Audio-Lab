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
