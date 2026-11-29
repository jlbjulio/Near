const SIN60: f32 = 0.866025403784438647;
const COS72: f32 = 0.309016994374947424;
const COS144: f32 = -0.809016994374947424;
const SIN72: f32 = 0.951056516295153572;
const SIN144: f32 = 0.587785252292473129;

/// Real FFT of an even size whose half factors into 2, 3 and 5 (e.g. 960, 1024, 512, 480). Mixed-radix Stockham
/// complex FFT of size/2 (radix 4, 2, 3, 5) plus the usual split step for real input.
/// Spectrum layout: `bins()` = size/2 + 1 complex bins, interleaved (re, im), so size + 2 floats.
/// `forward` is unnormalized (X[k] = sum x[n] e^(-2 pi i k n / N)); `inverse` scales by 1/N, so
/// inverse(forward(x)) == x. The imaginary parts of bin 0 and bin N/2 are ignored by `inverse`.
/// No allocation per call; one caller at a time (holds scratch buffers).
pub struct RealFft {
    size: usize,
    half: usize,
    radix: Vec<usize>,
    twiddle_offset: Vec<usize>,
    twiddles: Vec<f32>,
    split: Vec<f32>,
    buffer_a: Vec<f32>,
    buffer_b: Vec<f32>,
}

