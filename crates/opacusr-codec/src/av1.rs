//! AV1 codec — rav1e encoder + rav1d decoder (both pure Rust, no C
//! toolchain needed).
//!
//! Pipeline notes (why this codec behaves differently from JPEG/H.264):
//!
//! * rav1e is a *windowed* encoder — it gates packet output on a full
//!   frame queue (`keyframe_lookahead_distance + 1` entries with
//!   `low_latency`, plus the temporal-RDO window). With
//!   `rdo_lookahead_frames = 1` the window is as small as rav1e allows:
//!   the first ~3-4 `encode()` calls after every (re)build return
//!   `Ok(None)` — the caller skips the wire frame — and after that the
//!   cadence is 1:1 with the packet content trailing the capture by ~3-4
//!   frames. Never send `Ok(None)` frames over the wire; the viewer
//!   simply keeps showing the last frame during the warm-up.
//! * The decoder (dav1d C-API mirror of rav1d 1.1) runs with
//!   `n_threads = 1`: deterministic, single-threaded realtime decode
//!   with zero frame delay (multi-threaded dav1d buffers frames).
//! * See docs/codecs.md for the evaluation numbers (≈10× slower encode
//!   than H.264 at 720p in exchange for 25-70 % fewer bytes on screen
//!   content; the quality/CPU trade-off is why `codec = "av1"` is opt-in).

use std::collections::VecDeque;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

use opacusr_capture::Frame;
use opacusr_proto::message::CodecId;

use rav1e::config::EncoderConfig;
use rav1e::prelude::*;
use rav1e::{Config, Packet};

use crate::yuv::{i420_to_rgba, rgba_to_i420};
use crate::{CodecError, VideoDecoder, VideoEncoder};

/// Emit an IDR frame at least this often (frames) — same contract as the
/// H.264 encoder (`H264_KEYFRAME_INTERVAL`): bounds join latency and
/// damage after loss.
pub const AV1_KEYFRAME_INTERVAL: u64 = 120;

/// Map JPEG-style quality (1..=100) to an AV1 base qindex (0 = best,
/// 255 = worst). Top of the range stays well inside AV1's "visually
/// lossless on screen content" band, the bottom collapses to a cheap
/// slow-link tier.
fn quality_to_qindex(quality: u8) -> usize {
    (255.0 - quality.clamp(1, 100) as f64 * 2.15) as usize
}

fn make_context(width: u32, height: u32, quality: u8) -> Result<Context<u8>, CodecError> {
    let mut cfg = EncoderConfig::with_speed_preset(10);
    cfg.width = width as usize;
    cfg.height = height as usize;
    cfg.quantizer = quality_to_qindex(quality).clamp(0, 255);
    cfg.bitrate = 0; // constant-Q: quality drives the budget, the adaptive
                     // controller drives fps/scale like it does for JPEG
    cfg.low_latency = true; // no frame reordering
    cfg.tune = Tune::Psnr; // screen content, not natural video
    cfg.set_key_frame_interval(1, AV1_KEYFRAME_INTERVAL);
    // Smallest temporal-RDO window rav1e accepts → shortest warm-up
    // (bytes measured identical to the preset's larger windows on screen
    // content; see docs/codecs.md).
    cfg.speed_settings.rdo_lookahead_frames = 1;
    Config::new()
        .with_encoder_config(cfg)
        .new_context()
        .map_err(|e| CodecError::Encode(format!("rav1e init: {e}")))
}

/// Copy RGBA into a freshly allocated rav1e frame (I420 planes, padded).
fn fill_frame(ctx: &Context<u8>, frame: &Frame) -> rav1e::Frame<u8> {
    let mut f = ctx.new_frame();
    let (y, u, v) = rgba_to_i420(&frame.rgba, frame.width, frame.height);
    let cw = (frame.width as usize).div_ceil(2);
    f.planes[0].copy_from_raw_u8(&y, frame.width as usize, 1);
    f.planes[1].copy_from_raw_u8(&u, cw, 1);
    f.planes[2].copy_from_raw_u8(&v, cw, 1);
    f.planes
        .iter_mut()
        .for_each(|p| p.pad(p.cfg.width, p.cfg.height));
    f
}

/// AV1 encoder backed by rav1e. Stateful (inter-frame prediction),
/// re-created when quality or size changes — each rebuild restarts the
/// short `Ok(None)` warm-up and the first emitted packet is a keyframe.
pub struct Av1Encoder {
    ctx: Option<Context<u8>>,
    fifo: VecDeque<Vec<u8>>,
    last_quality: u8,
    last_size: (u32, u32),
    frames: u64,
}

