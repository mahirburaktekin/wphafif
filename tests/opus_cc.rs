//! The call codec (libopus, built by vendor/opusic-sys with `cc`, no CMake)
//! links and round-trips a 20 ms frame at 16 kHz.
use opusic_sys::*;

#[test]
fn libopus_round_trip() {
    unsafe {
        let mut err = 0;
        let enc = opus_encoder_create(16_000, 1, OPUS_APPLICATION_VOIP, &mut err);
        assert_eq!(err, OPUS_OK);
        let dec = opus_decoder_create(16_000, 1, &mut err);
        assert_eq!(err, OPUS_OK);
        let pcm: Vec<i16> = (0..320).map(|i| ((i as f32 * 0.2).sin() * 8000.0) as i16).collect();
        let mut packet = [0u8; 400];
        let n = opus_encode(enc, pcm.as_ptr(), 320, packet.as_mut_ptr(), packet.len() as i32);
        assert!(n > 0, "encode failed: {n}");
        let mut out = [0i16; 320];
        let m = opus_decode(dec, packet.as_ptr(), n, out.as_mut_ptr(), 320, 0);
        assert_eq!(m, 320);
        opus_encoder_destroy(enc);
        opus_decoder_destroy(dec);
    }
}
