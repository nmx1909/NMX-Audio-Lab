// Each block is its own continuous pilot. The two channels have independent
// sync words and whitening. The seed and source channel also salt the CRC.
pub(super) const RATE: u32 = 48_000;
pub(super) const BLOCK: usize = 512;
const CHIP: usize = 8;
const SYNC_BITS: usize = 24;
const DATA_BITS: usize = 24;
const SYNC: [u32; 2] = [0x00ba_627d, 0x00e3_92ca];
const PULSE: [f32; CHIP] = [
    0.0,
    std::f32::consts::FRAC_1_SQRT_2,
    1.0,
    std::f32::consts::FRAC_1_SQRT_2,
    0.0,
    -std::f32::consts::FRAC_1_SQRT_2,
    -1.0,
    -std::f32::consts::FRAC_1_SQRT_2,
];
const LEVEL: f32 = 0.15;
const MIN_SYNC_SCORE: f32 = 0.72;
const MIN_TRACKING_SCORE: f32 = 0.80;

#[derive(Clone, Copy)]
pub(super) struct Code {
    whitening: [u64; 2],
    salt: [u16; 2],
}

impl Code {
    pub(super) fn new(seed: u64) -> Self {
        fn mix(mut x: u64) -> u64 {
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
            x ^ (x >> 31)
        }
        let whitening = [
            mix(seed ^ 0x43ca22fe129ac673),
            mix(seed ^ 0x71a1b9ccdf610e56),
        ];
        let salt = [mix(seed ^ 0x31a221b7) as u16, mix(seed ^ 0x892c1503) as u16];
        Self { whitening, salt }
    }

    fn crc(self, channel: usize, id: u32) -> u16 {
        let mut crc = self.salt[channel];
        for byte in &id.to_le_bytes()[..3] {
            crc ^= u16::from(*byte) << 8;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x1021 } else { 0 };
            }
        }
        crc
    }

    fn word(self, channel: usize, id: u32) -> u64 {
        let data = u64::from(id) | (u64::from(self.crc(channel, id)) << DATA_BITS);
        u64::from(SYNC[channel]) | ((data ^ self.whitening[channel]) << SYNC_BITS)
    }

    fn block(self, id: u32) -> [[f32; 2]; BLOCK] {
        let words = [self.word(0, id), self.word(1, id)];
        std::array::from_fn(|frame| {
            let chip = frame / CHIP;
            let sample = LEVEL * PULSE[frame % CHIP];
            words.map(|word| {
                if word & (1 << chip) == 0 {
                    -sample
                } else {
                    sample
                }
            })
        })
    }

    pub(super) fn decode(self, pcm: &[[f32; 2]], output: usize) -> Vec<Detection> {
        let mut found = Vec::new();
        let mut at = 0;
        while at + BLOCK <= pcm.len() {
            // Search past the first threshold crossing for the correlation peak.
            // After a lock, start just before the expected next block boundary.
            let (left, right) = (
                sync_score(pcm, at, output, 0),
                sync_score(pcm, at, output, 1),
            );
            if left.abs().max(right.abs()) >= MIN_SYNC_SCORE {
                let last = (at + CHIP - 1).min(pcm.len() - BLOCK);
                let mut best: Option<Detection> = None;
                for start in at..=last {
                    for source in 0..2 {
                        let sync = sync_score(pcm, start, output, source);
                        if sync.abs() < MIN_SYNC_SCORE {
                            continue;
                        }
                        if let Some(candidate) = self.identify(pcm, start, output, source, sync) {
                            if best.as_ref().is_none_or(|old| candidate.score > old.score) {
                                best = Some(candidate);
                            }
                        }
                    }
                }
                if let Some(block) = best {
                    at = block.start + BLOCK - CHIP;
                    found.push(block);
                    continue;
                }
            }
            at += 1;
        }
        found
    }

    fn identify(
        self,
        pcm: &[[f32; 2]],
        start: usize,
        output: usize,
        source: usize,
        sync: f32,
    ) -> Option<Detection> {
        let mut received = 0u64;
        for chip in SYNC_BITS..(BLOCK / CHIP) {
            let product = chip_product(pcm, start + chip * CHIP, output);
            if product * sync.signum() > 0.0 {
                received |= 1 << (chip - SYNC_BITS);
            }
        }
        let decoded = received ^ self.whitening[source];
        let id = (decoded & 0x00ff_ffff) as u32;
        if ((decoded >> DATA_BITS) as u16) != self.crc(source, id) {
            return None;
        }
        let block = self.block(id);
        let mut dot = 0.0;
        let mut energy = 0.0;
        for (sample, reference) in pcm[start..start + BLOCK].iter().zip(&block) {
            dot += sample[output] * reference[source];
            energy += sample[output] * sample[output];
        }
        let score = dot.abs() / ((BLOCK as f32 * LEVEL * LEVEL * 0.5 * energy).sqrt());
        (score >= MIN_TRACKING_SCORE).then_some(Detection {
            id,
            start,
            source,
            score,
            inverted: dot < 0.0,
        })
    }

    // Fit both source codes together so their finite cross-correlation is not
    // mistaken for leakage. Measure both outputs at the same captured frame.
    pub(super) fn fidelity(
        self,
        pcm: &[[f32; 2]],
        start: usize,
        output: usize,
        id: u32,
    ) -> Fidelity {
        let reference = self.block(id);
        let (mut ll, mut lr, mut rr, mut ly, mut ry, mut yy) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let mut clipped = 0;
        for (x, y) in reference.iter().zip(&pcm[start..start + BLOCK]) {
            let (l, r, y) = (f64::from(x[0]), f64::from(x[1]), f64::from(y[output]));
            ll += l * l;
            rr += r * r;
            lr += l * r;
            ly += l * y;
            ry += r * y;
            yy += y * y;
            clipped += u32::from(y.abs() >= 0.999);
        }
        let determinant = ll * rr - lr * lr;
        let gains = [
            (rr * ly - lr * ry) / determinant,
            (ll * ry - lr * ly) / determinant,
        ];
        let main_gain = gains[output].abs();
        let ratio = (gains[1 - output] / gains[output]).abs();
        let residual = (yy - gains[0] * ly - gains[1] * ry).max(0.0);
        let signal = gains[output].powi(2) * [ll, rr][output];
        Fidelity {
            separation_db: -20.0 * ratio.max(1e-8).log10(),
            gain_db: 20.0 * main_gain.max(1e-8).log10(),
            residual_db: 10.0 * (residual / signal).max(1e-16).log10(),
            clipped,
        }
    }
}

