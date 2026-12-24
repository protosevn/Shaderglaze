//! Turns whatever a camera delivers into RGB.

use anyhow::{Result, anyhow, bail};
use glaze_render::{PixelFormat, PixelFrame, Size};
use pipewire::spa::param::video::VideoFormat;

/// One plane of a frame in memory.
#[derive(Clone, Copy)]
pub(crate) struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

impl<'a> Plane<'a> {
    fn row(&self, y: usize, bytes: usize) -> Result<&'a [u8]> {
        self.data
            .get(y * self.stride..y * self.stride + bytes)
            .ok_or_else(|| anyhow!("the captured frame is truncated"))
    }
}

/// Formats that need no conversion.
pub(crate) fn direct(format: VideoFormat) -> Option<PixelFormat> {
    match format {
        VideoFormat::BGRx | VideoFormat::BGRA => Some(PixelFormat::Bgrx),
        VideoFormat::RGBx | VideoFormat::RGBA => Some(PixelFormat::Rgbx),
        _ => None,
    }
}

/// Converts a frame. `origin` is where the picture starts, and only applies to
/// formats screen capture uses.
pub(crate) fn to_rgb(
    format: VideoFormat,
    size: Size,
    origin: (usize, usize),
    planes: &[Plane<'_>],
) -> Result<PixelFrame> {
    let (width, height) = (size.width as usize, size.height as usize);
    let first = planes
        .first()
        .ok_or_else(|| anyhow!("the captured frame has no data"))?;
    let mut data = Vec::with_capacity(width * height * 4);

    if let Some(format) = direct(format) {
        let start = origin.0 * 4;
        for y in 0..height {
            let row = first.row(origin.1 + y, start + width * 4)?;
            data.extend_from_slice(&row[start..]);
        }
        return Ok(frame(size, format, data));
    }

    match format {
        VideoFormat::RGB | VideoFormat::BGR => {
            for y in 0..height {
                for &[a, b, c] in first.row(y, width * 3)?.as_chunks().0 {
                    data.extend_from_slice(&[a, b, c, 255]);
                }
            }
            let order = if format == VideoFormat::RGB {
                PixelFormat::Rgbx
            } else {
                PixelFormat::Bgrx
            };
            return Ok(frame(size, order, data));
        }
        VideoFormat::YUY2 | VideoFormat::UYVY => {
            // Two pixels share one pair of colour samples.
            let (luma, chroma) = if format == VideoFormat::YUY2 {
                (0, 1)
            } else {
                (1, 0)
            };
            for y in 0..height {
                let row = first.row(y, width.next_multiple_of(2) * 2)?;
                for x in 0..width {
                    let pair = &row[x / 2 * 4..x / 2 * 4 + 4];
                    data.extend(yuv(pair[x % 2 * 2 + luma], pair[chroma], pair[chroma + 2]));
                }
            }
        }
        VideoFormat::NV12 => {
            let colors = planes
                .get(1)
                .ok_or_else(|| anyhow!("the captured frame has no colour"))?;
            for y in 0..height {
                let luma = first.row(y, width)?;
                let chroma = colors.row(y / 2, width.next_multiple_of(2))?;
                for (x, &l) in luma.iter().enumerate() {
                    let at = x / 2 * 2;
                    data.extend(yuv(l, chroma[at], chroma[at + 1]));
                }
            }
        }
        VideoFormat::I420 => {
            let [_, u, v, ..] = planes else {
                bail!("the captured frame has no colour");
            };
            for y in 0..height {
                let luma = first.row(y, width)?;
                let half = width.div_ceil(2);
                let (u, v) = (u.row(y / 2, half)?, v.row(y / 2, half)?);
                for (x, &l) in luma.iter().enumerate() {
                    data.extend(yuv(l, u[x / 2], v[x / 2]));
                }
            }
        }
        other => bail!("cannot use video in the format {other:?}"),
    }
    Ok(frame(size, PixelFormat::Rgbx, data))
}

/// Splits a contiguous planar image into its planes. Many producers send one
/// block and leave the layout implied.
pub(crate) fn split_planes(
    format: VideoFormat,
    size: Size,
    first: Plane<'_>,
) -> Result<Vec<Plane<'_>>> {
    let rows = size.height as usize;
    let luma = first.stride * rows;
    let chroma_rows = rows.div_ceil(2);
    let from = |start: usize| {
        first
            .data
            .get(start..)
            .ok_or_else(|| anyhow!("the captured frame is truncated"))
    };
    Ok(match format {
        VideoFormat::NV12 => vec![
            first,
            Plane {
                data: from(luma)?,
                stride: first.stride,
            },
        ],
        VideoFormat::I420 => {
            let stride = first.stride.div_ceil(2);
            vec![
                first,
                Plane {
                    data: from(luma)?,
                    stride,
                },
                Plane {
                    data: from(luma + stride * chroma_rows)?,
                    stride,
                },
            ]
        }
        _ => vec![first],
    })
}

