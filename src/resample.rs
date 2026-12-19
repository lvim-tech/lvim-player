//! Making a source's frames fit the output: its channels, then its rate.

/// `frames` (interleaved, `from` channels) as `to` channels. Mono goes to every channel; more channels than
/// wanted are averaged down to mono, or the first ones kept for stereo and up (front left and right lead in
/// every common layout); missing ones are silent.
pub fn remap(frames: &[f32], from: usize, to: usize) -> Vec<f32> {
    let (from, to) = (from.max(1), to.max(1));
    let mut out = Vec::with_capacity(frames.len() / from * to);
    for f in frames.chunks_exact(from) {
        if from == 1 {
            out.extend(std::iter::repeat_n(f[0], to));
        } else if to == 1 {
            out.push(f.iter().sum::<f32>() / from as f32);
        } else {
            out.extend((0..to).map(|c| f.get(c).copied().unwrap_or(0.0)));
        }
    }
    out
}

/// Linear interpolation from one rate to another, carried over from one block to the next so the joins do not
/// click. Not a studio resampler; for a preview the difference is not audible, and it costs nothing.
pub struct Linear {
    channels: usize,
    /// input frames per output frame
    step: f64,
    /// where the next output frame falls, counted from `prev`
    pos: f64,
    prev: Vec<f32>,
    primed: bool,
}

impl Linear {
    pub fn new(from: u32, to: u32, channels: usize) -> Self {
        Linear { channels: channels.max(1), step: from as f64 / to.max(1) as f64, pos: 0.0, prev: vec![0.0; channels.max(1)], primed: false }
    }

    pub fn is_identity(&self) -> bool {
        (self.step - 1.0).abs() < f64::EPSILON
    }

    /// Forget the past (after a seek).
    pub fn reset(&mut self) {
        self.pos = 0.0;
        self.primed = false;
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let ch = self.channels;
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        // the very first frame is the starting point and nothing comes before it
        let mut block = input;
        if !self.primed {
            if block.len() < ch {
                return;
            }
            self.prev.copy_from_slice(&block[..ch]);
            block = &block[ch..];
            self.primed = true;
        }
        let n = block.len() / ch;
        if n == 0 {
            return;
        }
        // position 0 is `prev`, position k (1..=n) is frame k-1 of the block
        let at = |k: usize, c: usize, prev: &[f32]| if k == 0 { prev[c] } else { block[(k - 1) * ch + c] };
        while self.pos < n as f64 {
            let i = self.pos.floor() as usize;
            let t = (self.pos - i as f64) as f32;
            for c in 0..ch {
                let (a, b) = (at(i, c, &self.prev), at(i + 1, c, &self.prev));
                out.push(a + (b - a) * t);
            }
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev.copy_from_slice(&block[(n - 1) * ch..n * ch]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_fills_every_channel_and_many_come_down() {
        assert_eq!(remap(&[0.5, -0.5], 1, 2), vec![0.5, 0.5, -0.5, -0.5]);
        assert_eq!(remap(&[1.0, 0.0, 0.0, 1.0], 2, 1), vec![0.5, 0.5]);
        assert_eq!(remap(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 6, 2), vec![1.0, 2.0]);
        assert_eq!(remap(&[1.0, 2.0], 2, 3), vec![1.0, 2.0, 0.0]);
    }

    /// The number of frames follows the ratio, across blocks of any size, and a ramp stays a ramp (no clicks at
    /// the joins).
    #[test]
    fn the_rate_changes_and_the_joins_are_smooth() {
        for (from, to) in [(44_100u32, 48_000u32), (48_000, 44_100), (22_050, 48_000)] {
            let mut r = Linear::new(from, to, 1);
            let input: Vec<f32> = (0..from).map(|i| i as f32 / from as f32).collect();
            let mut out = Vec::new();
            for block in input.chunks(997) {
                r.process(block, &mut out);
            }
            let want = to as f64;
            assert!((out.len() as f64 - want).abs() <= 2.0, "{from}->{to}: {} frames for {want}", out.len());
            for w in out.windows(2) {
                let d = w[1] - w[0];
                // a ramp of 1/from a frame comes out as a ramp of 1/to a frame
                assert!(d > 0.0 && d < 1.5 / to as f32, "{from}->{to}: a jump of {d}");
            }
        }
    }

    #[test]
    fn the_same_rate_is_passed_through() {
        let mut r = Linear::new(48_000, 48_000, 2);
        let mut out = Vec::new();
        r.process(&[1.0, 2.0, 3.0, 4.0], &mut out);
        assert_eq!(out, vec![1.0, 2.0, 3.0, 4.0]);
    }
}