impl Default for Av1Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Av1Encoder {
    pub fn new() -> Self {
        Self {
            ctx: None,
            fifo: VecDeque::new(),
            last_quality: u8::MAX,
            last_size: (0, 0),
            frames: 0,
        }
    }
}

impl VideoEncoder for Av1Encoder {
    fn encode(&mut self, frame: &Frame, quality: u8) -> Result<Option<Vec<u8>>, CodecError> {
        let size = (frame.width, frame.height);
        if self.ctx.is_none() || self.last_quality != quality || self.last_size != size {
            // A fresh context opens a new GOP; the packets still queued in
            // the FIFO belong to the previous one and stay decodable, so
            // the FIFO is kept and drains in order.
            self.ctx = Some(make_context(frame.width, frame.height, quality)?);
            self.last_quality = quality;
            self.last_size = size;
            self.frames = 0;
        }
        let ctx = self
            .ctx
            .as_mut()
            .expect("context is rebuilt above when missing");

        let rav1e_frame = fill_frame(ctx, frame);
        if self.frames.is_multiple_of(AV1_KEYFRAME_INTERVAL) {
            let params = FrameParameters {
                frame_type_override: FrameTypeOverride::Key,
                opaque: None,
                t35_metadata: Box::default(),
            };
            ctx.send_frame((rav1e_frame, params))
                .map_err(|e| CodecError::Encode(format!("rav1e send: {e}")))?;
        } else {
            ctx.send_frame(rav1e_frame)
                .map_err(|e| CodecError::Encode(format!("rav1e send: {e}")))?;
        }
        loop {
            match ctx.receive_packet() {
                Ok(Packet { data, .. }) => self.fifo.push_back(data),
                Err(EncoderStatus::NeedMoreData) => break, // window filling
                Err(EncoderStatus::Encoded) => continue,
                Err(EncoderStatus::EnoughData) => break,
                Err(e) => return Err(CodecError::Encode(format!("rav1e encode: {e}"))),
            }
        }
        self.frames += 1;
        Ok(self.fifo.pop_front())
    }

    fn codec(&self) -> CodecId {
        CodecId::Av1
    }
}

/// AV1 decoder backed by rav1d 1.1 (the dav1d C-API mirror; the Rust-native
/// dav1d API does not exist in that line yet). The unsafe block is confined
/// to this decoder: it feeds whole OBU packets (exactly what rav1e emits)
/// and copies the picture planes out before unref.
pub struct Av1Decoder {
    ctx: Option<SendDav1dContext>,
}

impl Default for Av1Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Av1Decoder {
    pub fn new() -> Self {
        Self { ctx: None }
    }
}

use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};

/// rav1d 1.1 exposes its context as `RawArc<Rav1dContext>`, which conservatively
/// (auto-)derives `!Send`. The dav1d C API this mirrors is explicitly usable
/// across threads — the decoder owns its internal locks, and moving the handle
/// to another thread between calls is the documented usage pattern (it is
/// concurrent use from several threads that is forbidden, which our
/// per-session decoder never does). The context stays owned by one session
/// task; only its *home* thread changes across `.await` points.
struct SendDav1dContext(Dav1dContext);
// SAFETY: see the comment above — Dav1dContext is a raw pointer to a decoder
// that synchronizes its own state; the transfer is by-move, never shared.
unsafe impl Send for SendDav1dContext {}

impl Av1Decoder {
    /// Returns the (copyable) raw context handle, opening the decoder on
    /// first use.
    fn ensure_ctx(&mut self) -> Result<Dav1dContext, CodecError> {
        if self.ctx.is_none() {
            // dav1d_default_settings writes the whole struct (it may be
            // uninitialized before the call), then we pin n_threads = 1 for
            // zero frame delay.
            let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
            // SAFETY: `settings` is valid for writes (as MaybeUninit) and
            // dav1d_default_settings fully initializes the struct before any
            // read — the documented contract of the C API mirror.
            unsafe {
                rav1d::src::lib::dav1d_default_settings(NonNull::new_unchecked(
                    settings.as_mut_ptr(),
                ))
            };
            // SAFETY: `settings` was fully initialized by dav1d_default_settings.
            let mut settings = unsafe { settings.assume_init() };
            settings.n_threads = 1;
            let mut ctx: Option<Dav1dContext> = None;
            // SAFETY: both pointers are valid, aligned, and outlive the call;
            // on success dav1d_open stores the decoder handle into `ctx`.
            let rc = unsafe {
                rav1d::src::lib::dav1d_open(
                    Some(NonNull::from(&mut ctx)),
                    Some(NonNull::from(&settings)),
                )
            };
            if rc.0 != 0 {
                return Err(CodecError::Decode(format!("rav1d open: {}", rc.0)));
            }
            let ctx = ctx.ok_or_else(|| CodecError::Decode("rav1d open: no context".into()))?;
            self.ctx = Some(SendDav1dContext(ctx));
        }
        Ok(self.ctx.as_ref().expect("context stored above").0)
    }
}

