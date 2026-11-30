//! H.264 codec (Cisco OpenH264, compiled from the bundled BSD-licensed
//! source — see `openh264-sys2`).
//!
//! Screen-content tuned: `ScreenContentRealTime` usage, bitrate mode with a
//! pixels-per-frame×quality heuristic, forced IDR on the first frame and
//! every [`H264_KEYFRAME_INTERVAL`] frames. RGBA↔I420 conversion (BT.601,
//! full range) lives in [`crate::yuv`], shared with the AV1 codec.

use opacusr_capture::Frame;
use opacusr_proto::message::CodecId;

use openh264::formats::YUVSource;

use crate::yuv::{i420_to_rgba, rgba_to_i420};
use crate::{CodecError, VideoDecoder, VideoEncoder};

/// Emit an IDR frame at least this often (frames). Bounds how much of the
/// stream a mid-session viewer must wait for, and bounds damage after loss.
pub const H264_KEYFRAME_INTERVAL: u64 = 120;

/// Map JPEG-style quality (1..=100) to a bits-per-pixel-per-frame figure for
/// the rate controller. Screen content compresses very well, so even the top
/// of the range is modest in absolute bitrate.
fn bits_per_pixel(quality: u8) -> f64 {
    let q = quality.clamp(1, 100) as f64 / 100.0;
    0.02 + q * 0.18
}

fn target_bitrate(width: u32, height: u32, fps: u8, quality: u8) -> u32 {
    let bps = width as f64 * height as f64 * fps.max(1) as f64 * bits_per_pixel(quality);
    (bps as u32).clamp(200_000, 50_000_000)
}

// ---------------------------------------------------------------------------
// RGBA ↔ I420 (BT.601, full range)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// YUVSource adapter
// ---------------------------------------------------------------------------

struct PlanarI420 {
    w: usize,
    h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl PlanarI420 {
    fn new(w: u32, h: u32) -> Self {
        let (w, h) = (w as usize, h as usize);
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        Self {
            w,
            h,
            y: vec![0u8; w * h],
            u: vec![128u8; cw * ch],
            v: vec![128u8; cw * ch],
        }
    }
}

impl openh264::formats::YUVSource for PlanarI420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.w, self.w.div_ceil(2), self.w.div_ceil(2))
    }
    fn y(&self) -> &[u8] {
        &self.y
    }
    fn u(&self) -> &[u8] {
        &self.u
    }
    fn v(&self) -> &[u8] {
        &self.v
    }
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

/// H.264 encoder backed by Cisco OpenH264. Stateful (inter-frame prediction),
/// re-created when quality changes, auto-reinitialized by openh264 on resize.
pub struct H264Encoder {
    enc: Option<openh264::encoder::Encoder>,
    last_quality: u8,
    frames: u64,
}

impl Default for H264Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl H264Encoder {
    pub fn new() -> Self {
        Self {
            enc: None,
            last_quality: u8::MAX,
            frames: 0,
        }
    }

    fn rebuild(&mut self, width: u32, height: u32, fps: u8, quality: u8) -> Result<(), CodecError> {
        let config = openh264::encoder::EncoderConfig::new()
            .bitrate(openh264::encoder::BitRate::from_bps(target_bitrate(
                width, height, fps, quality,
            )))
            .rate_control_mode(openh264::encoder::RateControlMode::Bitrate)
            .max_frame_rate(openh264::encoder::FrameRate::from_hz(fps.max(1) as f32))
            .usage_type(openh264::encoder::UsageType::ScreenContentRealTime)
            .intra_frame_period(openh264::encoder::IntraFramePeriod::from_num_frames(
                H264_KEYFRAME_INTERVAL as u32,
            ));
        let enc = openh264::encoder::Encoder::with_api_config(
            openh264::OpenH264API::from_source(),
            config,
        )
        .map_err(|e| CodecError::Encode(format!("openh264 init: {e}")))?;
        self.enc = Some(enc);
        self.last_quality = quality;
        // Fresh encoder → the first frame must be an IDR.
        self.frames = 0;
        Ok(())
    }
}

