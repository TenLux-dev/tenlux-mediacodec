/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! RAII and status-checking layer over the Android NDK MediaCodec/MediaFormat API.
//!
//! On Android this is a thin wrapper over `ndk-sys`. On every other target the same public surface exists but
//! constructors return `NotImplemented`, which lets the parsers and the high-level API type-check on a desktop.
//!
//! Every NDK status is returned to the caller or, for destructor paths that cannot return, logged. Input and output
//! buffers are guards borrowing the codec; dropping an input guard returns its slot empty, dropping an output guard
//! releases it with `render = false` unless it was released explicitly.

#[cfg(target_os = "android")]
mod android;
#[cfg(not(target_os = "android"))]
mod unavailable;

#[cfg(target_os = "android")]
pub use android::*;
#[cfg(not(target_os = "android"))]
pub use unavailable::*;

use directories::PositiveAvailabilityCache;
use std::sync::{Mutex, OnceLock};

/// The availability cache stores **only positive** probe results. A missing decoder may appear after a codec pack
/// update or a vendor service restart, so caching `false` for the lifetime of the process (the behaviour of the
/// original Ladybird backend) is deliberately not reproduced here.
fn availability_cache() -> &'static Mutex<PositiveAvailabilityCache> {
    static CACHE: OnceLock<Mutex<PositiveAvailabilityCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PositiveAvailabilityCache::default()))
}

/// Probes whether the platform exposes a decoder for `mime`. Positive results are cached because the set of
/// installed codecs changes rarely; negative results are retried on every call.
pub fn decoder_is_available(mime: &str) -> bool {
    {
        let cache = availability_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.contains(mime) {
            return true;
        }
    }
    let available = Codec::create_decoder(mime).is_ok();
    if available {
        availability_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remember(mime);
    }
    available
}

/// Forgets all positive probe results, for example after a codec-pack update was observed.
pub fn clear_decoder_availability_cache() {
    availability_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

mod directories {
    use std::collections::HashSet;

    /// A tiny set of MIME types known to have a decoder. Kept separate from the FFI so its cache policy is testable
    /// on the host without a device.
    #[derive(Default, Debug)]
    pub struct PositiveAvailabilityCache {
        available: HashSet<String>,
    }

    impl PositiveAvailabilityCache {
        pub fn contains(&self, mime: &str) -> bool {
            self.available.contains(mime)
        }

        /// Records a probe only when it succeeded; `false` must never be stored here.
        pub fn record_probe(&mut self, mime: &str, available: bool) {
            if available {
                self.available.insert(mime.to_owned());
            }
        }

        pub fn remember(&mut self, mime: &str) {
            self.record_probe(mime, true);
        }

        pub fn clear(&mut self) {
            self.available.clear();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn negative_probe_is_never_cached_but_positive_is() {
            let mut cache = PositiveAvailabilityCache::default();
            cache.record_probe("video/avc", false);
            assert!(!cache.contains("video/avc"));
            // Once the platform gains the decoder, the next probe can succeed.
            cache.record_probe("video/avc", true);
            assert!(cache.contains("video/avc"));
            cache.clear();
            assert!(!cache.contains("video/avc"));
        }
    }
}
