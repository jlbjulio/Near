/// Re-blocks a stream of fixed-size frames (e.g. 480 samples per 10 ms) into blocks of another size (a model hop)
/// and back. Per frame: `push_input` once, then `pop_block` / `push_block` while a block is available, then
/// `pop_output` once. The output starts with `latency_samples()` zeros (hop - gcd(frame_size, hop), the least that
/// keeps a full frame always ready), so the round trip adds exactly that delay. No allocation per call; one caller at
/// a time. Wrong lengths or calls out of that order panic.
pub struct FrameFifo {
    frame_size: usize,
    hop: usize,
    latency: usize,
    input: Vec<f32>,
    output: Vec<f32>,
    input_count: usize,
    output_count: usize,
}

impl FrameFifo {
    /// `frame_size`: samples per `push_input` / `pop_output` call; `hop`: samples per `pop_block` / `push_block`.
    pub fn new(frame_size: usize, hop: usize) -> Self {
        assert!(frame_size >= 1 && hop >= 1, "Frame size and hop must be positive.");
        let latency = hop - gcd(frame_size, hop);
        Self {
            frame_size,
            hop,
            latency,
            input: vec![0.0; frame_size + hop],
            output: vec![0.0; latency + frame_size + hop],
            input_count: 0,
            output_count: latency,
        }
    }

    pub fn frame_size(&self) -> usize {
        self.frame_size
    }

    pub fn hop(&self) -> usize {
        self.hop
    }

    /// Delay added by the re-blocking, in samples.
    pub fn latency_samples(&self) -> usize {
        self.latency
    }

    /// Appends one input frame (`frame_size()` samples).
    pub fn push_input(&mut self, frame: &[f32]) {
        assert!(frame.len() == self.frame_size, "push_input takes frame_size samples.");
        self.input[self.input_count..self.input_count + self.frame_size].copy_from_slice(frame);
        self.input_count += self.frame_size;
    }

    /// Moves the next `hop()` input samples into block; false when fewer are buffered.
    pub fn pop_block(&mut self, block: &mut [f32]) -> bool {
        assert!(block.len() == self.hop, "pop_block writes hop samples.");
        if self.input_count < self.hop {
            return false;
        }
        block.copy_from_slice(&self.input[..self.hop]);
        self.input_count -= self.hop;
        self.input.copy_within(self.hop..self.hop + self.input_count, 0);
        true
    }

    /// Appends one processed block (`hop()` samples).
    pub fn push_block(&mut self, block: &[f32]) {
        assert!(block.len() == self.hop, "push_block takes hop samples.");
        self.output[self.output_count..self.output_count + self.hop].copy_from_slice(block);
        self.output_count += self.hop;
    }

    /// Moves the next `frame_size()` processed samples into frame.
    pub fn pop_output(&mut self, frame: &mut [f32]) {
        assert!(frame.len() == self.frame_size, "pop_output writes frame_size samples.");
        assert!(self.output_count >= self.frame_size, "pop_output needs every available block processed first.");
        frame.copy_from_slice(&self.output[..self.frame_size]);
        self.output_count -= self.frame_size;
        self.output.copy_within(self.frame_size..self.frame_size + self.output_count, 0);
    }
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}
