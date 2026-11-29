use std::f64::consts::PI;

/// Second-order IIR filter, RBJ Audio EQ Cookbook coefficients, transposed direct form II. Shelves take Q like the
/// other shapes (Q = 0.7071 equals the cookbook's shelf slope S = 1). `process` works in place on any block length.
/// No allocation per call; one caller at a time.
#[derive(Clone, Debug)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: (b0 / a0) as f32,
            b1: (b1 / a0) as f32,
            b2: (b2 / a0) as f32,
            a1: (a1 / a0) as f32,
            a2: (a2 / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn low_pass(sample_rate: f32, frequency: f32, q: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        Self::new((1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    pub fn high_pass(sample_rate: f32, frequency: f32, q: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        Self::new((1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    pub fn peaking(sample_rate: f32, frequency: f32, q: f32, gain_db: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        let a = 10f64.powf(gain_db as f64 / 40.0);
        Self::new(1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a)
    }

    pub fn high_shelf(sample_rate: f32, frequency: f32, q: f32, gain_db: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        let a = 10f64.powf(gain_db as f64 / 40.0);
        let k = 2.0 * a.sqrt() * alpha;
        Self::new(
            a * ((a + 1.0) + (a - 1.0) * cos + k),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - k),
            (a + 1.0) - (a - 1.0) * cos + k,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - k,
        )
    }

    /// Filters the samples in place.
    pub fn process(&mut self, samples: &mut [f32]) {
        let (mut z1, mut z2) = (self.z1, self.z2);
        for s in samples.iter_mut() {
            let x = *s;
            let y = self.b0 * x + z1;
            z1 = self.b1 * x - self.a1 * y + z2;
            z2 = self.b2 * x - self.a2 * y;
            *s = y;
        }
        // Flush denormals once per block (digital silence after a gate would otherwise decay into them).
        self.z1 = if z1.abs() < 1e-25 { 0.0 } else { z1 };
        self.z2 = if z2.abs() < 1e-25 { 0.0 } else { z2 };
    }
}

fn angle(sample_rate: f32, frequency: f32, q: f32) -> (f64, f64) {
    let w0 = 2.0 * PI * frequency as f64 / sample_rate as f64;
    (w0.cos(), w0.sin() / (2.0 * q as f64))
}
