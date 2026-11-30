use proj::{guest::ramcache::RamCache, proto::Hash32};
use std::{
    hint::black_box,
    sync::{Arc, Barrier},
    thread,
    time::Instant,
};

const READS: usize = 512_000;

fn key(shard: u8, worker: u8, entry: u8) -> Hash32 {
    let mut key = [0; 32];
    key[0] = shard;
    key[1] = worker;
    key[2] = entry;
    key
}

fn run(cache: &RamCache, keys: &[Vec<Hash32>]) -> f64 {
    let start = Barrier::new(keys.len() + 1);
    thread::scope(|scope| {
        let handles: Vec<_> = keys
            .iter()
            .map(|keys_for_worker| {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for i in 0..READS / keys.len() {
                        black_box(cache.get(black_box(&keys_for_worker[i % 64])));
                    }
                })
            })
            .collect();
        let t = Instant::now();
        start.wait();
        for worker in handles {
            worker.join().unwrap();
        }
        t.elapsed().as_nanos() as f64 / READS as f64
    })
}

fn main() {
    for (workers, shared_shard) in [(1, false), (8, false), (8, true)] {
        let cache = RamCache::new(64 << 20);
        let keys: Vec<Vec<_>> = (0..workers)
            .map(|worker| {
                (0..64)
                    .map(|entry| {
                        let shard = match (workers, shared_shard) {
                            (_, true) => 0,
                            (1, false) => entry % 16,
                            (_, false) => worker,
                        };
                        let key = key(shard, worker, entry);
                        if entry % 8 != 7 {
                            assert!(cache.insert(key, Arc::from([entry; 1024]), cache.epoch()));
                        }
                        key
                    })
                    .collect()
            })
            .collect();
        black_box(run(&cache, &keys));
        let mut times: Vec<_> = (0..9).map(|_| run(&cache, &keys)).collect();
        times.sort_by(f64::total_cmp);
        let stats = cache.stats();
        assert_eq!(stats.hits, 10 * READS as u64 * 7 / 8);
        assert_eq!(stats.misses, 10 * READS as u64 / 8);
        println!(
            "{workers} workers, shared shard {shared_shard}: {:.1} ns/get [{:.1}..{:.1}]",
            times[4], times[0], times[8]
        );
    }
}
