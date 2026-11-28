//! Microsoft ADPCM (WAVE_FORMAT_ADPCM, tag 2), what Windows' ACM decodes for waveOut: blocks
//! of 4-bit differences, each block starting with the predictor, step and two samples per
//! channel. POD's video sound is in this format.

/// How the step size changes after each nibble.
const ADAPTATION: [i32; 16] = [
    230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230,
];

/// The standard predictor coefficient pairs (a file may add its own after them).
const STANDARD_COEFS: [(i32, i32); 7] = [
    (256, 0),
    (512, -256),
    (0, 0),
    (192, 64),
    (240, 0),
    (460, -208),
    (392, -232),
];

/// A stream's format: from its WAVEFORMATEX and the ADPCM extension after it.
#[derive(Clone, Debug)]
pub struct Format {
    pub channels: usize,
    pub block_align: usize,
    pub samples_per_block: usize,
    coefs: Vec<(i32, i32)>,
}

impl Format {
    /// The format from the bytes of an ADPCMWAVEFORMAT (WAVEFORMATEX, cbSize, samples per
    /// block, coefficient count, coefficient pairs); None if it is not a usable one.
    pub fn parse(f: &[u8]) -> Option<Format> {
        let u16_at = |at: usize| f.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        if u16_at(0)? != 2 {
            return None;
        }
        let channels = u16_at(2)? as usize;
        let block_align = u16_at(12)? as usize;
        let samples_per_block = u16_at(18)? as usize;
        let n = u16_at(20)? as usize;
        let mut coefs: Vec<(i32, i32)> = (0..n)
            .map_while(|k| {
                let a = u16_at(22 + 4 * k)? as i16 as i32;
                let b = u16_at(24 + 4 * k)? as i16 as i32;
                Some((a, b))
            })
            .collect();
        if coefs.len() < STANDARD_COEFS.len() {
            coefs = STANDARD_COEFS.to_vec();
        }
        let header = 7 * channels;
        let ok = (1..=2).contains(&channels)
            && block_align > header
            && samples_per_block >= 2
            && (samples_per_block - 2) * channels <= (block_align - header) * 2;
        ok.then_some(Format {
            channels,
            block_align,
            samples_per_block,
            coefs,
        })
    }

    /// Decode blocks into 16-bit samples, channels interleaved; of a cut-off block at the end
    /// what is there (as FFmpeg).
    pub fn decode(&self, data: &[u8]) -> Vec<i16> {
        let mut out = Vec::with_capacity(
            data.len() / self.block_align * self.samples_per_block * self.channels,
        );
        for block in data.chunks(self.block_align) {
            if block.len() < 7 * self.channels {
                break;
            }
            self.decode_block(block, &mut out);
        }
        out
    }

    fn decode_block(&self, b: &[u8], out: &mut Vec<i16>) {
        let ch = self.channels;
        let i16_at = |at: usize| i16::from_le_bytes([b[at], b[at + 1]]) as i32;
        // header: predictor per channel, then step, sample 1, sample 2 (each per channel)
        let mut coef = [(0, 0); 2];
        let mut delta = [0i32; 2];
        let mut s1 = [0i32; 2];
        let mut s2 = [0i32; 2];
        for c in 0..ch {
            coef[c] = self.coefs[(b[c] as usize).min(self.coefs.len() - 1)];
            delta[c] = i16_at(ch + 2 * c);
            s1[c] = i16_at(3 * ch + 2 * c);
            s2[c] = i16_at(5 * ch + 2 * c);
        }
        for c in 0..ch {
            out.push(s2[c] as i16);
        }
        for c in 0..ch {
            out.push(s1[c] as i16);
        }
        // nibbles, high one first; in stereo left then right
        let nibbles = b[7 * ch..]
            .iter()
            .flat_map(|&v| [v >> 4, v & 15])
            .take((self.samples_per_block - 2) * ch);
        for (k, n) in nibbles.enumerate() {
            let c = k % ch;
            let signed = ((n as i32) << 28) >> 28;
            // C division (toward zero), as Microsoft's decoder and FFmpeg
            let pred = (s1[c] * coef[c].0 + s2[c] * coef[c].1) / 256 + signed * delta[c];
            let sample = pred.clamp(-32768, 32767);
            s2[c] = s1[c];
            s1[c] = sample;
            out.push(sample as i16);
            delta[c] = (ADAPTATION[n as usize] * delta[c] >> 8).max(16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mono ADPCM format: blocks of `block_align` bytes holding `samples_per_block` samples.
    fn mono(block_align: u16, samples_per_block: u16) -> Vec<u8> {
        let mut f = Vec::new();
        for v in [2u16, 1] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(&22050u32.to_le_bytes());
        f.extend_from_slice(&11025u32.to_le_bytes());
        for v in [block_align, 4, 32, samples_per_block, 7] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        for (a, b) in STANDARD_COEFS {
            f.extend_from_slice(&(a as i16).to_le_bytes());
            f.extend_from_slice(&(b as i16).to_le_bytes());
        }
        f
    }

    #[test]
    fn header_samples_then_prediction() {
        let fmt = Format::parse(&mono(9, 6)).unwrap();
        // predictor 1 (2*s1 - s2), step 16, sample 1 = 100, sample 2 = 50; nibbles 0, 1, -1, 0
        let mut block = vec![1u8];
        for v in [16i16, 100, 50] {
            block.extend_from_slice(&v.to_le_bytes());
        }
        block.extend_from_slice(&[0x01, 0xf0]);
        let pcm = fmt.decode(&block);
        // 50, 100 from the header; then 150 (+0), 200 + 16 = 216 (+1 step), then
        // 2*216 - 150 - 16 = 266 (-1 step at 16), then 2*266 - 216 = 316
        assert_eq!(pcm, vec![50, 100, 150, 216, 266, 316]);
    }

    #[test]
    fn bad_formats_and_cut_blocks() {
        assert!(Format::parse(&[1, 0, 1, 0]).is_none());
        assert!(Format::parse(&mono(9, 100)).is_none());
        let fmt = Format::parse(&mono(9, 6)).unwrap();
        assert!(fmt.decode(&[1, 2, 3]).is_empty());
        // a block cut after its header: the two header samples
        assert_eq!(fmt.decode(&[1, 16, 0, 100, 0, 50, 0]), vec![50, 100]);
    }
}
