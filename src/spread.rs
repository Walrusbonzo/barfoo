//! One track's work shared out over several threads, for what a slow processor can't do in time on
//! one core: playing and streaming ask for it, the converter has a track for each thread instead.
//! What comes out is the same with any number of threads.

use std::sync::Mutex;

/// More threads than this gain little: most work comes in as many parts as there are channels.
const MOST: usize = 4;

/// How many threads one track may use on this machine.
pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(MOST)
}

/// Does `f` for each of `items`, on as many threads as there are `workers`, this one among them. Each
/// thread has a worker of its own, and takes the next item when it is done with one.
pub fn spread<W: Send, T>(workers: &mut [W], items: impl ExactSizeIterator<Item = T> + Send, f: impl Fn(&mut W, T) + Sync) {
    let helpers = workers.len().min(items.len()).saturating_sub(1);
    let items = Mutex::new(items);
    let work = |worker: &mut W| loop {
        // Not in the `while let`, which would hold the lock during the work.
        let item = items.lock().unwrap().next();
        let Some(item) = item else { break };
        f(worker, item);
    };

    let work = &work;
    let (first, rest) = workers.split_first_mut().expect("a worker");
    std::thread::scope(|s| {
        for worker in rest.iter_mut().take(helpers) {
            // Without the thread the others do its share.
            let _ = std::thread::Builder::new().name("decoding".into()).spawn_scoped(s, move || work(worker));
        }
        work(first);
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_item_is_done_once() {
        for workers in 1..6 {
            for items in 0..20 {
                let mut done = vec![0; items];
                let mut counts = vec![0; workers];
                super::spread(&mut counts, done.iter_mut().enumerate(), |count, (i, d)| {
                    *d += i + 1;
                    *count += 1;
                });
                assert!(done.iter().enumerate().all(|(i, d)| *d == i + 1));
                assert_eq!(counts.iter().sum::<usize>(), items);
            }
        }
    }
}
