use super::signal::{Code, Detection, BLOCK, RATE};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

pub(super) const DISCONTINUITY: u32 = 1;
pub(super) const SILENT: u32 = 2;
pub(super) const BAD_TIMESTAMP: u32 = 4;
pub(super) const NULL_DATA: u32 = 8;
const UNITS_PER_SECOND: u64 = 10_000_000;

#[derive(Clone, Copy)]
pub(super) struct Packet {
    pub(super) start: usize,
    pub(super) frames: usize,
    pub(super) position: u64,
    pub(super) sample_qpc: Option<u64>,
    pub(super) consumer_qpc: u64,
    pub(super) flags: u32,
}

impl Packet {
    fn sample_time(self, frame: usize) -> Option<u64> {
        let offset = frame.checked_sub(self.start)?;
        if offset >= self.frames || self.flags & BAD_TIMESTAMP != 0 {
            return None;
        }
        let ticks = (offset as u64 * UNITS_PER_SECOND + u64::from(RATE) / 2) / u64::from(RATE);
        self.sample_qpc?.checked_add(ticks)
    }
}

pub(super) struct Recording {
    pub(super) pcm: Vec<[f32; 2]>,
    pub(super) packets: Vec<Packet>,
    pub(super) discarded_frames: u64,
    max_frames: usize,
}

impl Recording {
    pub(super) fn new(max_frames: usize) -> Result<Self, String> {
        let mut pcm = Vec::new();
        let mut packets = Vec::new();
        pcm.try_reserve_exact(max_frames)
            .map_err(|e| format!("recording memory: {e}"))?;
        packets
            .try_reserve_exact(max_frames / 32)
            .map_err(|e| format!("packet timestamps: {e}"))?;
        Ok(Self {
            pcm,
            packets,
            max_frames,
            discarded_frames: 0,
        })
    }

    pub(super) fn push(&mut self, mut packet: Packet, pcm: impl Iterator<Item = [f32; 2]>) {
        if packet.frames > self.max_frames - self.pcm.len()
            || self.packets.len() == self.packets.capacity()
        {
            self.discarded_frames += packet.frames as u64;
            return;
        }
        packet.start = self.pcm.len();
        self.packets.push(packet);
        self.pcm.extend(pcm);
    }