fn chip_product(pcm: &[[f32; 2]], start: usize, output: usize) -> f32 {
    pcm[start..start + CHIP]
        .iter()
        .zip(PULSE)
        .map(|(sample, weight)| sample[output] * weight)
        .sum()
}

fn sync_score(pcm: &[[f32; 2]], start: usize, output: usize, source: usize) -> f32 {
    let mut dot = 0.0;
    let mut energy = 0.0;
    for chip in 0..SYNC_BITS {
        let offset = start + chip * CHIP;
        let sign = if SYNC[source] & (1 << chip) == 0 {
            -1.0
        } else {
            1.0
        };
        dot += sign * chip_product(pcm, offset, output);
        energy += pcm[offset..offset + CHIP]
            .iter()
            .map(|sample| sample[output].powi(2))
            .sum::<f32>();
    }
    if energy > 1e-8 {
        dot / (energy * (SYNC_BITS * CHIP / 2) as f32).sqrt()
    } else {
        0.0
    }
}

#[derive(Debug)]
pub(super) struct Detection {
    pub(super) id: u32,
    pub(super) start: usize,
    pub(super) source: usize,
    pub(super) score: f32,
    pub(super) inverted: bool,
}

pub(super) struct Fidelity {
    pub(super) separation_db: f64,
    pub(super) gain_db: f64,
    pub(super) residual_db: f64,
    pub(super) clipped: u32,
}

pub(super) struct Generator {
    code: Code,
    block: [[f32; 2]; BLOCK],
    pub(super) frame: u64,
}

impl Generator {
    pub(super) fn new(code: Code) -> Self {
        Self {
            code,
            block: [[0.0; 2]; BLOCK],
            frame: 0,
        }
    }

