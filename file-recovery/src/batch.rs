//! Bounded, ordered work on one snapshot batch. The calling thread always participates.
use std::io;

pub(crate) fn apply<T: Send>(
    items: &mut [T],
    operation: impl Fn(&mut T) -> io::Result<()> + Sync,
) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if items.len() >= 64 {
        return parallel(items, &operation);
    }
    items.iter_mut().try_for_each(operation)
}

#[cfg(target_os = "macos")]
fn parallel<T: Send>(
    items: &mut [T],
    operation: &(impl Fn(&mut T) -> io::Result<()> + Sync),
) -> io::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) {
            BUSY.store(false, Ordering::Release);
        }
    }
    let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    if lanes == 1 || BUSY.swap(true, Ordering::Acquire) {
        return items.iter_mut().try_for_each(operation);
    }
    let _permit = Permit;
    std::thread::scope(|scope| {
        let mut chunks = items.chunks_mut(items.len().div_ceil(lanes));
        let first = chunks.next().expect("large batch");
        let mut threads = Vec::new();
        let mut result = Ok(());
        for chunk in chunks {
            let pending = std::sync::Arc::new(std::sync::Mutex::new(chunk));
            let worker = pending.clone();
            match std::thread::Builder::new().spawn_scoped(scope, move || {
                worker.lock().unwrap().iter_mut().try_for_each(operation)
            }) {
                Ok(thread) => threads.push(thread),
                Err(_) => {
                    result = result.and(pending.lock().unwrap().iter_mut().try_for_each(operation));
                }
            }
        }
        result = result.and(first.iter_mut().try_for_each(operation));
        for thread in threads {
            result = result.and(
                thread
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("snapshot batch thread failed"))),
            );
        }
        result
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_item_is_processed_once_and_errors_are_joined() {
        let mut batch = vec![0; 512];
        super::apply(&mut batch, |n| {
            *n += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(batch, vec![1; 512]);
        batch[128] = 2;
        assert!(
            super::apply(&mut batch, |n| if *n == 2 {
                Err(std::io::Error::other("failed"))
            } else {
                Ok(())
            })
            .is_err()
        );
    }
}