    fn at(&self, frame: usize) -> Option<&Packet> {
        let packet = self.packets.get(
            self.packets
                .partition_point(|p| p.start <= frame)
                .checked_sub(1)?,
        )?;
        (frame < packet.start + packet.frames).then_some(packet)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Submission {
    pub(super) frame: u64,
    pub(super) frames: u32,
    pub(super) padding: u32,
    pub(super) before: u64,
    pub(super) after: u64,
}

pub(super) struct Schedule {
    pub(super) first: u32,
    pub(super) last: u32,
    pub(super) stride: u32,
    pub(super) max_delay_ms: u32,
}

impl Schedule {
    fn marker(&self, id: u32) -> bool {
        id >= self.first && id <= self.last && (id - self.first) % self.stride == 0
    }
}

fn submission(rows: &[Submission], block: u32) -> Option<&Submission> {
    let frame = u64::from(block) * BLOCK as u64;
    let row = rows.get(rows.partition_point(|p| p.frame <= frame).checked_sub(1)?)?;
    (frame < row.frame + u64::from(row.frames)).then_some(row)
}

fn milliseconds(t: u64, start: u64) -> f64 {
    (i128::from(t) - i128::from(start)) as f64 / 10_000.0
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Matched,
    Early,
    Late,
    WrongChannel,
    Inverted,
    Duplicate,
    Reordered,
    Unexpected,
}

fn classify(
    detection: &Detection,
    output: usize,
    already_seen: bool,
    position: Option<u32>,
    delay: Option<f64>,
    max_delay_ms: u32,
) -> Status {
    match delay {
        None => Status::Unexpected,
        Some(_) if detection.source != output => Status::WrongChannel,
        Some(_) if detection.inverted => Status::Inverted,
        Some(_) if already_seen => Status::Duplicate,
        Some(_) if position.is_some_and(|id| id > detection.id) => Status::Reordered,
        Some(value) if value < 0.0 => Status::Early,
        Some(value) if value > f64::from(max_delay_ms) => Status::Late,
        Some(_) => Status::Matched,
    }
}

fn csv(path: &Path, name: &str, header: &str) -> io::Result<BufWriter<File>> {
    let mut file = BufWriter::new(File::create(path.join(name))?);
    writeln!(file, "{header}")?;
    Ok(file)
}

fn number(value: Option<impl std::fmt::Display>) -> String {
    value.map(|n| n.to_string()).unwrap_or_default()
}

#[derive(Default)]
pub(super) struct Quality {
    pub(super) bad_markers: u64,
    pub(super) bad_blocks: u64,
    pub(super) alignment_jumps: u64,
    pub(super) missing_blocks: u64,
    pub(super) longest_missing_blocks: u64,
    pub(super) discontinuities: u64,
    pub(super) position_gaps: u64,
    pub(super) position_clock_available: bool,
    pub(super) bad_timestamps: u64,
    pub(super) min_separation: Option<f64>,
    pub(super) max_residual_db: Option<f64>,
    pub(super) clipped_samples: u64,
    pub(super) early_sample_times: u64,
}

pub(super) fn analyze(
    path: &Path,
    code: Code,
    schedule: &Schedule,
    submissions: &[Submission],
    recording: &Recording,
) -> io::Result<Quality> {
    let mut sent_csv = csv(
        path,
        "submissions.csv",
        "frame,frames,padding,before_qpc_100ns,after_qpc_100ns",
    )?;
    for row in submissions {
        writeln!(
            sent_csv,
            "{},{},{},{},{}",
            row.frame, row.frames, row.padding, row.before, row.after
        )?;
    }
    sent_csv.flush()?;
    let mut packets_csv = csv(
        path,
        "packets.csv",
        "offset,frames,device_frame,sample_qpc_100ns,consumer_qpc_100ns,flags",
    )?;
    for p in &recording.packets {
        writeln!(
            packets_csv,
            "{},{},{},{},{},{}",
            p.start,
            p.frames,
            p.position,
            number(p.sample_qpc),
            p.consumer_qpc,
            p.flags
        )?;
    }
    packets_csv.flush()?;

    let mut blocks = csv(
        path,
        "blocks.csv",
        "output,source,id,offset,score,inverted,status,alignment_error_frames,separation_db,gain_db,residual_db,clipped_samples",
    )?;
    let mut markers = csv(path, "markers.csv", "output,source,id,status,source_frame,render_release_offset_frames,render_before_qpc_100ns,render_after_qpc_100ns,sample_qpc_100ns,consumer_first_qpc_100ns,consumer_last_qpc_100ns,sample_from_release_ms,consumer_from_release_ms")?;

    let mut quality = Quality::default();
    let mut consumer_delays = Vec::new();
    let mut sample_delays = Vec::new();
    let monitor_start = submission(submissions, schedule.first).map_or(0, |row| row.before);
    let monitor_end = submission(submissions, schedule.last).map_or(u64::MAX, |row| {
        row.after + u64::from(schedule.max_delay_ms) * 10_000
    });
    let monitored_packets = || {
        recording
            .packets
            .iter()
            .filter(|packet| (monitor_start..=monitor_end).contains(&packet.consumer_qpc))
    };
    let first_position = monitored_packets().next().map(|packet| packet.position);
    quality.position_clock_available = first_position
        .is_some_and(|first| monitored_packets().any(|packet| packet.position != first));
    let mut previous = None;
    for packet in monitored_packets() {
        if packet.flags & (DISCONTINUITY | NULL_DATA) != 0 {
            quality.discontinuities += 1;
        }
        if quality.position_clock_available && previous.is_some_and(|end| end != packet.position) {
            quality.position_gaps += 1;
        }
        if packet.flags & BAD_TIMESTAMP != 0 {
            quality.bad_timestamps += 1;
        }
        previous = Some(packet.position + packet.frames as u64);
    }

    for output in 0..2 {
        let mut coverage = vec![false; (schedule.last - schedule.first + 1) as usize];
        let mut classified = vec![false; coverage.len()];
        let mut last_valid: Option<(u32, i64)> = None;
        for detection in code.decode(&recording.pcm, output) {
            let at = recording.at(detection.start);
            let stop = recording.at(detection.start + BLOCK - 1);
            let sent = submission(submissions, detection.id);
            let in_range = (schedule.first..=schedule.last).contains(&detection.id);
            let unexpected = sent.is_none()
                && at.is_some_and(|p| (monitor_start..=monitor_end).contains(&p.consumer_qpc));
            if !in_range && !unexpected {
                continue;
            }

            let sample_qpc = at.and_then(|packet| packet.sample_time(detection.start));
            let application_delay = at
                .zip(sent)
                .map(|(p, s)| milliseconds(p.consumer_qpc, s.before));
            let sample_delay = sample_qpc.zip(sent).map(|(t, s)| milliseconds(t, s.before));
            let seen = if in_range {
                let index = (detection.id - schedule.first) as usize;
                classified[index] = true;
                coverage[index]
            } else {
                false
            };
            let status = classify(
                &detection,
                output,
                seen,
                last_valid.map(|(id, _)| id),
                application_delay,
                schedule.max_delay_ms,
            );
            let mut alignment = None;
            let mut fidelity = None;
            if status == Status::Matched {
                let index = (detection.id - schedule.first) as usize;
                coverage[index] = true;
                let measured = code.fidelity(&recording.pcm, detection.start, output, detection.id);
                let separation = measured.separation_db;
                let residual = measured.residual_db;
                quality.min_separation = Some(
                    quality
                        .min_separation
                        .map_or(separation, |old| old.min(separation)),
                );
                quality.max_residual_db = Some(
                    quality
                        .max_residual_db
                        .map_or(residual, |old| old.max(residual)),
                );
                quality.clipped_samples += u64::from(measured.clipped);
                fidelity = Some(measured);
                if let Some((id, offset)) = last_valid {
                    let span = i64::from(detection.id - id);
                    let difference = detection.start as i64 - offset - span * BLOCK as i64;
                    alignment = Some(difference);
                    // Allow two frames or 1000 ppm across the span for timing /
                    // interpolation effects. Missing decoded source time is
                    // counted separately, including under complete packet loss.
                    if difference.abs() > 2.max(span * BLOCK as i64 / 1000) {
                        quality.alignment_jumps += 1;
                    }
                }
                last_valid = Some((detection.id, detection.start as i64));
            } else {
                quality.bad_blocks += 1;
            }
            writeln!(
                blocks,
                "{output},{},{},{},{:.6},{},{status:?},{},{},{},{},{}",
                detection.source,
                detection.id,
                detection.start,
                detection.score,
                detection.inverted,
                number(alignment),
                number(fidelity.as_ref().map(|m| m.separation_db)),
                number(fidelity.as_ref().map(|m| m.gain_db)),
                number(fidelity.as_ref().map(|m| m.residual_db)),
                number(fidelity.as_ref().map(|m| m.clipped))
            )?;
            if !schedule.marker(detection.id) {
                continue;
            }
            if status == Status::Matched {
                consumer_delays.extend(application_delay);
                if let Some(delay) = sample_delay {
                    if delay < 0.0 {
                        quality.early_sample_times += 1;
                    } else {
                        sample_delays.push(delay);
                    }
                }
            } else {
                quality.bad_markers += 1;
            }
            let source_frame = u64::from(detection.id) * BLOCK as u64;
            writeln!(
                markers,
                "{output},{},{},{status:?},{source_frame},{},{},{},{},{},{},{},{}",
                detection.source,
                detection.id,
                number(sent.map(|s| source_frame - s.frame)),
                number(sent.map(|s| s.before)),
                number(sent.map(|s| s.after)),
                number(sample_qpc),
                number(at.map(|p| p.consumer_qpc)),
                number(stop.map(|p| p.consumer_qpc)),
                number(sample_delay),
                number(application_delay)
            )?;
        }
        let mut consecutive = 0u64;
        for (index, present) in coverage.into_iter().enumerate() {
            let id = schedule.first + index as u32;
            if present {
                consecutive = 0;
            } else {
                quality.missing_blocks += 1;
                consecutive += 1;
                quality.longest_missing_blocks = quality.longest_missing_blocks.max(consecutive);
                if schedule.marker(id) && !classified[index] {
                    quality.bad_markers += 1;
                    let sent = submission(submissions, id);
                    let status = if sent.is_some() { "Missing" } else { "Unsent" };
                    let source_frame = u64::from(id) * BLOCK as u64;
                    writeln!(
                        markers,
                        "{output},,{id},{status},{source_frame},{},{},{},,,,,",
                        number(sent.map(|s| source_frame - s.frame)),
                        number(sent.map(|s| s.before)),
                        number(sent.map(|s| s.after))
                    )?;
                }
            }
        }
    }
    blocks.flush()?;
    markers.flush()?;

    summarize("consumer", &mut consumer_delays);
    summarize("packet_sample", &mut sample_delays);
    let points = monitored_packets()
        .filter_map(|p| (p.flags & BAD_TIMESTAMP == 0).then_some((p.sample_qpc?, p.position)));
    let capture_drift = quality
        .position_clock_available
        .then(|| drift_ppm(points, u64::from(RATE)))
        .flatten();
    let preview: Vec<_> = monitored_packets()
        .take(6)
        .map(|p| (p.position, p.frames, p.flags))
        .collect();
    println!("CAPTURE_CLOCK position_clock_available={} drift_ppm={} first_position_frames_flags={preview:?}",
        quality.position_clock_available, number(capture_drift));
    println!(
        "QUALITY bad_markers={} bad_blocks={} channel_blocks_missing={} longest_missing_ms={:.3} alignment_jumps={} packet_discontinuities={} position_gaps={} position_clock_available={} timestamp_errors={} min_separation_db={} max_residual_db={} clipped_samples={} early_sample_qpc={} recording_discarded_frames={}",
        quality.bad_markers, quality.bad_blocks, quality.missing_blocks,
        quality.longest_missing_blocks as f64 * BLOCK as f64 * 1000.0 / f64::from(RATE),
        quality.alignment_jumps, quality.discontinuities, quality.position_gaps, quality.position_clock_available, quality.bad_timestamps,
        number(quality.min_separation), number(quality.max_residual_db), quality.clipped_samples, quality.early_sample_times, recording.discarded_frames,
    );
    Ok(quality)
}

fn summarize(kind: &str, values: &mut [f64]) {
    values.sort_by(f64::total_cmp);
    let p = |q: f64| {
        (!values.is_empty()).then(|| {
            let index = ((values.len() as f64 * q).ceil() as usize).saturating_sub(1);
            values[index]
        })
    };
    println!("LATENCY kind={kind} samples={} min_ms={} p50_ms={} p95_ms={} p99_ms={} max_ms={} p95_minus_p50_ms={}",
        values.len(), number(p(0.0)), number(p(0.5)), number(p(0.95)), number(p(0.99)), number(p(1.0)),
        number(p(0.95).zip(p(0.5)).map(|(tail, center)| tail - center)),
    );
}

// Regress device position on the common QPC time. Positions can be in native
// IAudioClock units on render, rather than in PCM frames.
pub(super) fn drift_ppm(points: impl Iterator<Item = (u64, u64)>, frequency: u64) -> Option<f64> {
    let mut points = points;
    let (t0, p0) = points.next()?;
    let (mut n, mut x, mut y, mut xx, mut xy) = (1.0, 0.0, 0.0, 0.0, 0.0);
    for (time, position) in points {
        let ts = (i128::from(time) - i128::from(t0)) as f64 / UNITS_PER_SECOND as f64;
        let pos = (i128::from(position) - i128::from(p0)) as f64;
        (n, x, y, xx, xy) = (n + 1.0, x + ts, y + pos, xx + ts * ts, xy + ts * pos);
    }
    let variance = n * xx - x * x;
    (n >= 3.0 && variance > 0.0 && frequency > 0)
        .then(|| ((n * xy - x * y) / variance / frequency as f64 - 1.0) * 1e6)
}

pub(super) fn save_pcm(path: &Path, pcm: &[[f32; 2]]) -> io::Result<()> {
    let mut file = BufWriter::new(File::create(path.join("capture.f32le"))?);
    for &[l, r] in pcm {
        file.write_all(&l.to_le_bytes())?;
        file.write_all(&r.to_le_bytes())?;
    }
    file.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_marker_failure_modes() {
        let mut detection = Detection {
            id: 8,
            start: 5,
            source: 0,
            score: 1.0,
            inverted: false,
        };
        let status =
            |found: &Detection, seen, max, delay| classify(found, 0, seen, max, delay, 650);
        assert_eq!(
            status(&detection, false, Some(7), Some(20.0)),
            Status::Matched
        );
        assert_eq!(status(&detection, false, None, None), Status::Unexpected);
        assert_eq!(status(&detection, false, None, Some(-0.2)), Status::Early);
        assert_eq!(status(&detection, false, None, Some(650.1)), Status::Late);
        assert_eq!(
            status(&detection, true, Some(8), Some(40.0)),
            Status::Duplicate
        );
        assert_eq!(
            status(&detection, false, Some(9), Some(40.0)),
            Status::Reordered
        );
        detection.source = 1;
        assert_eq!(
            status(&detection, false, None, Some(40.0)),
            Status::WrongChannel
        );
    }

    #[test]
    fn packet_uses_qpc_of_individual_sample_and_rejects_invalid_timestamp() {
        let mut packet = Packet {
            start: 700,
            frames: 280,
            position: 100,
            sample_qpc: Some(123_456_789_012_345),
            consumer_qpc: 123_456_789_112_345,
            flags: 0,
        };
        assert_eq!(packet.sample_time(820), Some(123_456_789_037_345));
        assert_eq!(packet.sample_time(979), Some(123_456_789_070_470));
        assert_eq!(packet.sample_time(980), None);
        packet.flags = BAD_TIMESTAMP;
        assert_eq!(packet.sample_time(820), None);
    }

    #[test]
    fn raw_report_separates_a_constant_virtual_position_clock_from_deleted_pcm() {
        use super::super::signal::Generator;
        let output = std::env::temp_dir().join(format!(
            "nmx-bench-report-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&output).unwrap();
        let code = Code::new(73);
        let mut source = vec![[0.0; 2]; 10 * BLOCK];
        Generator::new(code).fill(&mut source);
        let schedule = Schedule {
            first: 1,
            last: 8,
            stride: 1,
            max_delay_ms: 650,
        };
        let submissions: Vec<_> = (0..10)
            .map(|id| {
                let frame = (id * BLOCK) as u64;
                let qpc = 1_000_000 + frame * UNITS_PER_SECOND / u64::from(RATE);
                Submission {
                    frame,
                    frames: BLOCK as u32,
                    padding: 80,
                    before: qpc,
                    after: qpc + 10,
                }
            })
            .collect();

        for deleted in [None, Some(4)] {
            let mut recording = Recording::new(source.len()).unwrap();
            for (id, pcm) in source.chunks_exact(BLOCK).enumerate() {
                if deleted == Some(id) {
                    continue;
                }
                let arrival = submissions[id].before + 200_000;
                recording.push(
                    Packet {
                        start: 0,
                        frames: BLOCK,
                        position: 0,
                        sample_qpc: Some(arrival - 500),
                        consumer_qpc: arrival,
                        flags: 0,
                    },
                    pcm.iter().copied(),
                );
            }
            let quality = analyze(&output, code, &schedule, &submissions, &recording).unwrap();
            assert!(!quality.position_clock_available);
            assert_eq!(quality.discontinuities, 0);
            assert_eq!(quality.position_gaps, 0);
            assert_eq!(
                quality.alignment_jumps,
                if deleted.is_some() { 2 } else { 0 }
            );
            assert_eq!(
                quality.missing_blocks,
                if deleted.is_some() { 2 } else { 0 }
            );
            assert_eq!(quality.clipped_samples, 0);
            assert!(quality.min_separation.unwrap() > 100.0);
            let markers = std::fs::read_to_string(output.join("markers.csv")).unwrap();
            assert!(markers.lines().all(|line| line.split(',').count() == 13));
            assert_eq!(
                markers
                    .lines()
                    .filter(|line| line.contains(",Missing,"))
                    .count(),
                if deleted.is_some() { 2 } else { 0 }
            );
            assert_eq!(markers.lines().count(), 17);
        }
        std::fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn drift_uses_position_units_and_recovers_known_offsets() {
        for ppm in [-75.0, 100.0] {
            let points = (0..60).map(|i| {
                (
                    123_456_789_012_345 + 10_000_000 * i * 10,
                    12_345
                        + (u64::from(RATE) as f64 * (1.0 + ppm / 1e6) * i as f64 * 10.0).round()
                            as u64,
                )
            });
            assert!((drift_ppm(points, u64::from(RATE)).unwrap() - ppm).abs() < 0.01);
        }
    }
}
