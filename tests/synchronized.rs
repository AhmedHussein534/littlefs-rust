#![cfg(feature = "std")]

use littlefs_rust::{
    Error,
    c_port::synchronized::{AccessError, Synchronized},
};

#[test]
fn serializes_complete_operations_across_threads() {
    let shared = Synchronized::new(0usize);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let shared = &shared;
            scope.spawn(move || {
                for _ in 0..200 {
                    shared
                        .with(|value| {
                            let before = *value;
                            std::thread::yield_now();
                            *value = before + 1;
                            Ok(())
                        })
                        .unwrap();
                }
            });
        }
    });
    assert_eq!(shared.with(|value| Ok(*value)), Ok(1600));
}

#[test]
fn failed_operation_blocks_access_until_successful_recovery() {
    let shared = Synchronized::new(0);
    assert_eq!(
        shared.with(|value| {
            *value = 7;
            Err::<(), _>(Error::Io)
        }),
        Err(AccessError::Operation(Error::Io))
    );
    assert_eq!(shared.with(|_| Ok(())), Err(AccessError::NeedsRecovery));
    assert_eq!(
        shared.recover(|_| Err::<(), _>(Error::Corrupt)),
        Err(AccessError::Operation(Error::Corrupt))
    );
    assert_eq!(shared.with(|_| Ok(())), Err(AccessError::NeedsRecovery));
    shared
        .recover(|value| {
            assert_eq!(*value, 7);
            *value = 9;
            Ok(())
        })
        .unwrap();
    assert_eq!(shared.with(|value| Ok(*value)), Ok(9));
}

#[test]
fn panic_poisoning_cannot_be_cleared_by_recovery() {
    let shared = Synchronized::new(0);
    let _ = std::panic::catch_unwind(|| {
        let _ = shared.with::<()>(|_| panic!("interrupted callback"));
    });
    assert_eq!(shared.with(|_| Ok(())), Err(AccessError::Poisoned));
    assert_eq!(shared.recover(|_| Ok(())), Err(AccessError::Poisoned));
}
