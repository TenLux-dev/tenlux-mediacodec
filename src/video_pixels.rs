/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Output layout and pixel conversion for MediaCodec video frames.
//!
//! MediaCodec delivers 8-bit 4:2:0 frames as planar I420 or as a semi-planar NV12-like buffer, possibly with row
//! padding and a crop rectangle. This module normalizes the visible rectangle into packed planar I420. It owns its
//! destination layout type instead of borrowing a frame pool's type, so it is usable outside Ladybird.

use crate::error::{MediaCodecError, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputColorFormat {
    Yuv420Planar,
    Yuv420SemiPlanar,
    Yuv420Flexible,
    QcomSemiPlanar00,
    QcomSemiPlanar04,
    TiSemiPlanar,
    MtkSemiPlanar01,
    MtkSemiPlanar02,
    Unsupported(i32),
}

impl OutputColorFormat {
    pub const fn from_raw(value: i32) -> Self {
        match value {
            19 => Self::Yuv420Planar,
            21 => Self::Yuv420SemiPlanar,
            0x7F42_0888 => Self::Yuv420Flexible,
            0x7FA3_0C00 => Self::QcomSemiPlanar00,
            0x7FA3_0C04 => Self::QcomSemiPlanar04,
            0x7F00_0100 => Self::TiSemiPlanar,
            0x7F00_0001 => Self::MtkSemiPlanar01,
            0x7F00_0002 => Self::MtkSemiPlanar02,
            other => Self::Unsupported(other),
        }
    }

    pub const fn raw(self) -> i32 {
        match self {
            Self::Yuv420Planar => 19,
            Self::Yuv420SemiPlanar => 21,
            Self::Yuv420Flexible => 0x7F42_0888,
            Self::QcomSemiPlanar00 => 0x7FA3_0C00,
            Self::QcomSemiPlanar04 => 0x7FA3_0C04,
            Self::TiSemiPlanar => 0x7F00_0100,
            Self::MtkSemiPlanar01 => 0x7F00_0001,
            Self::MtkSemiPlanar02 => 0x7F00_0002,
            Self::Unsupported(value) => value,
        }
    }

    pub const fn is_supported(self) -> bool {
        !matches!(self, Self::Unsupported(_))
    }

    pub const fn is_planar(self) -> bool {
        matches!(self, Self::Yuv420Planar)
    }

    pub const fn is_semi_planar(self) -> bool {
        self.is_supported() && !self.is_planar()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputLayout {
    /// Visible picture width after crop.
    pub width: u32,
    /// Visible picture height after crop.
    pub height: u32,
    pub stride: usize,
    pub slice_height: usize,
    pub crop_left: usize,
    pub crop_top: usize,
    pub color_format: OutputColorFormat,
}

fn corrupted(description: &'static str) -> MediaCodecError {
    MediaCodecError::corrupted(description)
}

impl OutputLayout {
    #[allow(clippy::too_many_arguments)]
    pub fn from_format_values(
        format_width: u32,
        format_height: u32,
        stride: Option<u32>,
        slice_height: Option<u32>,
        crop_left: Option<i32>,
        crop_top: Option<i32>,
        crop_right: Option<i32>,
        crop_bottom: Option<i32>,
        color_format: i32,
    ) -> Result<Self> {
        let color_format = OutputColorFormat::from_raw(color_format);
        if !color_format.is_supported() {
            return Err(MediaCodecError::not_implemented(format!(
                "MediaCodec output color format {} is not supported",
                color_format.raw()
            )));
        }
        if format_width == 0 || format_height == 0 {
            return Err(corrupted("MediaCodec output format has an empty size"));
        }
        let format_width_usize = format_width as usize;
        let format_height_usize = format_height as usize;
        let stride = stride.unwrap_or(format_width) as usize;
        let slice_height = slice_height.unwrap_or(format_height) as usize;
        if stride < format_width_usize || slice_height < format_height_usize {
            return Err(corrupted(
                "MediaCodec output stride or slice height is smaller than its size",
            ));
        }

        let left = crop_left.unwrap_or(0);
        let top = crop_top.unwrap_or(0);
        if left < 0 || top < 0 {
            return Err(corrupted("MediaCodec output crop starts outside the picture"));
        }
        let left = left as usize;
        let top = top as usize;
        let (right, bottom) = match (crop_right, crop_bottom) {
            (Some(right), Some(bottom)) => {
                if right < 0 || bottom < 0 {
                    return Err(corrupted("MediaCodec output crop ends outside the picture"));
                }
                (right as usize, bottom as usize)
            }
            (None, None) => (
                format_width_usize
                    .checked_sub(1)
                    .ok_or_else(|| corrupted("Empty output format"))?,
                format_height_usize
                    .checked_sub(1)
                    .ok_or_else(|| corrupted("Empty output format"))?,
            ),
            _ => return Err(corrupted("MediaCodec output crop has only one of right and bottom")),
        };
        if right >= format_width_usize || bottom >= format_height_usize || right < left || bottom < top {
            return Err(corrupted("MediaCodec output crop rectangle is outside the picture"));
        }
        let width = right
            .checked_sub(left)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| corrupted("MediaCodec output crop width overflowed"))?;
        let height = bottom
            .checked_sub(top)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| corrupted("MediaCodec output crop height overflowed"))?;
        if width == 0 || height == 0 {
            return Err(corrupted("MediaCodec output crop is empty"));
        }
        let width = u32::try_from(width).map_err(|_| corrupted("MediaCodec output width is too large"))?;
        let height = u32::try_from(height).map_err(|_| corrupted("MediaCodec output height is too large"))?;
        Ok(Self {
            width,
            height,
            stride,
            slice_height,
            crop_left: left,
            crop_top: top,
            color_format,
        })
    }
}

/// Packed planar I420 destination layout. It is deliberately a plain value type so callers can copy rows directly
/// into a host frame, into a pool slot, or into a plain byte vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct I420PlaneLayout {
    pub y_size: usize,
    pub u_offset: usize,
    pub u_size: usize,
    pub v_offset: usize,
    pub v_size: usize,
    pub total_byte_count: usize,
}