impl VideoEncoder for H264Encoder {
    fn encode(&mut self, frame: &Frame, quality: u8) -> Result<Option<Vec<u8>>, CodecError> {
        if self.enc.is_none() || self.last_quality != quality {
            // fps is unknowable here; the encoder mainly uses it for rate
            // control smoothing. 30 is the pipeline's nominal ceiling.
            self.rebuild(frame.width, frame.height, 30, quality)?;
        }
        let encoder = self
            .enc
            .as_mut()
            .expect("encoder is rebuilt above when missing");

        let mut planar = PlanarI420::new(frame.width, frame.height);
        let (y, u, v) = rgba_to_i420(&frame.rgba, frame.width, frame.height);
        planar.y = y;
        planar.u = u;
        planar.v = v;

        if self.frames.is_multiple_of(H264_KEYFRAME_INTERVAL) {
            encoder.force_intra_frame();
        }
        let bitstream = encoder
            .encode(&planar)
            .map_err(|e| CodecError::Encode(format!("openh264 encode: {e}")))?;
        self.frames += 1;

        let mut out = Vec::with_capacity(frame.rgba.len() / 8 + 64);
        bitstream.write_vec(&mut out);
        if out.is_empty() {
            return Err(CodecError::Encode("openh264 produced no bytes".into()));
        }
        Ok(Some(out))
    }

    fn codec(&self) -> CodecId {
        CodecId::H264
    }
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

/// H.264 decoder backed by Cisco OpenH264.
#[derive(Default)]
pub struct H264Decoder {
    dec: Option<openh264::decoder::Decoder>,
}

impl H264Decoder {
    pub fn new() -> Self {
        Self { dec: None }
    }
}

impl VideoDecoder for H264Decoder {
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Frame, CodecError> {
        let dec = self.dec.get_or_insert_with(|| {
            openh264::decoder::Decoder::new()
                .expect("openh264 decoder construction cannot fail with default config")
        });
        let decoded = dec
            .decode(data)
            .map_err(|e| CodecError::Decode(format!("openh264 decode: {e}")))?
            .ok_or_else(|| {
                CodecError::Decode("decoder buffered the frame; no output yet".into())
            })?;

        let (dw, dh) = decoded.dimensions();
        let (ys, us, vs) = decoded.strides();
        if (dw as u32, dh as u32) != (width, height) {
            return Err(CodecError::Decode(format!(
                "decoded size {dw}x{dh} does not match header {width}x{height}"
            )));
        }
        if vs != us {
            return Err(CodecError::Decode("U/V strides differ".into()));
        }
        let rgba = i420_to_rgba(decoded.y(), decoded.u(), decoded.v(), ys, us, width, height);
        Ok(Frame {
            width,
            height,
            rgba,
        })
    }

