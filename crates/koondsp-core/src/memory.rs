// SPDX-License-Identifier: GPL-3.0-or-later
//! Large buffers for the audio thread.

use std::hint::black_box;

/// Smallest page of memory of any system this runs on, in bytes.
const PAGE: usize = 4096;

/// Allocates a buffer and writes to all of its pages. The system only provides memory once it is
/// written to, which must not happen later, on the audio thread.
pub fn touched<T: Copy>(value: T, length: usize) -> Vec<T> {
    let mut buffer = vec![value; length];
    for page in buffer.chunks_mut((PAGE / size_of::<T>()).max(1)) {
        // Hidden from the optimiser, which could otherwise ask for untouched memory instead.
        page[0] = black_box(value);
    }
    buffer
}