impl I420PlaneLayout {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let width = usize::try_from(width).map_err(|_| corrupted("I420 width does not fit usize"))?;
        let height = usize::try_from(height).map_err(|_| corrupted("I420 height does not fit usize"))?;
        if width == 0 || height == 0 {
            return Err(corrupted("I420 frame has an empty size"));
        }
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        let y_size = width
            .checked_mul(height)
            .ok_or_else(|| corrupted("I420 Y plane size overflowed"))?;
        let chroma_size = chroma_width
            .checked_mul(chroma_height)
            .ok_or_else(|| corrupted("I420 chroma plane size overflowed"))?;
        let u_offset = y_size;
        let v_offset = u_offset
            .checked_add(chroma_size)
            .ok_or_else(|| corrupted("I420 V offset overflowed"))?;
        let total_byte_count = v_offset
            .checked_add(chroma_size)
            .ok_or_else(|| corrupted("I420 frame size overflowed"))?;
        Ok(Self {
            y_size,
            u_offset,
            u_size: chroma_size,
            v_offset,
            v_size: chroma_size,
            total_byte_count,
        })
    }

    pub const fn chroma_size(&self) -> usize {
        self.u_size
    }
}

fn source_slice(source: &[u8], offset: usize, length: usize) -> Result<&[u8]> {
    let end = offset
        .checked_add(length)
        .ok_or_else(|| corrupted("MediaCodec output buffer offset overflowed"))?;
    source
        .get(offset..end)
        .ok_or_else(|| corrupted("MediaCodec output buffer is shorter than its layout"))
}

fn destination_plane_range(
    plane_offset: usize,
    plane_size: usize,
    row: usize,
    row_width: usize,
    total_size: usize,
) -> Result<usize> {
    let row_start = row
        .checked_mul(row_width)
        .ok_or_else(|| corrupted("Destination frame row offset overflowed"))?;
    let row_end = row_start
        .checked_add(row_width)
        .ok_or_else(|| corrupted("Destination frame row offset overflowed"))?;
    if row_end > plane_size {
        return Err(corrupted("Destination video frame plane is too small"));
    }
    let offset = plane_offset
        .checked_add(row_start)
        .ok_or_else(|| corrupted("Destination frame offset overflowed"))?;
    let end = offset
        .checked_add(row_width)
        .ok_or_else(|| corrupted("Destination frame offset overflowed"))?;
    if end > total_size {
        return Err(corrupted("Destination video frame layout exceeds its buffer"));
    }
    Ok(offset)
}