    pub(super) fn fill(&mut self, pcm: &mut [[f32; 2]]) {
        for sample in pcm {
            let offset = self.frame as usize % BLOCK;
            if offset == 0 {
                self.block = self.code.block((self.frame / BLOCK as u64) as u32);
            }
            *sample = self.block[offset];
            self.frame += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(code: Code, blocks: usize) -> Vec<[f32; 2]> {
        let mut data = vec![[0.0; 2]; blocks * BLOCK];
        Generator::new(code).fill(&mut data);
        data
    }

    #[test]
    fn detects_unaligned_codes_after_gain_noise_and_channel_leakage() {
        let code = Code::new(42);
        let mut recording = vec![[0.0; 2]; 173];
        let mut original = pcm(code, 24);
        for (i, pair) in original.iter_mut().enumerate() {
            let [l, r] = *pair;
            let noise = (i as f32 * 0.29).sin() * 0.005;
            *pair = [0.7 * l + 0.07 * r + noise, 0.55 * r + 0.11 * l - noise];
        }
        recording.append(&mut original);
        for channel in 0..2 {
            let detections = code.decode(&recording, channel);
            assert_eq!(detections.len(), 24, "{detections:?}");
            for (id, result) in detections.iter().enumerate() {
                assert_eq!(
                    (result.id, result.start, result.source, result.inverted),
                    (id as u32, 173 + id * BLOCK, channel, false)
                );
            }
        }
        assert!(
            (code
                .fidelity(&recording, 173 + 3 * BLOCK, 0, 3)
                .separation_db
                - 20.0)
                .abs()
                < 0.5
        );
        assert!(
            (code
                .fidelity(&recording, 173 + 3 * BLOCK, 1, 3)
                .separation_db
                - 13.98)
                .abs()
                < 0.5
        );
    }

    #[test]
    fn exposes_deleted_duplicated_and_swapped_audio_even_without_silence() {
        let code = Code::new(137);
        let mut recording = pcm(code, 8);
        let duplicate: Vec<_> = recording[4 * BLOCK..5 * BLOCK].to_vec();
        recording.splice(5 * BLOCK..5 * BLOCK, duplicate);
        recording.drain(2 * BLOCK..3 * BLOCK);
        recording.iter_mut().for_each(|pair| pair.swap(0, 1));
        let found = code.decode(&recording, 0);
        assert!(found.iter().all(|block| block.source == 1));
        assert_eq!(
            found.iter().map(|block| block.id).collect::<Vec<_>>(),
            [0, 1, 3, 4, 4, 5, 6, 7]
        );
    }

    #[test]
    fn tracks_fractional_delay_and_drift_across_code_boundaries() {
        let code = Code::new(73);
        let original = pcm(code, 101);
        let mut recording = Vec::new();
        for index in 0..(BLOCK * 100 + 50) {
            let source = index as f64 / 1.0001 - 17.4;
            if source < 0.0 {
                recording.push([0.0; 2]);
                continue;
            }
            let previous = source as usize;
            let fraction = (source - previous as f64) as f32;
            recording.push(std::array::from_fn(|c| {
                original[previous][c] * (1.0 - fraction) + original[previous + 1][c] * fraction
            }));
        }
        for channel in 0..2 {
            let detected = code.decode(&recording, channel);
            assert!(detected.len() >= 100);
            for (id, block) in detected.iter().take(100).enumerate() {
                let position = (id * BLOCK) as f64 * 1.0001 + 17.4;
                assert_eq!(block.id, id as u32);
                assert!((block.start as f64 - position).abs() <= 1.0);
            }
        }
    }

    #[test]
    fn ignores_continuous_sine_impulse_and_codes_from_another_run() {
        let mut noise: Vec<_> = (0..5_000)
            .map(|i| [(i as f32 * 0.034).sin() * 0.09; 2])
            .collect();
        noise[625] = [0.9, -0.9];
        let code = Code::new(137);
        assert!(code.decode(&noise, 0).is_empty());
        assert!(code.decode(&pcm(Code::new(42), 16), 1).is_empty());
    }
}
