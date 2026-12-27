use crate::capture::{DecodedFrame, EncodedFrame, MediaError};
use desksplice_protocol::{VideoCodec, VideoFrameHeader};
use openh264::decoder::Decoder;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_STREAM_WIDTH_STANDARD: u32 = 1920;
const MAX_STREAM_WIDTH_SHARP: u32 = 2560;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn downscale_rgba_if_needed(width: u32, height: u32, rgba: &[u8]) -> (u32, u32, Vec<u8>) {
    downscale_rgba_for_max_width(width, height, rgba, MAX_STREAM_WIDTH_STANDARD)
}

pub fn downscale_rgba_for_max_width(
    width: u32,
    height: u32,
    rgba: &[u8],
    max_width: u32,
) -> (u32, u32, Vec<u8>) {
    // H.264 YUV420 requires even width and height; cap width cleanly with bilinear filtering for crisp text.
    let scale = if width > max_width {
        max_width as f32 / width as f32
    } else {
        1.0
    };
    let target_w = (((width as f32 * scale) as u32) & !1).max(2);
    let target_h = (((height as f32 * scale) as u32) & !1).max(2);

    if target_w == width && target_h == height {
        return (width, height, rgba.to_vec());
    }

    let mut out = vec![0u8; (target_w * target_h * 4) as usize];
    let x_ratio = (width - 1) as f32 / (target_w - 1).max(1) as f32;
    let y_ratio = (height - 1) as f32 / (target_h - 1).max(1) as f32;
    let w_usize = width as usize;

    for y in 0..target_h {
        let fy = y as f32 * y_ratio;
        let y0 = fy as usize;
        let y1 = (y0 + 1).min(height as usize - 1);
        let wy = fy - y0 as f32;
        let row0 = y0 * w_usize;
        let row1 = y1 * w_usize;
        let dst_row = (y * target_w) as usize;

        for x in 0..target_w {
            let fx = x as f32 * x_ratio;
            let x0 = fx as usize;
            let x1 = (x0 + 1).min(w_usize - 1);
            let wx = fx - x0 as f32;

            let i00 = (row0 + x0) * 4;
            let i10 = (row0 + x1) * 4;
            let i01 = (row1 + x0) * 4;
            let i11 = (row1 + x1) * 4;
            let dst = (dst_row + x as usize) * 4;

            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            for c in 0..3 {
                let v = rgba[i00 + c] as f32 * w00
                    + rgba[i10 + c] as f32 * w10
                    + rgba[i01 + c] as f32 * w01
                    + rgba[i11 + c] as f32 * w11;
                out[dst + c] = v.round().clamp(0.0, 255.0) as u8;
            }
            out[dst + 3] = 255;
        }
    }
    (target_w, target_h, out)
}

pub struct H264StreamEncoder {
    encoder: Encoder,
    width: u32,
    height: u32,
}

impl H264StreamEncoder {
    pub fn new(width: u32, height: u32, fps: u8, quality: u8) -> Result<Self, MediaError> {
        let bps = match quality {
            0..=60 => 6_000_000,
            61..=80 => 12_000_000,
            _ => 24_000_000,
        };
        let cfg = EncoderConfig::new()
            .set_bitrate_bps(bps)
            .max_frame_rate(f32::from(fps.clamp(15, 60)));
        let api = openh264::OpenH264API::from_source();
        let encoder = Encoder::with_api_config(api, cfg)
            .map_err(|e| MediaError::Codec(e.to_string()))?;
        Ok(Self {
            encoder,
            width,
            height,
        })
    }

    pub fn encode_rgba(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
        fps: u8,
        quality: u8,
    ) -> Result<Option<EncodedFrame>, MediaError> {
        let max_w = if quality > 80 {
            MAX_STREAM_WIDTH_SHARP
        } else {
            MAX_STREAM_WIDTH_STANDARD
        };
        let (w, h, scaled) = downscale_rgba_for_max_width(width, height, rgba, max_w);
        if w != self.width || h != self.height {
            *self = Self::new(w, h, fps, quality)?;
        }

        let src = RgbaSliceU8::new(&scaled, (w as usize, h as usize));
        let yuv = YUVBuffer::from_rgb_source(src);
        let bitstream = self
            .encoder
            .encode(&yuv)
            .map_err(|e| MediaError::Codec(e.to_string()))?;
        let payload = bitstream.to_vec();
        if payload.is_empty() {
            return Ok(None);
        }

        let header = VideoFrameHeader {
            width: w,
            height: h,
            codec: VideoCodec::H264,
            timestamp_ms: now_ms(),
            payload_len: payload.len() as u32,
        };
        Ok(Some(EncodedFrame { header, payload }))
    }
}

pub struct StreamDecoder {
    h264: Option<Decoder>,
}

impl StreamDecoder {
    pub fn new() -> Self {
        Self { h264: None }
    }

    pub fn decode(&mut self, codec: VideoCodec, payload: &[u8]) -> Result<Option<DecodedFrame>, MediaError> {
        match codec {
            VideoCodec::Jpeg => Ok(Some(crate::capture::decode_frame(codec, payload)?)),
            VideoCodec::H264 => {
                if self.h264.is_none() {
                    let dec = Decoder::new().map_err(|e| MediaError::Codec(e.to_string()))?;
                    self.h264 = Some(dec);
                }
                let dec = self.h264.as_mut().unwrap();
                let Some(yuv) = dec
                    .decode(payload)
                    .map_err(|e| MediaError::Codec(e.to_string()))?
                else {
                    return Ok(None);
                };
                let (w, h) = yuv.dimensions();
                let mut rgba = vec![0u8; w * h * 4];
                yuv.write_rgba8(&mut rgba);
                Ok(Some(DecodedFrame {
                    width: w as u32,
                    height: h as u32,
                    rgba,
                }))
            }
        }
    }
}

impl Default for StreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_h264_frame() {
        let rgba = [40u8, 120, 220, 255].repeat(64 * 64);
        let mut encoder = H264StreamEncoder::new(64, 64, 30, 70).unwrap();
        let encoded = encoder
            .encode_rgba(64, 64, &rgba, 30, 70)
            .unwrap()
            .expect("first keyframe should emit bitstream");
        assert_eq!(encoded.header.codec, VideoCodec::H264);

        let mut decoder = StreamDecoder::new();
        let decoded = decoder
            .decode(encoded.header.codec, &encoded.payload)
            .unwrap()
            .expect("keyframe should decode");
        assert_eq!(decoded.width, 64);
        assert_eq!(decoded.height, 64);
        assert_eq!(decoded.rgba.len(), 64 * 64 * 4);
    }

    #[test]
    fn roundtrips_1080p_h264_frames() {
        let rgba = [30u8, 90, 180, 255].repeat(1920 * 1080);
        let mut encoder = H264StreamEncoder::new(1920, 1080, 30, 70).unwrap();
        let encoded = encoder
            .encode_rgba(1920, 1080, &rgba, 30, 70)
            .unwrap()
            .expect("1080p keyframe should emit bitstream");
        assert_eq!(encoded.header.width, 1920);
        assert_eq!(encoded.header.height, 1080);

        let mut decoder = StreamDecoder::new();
        let decoded = decoder
            .decode(encoded.header.codec, &encoded.payload)
            .unwrap()
            .expect("1080p keyframe should decode");
        assert_eq!(decoded.width, 1920);
        assert_eq!(decoded.height, 1080);
        assert_eq!(decoded.rgba.len(), 1920 * 1080 * 4);
    }
}
