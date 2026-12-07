//! A small jitter buffer that orders audio fragments by server multimedia
//! time, for embedders that schedule playback themselves (port of the Go
//! client's `timeBuffer`, without the audio device).
//!
//! Push each fragment from
//! [`AudioHandler::playback_data`](crate::handler::AudioHandler::playback_data)
//! with its `mm_time`; a playback thread then sleeps for
//! [`next_due`](JitterBuffer::next_due) and drains
//! [`pop_due`](JitterBuffer::pop_due) with
//! [`Client::mm_time`](crate::client::Client::mm_time):
//!
//! ```
//! use spice::client::{JitterBuffer, MediaClock};
//!
//! let clock = MediaClock::new();
//! clock.set(1000);
//! let mut jb: JitterBuffer<Vec<i16>> = JitterBuffer::new(64);
//! jb.push(1020, vec![3, 4]);
//! jb.push(990, vec![1, 2]);
//! // The fragment for 990 is overdue; 1020 is not yet.
//! let due: Vec<_> = jb.pop_due(clock.mm_time()).collect();
//! assert_eq!(due, vec![(990, vec![1, 2])]);
//! assert!(jb.next_due(clock.mm_time()).is_some());
//! ```
//!
//! Times are wrapping `u32` milliseconds, compared modulo 2³² like
//! [`MediaClock`](crate::client::MediaClock); fragments more than ~24 days
//! apart do not order meaningfully.

use std::collections::VecDeque;
use std::time::Duration;

/// `a` is strictly before `b` in wrapping mm-time.
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// Fragments ordered by multimedia time, with a fixed capacity.
///
/// `T` is the fragment payload: `Vec<i16>` for PCM, `Vec<u8>` for Opus
/// packets, or anything else the embedder decodes to.
#[derive(Clone, Debug)]
pub struct JitterBuffer<T = Vec<i16>> {
    frags: VecDeque<(u32, T)>,
    capacity: usize,
    dropped: u64,
}

impl<T> JitterBuffer<T> {
    /// A buffer holding at most `capacity` fragments (at least 1). When
    /// full, [`push`](Self::push) evicts the oldest fragment. At SPICE's
    /// usual 10 ms per fragment, 50 fragments is half a second.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        JitterBuffer {
            frags: VecDeque::with_capacity(capacity.min(1024)),
            capacity,
            dropped: 0,
        }
    }

    /// Adds a fragment to play at `mm_time`. Fragments are kept sorted;
    /// equal times keep arrival order. If the buffer was full, the oldest
    /// fragment is evicted and returned (it is also counted in
    /// [`dropped`](Self::dropped)).
    pub fn push(&mut self, mm_time: u32, fragment: T) -> Option<(u32, T)> {
        let evicted = if self.frags.len() >= self.capacity {
            self.dropped += 1;
            self.frags.pop_front()
        } else {
            None
        };
        // Fragments almost always arrive in order: search from the back.
        let mut i = self.frags.len();
        while i > 0 && before(mm_time, self.frags[i - 1].0) {
            i -= 1;
        }
        self.frags.insert(i, (mm_time, fragment));
        evicted
    }

    /// Removes and yields, in time order, every fragment due at `now_mm`
    /// (its time is `<= now_mm`). Each item is `(mm_time, fragment)`, so
    /// the caller can drop fragments that are too late. Fragments not
    /// consumed from the iterator stay in the buffer.
    pub fn pop_due(&mut self, now_mm: u32) -> impl Iterator<Item = (u32, T)> + '_ {
        std::iter::from_fn(move || {
            let &(t, _) = self.frags.front()?;
            if before(now_mm, t) {
                None
            } else {
                self.frags.pop_front()
            }
        })
    }

    /// How long until the earliest fragment is due, as seen at `now_mm`
    /// (zero if it is already due), or `None` if the buffer is empty.
    pub fn next_due(&self, now_mm: u32) -> Option<Duration> {
        let t = self.next_time()?;
        let d = t.wrapping_sub(now_mm) as i32;
        Some(Duration::from_millis(u64::try_from(d).unwrap_or(0)))
    }

    /// The multimedia time of the earliest fragment.
    pub fn next_time(&self) -> Option<u32> {
        self.frags.front().map(|f| f.0)
    }

    /// Number of buffered fragments.
    pub fn len(&self) -> usize {
        self.frags.len()
    }

    /// Whether the buffer is empty.
    pub fn is_empty(&self) -> bool {
        self.frags.is_empty()
    }

    /// The maximum number of buffered fragments.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Fragments evicted because the buffer was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Discards every buffered fragment (e.g. on playback stop).
    pub fn clear(&mut self) {
        self.frags.clear();
    }
}

impl<T> Default for JitterBuffer<T> {
    /// A buffer of 100 fragments (one second at 10 ms per fragment).
    fn default() -> Self {
        JitterBuffer::new(100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_and_pops_due() {
        let mut jb = JitterBuffer::new(8);
        assert!(jb.is_empty());
        assert_eq!(jb.next_due(0), None);
        jb.push(30, 'c');
        jb.push(10, 'a');
        jb.push(20, 'b');
        jb.push(20, 'B');
        assert_eq!(jb.len(), 4);
        assert_eq!(jb.next_time(), Some(10));
        assert_eq!(jb.next_due(4), Some(Duration::from_millis(6)));
        assert_eq!(jb.next_due(15), Some(Duration::ZERO));
        assert_eq!(jb.pop_due(5).count(), 0);
        let due: Vec<_> = jb.pop_due(20).collect();
        assert_eq!(due, vec![(10, 'a'), (20, 'b'), (20, 'B')]);
        assert_eq!(jb.len(), 1);
        // Partially consumed iterator leaves the rest.
        jb.push(31, 'd');
        assert_eq!(jb.pop_due(100).next(), Some((30, 'c')));
        assert_eq!(jb.len(), 1);
        jb.clear();
        assert!(jb.is_empty());
    }

    #[test]
    fn bounded() {
        let jb: JitterBuffer<()> = JitterBuffer::new(0);
        assert_eq!(jb.capacity(), 1);
        let mut jb = JitterBuffer::new(3);
        for t in 0..3 {
            assert_eq!(jb.push(t, t), None);
        }
        assert_eq!(jb.push(3, 3), Some((0, 0)));
        assert_eq!(jb.push(4, 4), Some((1, 1)));
        assert_eq!(jb.len(), 3);
        assert_eq!(jb.dropped(), 2);
        assert_eq!(
            jb.pop_due(u32::MAX / 2).map(|f| f.0).collect::<Vec<_>>(),
            [2, 3, 4]
        );
    }

    #[test]
    fn wraps() {
        let mut jb = JitterBuffer::default();
        jb.push(5, ());
        jb.push(u32::MAX - 5, ());
        assert_eq!(jb.next_time(), Some(u32::MAX - 5));
        assert_eq!(jb.next_due(u32::MAX - 10), Some(Duration::from_millis(5)));
        let due: Vec<_> = jb.pop_due(0).map(|f| f.0).collect();
        assert_eq!(due, [u32::MAX - 5]);
        assert_eq!(jb.next_due(0), Some(Duration::from_millis(5)));
        assert_eq!(jb.pop_due(5).count(), 1);
    }
}
