/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Two bounds-checked big-endian bit readers used by the codec configuration parsers.
//!
//! `BitReader` reads plain byte streams (VP9). `RbspBitReader` reads H.264/H.265 RBSP and drops emulation prevention
//! bytes while walking. Both latch an overrun instead of panicking, so callers check once when a parsed field ends.

pub trait BitReaderValue: Copy {
    const BITS: u32;

    fn from_bits(bits: u64) -> Self;
}

macro_rules! impl_bit_reader_value {
    ($($type:ty),*) => {
        $(
            impl BitReaderValue for $type {
                const BITS: u32 = <$type>::BITS;

                fn from_bits(bits: u64) -> Self {
                    bits as $type
                }
            }
        )*
    };
}

impl_bit_reader_value!(u8, u16, u32, u64);

pub trait ReadBits {
    fn read_bits<T: BitReaderValue>(&mut self, count: usize) -> T;
    fn read_bit(&mut self) -> bool;
}

#[derive(Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    bit_position: usize,
    has_overrun: bool,
}

impl<'a> BitReader<'a> {
    pub const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bit_position: 0,
            has_overrun: false,
        }
    }

    pub fn read_bits<T: BitReaderValue>(&mut self, count: usize) -> T {
        assert!(count <= T::BITS as usize);
        let mut remaining = count;
        if remaining > self.bits_remaining() {
            self.bit_position = self.total_bit_count();
            self.has_overrun = true;
            return T::from_bits(0);
        }
        let mut result: u64 = 0;
        while remaining > 0 {
            let bits_left_in_byte = 8usize.wrapping_sub(self.bit_position % 8);
            let bits_to_take = remaining.min(bits_left_in_byte);
            let byte = u32::from(self.data[self.bit_position / 8]);
            let chunk =
                (byte >> bits_left_in_byte.wrapping_sub(bits_to_take)) & ((1u32 << bits_to_take).wrapping_sub(1));
            result = (result << bits_to_take) | u64::from(chunk);
            self.bit_position = self.bit_position.wrapping_add(bits_to_take);
            remaining = remaining.wrapping_sub(bits_to_take);
        }
        T::from_bits(result)
    }

    pub fn read_bit(&mut self) -> bool {
        self.read_bits::<u8>(1) != 0
    }

    pub fn read_exp_golomb(&mut self) -> u64 {
        let mut leading_zero_count: usize = 0;
        while !self.read_bit() {
            if self.has_overrun {
                return 0;
            }
            leading_zero_count = leading_zero_count.wrapping_add(1);
            if leading_zero_count == 31 {
                self.has_overrun = true;
                return 0;
            }
        }
        (1u64 << leading_zero_count)
            .wrapping_sub(1)
            .wrapping_add(self.read_bits::<u64>(leading_zero_count))
    }

    pub fn skip_bits(&mut self, count: usize) {
        if count > self.bits_remaining() {
            self.bit_position = self.total_bit_count();
            self.has_overrun = true;
            return;
        }
        self.bit_position = self.bit_position.wrapping_add(count);
    }

    pub fn bit_position(&self) -> usize {
        self.bit_position
    }

    pub fn bits_remaining(&self) -> usize {
        self.total_bit_count().wrapping_sub(self.bit_position)
    }

    pub fn has_overrun(&self) -> bool {
        self.has_overrun
    }

    fn total_bit_count(&self) -> usize {
        self.data.len().wrapping_mul(8)
    }
}

impl ReadBits for BitReader<'_> {
    fn read_bits<T: BitReaderValue>(&mut self, count: usize) -> T {
        BitReader::read_bits(self, count)
    }

    fn read_bit(&mut self) -> bool {
        BitReader::read_bit(self)
    }
}

/// Reads an RBSP: NAL payload bytes with the two-byte-zero + `0x03` emulation prevention removed while walking.
#[derive(Clone)]
pub struct RbspBitReader<'a> {
    data: &'a [u8],
    byte_index: usize,
    bit_offset: u8,
    preceding_zero_byte_count: u8,
    has_overrun: bool,
}

impl<'a> RbspBitReader<'a> {
    pub const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_index: 0,
            bit_offset: 0,
            preceding_zero_byte_count: 0,
            has_overrun: false,
        }
    }

    pub fn read_bits<T: BitReaderValue>(&mut self, count: usize) -> T {
        assert!(count <= T::BITS as usize);
        let mut remaining = count;
        let mut result: u64 = 0;
        while remaining > 0 {
            if self.byte_index >= self.data.len() {
                self.has_overrun = true;
                return T::from_bits(0);
            }
            let bits_left_in_byte = 8usize.wrapping_sub(usize::from(self.bit_offset));
            let bits_to_take = remaining.min(bits_left_in_byte);
            let byte = self.data[self.byte_index];
            let chunk = (u32::from(byte) >> bits_left_in_byte.wrapping_sub(bits_to_take))
                & ((1u32 << bits_to_take).wrapping_sub(1));
            result = (result << bits_to_take) | u64::from(chunk);

            self.bit_offset = self.bit_offset.wrapping_add(bits_to_take as u8);
            remaining = remaining.wrapping_sub(bits_to_take);
            if self.bit_offset == 8 {
                self.advance_to_next_byte(byte);
            }
        }
        T::from_bits(result)
    }

    pub fn read_bit(&mut self) -> bool {
        self.read_bits::<u8>(1) != 0
    }

    pub fn skip_bits(&mut self, mut count: usize) {
        while count > 0 {
            let bits_to_skip = count.min(8);
            self.read_bits::<u8>(bits_to_skip);
            count = count.wrapping_sub(bits_to_skip);
        }
    }

    /// `ue(v)`.
    pub fn read_unsigned_exp_golomb(&mut self) -> u32 {
        let mut leading_zero_count: usize = 0;
        while !self.read_bit() {
            if self.has_overrun {
                return 0;
            }
            leading_zero_count = leading_zero_count.wrapping_add(1);
            if leading_zero_count == 31 {
                self.has_overrun = true;
                return 0;
            }
        }
        (1u32 << leading_zero_count)
            .wrapping_sub(1)
            .wrapping_add(self.read_bits::<u32>(leading_zero_count))
    }

    /// `se(v)`.
    pub fn read_signed_exp_golomb(&mut self) -> i32 {
        let code = self.read_unsigned_exp_golomb();
        let magnitude = (code.wrapping_add(1) / 2) as i32;
        if code.is_multiple_of(2) { -magnitude } else { magnitude }
    }

    pub const fn has_overrun(&self) -> bool {
        self.has_overrun
    }

    fn advance_to_next_byte(&mut self, consumed_byte: u8) {
        const EMULATION_PREVENTION_BYTE: u8 = 0x03;

        self.bit_offset = 0;
        self.byte_index = self.byte_index.wrapping_add(1);
        self.preceding_zero_byte_count = if consumed_byte == 0 {
            self.preceding_zero_byte_count.wrapping_add(1)
        } else {
            0
        };

        if self.preceding_zero_byte_count < 2 || self.byte_index >= self.data.len() {
            return;
        }
        if self.data[self.byte_index] == EMULATION_PREVENTION_BYTE {
            self.byte_index = self.byte_index.wrapping_add(1);
            self.preceding_zero_byte_count = 0;
        }
    }
}

impl ReadBits for RbspBitReader<'_> {
    fn read_bits<T: BitReaderValue>(&mut self, count: usize) -> T {
        RbspBitReader::read_bits(self, count)
    }

    fn read_bit(&mut self) -> bool {
        RbspBitReader::read_bit(self)
    }
}
