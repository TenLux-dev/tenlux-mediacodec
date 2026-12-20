/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Engine-independent errors. The category names deliberately mirror the ones a host media engine is likely to
//! map onto, but this crate has no dependency on any such engine.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    Unknown,
    NeedsMoreInput,
    TryAgain,
    EndOfStream,
    Memory,
    /// The input is malformed or truncated.
    Corrupted,
    /// The call or its arguments are invalid in the current state.
    Invalid,
    /// The input or requested feature is not implemented by this crate or the platform decoder.
    NotImplemented,
    /// The decoder needs a new keyframe before it can continue.
    NeedsResubmission,
}

impl ErrorCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::NeedsMoreInput => "NeedsMoreInput",
            Self::TryAgain => "TryAgain",
            Self::EndOfStream => "EndOfStream",
            Self::Memory => "Memory",
            Self::Corrupted => "Corrupted",
            Self::Invalid => "Invalid",
            Self::NotImplemented => "NotImplemented",
            Self::NeedsResubmission => "NeedsResubmission",
        }
    }
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaCodecError {
    operation: &'static str,
    status: i32,
    category: ErrorCategory,
    description: Option<String>,
}

impl MediaCodecError {
    pub(crate) const fn new(category: ErrorCategory, operation: &'static str, status: i32) -> Self {
        Self {
            operation,
            status,
            category,
            description: None,
        }
    }

    pub fn with_description(category: ErrorCategory, description: impl Into<String>) -> Self {
        Self {
            operation: "decoder",
            status: 0,
            category,
            description: Some(description.into()),
        }
    }

    pub fn invalid(description: impl Into<String>) -> Self {
        Self::with_description(ErrorCategory::Invalid, description)
    }

    pub fn corrupted(description: impl Into<String>) -> Self {
        Self::with_description(ErrorCategory::Corrupted, description)
    }

    pub fn not_implemented(description: impl Into<String>) -> Self {
        Self::with_description(ErrorCategory::NotImplemented, description)
    }

    pub fn memory(description: impl Into<String>) -> Self {
        Self::with_description(ErrorCategory::Memory, description)
    }

    pub const fn category(&self) -> ErrorCategory {
        self.category
    }

    pub const fn status(&self) -> i32 {
        self.status
    }

    pub const fn operation(&self) -> &'static str {
        self.operation
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
}

impl fmt::Display for MediaCodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(description) = &self.description {
            return write!(
                formatter,
                "MediaCodec {} failed ({}): {description}",
                self.operation, self.category
            );
        }
        if self.status == 0 {
            write!(formatter, "MediaCodec {} failed ({})", self.operation, self.category)
        } else {
            write!(
                formatter,
                "MediaCodec {} failed with status {} ({})",
                self.operation, self.status, self.category
            )
        }
    }
}

impl std::error::Error for MediaCodecError {}

pub type Result<T> = std::result::Result<T, MediaCodecError>;