/// Copies the visible rectangle of a MediaCodec output buffer into packed planar I420.
///
/// `write(offset, row)` receives each destination row. All source and destination ranges are checked before a row
/// is emitted. A callback cannot signal failure; callers that need fallible writes should validate them ahead or
/// copy into their own staging buffer.
pub fn copy_output_to_i420(
    source: &[u8],
    output: &OutputLayout,
    destination_layout: &I420PlaneLayout,
    destination_capacity: usize,
    mut write: impl FnMut(usize, &[u8]),
) -> Result<()> {
    if !output.color_format.is_supported() {
        return Err(MediaCodecError::not_implemented(format!(
            "MediaCodec output color format {} is not supported",
            output.color_format.raw()
        )));
    }
    let width = output.width as usize;
    let height = output.height as usize;
    if width == 0 || height == 0 {
        return Err(corrupted("MediaCodec output layout is empty"));
    }
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let y_needed = width
        .checked_mul(height)
        .ok_or_else(|| corrupted("Destination Y plane size overflowed"))?;
    let chroma_needed = chroma_width
        .checked_mul(chroma_height)
        .ok_or_else(|| corrupted("Destination chroma plane size overflowed"))?;

    if destination_layout.total_byte_count > destination_capacity
        || destination_layout.y_size < y_needed
        || destination_layout.u_size < chroma_needed
        || destination_layout.v_size < chroma_needed
    {
        return Err(corrupted("Destination video frame layout does not fit its buffer"));
    }
    let total_size = destination_layout.total_byte_count;
    let stride = output.stride;
    let slice_height = output.slice_height;
    if output.crop_left >= stride || output.crop_top >= slice_height {
        return Err(corrupted("MediaCodec output crop lies outside its buffer"));
    }
    if output.crop_left.checked_add(width).is_none_or(|end| end > stride)
        || output.crop_top.checked_add(height).is_none_or(|end| end > slice_height)
    {
        return Err(corrupted("MediaCodec output crop exceeds its stride or slice height"));
    }
    let y_plane_size = stride
        .checked_mul(slice_height)
        .ok_or_else(|| corrupted("MediaCodec output Y plane size overflowed"))?;

    for row in 0..height {
        let source_row = output
            .crop_top
            .checked_add(row)
            .ok_or_else(|| corrupted("Y row overflowed"))?;
        let source_offset = source_row
            .checked_mul(stride)
            .and_then(|offset| offset.checked_add(output.crop_left))
            .ok_or_else(|| corrupted("Y row offset overflowed"))?;
        let source_row_slice = source_slice(source, source_offset, width)?;
        let destination_offset = destination_plane_range(0, destination_layout.y_size, row, width, total_size)?;
        write(destination_offset, source_row_slice);
    }

    let chroma_crop_left = output.crop_left / 2;
    let chroma_crop_top = output.crop_top / 2;
    match output.color_format {
        OutputColorFormat::Yuv420Planar => {
            if !stride.is_multiple_of(2) {
                return Err(corrupted("Planar 4:2:0 output has an odd stride"));
            }
            let chroma_stride = stride / 2;
            let chroma_slice_height = slice_height.div_ceil(2);
            if chroma_stride < chroma_width
                || chroma_crop_left > chroma_stride.saturating_sub(chroma_width)
                || chroma_crop_top > chroma_slice_height.saturating_sub(chroma_height)
                || chroma_crop_top
                    .checked_add(chroma_height)
                    .is_none_or(|end| end > chroma_slice_height)
            {
                return Err(corrupted("Planar 4:2:0 chroma crop exceeds its buffer"));
            }
            let chroma_plane_size = chroma_stride
                .checked_mul(chroma_slice_height)
                .ok_or_else(|| corrupted("Planar chroma plane size overflowed"))?;
            let u_plane_offset = y_plane_size;
            let v_plane_offset = y_plane_size
                .checked_add(chroma_plane_size)
                .ok_or_else(|| corrupted("Planar V plane offset overflowed"))?;
            let needed = v_plane_offset
                .checked_add(chroma_plane_size)
                .ok_or_else(|| corrupted("Planar output size overflowed"))?;
            if source.len() < needed {
                return Err(corrupted("MediaCodec planar output buffer is too small"));
            }
            for row in 0..chroma_height {
                let source_row = chroma_crop_top
                    .checked_add(row)
                    .ok_or_else(|| corrupted("Chroma row overflowed"))?;
                let row_offset = source_row
                    .checked_mul(chroma_stride)
                    .and_then(|offset| offset.checked_add(chroma_crop_left))
                    .ok_or_else(|| corrupted("Chroma row offset overflowed"))?;
                let u_source = source_slice(
                    source,
                    u_plane_offset
                        .checked_add(row_offset)
                        .ok_or_else(|| corrupted("U offset overflowed"))?,
                    chroma_width,
                )?;
                let v_source = source_slice(
                    source,
                    v_plane_offset
                        .checked_add(row_offset)
                        .ok_or_else(|| corrupted("V offset overflowed"))?,
                    chroma_width,
                )?;
                let u_destination = destination_plane_range(
                    destination_layout.u_offset,
                    destination_layout.u_size,
                    row,
                    chroma_width,
                    total_size,
                )?;
                let v_destination = destination_plane_range(
                    destination_layout.v_offset,
                    destination_layout.v_size,
                    row,
                    chroma_width,
                    total_size,
                )?;
                write(u_destination, u_source);
                write(v_destination, v_source);
            }
        }
        _ => {
            let semi_planar_rows = slice_height.div_ceil(2);
            if chroma_crop_left > stride.saturating_sub(chroma_width.saturating_mul(2))
                || chroma_crop_top > semi_planar_rows.saturating_sub(chroma_height)
                || chroma_crop_top
                    .checked_add(chroma_height)
                    .is_none_or(|end| end > semi_planar_rows)
            {
                return Err(corrupted("Semi-planar 4:2:0 chroma crop exceeds its buffer"));
            }
            let uv_offset = y_plane_size;
            let needed = uv_offset
                .checked_add(
                    stride
                        .checked_mul(semi_planar_rows)
                        .ok_or_else(|| corrupted("UV plane size overflowed"))?,
                )
                .ok_or_else(|| corrupted("Semi-planar output size overflowed"))?;
            if source.len() < needed {
                return Err(corrupted("MediaCodec semi-planar output buffer is too small"));
            }
            let source_pair_start = chroma_crop_left
                .checked_mul(2)
                .ok_or_else(|| corrupted("Chroma pair offset overflowed"))?;
            let source_row_bytes = chroma_width
                .checked_mul(2)
                .ok_or_else(|| corrupted("Chroma row bytes overflowed"))?;
            let mut u_row = vec![0u8; chroma_width];
            let mut v_row = vec![0u8; chroma_width];
            for row in 0..chroma_height {
                let source_row = chroma_crop_top
                    .checked_add(row)
                    .ok_or_else(|| corrupted("Chroma row overflowed"))?;
                let source_offset = uv_offset
                    .checked_add(
                        source_row
                            .checked_mul(stride)
                            .ok_or_else(|| corrupted("UV row offset overflowed"))?,
                    )
                    .and_then(|offset| offset.checked_add(source_pair_start))
                    .ok_or_else(|| corrupted("UV row offset overflowed"))?;
                let uv_row = source_slice(source, source_offset, source_row_bytes)?;
                for (pair, (u, v)) in uv_row
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(u_row.iter_mut().zip(v_row.iter_mut()))
                {
                    *u = pair[0];
                    *v = pair[1];
                }
                let u_destination = destination_plane_range(
                    destination_layout.u_offset,
                    destination_layout.u_size,
                    row,
                    chroma_width,
                    total_size,
                )?;
                let v_destination = destination_plane_range(
                    destination_layout.v_offset,
                    destination_layout.v_size,
                    row,
                    chroma_width,
                    total_size,
                )?;
                write(u_destination, &u_row);
                write(v_destination, &v_row);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCategory;

    fn planar_layout(width: usize, height: usize) -> (I420PlaneLayout, usize) {
        let layout = I420PlaneLayout::new(width as u32, height as u32).unwrap();
        let capacity = layout.total_byte_count;
        (layout, capacity)
    }

    fn copy(source: &[u8], output: &OutputLayout, layout: &I420PlaneLayout, capacity: usize) -> Result<Vec<u8>> {
        let mut destination = vec![0u8; capacity];
        copy_output_to_i420(source, output, layout, capacity, |offset, row| {
            destination[offset..offset + row.len()].copy_from_slice(row);
        })?;
        Ok(destination)
    }

    #[test]
    fn planar_output_with_crop_and_row_padding_is_converted() {
        let stride = 8usize;
        let slice_height = 8usize;
        let mut source = vec![0u8; stride * slice_height + (stride / 2) * (slice_height / 2) * 2];
        for row in 0..slice_height {
            for column in 0..stride {
                source[row * stride + column] = (row * stride + column) as u8;
            }
        }
        let u_base = stride * slice_height;
        let chroma_plane = (stride / 2) * (slice_height / 2);
        for index in 0..chroma_plane {
            source[u_base + index] = 100u8.wrapping_add(index as u8);
            source[u_base + chroma_plane + index] = 200u8.wrapping_add(index as u8);
        }
        let output =
            OutputLayout::from_format_values(8, 8, Some(8), Some(8), Some(2), Some(2), Some(5), Some(5), 19).unwrap();
        assert_eq!((output.width, output.height), (4, 4));
        let (layout, capacity) = planar_layout(4, 4);
        let destination = copy(&source, &output, &layout, capacity).unwrap();
        for row in 0..4usize {
            for column in 0..4usize {
                assert_eq!(destination[row * 4 + column], ((row + 2) * stride + column + 2) as u8);
            }
        }
        for row in 0..2usize {
            for column in 0..2usize {
                assert_eq!(
                    destination[layout.u_offset + row * 2 + column],
                    100u8.wrapping_add(((row + 1) * (stride / 2) + column + 1) as u8)
                );
                assert_eq!(
                    destination[layout.v_offset + row * 2 + column],
                    200u8.wrapping_add(((row + 1) * (stride / 2) + column + 1) as u8)
                );
            }
        }
    }

    #[test]
    fn semi_planar_nv12_output_with_crop_is_deinterleaved() {
        let stride = 8usize;
        let slice_height = 4usize;
        let mut source = vec![0u8; stride * slice_height + stride * (slice_height / 2)];
        for row in 0..slice_height {
            for column in 0..stride {
                source[row * stride + column] = (row * stride + column) as u8;
            }
        }
        let uv_base = stride * slice_height;
        for row in 0..2usize {
            for column in 0..stride {
                source[uv_base + row * stride + column] = if column % 2 == 0 { 40 } else { 80 } + row as u8;
            }
        }
        let output = OutputLayout::from_format_values(
            6,
            4,
            Some(stride as u32),
            Some(slice_height as u32),
            Some(2),
            Some(0),
            Some(5),
            Some(3),
            21,
        )
        .unwrap();
        assert_eq!((output.width, output.height), (4, 4));
        let (layout, capacity) = planar_layout(4, 4);
        let destination = copy(&source, &output, &layout, capacity).unwrap();
        for row in 0..4usize {
            for column in 0..4usize {
                assert_eq!(destination[row * 4 + column], (row * stride + column + 2) as u8);
            }
        }
        for row in 0..2usize {
            for column in 0..2usize {
                assert_eq!(destination[layout.u_offset + row * 2 + column], 40 + row as u8);
                assert_eq!(destination[layout.v_offset + row * 2 + column], 80 + row as u8);
            }
        }
    }

    #[test]
    fn odd_visible_dimensions_round_the_chroma_planes_up() {
        let stride = 4usize;
        let slice_height = 4usize;
        let mut source = vec![0u8; stride * slice_height + stride * 2];
        for (index, byte) in source.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let output =
            OutputLayout::from_format_values(4, 4, Some(4), Some(4), Some(0), Some(0), Some(2), Some(2), 21).unwrap();
        assert_eq!((output.width, output.height), (3, 3));
        let (layout, capacity) = planar_layout(3, 3);
        assert_eq!(layout.u_size, 4);
        let destination = copy(&source, &output, &layout, capacity).unwrap();
        for row in 0..2usize {
            for column in 0..2usize {
                let uv = stride * slice_height + row * stride + column * 2;
                assert_eq!(destination[layout.u_offset + row * 2 + column], source[uv]);
                assert_eq!(destination[layout.v_offset + row * 2 + column], source[uv + 1]);
            }
        }
    }

    #[test]
    fn vendor_color_formats_are_mapped_to_semi_planar_and_unknown_ones_refused() {
        for raw in [
            21,
            0x7F42_0888,
            0x7FA3_0C00,
            0x7FA3_0C04,
            0x7F00_0100,
            0x7F00_0001,
            0x7F00_0002,
        ] {
            let format = OutputColorFormat::from_raw(raw);
            assert!(format.is_supported());
            assert!(format.is_semi_planar(), "format {raw:#x}");
            assert_eq!(format.raw(), raw);
        }
        assert!(OutputColorFormat::from_raw(19).is_planar());
        let unknown = OutputColorFormat::from_raw(0x7F00_0003);
        assert!(!unknown.is_supported());
        let error =
            OutputLayout::from_format_values(4, 4, Some(4), Some(4), None, None, None, None, 0x7F00_0003).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn truncated_source_and_small_destination_are_refused() {
        let output = OutputLayout::from_format_values(4, 4, Some(4), Some(4), None, None, None, None, 21).unwrap();
        let (layout, capacity) = planar_layout(4, 4);
        let error = copy(&[0u8; 10], &output, &layout, capacity).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);

        let source = vec![0u8; capacity];
        let error = copy(&source, &output, &layout, capacity.saturating_sub(1)).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);

        let error = OutputLayout::from_format_values(4, 4, Some(4), Some(4), Some(3), Some(0), Some(1), Some(3), 21)
            .unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);
    }
}