impl RealFft {
    /// Panics when size is odd, below 2, or size / 2 does not factor into 2, 3 and 5.
    pub fn new(size: usize) -> Self {
        assert!(size >= 2 && size % 2 == 0, "FFT size must be even and at least 2.");
        let half = size / 2;

        let mut radix = Vec::new();
        let mut rest = half;
        for p in [4, 2, 3, 5] {
            while rest % p == 0 {
                radix.push(p);
                rest /= p;
            }
        }
        assert!(rest == 1, "FFT size / 2 must factor into 2, 3 and 5.");

        // Stage twiddles: for stage length len and radix p (m = len / p), w^(r * j) with w = e^(-2 pi i / len),
        // stored per j as r = 1..p-1, interleaved (re, im).
        let mut twiddle_offset = vec![0; radix.len()];
        let mut count = 0;
        let mut len = half;
        for (stage, &p) in radix.iter().enumerate() {
            twiddle_offset[stage] = count;
            count += 2 * (len - len / p);
            len /= p;
        }
        let mut twiddles = Vec::with_capacity(count);
        len = half;
        for &p in &radix {
            let m = len / p;
            for j in 0..m {
                for r in 1..p {
                    let angle = -2.0 * std::f64::consts::PI * r as f64 * j as f64 / len as f64;
                    twiddles.push(angle.cos() as f32);
                    twiddles.push(angle.sin() as f32);
                }
            }
            len = m;
        }

        // Split step twiddles e^(-2 pi i k / N), k = 0..N/2-1.
        let mut split = vec![0f32; 2 * half];
        for k in 0..half {
            let angle = -2.0 * std::f64::consts::PI * k as f64 / size as f64;
            split[2 * k] = angle.cos() as f32;
            split[2 * k + 1] = angle.sin() as f32;
        }
        Self {
            size,
            half,
            radix,
            twiddle_offset,
            twiddles,
            split,
            buffer_a: vec![0.0; 2 * half],
            buffer_b: vec![0.0; 2 * half],
        }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn bins(&self) -> usize {
        self.half + 1
    }

    /// Transforms `size()` samples into `bins()` interleaved complex bins.
    pub fn forward(&mut self, input: &[f32], spectrum: &mut [f32]) {
        assert!(
            input.len() == self.size && spectrum.len() == self.size + 2,
            "forward needs size input samples and size + 2 spectrum floats."
        );
        let h = self.half;
        // z[k] = x[2k] + i x[2k+1] is exactly the interleaved input.
        self.buffer_a.copy_from_slice(input);
        let z = if self.transform() { &self.buffer_a } else { &self.buffer_b };
        let s = spectrum;
        let w = &self.split;
        s[0] = z[0] + z[1];
        s[1] = 0.0;
        s[2 * h] = z[0] - z[1];
        s[2 * h + 1] = 0.0;
        for k in 1..h {
            let (zr, zi) = (z[2 * k], z[2 * k + 1]);
            let (cr, ci) = (z[2 * (h - k)], -z[2 * (h - k) + 1]);
            // Fe = (Z[k] + conj Z[h-k]) / 2, Fo = (Z[k] - conj Z[h-k]) / 2i, X = Fe + w Fo.
            let (er, ei) = (0.5 * (zr + cr), 0.5 * (zi + ci));
            let (or, oi) = (0.5 * (zi - ci), -0.5 * (zr - cr));
            let (wr, wi) = (w[2 * k], w[2 * k + 1]);
            s[2 * k] = er + wr * or - wi * oi;
            s[2 * k + 1] = ei + wr * oi + wi * or;
        }
    }

    /// Transforms `bins()` interleaved complex bins back into `size()` samples (1/N).
    pub fn inverse(&mut self, spectrum: &[f32], output: &mut [f32]) {
        assert!(
            output.len() == self.size && spectrum.len() == self.size + 2,
            "inverse needs size + 2 spectrum floats and size output samples."
        );
        let h = self.half;
        let s = spectrum;
        {
            let a = &mut self.buffer_a;
            let w = &self.split;
            // Z[k] = Fe + i Fo with Fe = (X[k] + conj X[h-k]) / 2, Fo = conj(w) (X[k] - conj X[h-k]) / 2.
            // The inverse complex FFT runs as conj(FFT(conj Z)), so conj Z is stored here. Bins 0 and N/2 are real.
            a[0] = 0.5 * (s[0] + s[2 * h]);
            a[1] = -0.5 * (s[0] - s[2 * h]);
            for k in 1..h {
                let (xr, xi) = (s[2 * k], s[2 * k + 1]);
                let (cr, ci) = (s[2 * (h - k)], -s[2 * (h - k) + 1]);
                let (er, ei) = (0.5 * (xr + cr), 0.5 * (xi + ci));
                let (dr, di) = (0.5 * (xr - cr), 0.5 * (xi - ci));
                let (wr, wi) = (w[2 * k], -w[2 * k + 1]);
                let (or, oi) = (wr * dr - wi * di, wr * di + wi * dr);
                a[2 * k] = er - oi;
                a[2 * k + 1] = -(ei + or);
            }
        }
        let z = if self.transform() { &self.buffer_a } else { &self.buffer_b };
        let scale = 1.0 / h as f32;
        for k in 0..h {
            output[2 * k] = z[2 * k] * scale;
            output[2 * k + 1] = -z[2 * k + 1] * scale;
        }
    }

    /// Forward complex FFT of size N/2 on buffer A (interleaved), using buffer B as scratch; true when the result
    /// ends in buffer A.
    fn transform(&mut self) -> bool {
        let mut len = self.half;
        let mut stride = 1;
        let mut in_a = true;
        for (stage, &p) in self.radix.iter().enumerate() {
            let m = len / p;
            let tw = &self.twiddles[self.twiddle_offset[stage]..];
            let (x, y) = if in_a {
                (self.buffer_a.as_ptr(), self.buffer_b.as_mut_ptr())
            } else {
                (self.buffer_b.as_ptr(), self.buffer_a.as_mut_ptr())
            };
            // SAFETY: x and y are the two distinct 2 * half buffers; every index below is < 2 * half
            // (q + s (j + k m) and q + s (p j + r) stay below s * len = half) and tw holds this stage's twiddles.
            unsafe {
                match p {
                    4 => radix4(x, y, stride, m, tw.as_ptr()),
                    2 => radix2(x, y, stride, m, tw.as_ptr()),
                    3 => radix3(x, y, stride, m, tw.as_ptr()),
                    _ => radix5(x, y, stride, m, tw.as_ptr()),
                }
            }
            in_a = !in_a;
            len = m;
            stride *= p;
        }
        in_a
    }
}

// Stockham stage: inputs x[q + s (j + k m)], outputs y[q + s (p j + r)] = DFT_p(inputs)[r] * w^(r j).

unsafe fn radix2(x: *const f32, y: *mut f32, s: usize, m: usize, tw: *const f32) {
    let sm = s * m;
    unsafe {
        for j in 0..m {
            let (w1r, w1i) = (*tw.add(2 * j), *tw.add(2 * j + 1));
            let i0 = x.add(2 * s * j);
            let o0 = y.add(2 * s * 2 * j);
            for q in 0..s {
                let a = i0.add(2 * q);
                let o = o0.add(2 * q);
                let (a0r, a0i) = (*a, *a.add(1));
                let (a1r, a1i) = (*a.add(2 * sm), *a.add(2 * sm + 1));
                *o = a0r + a1r;
                *o.add(1) = a0i + a1i;
                let (dr, di) = (a0r - a1r, a0i - a1i);
                *o.add(2 * s) = dr * w1r - di * w1i;
                *o.add(2 * s + 1) = dr * w1i + di * w1r;
            }
        }
    }
}

unsafe fn radix3(x: *const f32, y: *mut f32, s: usize, m: usize, tw: *const f32) {
    let sm = s * m;
    unsafe {
        for j in 0..m {
            let (w1r, w1i) = (*tw.add(4 * j), *tw.add(4 * j + 1));
            let (w2r, w2i) = (*tw.add(4 * j + 2), *tw.add(4 * j + 3));
            let i0 = x.add(2 * s * j);
            let o0 = y.add(2 * s * 3 * j);
            for q in 0..s {
                let a = i0.add(2 * q);
                let o = o0.add(2 * q);
                let (a0r, a0i) = (*a, *a.add(1));
                let (a1r, a1i) = (*a.add(2 * sm), *a.add(2 * sm + 1));
                let (a2r, a2i) = (*a.add(4 * sm), *a.add(4 * sm + 1));
                let (t1r, t1i) = (a1r + a2r, a1i + a2i);
                let (t2r, t2i) = (a1r - a2r, a1i - a2i);
                let (m1r, m1i) = (a0r - 0.5 * t1r, a0i - 0.5 * t1i);
                let (m2r, m2i) = (SIN60 * t2i, -SIN60 * t2r);
                *o = a0r + t1r;
                *o.add(1) = a0i + t1i;
                let (y1r, y1i) = (m1r + m2r, m1i + m2i);
                let (y2r, y2i) = (m1r - m2r, m1i - m2i);
                *o.add(2 * s) = y1r * w1r - y1i * w1i;
                *o.add(2 * s + 1) = y1r * w1i + y1i * w1r;
                *o.add(4 * s) = y2r * w2r - y2i * w2i;
                *o.add(4 * s + 1) = y2r * w2i + y2i * w2r;
            }
        }
    }
}

unsafe fn radix4(x: *const f32, y: *mut f32, s: usize, m: usize, tw: *const f32) {
    let sm = s * m;
    unsafe {
        for j in 0..m {
            let (w1r, w1i) = (*tw.add(6 * j), *tw.add(6 * j + 1));
            let (w2r, w2i) = (*tw.add(6 * j + 2), *tw.add(6 * j + 3));
            let (w3r, w3i) = (*tw.add(6 * j + 4), *tw.add(6 * j + 5));
            let i0 = x.add(2 * s * j);
            let o0 = y.add(2 * s * 4 * j);
            for q in 0..s {
                let a = i0.add(2 * q);
                let o = o0.add(2 * q);
                let (a0r, a0i) = (*a, *a.add(1));
                let (a1r, a1i) = (*a.add(2 * sm), *a.add(2 * sm + 1));
                let (a2r, a2i) = (*a.add(4 * sm), *a.add(4 * sm + 1));
                let (a3r, a3i) = (*a.add(6 * sm), *a.add(6 * sm + 1));
                let (t0r, t0i) = (a0r + a2r, a0i + a2i);
                let (t1r, t1i) = (a0r - a2r, a0i - a2i);
                let (t2r, t2i) = (a1r + a3r, a1i + a3i);
                let (t3r, t3i) = (a1i - a3i, a3r - a1r); // (a1 - a3) * -i
                *o = t0r + t2r;
                *o.add(1) = t0i + t2i;
                let (y1r, y1i) = (t1r + t3r, t1i + t3i);
                let (y2r, y2i) = (t0r - t2r, t0i - t2i);
                let (y3r, y3i) = (t1r - t3r, t1i - t3i);
                *o.add(2 * s) = y1r * w1r - y1i * w1i;
                *o.add(2 * s + 1) = y1r * w1i + y1i * w1r;
                *o.add(4 * s) = y2r * w2r - y2i * w2i;
                *o.add(4 * s + 1) = y2r * w2i + y2i * w2r;
                *o.add(6 * s) = y3r * w3r - y3i * w3i;
                *o.add(6 * s + 1) = y3r * w3i + y3i * w3r;
            }
        }
    }
}

unsafe fn radix5(x: *const f32, y: *mut f32, s: usize, m: usize, tw: *const f32) {
    let sm = s * m;
    unsafe {
        for j in 0..m {
            let w = tw.add(8 * j);
            let i0 = x.add(2 * s * j);
            let o0 = y.add(2 * s * 5 * j);
            for q in 0..s {
                let a = i0.add(2 * q);
                let o = o0.add(2 * q);
                let (a0r, a0i) = (*a, *a.add(1));
                let (a1r, a1i) = (*a.add(2 * sm), *a.add(2 * sm + 1));
                let (a2r, a2i) = (*a.add(4 * sm), *a.add(4 * sm + 1));
                let (a3r, a3i) = (*a.add(6 * sm), *a.add(6 * sm + 1));
                let (a4r, a4i) = (*a.add(8 * sm), *a.add(8 * sm + 1));
                let (t1r, t1i) = (a1r + a4r, a1i + a4i);
                let (t2r, t2i) = (a2r + a3r, a2i + a3i);
                let (t3r, t3i) = (a1r - a4r, a1i - a4i);
                let (t4r, t4i) = (a2r - a3r, a2i - a3i);
                let (m1r, m1i) = (a0r + COS72 * t1r + COS144 * t2r, a0i + COS72 * t1i + COS144 * t2i);
                let (m2r, m2i) = (a0r + COS144 * t1r + COS72 * t2r, a0i + COS144 * t1i + COS72 * t2i);
                // n = -i (u): (ur, ui) -> (ui, -ur)
                let (u1r, u1i) = (SIN72 * t3r + SIN144 * t4r, SIN72 * t3i + SIN144 * t4i);
                let (u2r, u2i) = (SIN144 * t3r - SIN72 * t4r, SIN144 * t3i - SIN72 * t4i);
                let (n1r, n1i) = (u1i, -u1r);
                let (n2r, n2i) = (u2i, -u2r);
                *o = a0r + t1r + t2r;
                *o.add(1) = a0i + t1i + t2i;
                let (y1r, y1i) = (m1r + n1r, m1i + n1i);
                let (y2r, y2i) = (m2r + n2r, m2i + n2i);
                let (y3r, y3i) = (m2r - n2r, m2i - n2i);
                let (y4r, y4i) = (m1r - n1r, m1i - n1i);
                *o.add(2 * s) = y1r * *w - y1i * *w.add(1);
                *o.add(2 * s + 1) = y1r * *w.add(1) + y1i * *w;
                *o.add(4 * s) = y2r * *w.add(2) - y2i * *w.add(3);
                *o.add(4 * s + 1) = y2r * *w.add(3) + y2i * *w.add(2);
                *o.add(6 * s) = y3r * *w.add(4) - y3i * *w.add(5);
                *o.add(6 * s + 1) = y3r * *w.add(5) + y3i * *w.add(4);
                *o.add(8 * s) = y4r * *w.add(6) - y4i * *w.add(7);
                *o.add(8 * s + 1) = y4r * *w.add(7) + y4i * *w.add(6);
            }
        }
    }
}