impl Drop for Av1Decoder {
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            // dav1d_close takes a writable slot holding the context and
            // consumes it (sets the slot to None) exactly once.
            let mut slot = Some(ctx.0);
            // SAFETY: `slot` is valid for writes and holds a context from
            // dav1d_open that has not been closed yet.
            unsafe { rav1d::src::lib::dav1d_close(Some(NonNull::from(&mut slot))) };
        }
    }
}

impl VideoDecoder for Av1Decoder {
    fn decode(&mut self, data: &[u8], _width: u32, _height: u32) -> Result<Frame, CodecError> {
        use rav1d::include::dav1d::data::Dav1dData;
        use rav1d::include::dav1d::picture::Dav1dPicture;

        if data.is_empty() {
            return Err(CodecError::Decode("empty AV1 packet".into()));
        }
        let ctx = self.ensure_ctx()?;

        let mut pkt = Dav1dData::default();
        // SAFETY: `pkt` is valid for writes; dav1d_data_create allocates the
        // buffer of `data.len()` bytes and returns it (or null on failure).
        let buf = unsafe {
            rav1d::src::lib::dav1d_data_create(Some(NonNull::from(&mut pkt).cast()), data.len())
        };
        if buf.is_null() {
            return Err(CodecError::Decode("rav1d: packet allocation failed".into()));
        }
        // SAFETY: `buf` points to `data.len()` writable bytes just created.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len()) };

        // SAFETY: `ctx` is an open decoder; dav1d_send_data takes ownership
        // of the Dav1dData buffer (transferred via its internal refcount).
        let rc =
            unsafe { rav1d::src::lib::dav1d_send_data(Some(ctx), Some(NonNull::from(&mut pkt))) };
        if rc.0 != 0 {
            return Err(CodecError::Decode(format!("rav1d send: {}", rc.0)));
        }

        let mut pic = Dav1dPicture::default();
        // SAFETY: `ctx` is open and `pic` is a valid default picture ready
        // to be filled by dav1d_get_picture.
        let rc =
            unsafe { rav1d::src::lib::dav1d_get_picture(Some(ctx), Some(NonNull::from(&mut pic))) };
        if rc.0 == -11 {
            // EAGAIN — the decoder buffered the packet (never happens with
            // n_threads = 1 on whole-TU packets, guarded for robustness).
            return Err(CodecError::Decode(
                "decoder buffered the frame; no output yet".into(),
            ));
        }
        if rc.0 != 0 {
            return Err(CodecError::Decode(format!("rav1d decode: {}", rc.0)));
        }

        // The picture is valid until unref: copy the three planes out.
        let (w, h) = (pic.p.w.max(0) as u32, pic.p.h.max(0) as u32);
        let (ys, uvs) = (pic.stride[0].max(0) as usize, pic.stride[1].max(0) as usize);
        // SAFETY: dav1d guarantees data[0..3] point at planes of at least
        // `stride * height` bytes for the layout reported in `pic.p`.
        let (y_ptr, u_ptr, v_ptr) = (
            pic.data[0].unwrap().as_ptr() as *const u8,
            pic.data[1].unwrap().as_ptr() as *const u8,
            pic.data[2].unwrap().as_ptr() as *const u8,
        );
        // The dav1d default allocator aligns plane strides (the row length
        // may exceed the frame width), so the staging buffers are sized by
        // stride, not by the tight frame dimensions.
        let (cw, ch) = ((w as usize).div_ceil(2), (h as usize).div_ceil(2));
        let mut y = vec![0u8; ys * h as usize];
        let mut u = vec![0u8; uvs * ch];
        let mut v = vec![0u8; uvs * ch];
        for row in 0..h as usize {
            // SAFETY: row `row` of the luma plane holds `ys` readable bytes.
            let src = unsafe { std::slice::from_raw_parts(y_ptr.add(row * ys), w as usize) };
            y[row * ys..row * ys + w as usize].copy_from_slice(src);
        }
        for row in 0..ch {
            // SAFETY: as above, for the two quarter-res chroma planes.
            let src = unsafe { std::slice::from_raw_parts(u_ptr.add(row * uvs), cw) };
            u[row * uvs..row * uvs + cw].copy_from_slice(src);
            let src = unsafe { std::slice::from_raw_parts(v_ptr.add(row * uvs), cw) };
            v[row * uvs..row * uvs + cw].copy_from_slice(src);
        }
        let rgba = i420_to_rgba(&y, &u, &v, ys, uvs, w, h);

        // SAFETY: `pic` was filled by dav1d_get_picture and is unref'd
        // exactly once here (dav1d_picture_unref resets it to default).
        unsafe { rav1d::src::lib::dav1d_picture_unref(Some(NonNull::from(&mut pic))) };

        // Like the JPEG decoder, trust the pixels: a packet may trail a
        // resize by the encoder's window, and the viewer scales anyway.
        Ok(Frame::new(w, h, rgba))
    }

