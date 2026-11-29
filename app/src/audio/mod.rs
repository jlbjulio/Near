//! Audio: ear pause, conversation ducking, the low-latency keep-alive, the AirPods mic pipeline (stereo mic and HD
//! voice), the virtual mic client and the mixer.
pub mod conversation_ducker;
pub mod ear_pause;
mod ffmpeg;
mod hands_free_watch;
pub mod low_latency_keep_alive;
pub mod mic_catalog;
pub mod mic_pipeline;
pub mod mixer;
mod near_native;
mod virtual_mic;
mod voice_decoder;
mod voice_encoder;
