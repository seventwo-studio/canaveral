/// Input generation and delta debugging shared by the wire property suites.
pub struct Generator(u64);

impl Generator {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn sample(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((value ^ (value >> 31)) % bound as u64) as usize
    }

    pub fn bytes(&mut self, length: usize) -> Vec<u8> {
        (0..length).map(|_| self.sample(256) as u8).collect()
    }
}

/// Remove any region which preserves failure, then reduce the stride.
/// A failure at an interior byte can shrink to that byte alone.
pub fn shrink(
    mut data: Vec<u8>,
    mut stride: usize,
    mut fails: impl FnMut(&[u8], usize) -> bool,
) -> (Vec<u8>, usize) {
    loop {
        let start = (data.len(), stride);
        let mut partitions = 2;
        while !data.is_empty() {
            let width = data.len().div_ceil(partitions);
            let mut reduced = false;
            for offset in (0..data.len()).step_by(width) {
                let mut candidate = data.clone();
                candidate.drain(offset..(offset + width).min(data.len()));
                if fails(&candidate, stride) {
                    data = candidate;
                    partitions = partitions.saturating_sub(1).max(2);
                    reduced = true;
                    break;
                }
            }
            if !reduced {
                if width == 1 {
                    break;
                }
                partitions = (partitions * 2).min(data.len());
            }
        }
        let mut step = stride.saturating_sub(1);
        while step > 0 {
            if stride > step && fails(&data, stride - step) {
                stride -= step;
            }
            step /= 2;
        }
        if start == (data.len(), stride) {
            return (data, stride);
        }
    }
}

pub fn seeds(configured: Option<u64>, entropy: u64) -> Vec<u64> {
    configured.map_or_else(|| vec![1729, 0x5EED, entropy], |seed| vec![seed])
}
