# NMX Audio Lab

Standalone experimental Windows USB audio latency benchmark. This repository contains only the measurement harness and its manual workflow, not an audio mixer or a product driver.

## Run

Open **Actions → USB audio latency lab → Run workflow** on the main branch. The workflow runs on a disposable standard GitHub-hosted Windows runner (`windows-2025`), not on your PC. No test-signing, Secure Boot changes or signature-enforcement bypass. No scheduled or push-triggered runs.

## Method

The workflow checks out MIT-licensed [usbip-audio](https://github.com/network-audio/usbip-audio) at `58032ab0664ffec1d0c178f40a3a69359c21f597`, builds the adapted probe and installs the pinned upstream-tested usbip-win2 0.9.8.1 installer after checking its SHA-256. The probe creates three separate 48 kHz stereo USB audio devices and routes playback to capture through independent bounded FIFOs. One active cable is measured first, then three concurrently, with 20 markers per measured cable and different marker amplitudes. The workflow saves the endpoint listing, min/median/p95/max application-observed round-trip delay, missing markers, wrong-marker frames and capture discontinuities in the job log and a results artifact.

The FIFO capacity of 960 stereo frames (20 ms) is a design limit, not a measured latency. This experiment measures the time from marker submission to capture read, including the Windows audio engine, buffering and polling. It does not measure hardware-to-ear latency, networking between PCs or performance during gameplay. Marker integrity is a preliminary channel separation check, not a full audio fidelity or long-term stability test. The upstream example verifies rendering and recording separately, not round-trip latency.

## Status

Source prepared; Windows compile and execution not yet verified. No latency results are claimed. A failed build, missing endpoint or missing marker must be investigated before drawing conclusions.

## License

The adapted example is MIT-licensed; see [upstream copyright and license](lab/usbip-latency/LICENSE-upstream.txt). The USB/IP driver is separately distributed and is not included in this repository.
