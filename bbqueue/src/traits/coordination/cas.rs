//! Lock-free coordination based on Compare and Swap atomics

use const_init::ConstInit;

use super::{Coord, ReadGrantError, WriteGrantError};
use core::{
    cmp::min,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// Coordination using CAS atomics
pub struct AtomicCoord {
    /// Where the next byte will be written
    write: AtomicUsize,

    /// Where the next byte will be read from
    read: AtomicUsize,

    /// Used in the inverted case to mark the end of the
    /// readable streak. Otherwise will == sizeof::<self.buf>().
    /// Writer is responsible for placing this at the correct
    /// place when entering an inverted condition, and Reader
    /// is responsible for moving it back to sizeof::<self.buf>()
    /// when exiting the inverted condition
    last: AtomicUsize,

    /// Used by the Writer to remember what bytes are currently
    /// allowed to be written to, but are not yet ready to be
    /// read from
    reserve: AtomicUsize,

    /// Is there an active read grant?
    read_in_progress: AtomicBool,

    /// Is there an active write grant?
    write_in_progress: AtomicBool,
}

impl AtomicCoord {
    /// Create a new coordination structure that uses atomic CAS operations
    pub const fn new() -> Self {
        Self {
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            last: AtomicUsize::new(0),
            reserve: AtomicUsize::new(0),
            read_in_progress: AtomicBool::new(false),
            write_in_progress: AtomicBool::new(false),
        }
    }
}

impl Default for AtomicCoord {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstInit for AtomicCoord {
    #[allow(clippy::declare_interior_mutable_const)]
    const INIT: Self = Self::new();
}

unsafe impl Coord for AtomicCoord {
    fn reset(&self) {
        // Re-initialize the buffer (not totally needed, but nice to do)
        self.write.store(0, Ordering::Release);
        self.read.store(0, Ordering::Release);
        self.reserve.store(0, Ordering::Release);
        self.last.store(0, Ordering::Release);
    }

    #[inline]
    fn grant_max_remaining(
        &self,
        capacity: usize,
        mut sz: usize,
    ) -> Result<(usize, usize), WriteGrantError> {
        if self.write_in_progress.swap(true, Ordering::AcqRel) {
            return Err(WriteGrantError::GrantInProgress);
        }

        // Writer component. Must never write to `read`,
        // be careful writing to `last`
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let max = capacity;

        let already_inverted = write < read;

        let start = if already_inverted {
            // In inverted case, read is always > write
            let remain = read - write - 1;

            if remain != 0 {
                sz = min(remain, sz);
                write
            } else {
                // Inverted, no room is available
                self.write_in_progress.store(false, Ordering::Release);
                return Err(WriteGrantError::InsufficientSize);
            }
        } else {
            #[allow(clippy::collapsible_if)]
            if write != max {
                // Some (or all) room remaining in un-inverted case
                sz = min(max - write, sz);
                write
            } else {
                // Not inverted, but need to go inverted

                // NOTE: We check read > 1, NOT read >= 1, because
                // write must never == read in an inverted condition, since
                // we will then not be able to tell if we are inverted or not
                if read > 1 {
                    sz = min(read - 1, sz);
                    0
                } else {
                    // Not invertible, no space
                    self.write_in_progress.store(false, Ordering::Release);
                    return Err(WriteGrantError::InsufficientSize);
                }
            }
        };

        // Safe write, only viewed by this task
        self.reserve.store(start + sz, Ordering::Relaxed);

        Ok((start, sz))
    }

    #[inline]
    fn grant_exact(&self, capacity: usize, sz: usize) -> Result<usize, WriteGrantError> {
        if self.write_in_progress.swap(true, Ordering::AcqRel) {
            return Err(WriteGrantError::GrantInProgress);
        }

        // Writer component. Must never write to `read`,
        // be careful writing to `last`
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let max = capacity;
        let already_inverted = write < read;

        let start = if already_inverted {
            if (write + sz) < read {
                // Inverted, room is still available
                write
            } else {
                // Inverted, no room is available
                self.write_in_progress.store(false, Ordering::Release);
                return Err(WriteGrantError::InsufficientSize);
            }
        } else {
            #[allow(clippy::collapsible_if)]
            if write + sz <= max {
                // Non inverted condition
                write
            } else {
                // Not inverted, but need to go inverted

                // NOTE: We check sz < read, NOT <=, because
                // write must never == read in an inverted condition, since
                // we will then not be able to tell if we are inverted or not
                if sz < read {
                    // Invertible situation
                    0
                } else {
                    // Not invertible, no space
                    self.write_in_progress.store(false, Ordering::Release);
                    return Err(WriteGrantError::InsufficientSize);
                }
            }
        };

        // Safe write, only viewed by this task
        self.reserve.store(start + sz, Ordering::Relaxed);

        Ok(start)
    }

    #[inline]
    fn read(&self) -> Result<(usize, usize), ReadGrantError> {
        if self.read_in_progress.swap(true, Ordering::AcqRel) {
            return Err(ReadGrantError::GrantInProgress);
        }

        let write = self.write.load(Ordering::Acquire);
        let last = self.last.load(Ordering::Acquire);
        let mut read = self.read.load(Ordering::Relaxed);

        // Resolve the inverted case or end of read
        if (read == last) && (write < read) {
            read = 0;
            // This has some room for error, the other thread reads this
            // Impact to Grant:
            //   Grant checks if read < write to see if inverted. If not inverted, but
            //     no space left, Grant will initiate an inversion, but will not trigger it
            // Impact to Commit:
            //   Commit does not check read, but if Grant has started an inversion,
            //   grant could move Last to the prior write position
            // MOVING READ BACKWARDS!
            self.read.store(0, Ordering::Release);
        }

        let sz = if write < read {
            // Inverted, only believe last
            last
        } else {
            // Not inverted, only believe write
            write
        } - read;

        if sz == 0 {
            self.read_in_progress.store(false, Ordering::Release);
            return Err(ReadGrantError::Empty);
        }

        Ok((read, sz))
    }

    #[inline]
    fn commit_inner(&self, capacity: usize, grant_len: usize, used: usize) {
        // If there is no grant in progress, return early. This
        // generally means we are dropping the grant within a
        // wrapper structure
        if !self.write_in_progress.load(Ordering::Acquire) {
            return;
        }

        // Writer component. Must never write to READ,
        // be careful writing to LAST

        // Saturate the grant commit
        let len = grant_len;
        let used = min(len, used);

        let write = self.write.load(Ordering::Relaxed);
        let new_write = self.reserve.load(Ordering::Relaxed) - (len - used);

        let max = capacity;
        let last = self.last.load(Ordering::Relaxed);

        if (new_write < write) && (write != max) {
            // We have already wrapped, but we are skipping some bytes at the end of the ring.
            // Mark `last` where the write pointer used to be to hold the line here
            self.last.store(write, Ordering::Release);
        } else if new_write > last {
            // We're about to pass the last pointer, which was previously the artificial
            // end of the ring. Now that we've passed it, we can "unlock" the section
            // that was previously skipped.
            //
            // Since new_write is strictly larger than last, it is safe to move this as
            // the other thread will still be halted by the (about to be updated) write
            // value
            self.last.store(max, Ordering::Release);
        }
        // else: If new_write == last, either:
        // * last == max, so no need to write, OR
        // * If we write in the end chunk again, we'll update last to max next time
        // * If we write to the start chunk in a wrap, we'll update last when we
        //     move write backwards

        // Write must be updated AFTER last, otherwise read could think it was
        // time to invert early!
        self.write.store(new_write, Ordering::Release);

        // Allow subsequent grants
        self.write_in_progress.store(false, Ordering::Release);
    }

    #[inline]
    fn release_inner(&self, used: usize) {
        // If there is no grant in progress, return early. This
        // generally means we are dropping the grant within a
        // wrapper structure
        if !self.read_in_progress.load(Ordering::Acquire) {
            return;
        }

        // // This should always be checked by the public interfaces
        // debug_assert!(used <= self.buf.len());

        // Only the active read grant holder updates `read`, so a Relaxed load
        // plus Release store suffices instead of an atomic fetch_add RMW.
        if used != 0 {
            let old_read = self.read.load(Ordering::Relaxed);
            self.read.store(old_read + used, Ordering::Release);
        }

        self.read_in_progress.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        nicknames::Churrasco,
        traits::coordination::{Coord, ReadGrantError, WriteGrantError},
    };

    #[test]
    fn full_partial_and_zero_commits() {
        let bb: Churrasco<32> = Churrasco::new();
        let prod = bb.stream_producer();
        let cons = bb.stream_consumer();

        // Calling commit_inner / release_inner without an active grant is a no-op.
        bb.cor.commit_inner(32, 8, 8);
        bb.cor.release_inner(4);
        assert_eq!(cons.read().err(), Some(ReadGrantError::Empty));

        // Full commit.
        let mut wgr = prod.grant_exact(8).unwrap();
        assert_eq!(
            prod.grant_exact(1).err(),
            Some(WriteGrantError::GrantInProgress)
        );
        wgr.copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        wgr.commit(8);

        // Partial commit: reserve 10, commit 4.
        let mut wgr = prod.grant_exact(10).unwrap();
        wgr[..4].copy_from_slice(&[9, 10, 11, 12]);
        wgr.commit(4);

        // Zero-length commit and dropped grant must not advance write.
        let mut wgr = prod.grant_exact(6).unwrap();
        wgr.fill(0xAA);
        wgr.commit(0);

        {
            let mut wgr = prod.grant_exact(6).unwrap();
            wgr.fill(0xBB);
        }

        // Over-commit clamps to grant length.
        let mut wgr = prod.grant_exact(3).unwrap();
        wgr.copy_from_slice(&[13, 14, 15]);
        wgr.commit(99);

        // Zero-length release and dropped read grant must not advance read.
        let rgr = cons.read().unwrap();
        assert_eq!(cons.read().err(), Some(ReadGrantError::GrantInProgress));
        assert_eq!(&*rgr, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        rgr.release(0);

        {
            let rgr = cons.read().unwrap();
            assert_eq!(rgr.len(), 15);
        }

        // Partial releases followed by over-release clamping.
        let rgr = cons.read().unwrap();
        assert_eq!(&rgr[..5], &[1, 2, 3, 4, 5]);
        rgr.release(5);

        let rgr = cons.read().unwrap();
        assert_eq!(&*rgr, &[6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        rgr.release(100);

        assert_eq!(cons.read().err(), Some(ReadGrantError::Empty));
    }

    #[test]
    fn wraparound_inversion_and_last_recovery() {
        let bb: Churrasco<16> = Churrasco::new();
        let prod = bb.stream_producer();
        let cons = bb.stream_consumer();

        // Advance write to 12, read to 8 (4 unread tail bytes at [8..12)).
        let mut wgr = prod.grant_exact(12).unwrap();
        for (i, b) in wgr.iter_mut().enumerate() {
            *b = i as u8;
        }
        wgr.commit(12);

        let rgr = cons.read().unwrap();
        assert_eq!(rgr.len(), 12);
        rgr.release(8);

        // Request 6 bytes: 12 + 6 > 16, 6 < read (8) => wraps to offset 0,
        // skipping [12..16). Partial commit 4 bytes sets last = 12, write = 4.
        let mut wgr = prod.grant_exact(6).unwrap();
        wgr[..4].copy_from_slice(&[100, 101, 102, 103]);
        wgr.commit(4);

        // Split read across wraparound: first grant is [8..12), second is [0..4).
        let rgr = cons.read().unwrap();
        assert_eq!(&*rgr, &[8, 9, 10, 11]);
        rgr.release(4);

        let rgr = cons.read().unwrap();
        assert_eq!(&*rgr, &[100, 101, 102, 103]);
        rgr.release(4);
        assert_eq!(cons.read().err(), Some(ReadGrantError::Empty));

        // Now write = 4, read = 4, last = 12. Write 12 bytes past old `last` (12)
        // to reach capacity (16) and verify `new_write > last` restores `last = 16`.
        let mut wgr = prod.grant_exact(12).unwrap();
        for (i, b) in wgr.iter_mut().enumerate() {
            *b = 200 + i as u8;
        }
        wgr.commit(12);

        let rgr = cons.read().unwrap();
        let expected: [u8; 12] = core::array::from_fn(|i| 200 + i as u8);
        assert_eq!(&*rgr, &expected);
        rgr.release(12);
        assert_eq!(cons.read().err(), Some(ReadGrantError::Empty));
    }

    #[test]
    fn split_grants_max_remaining() {
        let bb: Churrasco<32> = Churrasco::new();
        let prod = bb.stream_producer();
        let cons = bb.stream_consumer();

        let mut next_tx: u8 = 0;
        let mut next_rx: u8 = 0;
        let mut in_flight: usize = 0;

        for round in 0..400usize {
            let want = (round % 19) + 1;
            let mut remaining = want;
            while remaining > 0 {
                match prod.grant_max_remaining(remaining) {
                    Ok(mut wgr) => {
                        let grant_len = wgr.len();
                        // Exercise both full and partial commits on split grants.
                        let commit_len = if round % 5 == 0 && grant_len > 1 {
                            grant_len - 1
                        } else {
                            grant_len
                        };
                        for b in &mut wgr[..commit_len] {
                            *b = next_tx;
                            next_tx = next_tx.wrapping_add(1);
                        }
                        wgr.commit(commit_len);
                        in_flight += commit_len;
                        remaining -= commit_len;
                    }
                    Err(WriteGrantError::InsufficientSize) => {
                        let rgr = cons.read().unwrap();
                        let take = ((round % rgr.len()) + 1).min(rgr.len());
                        for &b in &rgr[..take] {
                            assert_eq!(b, next_rx);
                            next_rx = next_rx.wrapping_add(1);
                        }
                        rgr.release(take);
                        in_flight -= take;
                    }
                    Err(e) => panic!("unexpected write error: {e:?}"),
                }
            }

            // Periodically drain partially or fully.
            if round % 3 == 0 {
                while let Ok(rgr) = cons.read() {
                    let take = if round % 6 == 0 {
                        rgr.len()
                    } else {
                        rgr.len().div_ceil(2)
                    };
                    for &b in &rgr[..take] {
                        assert_eq!(b, next_rx);
                        next_rx = next_rx.wrapping_add(1);
                    }
                    rgr.release(take);
                    in_flight -= take;
                    if round % 6 != 0 {
                        break;
                    }
                }
            }
        }

        while let Ok(rgr) = cons.read() {
            for &b in rgr.iter() {
                assert_eq!(b, next_rx);
                next_rx = next_rx.wrapping_add(1);
            }
            let len = rgr.len();
            rgr.release(len);
            in_flight -= len;
        }
        assert_eq!(in_flight, 0);
        assert_eq!(next_tx, next_rx);
    }

    #[test]
    fn framed_grants_wraparound_partial_abort_keep() {
        let bb: Churrasco<64> = Churrasco::new();
        let prod = bb.framed_producer();
        let cons = bb.framed_consumer();

        let mut tx_seq: u32 = 0;
        let mut rx_seq: u32 = 0;

        for round in 0..300u32 {
            let max_len = ((round % 21) + 1) as u16;
            let commit_len = match round % 4 {
                0 => 0,           // zero-length frame
                1 => max_len / 2, // partial commit
                _ => max_len,     // full commit
            };

            let mut wgr = loop {
                match prod.grant(max_len) {
                    Ok(g) => break g,
                    Err(WriteGrantError::InsufficientSize) => {
                        let rgr = cons.read().unwrap();
                        verify_frame(&rgr, rx_seq);
                        rgr.release();
                        rx_seq += 1;
                    }
                    Err(e) => panic!("unexpected framed write error: {e:?}"),
                }
            };

            if round % 7 == 0 {
                // Abort without committing; next round must proceed cleanly.
                wgr.fill(0xEE);
                wgr.abort();
                continue;
            }

            fill_frame(&mut wgr[..commit_len as usize], tx_seq);
            wgr.commit(commit_len);
            tx_seq += 1;

            if round % 5 == 0
                && let Ok(rgr) = cons.read()
            {
                // Keep once, then verify the same frame is returned again.
                verify_frame(&rgr, rx_seq);
                rgr.keep();

                let rgr2 = cons.read().unwrap();
                verify_frame(&rgr2, rx_seq);
                rgr2.release();
                rx_seq += 1;
            }
        }

        while let Ok(rgr) = cons.read() {
            verify_frame(&rgr, rx_seq);
            rgr.release();
            rx_seq += 1;
        }
        assert_eq!(rx_seq, tx_seq);
    }

    fn fill_frame(buf: &mut [u8], seq: u32) {
        let tag = (seq & 0xFF) as u8;
        for (i, b) in buf.iter_mut().enumerate() {
            *b = tag.wrapping_add(i as u8);
        }
    }

    fn verify_frame(buf: &[u8], seq: u32) {
        let tag = (seq & 0xFF) as u8;
        for (i, &b) in buf.iter().enumerate() {
            assert_eq!(
                b,
                tag.wrapping_add(i as u8),
                "mismatch at frame {seq} byte {i}"
            );
        }
    }

    #[test]
    fn spsc_multithreaded_stream_stress() {
        let bb: Churrasco<256> = Churrasco::new();
        let prod = bb.stream_producer();
        let cons = bb.stream_consumer();
        const TOTAL_BYTES: usize = 250_000;

        std::thread::scope(|s| {
            s.spawn(move || {
                let mut sent = 0usize;
                let mut step = 0usize;
                while sent < TOTAL_BYTES {
                    let rem = TOTAL_BYTES - sent;
                    let req = ((step % 53) + 1).min(rem);
                    let res = match step % 3 {
                        0 => prod.grant_max_remaining(req),
                        _ => prod.grant_exact(req),
                    };
                    match res {
                        Ok(mut wgr) => {
                            let len = wgr.len();
                            let commit_len = match step % 11 {
                                0 => 0,
                                1 if len > 1 => len / 2,
                                _ => len,
                            };
                            for (i, b) in wgr[..commit_len].iter_mut().enumerate() {
                                *b = ((sent + i) & 0xFF) as u8;
                            }
                            wgr.commit(commit_len);
                            sent += commit_len;
                            step += 1;
                        }
                        Err(WriteGrantError::InsufficientSize) => std::hint::spin_loop(),
                        Err(e) => panic!("unexpected producer error: {e:?}"),
                    }
                }
            });

            let mut received = 0usize;
            let mut step = 0usize;
            while received < TOTAL_BYTES {
                match cons.read() {
                    Ok(rgr) => {
                        let len = rgr.len();
                        let take = match step % 9 {
                            0 => 0,
                            1 if len > 1 => len / 2,
                            _ => len,
                        };
                        for (i, &b) in rgr[..take].iter().enumerate() {
                            assert_eq!(b, ((received + i) & 0xFF) as u8);
                        }
                        rgr.release(take);
                        received += take;
                        step += 1;
                    }
                    Err(ReadGrantError::Empty) => std::hint::spin_loop(),
                    Err(e) => panic!("unexpected consumer error: {e:?}"),
                }
            }
        });
    }

    #[test]
    fn spsc_multithreaded_framed_stress() {
        let bb: Churrasco<256> = Churrasco::new();
        let prod = bb.framed_producer();
        let cons = bb.framed_consumer();
        const TOTAL_FRAMES: u32 = 25_000;

        std::thread::scope(|s| {
            s.spawn(move || {
                let mut sent = 0u32;
                let mut attempts = 0u32;
                while sent < TOTAL_FRAMES {
                    let max_len = ((attempts % 41) + 1) as u16;
                    match prod.grant(max_len) {
                        Ok(mut wgr) => {
                            attempts += 1;
                            if attempts % 13 == 12 {
                                wgr.abort();
                                continue;
                            }
                            let commit_len = match sent % 4 {
                                0 => 0,
                                1 => max_len / 2,
                                _ => max_len,
                            };
                            fill_frame(&mut wgr[..commit_len as usize], sent);
                            wgr.commit(commit_len);
                            sent += 1;
                        }
                        Err(WriteGrantError::InsufficientSize) => std::hint::spin_loop(),
                        Err(e) => panic!("unexpected framed producer error: {e:?}"),
                    }
                }
            });

            let mut received = 0u32;
            let mut reads = 0u32;
            while received < TOTAL_FRAMES {
                match cons.read() {
                    Ok(rgr) => {
                        reads += 1;
                        verify_frame(&rgr, received);
                        if reads % 17 == 16 {
                            rgr.keep();
                        } else {
                            rgr.release();
                            received += 1;
                        }
                    }
                    Err(ReadGrantError::Empty) => std::hint::spin_loop(),
                    Err(e) => panic!("unexpected framed consumer error: {e:?}"),
                }
            }
        });
    }
}