pub(crate) fn from_jpeg(data: &[u8]) -> Result<PixelFrame> {
    let image = image::load_from_memory_with_format(data, image::ImageFormat::Jpeg)?.into_rgba8();
    let size = Size::new(image.width(), image.height());
    Ok(frame(size, PixelFormat::Rgbx, image.into_raw()))
}

fn frame(size: Size, format: PixelFormat, data: Vec<u8>) -> PixelFrame {
    PixelFrame {
        size,
        format,
        stride: size.width as usize * 4,
        data,
    }
}

/// BT.601 with limited range, what webcams and capture cards send.
fn yuv(y: u8, u: u8, v: u8) -> [u8; 4] {
    let y = (i32::from(y) - 16) * 298;
    let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
    let clamp = |value: i32| ((value + 128) >> 8).clamp(0, 255) as u8;
    [
        clamp(y + 409 * v),
        clamp(y - 100 * u - 208 * v),
        clamp(y + 516 * u),
        255,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREY: [u8; 4] = [130, 130, 130, 255];

    fn plane(data: &[u8], stride: usize) -> Plane<'_> {
        Plane { data, stride }
    }

    #[test]
    fn yuv_reference_colours() {
        assert_eq!(yuv(16, 128, 128), [0, 0, 0, 255]);
        assert_eq!(yuv(235, 128, 128), [255, 255, 255, 255]);
        assert_eq!(yuv(81, 90, 240), [255, 0, 0, 255]);
        assert_eq!(yuv(128, 128, 128), GREY);
    }

    #[test]
    fn packed_yuv_with_an_odd_width() {
        let row = [16, 128, 235, 128, 128, 128, 0, 128];
        let out = to_rgb(
            VideoFormat::YUY2,
            Size::new(3, 1),
            (0, 0),
            &[plane(&row, 8)],
        )
        .unwrap();
        assert_eq!(out.data[0], 0);
        assert_eq!(out.data[4], 255);
        assert_eq!(out.data[8..12], GREY);
    }

    #[test]
    fn planar_formats_split_from_one_block() {
        for (format, length) in [(VideoFormat::NV12, 12 + 8), (VideoFormat::I420, 12 + 4 + 4)] {
            let data = vec![128; length];
            let size = Size::new(3, 3);
            let planes = split_planes(format, size, plane(&data, 4)).unwrap();
            let out = to_rgb(format, size, (0, 0), &planes).unwrap();
            assert_eq!(out.data.len(), 36);
            assert!(out.data.chunks(4).all(|p| p == GREY));
        }
    }

    #[test]
    fn direct_formats_honour_the_origin() {
        let data: Vec<u8> = (0..4 * 4 * 3).collect();
        let out = to_rgb(
            VideoFormat::BGRx,
            Size::new(2, 1),
            (1, 2),
            &[plane(&data, 16)],
        )
        .unwrap();
        assert_eq!(out.data, [36, 37, 38, 39, 40, 41, 42, 43]);
        assert_eq!(out.format, PixelFormat::Bgrx);
    }

    #[test]
    fn truncated_frames_are_errors() {
        let size = Size::new(4, 4);
        for format in [
            VideoFormat::BGRx,
            VideoFormat::RGB,
            VideoFormat::YUY2,
            VideoFormat::NV12,
            VideoFormat::I420,
        ] {
            let data = [0; 20];
            let result = split_planes(format, size, plane(&data, 16))
                .and_then(|planes| to_rgb(format, size, (0, 0), &planes));
            assert!(result.is_err(), "{format:?}");
        }
        assert!(from_jpeg(&[1, 2, 3]).is_err());
    }
}
