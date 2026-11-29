//! The single float -> 16-bit conversion at the end of the mic pipeline.

const KNEE: f32 = 0.70794578; // -3 dBFS
const HEADROOM: f32 = 1.0 - KNEE;
const FULL_SCALE: f32 = 32767.0;

/// Samples up to the knee (-3 dBFS) pass unchanged; above it a tanh curve bends them smoothly towards full scale
/// (value and slope match at the knee, so no kink), and the output never reaches 0 dBFS, so decoder overshoot, make-up
/// gain or denoiser peaks are never hard-clipped. Memoryless: no latency, no pumping. Speech normally peaks below
/// -3 dBFS, so it stays untouched. Rounds half to even.
pub fn to_pcm16(sample: f32) -> i16 {
    let magnitude = sample.abs();
    let sample = if magnitude > KNEE { (KNEE + HEADROOM * ((magnitude - KNEE) / HEADROOM).tanh()).copysign(sample) } else { sample };
    (sample * FULL_SCALE).round_ties_even() as i16
}

#[cfg(test)]
mod tests {
    use super::to_pcm16;

    #[test]
    fn limits_softly_above_the_knee() {
        assert_eq!(to_pcm16(0.0), 0);
        assert_eq!(to_pcm16(0.5), 16384); // 16383.5, half to even
        assert_eq!(to_pcm16(-0.25), -8192); // -8191.75
        assert_eq!(to_pcm16(0.7), 22937); // below the knee: unchanged
        assert!(to_pcm16(1.0) < 32767 && to_pcm16(1.0) > 30000);
        assert_eq!((to_pcm16(100.0), to_pcm16(-100.0)), (32767, -32767)); // saturates symmetrically, no wrap
        assert!(to_pcm16(0.9) > to_pcm16(0.8)); // still monotonic
    }
}
