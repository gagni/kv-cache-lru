//! Work shared between a few threads that last as long as it does.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Does `work` for each number under `count`, `lanes` at once, and returns the results in order. Each thread keeps its
/// own `S` from one number to the next. A failure stops the others.
pub fn map<S: Default, T: Send>(
    lanes: usize,
    count: usize,
    work: impl Fn(&mut S, usize) -> io::Result<T> + Sync,
) -> io::Result<Vec<T>> {
    let next = AtomicUsize::new(0);
    let lane = || -> io::Result<Vec<(usize, T)>> {
        let (mut own, mut done) = (S::default(), Vec::new());
        loop {
            let number = next.fetch_add(1, Ordering::Relaxed);
            if number >= count {
                return Ok(done);
            }
            done.push((number, work(&mut own, number).inspect_err(|_| next.store(count, Ordering::Relaxed))?));
        }
    };
    let results: Vec<_> = thread::scope(|scope| {
        let others: Vec<_> = (1..lanes.min(count)).map(|_| scope.spawn(lane)).collect();
        let first = lane();
        let joined = others.into_iter().map(|other| other.join().unwrap_or_else(|_| Err(io::Error::other("a lane stopped"))));
        joined.chain([first]).collect()
    });
    let mut done: Vec<(usize, T)> = results.into_iter().collect::<io::Result<Vec<_>>>()?.into_iter().flatten().collect();
    done.sort_unstable_by_key(|(number, _)| *number);
    Ok(done.into_iter().map(|(_, result)| result).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_come_in_order_whatever_the_number_of_threads() {
        for lanes in [1, 4, 50] {
            let squares = map(lanes, 20, |_: &mut (), number| Ok(number * number)).unwrap();
            assert_eq!(squares, (0..20).map(|number| number * number).collect::<Vec<_>>());
        }
        assert!(map(4, 0, |_: &mut (), _| Ok(())).unwrap().is_empty());
    }

    #[test]
    fn a_failure_stops_the_work_and_is_returned() {
        let done = AtomicUsize::new(0);
        let failed = map(2, 1_000_000, |_: &mut (), number| {
            done.fetch_add(1, Ordering::Relaxed);
            if number == 10 { Err(io::Error::other("lost")) } else { Ok(()) }
        });
        assert_eq!(failed.unwrap_err().to_string(), "lost");
        assert!(done.into_inner() < 1_000_000);
    }
}