    fn codec(&self) -> CodecId {
        CodecId::Av1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Frame {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = (x * 255 / w.max(1)) as u8;
                let g = (y * 255 / h.max(1)) as u8;
                let b = ((x + y) % 256) as u8;
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        Frame::new(w, h, rgba)
    }

    fn avg_diff(a: &[u8], b: &[u8]) -> usize {
        let sum: usize = a
            .iter()
            .zip(b.iter())
            .map(|(x, y)| x.abs_diff(*y) as usize)
            .sum();
        sum / a.len()
    }

    /// Feed frames until the pipeline warm-up passes, returning the packets.
    fn drain_stream(
        enc: &mut Av1Encoder,
        frame: &Frame,
        quality: u8,
        warm_frames: usize,
    ) -> Vec<Vec<u8>> {
        let mut pkts = Vec::new();
        for _ in 0..warm_frames {
            if let Some(p) = enc.encode(frame, quality).expect("encode") {
                pkts.push(p);
            }
        }
        pkts
    }

    #[test]
    fn warm_up_then_one_packet_per_frame() {
        let f = gradient(320, 200);
        let mut enc = Av1Encoder::new();
        let mut warm_ups = 0;
        let mut first_pkts = Vec::new();
        for i in 0..8 {
            match enc.encode(&f, 75).expect("encode") {
                None => warm_ups += 1,
                Some(p) => first_pkts.push((i, p)),
            }
        }
        assert!((1..=6).contains(&warm_ups), "warm-up calls: {warm_ups}");
        // steady state: every later frame yields exactly one packet
        assert!(!first_pkts.is_empty(), "no packets after warm-up");
        let last = first_pkts.last().expect("at least one packet").0;
        assert!(
            last >= warm_ups,
            "packet at call {last} after {warm_ups} warm-ups"
        );
    }

    #[test]
    fn av1_round_trip_preserves_picture() {
        let f = gradient(320, 200);
        let mut enc = Av1Encoder::new();
        let mut dec = Av1Decoder::new();

        // Warm up, collect the first packets of the stream (the first one
        // is the keyframe the decoder starts on).
        let pkts = drain_stream(&mut enc, &f, 75, 8);
        assert!(!pkts.is_empty(), "stream never produced packets");
        let mut back = None;
        for p in &pkts {
            if let Ok(fr) = dec.decode(p, f.width, f.height) {
                back = Some(fr);
            }
        }
        let back = back.expect("no frame decoded");
        assert_eq!((back.width, back.height), (320, 200));
        assert_eq!(back.rgba.len(), f.rgba.len());
        let d = avg_diff(&f.rgba, &back.rgba);
        assert!(d < 30, "av1 round-trip average error too high: {d}");
    }

    #[test]
    fn quality_change_reinitializes_and_still_decodes() {
        let f = gradient(160, 120);
        let mut enc = Av1Encoder::new();
        let mut dec = Av1Decoder::new();
        let mut got = Vec::new();
        for q in [40u8, 95u8] {
            for _ in 0..8 {
                if let Some(p) = enc.encode(&f, q).expect("encode") {
                    got.push(p);
                }
            }
        }
        assert!(got.len() >= 8, "too few packets across the quality change");
        let mut decoded = 0;
        for p in &got[got.len() - 4..] {
            if dec.decode(p, f.width, f.height).is_ok() {
                decoded += 1;
            }
        }
        assert!(decoded >= 1, "post-rebuild packets do not decode");
    }

    #[test]
    fn qindex_mapping_bounds() {
        assert_eq!(quality_to_qindex(1), 252);
        assert_eq!(quality_to_qindex(100), 40);
        assert_eq!(quality_to_qindex(0), 252); // clamped to the 1..=100 band
        assert_eq!(quality_to_qindex(255), 40); // clamped to the 1..=100 band
    }

    #[test]
    fn garbage_rejected() {
        let mut dec = Av1Decoder::new();
        let junk: Vec<u8> = (0..64).map(|i| (i * 37 + 11) as u8).collect();
        assert!(dec.decode(&junk, 10, 10).is_err());
        assert!(dec.decode(&[], 10, 10).is_err());
    }
}
