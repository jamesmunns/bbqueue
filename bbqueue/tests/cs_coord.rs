#![cfg(feature = "critical-section")]

use bbqueue::{
    nicknames::Jerk,
    traits::coordination::{ReadGrantError, WriteGrantError},
};
use std::sync::atomic::{AtomicBool, Ordering};

struct SpinCriticalSection;
static CS_LOCK: AtomicBool = AtomicBool::new(false);

critical_section::set_impl!(SpinCriticalSection);

unsafe impl critical_section::Impl for SpinCriticalSection {
    unsafe fn acquire() -> critical_section::RawRestoreState {
        while CS_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::hint::spin_loop();
        }
    }

    unsafe fn release(_token: critical_section::RawRestoreState) {
        CS_LOCK.store(false, Ordering::Release);
    }
}

#[test]
fn cs_coord_full_partial_zero_and_wraparound() {
    let bb: Jerk<16> = Jerk::new();
    let prod = bb.stream_producer();
    let cons = bb.stream_consumer();

    // Full + partial + zero commit
    let mut wgr = prod.grant_exact(6).unwrap();
    wgr.copy_from_slice(&[0, 1, 2, 3, 4, 5]);
    wgr.commit(6);

    let mut wgr = prod.grant_exact(8).unwrap();
    wgr[..6].copy_from_slice(&[6, 7, 8, 9, 10, 11]);
    wgr.commit(6);

    let mut wgr = prod.grant_exact(4).unwrap();
    wgr.fill(0xAA);
    wgr.commit(0);

    // Partial read release (zero-length release + 8-byte release)
    let rgr = cons.read().unwrap();
    assert_eq!(rgr.len(), 12);
    rgr.release(0);

    let rgr = cons.read().unwrap();
    assert_eq!(&rgr[..8], &[0, 1, 2, 3, 4, 5, 6, 7]);
    rgr.release(8);

    // Wraparound with partial commit: 12 + 6 > 16, 6 < 8 -> wraps to 0
    let mut wgr = prod.grant_exact(6).unwrap();
    wgr[..4].copy_from_slice(&[100, 101, 102, 103]);
    wgr.commit(4);

    // Split reads across wraparound
    let rgr = cons.read().unwrap();
    assert_eq!(&*rgr, &[8, 9, 10, 11]);
    rgr.release(4);

    let rgr = cons.read().unwrap();
    assert_eq!(&*rgr, &[100, 101, 102, 103]);
    rgr.release(4);
    assert_eq!(cons.read().err(), Some(ReadGrantError::Empty));

    // Recover `last` to capacity when writing past old `last` (12)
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
fn cs_coord_multithreaded_spsc_stress() {
    let bb: Jerk<128> = Jerk::new();
    let prod = bb.stream_producer();
    let cons = bb.stream_consumer();
    const TOTAL_BYTES: usize = 50_000;

    std::thread::scope(|s| {
        s.spawn(move || {
            let mut sent = 0usize;
            let mut step = 0usize;
            while sent < TOTAL_BYTES {
                let rem = TOTAL_BYTES - sent;
                let req = ((step % 29) + 1).min(rem);
                let res = match step % 2 {
                    0 => prod.grant_max_remaining(req),
                    _ => prod.grant_exact(req),
                };
                match res {
                    Ok(mut wgr) => {
                        let len = wgr.len();
                        let commit_len = match step % 10 {
                            0 => 0,
                            1 | 5 if len > 1 => len / 2,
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
                    let take = match step % 8 {
                        0 => 0,
                        1 | 4 if len > 1 => len / 2,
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