    fn codec(&self) -> CodecId {
        CodecId::H264
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic gradient + blocks frame (same generator the JPEG tests
    /// use, adapted for 320×200).
    fn test_frame(width: u32, height: u32) -> Frame {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let r = (x * 255 / width.max(1)) as u8;
                let g = (y * 255 / height.max(1)) as u8;
                let b = ((x + y) % 256) as u8;
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        Frame {
            width,
            height,
            rgba,
        }
    }

    fn avg_diff(a: &[u8], b: &[u8]) -> usize {
        let sum: usize = a
            .iter()
            .zip(b.iter())
            .map(|(x, y)| x.abs_diff(*y) as usize)
            .sum();
        sum / a.len()
    }

    #[test]
    fn i420_round_trip_is_close() {
        let f = test_frame(64, 64);
        let (y, u, v) = rgba_to_i420(&f.rgba, 64, 64);
        let back = i420_to_rgba(&y, &u, &v, 64, 32, 64, 64);
        // Chroma subsampling alone should keep average error small.
        assert!(
            avg_diff(&f.rgba, &back) < 10,
            "pure conversion error too high"
        );
    }

    #[test]
    fn h264_round_trip_preserves_picture() {
        let f = test_frame(320, 200);
        let mut enc = H264Encoder::new();
        let mut dec = H264Decoder::new();

        // First frame is a forced IDR; decode must succeed immediately.
        let bytes = enc.encode(&f, 90).expect("encode idr").expect("packet");
        let back = dec.decode(&bytes, 320, 200).expect("decode idr");
        assert_eq!((back.width, back.height), (320, 200));

        // Inter frames after that.
        for _ in 0..3 {
            let bytes = enc.encode(&f, 90).expect("encode p").expect("packet");
            let back = dec.decode(&bytes, 320, 200).expect("decode p");
            assert_eq!(back.rgba.len(), f.rgba.len());
        }

        // Lossy codec: mean per-channel error must stay modest at high quality.
        let d = avg_diff(&f.rgba, &back.rgba);
        assert!(d < 60, "h264 round-trip average error too high: {d}");
    }

    #[test]
    fn quality_change_reinitializes() {
        let f = test_frame(160, 120);
        let mut enc = H264Encoder::new();
        let mut dec = H264Decoder::new();
        let b1 = enc.encode(&f, 40).unwrap().unwrap();
        let _ = dec.decode(&b1, 160, 120).unwrap();
        let b2 = enc.encode(&f, 95).unwrap().unwrap(); // triggers rebuild → new IDR
        let back = dec.decode(&b2, 160, 120).unwrap();
        assert_eq!(back.rgba.len(), f.rgba.len());
    }

    #[test]
    fn decoder_survives_region_sized_frames() {
        // proto v11 incremental encode: the viewer's REGION decoder context
        // sees packets of the patch size, alternating with nothing else —
        // and its sizes CHANGE whenever the dirty bbox moves/grows. One
        // openh264 decoder must follow every new SPS (fresh size → fresh
        // IDR inside the encoder) without reinitializing manually.
        let mut enc = H264Encoder::new();
        let mut dec = H264Decoder::new();

        let patch_a = test_frame(96, 64);
        let ba = enc.encode(&patch_a, 80).unwrap().unwrap();
        let pa = dec.decode(&ba, 96, 64).unwrap();
        assert_eq!((pa.width, pa.height), (96, 64));

        // the bbox moved and grew: a different size through the SAME context
        let patch_b = test_frame(160, 96);
        let bb = enc.encode(&patch_b, 80).unwrap().unwrap();
        let pb = dec.decode(&bb, 160, 96).unwrap();
        assert_eq!((pb.width, pb.height), (160, 96));

        // back to the first size (the region shrank again)
        let patch_c = test_frame(96, 64);
        let bc = enc.encode(&patch_c, 80).unwrap().unwrap();
        let pc = dec.decode(&bc, 96, 64).unwrap();
        assert_eq!((pc.width, pc.height), (96, 64));
        assert_eq!(pc.rgba.len(), patch_c.rgba.len());
    }

    #[test]
    fn region_encoder_context_survives_size_alternation() {
        // The AGENT side: one region encoder fed crops of changing sizes
        // (openh264 reinitializes internally on the resize), while the
        // decoder context tracks it 1:1 — the round trip must hold.
        let mut enc = H264Encoder::new();
        let mut dec = H264Decoder::new();
        for (w, h) in [(128usize, 96usize), (64, 64), (160, 32), (128, 96)] {
            let patch = test_frame(w as u32, h as u32);
            let bytes = enc.encode(&patch, 70).unwrap().unwrap();
            let back = dec.decode(&bytes, w as u32, h as u32).unwrap();
            assert_eq!((back.width, back.height), (w as u32, h as u32));
        }
    }

    #[test]
    fn bitrate_scale_is_sane() {
        // 1080p30 q70 → roughly 10 Mbit/s, clamped range respected.
        assert!(target_bitrate(1920, 1080, 30, 70) > 5_000_000);
        assert!(target_bitrate(1920, 1080, 30, 70) < 20_000_000);
        assert_eq!(target_bitrate(320, 200, 1, 1), 200_000); // lower clamp
        assert_eq!(target_bitrate(4096, 2160, 60, 100), 50_000_000); // upper clamp
    }
}
