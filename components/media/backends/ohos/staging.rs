/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Servo's private fetch/staging policy for custom media sources.
//!
//! The `ohos-media` crate provides only the native *mechanism* (the `readAt`
//! bridge and the size-gated attach); the buffering strategy is servo's own.
//! Servo's network stack fetches one byte range at a time and pushes the
//! downloaded chunks in here, while the native player pulls them out through
//! [`DataSource::read_at`]. This module implements that single-fetch,
//! clear-on-seek staging window.
//!
//! [`Staging`] is the pure policy (no native dependencies); [`StagingSource`]
//! wraps it in a lock and adapts it to the crate's [`DataSource`] trait so the
//! same `Arc` can be shared with the native mechanism and pushed from servo's
//! network thread.

use std::sync::Mutex;

use log::debug;
use ohos_media::{DataSource, Read};

const DEFAULT_CACHE_SIZE: usize = 8 * 1024 * 1024; // 8MB

/// A single contiguous staging window fed by one fetch at a time.
///
/// Two threads interact with it:
/// 1. The AVPlayer-internal thread, which reads via [`Staging::read`].
/// 2. Servo's network thread, which pushes downloaded bytes via
///    [`Staging::push`].
///
/// The caller ([`StagingSource`]) serializes both behind a lock.
struct Staging {
    /// Byte position of the first byte currently held in `buffer`.
    buffer_data_head: i64,
    /// Whether a fetch is currently in flight for the staged window.
    has_active_request: bool,
    /// Whether a seek (buffer reset + new fetch) is in progress. While set,
    /// reads return empty and pushes are discarded until the new fetch is
    /// acknowledged via [`Staging::notify_seek_done`].
    is_seeking: bool,
    buffer: Vec<u8>,
}

impl Staging {
    fn new() -> Self {
        Staging {
            buffer_data_head: 0,
            has_active_request: false,
            is_seeking: false,
            buffer: Vec::with_capacity(DEFAULT_CACHE_SIZE),
        }
    }

    /// Acknowledges that the fetch for a new seek position has been scheduled,
    /// allowing reads and pushes to resume.
    fn notify_seek_done(&mut self) {
        self.is_seeking = false;
    }

    /// Fills `dest` with staged bytes starting at `pos`.
    ///
    /// - [`Read::Filled(n)`]: copied `n` bytes (`n == 0` means nothing is
    ///   available right now but no new fetch is requested; the player retries).
    /// - [`Read::NeedData(pos)`]: the position is not buffered; the window is
    ///   reset to `pos` and a fetch should be (re)started there.
    fn read(&mut self, dest: &mut [u8], pos: i64) -> Read {
        if self.is_seeking {
            debug!(
                "Currently seeking, cannot read data at position {}, buffer head is at {}, buffer len is {}, has_active_request: {}",
                pos,
                self.buffer_data_head,
                self.buffer.len(),
                self.has_active_request
            );
            return Read::Filled(0);
        }
        // First check whether we have enough data at that position.
        let pos_offset = pos - self.buffer_data_head;

        let available_data = self.buffer.len() as i64 - pos_offset;
        let need_seek = pos_offset < 0
            || (available_data <= 0
                && (!self.has_active_request
                    || pos >= self.buffer_data_head + self.buffer.capacity() as i64));
        if need_seek {
            debug!(
                "We don't have data at position {}, buffer head is at {}, buffer len is {}, has_active_request: {}",
                pos,
                self.buffer_data_head,
                self.buffer.len(),
                self.has_active_request
            );
            self.buffer.clear();
            self.buffer_data_head = pos;
            self.has_active_request = true;
            self.is_seeking = true;
            return Read::NeedData(pos as u64);
        }
        let read_len = available_data.clamp(0, dest.len() as i64) as usize;
        if read_len == 0 {
            debug!(
                "No available data to read at position {}, buffer head is at {}, buffer len is {}, has_active_request: {}",
                pos,
                self.buffer_data_head,
                self.buffer.len(),
                self.has_active_request
            );
            return Read::Filled(0);
        }
        dest[..read_len]
            .copy_from_slice(&self.buffer[(pos_offset) as usize..(pos_offset as usize + read_len)]);

        Read::Filled(read_len)
    }

    /// Appends downloaded bytes to the staging window. Returns `false` when
    /// the window is full (the caller should signal the network stack to stop
    /// pushing for now).
    fn push(&mut self, data: Vec<u8>) -> bool {
        // Reject data while a seek is in progress. Between the buffer being
        // cleared/reset for a new seek position and the old fetch being
        // cancelled, stale data from the previous fetch could arrive and
        // corrupt the buffer (it would be appended as if it started at the
        // new seek position). Silently discard it.
        if self.is_seeking {
            return true;
        }
        if self.buffer.len() + data.len() > self.buffer.capacity() {
            debug!(
                "Buffer is full, cannot push more data, current head: {}, current len: {}, incoming data len: {}, capacity: {}",
                self.buffer_data_head,
                self.buffer.len(),
                data.len(),
                self.buffer.capacity()
            );
            self.has_active_request = false;
            return false;
        }
        self.buffer.extend_from_slice(&data);
        true
    }

    /// Signals that no more data will be pushed for the current request.
    fn end_of_stream(&mut self) {
        self.has_active_request = false;
    }
}

/// Servo's staging policy adapted to the crate's [`DataSource`] boundary.
///
/// `read_at` locks the staging window, serves the read, and returns *before*
/// the crate relays any [`Read::NeedData`] request to the embedder — so the
/// (possibly blocking) need-data callback runs outside this lock and cannot
/// deadlock against a concurrent [`StagingSource::push`].
pub struct StagingSource {
    staging: Mutex<Staging>,
}

impl StagingSource {
    pub fn new() -> Self {
        StagingSource {
            staging: Mutex::new(Staging::new()),
        }
    }

    /// Appends downloaded bytes. Returns `false` when the window is full.
    pub fn push(&self, data: Vec<u8>) -> bool {
        self.staging.lock().unwrap().push(data)
    }

    /// Signals that no more data will be pushed for the current request.
    pub fn end_of_stream(&self) {
        self.staging.lock().unwrap().end_of_stream();
    }

    /// Acknowledges that the fetch for a new seek position has been scheduled.
    pub fn notify_seek_done(&self) {
        self.staging.lock().unwrap().notify_seek_done();
    }
}

impl DataSource for StagingSource {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> Read {
        self.staging.lock().unwrap().read(buf, pos as i64)
    }
}
